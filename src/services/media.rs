use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Mutex, Semaphore};
use tokio::time::{Instant, sleep_until};

use crate::domain::{
    DeliveryTarget, ImType, MediaKind, MediaPart, MediaSource, MessagePart, PipelineDiagnosticKind,
    ResolvedMessage, SourceChat, TextPart, UnsupportedPart,
};

use super::transcode;
use super::transcode_cache::{self, TranscodeKind};

pub const DEFAULT_TELEGRAM_MEDIA_CONCURRENCY: usize = 4;
pub const DEFAULT_TELEGRAM_MEDIA_REQUEST_INTERVAL: Duration = Duration::from_millis(50);
/// Default wall-clock deadline for a single Telegram media download. A download runs INLINE on the
/// per-chat delivery lane and holds a download-concurrency permit for its whole duration, so a
/// stalled fetch blocks every later message from the same chat until it elapses. 45s fails a hung
/// download fast enough that one bad sticker does not pin a chat for minutes, while still allowing a
/// slow link to fetch a normal file. Configurable via `[telegram.media].download_timeout_secs`.
pub const DEFAULT_TELEGRAM_MEDIA_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(45);
/// Default cap on bytes buffered while downloading a single Telegram media file into memory.
///
/// Equal to [`crate::adapters::onebot::endpoint::ONEBOT_MAX_INLINE_RAW_BYTES`]: the largest raw
/// payload that still fits in the 64 MiB OneBot outbound wire frame after base64 plus a small
/// JSON slack (~48 MiB). A larger default would download files that cannot be inlined to OneBot.
/// Lower via `[telegram.media].max_download_bytes`; raising above the inline raw cap is rejected
/// at startup. (Keep the arithmetic in sync with `endpoint.rs`: `(64MiB − 64KiB) / 4 * 3`.)
pub const DEFAULT_TELEGRAM_MEDIA_MAX_DOWNLOAD_BYTES: usize = (64 * 1024 * 1024 - 64 * 1024) / 4 * 3;

/// Default geometry / frame rate of the GIF rendered from an animated sticker (webm video sticker
/// and `.tgs` Lottie sticker) for delivery to the remote. 256×256 @ 15 fps keeps the GIF small while
/// staying legible. Configurable via `[telegram.media].sticker_gif_max_side` / `sticker_gif_fps`.
pub const DEFAULT_STICKER_GIF_MAX_SIDE: u32 = 256;
pub const DEFAULT_STICKER_GIF_FPS: u32 = 15;

/// Hard ceiling for `sticker_gif_max_side`. The animated-sticker render allocates a `side × side × 4`
/// RGBA frame buffer (plus an equal-sized rlottie surface), so an unbounded side would overflow the
/// multiply or OOM the process. 1024 px keeps each buffer at ~4 MiB — far under the transcode RGBA
/// decode budget — and is already larger than any real sticker needs. The config layer rejects a
/// larger value outright and [`TelegramMediaEnricherOptions::with_sticker_gif`] clamps to it, so the
/// option can never carry an OOM-sized value.
pub const MAX_STICKER_GIF_SIDE: u32 = 1024;

pub trait ResolvedMessageEnricher: Send + Sync {
    fn enrich_resolved_message<'a>(
        &'a self,
        resolved: ResolvedMessage,
    ) -> Pin<Box<dyn Future<Output = ResolvedMessage> + Send + 'a>>;

    /// The per-media download byte cap this enricher enforces when it downloads media into resident
    /// `Bytes`. The pipeline reserves this conservatively for **size-unknown** media BEFORE download
    /// — so they are gated against the endpoint budget like known-size media,
    /// not left to pile up post-download — then shrinks to the actual size afterwards. An enricher
    /// that transcodes downloaded media (e.g. stickers → GIF/PNG) must ALSO bound the transcode output
    /// at this cap, so an enriched media can never exceed the reservation and force a post-enrich grow
    /// `None` = this enricher does not download (size-unknown media stay platform-file
    /// references, never resident), so there is nothing to pre-reserve.
    fn inline_media_download_cap(&self) -> Option<usize> {
        None
    }
}

