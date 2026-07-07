use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use base64::Engine;

use crate::adapters::onebot::axum::OneBotWsLimits;
use crate::adapters::onebot::connection::OneBotEndpointRegistry;
use crate::adapters::onebot::endpoint::OneBotEndpointClient;
use crate::adapters::onebot::normalize::{OneBotNormalizeError, OneBotNormalizer};
use crate::adapters::onebot::protocol::{
    FileInfo, GetFile, GetForwardMsg, GetGroupMemberInfo, GetImage, GetRecord, GroupMemberInfo,
    MessageEvent,
};
use crate::adapters::onebot::sender::OneBotSendMsgClient;
use crate::domain::{
    Endpoint, ForwardPart, ImType, MediaKind, MediaPart, MediaSource, MessagePart, PeerType,
    PipelineDiagnosticKind, RemoteChatKey, ResolvedMessage, SourceChat, StickerPart, TextPart,
    TextSemantic, UnsupportedPart,
};
use crate::services::ResolvedMessageEnricher;
use crate::services::SsrfPolicy;
use crate::services::mp4;
use crate::services::transcode;
use crate::services::transcode_cache::{self, TranscodeKind};

#[derive(Clone)]
pub struct OneBotMessageEnricher<C, M> {
    client: C,
    media_client: M,
}

impl<C, M> OneBotMessageEnricher<C, M> {
    pub fn new(client: C, media_client: M) -> Self {
        Self {
            client,
            media_client,
        }
    }
}

impl<C, M> ResolvedMessageEnricher for OneBotMessageEnricher<C, M>
where
    C: OneBotForwardClient + OneBotGroupMemberClient + Clone + Send + Sync,
    M: OneBotMediaClient + Clone + Send + Sync,
{
    fn enrich_resolved_message<'a>(
        &'a self,
        resolved: ResolvedMessage,
    ) -> Pin<Box<dyn Future<Output = ResolvedMessage> + Send + 'a>> {
        Box::pin(async move { self.enrich_resolved(resolved).await })
    }
}

impl<C, M> OneBotMessageEnricher<C, M>
where
    C: OneBotForwardClient + OneBotGroupMemberClient,
    M: OneBotMediaClient,
{
    pub async fn enrich_resolved(&self, mut resolved: ResolvedMessage) -> ResolvedMessage {
        let chat_key = match &resolved.message.chat {
            SourceChat::Remote(chat) => chat.clone(),
            SourceChat::Telegram(_) => {
                resolved.context.record_diagnostic(
                    PipelineDiagnosticKind::InvariantViolation,
                    "OneBot message enrichment requires a remote source chat",
                );
                return resolved;
            }
        };

        let original_parts = std::mem::take(&mut resolved.message.parts);
        let mut parts = Vec::with_capacity(original_parts.len());

        for part in original_parts {
            match part {
                MessagePart::Forward(forward) => {
                    match self.expand_forward(&chat_key.endpoint, forward).await {
                        Ok((forward, admission)) => {
                            // Lazily-materialized forward nodes get the same inline-media
                            // admission as ingest; permits park on this message's ResidentGuard.
                            admission.apply(&mut resolved.context.common);
                            parts.push(MessagePart::Forward(forward));
                        }
                        Err(error) => {
                            resolved.context.record_diagnostic(
                                PipelineDiagnosticKind::EnrichmentFailed,
                                format!("failed to expand OneBot forward message: {error}"),
                            );
                            parts.push(MessagePart::Forward(error.forward));
                        }
                    }
                }
                MessagePart::Text(text) => {
                    parts.push(MessagePart::Text(
                        self.enrich_mention(&chat_key, text, &mut resolved).await,
                    ));
                }
                MessagePart::Media(media) => {
                    parts.push(self.enrich_media(&chat_key, media, &mut resolved).await);
                }
                MessagePart::Sticker(sticker) => {
                    parts.push(self.enrich_sticker(&chat_key, sticker, &mut resolved).await);
                }
                other => parts.push(other),
            }
        }

        resolved.message.parts = parts;
        resolved
    }

    async fn enrich_media(
        &self,
        chat_key: &RemoteChatKey,
        mut media: MediaPart,
        resolved: &mut ResolvedMessage,
    ) -> MessagePart {
        // Per-media buckets (serial parts loop). `enrich.download` covers get_image / CDN url HTTP /
        // get_file (including any internal retry loops). A no-op clone when timing is disabled.
        let timer = resolved.context.common.timer.clone();
        // If the inbound segment declared a size (NapCat reports `file_size`; a mandible build can
        // too) that already exceeds the cap for its source (the WS-frame-derived API cap for a
        // platform file, the plain download cap for a url), skip the fetch entirely and degrade to
        // a placeholder. This avoids issuing a get_file whose oversized base64 response would
        // arrive as a too-large inbound WS frame and tear down the whole endpoint connection
        // (§ media download).
        if let Some(declared) = media.size
            && let Some(reason) =
                declared_size_over_cap(&self.media_client, &media.source, declared)
        {
            resolved.context.record_diagnostic(
                PipelineDiagnosticKind::MediaFailed,
                format!("media skipped: {reason}"),
            );
            return media_download_failure_part(media.kind);
        }
        if !matches!(media.source, MediaSource::Bytes { .. }) {
            let download_span = timer.span();
            let downloaded = self
                .media_client
                .download_media(&chat_key.endpoint, &media.source, media.kind, media.size)
                .await;
            download_span.end_bucket("enrich.download");
            match downloaded {
                Ok(bytes) => {
                    media.source = MediaSource::Bytes { bytes };
                }
                Err(error) => {
                    resolved.context.record_diagnostic(
                        PipelineDiagnosticKind::MediaFailed,
                        format!("media download failed: {error}"),
                    );
                    // Degrade to a visible placeholder; do NOT pass the un-downloaded
                    // platform-file reference on to delivery, where it would fail again.
                    return media_download_failure_part(media.kind);
                }
            }
        }

        let MediaSource::Bytes { ref bytes } = media.source else {
            return MessagePart::Media(media);
        };
        // Cap by the ACTUAL resident length. Downloaded bytes are already cap-bounded (B / the http
        // streaming cap), but a `base64://` inline media decoded at the normalizer arrives here as
        // Bytes WITHOUT passing the download cap — bounded only by the WS frame size. Enforce the
        // download cap here too so an over-cap inline media degrades to a placeholder (consistent
        // with the get_file path) rather than being delivered/transcoded.
        if bytes.len() as u64 > self.media_client.max_download_bytes() {
            resolved.context.record_diagnostic(
                PipelineDiagnosticKind::MediaFailed,
                format!(
                    "media skipped: inline size {} exceeds the download cap {}",
                    bytes.len(),
                    self.media_client.max_download_bytes()
                ),
            );
            return media_download_failure_part(media.kind);
        }

        if media.kind == MediaKind::Voice {
            if chat_key.endpoint.im_type == ImType::Qq {
                let transcode_span = timer.span();
                let transcoded = transcode::ffmpeg_to_ogg_opus(bytes).await;
                transcode_span.end_bucket("enrich.transcode");
                match transcoded {
                    Ok(ogg_bytes) => {
                        media.source = MediaSource::Bytes { bytes: ogg_bytes };
                        media.mime = Some("audio/ogg".to_owned());
                        media.filename = Some("voice.ogg".to_owned());
                    }
                    Err(error) => {
                        resolved.context.record_diagnostic(
                            PipelineDiagnosticKind::MediaFailed,
                            format!("voice ogg transcode failed: {error}"),
                        );
                    }
                }
            }
        } else if media.kind == MediaKind::Video && bytes_are_image(bytes) {
            // get_file returned only the video's THUMBNAIL (NapCat inlines the cover image as
            // base64 and exposes the real video only by a local path / non-http url we don't
            // fetch). Never ship a PNG/JPEG labelled as a video — degrade to a photo preview so the
            // user at least sees the cover frame. (Enable NapCat `enableLocalFile2Url` for videos
            // to get the real video over http.)
            resolved.context.record_diagnostic(
                PipelineDiagnosticKind::RenderLoss,
                "video unavailable; NapCat returned only its thumbnail — sent as a photo preview",
            );
            media.kind = MediaKind::Image;
            media.mime = None;
            media.filename = None;
        } else if media.kind == MediaKind::Image && transcode::is_animated_gif(bytes) {
            // A genuinely animated (multi-frame) GIF that arrived as a plain image segment.
            // Telegram's photo upload flattens it to a single frame, so promote it to an Animation
            // part — delivered as an animated document, which Telegram plays as a GIF. Checked
            // BEFORE the photo-limit branch: an over-limit animated GIF is also an animation (a
            // document has none of the photo constraints), and neither reroute is a RenderLoss —
            // this PRESERVES what a photo send would destroy. Single-frame GIFs stay photos on
            // purpose (our own TG→remote sticker path emits single-frame transparent GIFs; see
            // transcode::is_animated_gif).
            // Judged through Path::extension — the SAME view the sender's mime_guess uses — not a
            // string suffix check: a bare ".gif" name is an extension-LESS hidden file to Path, so
            // a suffix check would keep it and the upload MIME would degrade to octet-stream.
            let has_gif_name = media.filename.as_deref().is_some_and(|name| {
                std::path::Path::new(name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("gif"))
            });
            if !has_gif_name {
                // The upload MIME is guessed from the filename, so a missing or misleading segment
                // name (`foo.jpg` over GIF bytes) would poison it.
                media.filename = Some("image.gif".to_owned());
            }
            media.mime = Some("image/gif".to_owned());
            media.kind = MediaKind::Animation;
            log::debug!(
                "promoted a multi-frame gif image to an animation: bytes={} filename={:?}",
                bytes.len(),
                media.filename
            );
        } else if media.kind == MediaKind::Image
            // The bytes are already downloaded, so their true length is authoritative; do NOT trust
            // the segment's declared `media.size` here (a peer could under-declare it to slip an
            // oversized image past Telegram's photo file-size limit). `None` → uses `bytes.len()`.
            && transcode::image_exceeds_telegram_photo_limits(bytes, None)
        {
            resolved.context.record_diagnostic(
                PipelineDiagnosticKind::RenderLoss,
                "image exceeds Telegram photo limits, sending as document",
            );
            // Carry a real image filename so Telegram renders the document as a viewable image
            // (preview/thumbnail) instead of an opaque `file.bin`.
            if media.filename.is_none() {
                media.filename = Some(format!("image.{}", transcode::image_extension(bytes)));
            }
            media.kind = MediaKind::File;
        }

        MessagePart::Media(media)
    }

    async fn enrich_sticker(
        &self,
        chat_key: &RemoteChatKey,
        mut sticker: StickerPart,
        resolved: &mut ResolvedMessage,
    ) -> MessagePart {
        let timer = resolved.context.common.timer.clone();
        // As in enrich_media: a declared size (QQ sticker `image` segments carry NapCat's
        // `file_size`) past the source's cap skips the fetch entirely, so we never issue a
        // get_image whose oversized base64 response would tear down the whole WS connection.
        if let Some(declared) = sticker.size
            && let Some(reason) =
                declared_size_over_cap(&self.media_client, &sticker.source, declared)
        {
            resolved.context.record_diagnostic(
                PipelineDiagnosticKind::MediaFailed,
                format!("sticker skipped: {reason}"),
            );
            return download_failure_part("[表情下载失败]");
        }
        if !matches!(sticker.source, MediaSource::Bytes { .. }) {
            let download_span = timer.span();
            let downloaded = self
                .media_client
                .download_media(
                    &chat_key.endpoint,
                    &sticker.source,
                    MediaKind::Image,
                    sticker.size,
                )
                .await;
            download_span.end_bucket("enrich.download");
            match downloaded {
                Ok(bytes) => {
                    sticker.source = MediaSource::Bytes { bytes };
                }
                Err(error) => {
                    resolved.context.record_diagnostic(
                        PipelineDiagnosticKind::MediaFailed,
                        format!("sticker download failed: {error}"),
                    );
                    // Same as media: degrade to a placeholder rather than ship an un-fetchable
                    // platform-file sticker that fails again at delivery.
                    return download_failure_part("[表情下载失败]");
                }
            }
        }

        let MediaSource::Bytes { ref bytes } = sticker.source else {
            return MessagePart::Sticker(sticker);
        };
        // As in enrich_media: a `base64://` inline sticker bypasses the download cap (decoded at the
        // normalizer), so enforce it here on the resident length.
        if bytes.len() as u64 > self.media_client.max_download_bytes() {
            resolved.context.record_diagnostic(
                PipelineDiagnosticKind::MediaFailed,
                format!(
                    "sticker skipped: inline size {} exceeds the download cap {}",
                    bytes.len(),
                    self.media_client.max_download_bytes()
                ),
            );
            return download_failure_part("[表情下载失败]");
        }

        if transcode::is_gif(bytes) {
            let transcode_span = timer.span();
            let transcoded = transcode_cache::cached(bytes, TranscodeKind::GifToWebm, "", || {
                transcode::ffmpeg_gif_to_webm(bytes)
            })
            .await;
            transcode_span.end_bucket("enrich.transcode");
            match transcoded {
                Ok(webm_bytes) => {
                    sticker.source = MediaSource::Bytes { bytes: webm_bytes };
                    return MessagePart::Sticker(sticker);
                }
                Err(error) => {
                    resolved.context.record_diagnostic(
                        PipelineDiagnosticKind::MediaFailed,
                        format!("gif to webm transcode failed: {error}"),
                    );
                }
            }
        }

        let webp_span = timer.span();
        let webp = transcode_cache::cached(bytes, TranscodeKind::StickerWebp, "", || {
            transcode::transcode_to_sticker_webp_blocking(bytes.to_vec())
        })
        .await;
        webp_span.end_bucket("enrich.transcode");
        match webp {
            Ok(webp_bytes) => {
                sticker.source = MediaSource::Bytes { bytes: webp_bytes };
            }
            Err(error) => {
                resolved.context.record_diagnostic(
                    PipelineDiagnosticKind::MediaFailed,
                    format!("sticker webp transcode failed: {error}"),
                );
            }
        }
        MessagePart::Sticker(sticker)
    }

    async fn expand_forward(
        &self,
        endpoint: &Endpoint,
        mut forward: ForwardPart,
    ) -> Result<(ForwardPart, super::normalize::InlineMediaAdmission), OneBotForwardEnrichmentError>
    {
        if !forward.items.is_empty() {
            return Ok((forward, Default::default()));
        }
        let Some(source_id) = forward.source_id.clone() else {
            // Items are empty (early return above) AND there is no id to fetch by: the normalizer
            // found no usable inline nodes either, so nothing is recoverable. Surface it as an
            // enrichment failure — the caller keeps the bare "[合并消息]" fallback but records a
            // diagnostic, so the content loss is never silent.
            return Err(OneBotForwardEnrichmentError {
                forward: forward.clone(),
                source: OneBotForwardEnrichmentErrorKind::MissingSourceId,
            });
        };

        let messages = self
            .client
            .get_forward_messages(endpoint, &source_id)
            .await
            .map_err(|source| OneBotForwardEnrichmentError {
                forward: forward.clone(),
                source: OneBotForwardEnrichmentErrorKind::Client(source),
            })?;
        let mut normalizer = OneBotNormalizer::new(endpoint.clone());
        if let Some(budgets) = self.client.inbound_media_budgets(endpoint).await {
            normalizer = normalizer.with_inbound_media_budget(budgets);
        }
        let mut items = Vec::with_capacity(messages.len());

        for message in messages {
            items.push(
                normalizer
                    .normalize_message_event(message)
                    .map_err(|source| OneBotForwardEnrichmentError {
                        forward: forward.clone(),
                        source: OneBotForwardEnrichmentErrorKind::Normalize(source),
                    })?,
            );
        }

        forward.items = items;
        // The nodes just materialized bypassed ingest admission (they did not exist yet); run the
        // same sweep so their inline bytes are budgeted for the rest of this lane job's lifetime.
        let mut admission = super::normalize::InlineMediaAdmission::default();
        for item in &mut forward.items {
            admission.merge(normalizer.admit_inline_media(&mut item.parts));
        }
        Ok((forward, admission))
    }

    async fn enrich_mention(
        &self,
        chat_key: &RemoteChatKey,
        mut text: TextPart,
        resolved: &mut ResolvedMessage,
    ) -> TextPart {
        let Some(target) = mention_without_display_name(&text) else {
            return text;
        };
        if chat_key.peer_type != PeerType::Group {
            return text;
        }

        match self
            .client
            .get_group_member_display_name(&chat_key.endpoint, &chat_key.remote_id, &target)
            .await
        {
            Ok(display_name) if !display_name.is_empty() => {
                text.text = format!("@{display_name}");
                if let Some(TextSemantic::Mention { target }) = &mut text.semantic {
                    target.display_name = Some(display_name);
                }
                text
            }
            Ok(_) => text,
            Err(error) => {
                resolved.context.record_diagnostic(
                    PipelineDiagnosticKind::EnrichmentFailed,
                    format!("failed to resolve OneBot mention {target}: {error}"),
                );
                text
            }
        }
    }
}

fn mention_without_display_name(text: &TextPart) -> Option<String> {
    match &text.semantic {
        Some(TextSemantic::Mention { target }) if target.display_name.is_none() => {
            Some(target.remote_id.clone())
        }
        _ => None,
    }
}

// --- Media client trait ---

pub trait OneBotMediaClient: Send + Sync {
    /// `declared_size` is the byte size the inbound segment declared (NapCat's `file_size`), used
    /// by the API-path downloader as a completeness gate for File/Video: NapCat answers get_file
    /// while it is STILL caching the media from Tencent's servers, so a shorter-than-declared body
    /// means "not ready yet", not "done" (see `media_not_ready_retry_delays`). The direct `Url`
    /// fetch path is deliberately NOT gated: there is no get_* retry semantic to attach to (the
    /// url either serves the whole object or errors), and QQ group files — the observed truncation
    /// source — arrive as `PlatformFile`, not `Url`.
    fn download_media<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        source: &'a MediaSource,
        kind: MediaKind,
        declared_size: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, OneBotMediaClientError>> + Send + 'a>>;

    /// The per-download byte cap, so a caller can short-circuit a media whose DECLARED size already
    /// exceeds it (e.g. a OneBot segment reporting `file_size`) — degrading to a placeholder before
    /// issuing a fetch that would arrive as an oversized inline frame and tear down the WS. Defaults
    /// to no cap so no-op/test clients never reject.
    fn max_download_bytes(&self) -> u64 {
        u64::MAX
    }

    /// The declared-size cap for media resolved through the OneBot get_* APIs (a
    /// [`MediaSource::PlatformFile`]), whose base64 response arrives as a SINGLE inbound WS frame —
    /// so the binding constraint is the WS frame limit, not the HTTP download cap. Defaults to
    /// [`Self::max_download_bytes`]; [`OneBotMediaDownloader`] derives the tighter frame-bound
    /// value.
    fn max_api_download_bytes(&self) -> u64 {
        self.max_download_bytes()
    }
}

impl<T: OneBotMediaClient + ?Sized> OneBotMediaClient for Arc<T> {
    fn download_media<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        source: &'a MediaSource,
        kind: MediaKind,
        declared_size: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, OneBotMediaClientError>> + Send + 'a>> {
        self.as_ref()
            .download_media(endpoint, source, kind, declared_size)
    }

    fn max_download_bytes(&self) -> u64 {
        self.as_ref().max_download_bytes()
    }

    // Forward explicitly: the trait default would resolve against the Arc's own
    // `max_download_bytes` and silently drop an inner override.
    fn max_api_download_bytes(&self) -> u64 {
        self.as_ref().max_api_download_bytes()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct NoOpMediaClient;

impl OneBotMediaClient for NoOpMediaClient {
    fn download_media<'a>(
        &'a self,
        _endpoint: &'a Endpoint,
        _source: &'a MediaSource,
        _kind: MediaKind,
        _declared_size: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, OneBotMediaClientError>> + Send + 'a>> {
        Box::pin(async { Err(OneBotMediaClientError::new("no media client configured")) })
    }
}

/// Default per-download byte cap for OneBot CDN media (images/video/files/voice). Matches the
/// Telegram media tier; bounds the buffer a single `fetch_url` can accumulate so a length-lying
/// or oversized remote body cannot OOM the bridge.
pub const DEFAULT_ONEBOT_MEDIA_MAX_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone)]
pub struct OneBotMediaDownloader<C> {
    registry: OneBotEndpointRegistry<C>,
    /// The SSRF-guarded HTTP client, always built internally by [`Self::new`] from the
    /// [`SsrfPolicy`] — never injected — so a caller cannot pass an unguarded client and silently
    /// drop the hostname-DNS / redirect-to-private screening it carries.
    http: reqwest::Client,
    /// Per-download byte cap enforced by the shared guarded fetch (Content-Length pre-check +
    /// streaming accumulator).
    max_bytes: usize,
    /// Decoded-byte cap for media resolved through the get_* APIs, whose base64 response arrives
    /// as a SINGLE inbound WS frame: `min(max_bytes, ws frame limit * 3/4)`. Config guarantees
    /// frame <= message, so the frame limit is the binding WS constraint; 3/4 inverts the ~4/3
    /// base64 expansion (see the inline pre-check in `download_via_api`).
    max_api_bytes: usize,
    /// The SSRF screening policy (master switch + CIDR allowlist). Drives the shared guarded
    /// fetch's entry IP-literal guard; mirrors the avatar fetcher.
    ssrf: SsrfPolicy,
    /// The media-not-ready backoff schedule, derived once from the configured wait budget (see
    /// [`media_not_ready_retry_delays`]).
    media_not_ready_delays: Vec<std::time::Duration>,
}

impl<C> OneBotMediaDownloader<C> {
    /// The HTTP client is ALWAYS the SSRF-guarded one (built here from the [`SsrfPolicy`]),
    /// making "guarded" a structural invariant rather than a caller convention: the hostname-DNS
    /// and redirect-to-private screening live in that client, while the entry IP-literal guard and
    /// byte cap live in `crate::services::guarded_fetch_to_vec` and apply regardless.
    pub fn new(
        registry: OneBotEndpointRegistry<C>,
        max_bytes: usize,
        ws_limits: OneBotWsLimits,
        policy: SsrfPolicy,
        media_not_ready_max_wait: std::time::Duration,
    ) -> Self {
        // `/ 4 * 3` is the exact inverse of base64's `4 * ceil(n / 3)` growth for a 4-divisible
        // frame limit (and conservatively floors otherwise), so a fetch admitted by this cap
        // cannot yield a get_* response frame the WS limit would reject.
        let max_api_bytes = max_bytes.min(ws_limits.max_frame_bytes / 4 * 3);
        Self {
            registry,
            http: crate::services::build_ssrf_guarded_http_client(policy.clone()),
            max_bytes,
            max_api_bytes,
            ssrf: policy,
            media_not_ready_delays: media_not_ready_retry_delays(media_not_ready_max_wait),
        }
    }
}

fn is_http_url(value: &str) -> bool {
    value.starts_with("http://") || value.starts_with("https://")
}

/// When a declared media size exceeds the cap applicable to its source, the reason to record in
/// the pipeline diagnostic; `None` when the fetch may proceed. A `PlatformFile` resolves through
/// the OneBot get_* APIs whose base64 response arrives as ONE inbound WS frame, so it is held to
/// the frame-derived API cap; a `Url` is fetched directly over HTTP, where only the plain download
/// cap applies. Already-resident `Bytes` are capped later on their actual length, not here.
///
/// KNOWN TRADE-OFF for QQ videos: the declared size describes the sender's ORIGINAL while the
/// fetched bytes are a server-transcoded variant, so an over-cap original whose variant would
/// fit is rejected here without ever reaching the structural gate. This stays deliberate: the
/// declared size is the ONLY number available BEFORE the request, an oversized inline-base64
/// response tears down the whole WS connection (frame-limit violation, seen live 2026-06-22) —
/// checking after receipt is too late — and variants average ~1.9x the original, so the original
/// underestimates the frame risk. Revisit once the get_file `file_size` recon (logged in
/// `download_via_api`) establishes a trustworthy pre-download variant size.
fn declared_size_over_cap<M: OneBotMediaClient>(
    media_client: &M,
    source: &MediaSource,
    declared: u64,
) -> Option<String> {
    match source {
        MediaSource::PlatformFile { .. } => {
            let cap = media_client.max_api_download_bytes();
            (declared > cap).then(|| {
                format!(
                    "declared size {declared} exceeds the API download cap {cap}, which is bound \
                     by the inbound WS frame limit — to bridge larger media, raise `[http.onebot]` \
                     `ws_max_frame_bytes`/`ws_max_message_bytes` alongside \
                     `media_max_download_bytes`"
                )
            })
        }
        MediaSource::Url(_) => {
            let cap = media_client.max_download_bytes();
            (declared > cap)
                .then(|| format!("declared size {declared} exceeds the download cap {cap}"))
        }
        MediaSource::Bytes { .. } => None,
    }
}

/// User-visible placeholder for a remote media we could not download. Degrading to readable text
/// keeps the message useful AND — crucially — stops an un-fetchable platform-file reference from
/// reaching delivery, where it would fail a SECOND time ("must be downloaded or converted"). We say
/// 下载 since the failure is the download from the remote (matching the Telegram-side enricher's
/// `[图片下载失败]`). `pub(super)`: the normalizer's inline-media admission degrades to the SAME
/// parts so an over-budget inline media reads identically to an over-cap download.
pub(super) fn media_download_failure_part(kind: MediaKind) -> MessagePart {
    download_failure_part(match kind {
        MediaKind::Image => "[图片下载失败]",
        MediaKind::Animation => "[动图下载失败]",
        MediaKind::Video => "[视频下载失败]",
        MediaKind::Voice | MediaKind::Audio => "[语音下载失败]",
        MediaKind::File => "[文件下载失败]",
    })
}

pub(super) fn download_failure_part(text: &str) -> MessagePart {
    MessagePart::Unsupported(UnsupportedPart {
        label: "remote media download failed".to_owned(),
        fallback: vec![TextPart::plain(text)],
    })
}

/// NapCat answers the get_* file APIs from its local cache even while it is STILL transferring the
/// media from Tencent's servers, so a response can carry not-yet-complete content. Two "media not
/// ready" shapes trigger a retry of the same get_* call:
///  - a Video whose bytes are a still IMAGE: get_file returns the cover thumbnail until the video
///    finishes caching, then the real bytes;
///  - a File/Video whose bytes are SHORTER than the segment's declared size: NapCat hands out the
///    partially-cached file as-is (observed live: a 9.68MB group file bridged as 36.9KB, with a
///    435ms "download" that could not have carried 9.68MB).
///
/// Default total wait budget for that retry loop, overridable via `[http.onebot]`
/// `media_not_ready_max_wait_secs`. Media enrichment runs on the chat's serial delivery lane, so
/// the budget bounds the lane's worst-case stall at the backoff sum plus the API round trips — and
/// only a transfer whose byte count keeps GROWING between polls rides the budget out; a frozen one
/// bails early (see the stall bail in `download_via_api`), which is what makes a generous default
/// safe for the lane.
pub const DEFAULT_ONEBOT_MEDIA_NOT_READY_MAX_WAIT: std::time::Duration =
    std::time::Duration::from_secs(60);

/// Backoff ramp for the media-not-ready retry loop. The first delay stays short so the common
/// case — a small video ready on the second call — is not slowed; the tail grows toward the
/// plateau that suits multi-MB group files taking NapCat that order of time to cache.
const MEDIA_NOT_READY_DELAY_RAMP: [std::time::Duration; 5] = [
    std::time::Duration::from_millis(1500),
    std::time::Duration::from_millis(3000),
    std::time::Duration::from_millis(5000),
    std::time::Duration::from_millis(8000),
    std::time::Duration::from_millis(12000),
];

/// The backoff schedule the media-not-ready retry loop follows for a total wait budget: the ramp,
/// then its last value flat, for as long as the CUMULATIVE sleep stays within `max_wait`. A hop
/// landing exactly on the budget is kept; a budget below the first hop yields zero retries — the
/// budget is a hard upper bound on the lane stall, never overshot by a final hop.
fn media_not_ready_retry_delays(max_wait: std::time::Duration) -> Vec<std::time::Duration> {
    let plateau = MEDIA_NOT_READY_DELAY_RAMP[MEDIA_NOT_READY_DELAY_RAMP.len() - 1];
    let mut delays = Vec::new();
    let mut total = std::time::Duration::ZERO;
    loop {
        let next = MEDIA_NOT_READY_DELAY_RAMP
            .get(delays.len())
            .copied()
            .unwrap_or(plateau);
        if total + next > max_wait {
            return delays;
        }
        total += next;
        delays.push(next);
    }
}

/// A CDN media url fetch retries this many extra times on a TRANSIENT failure (transport hiccup, 5xx,
/// or a not-yet-propagated 404/408/425/429). 2 retries => 3 attempts total. The QQ media failures we
/// observed live were all transient (the same url returned 200 within seconds), so a small bounded
/// retry recovers them without the complexity of a get_image fallback.
const MEDIA_FETCH_MAX_RETRIES: u32 = 2;
/// Consecutive no-growth polls before the media-not-ready loop declares a short-of-declared
/// transfer stalled and bails early (instead of riding out `media_not_ready_max_wait_secs`). Set
/// above the strict minimum so a peer that briefly pauses mid-transfer — an rkey renewal, a source
/// re-upload — gets a chance to resume before we give up: with the default backoff ramp this is
/// ~30s of frozen bytes for a thumbnail-first video / ~18s for a file, still well under the wait
/// budget so a truly dead transfer never blocks the chat's serial lane for the full budget. A
/// frozen transfer still bails here (not at budget exhaustion) as long as the freeze leaves at
/// least this many delay steps in the ramp.
const MEDIA_STALL_NO_GROWTH_INTERVALS: usize = 4;
/// Base backoff between media-fetch retries, multiplied by the attempt number (700ms, then 1400ms) so
/// a brief CDN/egress hiccup has time to clear without stalling delivery for long.
const MEDIA_FETCH_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_millis(700);