impl<T> ResolvedMessageEnricher for Arc<T>
where
    T: ResolvedMessageEnricher + ?Sized,
{
    fn enrich_resolved_message<'a>(
        &'a self,
        resolved: ResolvedMessage,
    ) -> Pin<Box<dyn Future<Output = ResolvedMessage> + Send + 'a>> {
        self.as_ref().enrich_resolved_message(resolved)
    }

    fn inline_media_download_cap(&self) -> Option<usize> {
        self.as_ref().inline_media_download_cap()
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NoopResolvedMessageEnricher;

impl ResolvedMessageEnricher for NoopResolvedMessageEnricher {
    fn enrich_resolved_message<'a>(
        &'a self,
        resolved: ResolvedMessage,
    ) -> Pin<Box<dyn Future<Output = ResolvedMessage> + Send + 'a>> {
        Box::pin(async move { resolved })
    }
}

#[derive(Debug, Clone)]
pub struct ChainedResolvedMessageEnricher<A, B> {
    first: A,
    second: B,
}

impl<A, B> ChainedResolvedMessageEnricher<A, B> {
    pub fn new(first: A, second: B) -> Self {
        Self { first, second }
    }
}

impl<A, B> ResolvedMessageEnricher for ChainedResolvedMessageEnricher<A, B>
where
    A: ResolvedMessageEnricher,
    B: ResolvedMessageEnricher,
{
    fn enrich_resolved_message<'a>(
        &'a self,
        resolved: ResolvedMessage,
    ) -> Pin<Box<dyn Future<Output = ResolvedMessage> + Send + 'a>> {
        Box::pin(async move {
            let resolved = self.first.enrich_resolved_message(resolved).await;
            self.second.enrich_resolved_message(resolved).await
        })
    }

    fn inline_media_download_cap(&self) -> Option<usize> {
        // Either link may download; reserve conservatively against the larger cap.
        self.first
            .inline_media_download_cap()
            .into_iter()
            .chain(self.second.inline_media_download_cap())
            .max()
    }
}

#[derive(Debug, Clone)]
pub struct TelegramMediaEnricher<C> {
    client: C,
    options: TelegramMediaEnricherOptions,
    limiter: MediaRequestLimiter,
}

impl<C> TelegramMediaEnricher<C> {
    pub fn new(client: C) -> Self {
        let options = TelegramMediaEnricherOptions::default();
        let limiter = MediaRequestLimiter::new(
            options.max_concurrent_downloads,
            options.request_interval,
            "Telegram media limiter semaphore is never closed",
        );
        Self {
            client,
            options,
            limiter,
        }
    }

    pub fn with_options(mut self, options: TelegramMediaEnricherOptions) -> Self {
        self.options = options;
        self.limiter = MediaRequestLimiter::new(
            self.options.max_concurrent_downloads,
            self.options.request_interval,
            "Telegram media limiter semaphore is never closed",
        );
        self
    }
}

impl<C> ResolvedMessageEnricher for TelegramMediaEnricher<C>
where
    C: TelegramMediaClient,
{
    fn enrich_resolved_message<'a>(
        &'a self,
        resolved: ResolvedMessage,
    ) -> Pin<Box<dyn Future<Output = ResolvedMessage> + Send + 'a>> {
        Box::pin(async move { self.enrich_resolved(resolved).await })
    }

    fn inline_media_download_cap(&self) -> Option<usize> {
        // Each download is bounded to this many bytes (enforced while streaming), so it is the
        // conservative pre-download reservation for a size-unknown media.
        Some(self.options.max_download_bytes)
    }
}