/// True when the bytes are a still-image container (PNG/JPEG/GIF/WEBP/BMP). Used to detect when a
/// "video" download is actually the cover thumbnail NapCat returned in place of the real video.
fn bytes_are_image(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x89, b'P', b'N', b'G'])
        || bytes.starts_with(&[0xFF, 0xD8, 0xFF])
        || bytes.starts_with(b"GIF87a")
        || bytes.starts_with(b"GIF89a")
        || (bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP")
        || bytes.starts_with(b"BM")
}

impl<C> OneBotMediaClient for OneBotMediaDownloader<C>
where
    C: OneBotSendMsgClient + OneBotMediaFileClient + Clone + Send + Sync,
{
    fn download_media<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        source: &'a MediaSource,
        kind: MediaKind,
        declared_size: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, OneBotMediaClientError>> + Send + 'a>> {
        Box::pin(async move {
            match source {
                MediaSource::Bytes { bytes } => Ok(bytes.clone()),
                // A CDN url is fetched directly over HTTP. The OneBot get_* APIs cannot resolve a
                // url, and NapCat does not reliably inline the bytes as base64 — HTTP is the robust
                // path for url media. No declared-size gate here (see the trait method's doc).
                MediaSource::Url(url) => self.fetch_url(url).await,
                // A platform cache id is resolved through the OneBot file APIs (get_image/...).
                MediaSource::PlatformFile { id } => {
                    self.download_via_api(endpoint, id, kind, declared_size)
                        .await
                }
            }
        })
    }

    fn max_download_bytes(&self) -> u64 {
        self.max_bytes as u64
    }

    fn max_api_download_bytes(&self) -> u64 {
        self.max_api_bytes as u64
    }
}

impl<C> OneBotMediaDownloader<C>
where
    C: OneBotSendMsgClient + OneBotMediaFileClient + Clone + Send + Sync,
{
    async fn download_via_api(
        &self,
        endpoint: &Endpoint,
        file_ref: &str,
        kind: MediaKind,
        declared_size: Option<u64>,
    ) -> Result<Vec<u8>, OneBotMediaClientError> {
        let Some(sender) = self.registry.sender_for_endpoint(endpoint).await else {
            return Err(OneBotMediaClientError::new(format!(
                "endpoint {endpoint} is not connected"
            )));
        };

        let mut attempt = 0usize;
        // "video" vs "file" for the not-ready diagnostics below. Those messages only fire for the
        // short-of-declared and incomplete-MP4 shapes, which are gated to Video|File, so "file" is
        // the right default for every other kind that never reaches them.
        let media_noun = if kind == MediaKind::Video {
            "video"
        } else {
            "file"
        };
        // Progress tracking for the not-ready shapes (short-of-declared / incomplete MP4): the
        // byte count seen at the previous not-ready observation, and how many consecutive polls
        // it failed to grow. `MEDIA_STALL_NO_GROWTH_INTERVALS` no-growth intervals mean the
        // peer-side transfer has stalled — bailing then (rather than riding out the rest of the
        // budget) keeps a dead transfer from stalling the chat's serial lane, while the threshold
        // is set high enough to let a peer that briefly pauses mid-transfer resume first.
        // Thumbnails are exempt: a cover frame never grows by design.
        let mut last_not_ready_len: Option<usize> = None;
        let mut stalled_intervals = 0usize;
        loop {
            let file_info = match kind {
                // Animation is unreachable here today (the enricher promotes Image→Animation only
                // AFTER the bytes are downloaded), but on the remote platforms an animation IS an
                // image, so the image API is its correct fetch path.
                MediaKind::Image | MediaKind::Animation => {
                    sender
                        .client()
                        .get_media_file(GetImage {
                            file: file_ref.to_owned(),
                            file_id: file_ref.to_owned(),
                            emoji_id: None,
                        })
                        .await
                }
                MediaKind::Voice | MediaKind::Audio => {
                    let out_format = match endpoint.im_type {
                        ImType::Qq => "wav",
                        ImType::WeChat => "ogg",
                    };
                    sender
                        .client()
                        .get_record_file(GetRecord {
                            file: file_ref.to_owned(),
                            out_format: out_format.to_owned(),
                        })
                        .await
                }
                MediaKind::Video | MediaKind::File => {
                    sender
                        .client()
                        .get_media_file(GetFile {
                            file: file_ref.to_owned(),
                            file_id: file_ref.to_owned(),
                        })
                        .await
                }
            }
            .map_err(|e| OneBotMediaClientError::new(format!("OneBot API failed: {e}")))?;

            // base64 is the real media bytes; an http url (NapCat `enableLocalFile2Url`) is the
            // fallback, fetched over the SSRF-guarded client. We deliberately do NOT read a local
            // filesystem path named by the OneBot peer (LFI/SSRF risk; the bridge runs as a separate
            // process from NapCat).
            // Cap the inline base64 BEFORE decoding: the decoded bytes are ~3/4 of the base64 string,
            // so a string longer than max_bytes*4/3 would decode past the cap. Mirrors the http path's
            // Content-Length pre-check and bounds the second (decoded) allocation; an over-cap inline
            // payload degrades to a placeholder instead of being materialized in memory.
            if let Some(b64) = file_info.base64.as_deref()
                && (b64.len() as u64) > self.max_bytes.saturating_mul(4).div_ceil(3) as u64
            {
                return Err(OneBotMediaClientError::new(format!(
                    "inline base64 media is too large (~{} decoded bytes > cap {})",
                    b64.len() / 4 * 3,
                    self.max_bytes
                )));
            }
            let bytes = if let Some(bytes) = file_info
                .base64
                .as_deref()
                .and_then(|b| base64::prelude::BASE64_STANDARD.decode(b).ok())
            {
                bytes
            } else if let Some(url) = file_info
                .url
                .as_deref()
                .filter(|u| is_http_url(u))
                .or_else(|| is_http_url(&file_info.file).then_some(file_info.file.as_str()))
            {
                self.fetch_url(url).await?
            } else {
                return Err(OneBotMediaClientError::new(format!(
                    "OneBot file info has no base64 data and no fetchable http url (file: {}) — \
                     enable NapCat's `enableLocalFile2Url` so get_file returns a downloadable url",
                    file_info.file
                )));
            };

            // NapCat's get_file response carries its own file_size whose semantics are
            // undocumented (final variant size? current cache size? original metadata?). Log it
            // against the segment-declared size and the fetched bytes: if live data shows it is
            // the final VARIANT size, it can replace the structural completeness gate below with
            // a plain size comparison. Recon only — no behavior depends on it yet.
            if matches!(kind, MediaKind::Video | MediaKind::File)
                && let Some(reported) = file_info.file_size.as_deref()
            {
                log::debug!(
                    "onebot get_file reports file_size={reported} (segment declared \
                     {declared_size:?}, fetched {} bytes)",
                    bytes.len()
                );
            }

            // Media-not-ready detection (see media_not_ready_retry_delays): a video whose bytes
            // are the cover THUMBNAIL, a QQ video that is a structurally incomplete MP4, or a
            // File/Video shorter than its declared size (a partially cached file served
            // mid-download). Voice/Audio are exempt — get_record returns TRANSCODED audio whose
            // length never matches the declared size — as is Image, whose get_image may serve a
            // CDN variant of a different size. The thumbnail check runs FIRST: a thumbnail is
            // usually also short of the declared video size, and on exhaustion it must keep the
            // thumbnail semantics below, not the truncation failure.
            let video_thumbnail = kind == MediaKind::Video && bytes_are_image(&bytes);
            // QQ serves a server-TRANSCODED variant of group videos while the metadata declares
            // the sender's ORIGINAL size, so for QQ videos structure — not declared size —
            // decides completeness in BOTH directions: a complete flat MP4 is delivered even
            // when shorter than declared (live-verified good videos sat at 87%/96% of declared),
            // and an incomplete/unprovable MP4 keeps waiting even when longer than declared (a
            // partial download of a 2x variant crosses the declared size while still broken).
            // Non-BMFF bytes keep the declared-size heuristic. Scoped to Qq until WeChat shows
            // the same original-vs-variant mismatch (its segments carry no file_size today).
            let mp4_state =
                (!video_thumbnail && kind == MediaKind::Video && endpoint.im_type == ImType::Qq)
                    .then(|| mp4::inspect_mp4(&bytes));
            if mp4_state == Some(mp4::Mp4State::CompleteFlat) {
                if declared_size.is_some_and(|declared| (bytes.len() as u64) < declared) {
                    log::debug!(
                        "onebot video is a complete MP4 below its declared size ({} < \
                         {declared_size:?}); delivering the transcoded variant",
                        bytes.len(),
                    );
                }
                return Ok(bytes);
            }
            let mp4_incomplete = matches!(
                mp4_state,
                Some(mp4::Mp4State::IncompleteFlat | mp4::Mp4State::AmbiguousBmff)
            );
            let short_of_declared = matches!(kind, MediaKind::Video | MediaKind::File)
                .then_some(declared_size)
                .flatten()
                .filter(|declared| (bytes.len() as u64) < *declared);
            if video_thumbnail || mp4_incomplete || short_of_declared.is_some() {
                // Stall bail (short-of-declared / incomplete-MP4 only; a thumbnail is handled by
                // exhaustion below). A byte count that shrinks is no more alive than a frozen one
                // — the peer likely restarted its transfer — so it counts as a no-growth interval
                // too.
                if !video_thumbnail {
                    if last_not_ready_len.is_some_and(|prev| bytes.len() <= prev) {
                        stalled_intervals += 1;
                        if stalled_intervals >= MEDIA_STALL_NO_GROWTH_INTERVALS {
                            // Structural wording wins over the size mismatch: for a QQ video the
                            // declared size describes the original, so quoting it would mislead.
                            return Err(OneBotMediaClientError::new(match short_of_declared {
                                Some(declared) if !mp4_incomplete => format!(
                                    "OneBot {media_noun} transfer looks stalled on the peer side \
                                     (stuck at {} \
                                     of {declared} declared bytes); the peer-side download may \
                                     have failed — re-forwarding may help once it recovers",
                                    bytes.len(),
                                ),
                                _ => format!(
                                    "OneBot {media_noun} transfer looks stalled on the peer side \
                                     (stuck at {} bytes and the MP4 is still structurally \
                                     incomplete); the peer-side download may have failed — \
                                     re-forwarding may help once it recovers",
                                    bytes.len(),
                                ),
                            }));
                        }
                    } else {
                        stalled_intervals = 0;
                    }
                    last_not_ready_len = Some(bytes.len());
                }
                if let Some(delay) = self.media_not_ready_delays.get(attempt) {
                    attempt += 1;
                    log::debug!(
                        "onebot media not ready ({}); retry {attempt}/{}",
                        if video_thumbnail {
                            "video returned its thumbnail".to_owned()
                        } else if mp4_incomplete {
                            format!(
                                // The verdict is logged so a class-level shift (e.g. the QQ
                                // transcoder switching to fragmented MP4 => every video turns
                                // AmbiguousBmff) is immediately visible in prod logs.
                                "the video MP4 is not provably complete ({:?}; got {} bytes)",
                                mp4_state.expect("mp4_incomplete implies an inspected state"),
                                bytes.len()
                            )
                        } else {
                            format!(
                                "bytes short of the declared size (got {} of {})",
                                bytes.len(),
                                short_of_declared.unwrap_or_default()
                            )
                        },
                        self.media_not_ready_delays.len()
                    );
                    // Release BOTH resident representations (decoded bytes + the response with
                    // its inline base64) before parking on the backoff: a cap-sized payload held
                    // across a 1.5-12s sleep per waiting chat multiplies into real memory
                    // pressure under concurrent not-ready videos.
                    drop(bytes);
                    drop(file_info);
                    tokio::time::sleep(*delay).await;
                    continue;
                }
                // Budget exhausted. The shapes deliberately diverge: a thumbnail is still USEFUL
                // — hand it back and let the enricher degrade the part to a photo preview of the
                // cover frame — while truncated/incomplete bytes are NOT: never deliver a
                // silently-cut file as if it were complete. Reaching here means the transfer was
                // still growing (a frozen one bailed early above), so the wording points at the
                // wait budget rather than a dead peer transfer.
                if !video_thumbnail && mp4_incomplete {
                    return Err(OneBotMediaClientError::new(format!(
                        "OneBot {media_noun} is still caching on the peer side (grew to {} bytes \
                         but the MP4 is still structurally incomplete within the wait budget); \
                         re-forward the message once it finishes",
                        bytes.len(),
                    )));
                }
                if !video_thumbnail && let Some(declared) = short_of_declared {
                    return Err(OneBotMediaClientError::new(format!(
                        "OneBot {media_noun} is still caching on the peer side (grew to {} of \
                         {declared} \
                         declared bytes within the wait budget); re-forward the message once it \
                         finishes",
                        bytes.len(),
                    )));
                }
            } else if declared_size.is_some_and(|declared| (bytes.len() as u64) > declared)
                && matches!(kind, MediaKind::Video | MediaKind::File)
            {
                // Longer than declared is not truncation (a stale/rounded declared size); the
                // actual bytes win — worth a trace for correlating declared-size oddities.
                log::debug!(
                    "onebot media longer than declared ({} > {:?} bytes); delivering actual bytes",
                    bytes.len(),
                    declared_size,
                );
            }

            return Ok(bytes);
        }
    }

    /// Fetch a CDN media url over the SSRF-guarded client. Delegates to the shared guarded fetch
    /// (entry-URL IP-literal guard + Content-Length pre-check + streaming byte cap) so the OneBot
    /// media path has the same protection as the avatar path — an `http://127.0.0.1/...` url from
    /// an untrusted or misconfigured OneBot peer is rejected, and a body cannot OOM the bridge.
    async fn fetch_url(&self, url: &str) -> Result<Vec<u8>, OneBotMediaClientError> {
        let mut attempt = 0u32;
        loop {
            match crate::services::guarded_fetch_to_vec(&self.http, url, self.max_bytes, &self.ssrf)
                .await
            {
                Ok(bytes) => return Ok(bytes),
                // Retry only TRANSIENT failures: QQ CDN edges 404 a freshly-sent image until it
                // propagates, and the container's egress occasionally drops a request — both recover
                // on a retry (verified live: the same urls returned 200 moments later). Permanent
                // failures (bad/blocked url, oversized body, 4xx client error) are not retried, so we
                // neither re-download an over-cap body nor stall before degrading to a placeholder.
                Err(error) if error.retryable && attempt < MEDIA_FETCH_MAX_RETRIES => {
                    attempt += 1;
                    log::debug!(
                        "onebot media fetch failed ({error}); retry {attempt}/{MEDIA_FETCH_MAX_RETRIES} for {url}"
                    );
                    tokio::time::sleep(MEDIA_FETCH_RETRY_BACKOFF * attempt).await;
                }
                Err(error) => {
                    return Err(OneBotMediaClientError::new(format!(
                        "media HTTP download failed: {error}"
                    )));
                }
            }
        }
    }
}

pub trait OneBotMediaFileClient: Send + Sync {
    fn get_media_file<
        'a,
        A: crate::adapters::onebot::protocol::ApiAction<Response = FileInfo> + Send + 'a,
    >(
        &'a self,
        action: A,
    ) -> Pin<Box<dyn Future<Output = Result<FileInfo, OneBotMediaClientError>> + Send + 'a>>;

    fn get_record_file<'a>(
        &'a self,
        action: GetRecord,
    ) -> Pin<Box<dyn Future<Output = Result<FileInfo, OneBotMediaClientError>> + Send + 'a>>;
}

impl OneBotMediaFileClient for OneBotEndpointClient {
    fn get_media_file<
        'a,
        A: crate::adapters::onebot::protocol::ApiAction<Response = FileInfo> + Send + 'a,
    >(
        &'a self,
        action: A,
    ) -> Pin<Box<dyn Future<Output = Result<FileInfo, OneBotMediaClientError>> + Send + 'a>> {
        Box::pin(async move {
            self.call(action)
                .await
                .map_err(|e| OneBotMediaClientError::new(e.to_string()))
        })
    }

    fn get_record_file<'a>(
        &'a self,
        action: GetRecord,
    ) -> Pin<Box<dyn Future<Output = Result<FileInfo, OneBotMediaClientError>> + Send + 'a>> {
        Box::pin(async move {
            self.call(action)
                .await
                .map_err(|e| OneBotMediaClientError::new(e.to_string()))
        })
    }
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
#[error("{message}")]
pub struct OneBotMediaClientError {
    pub message: String,
}

impl OneBotMediaClientError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

// --- Forward / group member client traits ---

pub trait OneBotForwardClient: Send + Sync {
    fn get_forward_messages<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        message_id: &'a str,
    ) -> Pin<
        Box<dyn Future<Output = Result<Vec<MessageEvent>, OneBotForwardClientError>> + Send + 'a>,
    >;

    /// The endpoint's budget group, so lazy forward expansion can run the SAME inline-media
    /// admission the normalizer applies at ingest — `get_forward_msg` nodes are the one path that
    /// materializes inline base64 bytes after ingest admission has already run. Defaults to
    /// `None` (unbudgeted; test fakes), which admits everything.
    fn inbound_media_budgets<'a>(
        &'a self,
        endpoint: &'a Endpoint,
    ) -> Pin<Box<dyn Future<Output = Option<super::endpoint::EndpointBudgets>> + Send + 'a>> {
        let _ = endpoint;
        Box::pin(async { None })
    }
}

pub trait OneBotGroupMemberClient: Send + Sync {
    fn get_group_member_display_name<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        group_id: &'a str,
        user_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, OneBotGroupMemberClientError>> + Send + 'a>>;
}

impl<C> OneBotForwardClient for OneBotEndpointRegistry<C>
where
    C: OneBotSendMsgClient + OneBotForwardMsgClient + Clone + Send + Sync,
{
    fn get_forward_messages<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        message_id: &'a str,
    ) -> Pin<
        Box<dyn Future<Output = Result<Vec<MessageEvent>, OneBotForwardClientError>> + Send + 'a>,
    > {
        Box::pin(async move {
            let Some(sender) = self.sender_for_endpoint(endpoint).await else {
                return Err(OneBotForwardClientError::new(format!(
                    "OneBot endpoint {endpoint} is not connected"
                )));
            };
            sender
                .client()
                .get_forward_msg(GetForwardMsg {
                    message_id: message_id.to_owned(),
                })
                .await
        })
    }

    fn inbound_media_budgets<'a>(
        &'a self,
        endpoint: &'a Endpoint,
    ) -> Pin<Box<dyn Future<Output = Option<super::endpoint::EndpointBudgets>> + Send + 'a>> {
        // `budgets_for` get-or-creates against the registry's weak map, so the group here is the
        // same one the normalizer charges at ingest.
        Box::pin(async move { Some(self.budgets_for(endpoint).await) })
    }
}

impl<C> OneBotGroupMemberClient for OneBotEndpointRegistry<C>
where
    C: OneBotSendMsgClient + OneBotGroupMemberInfoClient + Clone + Send + Sync,
{
    fn get_group_member_display_name<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        group_id: &'a str,
        user_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, OneBotGroupMemberClientError>> + Send + 'a>>
    {
        Box::pin(async move {
            let Some(sender) = self.sender_for_endpoint(endpoint).await else {
                return Err(OneBotGroupMemberClientError::new(format!(
                    "OneBot endpoint {endpoint} is not connected"
                )));
            };
            sender
                .client()
                .get_group_member_info(GetGroupMemberInfo {
                    group_id: group_id.to_owned(),
                    user_id: user_id.to_owned(),
                    no_cache: true,
                })
                .await
                .map(|member| member.display_name())
        })
    }
}

pub trait OneBotForwardMsgClient: Send + Sync {
    fn get_forward_msg<'a>(
        &'a self,
        action: GetForwardMsg,
    ) -> Pin<
        Box<dyn Future<Output = Result<Vec<MessageEvent>, OneBotForwardClientError>> + Send + 'a>,
    >;
}

pub trait OneBotGroupMemberInfoClient: Send + Sync {
    fn get_group_member_info<'a>(
        &'a self,
        action: GetGroupMemberInfo,
    ) -> Pin<
        Box<dyn Future<Output = Result<GroupMemberInfo, OneBotGroupMemberClientError>> + Send + 'a>,
    >;
}

impl OneBotForwardMsgClient for OneBotEndpointClient {
    fn get_forward_msg<'a>(
        &'a self,
        action: GetForwardMsg,
    ) -> Pin<
        Box<dyn Future<Output = Result<Vec<MessageEvent>, OneBotForwardClientError>> + Send + 'a>,
    > {
        Box::pin(async move {
            self.call(action)
                .await
                .map(|response| response.messages)
                .map_err(|error| OneBotForwardClientError::new(error.to_string()))
        })
    }
}

impl OneBotGroupMemberInfoClient for OneBotEndpointClient {
    fn get_group_member_info<'a>(
        &'a self,
        action: GetGroupMemberInfo,
    ) -> Pin<
        Box<dyn Future<Output = Result<GroupMemberInfo, OneBotGroupMemberClientError>> + Send + 'a>,
    > {
        Box::pin(async move {
            self.call(action)
                .await
                .map_err(|error| OneBotGroupMemberClientError::new(error.to_string()))
        })
    }
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
#[error("{message}")]
pub struct OneBotForwardClientError {
    message: String,
}

impl OneBotForwardClientError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
#[error("{message}")]
pub struct OneBotGroupMemberClientError {
    message: String,
}

impl OneBotGroupMemberClientError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

#[derive(Debug, thiserror::Error, Clone, PartialEq)]
#[error("{source}")]
struct OneBotForwardEnrichmentError {
    forward: ForwardPart,
    source: OneBotForwardEnrichmentErrorKind,
}

#[derive(Debug, thiserror::Error, Clone, PartialEq)]
enum OneBotForwardEnrichmentErrorKind {
    #[error("{0}")]
    Client(OneBotForwardClientError),

    #[error("{0}")]
    Normalize(OneBotNormalizeError),

    #[error("forward has no id and no usable inline content")]
    MissingSourceId,
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use base64::Engine as _;
    use serde_json::Map;

    use super::{
        DEFAULT_ONEBOT_MEDIA_MAX_DOWNLOAD_BYTES, DEFAULT_ONEBOT_MEDIA_NOT_READY_MAX_WAIT, FileInfo,
        GetRecord, MEDIA_STALL_NO_GROWTH_INTERVALS, NoOpMediaClient, OneBotEndpointClient,
        OneBotEndpointRegistry, OneBotForwardClient, OneBotForwardClientError,
        OneBotGroupMemberClient, OneBotGroupMemberClientError, OneBotMediaClient,
        OneBotMediaClientError, OneBotMediaDownloader, OneBotMediaFileClient,
        OneBotMessageEnricher, OneBotWsLimits, media_not_ready_retry_delays,
    };
    use crate::adapters::onebot::protocol::{
        MessageEvent, MessageSegment, MessageSender, SendMsg, SendMsgResponse,
    };
    use crate::adapters::onebot::sender::{OneBotSendError, OneBotSendMsgClient};
    use crate::domain::{
        BridgeDirection, BridgeMessage, DeliveryTarget, DisplayContext, Endpoint, ForwardPart,
        ImType, IngestedMessage, MediaKind, MediaPart, MediaSource, MentionTarget, MessageFlags,
        MessagePart, PeerType, PipelineDiagnosticKind, RemoteChatId, RemoteChatKey, RemotePeerKey,
        ResolvedStage, Sender, SourceChat, SourceMessageRef, StickerPart, TelegramDeliveryTarget,
        TextPart, TextSemantic,
    };
    use crate::services::ResolvedMessageEnricher;
    use crate::services::SsrfPolicy;

    type FakeForwardResponses =
        Arc<Mutex<HashMap<String, Result<Vec<MessageEvent>, OneBotForwardClientError>>>>;
    type FakeMemberResponses =
        Arc<Mutex<HashMap<(String, String), Result<String, OneBotGroupMemberClientError>>>>;
    type FakeMediaResponses = Arc<Mutex<HashMap<String, Result<Vec<u8>, OneBotMediaClientError>>>>;

    #[derive(Clone, Default)]
    struct FakeClient {
        forward_responses: FakeForwardResponses,
        member_names: FakeMemberResponses,
        media_responses: FakeMediaResponses,
        forward_calls: Arc<Mutex<Vec<(Endpoint, String)>>>,
        member_calls: Arc<Mutex<Vec<(Endpoint, String, String)>>>,
        media_calls: Arc<Mutex<Vec<String>>>,
    }

    impl FakeClient {
        fn respond_forward(
            &self,
            message_id: &str,
            response: Result<Vec<MessageEvent>, OneBotForwardClientError>,
        ) {
            self.forward_responses
                .lock()
                .unwrap()
                .insert(message_id.to_owned(), response);
        }

        fn forward_calls(&self) -> Vec<(Endpoint, String)> {
            self.forward_calls.lock().unwrap().clone()
        }

        fn respond_member(
            &self,
            group_id: &str,
            user_id: &str,
            response: Result<String, OneBotGroupMemberClientError>,
        ) {
            self.member_names
                .lock()
                .unwrap()
                .insert((group_id.to_owned(), user_id.to_owned()), response);
        }

        fn member_calls(&self) -> Vec<(Endpoint, String, String)> {
            self.member_calls.lock().unwrap().clone()
        }

        fn respond_media(
            &self,
            source_key: &str,
            response: Result<Vec<u8>, OneBotMediaClientError>,
        ) {
            self.media_responses
                .lock()
                .unwrap()
                .insert(source_key.to_owned(), response);
        }

        fn media_calls(&self) -> Vec<String> {
            self.media_calls.lock().unwrap().clone()
        }
    }