impl<C> TelegramMediaEnricher<C>
where
    C: TelegramMediaClient,
{
    pub async fn enrich_resolved(&self, mut resolved: ResolvedMessage) -> ResolvedMessage {
        if !matches!(resolved.message.chat, SourceChat::Telegram(_)) {
            resolved.context.record_diagnostic(
                PipelineDiagnosticKind::InvariantViolation,
                "Telegram media enrichment requires a Telegram source chat",
            );
            return resolved;
        }

        // The target platform decides voice handling: QQ (NapCat) needs WAV (see
        // `enrich_telegram_media`), WeChat keeps the OGG it can already play.
        let target_im_type = match &resolved.context.stage.target {
            DeliveryTarget::Remote(target) => Some(target.endpoint.im_type),
            DeliveryTarget::Telegram(_) => None,
        };
        // The parts loop is SERIAL, so per-media download/transcode timings sum into additive
        // `enrich.*` buckets (with an `n` count and a `max`, so one slow object is not hidden).
        let timer = resolved.context.common.timer.clone();

        let mut parts = Vec::with_capacity(resolved.message.parts.len());
        let original_parts = std::mem::take(&mut resolved.message.parts);

        for part in original_parts {
            parts.push(match part {
                MessagePart::Media(media) => {
                    match self
                        .enrich_telegram_media(media, target_im_type, &timer)
                        .await
                    {
                        Ok(media) => MessagePart::Media(media),
                        Err(failure) => {
                            resolved.context.record_diagnostic(
                                PipelineDiagnosticKind::MediaFailed,
                                failure.message.clone(),
                            );
                            failure.fallback
                        }
                    }
                }
                MessagePart::Sticker(sticker) => {
                    match self.enrich_telegram_sticker(sticker, &timer).await {
                        Ok(TelegramStickerEnrichmentResult::Sticker(sticker)) => {
                            MessagePart::Sticker(sticker)
                        }
                        Ok(TelegramStickerEnrichmentResult::ConvertedMedia(media)) => {
                            MessagePart::Media(media)
                        }
                        Err(failure) => {
                            resolved.context.record_diagnostic(
                                PipelineDiagnosticKind::MediaFailed,
                                failure.message.clone(),
                            );
                            failure.fallback
                        }
                    }
                }
                other => other,
            });
        }

        resolved.message.parts = parts;
        resolved
    }

    #[allow(clippy::result_large_err)]
    async fn enrich_telegram_media(
        &self,
        mut media: MediaPart,
        target_im_type: Option<ImType>,
        timer: &crate::services::StageTimer,
    ) -> Result<MediaPart, TelegramMediaEnrichmentFailure> {
        if let MediaSource::PlatformFile { id } = &media.source {
            let file_id = id.clone();
            media.source = MediaSource::Bytes {
                bytes: self
                    .download_media(&file_id, timer)
                    .await
                    .map_err(|error| telegram_media_failure(media.kind, file_id.as_str(), error))?,
            };
        }

        if target_im_type == Some(ImType::Qq) && media.kind == MediaKind::Voice {
            self.transcode_voice_to_wav_for_qq(&mut media, timer).await;
        }

        Ok(media)
    }

    /// QQ-voice workaround: re-encode a downloaded Telegram voice note (OGG/Opus) to WAV before
    /// delivery, so NapCat takes its `handleWavFile` direct path instead of the silk-encode that
    /// crashes on non-WAV PTT (see [`transcode::ffmpeg_to_wav`]). On any transcode failure the
    /// original audio is kept — a working OGG bridge beats no voice — so this only ever helps.
    async fn transcode_voice_to_wav_for_qq(
        &self,
        media: &mut MediaPart,
        timer: &crate::services::StageTimer,
    ) {
        let MediaSource::Bytes { bytes } = &media.source else {
            return;
        };
        let transcode_span = timer.span();
        let transcoded = transcode::ffmpeg_to_wav(bytes, self.options.max_download_bytes).await;
        transcode_span.end_bucket("enrich.transcode");
        match transcoded {
            Ok(wav) => {
                media.source = MediaSource::Bytes { bytes: wav };
                media.filename = Some("voice.wav".to_owned());
                media.mime = Some("audio/wav".to_owned());
            }
            Err(error) => {
                log::warn!(
                    "failed to transcode Telegram voice to WAV for QQ delivery; sending original audio: {error}"
                );
            }
        }
    }

    #[allow(clippy::result_large_err)]
    async fn enrich_telegram_sticker(
        &self,
        mut sticker: crate::domain::StickerPart,
        timer: &crate::services::StageTimer,
    ) -> Result<TelegramStickerEnrichmentResult, TelegramMediaEnrichmentFailure> {
        if let MediaSource::PlatformFile { id } = &sticker.source {
            let file_id = id.clone();
            sticker.source = MediaSource::Bytes {
                bytes: self
                    .download_media(&file_id, timer)
                    .await
                    .map_err(|error| telegram_sticker_failure(file_id.as_str(), error))?,
            };
        }

        let MediaSource::Bytes { ref bytes } = sticker.source else {
            return Ok(TelegramStickerEnrichmentResult::Sticker(sticker));
        };

        // Dispatch by the sticker's MIME type. Telegram distinguishes its three sticker formats by
        // MIME, not by a document attribute (core.telegram.org/api/stickers): static `image/webp`,
        // animated Lottie `application/x-tgsticker`, and video `video/webm`. Each needs a different
        // transcoder — crucially `.tgs` is gzipped Lottie that ffmpeg CANNOT decode, so it goes
        // through rlottie. The output is capped at the download budget so an enriched sticker can
        // never exceed the pipeline's pre-download resident reservation; on any conversion
        // failure we fall back to the un-transcoded source (≤ the download cap), so `true_up` only
        // shrinks.
        let max_output_bytes = self.options.max_download_bytes;
        let max_side = self.options.sticker_gif_max_side;
        let fps = self.options.sticker_gif_fps;
        // Captured for the post-transcode log: the dispatch is MIME-driven, so the MIME identifies
        // the sticker FORMAT (x-tgsticker / webm / webp) — needed to tell which transcode path a
        // rendering complaint hit, without logging the source bytes.
        let mime_label = sticker.mime.clone();
        let source_len = bytes.len();
        let transcode_span = timer.span();
        // Cache key params carry the runtime geometry/byte-cap (from `[telegram.media]` config) so a
        // config change re-transcodes instead of serving a stale-geometry GIF.
        let gif_params = format!("{max_side}x{fps}x{max_output_bytes}");
        let static_params = max_output_bytes.to_string();
        let converted = match sticker.mime.as_deref() {
            Some("application/x-tgsticker") => {
                transcode_cache::cached(bytes, TranscodeKind::TgsToGif, &gif_params, || {
                    transcode::tgs_to_gif(bytes, max_output_bytes, max_side, fps)
                })
                .await
                .ok()
                .map(|gif| converted_sticker_image(gif, "sticker.gif", "image/gif"))
            }
            Some("video/webm") => {
                transcode_cache::cached(bytes, TranscodeKind::WebmToGif, &gif_params, || {
                    transcode::ffmpeg_video_to_gif(bytes, max_output_bytes, max_side, fps)
                })
                .await
                .ok()
                .map(|gif| converted_sticker_image(gif, "sticker.gif", "image/gif"))
            }
            // Static stickers (`image/webp`) and anything with an unexpected/missing MIME: convert to
            // a single-frame TRANSPARENT GIF. WeChat shows a raw webp image segment as a file and
            // flattens a PNG's alpha; a GIF image segment is shown inline and keeps transparency.
            _ => transcode_cache::cached(bytes, TranscodeKind::StaticToGif, &static_params, || {
                transcode::image_to_static_gif(bytes.to_vec(), max_output_bytes)
            })
            .await
            .ok()
            .map(|gif| converted_sticker_image(gif, "sticker.gif", "image/gif")),
        };
        transcode_span.end_bucket("enrich.transcode");

        let mime_label = mime_label.as_deref().unwrap_or("<none>");
        match converted {
            Some(media) => {
                log::debug!("transcoded TG sticker to GIF: mime={mime_label} source={source_len}B");
                Ok(TelegramStickerEnrichmentResult::ConvertedMedia(media))
            }
            None => {
                log::debug!(
                    "TG sticker not transcoded (conversion failed or skipped); delivering source: mime={mime_label} source={source_len}B"
                );
                Ok(TelegramStickerEnrichmentResult::Sticker(sticker))
            }
        }
    }

    /// `enrich.queue` = semaphore-permit wait + the mandated 50ms request-interval pace (NOT work; a
    /// large value means contention/pacing, and because the permit is held across the download it can
    /// also encode a slow PREVIOUS download). `enrich.download` = the actual byte transfer.
    async fn download_media(
        &self,
        file_id: &str,
        timer: &crate::services::StageTimer,
    ) -> Result<Vec<u8>, TelegramMediaClientError> {
        let queue_span = timer.span();
        let _permit = self.limiter.acquire().await;
        queue_span.end_bucket("enrich.queue");
        let download_span = timer.span();
        let result = self.client.download_media(file_id).await;
        download_span.end_bucket("enrich.download");
        result
    }
}

/// Tuning for [`TelegramMediaEnricher`]. Fields are private so every value is funnelled through the
/// validating [`Self::new`] / [`Self::with_sticker_gif`] constructors (or [`Default`]) — a struct
/// literal would bypass the `> 0` and size-ceiling checks and could deadlock the limiter
/// (concurrency 0) or OOM the sticker render (oversized side). Construct via
/// `new(...).with_sticker_gif(...)` or `default()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelegramMediaEnricherOptions {
    max_concurrent_downloads: usize,
    request_interval: Duration,
    /// Upper bound on bytes buffered for a single Telegram media download (enforced while
    /// streaming, see `GrammersTelegramSendClient::download_platform_media`).
    max_download_bytes: usize,
    /// Max side (px) of the GIF rendered from an animated sticker (webm/tgs). Clamped to
    /// `[1, MAX_STICKER_GIF_SIDE]` by [`Self::with_sticker_gif`].
    sticker_gif_max_side: u32,
    /// Frame rate of the GIF rendered from an animated sticker (webm/tgs). Clamped to ≥ 1.
    sticker_gif_fps: u32,
    /// Wall-clock deadline for a single Telegram media download, applied by
    /// `GrammersTelegramSendClient::download_platform_media`. Clamped to ≥ 1s by
    /// [`Self::with_download_timeout`].
    download_timeout: Duration,
}