    impl OneBotForwardClient for FakeClient {
        fn get_forward_messages<'a>(
            &'a self,
            endpoint: &'a Endpoint,
            message_id: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Vec<MessageEvent>, OneBotForwardClientError>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.forward_calls
                    .lock()
                    .unwrap()
                    .push((endpoint.clone(), message_id.to_owned()));
                self.forward_responses
                    .lock()
                    .unwrap()
                    .remove(message_id)
                    .unwrap_or_else(|| Err(OneBotForwardClientError::new("missing fake response")))
            })
        }
    }

    impl OneBotGroupMemberClient for FakeClient {
        fn get_group_member_display_name<'a>(
            &'a self,
            endpoint: &'a Endpoint,
            group_id: &'a str,
            user_id: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<String, OneBotGroupMemberClientError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.member_calls.lock().unwrap().push((
                    endpoint.clone(),
                    group_id.to_owned(),
                    user_id.to_owned(),
                ));
                self.member_names
                    .lock()
                    .unwrap()
                    .remove(&(group_id.to_owned(), user_id.to_owned()))
                    .unwrap_or_else(|| {
                        Err(OneBotGroupMemberClientError::new("missing fake member"))
                    })
            })
        }
    }

    impl OneBotMediaClient for FakeClient {
        fn download_media<'a>(
            &'a self,
            _endpoint: &'a Endpoint,
            source: &'a MediaSource,
            _kind: MediaKind,
            _declared_size: Option<u64>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<Vec<u8>, OneBotMediaClientError>>
                    + Send
                    + 'a,
            >,
        > {
            let key = match source {
                MediaSource::Url(url) => url.clone(),
                MediaSource::PlatformFile { id } => id.clone(),
                MediaSource::Bytes { .. } => return Box::pin(async { unreachable!() }),
            };
            Box::pin(async move {
                self.media_calls.lock().unwrap().push(key.clone());
                self.media_responses
                    .lock()
                    .unwrap()
                    .remove(&key)
                    .unwrap_or_else(|| {
                        Err(OneBotMediaClientError::new("missing fake media response"))
                    })
            })
        }
    }

    fn endpoint() -> Endpoint {
        Endpoint::new(ImType::Qq, "10001")
    }

    fn remote_chat() -> RemoteChatKey {
        RemoteChatKey::new(endpoint(), PeerType::Group, "42")
    }

    #[tokio::test]
    async fn media_url_download_rejects_private_ip_literal() {
        // The OneBot media path must reuse the shared entry-URL guard: an IP-literal url from an
        // untrusted/misconfigured OneBot peer is rejected before any connection. For a `Url`
        // source `fetch_url` never touches the registry, so a default one is fine here.
        let downloader = OneBotMediaDownloader::new(
            OneBotEndpointRegistry::<OneBotEndpointClient>::new(),
            DEFAULT_ONEBOT_MEDIA_MAX_DOWNLOAD_BYTES,
            OneBotWsLimits::default(),
            SsrfPolicy::blocking_all(),
            DEFAULT_ONEBOT_MEDIA_NOT_READY_MAX_WAIT,
        );
        let result = downloader
            .download_media(
                &endpoint(),
                &MediaSource::Url("http://127.0.0.1:9/x".to_owned()),
                MediaKind::Image,
                None,
            )
            .await;
        assert!(
            result.is_err(),
            "a private IP literal url must be rejected on the OneBot media path"
        );
    }

    #[tokio::test]
    async fn downloader_derives_api_cap_from_ws_frame_limit() {
        // The API-path cap is min(max_bytes, frame * 3/4): with the default 64 MiB download cap
        // and 16 MiB frame limit the frame binds (12 MiB decoded); with a download cap below the
        // frame-derived bound the download cap binds unchanged.
        let registry = OneBotEndpointRegistry::<OneBotEndpointClient>::new();
        let frame_bound = OneBotMediaDownloader::new(
            registry.clone(),
            64 * 1024 * 1024,
            OneBotWsLimits {
                max_message_bytes: 64 * 1024 * 1024,
                max_frame_bytes: 16 * 1024 * 1024,
            },
            SsrfPolicy::blocking_all(),
            DEFAULT_ONEBOT_MEDIA_NOT_READY_MAX_WAIT,
        );
        assert_eq!(frame_bound.max_download_bytes(), 64 * 1024 * 1024);
        assert_eq!(frame_bound.max_api_download_bytes(), 12 * 1024 * 1024);

        let download_bound = OneBotMediaDownloader::new(
            registry,
            8 * 1024 * 1024,
            OneBotWsLimits {
                max_message_bytes: 64 * 1024 * 1024,
                max_frame_bytes: 16 * 1024 * 1024,
            },
            SsrfPolicy::blocking_all(),
            DEFAULT_ONEBOT_MEDIA_NOT_READY_MAX_WAIT,
        );
        assert_eq!(download_bound.max_api_download_bytes(), 8 * 1024 * 1024);
    }

    fn resolved(parts: Vec<MessagePart>) -> crate::domain::ResolvedMessage {
        let chat = remote_chat();
        let message = BridgeMessage {
            source: SourceMessageRef::Remote {
                chat: chat.clone(),
                msg_id: "900".to_owned(),
            },
            chat: SourceChat::Remote(chat.clone()),
            sender: Sender::remote(
                RemotePeerKey::new(ImType::Qq, PeerType::User, "12345"),
                "Alice",
            ),
            timestamp: 1710000000,
            reply_to: None,
            thread: None,
            parts,
            flags: MessageFlags::default(),
        };

        IngestedMessage::new(BridgeDirection::RemoteToTelegram, message).into_resolved(
            ResolvedStage {
                remote_chat_id: RemoteChatId(1),
                remote_sender_id: None,
                target: DeliveryTarget::Telegram(TelegramDeliveryTarget {
                    chat_id: -100,
                    topic_id: None,
                }),
                reply_to: None,
                display: DisplayContext::default(),
            },
        )
    }

    fn enricher(client: FakeClient) -> OneBotMessageEnricher<FakeClient, FakeClient> {
        OneBotMessageEnricher::new(client.clone(), client)
    }

    fn enricher_no_media(client: FakeClient) -> OneBotMessageEnricher<FakeClient, NoOpMediaClient> {
        OneBotMessageEnricher::new(client, NoOpMediaClient)
    }

    fn forward_part(message_id: &str) -> MessagePart {
        MessagePart::Forward(ForwardPart {
            source_id: Some(message_id.to_owned()),
            title: Some(format!("合并消息 {message_id}")),
            items: Vec::new(),
        })
    }

    fn forwarded_event(message_id: &str, user_id: &str, text: &str) -> MessageEvent {
        MessageEvent {
            time: 1710000001,
            self_id: "10001".to_owned(),
            message_type: "group".to_owned(),
            sub_type: "normal".to_owned(),
            message_id: message_id.to_owned(),
            group_id: Some("42".to_owned()),
            user_id: user_id.to_owned(),
            target_id: None,
            message: vec![MessageSegment::text(text)],
            raw_message: None,
            sender: Some(MessageSender {
                user_id: user_id.to_owned(),
                nickname: format!("User {user_id}"),
                card: None,
                role: None,
            }),
            extra: Map::new(),
        }
    }

    fn mention_part(user_id: &str) -> MessagePart {
        MessagePart::Text(TextPart {
            text: format!("@{user_id}"),
            marks: Vec::new(),
            semantic: Some(TextSemantic::Mention {
                target: MentionTarget {
                    peer_type: PeerType::User,
                    remote_id: user_id.to_owned(),
                    display_name: None,
                },
            }),
        })
    }

    fn url_image_part(url: &str) -> MessagePart {
        MessagePart::Media(MediaPart {
            kind: MediaKind::Image,
            source: MediaSource::Url(url.to_owned()),
            filename: None,
            mime: None,
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        })
    }

    fn platform_sticker_part(file_id: &str) -> MessagePart {
        MessagePart::Sticker(StickerPart {
            source: MediaSource::PlatformFile {
                id: file_id.to_owned(),
            },
            alt: Some("[ok]".to_owned()),
            mime: None,
            platform_id: None,
            size: None,
        })
    }

    // --- forward tests ---

    #[tokio::test]
    async fn forward_enricher_expands_forward_part_with_get_forward_msg() {
        let client = FakeClient::default();
        client.respond_forward(
            "fwd-1",
            Ok(vec![
                forwarded_event("901", "123", "first"),
                forwarded_event("902", "456", "second"),
            ]),
        );
        let enricher = enricher_no_media(client.clone());

        let enriched = enricher
            .enrich_resolved_message(resolved(vec![forward_part("fwd-1")]))
            .await;

        assert_eq!(
            client.forward_calls(),
            vec![(endpoint(), "fwd-1".to_owned())]
        );
        let MessagePart::Forward(forward) = &enriched.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(forward.source_id.as_deref(), Some("fwd-1"));
        assert_eq!(forward.items.len(), 2);
        assert_eq!(forward.items[0].sender.display_name, "User 123");
        assert_eq!(
            forward.items[0].parts,
            vec![MessagePart::Text(TextPart::plain("first"))]
        );
        assert!(enriched.context.diagnostics().is_empty());
    }

    #[tokio::test]
    async fn forward_enricher_keeps_fallback_and_records_diagnostic_when_fetch_fails() {
        let client = FakeClient::default();
        client.respond_forward("fwd-1", Err(OneBotForwardClientError::new("api failed")));
        let enricher = enricher_no_media(client);

        let enriched = enricher
            .enrich_resolved_message(resolved(vec![forward_part("fwd-1")]))
            .await;

        let MessagePart::Forward(forward) = &enriched.message.parts[0] else {
            unreachable!();
        };
        assert!(forward.items.is_empty());
        assert_eq!(
            enriched.context.diagnostics()[0].kind,
            PipelineDiagnosticKind::EnrichmentFailed
        );
    }

    #[tokio::test]
    async fn forward_enricher_flags_id_less_forward_with_no_items() {
        // An id-less forward with no usable inline nodes has NOTHING to expand: the bare
        // "[合并消息]" fallback must at least be diagnosable, not silent.
        let client = FakeClient::default();
        let enricher = enricher_no_media(client);

        let enriched = enricher
            .enrich_resolved_message(resolved(vec![MessagePart::Forward(
                crate::domain::ForwardPart {
                    source_id: None,
                    title: Some("合并消息".to_owned()),
                    items: Vec::new(),
                },
            )]))
            .await;

        let MessagePart::Forward(forward) = &enriched.message.parts[0] else {
            unreachable!();
        };
        assert!(forward.items.is_empty());
        assert_eq!(
            enriched.context.diagnostics()[0].kind,
            PipelineDiagnosticKind::EnrichmentFailed
        );
    }

    // --- mention tests ---

    #[tokio::test]
    async fn message_enricher_resolves_group_mention_display_name() {
        let client = FakeClient::default();
        client.respond_member("42", "10002", Ok("Bob Card".to_owned()));
        let enricher = enricher_no_media(client.clone());

        let enriched = enricher
            .enrich_resolved_message(resolved(vec![mention_part("10002")]))
            .await;

        assert_eq!(
            client.member_calls(),
            vec![(endpoint(), "42".to_owned(), "10002".to_owned())]
        );
        let MessagePart::Text(text) = &enriched.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(text.text, "@Bob Card");
        assert!(matches!(
            &text.semantic,
            Some(TextSemantic::Mention { target })
                if target.display_name.as_deref() == Some("Bob Card")
        ));
        assert!(enriched.context.diagnostics().is_empty());
    }

    // --- media download tests ---

    #[tokio::test]
    async fn enricher_degrades_thumbnail_only_video_to_a_photo() {
        // NapCat's get_file for a video can hand back only the cover thumbnail (a PNG). The
        // enricher must NOT ship a PNG labelled as a video — degrade to a photo preview and flag
        // the loss.
        let png_bytes = {
            use image::{ImageFormat, RgbaImage};
            let mut buffer = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba8(RgbaImage::new(2, 2))
                .write_to(&mut buffer, ImageFormat::Png)
                .unwrap();
            buffer.into_inner()
        };
        let client = FakeClient::default();
        client.respond_media("https://example.com/clip.mp4", Ok(png_bytes));
        let enricher = enricher(client);
        let video = MessagePart::Media(MediaPart {
            kind: MediaKind::Video,
            source: MediaSource::Url("https://example.com/clip.mp4".to_owned()),
            filename: Some("clip.mp4".to_owned()),
            mime: Some("video/mp4".to_owned()),
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        });

        let enriched = enricher
            .enrich_resolved_message(resolved(vec![video]))
            .await;

        let MessagePart::Media(media) = &enriched.message.parts[0] else {
            panic!("expected media part");
        };
        assert_eq!(
            media.kind,
            MediaKind::Image,
            "a thumbnail-only video must degrade to a photo, not ship as a broken video",
        );
        assert!(
            enriched
                .context
                .diagnostics()
                .iter()
                .any(|d| d.kind == PipelineDiagnosticKind::RenderLoss),
            "the degraded video must record a RenderLoss",
        );
    }

    #[tokio::test]
    async fn sticker_download_failure_degrades_to_visible_fallback() {
        let client = FakeClient::default();
        client.respond_media(
            "wxid-sticker-1",
            Err(OneBotMediaClientError::new(
                "OneBot action failed: retcode=1403",
            )),
        );
        let enricher = enricher(client);

        let enriched = enricher
            .enrich_resolved_message(resolved(vec![platform_sticker_part("wxid-sticker-1")]))
            .await;

        let MessagePart::Unsupported(fallback) = &enriched.message.parts[0] else {
            panic!(
                "expected a visible fallback, got {:?}",
                enriched.message.parts[0]
            );
        };
        assert_eq!(fallback.fallback[0].text, "[表情下载失败]");
    }

    #[tokio::test]
    async fn enricher_downloads_url_media_to_bytes() {
        let client = FakeClient::default();
        client.respond_media("https://gchat.qpic.cn/img.jpg", Ok(vec![1, 2, 3]));
        let enricher = enricher(client.clone());

        let enriched = enricher
            .enrich_resolved_message(resolved(vec![url_image_part(
                "https://gchat.qpic.cn/img.jpg",
            )]))
            .await;

        assert_eq!(client.media_calls(), vec!["https://gchat.qpic.cn/img.jpg"]);
        let MessagePart::Media(media) = &enriched.message.parts[0] else {
            panic!("expected media part");
        };
        assert_eq!(
            media.source,
            MediaSource::Bytes {
                bytes: vec![1, 2, 3]
            }
        );
        assert!(enriched.context.diagnostics().is_empty());
    }

    /// A GIF with `frames` frames (gif-crate encoder, local palettes — same shape QQ serves).
    fn animated_gif_bytes(width: u16, height: u16, frames: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = gif::Encoder::new(&mut out, width, height, &[]).unwrap();
        encoder.set_repeat(gif::Repeat::Infinite).unwrap();
        for index in 0..frames {
            let mut rgba: Vec<u8> = (0..width as usize * height as usize)
                .flat_map(|_| [(index as u8).wrapping_mul(40), 100, 150, 255])
                .collect();
            let frame = gif::Frame::from_rgba_speed(width, height, &mut rgba, 10);
            encoder.write_frame(&frame).unwrap();
        }
        drop(encoder);
        out
    }

    fn url_image_part_named(url: &str, filename: Option<&str>) -> MessagePart {
        MessagePart::Media(MediaPart {
            kind: MediaKind::Image,
            source: MediaSource::Url(url.to_owned()),
            filename: filename.map(str::to_owned),
            mime: None,
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        })
    }

    #[tokio::test]
    async fn enricher_promotes_animated_gif_image_to_animation() {
        // A multi-frame GIF arriving as a PLAIN image (no emoji_id / [动画表情] summary — the
        // 2026-07-10 incident shape) must become an Animation part, or Telegram's photo upload
        // flattens it to a single static frame. The misleading `foo.jpg` segment name must be
        // replaced: the upload MIME is guessed from the filename.
        let client = FakeClient::default();
        client.respond_media(
            "https://gchat.qpic.cn/anim.jpg",
            Ok(animated_gif_bytes(4, 4, 2)),
        );
        let enricher = enricher(client.clone());

        let enriched = enricher
            .enrich_resolved_message(resolved(vec![url_image_part_named(
                "https://gchat.qpic.cn/anim.jpg",
                Some("foo.jpg"),
            )]))
            .await;

        let MessagePart::Media(media) = &enriched.message.parts[0] else {
            panic!("expected media part, got {:?}", enriched.message.parts[0]);
        };
        assert_eq!(media.kind, MediaKind::Animation);
        assert_eq!(media.filename.as_deref(), Some("image.gif"));
        assert_eq!(media.mime.as_deref(), Some("image/gif"));
        // The reroute PRESERVES the animation a photo send would destroy — not a RenderLoss.
        assert!(enriched.context.diagnostics().is_empty());
    }

    #[tokio::test]
    async fn enricher_keeps_a_gif_extension_filename_on_promotion() {
        let client = FakeClient::default();
        client.respond_media(
            "https://gchat.qpic.cn/a.gif",
            Ok(animated_gif_bytes(4, 4, 3)),
        );
        let enricher = enricher(client.clone());

        let enriched = enricher
            .enrich_resolved_message(resolved(vec![url_image_part_named(
                "https://gchat.qpic.cn/a.gif",
                Some("meme.GIF"),
            )]))
            .await;

        let MessagePart::Media(media) = &enriched.message.parts[0] else {
            panic!("expected media part");
        };
        assert_eq!(media.kind, MediaKind::Animation);
        // A name that already carries the right extension (any case) survives.
        assert_eq!(media.filename.as_deref(), Some("meme.GIF"));
    }

    #[tokio::test]
    async fn enricher_renames_a_bare_dot_gif_filename() {
        // Path::extension — the view the sender's MIME guess uses — treats a bare ".gif" as an
        // extension-LESS hidden file, so keeping it would degrade the upload MIME to octet-stream
        // and Telegram would render a plain file instead of an animation.
        let client = FakeClient::default();
        client.respond_media(
            "https://gchat.qpic.cn/dot.gif",
            Ok(animated_gif_bytes(4, 4, 2)),
        );
        let enricher = enricher(client.clone());

        let enriched = enricher
            .enrich_resolved_message(resolved(vec![url_image_part_named(
                "https://gchat.qpic.cn/dot.gif",
                Some(".gif"),
            )]))
            .await;

        let MessagePart::Media(media) = &enriched.message.parts[0] else {
            panic!("expected media part");
        };
        assert_eq!(media.kind, MediaKind::Animation);
        assert_eq!(media.filename.as_deref(), Some("image.gif"));
    }

    #[tokio::test]
    async fn enricher_keeps_single_frame_gif_as_photo() {
        // Single-frame GIFs render identically as photos (our own TG→WeChat sticker path emits
        // transparent ones) — no reroute, no diagnostics.
        let client = FakeClient::default();
        client.respond_media(
            "https://gchat.qpic.cn/still.gif",
            Ok(animated_gif_bytes(4, 4, 1)),
        );
        let enricher = enricher(client.clone());

        let enriched = enricher
            .enrich_resolved_message(resolved(vec![url_image_part_named(
                "https://gchat.qpic.cn/still.gif",
                None,
            )]))
            .await;

        let MessagePart::Media(media) = &enriched.message.parts[0] else {
            panic!("expected media part");
        };
        assert_eq!(media.kind, MediaKind::Image);
        assert_eq!(media.filename, None);
        assert!(enriched.context.diagnostics().is_empty());
    }

    #[tokio::test]
    async fn enricher_promotes_oversized_animated_gif_without_renderloss() {
        // An animated GIF that ALSO exceeds the Telegram photo limits (3000px side) is still an
        // animation — a document has none of the photo constraints, so nothing is lost and the
        // oversized RenderLoss must NOT fire.
        let client = FakeClient::default();
        client.respond_media(
            "https://gchat.qpic.cn/wide.gif",
            Ok(animated_gif_bytes(3000, 1, 2)),
        );
        let enricher = enricher(client.clone());

        let enriched = enricher
            .enrich_resolved_message(resolved(vec![url_image_part_named(
                "https://gchat.qpic.cn/wide.gif",
                None,
            )]))
            .await;

        let MessagePart::Media(media) = &enriched.message.parts[0] else {
            panic!("expected media part");
        };
        assert_eq!(media.kind, MediaKind::Animation);
        // The input had NO filename: forcing must still land, or the sender's filename-derived
        // MIME degrades to octet-stream ("file.bin" fallback).
        assert_eq!(media.filename.as_deref(), Some("image.gif"));
        assert_eq!(media.mime.as_deref(), Some("image/gif"));
        assert!(enriched.context.diagnostics().is_empty());
    }

    #[tokio::test]
    async fn enricher_downloads_platform_sticker_and_transcodes_to_webp() {
        let png_bytes = {
            use image::{ImageFormat, RgbaImage};
            let image = RgbaImage::new(2, 2);
            let mut buffer = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba8(image)
                .write_to(&mut buffer, ImageFormat::Png)
                .unwrap();
            buffer.into_inner()
        };
        let client = FakeClient::default();
        client.respond_media("sticker-file-id", Ok(png_bytes));
        let enricher = enricher(client.clone());

        let enriched = enricher
            .enrich_resolved_message(resolved(vec![platform_sticker_part("sticker-file-id")]))
            .await;

        assert_eq!(client.media_calls(), vec!["sticker-file-id"]);
        let MessagePart::Sticker(sticker) = &enriched.message.parts[0] else {
            panic!("expected sticker part");
        };
        let MediaSource::Bytes { bytes } = &sticker.source else {
            panic!("expected bytes");
        };
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WEBP");
    }

    #[tokio::test]
    async fn enricher_records_diagnostic_on_media_download_failure() {
        let client = FakeClient::default();
        client.respond_media(
            "https://example.com/fail.jpg",
            Err(OneBotMediaClientError::new("download failed")),
        );
        let enricher = enricher(client);

        let enriched = enricher
            .enrich_resolved_message(resolved(vec![url_image_part(
                "https://example.com/fail.jpg",
            )]))
            .await;

        // A failed download degrades to a visible placeholder (NOT the un-fetchable source, which
        // would fail again at delivery) and records the diagnostic.
        let MessagePart::Unsupported(fallback) = &enriched.message.parts[0] else {
            panic!(
                "expected a visible fallback, got {:?}",
                enriched.message.parts[0]
            );
        };
        assert_eq!(fallback.fallback[0].text, "[图片下载失败]");
        assert_eq!(enriched.context.diagnostics().len(), 1);
        assert_eq!(
            enriched.context.diagnostics()[0].kind,
            PipelineDiagnosticKind::MediaFailed
        );
    }

    #[tokio::test]
    async fn enricher_skips_already_resolved_bytes() {
        let client = FakeClient::default();
        let enricher = enricher(client.clone());
        let part = MessagePart::Media(MediaPart {
            kind: MediaKind::Image,
            source: MediaSource::Bytes {
                bytes: vec![1, 2, 3],
            },
            filename: None,
            mime: None,
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        });

        let enriched = enricher.enrich_resolved_message(resolved(vec![part])).await;

        assert!(client.media_calls().is_empty());
        let MessagePart::Media(media) = &enriched.message.parts[0] else {
            panic!("expected media part");
        };
        assert_eq!(
            media.source,
            MediaSource::Bytes {
                bytes: vec![1, 2, 3]
            }
        );
    }

    /// A media client with a finite cap that records whether a download was attempted, so a test can
    /// assert the enricher short-circuits an oversized media WITHOUT issuing the fetch.
    #[derive(Clone, Default)]
    struct CappedMediaClient {
        cap: u64,
        downloaded: Arc<Mutex<bool>>,
    }

    impl OneBotMediaClient for CappedMediaClient {
        fn download_media<'a>(
            &'a self,
            _endpoint: &'a Endpoint,
            _source: &'a MediaSource,
            _kind: MediaKind,
            _declared_size: Option<u64>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<Vec<u8>, OneBotMediaClientError>>
                    + Send
                    + 'a,
            >,
        > {
            *self.downloaded.lock().unwrap() = true;
            Box::pin(async { Ok(vec![0u8; 8]) })
        }

        fn max_download_bytes(&self) -> u64 {
            self.cap
        }
    }

    #[tokio::test]
    async fn enricher_skips_download_when_declared_size_exceeds_cap() {
        // A segment that declares a size past the cap (e.g. NapCat's file_size) degrades to a
        // placeholder WITHOUT issuing the fetch — so we never trigger an oversized inline response.
        let media = CappedMediaClient {
            cap: 1024,
            downloaded: Arc::new(Mutex::new(false)),
        };
        let enricher = OneBotMessageEnricher::new(FakeClient::default(), media.clone());
        let part = MessagePart::Media(MediaPart {
            kind: MediaKind::Video,
            source: MediaSource::PlatformFile {
                id: "big_video".to_owned(),
            },
            filename: None,
            mime: None,
            caption: Vec::new(),
            size: Some(5_000_000),
            duration_ms: None,
            dimensions: None,
        });

        let enriched = enricher.enrich_resolved_message(resolved(vec![part])).await;

        assert!(
            !*media.downloaded.lock().unwrap(),
            "download must be skipped for an over-cap declared size"
        );
        let MessagePart::Unsupported(fallback) = &enriched.message.parts[0] else {
            panic!(
                "expected a placeholder, got {:?}",
                enriched.message.parts[0]
            );
        };
        assert_eq!(fallback.fallback[0].text, "[视频下载失败]");
        assert_eq!(
            enriched.context.diagnostics()[0].kind,
            PipelineDiagnosticKind::MediaFailed
        );
    }

    #[tokio::test]
    async fn enricher_skips_sticker_download_when_declared_size_exceeds_cap() {
        // Sticker parts carry the same declared `file_size` (QQ stickers arrive as `image`
        // segments) and must get the same pre-download gate as media parts.
        let media = CappedMediaClient {
            cap: 1024,
            downloaded: Arc::new(Mutex::new(false)),
        };
        let enricher = OneBotMessageEnricher::new(FakeClient::default(), media.clone());
        let part = MessagePart::Sticker(StickerPart {
            source: MediaSource::PlatformFile {
                id: "big_sticker".to_owned(),
            },
            alt: Some("[ok]".to_owned()),
            mime: None,
            platform_id: None,
            size: Some(5_000_000),
        });

        let enriched = enricher.enrich_resolved_message(resolved(vec![part])).await;

        assert!(
            !*media.downloaded.lock().unwrap(),
            "download must be skipped for an over-cap declared sticker size"
        );
        let MessagePart::Unsupported(fallback) = &enriched.message.parts[0] else {
            panic!(
                "expected a placeholder, got {:?}",
                enriched.message.parts[0]
            );
        };
        assert_eq!(fallback.fallback[0].text, "[表情下载失败]");
        assert_eq!(
            enriched.context.diagnostics()[0].kind,
            PipelineDiagnosticKind::MediaFailed
        );
    }

    /// A media client whose API-path cap (WS-frame-bound) is tighter than its HTTP download cap,
    /// mirroring the production downloader, so tests can assert the declared-size preflight picks
    /// the cap by source.
    #[derive(Clone)]
    struct SplitCapMediaClient {
        download_cap: u64,
        api_cap: u64,
        downloaded: Arc<Mutex<bool>>,
    }

    impl SplitCapMediaClient {
        fn new(download_cap: u64, api_cap: u64) -> Self {
            Self {
                download_cap,
                api_cap,
                downloaded: Arc::new(Mutex::new(false)),
            }
        }
    }

    impl OneBotMediaClient for SplitCapMediaClient {
        fn download_media<'a>(
            &'a self,
            _endpoint: &'a Endpoint,
            _source: &'a MediaSource,
            _kind: MediaKind,
            _declared_size: Option<u64>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<Vec<u8>, OneBotMediaClientError>>
                    + Send
                    + 'a,
            >,
        > {
            *self.downloaded.lock().unwrap() = true;
            Box::pin(async { Ok(vec![1, 2, 3]) })
        }

        fn max_download_bytes(&self) -> u64 {
            self.download_cap
        }

        fn max_api_download_bytes(&self) -> u64 {
            self.api_cap
        }
    }

    const TWENTY_MIB: u64 = 20 * 1024 * 1024;
    const TWELVE_MIB: u64 = 12 * 1024 * 1024;
    const SIXTY_FOUR_MIB: u64 = 64 * 1024 * 1024;

    #[tokio::test]
    async fn enricher_holds_platform_file_media_declared_size_to_the_api_cap() {
        // A PlatformFile resolves via get_* whose base64 response arrives as ONE inbound WS frame:
        // its declared-size preflight must use the frame-derived API cap, not the (larger) HTTP
        // download cap — otherwise the oversized response frame tears down the whole connection.
        let media = SplitCapMediaClient::new(SIXTY_FOUR_MIB, TWELVE_MIB);
        let enricher = OneBotMessageEnricher::new(FakeClient::default(), media.clone());
        let part = MessagePart::Media(MediaPart {
            kind: MediaKind::File,
            source: MediaSource::PlatformFile {
                id: "big_file".to_owned(),
            },
            filename: None,
            mime: None,
            caption: Vec::new(),
            size: Some(TWENTY_MIB),
            duration_ms: None,
            dimensions: None,
        });

        let enriched = enricher.enrich_resolved_message(resolved(vec![part])).await;

        assert!(
            !*media.downloaded.lock().unwrap(),
            "a platform-file media declared past the API cap must not be fetched"
        );
        let MessagePart::Unsupported(fallback) = &enriched.message.parts[0] else {
            panic!(
                "expected a placeholder, got {:?}",
                enriched.message.parts[0]
            );
        };
        assert_eq!(fallback.fallback[0].text, "[文件下载失败]");
        let diagnostic = &enriched.context.diagnostics()[0];
        assert_eq!(diagnostic.kind, PipelineDiagnosticKind::MediaFailed);
        assert!(
            diagnostic.message.contains("ws_max_frame_bytes"),
            "the diagnostic must point the operator at the WS frame limit: {}",
            diagnostic.message
        );
    }

    #[tokio::test]
    async fn enricher_allows_url_media_declared_past_the_api_cap() {
        // A Url source is fetched directly over HTTP — the WS frame limit never applies — so a
        // declared size between the API cap and the download cap must NOT be preflight-blocked.
        let media = SplitCapMediaClient::new(SIXTY_FOUR_MIB, TWELVE_MIB);
        let enricher = OneBotMessageEnricher::new(FakeClient::default(), media.clone());
        let part = MessagePart::Media(MediaPart {
            kind: MediaKind::Image,
            source: MediaSource::Url("https://gchat.qpic.cn/big.jpg".to_owned()),
            filename: None,
            mime: None,
            caption: Vec::new(),
            size: Some(TWENTY_MIB),
            duration_ms: None,
            dimensions: None,
        });

        let enriched = enricher.enrich_resolved_message(resolved(vec![part])).await;

        assert!(
            *media.downloaded.lock().unwrap(),
            "a url media within the download cap must be fetched"
        );
        let MessagePart::Media(media) = &enriched.message.parts[0] else {
            panic!("expected media part, got {:?}", enriched.message.parts[0]);
        };
        assert_eq!(
            media.source,
            MediaSource::Bytes {
                bytes: vec![1, 2, 3]
            }
        );
        assert!(enriched.context.diagnostics().is_empty());
    }

    #[tokio::test]
    async fn enricher_holds_platform_file_sticker_declared_size_to_the_api_cap() {
        let media = SplitCapMediaClient::new(SIXTY_FOUR_MIB, TWELVE_MIB);
        let enricher = OneBotMessageEnricher::new(FakeClient::default(), media.clone());
        let part = MessagePart::Sticker(StickerPart {
            source: MediaSource::PlatformFile {
                id: "big_sticker".to_owned(),
            },
            alt: Some("[ok]".to_owned()),
            mime: None,
            platform_id: None,
            size: Some(TWENTY_MIB),
        });

        let enriched = enricher.enrich_resolved_message(resolved(vec![part])).await;

        assert!(
            !*media.downloaded.lock().unwrap(),
            "a platform-file sticker declared past the API cap must not be fetched"
        );
        let MessagePart::Unsupported(fallback) = &enriched.message.parts[0] else {
            panic!(
                "expected a placeholder, got {:?}",
                enriched.message.parts[0]
            );
        };
        assert_eq!(fallback.fallback[0].text, "[表情下载失败]");
        let diagnostic = &enriched.context.diagnostics()[0];
        assert_eq!(diagnostic.kind, PipelineDiagnosticKind::MediaFailed);
        assert!(
            diagnostic.message.contains("ws_max_frame_bytes"),
            "the diagnostic must point the operator at the WS frame limit: {}",
            diagnostic.message
        );
    }

    #[tokio::test]
    async fn enricher_allows_url_sticker_declared_past_the_api_cap() {
        let media = SplitCapMediaClient::new(SIXTY_FOUR_MIB, TWELVE_MIB);
        let enricher = OneBotMessageEnricher::new(FakeClient::default(), media.clone());
        let part = MessagePart::Sticker(StickerPart {
            source: MediaSource::Url("https://gchat.qpic.cn/big-sticker".to_owned()),
            alt: Some("[ok]".to_owned()),
            mime: None,
            platform_id: None,
            size: Some(TWENTY_MIB),
        });

        let enriched = enricher.enrich_resolved_message(resolved(vec![part])).await;

        assert!(
            *media.downloaded.lock().unwrap(),
            "a url sticker within the download cap must be fetched"
        );
        // The garbage test bytes fail the webp transcode (diagnosed separately) — what matters
        // here is that the preflight let the download happen and the part stayed a sticker.
        let MessagePart::Sticker(sticker) = &enriched.message.parts[0] else {
            panic!("expected sticker part, got {:?}", enriched.message.parts[0]);
        };
        assert_eq!(
            sticker.source,
            MediaSource::Bytes {
                bytes: vec![1, 2, 3]
            }
        );
        assert!(
            !enriched
                .context
                .diagnostics()
                .iter()
                .any(|d| d.message.contains("sticker skipped")),
            "the declared-size preflight must not block a url sticker under the download cap"
        );
    }

    #[tokio::test]
    async fn enricher_degrades_oversized_inline_bytes_to_placeholder() {
        // A `base64://` inline media is decoded to Bytes at the normalizer, bypassing the get_file
        // download cap. The enricher must still cap it by the resident length and degrade to a
        // placeholder (otherwise raising the WS cap would let an over-cap inline media through).
        let media = CappedMediaClient {
            cap: 8,
            downloaded: Arc::new(Mutex::new(false)),
        };
        let enricher = OneBotMessageEnricher::new(FakeClient::default(), media);
        let part = MessagePart::Media(MediaPart {
            kind: MediaKind::Image,
            source: MediaSource::Bytes {
                bytes: vec![0u8; 64], // 64 > cap 8
            },
            filename: None,
            mime: None,
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        });

        let enriched = enricher.enrich_resolved_message(resolved(vec![part])).await;

        let MessagePart::Unsupported(fallback) = &enriched.message.parts[0] else {
            panic!(
                "expected a placeholder, got {:?}",
                enriched.message.parts[0]
            );
        };
        assert_eq!(fallback.fallback[0].text, "[图片下载失败]");
    }

    // --- declared-size completeness gate (download_via_api) ---

    /// A scriptable OneBot file-API client for exercising the REAL `download_via_api` retry loop:
    /// each `get_media_file`/`get_record_file` call serves the next scripted [`FileInfo`], and the
    /// LAST scripted response repeats once the queue is down to it (so a "never ready" scenario
    /// scripts a single response).
    #[derive(Clone, Default)]
    struct ScriptedFileApiClient {
        responses: Arc<Mutex<VecDeque<FileInfo>>>,
        calls: Arc<Mutex<usize>>,
    }

    impl ScriptedFileApiClient {
        fn push_bytes(&self, bytes: &[u8]) {
            self.responses.lock().unwrap().push_back(FileInfo {
                file: "/cache/media.bin".to_owned(),
                file_name: "media.bin".to_owned(),
                file_size: None,
                url: None,
                base64: Some(base64::prelude::BASE64_STANDARD.encode(bytes)),
                extra: Map::new(),
            });
        }

        fn calls(&self) -> usize {
            *self.calls.lock().unwrap()
        }

        fn next_response(&self) -> Result<FileInfo, OneBotMediaClientError> {
            *self.calls.lock().unwrap() += 1;
            let mut responses = self.responses.lock().unwrap();
            if responses.len() > 1 {
                return Ok(responses.pop_front().expect("len checked above"));
            }
            responses
                .front()
                .cloned()
                .ok_or_else(|| OneBotMediaClientError::new("no scripted file response"))
        }
    }

    impl OneBotSendMsgClient for ScriptedFileApiClient {
        // Registry bound only; the media tests never send messages.
        fn send_msg<'a>(
            &'a self,
            _action: SendMsg,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<SendMsgResponse, OneBotSendError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async { unreachable!("media tests must not send messages") })
        }
    }

    impl OneBotMediaFileClient for ScriptedFileApiClient {
        fn get_media_file<
            'a,
            A: crate::adapters::onebot::protocol::ApiAction<Response = FileInfo> + Send + 'a,
        >(
            &'a self,
            _action: A,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<FileInfo, OneBotMediaClientError>>
                    + Send
                    + 'a,
            >,
        > {
            let response = self.next_response();
            Box::pin(async move { response })
        }

        fn get_record_file<'a>(
            &'a self,
            _action: GetRecord,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<FileInfo, OneBotMediaClientError>>
                    + Send
                    + 'a,
            >,
        > {
            let response = self.next_response();
            Box::pin(async move { response })
        }
    }

    async fn scripted_downloader(
        client: ScriptedFileApiClient,
    ) -> OneBotMediaDownloader<ScriptedFileApiClient> {
        scripted_downloader_at(endpoint(), client).await
    }

    async fn scripted_downloader_at(
        at: Endpoint,
        client: ScriptedFileApiClient,
    ) -> OneBotMediaDownloader<ScriptedFileApiClient> {
        let registry = OneBotEndpointRegistry::new();
        // The registration guard has no Drop side effect; the entry stays registered for the test.
        let _ = registry.register_client(at, client).await;
        OneBotMediaDownloader::new(
            registry,
            DEFAULT_ONEBOT_MEDIA_MAX_DOWNLOAD_BYTES,
            OneBotWsLimits::default(),
            SsrfPolicy::blocking_all(),
            DEFAULT_ONEBOT_MEDIA_NOT_READY_MAX_WAIT,
        )
    }

    fn platform_file(id: &str) -> MediaSource {
        MediaSource::PlatformFile { id: id.to_owned() }
    }

    /// Bytes that pass `bytes_are_image` (PNG magic) at an arbitrary total length.
    fn png_prefixed_bytes(len: usize) -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G'];
        bytes.resize(len, 0);
        bytes
    }

    #[test]
    fn media_not_ready_delays_ramp_then_plateau_within_the_budget() {
        let secs = Duration::from_secs;
        // 60s budget (the default): the full ramp, then a 12s plateau for as long as the NEXT hop
        // still fits (1.5+3+5+8+12+12+12 = 53.5s; one more 12s hop would overshoot 60s).
        assert_eq!(
            media_not_ready_retry_delays(secs(60)),
            [
                Duration::from_millis(1500),
                secs(3),
                secs(5),
                secs(8),
                secs(12),
                secs(12),
                secs(12),
            ]
        );
        // A 30s budget reproduces the previously hardcoded five-hop sequence.
        assert_eq!(
            media_not_ready_retry_delays(secs(30)),
            [
                Duration::from_millis(1500),
                secs(3),
                secs(5),
                secs(8),
                secs(12),
            ]
        );
        // A budget below the first hop yields ZERO retries: the budget is a hard upper bound, not
        // a minimum-one-attempt hint.
        assert!(media_not_ready_retry_delays(secs(1)).is_empty());
        // A hop landing EXACTLY on the budget is kept (cumulative <= budget, not <).
        assert_eq!(
            media_not_ready_retry_delays(Duration::from_millis(4500)),
            [Duration::from_millis(1500), secs(3)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn api_download_retries_a_file_short_of_its_declared_size_until_complete() {
        // The prod defect: NapCat answers get_file while STILL caching the file from Tencent, so
        // an early response carries only the bytes cached so far. Shorter-than-declared must be
        // treated as "not ready" and retried, and the eventual full body delivered.
        let client = ScriptedFileApiClient::default();
        client.push_bytes(&[0u8; 40]);
        client.push_bytes(&[0u8; 70]);
        client.push_bytes(&[7u8; 100]);
        let downloader = scripted_downloader(client.clone()).await;

        let started = tokio::time::Instant::now();
        let bytes = downloader
            .download_media(
                &endpoint(),
                &platform_file("group-file"),
                MediaKind::File,
                Some(100),
            )
            .await
            .expect("the complete third response must be delivered");

        assert_eq!(bytes, vec![7u8; 100]);
        assert_eq!(client.calls(), 3, "two short responses => two retries");
        let expected: Duration =
            media_not_ready_retry_delays(DEFAULT_ONEBOT_MEDIA_NOT_READY_MAX_WAIT)[..2]
                .iter()
                .sum();
        assert_eq!(
            started.elapsed(),
            expected,
            "each retry must wait its scheduled backoff on the virtual clock"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn api_download_bails_early_when_a_short_file_stops_growing() {
        // Prod 07-07: a 7MB video froze at 6,592,705 of 7,038,251 bytes across every retry — the
        // peer-side transfer had died, and waiting out the rest of the budget burned the chat's
        // serial lane for nothing. `MEDIA_STALL_NO_GROWTH_INTERVALS` consecutive no-growth intervals
        // abandon the wait immediately instead of sleeping the budget out.
        let client = ScriptedFileApiClient::default();
        client.push_bytes(&[0u8; 40]);
        let downloader = scripted_downloader(client.clone()).await;

        let started = tokio::time::Instant::now();
        let error = downloader
            .download_media(
                &endpoint(),
                &platform_file("group-file"),
                MediaKind::File,
                Some(100),
            )
            .await
            .expect_err("a frozen transfer must fail without burning the whole budget");

        assert!(
            error.message.contains("stuck at 40 of 100 declared bytes"),
            "the error must carry the frozen actual/declared sizes: {}",
            error.message
        );
        assert!(
            error.message.contains("re-forwarding may help"),
            "the error must tell the user how to recover: {}",
            error.message
        );
        assert_eq!(
            client.calls(),
            MEDIA_STALL_NO_GROWTH_INTERVALS + 1,
            "the first short observation seeds the tracker; the bail fires that many no-growth \
             intervals later"
        );
        let expected: Duration =
            media_not_ready_retry_delays(DEFAULT_ONEBOT_MEDIA_NOT_READY_MAX_WAIT)
                [..MEDIA_STALL_NO_GROWTH_INTERVALS]
                .iter()
                .sum();
        assert_eq!(
            started.elapsed(),
            expected,
            "only the pre-bail backoff hops may elapse before the stall bail"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn api_download_treats_a_shrinking_short_file_as_stalled() {
        // A byte count that REGRESSES (e.g. the peer restarted its transfer) is no more alive than
        // a frozen one: shrinking counts as a no-growth interval toward the stall bail.
        let client = ScriptedFileApiClient::default();
        client.push_bytes(&[0u8; 50]);
        client.push_bytes(&[0u8; 40]);
        client.push_bytes(&[0u8; 30]);
        let downloader = scripted_downloader(client.clone()).await;

        let error = downloader
            .download_media(
                &endpoint(),
                &platform_file("group-file"),
                MediaKind::File,
                Some(100),
            )
            .await
            .expect_err("a shrinking transfer must bail as stalled");

        assert!(
            error.message.contains("stuck at 30 of 100 declared bytes"),
            "unexpected message: {}",
            error.message
        );
        assert_eq!(client.calls(), MEDIA_STALL_NO_GROWTH_INTERVALS + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn api_download_delivers_a_complete_qq_video_variant_shorter_than_declared() {
        use crate::services::mp4::fixtures::flat_mp4;
        // Prod 07-09: QQ serves a server-transcoded variant SMALLER than the declared (original)
        // size. A structurally complete MP4 must be delivered on the very first read — no retry
        // sleep, no stall verdict — regardless of the declared size.
        let video = flat_mp4(&[200; 40], 4);
        let declared = video.len() as u64 + 300_000;
        let client = ScriptedFileApiClient::default();
        client.push_bytes(&video);
        let downloader = scripted_downloader(client.clone()).await;

        let started = tokio::time::Instant::now();
        let bytes = downloader
            .download_media(
                &endpoint(),
                &platform_file("group-video"),
                MediaKind::Video,
                Some(declared),
            )
            .await
            .expect("a complete variant must be delivered despite being short of declared");

        assert_eq!(bytes, video);
        assert_eq!(client.calls(), 1, "no retry may fire for a complete MP4");
        assert_eq!(
            started.elapsed(),
            Duration::ZERO,
            "delivery must not burn any not-ready backoff"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn api_download_retries_an_incomplete_qq_video_even_when_longer_than_declared() {
        use crate::services::mp4::fixtures::flat_mp4;
        // The reverse hole: variants run 1.7-2.4x the declared (original) size, so a PARTIAL
        // variant can already be past the declared size while structurally broken. It must keep
        // retrying (the pre-fix code delivered it via the longer-than-declared path).
        let video = flat_mp4(&[200; 40], 4);
        let truncated = &video[..video.len() - 10];
        let declared = (truncated.len() / 2) as u64;
        let client = ScriptedFileApiClient::default();
        client.push_bytes(truncated);
        client.push_bytes(&video);
        let downloader = scripted_downloader(client.clone()).await;

        let started = tokio::time::Instant::now();
        let bytes = downloader
            .download_media(
                &endpoint(),
                &platform_file("group-video"),
                MediaKind::Video,
                Some(declared),
            )
            .await
            .expect("the complete second response must be delivered");

        assert_eq!(bytes, video);
        assert_eq!(client.calls(), 2, "the incomplete first read => one retry");
        assert_eq!(
            started.elapsed(),
            media_not_ready_retry_delays(DEFAULT_ONEBOT_MEDIA_NOT_READY_MAX_WAIT)[0],
            "the retry must wait its scheduled backoff"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn api_download_bails_on_a_frozen_incomplete_qq_video_with_structural_wording() {
        use crate::services::mp4::fixtures::flat_mp4;
        // A frozen incomplete MP4 bails via the stall detector, and the wording must point at
        // the structure, NOT the declared size: for QQ videos the declared size describes the
        // sender's original, so quoting it ("of N declared bytes") would mislead re-forwarding
        // decisions.
        let video = flat_mp4(&[200; 40], 4);
        let truncated = &video[..video.len() - 10];
        let client = ScriptedFileApiClient::default();
        client.push_bytes(truncated);
        let downloader = scripted_downloader(client.clone()).await;

        let error = downloader
            .download_media(
                &endpoint(),
                &platform_file("group-video"),
                MediaKind::Video,
                Some(video.len() as u64 + 500),
            )
            .await
            .expect_err("a frozen incomplete MP4 must bail as stalled");

        assert!(
            error.message.contains("structurally incomplete")
                && error
                    .message
                    .contains(&format!("stuck at {} bytes", truncated.len())),
            "unexpected message: {}",
            error.message
        );
        assert!(
            !error.message.contains("declared bytes"),
            "structural wording must win over the size mismatch: {}",
            error.message
        );
        assert_eq!(client.calls(), MEDIA_STALL_NO_GROWTH_INTERVALS + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn api_download_exhausts_budget_on_a_growing_incomplete_qq_video() {
        use crate::services::mp4::fixtures::flat_mp4;
        // A growing-but-never-complete MP4 rides out the whole budget (no stall) and fails with
        // the still-caching structural wording. declared_size is None: structure alone must keep
        // the loop retrying (pre-fix, a missing declared size delivered anything immediately).
        let delays = media_not_ready_retry_delays(DEFAULT_ONEBOT_MEDIA_NOT_READY_MAX_WAIT);
        let video = flat_mp4(&[200; 40], 4);
        let client = ScriptedFileApiClient::default();
        let polls = delays.len() + 1;
        for i in 0..polls {
            client.push_bytes(&video[..video.len() - (polls - i)]);
        }
        let downloader = scripted_downloader(client.clone()).await;

        let error = downloader
            .download_media(
                &endpoint(),
                &platform_file("group-video"),
                MediaKind::Video,
                None,
            )
            .await
            .expect_err("an incomplete MP4 must not be delivered at budget exhaustion");

        assert!(
            error.message.contains("still caching")
                && error.message.contains("structurally incomplete"),
            "unexpected message: {}",
            error.message
        );
        assert_eq!(client.calls(), polls, "every budget hop must poll once");
    }

    #[tokio::test(start_paused = true)]
    async fn api_download_keeps_declared_size_semantics_for_wechat_videos() {
        use crate::services::mp4::fixtures::flat_mp4;
        // The structural gate is scoped to Qq (no evidence of the original-vs-variant mismatch
        // on WeChat): a WeChat video short of declared keeps the declared-size machinery even
        // when its bytes are a complete MP4.
        let video = flat_mp4(&[200; 40], 4);
        let declared = video.len() as u64 + 500;
        let client = ScriptedFileApiClient::default();
        client.push_bytes(&video);
        let wechat = Endpoint::new(ImType::WeChat, "wxid_test");
        let downloader = scripted_downloader_at(wechat.clone(), client.clone()).await;

        let error = downloader
            .download_media(
                &wechat,
                &platform_file("wechat-video"),
                MediaKind::Video,
                Some(declared),
            )
            .await
            .expect_err("a frozen short WeChat video must keep the declared-size stall bail");

        assert!(
            error.message.contains(&format!(
                "stuck at {} of {declared} declared bytes",
                video.len()
            )),
            "unexpected message: {}",
            error.message
        );
        assert_eq!(client.calls(), MEDIA_STALL_NO_GROWTH_INTERVALS + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn api_download_keeps_declared_gate_for_non_bmff_qq_video() {
        // Non-BMFF bytes (a codec/container the inspector does not recognize) keep the
        // declared-size heuristic on the existing wording.
        let client = ScriptedFileApiClient::default();
        client.push_bytes(&[0u8; 40]);
        let downloader = scripted_downloader(client.clone()).await;

        let error = downloader
            .download_media(
                &endpoint(),
                &platform_file("group-video"),
                MediaKind::Video,
                Some(100),
            )
            .await
            .expect_err("a frozen short non-BMFF video must bail on the declared-size wording");

        assert!(
            error.message.contains("stuck at 40 of 100 declared bytes"),
            "unexpected message: {}",
            error.message
        );
        assert_eq!(client.calls(), MEDIA_STALL_NO_GROWTH_INTERVALS + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn api_download_keeps_declared_gate_for_qq_files_even_when_they_are_mp4() {
        use crate::services::mp4::fixtures::flat_mp4;
        // The structural gate is scoped to VIDEO: a QQ FILE attachment that happens to be an MP4
        // (someone sends video.mp4 as a file) is NOT transcoded, so its declared file_size is
        // byte-exact and a box-complete prefix short of it is still a truncated file. It must
        // keep the declared-size machinery, not deliver on the first read.
        let video_as_file = flat_mp4(&[200; 40], 4);
        let declared = video_as_file.len() as u64 + 500;
        let client = ScriptedFileApiClient::default();
        client.push_bytes(&video_as_file);
        let downloader = scripted_downloader(client.clone()).await;

        let error = downloader
            .download_media(
                &endpoint(),
                &platform_file("video-sent-as-file.mp4"),
                MediaKind::File,
                Some(declared),
            )
            .await
            .expect_err("a short mp4-shaped FILE must keep the declared-size stall bail");

        assert!(
            error.message.contains(&format!(
                "stuck at {} of {declared} declared bytes",
                video_as_file.len()
            )),
            "unexpected message: {}",
            error.message
        );
        assert_eq!(client.calls(), MEDIA_STALL_NO_GROWTH_INTERVALS + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn api_download_never_delivers_an_ambiguous_bmff_qq_video() {
        use crate::services::mp4::fixtures::{bx, ftyp};
        // A fragmented MP4 classifies AmbiguousBmff — completeness is unprovable, so it must be
        // treated as not-ready (retry -> stall bail), never delivered, even with no declared
        // size (a mutant folding Ambiguous into "deliver" ships partial fMP4 downloads).
        let fragmented = [ftyp(), bx(b"moof", &[0u8; 16]), bx(b"mdat", &[0u8; 64])].concat();
        let client = ScriptedFileApiClient::default();
        client.push_bytes(&fragmented);
        let downloader = scripted_downloader(client.clone()).await;

        let error = downloader
            .download_media(
                &endpoint(),
                &platform_file("group-video"),
                MediaKind::Video,
                None,
            )
            .await
            .expect_err("an unprovable BMFF must never be delivered");

        assert!(
            error.message.contains("structurally incomplete"),
            "unexpected message: {}",
            error.message
        );
        assert_eq!(client.calls(), MEDIA_STALL_NO_GROWTH_INTERVALS + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn api_download_stall_tracking_covers_incomplete_videos_without_declared_size() {
        use crate::services::mp4::fixtures::flat_mp4;
        // The stall tracker must key on ANY not-ready observation, not just short-of-declared:
        // with declared_size None, a frozen incomplete MP4 still has to bail after the stall
        // intervals (a mutant reverting to short-only tracking would ride out the full budget).
        let video = flat_mp4(&[200; 40], 4);
        let client = ScriptedFileApiClient::default();
        client.push_bytes(&video[..video.len() - 10]);
        let downloader = scripted_downloader(client.clone()).await;

        let error = downloader
            .download_media(
                &endpoint(),
                &platform_file("group-video"),
                MediaKind::Video,
                None,
            )
            .await
            .expect_err("a frozen incomplete MP4 must stall-bail without a declared size");

        assert!(
            error.message.contains("structurally incomplete"),
            "unexpected message: {}",
            error.message
        );
        assert_eq!(
            client.calls(),
            MEDIA_STALL_NO_GROWTH_INTERVALS + 1,
            "the bail must fire at the stall threshold, not at budget exhaustion"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn api_download_waits_out_the_budget_while_a_short_file_keeps_growing() {
        // Every poll shows progress, so the stall bail never fires: the loop hands out the whole
        // configured budget, then fails with the still-caching (not stalled) wording.
        let delays = media_not_ready_retry_delays(DEFAULT_ONEBOT_MEDIA_NOT_READY_MAX_WAIT);
        let client = ScriptedFileApiClient::default();
        for observation in 0..=delays.len() {
            client.push_bytes(&vec![0u8; 40 + observation]);
        }
        let downloader = scripted_downloader(client.clone()).await;

        let started = tokio::time::Instant::now();
        let error = downloader
            .download_media(
                &endpoint(),
                &platform_file("group-file"),
                MediaKind::File,
                Some(100),
            )
            .await
            .expect_err("a still-growing transfer that never completes must fail after the budget");

        let final_len = 40 + delays.len();
        assert!(
            error.message.contains(&format!(
                "grew to {final_len} of 100 declared bytes within the wait budget"
            )),
            "unexpected message: {}",
            error.message
        );
        assert!(
            error.message.contains("re-forward"),
            "the error must tell the user how to recover: {}",
            error.message
        );
        assert_eq!(client.calls(), 1 + delays.len());
        assert_eq!(started.elapsed(), delays.iter().sum::<Duration>());
    }

    #[tokio::test(start_paused = true)]
    async fn downloader_honors_a_configured_not_ready_wait_budget() {
        // A budget below the first backoff hop means ZERO retries: the completeness gate fails on
        // the first call without sleeping — the constructor-supplied budget is what the retry loop
        // obeys, not a hardcoded table.
        let client = ScriptedFileApiClient::default();
        client.push_bytes(&[0u8; 40]);
        let registry = OneBotEndpointRegistry::new();
        let _ = registry.register_client(endpoint(), client.clone()).await;
        let downloader = OneBotMediaDownloader::new(
            registry,
            DEFAULT_ONEBOT_MEDIA_MAX_DOWNLOAD_BYTES,
            OneBotWsLimits::default(),
            SsrfPolicy::blocking_all(),
            Duration::from_secs(1),
        );

        let started = tokio::time::Instant::now();
        let error = downloader
            .download_media(
                &endpoint(),
                &platform_file("group-file"),
                MediaKind::File,
                Some(100),
            )
            .await
            .expect_err("a short file with a zero-retry budget must fail on the first call");

        assert!(
            error.message.contains("of 100 declared bytes"),
            "unexpected message: {}",
            error.message
        );
        assert_eq!(client.calls(), 1, "no retry fits a 1s budget");
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn enricher_degrades_a_still_caching_file_to_placeholder_with_diagnostic() {
        // Through the real downloader: the exhausted completeness gate's Err lands as the existing
        // download-failure placeholder plus a MediaFailed diagnostic carrying the error text.
        let client = ScriptedFileApiClient::default();
        client.push_bytes(&[0u8; 40]);
        let downloader = scripted_downloader(client.clone()).await;
        let enricher = OneBotMessageEnricher::new(FakeClient::default(), downloader);
        let part = MessagePart::Media(MediaPart {
            kind: MediaKind::File,
            source: platform_file("group-file"),
            filename: Some("report.pdf".to_owned()),
            mime: None,
            caption: Vec::new(),
            size: Some(100),
            duration_ms: None,
            dimensions: None,
        });

        let enriched = enricher.enrich_resolved_message(resolved(vec![part])).await;

        let MessagePart::Unsupported(fallback) = &enriched.message.parts[0] else {
            panic!(
                "expected a placeholder, got {:?}",
                enriched.message.parts[0]
            );
        };
        assert_eq!(fallback.fallback[0].text, "[文件下载失败]");
        let diagnostic = &enriched.context.diagnostics()[0];
        assert_eq!(diagnostic.kind, PipelineDiagnosticKind::MediaFailed);
        assert!(
            diagnostic
                .message
                .contains("stuck at 40 of 100 declared bytes"),
            "the diagnostic must let an operator see the truncation: {}",
            diagnostic.message
        );
    }

    #[tokio::test(start_paused = true)]
    async fn api_download_exempts_voice_from_the_declared_size_gate() {
        // get_record returns TRANSCODED audio (wav for QQ), so its length NEVER matches the
        // segment's declared size — a voice must deliver on the first call, with zero retries.
        let client = ScriptedFileApiClient::default();
        client.push_bytes(&[0u8; 40]);
        let downloader = scripted_downloader(client.clone()).await;

        let started = tokio::time::Instant::now();
        let bytes = downloader
            .download_media(
                &endpoint(),
                &platform_file("voice-file"),
                MediaKind::Voice,
                Some(100),
            )
            .await
            .expect("a transcoded voice shorter than declared must deliver");

        assert_eq!(bytes.len(), 40);
        assert_eq!(client.calls(), 1, "no retry for a voice");
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn api_download_exempts_image_from_the_declared_size_gate() {
        // get_image may serve a CDN variant whose byte size differs from the declared one — an
        // image is not size-gated.
        let client = ScriptedFileApiClient::default();
        client.push_bytes(&[0u8; 40]);
        let downloader = scripted_downloader(client.clone()).await;

        let bytes = downloader
            .download_media(
                &endpoint(),
                &platform_file("image-file"),
                MediaKind::Image,
                Some(100),
            )
            .await
            .expect("an image shorter than declared must deliver");

        assert_eq!(bytes.len(), 40);
        assert_eq!(client.calls(), 1, "no retry for an image");
    }

    #[tokio::test(start_paused = true)]
    async fn api_download_retries_a_video_thumbnail_to_the_real_video() {
        let client = ScriptedFileApiClient::default();
        client.push_bytes(&png_prefixed_bytes(40));
        // A structurally complete MP4: the QQ-video inspector must accept the retried bytes.
        let mp4 = crate::services::mp4::fixtures::flat_mp4(&[100; 8], 2);
        client.push_bytes(&mp4);
        let downloader = scripted_downloader(client.clone()).await;

        let bytes = downloader
            .download_media(&endpoint(), &platform_file("v.mp4"), MediaKind::Video, None)
            .await
            .expect("the real video must be delivered after the thumbnail retry");

        assert_eq!(bytes, mp4);
        assert_eq!(client.calls(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn api_download_exhausts_thumbnail_retries_and_returns_the_thumbnail() {
        // Thumbnail exhaustion stays Ok: the cover frame is still useful (the enricher degrades
        // the part to a photo preview) — asymmetric with the truncated-file Err. A thumbnail never
        // grows, so the stall bail deliberately does NOT apply: the identical response repeating
        // must ride out the FULL budget, not bail after three observations.
        let client = ScriptedFileApiClient::default();
        client.push_bytes(&png_prefixed_bytes(40));
        let downloader = scripted_downloader(client.clone()).await;

        let started = tokio::time::Instant::now();
        let bytes = downloader
            .download_media(&endpoint(), &platform_file("v.mp4"), MediaKind::Video, None)
            .await
            .expect("an exhausted thumbnail retry hands the thumbnail back");

        let delays = media_not_ready_retry_delays(DEFAULT_ONEBOT_MEDIA_NOT_READY_MAX_WAIT);
        assert_eq!(bytes, png_prefixed_bytes(40));
        assert_eq!(client.calls(), 1 + delays.len());
        assert_eq!(started.elapsed(), delays.iter().sum::<Duration>());
    }

    #[tokio::test(start_paused = true)]
    async fn api_download_delivers_bytes_longer_than_declared_without_retry() {
        // Longer than declared is not truncation (a stale declared size); the actual bytes win.
        let client = ScriptedFileApiClient::default();
        client.push_bytes(&[0u8; 40]);
        let downloader = scripted_downloader(client.clone()).await;

        let bytes = downloader
            .download_media(
                &endpoint(),
                &platform_file("group-file"),
                MediaKind::File,
                Some(10),
            )
            .await
            .expect("over-declared bytes must deliver as-is");

        assert_eq!(bytes.len(), 40);
        assert_eq!(client.calls(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn api_download_without_a_declared_size_has_no_completeness_gate() {
        let client = ScriptedFileApiClient::default();
        client.push_bytes(&[0u8; 40]);
        let downloader = scripted_downloader(client.clone()).await;

        let bytes = downloader
            .download_media(
                &endpoint(),
                &platform_file("group-file"),
                MediaKind::File,
                None,
            )
            .await
            .expect("without a declared size there is nothing to gate on");

        assert_eq!(bytes.len(), 40);
        assert_eq!(client.calls(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn short_video_thumbnail_keeps_thumbnail_semantics_on_exhaustion() {
        // A video thumbnail is usually ALSO shorter than the declared video size, matching both
        // not-ready triggers. The thumbnail shape wins throughout: no stall bail while it repeats
        // (a thumbnail never grows), and on exhaustion hand the thumbnail back (the enricher
        // degrades to a photo preview) instead of the truncated-file Err.
        let client = ScriptedFileApiClient::default();
        client.push_bytes(&png_prefixed_bytes(40));
        let downloader = scripted_downloader(client.clone()).await;

        let bytes = downloader
            .download_media(
                &endpoint(),
                &platform_file("v.mp4"),
                MediaKind::Video,
                Some(100),
            )
            .await
            .expect("a persistent thumbnail keeps its Ok semantics even when short of declared");

        assert_eq!(bytes, png_prefixed_bytes(40));
        assert_eq!(
            client.calls(),
            1 + media_not_ready_retry_delays(DEFAULT_ONEBOT_MEDIA_NOT_READY_MAX_WAIT).len()
        );
    }
}