impl TelegramMediaEnricherOptions {
    pub fn new(
        max_concurrent_downloads: usize,
        request_interval: Duration,
        max_download_bytes: usize,
    ) -> Result<Self, TelegramMediaEnricherOptionsError> {
        if max_concurrent_downloads == 0 {
            return Err(TelegramMediaEnricherOptionsError::ZeroConcurrency);
        }
        if max_download_bytes == 0 {
            return Err(TelegramMediaEnricherOptionsError::ZeroMaxDownloadBytes);
        }
        Ok(Self {
            max_concurrent_downloads,
            request_interval,
            max_download_bytes,
            sticker_gif_max_side: DEFAULT_STICKER_GIF_MAX_SIDE,
            sticker_gif_fps: DEFAULT_STICKER_GIF_FPS,
            download_timeout: DEFAULT_TELEGRAM_MEDIA_DOWNLOAD_TIMEOUT,
        })
    }

    /// The per-download byte cap. Read by the config cross-validation (against the OneBot endpoint
    /// resident-byte budget) and by the custom-emoji asset publisher.
    pub fn max_download_bytes(&self) -> usize {
        self.max_download_bytes
    }

    /// The per-download wall-clock deadline, wired into the Telegram send client at construction.
    pub fn download_timeout(&self) -> Duration {
        self.download_timeout
    }

    /// Override the per-download wall-clock deadline. Clamped to ≥ 1s so a misconfigured `0` cannot
    /// turn every download into an instant failure.
    pub fn with_download_timeout(mut self, download_timeout: Duration) -> Self {
        self.download_timeout = download_timeout.max(Duration::from_secs(1));
        self
    }

    /// Override the animated-sticker GIF geometry / frame rate. `max_side` is clamped to
    /// `[1, MAX_STICKER_GIF_SIDE]` so the option can never carry a zero-sized (divide-by-zero /
    /// empty GIF) or OOM-sized render dimension — the config layer rejects an over-ceiling value
    /// outright, and this clamp keeps the struct invariant for any other (test/embedded) caller.
    /// `fps` is clamped to ≥ 1 so the frame step can't divide by zero.
    pub fn with_sticker_gif(mut self, max_side: u32, fps: u32) -> Self {
        self.sticker_gif_max_side = max_side.clamp(1, MAX_STICKER_GIF_SIDE);
        self.sticker_gif_fps = fps.max(1);
        self
    }
}

impl Default for TelegramMediaEnricherOptions {
    fn default() -> Self {
        Self {
            max_concurrent_downloads: DEFAULT_TELEGRAM_MEDIA_CONCURRENCY,
            request_interval: DEFAULT_TELEGRAM_MEDIA_REQUEST_INTERVAL,
            max_download_bytes: DEFAULT_TELEGRAM_MEDIA_MAX_DOWNLOAD_BYTES,
            sticker_gif_max_side: DEFAULT_STICKER_GIF_MAX_SIDE,
            sticker_gif_fps: DEFAULT_STICKER_GIF_FPS,
            download_timeout: DEFAULT_TELEGRAM_MEDIA_DOWNLOAD_TIMEOUT,
        }
    }
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum TelegramMediaEnricherOptionsError {
    #[error("Telegram media enrichment concurrency must be greater than 0")]
    ZeroConcurrency,
    #[error("Telegram media max download bytes must be greater than 0")]
    ZeroMaxDownloadBytes,
}

#[derive(Debug, Clone)]
struct MediaRequestLimiter {
    semaphore: Arc<Semaphore>,
    next_request_at: Arc<Mutex<Instant>>,
    request_interval: Duration,
    closed_message: &'static str,
}

impl MediaRequestLimiter {
    fn new(
        max_concurrent_requests: usize,
        request_interval: Duration,
        closed_message: &'static str,
    ) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(max_concurrent_requests)),
            next_request_at: Arc::new(Mutex::new(Instant::now())),
            request_interval,
            closed_message,
        }
    }

    async fn acquire(&self) -> tokio::sync::SemaphorePermit<'_> {
        let permit = self.semaphore.acquire().await.expect(self.closed_message);
        self.wait_for_turn().await;
        permit
    }

    async fn wait_for_turn(&self) {
        if self.request_interval.is_zero() {
            return;
        }

        let mut next_request_at = self.next_request_at.lock().await;
        let now = Instant::now();
        if *next_request_at > now {
            sleep_until(*next_request_at).await;
        }
        *next_request_at = Instant::now() + self.request_interval;
    }
}

enum TelegramStickerEnrichmentResult {
    Sticker(crate::domain::StickerPart),
    ConvertedMedia(MediaPart),
}

/// Wrap transcoded sticker bytes as an inline image [`MediaPart`] for delivery to the remote side.
fn converted_sticker_image(bytes: Vec<u8>, filename: &str, mime: &str) -> MediaPart {
    MediaPart {
        kind: MediaKind::Image,
        source: MediaSource::Bytes { bytes },
        filename: Some(filename.to_owned()),
        mime: Some(mime.to_owned()),
        caption: Vec::new(),
        size: None,
        duration_ms: None,
        dimensions: None,
    }
}

#[derive(Debug, Clone, PartialEq)]
struct TelegramMediaEnrichmentFailure {
    message: String,
    fallback: MessagePart,
}

pub trait TelegramMediaClient: Send + Sync {
    fn download_media<'a>(
        &'a self,
        file_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, TelegramMediaClientError>> + Send + 'a>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramMediaClientError {
    pub message: String,
}

impl TelegramMediaClientError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for TelegramMediaClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TelegramMediaClientError {}

fn telegram_media_failure(
    kind: MediaKind,
    file_id: &str,
    error: TelegramMediaClientError,
) -> TelegramMediaEnrichmentFailure {
    TelegramMediaEnrichmentFailure {
        message: format!("failed to download Telegram media {file_id:?}: {error}"),
        fallback: media_fallback(kind),
    }
}

fn telegram_sticker_failure(
    file_id: &str,
    error: TelegramMediaClientError,
) -> TelegramMediaEnrichmentFailure {
    TelegramMediaEnrichmentFailure {
        message: format!("failed to download Telegram sticker {file_id:?}: {error}"),
        fallback: fallback_part("sticker", "[表情下载失败]"),
    }
}

fn media_fallback(kind: MediaKind) -> MessagePart {
    match kind {
        MediaKind::Image => fallback_part("image", "[图片下载失败]"),
        MediaKind::Animation => fallback_part("animation", "[动图下载失败]"),
        MediaKind::Video => fallback_part("video", "[视频下载失败]"),
        MediaKind::Voice | MediaKind::Audio => fallback_part("voice", "[语音下载失败]"),
        MediaKind::File => fallback_part("file", "[文件下载失败]"),
    }
}

fn fallback_part(label: impl Into<String>, text: impl Into<String>) -> MessagePart {
    MessagePart::Unsupported(UnsupportedPart {
        label: label.into(),
        fallback: vec![TextPart::plain(text)],
    })
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use super::{TelegramMediaClient, TelegramMediaClientError, TelegramMediaEnricher};
    use crate::domain::{
        BridgeDirection, BridgeMessage, DeliveryTarget, DisplayContext, Endpoint, ImType,
        IngestedMessage, MediaKind, MediaPart, MediaSource, MessageFlags, MessagePart, PeerType,
        RemoteChatId, ResolvedStage, Sender, SourceChat, SourceMessageRef,
    };

    #[test]
    fn with_sticker_gif_clamps_max_side_to_bounds() {
        use super::{MAX_STICKER_GIF_SIDE, TelegramMediaEnricherOptions};
        // Upper: an absurd side is clamped to the OOM-safe ceiling, never stored verbatim.
        let huge = TelegramMediaEnricherOptions::default().with_sticker_gif(1_000_000, 15);
        assert_eq!(huge.sticker_gif_max_side, MAX_STICKER_GIF_SIDE);
        // Lower: 0 is clamped to 1 so the render can't divide by zero / emit an empty GIF.
        let zero = TelegramMediaEnricherOptions::default().with_sticker_gif(0, 0);
        assert_eq!(zero.sticker_gif_max_side, 1);
        assert_eq!(zero.sticker_gif_fps, 1);
        // In-range values pass through unchanged.
        let ok = TelegramMediaEnricherOptions::default().with_sticker_gif(320, 20);
        assert_eq!(ok.sticker_gif_max_side, 320);
        assert_eq!(ok.sticker_gif_fps, 20);
    }

    type TelegramMediaOutcome = Result<Vec<u8>, TelegramMediaClientError>;

    #[derive(Clone)]
    struct FakeTelegramMediaClient {
        calls: Arc<Mutex<Vec<String>>>,
        outcomes: Arc<Mutex<VecDeque<TelegramMediaOutcome>>>,
    }

    impl FakeTelegramMediaClient {
        fn new(outcomes: Vec<TelegramMediaOutcome>) -> Self {
            Self {
                calls: Arc::new(Mutex::new(Vec::new())),
                outcomes: Arc::new(Mutex::new(VecDeque::from(outcomes))),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl TelegramMediaClient for FakeTelegramMediaClient {
        fn download_media<'a>(
            &'a self,
            file_id: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<Vec<u8>, TelegramMediaClientError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.calls.lock().unwrap().push(file_id.to_owned());
                self.outcomes.lock().unwrap().pop_front().unwrap()
            })
        }
    }

    fn telegram_resolved(parts: Vec<MessagePart>) -> crate::domain::ResolvedMessage {
        let chat = crate::domain::TelegramChatRef { chat_id: -100 };
        let message = BridgeMessage {
            source: SourceMessageRef::Telegram {
                chat: chat.clone(),
                msg_id: 42,
            },
            chat: SourceChat::Telegram(chat),
            sender: Sender {
                identity: crate::domain::SenderIdentity::Telegram { user_id: 7 },
                display_name: "Duo".to_owned(),
            },
            timestamp: 1,
            reply_to: None,
            thread: None,
            parts,
            flags: MessageFlags::default(),
        };

        IngestedMessage::new(BridgeDirection::TelegramToRemote, message).into_resolved(
            ResolvedStage {
                remote_chat_id: RemoteChatId(7),
                remote_sender_id: None,
                target: DeliveryTarget::Remote(crate::domain::RemoteDeliveryTarget::new(
                    Endpoint::new(ImType::Qq, "10001"),
                    RemoteChatId(7),
                    PeerType::Group,
                    "42",
                )),
                reply_to: None,
                display: DisplayContext::default(),
            },
        )
    }

    fn image_part(file_id: &str) -> MessagePart {
        MessagePart::Media(MediaPart {
            kind: MediaKind::Image,
            source: MediaSource::PlatformFile {
                id: file_id.to_owned(),
            },
            filename: None,
            mime: None,
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        })
    }

    #[tokio::test]
    async fn telegram_media_enricher_downloads_platform_file_to_bytes() {
        let client = FakeTelegramMediaClient::new(vec![Ok(vec![1, 2, 3])]);
        let enricher = TelegramMediaEnricher::new(client.clone());

        let enriched = enricher
            .enrich_resolved(telegram_resolved(vec![image_part("tg-photo-1")]))
            .await;

        let MessagePart::Media(media) = &enriched.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(
            media.source,
            MediaSource::Bytes {
                bytes: vec![1, 2, 3]
            }
        );
        assert_eq!(client.calls(), vec!["tg-photo-1"]);
        assert!(enriched.context.diagnostics().is_empty());
    }

    fn voice_part(file_id: &str) -> MessagePart {
        MessagePart::Media(MediaPart {
            kind: MediaKind::Voice,
            source: MediaSource::PlatformFile {
                id: file_id.to_owned(),
            },
            filename: None,
            mime: Some("audio/ogg".to_owned()),
            caption: Vec::new(),
            size: None,
            duration_ms: Some(1200),
            dimensions: None,
        })
    }

    #[tokio::test]
    async fn qq_image_is_not_voice_transcoded() {
        // Only voice is rewritten for QQ; an image keeps its downloaded bytes verbatim.
        let client = FakeTelegramMediaClient::new(vec![Ok(vec![1, 2, 3])]);
        let enricher = TelegramMediaEnricher::new(client);

        let enriched = enricher
            .enrich_resolved(telegram_resolved(vec![image_part("tg-photo-1")]))
            .await;

        let MessagePart::Media(media) = &enriched.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(
            media.source,
            MediaSource::Bytes {
                bytes: vec![1, 2, 3]
            }
        );
    }

    #[tokio::test]
    async fn qq_voice_transcode_falls_back_to_original_on_undecodable_audio() {
        // Garbage "audio" can't be transcoded; the enricher must keep the original bytes (a working
        // OGG bridge beats a dropped voice) rather than fail the part.
        let client = FakeTelegramMediaClient::new(vec![Ok(vec![0xDE, 0xAD, 0xBE, 0xEF])]);
        let enricher = TelegramMediaEnricher::new(client);

        let enriched = enricher
            .enrich_resolved(telegram_resolved(vec![voice_part("tg-voice-1")]))
            .await;

        let MessagePart::Media(media) = &enriched.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(media.kind, MediaKind::Voice);
        assert_eq!(
            media.source,
            MediaSource::Bytes {
                bytes: vec![0xDE, 0xAD, 0xBE, 0xEF]
            }
        );
        assert!(enriched.context.diagnostics().is_empty());
    }

    #[tokio::test]
    async fn telegram_media_download_failure_becomes_visible_fallback() {
        let client = FakeTelegramMediaClient::new(vec![Err(TelegramMediaClientError::new(
            "download failed",
        ))]);
        let enricher = TelegramMediaEnricher::new(client);

        let enriched = enricher
            .enrich_resolved(telegram_resolved(vec![image_part("tg-photo-1")]))
            .await;

        assert!(matches!(
            &enriched.message.parts[0],
            MessagePart::Unsupported(unsupported)
                if unsupported.label == "image"
                    && unsupported.fallback[0].text == "[图片下载失败]"
        ));
        assert_eq!(enriched.context.diagnostics().len(), 1);
        assert_eq!(
            enriched.context.diagnostics()[0].kind,
            crate::domain::PipelineDiagnosticKind::MediaFailed
        );
    }

    fn tgs_sticker_part(file_id: &str) -> MessagePart {
        MessagePart::Sticker(crate::domain::StickerPart {
            source: MediaSource::PlatformFile {
                id: file_id.to_owned(),
            },
            alt: Some("🙂".to_owned()),
            mime: Some("application/x-tgsticker".to_owned()),
            platform_id: Some(file_id.to_owned()),
            size: None,
        })
    }

    /// A minimal valid Lottie (one red rectangle, 15 frames) gzipped into a `.tgs`.
    fn minimal_tgs() -> Vec<u8> {
        use std::io::Write;
        const LOTTIE: &str = r#"{"v":"5.5.2","fr":30,"ip":0,"op":15,"w":256,"h":256,"layers":[{"ty":4,"ind":0,"ip":0,"op":15,"st":0,"sr":1,"bm":0,"ks":{"o":{"a":0,"k":100},"r":{"a":0,"k":0},"p":{"a":0,"k":[128,128]},"a":{"a":0,"k":[0,0]},"s":{"a":0,"k":[100,100]}},"shapes":[{"ty":"gr","it":[{"ty":"rc","d":1,"s":{"a":0,"k":[120,120]},"p":{"a":0,"k":[0,0]},"r":{"a":0,"k":0}},{"ty":"fl","c":{"a":0,"k":[1,0,0,1]},"o":{"a":0,"k":100}},{"ty":"tr","p":{"a":0,"k":[0,0]},"a":{"a":0,"k":[0,0]},"s":{"a":0,"k":[100,100]},"r":{"a":0,"k":0},"o":{"a":0,"k":100}}]}]}]}"#;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(LOTTIE.as_bytes()).unwrap();
        encoder.finish().unwrap()
    }

    // Requires the system rlottie library (CI installs librlottie-dev); ffmpeg cannot decode Lottie.
    #[tokio::test]
    async fn telegram_tgs_sticker_is_dispatched_to_rlottie_and_rendered_to_gif() {
        let client = FakeTelegramMediaClient::new(vec![Ok(minimal_tgs())]);
        let enricher = TelegramMediaEnricher::new(client.clone());

        let enriched = enricher
            .enrich_resolved(telegram_resolved(vec![tgs_sticker_part("tgs-1")]))
            .await;

        // The `.tgs` MIME routes to rlottie (not the PNG/webp path) and the sticker becomes an
        // inline GIF image part.
        let MessagePart::Media(media) = &enriched.message.parts[0] else {
            panic!(
                "expected converted media, got {:?}",
                enriched.message.parts[0]
            );
        };
        assert_eq!(media.mime.as_deref(), Some("image/gif"));
        let MediaSource::Bytes { bytes } = &media.source else {
            panic!("expected inline bytes");
        };
        assert!(crate::services::transcode::is_gif(bytes));
        assert_eq!(client.calls(), vec!["tgs-1"]);
    }
}
