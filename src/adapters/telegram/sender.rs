use std::future::Future;
use std::io::Cursor;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use grammers_client::media::Attribute;
use grammers_client::media::Downloadable;
use grammers_client::media::InputMedia;
use grammers_client::media::Media;
use grammers_client::media::Uploaded;
use grammers_client::message::{Button, InputMessage, ReplyMarkup};
use grammers_client::session::types::{PeerId, PeerKind, PeerRef};
use grammers_client::{Client, InvocationError};
use grammers_session::Session;
use grammers_session::storages::SqliteSession;
use grammers_tl_types as tl;
use grammers_tl_types::{Deserializable, Serializable};

use crate::app::control::{
    TelegramControlCallbackCache, TelegramControlResponse, TelegramControlResponseMode,
    TelegramControlTarget,
};
use crate::delivery::{AlbumDeliveryResults, TelegramDeliveryError, TelegramSender};
use crate::domain::{
    LocationPart, MediaSource, RenderItem, TelegramChatRef, TelegramDeliveryTarget,
    TelegramMediaInput, TelegramMessageRef, TelegramRenderMessage, TelegramRenderTarget,
    TelegramTextEntity, TelegramTextEntityKind,
};
use crate::pipelines::{
    ArchiveTopicCreator, CreateArchiveTopicRequest, RemoteToTelegramResolveError,
};
// The clamp shared with the resolver's lazy title sync: create, rename and the stored/compared
// title must agree on the effective (128-char-capped) value, or an over-long name would re-fire
// the rename RPC on every message.
use crate::pipelines::remote_to_telegram::clamp_archive_topic_title;
// The container sniffers are shared with the renderer's album grouping (services::transcode) BY
// DESIGN: the render-side run-breaker and this send-side sticker reroute must agree on what counts
// as a sticker container, or a member would break the album run yet still ride in it (or vice
// versa).
use crate::services::mp4::video_geometry;
use crate::services::transcode::{is_webm, is_webp};
use crate::services::{TelegramMediaClient, TelegramMediaClientError};
use tokio::time::{Instant, timeout_at};

use super::flood_wait::{
    invoke_with_flood_wait, invoke_with_retry, is_ambiguous_send_rpc, is_transient_send_rpc,
    recover_upload_invocation_error,
};

pub const TELEGRAM_PLATFORM_FILE_ID_PREFIX: &str = "grammers-input-file-location:";

/// Telegram caps a single media group (album) at 10 items; a longer image run is split into
/// successive `send_album` calls of at most this many photos each.
const TELEGRAM_ALBUM_MAX_ITEMS: usize = 10;

/// Retry budget for the message/media send path's flood-wait handling.
const MAX_FLOOD_RETRIES: u32 = 3;

/// Honor a server-mandated 420 wait (FLOOD_WAIT/SLOWMODE_WAIT) up to this bound by sleeping the
/// FULL value inside the per-chat delivery lane (rate-limit waiting happens inside the adapter);
/// only the flooded chat's lane blocks. Sleeping less than the mandated value would
/// feed the active flood with a doomed premature retry (Telegram may extend the penalty), so
/// waits above the bound fail fast instead of capping. Note grammers' default `AutoSleep` policy
/// already absorbs the first ≤60s flood inside `Client::invoke`; the shared
/// [`invoke_with_flood_wait`] handles repeats and the 60s–300s band. A long wait does hold the
/// lane's in-flight resident-byte reservation for its duration (bounded by `MAX_FLOOD_RETRIES`).
const MAX_FLOOD_WAIT_SECS: u32 = 300;

/// Flood budget for the archive-topic RENAME (`edit_forum_topic_title`). The rename is cosmetic —
/// unlike creation it is not a delivery precondition — so it must never pin the chat's delivery
/// lane behind the 300s×3 create/send budget above. Honor at most ONE short mandated wait; any
/// longer or repeated 420 fails the sync open: the caller leaves `archive_topic.title` stale and
/// a later message retries.
const EDIT_TOPIC_MAX_FLOOD_WAIT_SECS: u32 = 30;
const EDIT_TOPIC_MAX_FLOOD_RETRIES: u32 = 1;

/// Re-drive a message/media send (`send_message` or `send_album`) this many times on a transient
/// *pre-creation* server error (`INTERDC_CALL_ERROR`) before giving up. Kept small because the
/// retry nests [`invoke_with_flood_wait`], so each server retry can itself absorb up to
/// `MAX_FLOOD_RETRIES` 420 waits — a large budget would let a 420×server interleave stall the
/// per-source lane for minutes.
///
/// Set to 2 from prod data (guava_u, 2026-07): INTERDC is rare (~1/day, ~0.075% of sends) and one
/// retry at the backoff below already rescued 2 of 3 observed events; the 3rd was a multi-second
/// DC event still failing ~4s in, which no economical number of quick retries catches (blocking the
/// serial lane for seconds to chase it is worse than giving up to `DeliveryUnknown`, which may have
/// delivered anyway). The observed retries never interleaved with a 420, so the compounding worst
/// case stayed theoretical. 2 is cheap insurance for a borderline ~1s blip; 3+ / a longer backoff
/// would trade lane availability for events that are really outages.
const MAX_SERVER_RETRIES: u32 = 2;

/// Fixed pause between server-error retries. Unlike 420 these carry no server-mandated wait, so
/// this is a small fixed backoff to let a brief Telegram inter-DC blip clear; it holds the
/// per-source lane for its duration, hence kept short.
const SERVER_RETRY_BACKOFF: Duration = Duration::from_millis(500);

static TELEGRAM_RANDOM_ID_COUNTER: AtomicI64 = AtomicI64::new(1);

#[derive(Debug, Clone, Copy, Default)]
pub struct TelegramSendRequestBuilder;

impl TelegramSendRequestBuilder {
    pub fn build(
        &self,
        target: &TelegramDeliveryTarget,
        item: &RenderItem<TelegramRenderMessage>,
    ) -> TelegramSendRequest {
        match &item.target.target {
            TelegramRenderTarget::Text => TelegramSendRequest::Text {
                target: target.clone(),
                reply_to: item.target.reply_to.clone(),
                text: item.target.content.clone(),
                entities: item.target.entities.clone(),
            },
            TelegramRenderTarget::Html => TelegramSendRequest::Html {
                target: target.clone(),
                reply_to: item.target.reply_to.clone(),
                content: item.target.content.clone(),
                entities: item.target.entities.clone(),
            },
            TelegramRenderTarget::Photo {
                media,
                caption,
                spoiler,
            } => TelegramSendRequest::Photo {
                target: target.clone(),
                reply_to: item.target.reply_to.clone(),
                media: media.clone(),
                caption: caption.clone(),
                entities: item.target.entities.clone(),
                spoiler: *spoiler,
            },
            TelegramRenderTarget::Document {
                media,
                filename,
                caption,
                spoiler,
                animated,
            } => TelegramSendRequest::Document {
                target: target.clone(),
                reply_to: item.target.reply_to.clone(),
                media: media.clone(),
                filename: filename.clone(),
                caption: caption.clone(),
                entities: item.target.entities.clone(),
                spoiler: *spoiler,
                animated: *animated,
            },
            TelegramRenderTarget::Voice { media, caption } => TelegramSendRequest::Voice {
                target: target.clone(),
                reply_to: item.target.reply_to.clone(),
                media: media.clone(),
                caption: caption.clone(),
                entities: item.target.entities.clone(),
            },
            TelegramRenderTarget::Video {
                media,
                filename,
                caption,
                spoiler,
            } => TelegramSendRequest::Video {
                target: target.clone(),
                reply_to: item.target.reply_to.clone(),
                media: media.clone(),
                filename: filename.clone(),
                caption: caption.clone(),
                entities: item.target.entities.clone(),
                spoiler: *spoiler,
            },
            TelegramRenderTarget::Sticker {
                media,
                header_button,
            } => TelegramSendRequest::Sticker {
                target: target.clone(),
                reply_to: item.target.reply_to.clone(),
                media: media.clone(),
                header_button: header_button.clone(),
            },
            TelegramRenderTarget::Location(location) => TelegramSendRequest::Location {
                target: target.clone(),
                reply_to: item.target.reply_to.clone(),
                location: location.clone(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum TelegramSendRequest {
    Text {
        target: TelegramDeliveryTarget,
        reply_to: Option<TelegramMessageRef>,
        text: String,
        entities: Vec<TelegramTextEntity>,
    },
    // The card path. Despite the name, this is now built from explicit formatting entities (NOT an
    // HTML string): grammers' HTML parser can't carry custom-emoji entities, so the sender avatar
    // badge would be lost. Sent as plaintext + entities with the web-page preview enabled.
    Html {
        target: TelegramDeliveryTarget,
        reply_to: Option<TelegramMessageRef>,
        content: String,
        entities: Vec<TelegramTextEntity>,
    },
    Photo {
        target: TelegramDeliveryTarget,
        reply_to: Option<TelegramMessageRef>,
        media: TelegramMediaInput,
        caption: Option<String>,
        entities: Vec<TelegramTextEntity>,
        /// Blur the media behind a tap-to-reveal spoiler (a `collapse`d sender).
        spoiler: bool,
    },
    Document {
        target: TelegramDeliveryTarget,
        reply_to: Option<TelegramMessageRef>,
        media: TelegramMediaInput,
        filename: Option<String>,
        caption: Option<String>,
        entities: Vec<TelegramTextEntity>,
        spoiler: bool,
        /// Upload with `documentAttributeAnimated` + the gif MIME (animated GIF promoted by the
        /// enricher) so Telegram renders an autoplaying GIF, not a plain file.
        animated: bool,
    },
    Voice {
        target: TelegramDeliveryTarget,
        reply_to: Option<TelegramMessageRef>,
        media: TelegramMediaInput,
        caption: Option<String>,
        entities: Vec<TelegramTextEntity>,
    },
    Video {
        target: TelegramDeliveryTarget,
        reply_to: Option<TelegramMessageRef>,
        media: TelegramMediaInput,
        filename: Option<String>,
        caption: Option<String>,
        entities: Vec<TelegramTextEntity>,
        spoiler: bool,
    },
    Sticker {
        target: TelegramDeliveryTarget,
        reply_to: Option<TelegramMessageRef>,
        media: TelegramMediaInput,
        header_button: Option<String>,
    },
    Location {
        target: TelegramDeliveryTarget,
        reply_to: Option<TelegramMessageRef>,
        location: LocationPart,
    },
}

#[derive(Clone)]
pub struct TelegramActionSender<C> {
    client: C,
    builder: TelegramSendRequestBuilder,
}

impl<C> TelegramActionSender<C> {
    pub fn new(client: C) -> Self {
        Self {
            client,
            builder: TelegramSendRequestBuilder,
        }
    }
}

impl<C> TelegramSender for TelegramActionSender<C>
where
    C: TelegramSendClient + Clone + Send + Sync,
{
    fn send<'a>(
        &'a self,
        target: &'a TelegramDeliveryTarget,
        item: &'a RenderItem<TelegramRenderMessage>,
    ) -> Pin<Box<dyn Future<Output = Result<TelegramMessageRef, TelegramDeliveryError>> + Send + 'a>>
    {
        Box::pin(async move {
            let request = self.builder.build(target, item);
            self.client.send_request(request).await
        })
    }

    fn send_album<'a>(
        &'a self,
        target: &'a TelegramDeliveryTarget,
        items: &'a [&'a RenderItem<TelegramRenderMessage>],
    ) -> Pin<Box<dyn Future<Output = AlbumDeliveryResults> + Send + 'a>> {
        Box::pin(async move {
            let requests = items
                .iter()
                .map(|item| self.builder.build(target, item))
                .collect::<Vec<_>>();
            self.client.send_album(requests).await
        })
    }
}

pub trait TelegramSendClient: Send + Sync {
    fn send_request<'a>(
        &'a self,
        request: TelegramSendRequest,
    ) -> Pin<Box<dyn Future<Output = Result<TelegramMessageRef, TelegramDeliveryError>> + Send + 'a>>;

    /// Deliver a batch of (photo) requests as one or more Telegram albums. The returned vec is
    /// aligned 1:1 with `requests`. The default implementation sends each request on its own, so
    /// test fakes keep working unchanged; [`GrammersTelegramSendClient`] overrides this to issue real
    /// `send_album` calls chunked to Telegram's per-group limit.
    fn send_album<'a>(
        &'a self,
        requests: Vec<TelegramSendRequest>,
    ) -> Pin<Box<dyn Future<Output = AlbumDeliveryResults> + Send + 'a>> {
        Box::pin(async move {
            let mut results = Vec::with_capacity(requests.len());
            for request in requests {
                results.push(self.send_request(request).await);
            }
            results
        })
    }
}

#[derive(Clone)]
pub struct GrammersTelegramSendClient {
    client: Client,
    /// The same session grammers caches inbound peers into. Read via [`Session::peer_ref`] to
    /// recover a peer's real `access_hash` when resolving a chat id (see
    /// [`Self::peer_ref_from_chat_id`]).
    session: Arc<SqliteSession>,
    /// Upper bound on bytes buffered for a single media download (enforced while streaming in
    /// `download_platform_media`). Defaults generously; set from config via
    /// [`Self::with_max_download_bytes`].
    max_download_bytes: usize,
    /// Wall-clock deadline for a single media download (enforced in `download_platform_media`). A
    /// download holds a download-concurrency permit AND blocks its per-chat lane for its whole
    /// duration, so a stalled fetch (half-open peer, throttled link) would otherwise pin the lane
    /// until it elapses. Set from config via [`Self::with_download_timeout`].
    download_timeout: Duration,
}

impl GrammersTelegramSendClient {
    pub fn new(client: Client, session: Arc<SqliteSession>) -> Self {
        Self {
            client,
            session,
            max_download_bytes: crate::services::DEFAULT_TELEGRAM_MEDIA_MAX_DOWNLOAD_BYTES,
            download_timeout: crate::services::DEFAULT_TELEGRAM_MEDIA_DOWNLOAD_TIMEOUT,
        }
    }

    /// Cap the bytes a single media download may buffer into memory. A download that exceeds the
    /// cap fails fast instead of accumulating without limit.
    pub fn with_max_download_bytes(mut self, max_download_bytes: usize) -> Self {
        self.max_download_bytes = max_download_bytes;
        self
    }

    /// Set the wall-clock deadline for a single media download. A download that exceeds it fails
    /// fast so one hung fetch cannot pin its per-chat lane for minutes. Clamped to ≥ 1s so a `0`
    /// (which would make `timeout_at` fire immediately and silently fail every download) can never
    /// reach the deadline, regardless of caller — the config layer also clamps, this guards the
    /// low-level boundary too.
    pub fn with_download_timeout(mut self, download_timeout: Duration) -> Self {
        self.download_timeout = download_timeout.max(Duration::from_secs(1));
        self
    }

    /// Resolves a Bot-API chat id to a [`PeerRef`], preferring the real `access_hash` grammers has
    /// cached for the peer. grammers `auto_cache_peers` (on by default) persists every full,
    /// non-min inbound peer into [`Self::session`], so [`Session::peer_ref`] returns the channel's
    /// real authority once it has been seen via any update. Channels reject the ambient
    /// `access_hash = 0` with `CHANNEL_INVALID`, so the ambient ref is only a fallback for peers
    /// not yet cached (a channel never seen via an update — cold cache — or a transient
    /// session-store error). Users and small groups work with the ambient hash regardless.
    async fn peer_ref_from_chat_id(&self, chat_id: i64) -> Result<PeerRef, TelegramDeliveryError> {
        let peer_id = peer_id_from_chat_id(chat_id)?;
        let peer_ref = match self.session.peer_ref(peer_id).await {
            Ok(Some(cached)) => cached,
            Ok(None) => peer_id.to_ambient_ref(),
            Err(error) => {
                log::warn!(
                    "Telegram session peer lookup failed for chat {chat_id}: {error}; \
                     falling back to ambient access hash"
                );
                peer_id.to_ambient_ref()
            }
        };
        Ok(peer_ref)
    }

    async fn send(
        &self,
        request: TelegramSendRequest,
    ) -> Result<TelegramMessageRef, TelegramDeliveryError> {
        let target = telegram_send_target(&request);
        let chat_id = target.chat_id;
        let peer = self.peer_ref_from_chat_id(chat_id).await?;
        let input = self.input_message_from_send_request(request).await?;
        let sent = invoke_with_retry(
            "send_message",
            &format!("chat {chat_id}"),
            MAX_FLOOD_WAIT_SECS,
            MAX_FLOOD_RETRIES,
            MAX_SERVER_RETRIES,
            SERVER_RETRY_BACKOFF,
            || self.client.send_message(peer, input.clone()),
        )
        .await
        .map_err(telegram_delivery_error)?;

        Ok(TelegramMessageRef {
            chat: TelegramChatRef { chat_id },
            msg_id: sent.id(),
        })
    }

    async fn input_message_from_send_request(
        &self,
        request: TelegramSendRequest,
    ) -> Result<InputMessage, TelegramDeliveryError> {
        let reply_to =
            reply_to_message_id(telegram_send_target(&request), telegram_reply_to(&request));

        match request {
            TelegramSendRequest::Text { text, entities, .. } => Ok(InputMessage::new()
                .text(text)
                .fmt_entities(telegram_text_entities(&entities)?)
                .reply_to(reply_to)),
            TelegramSendRequest::Html {
                content, entities, ..
            } => Ok(InputMessage::new()
                .text(content)
                .fmt_entities(telegram_text_entities(&entities)?)
                // Cards want the web-page preview; without link_preview(true) grammers sets
                // no_webpage=true and the preview is suppressed.
                .link_preview(true)
                .reply_to(reply_to)),
            TelegramSendRequest::Photo {
                media,
                caption,
                entities,
                spoiler,
                ..
            } => {
                let input = InputMessage::new()
                    .text(caption.unwrap_or_default())
                    .fmt_entities(telegram_text_entities(&entities)?)
                    .reply_to(reply_to);
                self.apply_photo_media(input, media, spoiler).await
            }
            TelegramSendRequest::Document {
                media,
                filename,
                caption,
                entities,
                spoiler,
                animated,
                ..
            } => {
                let input = InputMessage::new()
                    .text(caption.unwrap_or_default())
                    .fmt_entities(telegram_text_entities(&entities)?)
                    .reply_to(reply_to);
                self.apply_document_media(input, media, filename, None, spoiler, animated)
                    .await
            }
            TelegramSendRequest::Voice {
                media,
                caption,
                entities,
                ..
            } => {
                let input = InputMessage::new()
                    .text(caption.unwrap_or_default())
                    .fmt_entities(telegram_text_entities(&entities)?)
                    .reply_to(reply_to);
                self.apply_document_media(
                    input,
                    media,
                    Some("voice.ogg".to_owned()),
                    Some(Attribute::Voice {
                        duration: Duration::ZERO,
                        waveform: None,
                    }),
                    // Voice is audio — Telegram has no spoiler for it.
                    false,
                    false,
                )
                .await
            }
            TelegramSendRequest::Video {
                media,
                filename,
                caption,
                entities,
                spoiler,
                ..
            } => {
                // Telegram does not probe uploads: without the real size and length a video
                // renders in a guessed frame (wrong aspect ratio, often square) and shows 0:00.
                let (filename, attribute) = video_document_spec(&media, filename);
                let input = InputMessage::new()
                    .text(caption.unwrap_or_default())
                    .fmt_entities(telegram_text_entities(&entities)?)
                    .reply_to(reply_to);
                self.apply_document_media(
                    input,
                    media,
                    Some(filename),
                    Some(attribute),
                    spoiler,
                    false,
                )
                .await
            }
            TelegramSendRequest::Sticker {
                media,
                header_button,
                ..
            } => {
                // Use the topic-resolved `reply_to` computed above like every other branch: with no
                // real reply it falls back to the target's forum-topic id, so a lone sticker threads
                // into its archive topic instead of landing in the forum's General.
                let mut input = InputMessage::new().reply_to(reply_to);
                // Stickers can't carry a caption — surface the sender header as a one-button inline
                // keyboard below the sticker (`tg://sticker` is an inert placeholder URL).
                if let Some(header) = header_button {
                    input = input.reply_markup(ReplyMarkup::from_buttons(&[vec![Button::url(
                        header,
                        "tg://sticker",
                    )]]));
                }
                self.apply_sticker_media(input, media).await
            }
            TelegramSendRequest::Location {
                location,
                target,
                reply_to,
            } => Ok(InputMessage::new()
                .text("")
                .reply_to(reply_to_message_id(&target, reply_to.as_ref()))
                .media(input_location_media(location))),
        }
    }

    async fn apply_photo_media(
        &self,
        input: InputMessage,
        media: TelegramMediaInput,
        spoiler: bool,
    ) -> Result<InputMessage, TelegramDeliveryError> {
        match media {
            // grammers' `.photo_url()`/`.photo()` hardcode spoiler=false (the flag is a private
            // field), so a `collapse`d sender's photo is built as raw TL media with spoiler=true.
            TelegramMediaInput::Source(MediaSource::Url(url)) => Ok(if spoiler {
                input.media(spoiler_photo_external(url))
            } else {
                input.photo_url(url)
            }),
            TelegramMediaInput::Source(MediaSource::Bytes { bytes }) => {
                // A sticker part can be rendered as a Photo item (multi-sticker, or a sticker
                // alongside other media — see render::telegram). After enrichment such a part
                // carries WEBM bytes (animated mface transcoded to a VP9 video sticker) or WEBP
                // bytes (static sticker). `inputMediaUploadedPhoto` accepts only JPEG/PNG, so
                // either container is rejected as a photo — reroute both through the set-less
                // sticker document path so they render as real stickers (mirrors
                // `apply_sticker_media`). True still images (JPEG/PNG) keep the photo upload.
                // (Telegram can't spoiler a native sticker, so a sticker rerouted here is not blurred.)
                if let Some((filename, mime)) = sticker_document_spec(&bytes) {
                    return self
                        .apply_sticker_document(input, bytes, filename, mime)
                        .await;
                }
                let uploaded = self.upload_bytes(bytes, "photo.jpg").await?;
                Ok(if spoiler {
                    input.media(spoiler_photo_uploaded(uploaded))
                } else {
                    input.photo(uploaded)
                })
            }
            TelegramMediaInput::Source(MediaSource::PlatformFile { id }) => {
                Err(unsupported_media_source("Telegram photo", &id))
            }
            TelegramMediaInput::ExistingTelegramFile { id } => {
                Err(unsupported_media_source("Telegram photo", &id))
            }
        }
    }

    async fn apply_document_media(
        &self,
        input: InputMessage,
        media: TelegramMediaInput,
        filename: Option<String>,
        attribute: Option<Attribute>,
        spoiler: bool,
        animated: bool,
    ) -> Result<InputMessage, TelegramDeliveryError> {
        let filename = filename.unwrap_or_else(|| "file.bin".to_owned());
        match media {
            TelegramMediaInput::Source(MediaSource::Url(url)) => {
                // `.attribute()` is a no-op on an external (url) document in grammers, so the only
                // difference for the spoiler path is the flag itself. (`animated` is likewise
                // unattachable to an external document; OneBot animations always arrive as Bytes
                // after enrichment, so a Url animation only degrades to a plain document.)
                if spoiler {
                    return Ok(input.media(spoiler_document_external(url)));
                }
                let mut input = input.document_url(url);
                if let Some(attribute) = attribute {
                    input = input.attribute(attribute);
                }
                Ok(input)
            }
            TelegramMediaInput::Source(MediaSource::Bytes { bytes }) => {
                let uploaded = self.upload_bytes(bytes, filename.clone()).await?;
                Ok(input.media(uploaded_document_media(
                    uploaded, filename, attribute, spoiler, animated,
                )))
            }
            TelegramMediaInput::Source(MediaSource::PlatformFile { id }) => {
                Err(unsupported_media_source("Telegram document", &id))
            }
            TelegramMediaInput::ExistingTelegramFile { id } => {
                Err(unsupported_media_source("Telegram document", &id))
            }
        }
    }

    async fn apply_sticker_media(
        &self,
        input: InputMessage,
        media: TelegramMediaInput,
    ) -> Result<InputMessage, TelegramDeliveryError> {
        match media {
            TelegramMediaInput::Source(MediaSource::Url(url)) => Ok(input.photo_url(url)),
            TelegramMediaInput::Source(MediaSource::Bytes { bytes }) => {
                match sticker_document_spec(&bytes) {
                    // Send as a real set-less sticker (DocumentAttributeSticker) so Telegram renders
                    // it as a sticker, not an opaque `sticker.webm` file. The enricher emits WEBM
                    // (VP9/512px/≤3s — a valid Telegram video sticker) for animated mface, WEBP for
                    // static.
                    Some((filename, mime)) => {
                        self.apply_sticker_document(input, bytes, filename, mime)
                            .await
                    }
                    // A non-sticker container (e.g. a GIF that survived a failed WEBM transcode)
                    // can't carry DocumentAttributeSticker; keep the document path so it still
                    // delivers.
                    None => {
                        let filename = sticker_upload_filename(&bytes);
                        self.upload_sticker_document(input, bytes, filename).await
                    }
                }
            }
            TelegramMediaInput::Source(MediaSource::PlatformFile { id }) => {
                Err(unsupported_media_source("Telegram sticker", &id))
            }
            TelegramMediaInput::ExistingTelegramFile { id } => {
                Err(unsupported_media_source("Telegram sticker", &id))
            }
        }
    }

    /// Send sticker bytes as a real Telegram sticker: a set-less uploaded document carrying
    /// `DocumentAttributeSticker`. grammers' high-level `Attribute` enum has no sticker variant, so
    /// this drops to the raw `InputMediaUploadedDocument` — otherwise Telegram renders the upload
    /// as a plain file (`sticker.webm`) instead of a sticker.
    async fn apply_sticker_document(
        &self,
        input: InputMessage,
        bytes: Vec<u8>,
        filename: &'static str,
        mime: &'static str,
    ) -> Result<InputMessage, TelegramDeliveryError> {
        // Read the sticker's pixel size before the bytes are moved into the upload. Telegram clients
        // (notably the macOS native client) need DocumentAttributeImageSize to render an uploaded
        // webp as an inline sticker; without it they fall back to a generic downloadable-file display.
        let image_size = crate::services::transcode::image_dimensions(&bytes);
        let uploaded = self.upload_bytes(bytes, filename).await?;
        let mut attributes: Vec<tl::enums::DocumentAttribute> = vec![
            tl::types::DocumentAttributeFilename {
                file_name: filename.to_owned(),
            }
            .into(),
            tl::types::DocumentAttributeSticker {
                mask: false,
                alt: "😊".to_owned(),
                stickerset: tl::enums::InputStickerSet::Empty,
                mask_coords: None,
            }
            .into(),
        ];
        if let Some((width, height)) = image_size {
            attributes.push(
                tl::types::DocumentAttributeImageSize {
                    w: i32::try_from(width).unwrap_or(i32::MAX),
                    h: i32::try_from(height).unwrap_or(i32::MAX),
                }
                .into(),
            );
        }
        let media = tl::types::InputMediaUploadedDocument {
            nosound_video: false,
            force_file: false,
            spoiler: false,
            file: uploaded.raw,
            thumb: None,
            mime_type: mime.to_owned(),
            attributes,
            stickers: None,
            video_cover: None,
            video_timestamp: None,
            ttl_seconds: None,
        };
        Ok(input.media(media))
    }

    async fn upload_sticker_document(
        &self,
        input: InputMessage,
        bytes: Vec<u8>,
        filename: &'static str,
    ) -> Result<InputMessage, TelegramDeliveryError> {
        let is_video = filename.ends_with(".webm");
        let uploaded = self.upload_bytes(bytes, filename).await?;
        let mut input = input
            .document(uploaded)
            .attribute(Attribute::FileName(filename.to_owned()));
        if is_video {
            // Without a video attribute Telegram shows the webm as a plain file attachment.
            input = input.attribute(Attribute::Video {
                round_message: false,
                supports_streaming: true,
                duration: Duration::ZERO,
                w: 0,
                h: 0,
            });
        }
        Ok(input)
    }

    async fn upload_bytes(
        &self,
        bytes: Vec<u8>,
        filename: impl Into<String>,
    ) -> Result<grammers_client::media::Uploaded, TelegramDeliveryError> {
        let filename = filename.into();
        let size = bytes.len();
        let bytes = &bytes;
        // upload_stream wraps chunk-invoke failures in io::Error; recover the InvocationError
        // so a mandated 420 wait on a SaveFilePart chunk gets the same in-lane sleep as
        // send_message (the whole upload restarts under a fresh file_id — bounded by the
        // retry budget and max_download_bytes).
        invoke_with_flood_wait(
            "upload_media",
            &format!("{size}-byte {filename}"),
            MAX_FLOOD_WAIT_SECS,
            MAX_FLOOD_RETRIES,
            || {
                let filename = filename.clone();
                async move {
                    let mut stream = Cursor::new(bytes.as_slice());
                    self.client
                        .upload_stream(&mut stream, size, filename)
                        .await
                        .map_err(recover_upload_invocation_error)
                }
            },
        )
        .await
        .map_err(|error| {
            TelegramDeliveryError::failed(format!("failed to upload Telegram media: {error}"))
        })
    }

    async fn download_platform_media(
        &self,
        file_id: &str,
    ) -> Result<Vec<u8>, TelegramMediaClientError> {
        let handle = decode_telegram_platform_file_id(file_id)?;
        let mut download = self.client.iter_download(&handle);
        let mut bytes = Vec::new();

        // Bound the WHOLE download by a wall-clock deadline so a stalled chunk read cannot pin a
        // download-concurrency permit forever and starve the limiter.
        // The byte cap below still guards size; this guards time.
        let deadline = Instant::now() + self.download_timeout;
        loop {
            let next = match timeout_at(deadline, download.next()).await {
                Ok(result) => result,
                Err(_elapsed) => {
                    return Err(TelegramMediaClientError::new(format!(
                        "Telegram media download exceeded the {:?} deadline",
                        self.download_timeout
                    )));
                }
            };
            let Some(chunk) = next.map_err(|error| {
                TelegramMediaClientError::new(format!("failed to download Telegram media: {error}"))
            })?
            else {
                break;
            };
            // Enforce the byte cap while streaming so a stuck/oversized download fails fast instead
            // of buffering an unbounded Vec into memory.
            bytes = append_media_chunk(bytes, &chunk, self.max_download_bytes)?;
        }

        Ok(bytes)
    }

    async fn create_forum_topic(
        &self,
        request: CreateArchiveTopicRequest,
    ) -> Result<i32, RemoteToTelegramResolveError> {
        let peer = self
            .peer_ref_from_chat_id(request.archive_chat_id)
            .await
            .map_err(|error| {
                RemoteToTelegramResolveError::ArchiveTopicCreate(error.message.clone())
            })?;
        if peer.id.kind() != PeerKind::Channel {
            return Err(RemoteToTelegramResolveError::ArchiveTopicCreate(format!(
                "Telegram archive chat {} is not a forum-capable channel",
                request.archive_chat_id
            )));
        }

        // One random_id across flood-wait retries: the server dedupes the same logical creation.
        let create = tl::functions::messages::CreateForumTopic {
            title_missing: false,
            peer: tl::enums::InputPeer::from(peer),
            title: archive_topic_title(&request),
            icon_color: None,
            icon_emoji_id: None,
            random_id: telegram_random_id(),
            send_as: None,
        };
        let response = invoke_with_flood_wait(
            "create_forum_topic",
            &format!("chat {}", request.archive_chat_id),
            MAX_FLOOD_WAIT_SECS,
            MAX_FLOOD_RETRIES,
            || self.client.invoke(&create),
        )
        .await
        .map_err(|error| RemoteToTelegramResolveError::ArchiveTopicCreate(error.to_string()))?;

        topic_id_from_create_forum_topic_response(&response).ok_or_else(|| {
            RemoteToTelegramResolveError::ArchiveTopicCreate(
                "Telegram did not return a created forum topic message".to_owned(),
            )
        })
    }

    async fn edit_forum_topic_title(
        &self,
        archive_chat_id: i64,
        topic_id: i32,
        title: String,
    ) -> Result<(), RemoteToTelegramResolveError> {
        let peer = self
            .peer_ref_from_chat_id(archive_chat_id)
            .await
            .map_err(|error| {
                RemoteToTelegramResolveError::ArchiveTopicEdit(error.message.clone())
            })?;

        let edit = tl::functions::messages::EditForumTopic {
            peer: tl::enums::InputPeer::from(peer),
            topic_id,
            // Clamped with the SAME normalization as the create path, so the title the caller
            // then records equals what the topic actually carries. `None` on the remaining
            // fields = leave unchanged (their TL flags are only set for `Some`).
            title: Some(clamp_archive_topic_title(title)),
            icon_emoji_id: None,
            closed: None,
            hidden: None,
        };
        edit_forum_topic_outcome(
            invoke_with_flood_wait(
                "edit_forum_topic",
                &format!("chat {archive_chat_id} topic {topic_id}"),
                EDIT_TOPIC_MAX_FLOOD_WAIT_SECS,
                EDIT_TOPIC_MAX_FLOOD_RETRIES,
                || self.client.invoke(&edit),
            )
            .await,
        )
    }

    /// Resolves a photo send request into a reusable [`AlbumMediaSpec`], doing the ONE-TIME fallible
    /// work up front: uploading a `Bytes` member and pre-registering the media against the target
    /// `peer` via `messages.uploadMedia`. The pure membership/validation decision (including entity
    /// validation, done BEFORE the upload so a bad entity fails the member without spending an
    /// upload, matching the original build order) lives in [`album_member_plan`]; `Ok(None)` means
    /// the request is not an album photo (a sticker container or a non-photo request) so the caller
    /// falls back to an individual send.
    ///
    /// Pre-registration exists for the spoiler flag: grammers' `send_album` re-registers
    /// `UploadedPhoto`/`PhotoExternal` members itself and rebuilds them through
    /// `Photo::to_raw_input_media`, which hardcodes `spoiler: false` — while an already-registered
    /// `InputMedia::Photo` passes through its rewrite loop untouched (see the grammers pin note in
    /// Cargo.toml). Registering here also makes the whole spec Clone, so a flood retry rebuilds the
    /// chunk WITHOUT re-invoking `uploadMedia` (no orphan registrations). A member whose
    /// registration yields no usable photo fails alone ([`registered_album_photo`]), never the
    /// whole chunk.
    async fn album_media_spec(
        &self,
        peer: PeerRef,
        request: &TelegramSendRequest,
    ) -> Result<Option<AlbumMediaSpec>, TelegramDeliveryError> {
        let Some(plan) = album_member_plan(request)? else {
            return Ok(None);
        };
        let source = match plan.source {
            AlbumSourcePlan::Url(url) => AlbumMediaSource::Url(url.to_owned()),
            AlbumSourcePlan::NeedsUpload(bytes) => {
                AlbumMediaSource::Uploaded(self.upload_bytes(bytes.to_vec(), "photo.jpg").await?)
            }
        };
        let register = tl::functions::messages::UploadMedia {
            business_connection_id: None,
            peer: tl::enums::InputPeer::from(peer),
            media: album_photo_raw_media(&source, plan.spoiler),
        };
        let registered = invoke_with_flood_wait(
            "album_register_media",
            &format!("chat {}", telegram_send_target(request).chat_id),
            MAX_FLOOD_WAIT_SECS,
            MAX_FLOOD_RETRIES,
            || self.client.invoke(&register),
        )
        .await
        // Registration failures are definite (no message exists yet), so they map to a plain
        // per-member failure like `upload_bytes` errors do — not through `telegram_delivery_error`,
        // whose unknown/failed split is about message creation.
        .map_err(|error| {
            TelegramDeliveryError::failed(format!(
                "failed to register Telegram album photo: {error}"
            ))
        })?;
        Ok(Some(AlbumMediaSpec {
            caption: plan.caption,
            entities: plan.entities,
            reply_to: plan.reply_to,
            media: registered_album_photo(registered, plan.spoiler)?,
        }))
    }

    /// Sends a run of photo requests as Telegram album(s) IN SOURCE ORDER. The orchestration
    /// itself lives in [`execute_album_send`] behind the [`AlbumSendRpc`] seam; this method only
    /// binds it to the real grammers RPC surface.
    async fn send_album_impl(&self, requests: Vec<TelegramSendRequest>) -> AlbumDeliveryResults {
        execute_album_send(self, requests).await
    }
}

/// The RPC surface of the album send loop — one method per side effect [`execute_album_send`]
/// drives. [`GrammersTelegramSendClient`] is the only production implementation.
///
/// Layering: [`TelegramSendClient`] (the seam above) lets a fake replace the WHOLE album
/// orchestration — its default `send_album` just loops single sends. This seam sits BELOW the
/// orchestration instead, keeping the orchestration itself (upfront registration, source-order
/// segments, per-position result mapping, the shared retry policy) on the tested side of the
/// boundary. That is also why [`Self::send_album_chunk`] returns bare message ids and a raw
/// [`InvocationError`]: grammers' `Message` is not constructible outside grammers, and keeping the
/// raw error lets the [`invoke_with_retry`] wrapping and the [`telegram_delivery_error`]
/// classification stay inside [`execute_album_send`] instead of being faked away.
trait AlbumSendRpc: Send + Sync {
    /// Resolves a Bot-API chat id to the peer every member is registered against and sent to. A
    /// failure fails the whole run (the caller fans it out to every position).
    fn resolve_peer<'a>(
        &'a self,
        chat_id: i64,
    ) -> Pin<Box<dyn Future<Output = Result<PeerRef, TelegramDeliveryError>> + Send + 'a>>;

    /// The one-time fallible member resolution (upload + `messages.uploadMedia` registration).
    /// `Ok(None)` = not album-able → delivered individually in place; `Err` fails that member
    /// alone. The caller invokes this EXACTLY ONCE per member, before any visible send.
    fn album_media_spec<'a>(
        &'a self,
        peer: PeerRef,
        request: &'a TelegramSendRequest,
    ) -> Pin<
        Box<dyn Future<Output = Result<Option<AlbumMediaSpec>, TelegramDeliveryError>> + Send + 'a>,
    >;

    /// Delivers one non-album-able member via the full single-send path (which owns its own retry
    /// policy and error classification).
    fn send_individual<'a>(
        &'a self,
        request: TelegramSendRequest,
    ) -> Pin<Box<dyn Future<Output = Result<TelegramMessageRef, TelegramDeliveryError>> + Send + 'a>>;

    /// ONE raw `send_album` attempt for a chunk of registered specs — NO retry inside; the caller
    /// wraps every attempt in [`invoke_with_retry`], so each call must rebuild whatever
    /// per-attempt state it needs (the real implementation rebuilds the non-Clone `InputMedia`s,
    /// RPC-free). Returns the created message ids aligned 1:1 with `chunk`; a `None` slot is a
    /// member Telegram rejected.
    fn send_album_chunk<'a>(
        &'a self,
        peer: PeerRef,
        chunk: &'a [AlbumMediaSpec],
    ) -> Pin<Box<dyn Future<Output = AlbumChunkAttempt> + Send + 'a>>;
}

/// One `send_album` RPC attempt's outcome: created message ids aligned 1:1 with the chunk (`None`
/// slot = member rejected), or the raw invocation error the caller's retry policy classifies.
type AlbumChunkAttempt = Result<Vec<Option<i32>>, InvocationError>;

/// Sends a run of photo requests as Telegram album(s) IN SOURCE ORDER: contiguous albumable
/// members form chunks of at most [`TELEGRAM_ALBUM_MAX_ITEMS`], and a non-albumable member (a
/// sticker container) is delivered individually in place, flushing the pending chunk first, so
/// nothing overtakes it on screen ([`plan_album_segments`]). The returned vec is aligned 1:1
/// with `requests`; partial failures (a `None` id slot from [`AlbumSendRpc::send_album_chunk`], an
/// unbuildable member, or a whole-call error) surface as a per-item `Err` so the deliverer
/// records exactly one diagnostic per affected item.
///
/// Each chunk's `send_album` runs under the shared [`invoke_with_retry`] policy, exactly as the
/// single-send path [`GrammersTelegramSendClient::send`] does — it adds NO new retry category.
/// Only a 420 (via `invoke_with_flood_wait`) and `INTERDC_CALL_ERROR` (via
/// `is_transient_send_rpc`) are re-driven; `Io`/`Dropped`/timeout propagate untouched
/// (→ `DeliveryUnknown`). grammers mints fresh `random_id`s per `send_album` call, so re-driving
/// relies on the SAME send-path invariant `send_message` already depends on: that this retried
/// set is safe to re-drive without duplicating (see
/// [`crate::adapters::telegram::flood_wait::is_transient_send_rpc`]). Each retry attempt
/// re-enters [`AlbumSendRpc::send_album_chunk`], which rebuilds the non-Clone `InputMedia` from
/// the pre-REGISTERED [`AlbumMediaSpec`]s without any RPC — `messages.uploadMedia` ran once per
/// member up front ([`GrammersTelegramSendClient::album_media_spec`]), so a retry cannot leave an
/// orphan media registration. grammers' own `AutoSleep` still absorbs the first ≤60s flood and
/// its first I/O error inside each RPC; this wrapper handles the repeats and the 60s–300s band.
async fn execute_album_send<R: AlbumSendRpc + ?Sized>(
    rpc: &R,
    requests: Vec<TelegramSendRequest>,
) -> AlbumDeliveryResults {
    let count = requests.len();
    if count == 0 {
        return Vec::new();
    }

    let chat_id = telegram_send_target(&requests[0]).chat_id;
    let peer = match rpc.resolve_peer(chat_id).await {
        Ok(peer) => peer,
        Err(error) => return (0..count).map(|_| Err(error.clone())).collect(),
    };
    let chat = TelegramChatRef { chat_id };

    // Resolve every member first (upload + registration are invisible — no on-screen message
    // exists until a send below), then execute the source-order plan.
    let mut results: Vec<Option<Result<TelegramMessageRef, TelegramDeliveryError>>> =
        (0..count).map(|_| None).collect();
    let mut kinds: Vec<AlbumMemberKind> = Vec::with_capacity(count);
    let mut specs: Vec<Option<AlbumMediaSpec>> = Vec::with_capacity(count);
    for (position, request) in requests.iter().enumerate() {
        let (kind, spec) = match rpc.album_media_spec(peer, request).await {
            Ok(Some(spec)) => (AlbumMemberKind::Albumable, Some(spec)),
            // Not album-able (e.g. a sticker container) — delivered on its own, in place.
            Ok(None) => (AlbumMemberKind::Individual, None),
            Err(error) => {
                results[position] = Some(Err(error));
                (AlbumMemberKind::Failed, None)
            }
        };
        kinds.push(kind);
        specs.push(spec);
    }

    for segment in plan_album_segments(&kinds, TELEGRAM_ALBUM_MAX_ITEMS) {
        match segment {
            AlbumSegment::Individual(position) => {
                results[position] = Some(rpc.send_individual(requests[position].clone()).await);
            }
            AlbumSegment::Album(positions) => {
                let (chunk_positions, chunk_specs): (Vec<usize>, Vec<AlbumMediaSpec>) = positions
                    .iter()
                    .filter_map(|&position| {
                        specs[position]
                            .as_ref()
                            .map(|spec| (position, spec.clone()))
                    })
                    .unzip();
                // Planner invariant: every planned album position resolved to a spec. Guarded
                // anyway because grammers' send_album panics on an empty vec.
                if chunk_specs.is_empty() {
                    continue;
                }

                // Each attempt re-enters send_album_chunk, which rebuilds the non-Clone
                // `InputMedia` from the registered specs (no RPC); only 420/INTERDC are retried,
                // so the fresh random_ids grammers mints per call cannot duplicate a created
                // album (see the doc on this function).
                let sent = invoke_with_retry(
                    "send_album",
                    &format!("chat {chat_id}"),
                    MAX_FLOOD_WAIT_SECS,
                    MAX_FLOOD_RETRIES,
                    MAX_SERVER_RETRIES,
                    SERVER_RETRY_BACKOFF,
                    || rpc.send_album_chunk(peer, &chunk_specs),
                )
                .await;

                match sent {
                    Ok(ids) => {
                        for (slot, &position) in chunk_positions.iter().enumerate() {
                            results[position] = Some(match ids.get(slot).copied().flatten() {
                                Some(msg_id) => Ok(TelegramMessageRef {
                                    chat: chat.clone(),
                                    msg_id,
                                }),
                                None => Err(TelegramDeliveryError::failed(
                                    "Telegram rejected an album item",
                                )),
                            });
                        }
                    }
                    Err(error) => {
                        let delivery_error = telegram_delivery_error(error);
                        for &position in &chunk_positions {
                            results[position] = Some(Err(delivery_error.clone()));
                        }
                    }
                }
            }
        }
    }

    results
        .into_iter()
        .map(|result| {
            result.unwrap_or_else(|| {
                Err(TelegramDeliveryError::failed(
                    "album item was not delivered",
                ))
            })
        })
        .collect()
}

impl AlbumSendRpc for GrammersTelegramSendClient {
    fn resolve_peer<'a>(
        &'a self,
        chat_id: i64,
    ) -> Pin<Box<dyn Future<Output = Result<PeerRef, TelegramDeliveryError>> + Send + 'a>> {
        Box::pin(async move { self.peer_ref_from_chat_id(chat_id).await })
    }

    fn album_media_spec<'a>(
        &'a self,
        peer: PeerRef,
        request: &'a TelegramSendRequest,
    ) -> Pin<
        Box<dyn Future<Output = Result<Option<AlbumMediaSpec>, TelegramDeliveryError>> + Send + 'a>,
    > {
        // Inherent-method resolution wins over the same-named trait method: this delegates, it
        // does not recurse.
        Box::pin(async move { Self::album_media_spec(self, peer, request).await })
    }

    fn send_individual<'a>(
        &'a self,
        request: TelegramSendRequest,
    ) -> Pin<Box<dyn Future<Output = Result<TelegramMessageRef, TelegramDeliveryError>> + Send + 'a>>
    {
        Box::pin(async move { self.send(request).await })
    }

    fn send_album_chunk<'a>(
        &'a self,
        peer: PeerRef,
        chunk: &'a [AlbumMediaSpec],
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Option<i32>>, InvocationError>> + Send + 'a>> {
        Box::pin(async move {
            let medias: Vec<InputMedia> = chunk.iter().map(build_album_input_media).collect();
            let messages = self.client.send_album(peer, medias).await?;
            Ok(messages
                .into_iter()
                .map(|message| message.map(|message| message.id()))
                .collect())
        })
    }
}

impl TelegramSendClient for GrammersTelegramSendClient {
    fn send_request<'a>(
        &'a self,
        request: TelegramSendRequest,
    ) -> Pin<Box<dyn Future<Output = Result<TelegramMessageRef, TelegramDeliveryError>> + Send + 'a>>
    {
        Box::pin(async move { self.send(request).await })
    }

    fn send_album<'a>(
        &'a self,
        requests: Vec<TelegramSendRequest>,
    ) -> Pin<Box<dyn Future<Output = AlbumDeliveryResults> + Send + 'a>> {
        Box::pin(async move { self.send_album_impl(requests).await })
    }
}

impl ArchiveTopicCreator for GrammersTelegramSendClient {
    fn create_archive_topic(
        &self,
        request: CreateArchiveTopicRequest,
    ) -> Pin<Box<dyn Future<Output = Result<i32, RemoteToTelegramResolveError>> + Send + '_>> {
        Box::pin(async move { self.create_forum_topic(request).await })
    }

    fn edit_archive_topic_title(
        &self,
        archive_chat_id: i64,
        topic_id: i32,
        title: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), RemoteToTelegramResolveError>> + Send + '_>> {
        Box::pin(async move {
            self.edit_forum_topic_title(archive_chat_id, topic_id, title)
                .await
        })
    }
}

impl TelegramMediaClient for GrammersTelegramSendClient {
    fn download_media<'a>(
        &'a self,
        file_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, TelegramMediaClientError>> + Send + 'a>> {
        Box::pin(async move { self.download_platform_media(file_id).await })
    }
}

#[derive(Debug, Clone)]
pub struct TelegramControlSendRequestBuilder {
    callback_cache: TelegramControlCallbackCache,
}

impl TelegramControlSendRequestBuilder {
    pub fn new(callback_cache: TelegramControlCallbackCache) -> Self {
        Self { callback_cache }
    }

    pub fn build(&self, response: &TelegramControlResponse) -> TelegramControlSendRequest {
        let buttons = response
            .buttons
            .iter()
            .map(|row| {
                row.iter()
                    .map(|button| TelegramControlButtonData {
                        text: button.text.clone(),
                        data: self.callback_cache.put(button.callback.clone()),
                    })
                    .collect()
            })
            .collect();

        match response.mode {
            TelegramControlResponseMode::Reply => TelegramControlSendRequest::Reply {
                target: response.target.clone(),
                html: response.html.clone(),
                buttons,
            },
            TelegramControlResponseMode::Edit => TelegramControlSendRequest::Edit {
                target: response.target.clone(),
                html: response.html.clone(),
                buttons,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelegramControlSendRequest {
    Reply {
        target: TelegramControlTarget,
        html: String,
        buttons: Vec<Vec<TelegramControlButtonData>>,
    },
    Edit {
        target: TelegramControlTarget,
        html: String,
        buttons: Vec<Vec<TelegramControlButtonData>>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramControlButtonData {
    pub text: String,
    pub data: String,
}

#[derive(Clone)]
pub struct TelegramControlActionSender<C> {
    client: C,
    builder: TelegramControlSendRequestBuilder,
}

impl<C> TelegramControlActionSender<C> {
    pub fn new(client: C, callback_cache: TelegramControlCallbackCache) -> Self {
        Self {
            client,
            builder: TelegramControlSendRequestBuilder::new(callback_cache),
        }
    }
}

impl<C> TelegramControlActionSender<C>
where
    C: TelegramControlSendClient + Clone + Send + Sync,
{
    pub fn send_response<'a>(
        &'a self,
        response: &'a TelegramControlResponse,
    ) -> Pin<Box<dyn Future<Output = Result<(), TelegramControlDeliveryError>> + Send + 'a>> {
        Box::pin(async move {
            let request = self.builder.build(response);
            self.client.send_control_request(request).await
        })
    }
}

pub trait TelegramControlSendClient: Send + Sync {
    fn send_control_request<'a>(
        &'a self,
        request: TelegramControlSendRequest,
    ) -> Pin<Box<dyn Future<Output = Result<(), TelegramControlDeliveryError>> + Send + 'a>>;
}

#[derive(Debug, thiserror::Error)]
#[error("Telegram control delivery failed: {0}")]
pub struct TelegramControlDeliveryError(pub String);

impl TelegramControlSendClient for GrammersTelegramSendClient {
    fn send_control_request<'a>(
        &'a self,
        request: TelegramControlSendRequest,
    ) -> Pin<Box<dyn Future<Output = Result<(), TelegramControlDeliveryError>> + Send + 'a>> {
        Box::pin(async move { self.send_control(request).await })
    }
}

impl GrammersTelegramSendClient {
    async fn send_control(
        &self,
        request: TelegramControlSendRequest,
    ) -> Result<(), TelegramControlDeliveryError> {
        match request {
            TelegramControlSendRequest::Reply {
                target,
                html,
                buttons,
            } => {
                let peer = self
                    .peer_ref_from_chat_id(target.chat_id)
                    .await
                    .map_err(|error| TelegramControlDeliveryError(error.message))?;
                let input = control_input_message(html, buttons)
                    .reply_to(reply_to_message_id_from_control(&target));
                invoke_with_flood_wait(
                    "control_reply",
                    &format!("chat {}", target.chat_id),
                    MAX_FLOOD_WAIT_SECS,
                    MAX_FLOOD_RETRIES,
                    || self.client.send_message(peer, input.clone()),
                )
                .await
                .map_err(|error| TelegramControlDeliveryError(error.to_string()))?;
            }
            TelegramControlSendRequest::Edit {
                target,
                html,
                buttons,
            } => {
                let message_id = target.message_id.ok_or_else(|| {
                    TelegramControlDeliveryError(
                        "cannot edit Telegram control message without message_id".to_owned(),
                    )
                })?;
                let peer = self
                    .peer_ref_from_chat_id(target.chat_id)
                    .await
                    .map_err(|error| TelegramControlDeliveryError(error.message))?;
                let input = control_input_message(html, buttons);
                invoke_with_flood_wait(
                    "control_edit",
                    &format!("chat {}", target.chat_id),
                    MAX_FLOOD_WAIT_SECS,
                    MAX_FLOOD_RETRIES,
                    || self.client.edit_message(peer, message_id, input.clone()),
                )
                .await
                .map_err(|error| TelegramControlDeliveryError(error.to_string()))?;
            }
        }

        Ok(())
    }
}

fn telegram_send_target(request: &TelegramSendRequest) -> &TelegramDeliveryTarget {
    match request {
        TelegramSendRequest::Text { target, .. }
        | TelegramSendRequest::Html { target, .. }
        | TelegramSendRequest::Photo { target, .. }
        | TelegramSendRequest::Document { target, .. }
        | TelegramSendRequest::Voice { target, .. }
        | TelegramSendRequest::Video { target, .. }
        | TelegramSendRequest::Sticker { target, .. }
        | TelegramSendRequest::Location { target, .. } => target,
    }
}

fn telegram_reply_to(request: &TelegramSendRequest) -> Option<&TelegramMessageRef> {
    match request {
        TelegramSendRequest::Text { reply_to, .. }
        | TelegramSendRequest::Html { reply_to, .. }
        | TelegramSendRequest::Photo { reply_to, .. }
        | TelegramSendRequest::Document { reply_to, .. }
        | TelegramSendRequest::Voice { reply_to, .. }
        | TelegramSendRequest::Video { reply_to, .. }
        | TelegramSendRequest::Sticker { reply_to, .. }
        | TelegramSendRequest::Location { reply_to, .. } => reply_to.as_ref(),
    }
}

/// Parses and validates a Bot-API dialog id into a [`PeerId`]. Pure (no session access) so the id
/// mapping stays unit-testable; authority resolution lives in
/// [`GrammersTelegramSendClient::peer_ref_from_chat_id`].
fn peer_id_from_chat_id(chat_id: i64) -> Result<PeerId, TelegramDeliveryError> {
    PeerId::from_bot_api_dialog_id(chat_id)
        .ok_or_else(|| TelegramDeliveryError::failed(format!("invalid Telegram chat id {chat_id}")))
}

fn reply_to_message_id(
    target: &TelegramDeliveryTarget,
    reply_to: Option<&TelegramMessageRef>,
) -> Option<i32> {
    reply_to.map(|reply| reply.msg_id).or(target.topic_id)
}

/// A fully-resolved, pre-REGISTERED album photo member. The one-time fallible work (uploading a
/// `Bytes` source, registering the media against the peer via `messages.uploadMedia`, validating
/// entities) is done when this is built ([`album_media_spec`]); [`build_album_input_media`] then
/// reconstructs the non-Clone grammers `InputMedia` from it cheaply, infallibly and RPC-free on
/// every flood retry — a retry cannot leave an orphan media registration.
///
/// The registered `media` already carries the member's spoiler flag. grammers' `send_album` passes
/// an `InputMedia::Photo` through its member-rewrite loop untouched, which is what keeps the flag
/// alive on the wire — its rewrite of unregistered members would drop it (see the grammers pin
/// note in Cargo.toml).
///
/// A fresh registered `file_reference` stays valid for hours, far beyond the bounded flood-retry
/// window; if Telegram nevertheless expires it mid-retry, `sendMultiMedia` fails with an ordinary
/// definite 400 (`FILE_REFERENCE_EXPIRED`) → one per-member `DeliveryFailed` diagnostic for the
/// chunk (no duplicate delivery, and deliberately no re-registration logic for a window this
/// short).
#[derive(Clone)]
struct AlbumMediaSpec {
    caption: String,
    entities: Vec<tl::enums::MessageEntity>,
    reply_to: Option<i32>,
    /// The registered photo reference with `spoiler` applied ([`registered_album_photo`]).
    media: tl::types::InputMediaPhoto,
}

/// The resolved source of an album photo member, consumed by [`album_media_spec`] when building the
/// `messages.uploadMedia` registration payload ([`album_photo_raw_media`]).
enum AlbumMediaSource {
    /// An external URL Telegram fetches server-side — no client upload.
    Url(String),
    /// A client-uploaded file handle.
    Uploaded(Uploaded),
}

/// The album-membership decision for a photo request's media source, made WITHOUT any upload so it
/// is pure and unit-testable. The `Individual`/`Unsupported` verdicts route the request away from
/// the album entirely.
enum AlbumPhotoSource<'a> {
    /// An external URL album member.
    Url(&'a str),
    /// A byte album member that still needs uploading.
    Bytes(&'a [u8]),
    /// A sticker container: reroutes to a set-less sticker document, not a photo — send on its own.
    Individual,
    /// A media source an album photo cannot carry (the offending id is kept for the error message).
    Unsupported(&'a str),
}

fn album_photo_source(media: &TelegramMediaInput) -> AlbumPhotoSource<'_> {
    match media {
        TelegramMediaInput::Source(MediaSource::Url(url)) => AlbumPhotoSource::Url(url),
        TelegramMediaInput::Source(MediaSource::Bytes { bytes }) => {
            if sticker_document_spec(bytes).is_some() {
                AlbumPhotoSource::Individual
            } else {
                AlbumPhotoSource::Bytes(bytes)
            }
        }
        TelegramMediaInput::Source(MediaSource::PlatformFile { id }) => {
            AlbumPhotoSource::Unsupported(id)
        }
        TelegramMediaInput::ExistingTelegramFile { id } => AlbumPhotoSource::Unsupported(id),
    }
}

/// The source half of an [`AlbumMemberPlan`], deferring the actual byte upload to the async caller.
enum AlbumSourcePlan<'a> {
    Url(&'a str),
    /// Bytes that still need uploading to an `Uploaded` handle.
    NeedsUpload(&'a [u8]),
}

/// The fully-decided, upload-free album membership of a send request. Everything fallible EXCEPT
/// the upload (entity validation, membership classification) happens here, so the decision is pure
/// and unit-testable and its error/precedence is fixed independent of the network.
struct AlbumMemberPlan<'a> {
    caption: String,
    entities: Vec<tl::enums::MessageEntity>,
    reply_to: Option<i32>,
    spoiler: bool,
    source: AlbumSourcePlan<'a>,
}

/// Classifies a send request's album membership without uploading. `Ok(None)` = not an album photo
/// (a non-photo request, or a sticker container) → send individually; `Err` = a source an album
/// photo cannot carry. Entities are validated FIRST — before the source is inspected — so an entity
/// error takes precedence over an unsupported-source error and is reported without the caller ever
/// spending an upload, matching the original single-function build order.
fn album_member_plan(
    request: &TelegramSendRequest,
) -> Result<Option<AlbumMemberPlan<'_>>, TelegramDeliveryError> {
    let TelegramSendRequest::Photo {
        target,
        reply_to,
        media,
        caption,
        entities,
        spoiler,
    } = request
    else {
        return Ok(None);
    };
    let entities = telegram_text_entities(entities)?;
    let source = match album_photo_source(media) {
        AlbumPhotoSource::Url(url) => AlbumSourcePlan::Url(url),
        AlbumPhotoSource::Bytes(bytes) => AlbumSourcePlan::NeedsUpload(bytes),
        // A sticker container reroutes to a set-less sticker document, not a photo — send on its own.
        AlbumPhotoSource::Individual => return Ok(None),
        AlbumPhotoSource::Unsupported(id) => {
            return Err(unsupported_media_source("Telegram album photo", id));
        }
    };
    Ok(Some(AlbumMemberPlan {
        caption: caption.clone().unwrap_or_default(),
        entities,
        reply_to: reply_to_message_id(target, reply_to.as_ref()),
        spoiler: *spoiler,
        source,
    }))
}

/// The raw album photo media a source registers via `messages.uploadMedia`. Extracted (rather than
/// using grammers' `InputMedia::photo`/`photo_url`, which hardcode `spoiler: false`) so the wiring
/// is directly assertable; the arms reproduce those builders exactly, only threading through
/// `spoiler` (the registration response carries no flag back — the visible flag is re-applied by
/// [`registered_album_photo`]). `media_ttl` is never set on album members, so the
/// `ttl_seconds: None` matches grammers' builders.
fn album_photo_raw_media(source: &AlbumMediaSource, spoiler: bool) -> tl::enums::InputMedia {
    match source {
        AlbumMediaSource::Url(url) => tl::types::InputMediaPhotoExternal {
            spoiler,
            url: url.clone(),
            ttl_seconds: None,
        }
        .into(),
        AlbumMediaSource::Uploaded(uploaded) => tl::types::InputMediaUploadedPhoto {
            spoiler,
            file: uploaded.raw.clone(),
            stickers: None,
            ttl_seconds: None,
            live_photo: false,
            video: None,
        }
        .into(),
    }
}

/// The final, sendable album photo media from a `messages.uploadMedia` registration response, with
/// the member's spoiler flag applied. grammers' `Photo::to_raw_input_media` hardcodes
/// `spoiler: false`, so the flag is re-applied on the extracted `InputMediaPhoto` — the layer that
/// actually reaches `sendMultiMedia`, since grammers' `send_album` passes an already-registered
/// `InputMedia::Photo` through its rewrite loop untouched. A response without a usable photo
/// reference fails this member alone, never the whole chunk.
fn registered_album_photo(
    registered: tl::enums::MessageMedia,
    spoiler: bool,
) -> Result<tl::types::InputMediaPhoto, TelegramDeliveryError> {
    let Some(Media::Photo(photo)) = Media::from_raw(registered) else {
        return Err(TelegramDeliveryError::failed(
            "Telegram registered an album photo as non-photo media",
        ));
    };
    let mut media = photo.to_raw_input_media();
    if matches!(media.id, tl::enums::InputPhoto::Empty) {
        return Err(TelegramDeliveryError::failed(
            "Telegram returned an empty photo reference for an album member",
        ));
    }
    media.spoiler = spoiler;
    Ok(media)
}

/// Rebuilds a grammers `InputMedia` from a resolved [`AlbumMediaSpec`]. Infallible and cheap (clones
/// the registered photo reference and the pre-validated entities) and RPC-free, so it can run on
/// every flood retry without re-uploading or re-registering anything.
fn build_album_input_media(spec: &AlbumMediaSpec) -> InputMedia {
    InputMedia::new()
        .caption(spec.caption.clone())
        .fmt_entities(spec.entities.iter().cloned())
        .reply_to(spec.reply_to)
        .media(spec.media.clone())
}

/// The album-membership verdict for one position of a photo run, driving [`plan_album_segments`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AlbumMemberKind {
    /// A registered album photo — joins the current run.
    Albumable,
    /// Deliverable, but not as an album member (a sticker container) — sent on its own, IN PLACE,
    /// so the on-screen order matches the source order.
    Individual,
    /// Failed to resolve; its error is already recorded. It emits nothing, so (unlike
    /// `Individual`) it does not break the run around it — nothing visible separates its
    /// neighbours.
    Failed,
}

/// One step of a source-order album send plan ([`plan_album_segments`]).
#[derive(Debug)]
enum AlbumSegment {
    /// Positions to send as one album chunk (never empty; at most the planner's `max_items`). A
    /// lone remainder still goes out via `send_album` — grammers issues a singleton
    /// `sendMultiMedia`, which Telegram accepts.
    Album(Vec<usize>),
    /// A position to deliver individually, between the runs it separates.
    Individual(usize),
}

/// Plans a photo run's sends IN SOURCE ORDER: contiguous albumable members accumulate into chunks
/// of at most `max_items`, and every `Individual` member first flushes the pending chunk so nothing
/// it separates gets reordered around it. Pure so the ordering invariant is unit-testable; the
/// executor is [`execute_album_send`].
fn plan_album_segments(kinds: &[AlbumMemberKind], max_items: usize) -> Vec<AlbumSegment> {
    let mut segments = Vec::new();
    let mut run: Vec<usize> = Vec::new();
    for (position, kind) in kinds.iter().enumerate() {
        match kind {
            AlbumMemberKind::Albumable => {
                run.push(position);
                if run.len() == max_items {
                    segments.push(AlbumSegment::Album(std::mem::take(&mut run)));
                }
            }
            AlbumMemberKind::Individual => {
                if !run.is_empty() {
                    segments.push(AlbumSegment::Album(std::mem::take(&mut run)));
                }
                segments.push(AlbumSegment::Individual(position));
            }
            AlbumMemberKind::Failed => {}
        }
    }
    if !run.is_empty() {
        segments.push(AlbumSegment::Album(run));
    }
    segments
}

fn reply_to_message_id_from_control(target: &TelegramControlTarget) -> Option<i32> {
    target.message_id.or(target.topic_id)
}

fn telegram_text_entities(
    entities: &[TelegramTextEntity],
) -> Result<Vec<tl::enums::MessageEntity>, TelegramDeliveryError> {
    entities
        .iter()
        .map(|entity| {
            let offset = checked_i32(entity.offset_utf16, "entity offset")?;
            let length = checked_i32(entity.length_utf16, "entity length")?;
            match &entity.kind {
                TelegramTextEntityKind::CustomEmoji { custom_emoji_id } => {
                    let document_id = custom_emoji_id.parse::<i64>().map_err(|error| {
                        TelegramDeliveryError::failed(format!(
                            "invalid Telegram custom emoji id {custom_emoji_id:?}: {error}"
                        ))
                    })?;
                    Ok(tl::types::MessageEntityCustomEmoji {
                        offset,
                        length,
                        document_id,
                    }
                    .into())
                }
                TelegramTextEntityKind::Spoiler => {
                    Ok(tl::types::MessageEntitySpoiler { offset, length }.into())
                }
                TelegramTextEntityKind::Bold => {
                    Ok(tl::types::MessageEntityBold { offset, length }.into())
                }
                TelegramTextEntityKind::Underline => {
                    Ok(tl::types::MessageEntityUnderline { offset, length }.into())
                }
                TelegramTextEntityKind::Strikethrough => {
                    Ok(tl::types::MessageEntityStrike { offset, length }.into())
                }
                TelegramTextEntityKind::TextUrl { url } => Ok(tl::types::MessageEntityTextUrl {
                    offset,
                    length,
                    url: url.clone(),
                }
                .into()),
            }
        })
        .collect()
}

fn checked_i32(value: usize, label: &str) -> Result<i32, TelegramDeliveryError> {
    i32::try_from(value)
        .map_err(|_| TelegramDeliveryError::failed(format!("Telegram {label} is too large")))
}

// --- Spoiler media builders -------------------------------------------------------------------
// grammers' high-level media builders (`InputMessage`/`InputMedia` `.photo()`, `.document()`, ...)
// all hardcode `spoiler: false` and the field is private (`pub(crate)`), so a `collapse`d sender's
// media is built here as raw TL types with `spoiler: true`. Telegram supports the spoiler flag only
// on photo/document/video media — not native stickers or voice. These mirror grammers' own builders
// exactly except for the flag (and `get_file_mime` for the uploaded-document MIME).

fn spoiler_photo_uploaded(uploaded: Uploaded) -> tl::enums::InputMedia {
    tl::types::InputMediaUploadedPhoto {
        spoiler: true,
        file: uploaded.raw,
        stickers: None,
        ttl_seconds: None,
        live_photo: false,
        video: None,
    }
    .into()
}

fn spoiler_photo_external(url: String) -> tl::enums::InputMedia {
    tl::types::InputMediaPhotoExternal {
        spoiler: true,
        url,
        ttl_seconds: None,
    }
    .into()
}

fn spoiler_document_external(url: String) -> tl::enums::InputMedia {
    tl::types::InputMediaDocumentExternal {
        spoiler: true,
        url,
        ttl_seconds: None,
        video_cover: None,
        video_timestamp: None,
    }
    .into()
}

/// Filename + `DocumentAttributeVideo` for the Video send-request branch. Bytes are sniffed
/// for MP4 geometry; any other source (URL, platform file) keeps the historical zeros —
/// grammers cannot attach attributes to an external document anyway, and OneBot enrichment
/// yields Bytes on the success path. The QQ filename is kept when present.
fn video_document_spec(
    media: &TelegramMediaInput,
    filename: Option<String>,
) -> (String, Attribute) {
    (
        filename.unwrap_or_else(|| "video.mp4".to_owned()),
        video_document_attribute(media),
    )
}

fn video_document_attribute(media: &TelegramMediaInput) -> Attribute {
    let geometry = match media {
        TelegramMediaInput::Source(MediaSource::Bytes { bytes }) => video_geometry(bytes),
        _ => None,
    };
    Attribute::Video {
        round_message: false,
        supports_streaming: true,
        duration: geometry.map_or(Duration::ZERO, |g| g.duration),
        w: geometry.map_or(0, |g| i32::try_from(g.width).unwrap_or(i32::MAX)),
        h: geometry.map_or(0, |g| i32::try_from(g.height).unwrap_or(i32::MAX)),
    }
}

/// Test-only composition of [`video_document_spec`] + [`uploaded_document_media`]. Production
/// uses `video_document_spec` then `apply_document_media` (upload, then the same raw builder).
#[cfg(test)]
fn video_uploaded_document(
    uploaded: Uploaded,
    media: &TelegramMediaInput,
    filename: Option<String>,
    spoiler: bool,
) -> tl::enums::InputMedia {
    let (filename, attribute) = video_document_spec(media, filename);
    uploaded_document_media(uploaded, filename, Some(attribute), spoiler, false)
}

/// Routes an uploaded document to its raw TL media shape in ONE testable place: `animated` WINS
/// over the spoiler-only shape (the animated builder carries the spoiler flag itself — reordering
/// these would silently strip documentAttributeAnimated from a collapse-ruled sender's GIF). All
/// three shapes are raw TL: grammers' `.document()` builder can attach neither
/// documentAttributeAnimated nor the spoiler flag, and [`uploaded_document`] is its field-for-field
/// equivalent for the plain case.
fn uploaded_document_media(
    uploaded: Uploaded,
    file_name: String,
    attribute: Option<Attribute>,
    spoiler: bool,
    animated: bool,
) -> tl::enums::InputMedia {
    if animated {
        animated_document_uploaded(uploaded, file_name, spoiler)
    } else {
        uploaded_document(uploaded, file_name, attribute, spoiler)
    }
}

fn uploaded_document(
    uploaded: Uploaded,
    file_name: String,
    attribute: Option<Attribute>,
    spoiler: bool,
) -> tl::enums::InputMedia {
    // Replicate grammers' `get_file_mime` (mime_guess by filename, else octet-stream): a video sent
    // with the wrong MIME renders as a plain file instead of an inline player.
    let mime_type = mime_guess::from_path(&file_name)
        .first()
        .map(|mime| mime.essence_str().to_owned())
        .unwrap_or_else(|| "application/octet-stream".to_owned());
    let mut attributes = vec![tl::types::DocumentAttributeFilename { file_name }.into()];
    if let Some(attribute) = attribute {
        attributes.push(attribute.into());
    }
    tl::types::InputMediaUploadedDocument {
        nosound_video: false,
        force_file: false,
        spoiler,
        file: uploaded.raw,
        thumb: None,
        mime_type,
        attributes,
        stickers: None,
        ttl_seconds: None,
        video_cover: None,
        video_timestamp: None,
    }
    .into()
}

/// Raw uploaded-document media for an animated GIF: `documentAttributeAnimated` + the
/// filename-guessed MIME (`image/gif` — the enricher forces a `.gif` filename on Animation parts).
/// Raw TL because grammers' `.document()` can't attach the Animated attribute, and Telegram's GIF
/// upload procedure (core.telegram.org/api/gifs) calls for it explicitly rather than trusting
/// server-side MIME inference. `force_file: false` keeps the inline autoplaying rendering.
fn animated_document_uploaded(
    uploaded: Uploaded,
    file_name: String,
    spoiler: bool,
) -> tl::enums::InputMedia {
    let mime_type = mime_guess::from_path(&file_name)
        .first()
        .map(|mime| mime.essence_str().to_owned())
        .unwrap_or_else(|| "application/octet-stream".to_owned());
    tl::types::InputMediaUploadedDocument {
        nosound_video: false,
        force_file: false,
        spoiler,
        file: uploaded.raw,
        thumb: None,
        mime_type,
        attributes: vec![
            tl::types::DocumentAttributeFilename { file_name }.into(),
            tl::types::DocumentAttributeAnimated {}.into(),
        ],
        stickers: None,
        ttl_seconds: None,
        video_cover: None,
        video_timestamp: None,
    }
    .into()
}

fn input_location_media(location: LocationPart) -> tl::enums::InputMedia {
    let geo_point = tl::types::InputGeoPoint {
        lat: location.latitude,
        long: location.longitude,
        accuracy_radius: None,
    }
    .into();

    match (location.title, location.address) {
        (Some(title), Some(address)) => tl::types::InputMediaVenue {
            geo_point,
            title,
            address,
            provider: String::new(),
            venue_id: String::new(),
            venue_type: String::new(),
        }
        .into(),
        (Some(title), None) => tl::types::InputMediaVenue {
            geo_point,
            title,
            address: String::new(),
            provider: String::new(),
            venue_id: String::new(),
            venue_type: String::new(),
        }
        .into(),
        (None, Some(address)) => tl::types::InputMediaVenue {
            geo_point,
            title: String::new(),
            address,
            provider: String::new(),
            venue_id: String::new(),
            venue_type: String::new(),
        }
        .into(),
        (None, None) => tl::types::InputMediaGeoPoint { geo_point }.into(),
    }
}

fn control_input_message(
    html: String,
    buttons: Vec<Vec<TelegramControlButtonData>>,
) -> InputMessage {
    let mut input = InputMessage::new().html(html);
    if !buttons.is_empty() {
        input = input.reply_markup(ReplyMarkup::from_buttons(
            &buttons
                .into_iter()
                .map(|row| {
                    row.into_iter()
                        .map(|button| Button::data(button.text, button.data.into_bytes()))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>(),
        ));
    }
    input
}

/// The `(filename, mime)` for sticker bytes Telegram accepts as a set-less sticker, or `None` for a
/// container that can't be a sticker (e.g. GIF). WEBM is a video sticker (VP9), WEBP a static one.
fn sticker_document_spec(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if is_webm(bytes) {
        Some(("sticker.webm", "video/webm"))
    } else if is_webp(bytes) {
        Some(("sticker.webp", "image/webp"))
    } else {
        None
    }
}

fn sticker_upload_filename(bytes: &[u8]) -> &'static str {
    if is_webm(bytes) {
        "sticker.webm"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "sticker.gif"
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        // A static sticker whose WEBP transcode failed keeps its original bytes; give PNG/JPEG the
        // correct extension instead of a misleading `.webp` (filename/content mismatch).
        "sticker.png"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "sticker.jpg"
    } else {
        "sticker.webp"
    }
}

fn unsupported_media_source(kind: &str, id: &str) -> TelegramDeliveryError {
    TelegramDeliveryError::failed(format!(
        "{kind} source {id:?} must be downloaded or converted before Telegram delivery"
    ))
}

/// Definite 400 rejections caused by the reply id (the replied-to message was deleted or never
/// existed): `messages.sendMessage`/`sendMedia`/`sendMultiMedia` document
/// `REPLY_MESSAGE_ID_INVALID` / `REPLY_TO_INVALID` / `MSG_ID_INVALID`. On the send path the only
/// message ids in the request are the reply id and the topic id (topics ride the same reply
/// field), so a stripped-reply resend either succeeds or — for a stale topic — fails identically
/// once more; it can never duplicate, because a definite rejection means no message was created.
fn is_reply_rejection_rpc(rpc: &grammers_client::sender::RpcError) -> bool {
    // Gated on code 400: only a definite client-side rejection proves the message was not
    // created; a same-named error with another code must not trigger the reply-less resend.
    rpc.code == 400
        && matches!(
            rpc.name.as_str(),
            "REPLY_MESSAGE_ID_INVALID" | "REPLY_TO_INVALID" | "MSG_ID_INVALID"
        )
}

/// Definite 400 rejection naming the DELETION of the forum topic the send was addressed to.
/// Defensive: a send into a deleted topic usually surfaces as the reply-id family above (the topic
/// id rides the reply field), which the deliverer attributes contextually; `TOPIC_DELETED` is the
/// explicit spelling. `TOPIC_CLOSED` is deliberately NOT here — a closed topic still exists, and
/// recreating it would fork the archive history.
fn is_topic_deleted_rpc(rpc: &grammers_client::sender::RpcError) -> bool {
    rpc.code == 400 && rpc.name.as_str() == "TOPIC_DELETED"
}

fn telegram_delivery_error(error: InvocationError) -> TelegramDeliveryError {
    match &error {
        // Arrival is UNCONFIRMED — the frame may already be on the wire / the message may already be
        // created, so the caller must not read this as "definitely not delivered" (that would invite
        // a duplicate-delivering manual resend). Mirrors the OneBot side's
        // `OneBotSendFailurePhase::Unknown` contract (src/adapters/onebot/sender.rs) and
        // docs/actor-runtime.md §6.4:
        //   - Io: the connection died while awaiting the response (e.g. "read 0 bytes" = TCP EOF);
        //     the request was already written, so Telegram may have created the message.
        //   - Dropped: the request was dropped at connection death; its result won't arrive.
        InvocationError::Io(_) | InvocationError::Dropped => {
            TelegramDeliveryError::unknown(error.to_string())
        }
        // A transient pre-creation server error (INTERDC_CALL_ERROR) that survived the bounded send
        // retry is likewise uncertain. Same predicate that gates the retry, so classification and
        // retry cannot drift.
        InvocationError::Rpc(rpc) if is_transient_send_rpc(rpc) => {
            TelegramDeliveryError::unknown(error.to_string())
        }
        // The timeout family (±503 / *_TIMEOUT) is post-hand-off ambiguous — flood_wait.rs forbids
        // retrying it for exactly that reason — so its arrival is likewise unconfirmed.
        InvocationError::Rpc(rpc) if is_ambiguous_send_rpc(rpc) => {
            TelegramDeliveryError::unknown(error.to_string())
        }
        // Transport errors surface on the RESPONSE read path (grammers-mtsender fails the in-flight
        // request via `on_error` after the frame was written), so the message may already exist.
        InvocationError::Transport(_) => TelegramDeliveryError::unknown(error.to_string()),
        // A definite rejection caused by the reply id: flag it so the deliverer can degrade to a
        // reply-less resend (docs/rendering-rules.md) instead of losing the whole message.
        InvocationError::Rpc(rpc) if is_reply_rejection_rpc(rpc) => {
            TelegramDeliveryError::failed(error.to_string()).with_retry_without_reply()
        }
        // A definite rejection naming the addressed topic's deletion: flag it so the deliverer can
        // run the archive-topic recovery (recreate + resend) instead of failing every message.
        InvocationError::Rpc(rpc) if is_topic_deleted_rpc(rpc) => {
            TelegramDeliveryError::failed(error.to_string()).with_topic_deleted()
        }
        // Definite non-delivery: the server explicitly rejected the request (non-transient Rpc), it
        // failed before/around connection setup (Session/InvalidDc/Authentication), or the
        // response was unparseable (Deserialize). The message was not created.
        _ => TelegramDeliveryError::failed(error.to_string()),
    }
}

/// Collapses a `messages.editForumTopic` result for the archive-topic title sync: a 400
/// `TOPIC_NOT_MODIFIED` (renaming to the title the topic already carries) proves the live title
/// matches the desired one, so it IS success — the expected first sync of a row whose stored
/// title is unknown (pre-0003 rows). Every other error is reported so the caller leaves the
/// stored title stale and the next message retries.
fn edit_forum_topic_outcome(
    result: Result<tl::enums::Updates, InvocationError>,
) -> Result<(), RemoteToTelegramResolveError> {
    match result {
        Ok(_) => Ok(()),
        Err(InvocationError::Rpc(ref rpc))
            if rpc.code == 400 && rpc.name.as_str() == "TOPIC_NOT_MODIFIED" =>
        {
            Ok(())
        }
        Err(error) => Err(RemoteToTelegramResolveError::ArchiveTopicEdit(
            error.to_string(),
        )),
    }
}

fn archive_topic_title(request: &CreateArchiveTopicRequest) -> String {
    let title = request.title_hint.trim();
    let title = if title.is_empty() {
        format!("remote chat {}", request.remote_chat_id.0)
    } else {
        title.to_owned()
    };
    clamp_archive_topic_title(title)
}

fn telegram_random_id() -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as i64)
        .unwrap_or_default();
    now ^ TELEGRAM_RANDOM_ID_COUNTER.fetch_add(1, Ordering::Relaxed)
}

fn topic_id_from_create_forum_topic_response(updates: &tl::enums::Updates) -> Option<i32> {
    match updates {
        tl::enums::Updates::Updates(updates) => {
            updates.updates.iter().find_map(topic_id_from_update)
        }
        _ => None,
    }
}

fn topic_id_from_update(update: &tl::enums::Update) -> Option<i32> {
    let tl::enums::Update::NewChannelMessage(message) = update else {
        return None;
    };
    let tl::enums::Message::Service(service) = &message.message else {
        return None;
    };
    matches!(service.action, tl::enums::MessageAction::TopicCreate(_)).then_some(service.id)
}

pub fn telegram_platform_file_id_from_downloadable<D: Downloadable>(
    downloadable: &D,
) -> Option<String> {
    downloadable
        .to_raw_input_location()
        .map(|location| telegram_platform_file_id_from_location(&location))
}

/// Append a downloaded media chunk to the running buffer, failing if it would push the total past
/// `max_download_bytes`. Mirrors the avatar fetcher's `append_avatar_chunk` byte-cap so a single
/// media download cannot buffer an unbounded `Vec` into memory.
fn append_media_chunk(
    mut bytes: Vec<u8>,
    chunk: &[u8],
    max_download_bytes: usize,
) -> Result<Vec<u8>, TelegramMediaClientError> {
    if bytes.len().saturating_add(chunk.len()) > max_download_bytes {
        return Err(TelegramMediaClientError::new(format!(
            "Telegram media exceeds the configured download cap of {max_download_bytes} bytes"
        )));
    }
    bytes.extend_from_slice(chunk);
    Ok(bytes)
}

fn telegram_platform_file_id_from_location(location: &tl::enums::InputFileLocation) -> String {
    format!(
        "{TELEGRAM_PLATFORM_FILE_ID_PREFIX}{}",
        BASE64_URL_SAFE_NO_PAD.encode(location.to_bytes())
    )
}

fn decode_telegram_platform_file_id(
    file_id: &str,
) -> Result<TelegramPlatformFileLocation, TelegramMediaClientError> {
    let encoded = file_id
        .strip_prefix(TELEGRAM_PLATFORM_FILE_ID_PREFIX)
        .ok_or_else(|| {
            TelegramMediaClientError::new(format!("unsupported Telegram media handle {file_id:?}"))
        })?;
    let bytes = BASE64_URL_SAFE_NO_PAD.decode(encoded).map_err(|error| {
        TelegramMediaClientError::new(format!("invalid Telegram media handle encoding: {error}"))
    })?;
    let location = tl::enums::InputFileLocation::from_bytes(&bytes).map_err(|error| {
        TelegramMediaClientError::new(format!("invalid Telegram media handle payload: {error}"))
    })?;
    Ok(TelegramPlatformFileLocation { location })
}

#[derive(Debug, Clone, PartialEq)]
struct TelegramPlatformFileLocation {
    location: tl::enums::InputFileLocation,
}

impl Downloadable for TelegramPlatformFileLocation {
    fn to_raw_input_location(&self) -> Option<tl::enums::InputFileLocation> {
        Some(self.location.clone())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    use std::time::Duration;

    use grammers_client::InvocationError;
    use grammers_client::media::Attribute;
    use grammers_client::media::Downloadable;
    use grammers_client::media::Uploaded;
    use grammers_client::session::types::PeerRef;
    use grammers_tl_types as tl;

    use super::{
        AlbumMediaSpec, AlbumSendRpc, TELEGRAM_PLATFORM_FILE_ID_PREFIX, TelegramActionSender,
        TelegramControlActionSender, TelegramControlDeliveryError, TelegramControlSendClient,
        TelegramControlSendRequest, TelegramControlSendRequestBuilder,
        TelegramPlatformFileLocation, TelegramSendClient, TelegramSendRequest,
        TelegramSendRequestBuilder, append_media_chunk, archive_topic_title, execute_album_send,
        input_location_media, peer_id_from_chat_id, reply_to_message_id, spoiler_document_external,
        spoiler_photo_external, spoiler_photo_uploaded,
        telegram_platform_file_id_from_downloadable, telegram_platform_file_id_from_location,
        telegram_text_entities, topic_id_from_create_forum_topic_response, uploaded_document,
        uploaded_document_media, video_document_spec, video_uploaded_document,
    };
    use crate::app::control::{
        TelegramControlButton, TelegramControlCallback, TelegramControlCallbackCache,
        TelegramControlResponse, TelegramControlResponseMode, TelegramControlTarget,
    };
    use crate::delivery::{TelegramDeliveryError, TelegramSender};
    use crate::domain::{
        BridgeDirection, Endpoint, ImType, IngestedMessage, MediaSource, MessageFlags, MessagePart,
        PeerType, RemoteChatId, RemoteChatKey, RemotePeerKey, RenderItem, Sender, SourceChat,
        SourceMessageRef, TelegramChatRef, TelegramDeliveryTarget, TelegramMediaInput,
        TelegramMessageRef, TelegramRenderMessage, TelegramRenderTarget, TelegramTextEntity,
        TelegramTextEntityKind,
    };
    use crate::pipelines::{
        ArchiveTopicCreator, CreateArchiveTopicRequest, RemoteToTelegramPipeline,
        RemoteToTelegramPipelineOutcome, RemoteToTelegramResolveError,
    };
    use crate::store::SqliteStore;

    #[test]
    fn classifies_connection_death_as_unknown_and_server_reject_as_failed() {
        use crate::domain::PipelineDiagnosticKind;
        use grammers_client::InvocationError;
        use grammers_client::sender::RpcError;

        // Arrival unconfirmed -> DeliveryUnknown (must not invite a duplicate-delivering resend).
        let unknown_cases = [
            // Connection died mid-send ("read 0 bytes" = TCP EOF): the frame was already written.
            InvocationError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "read 0 bytes",
            )),
            // Request dropped at connection death.
            InvocationError::Dropped,
            // Transient inter-DC server error that survived the bounded retry.
            InvocationError::Rpc(RpcError {
                code: 500,
                name: "INTERDC_CALL_ERROR".to_owned(),
                value: Some(4),
                caused_by: None,
            }),
            // The timeout family is post-hand-off ambiguous (flood_wait.rs: the message may
            // already exist), in BOTH signs and in the `*_TIMEOUT` spelling.
            InvocationError::Rpc(RpcError {
                code: -503,
                name: "Timeout".to_owned(),
                value: None,
                caused_by: None,
            }),
            InvocationError::Rpc(RpcError {
                code: 503,
                name: "Timeout".to_owned(),
                value: None,
                caused_by: None,
            }),
            InvocationError::Rpc(RpcError {
                code: 400,
                name: "SEND_MESSAGE_TIMEOUT".to_owned(),
                value: None,
                caused_by: None,
            }),
        ];
        for error in unknown_cases {
            assert_eq!(
                super::telegram_delivery_error(error).kind,
                PipelineDiagnosticKind::DeliveryUnknown,
            );
        }

        // The server explicitly rejected the request: the message was definitely not created.
        let rejected = InvocationError::Rpc(RpcError {
            code: 400,
            name: "PEER_ID_INVALID".to_owned(),
            value: None,
            caused_by: None,
        });
        let classified = super::telegram_delivery_error(rejected);
        assert_eq!(classified.kind, PipelineDiagnosticKind::DeliveryFailed);
        assert!(
            !classified.retry_without_reply,
            "an unrelated rejection must not trigger the reply-less resend"
        );

        // A rejection caused by the reply id is definite AND flagged for the reply-less resend.
        for name in [
            "REPLY_MESSAGE_ID_INVALID",
            "REPLY_TO_INVALID",
            "MSG_ID_INVALID",
        ] {
            let rejected = InvocationError::Rpc(RpcError {
                code: 400,
                name: name.to_owned(),
                value: None,
                caused_by: None,
            });
            let classified = super::telegram_delivery_error(rejected);
            assert_eq!(classified.kind, PipelineDiagnosticKind::DeliveryFailed);
            assert!(classified.retry_without_reply, "{name} should be flagged");
        }

        // Same name with a NON-400 code is not a definite client rejection: it must not trigger
        // the reply-less resend.
        let non_definite = InvocationError::Rpc(RpcError {
            code: 500,
            name: "MSG_ID_INVALID".to_owned(),
            value: None,
            caused_by: None,
        });
        assert!(
            !super::telegram_delivery_error(non_definite).retry_without_reply,
            "only code-400 rejections may trigger the resend"
        );
    }

    #[test]
    fn edit_forum_topic_outcome_treats_topic_not_modified_as_success() {
        use grammers_client::InvocationError;
        use grammers_client::sender::RpcError;

        let rpc = |code: i32, name: &str| {
            InvocationError::Rpc(RpcError {
                code,
                name: name.to_owned(),
                value: None,
                caused_by: None,
            })
        };

        // Renaming a topic to the title it already carries: Telegram spells that 400
        // TOPIC_NOT_MODIFIED, which proves the live title matches — success for the title sync
        // (guaranteed when backfilling a pre-0003 row whose stored title is unknown).
        assert!(super::edit_forum_topic_outcome(Err(rpc(400, "TOPIC_NOT_MODIFIED"))).is_ok());

        // Any other rejection stays an error: the caller logs it and the un-updated stored title
        // retries the sync on the next message.
        assert!(super::edit_forum_topic_outcome(Err(rpc(400, "CHAT_ADMIN_REQUIRED"))).is_err());

        // Only a definite 400 proves the rename is a no-op.
        assert!(super::edit_forum_topic_outcome(Err(rpc(500, "TOPIC_NOT_MODIFIED"))).is_err());

        // A successful edit is success regardless of the Updates payload.
        assert!(super::edit_forum_topic_outcome(Ok(tl::enums::Updates::TooLong)).is_ok());
    }

    #[test]
    fn classifies_topic_deleted_but_not_topic_closed_as_a_recreation_signal() {
        use crate::domain::PipelineDiagnosticKind;
        use grammers_client::InvocationError;
        use grammers_client::sender::RpcError;

        let rpc = |code: i32, name: &str| {
            InvocationError::Rpc(RpcError {
                code,
                name: name.to_owned(),
                value: None,
                caused_by: None,
            })
        };

        // 400 TOPIC_DELETED: definite, and flagged for the archive-topic recovery.
        let deleted = super::telegram_delivery_error(rpc(400, "TOPIC_DELETED"));
        assert_eq!(deleted.kind, PipelineDiagnosticKind::DeliveryFailed);
        assert!(deleted.topic_deleted);
        assert!(!deleted.retry_without_reply);

        // TOPIC_CLOSED: the topic still exists — recreating would fork the archive history — so
        // it must stay an ordinary deterministic failure.
        let closed = super::telegram_delivery_error(rpc(400, "TOPIC_CLOSED"));
        assert_eq!(closed.kind, PipelineDiagnosticKind::DeliveryFailed);
        assert!(!closed.topic_deleted);
        assert!(!closed.retry_without_reply);

        // Only a definite 400 proves the message was not created.
        assert!(!super::telegram_delivery_error(rpc(500, "TOPIC_DELETED")).topic_deleted);

        // The reply-id family carries its own flag but never the topic one: the deliverer decides
        // whether the topic id was the only message id in the request (rule R2).
        let msg_id = super::telegram_delivery_error(rpc(400, "MSG_ID_INVALID"));
        assert!(msg_id.retry_without_reply);
        assert!(!msg_id.topic_deleted);
    }

    #[test]
    fn sticker_upload_filename_sniffs_the_actual_container() {
        // EBML header (webm/mkv) — what ffmpeg_gif_to_webm emits for animated mface.
        assert_eq!(
            super::sticker_upload_filename(&[0x1A, 0x45, 0xDF, 0xA3, 0x01]),
            "sticker.webm"
        );
        assert_eq!(super::sticker_upload_filename(b"GIF89a..."), "sticker.gif");
        assert_eq!(
            super::sticker_upload_filename(b"RIFF....WEBP"),
            "sticker.webp"
        );
    }

    #[test]
    fn sticker_document_spec_marks_webm_and_webp_as_stickers() {
        // WEBM (VP9 video sticker) and WEBP (static) go out as real stickers.
        assert_eq!(
            super::sticker_document_spec(&[0x1A, 0x45, 0xDF, 0xA3, 0x01]),
            Some(("sticker.webm", "video/webm"))
        );
        assert_eq!(
            super::sticker_document_spec(b"RIFF\0\0\0\0WEBP..."),
            Some(("sticker.webp", "image/webp"))
        );
        // GIF (and anything else) can't be a sticker → falls back to the document path.
        assert_eq!(super::sticker_document_spec(b"GIF89a..."), None);
    }

    #[test]
    fn append_media_chunk_accumulates_until_the_cap() {
        let bytes = append_media_chunk(Vec::new(), &[1, 2, 3], 5).unwrap();
        let bytes = append_media_chunk(bytes, &[4, 5], 5).unwrap();
        assert_eq!(bytes, vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn append_media_chunk_fails_fast_when_chunk_would_exceed_cap() {
        let bytes = append_media_chunk(Vec::new(), &[1, 2, 3], 4).unwrap();
        let error = append_media_chunk(bytes, &[4, 5], 4).unwrap_err();
        assert!(
            error.message.contains("download cap"),
            "got: {}",
            error.message
        );
    }

    #[derive(Clone, Default)]
    struct FakeTelegramClient {
        requests: Arc<Mutex<Vec<TelegramSendRequest>>>,
        next_msg_id: Arc<Mutex<i32>>,
    }

    #[derive(Clone, Default)]
    struct FakeTelegramControlClient {
        requests: Arc<Mutex<Vec<TelegramControlSendRequest>>>,
    }

    impl FakeTelegramControlClient {
        fn requests(&self) -> Vec<TelegramControlSendRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl TelegramControlSendClient for FakeTelegramControlClient {
        fn send_control_request<'a>(
            &'a self,
            request: TelegramControlSendRequest,
        ) -> Pin<Box<dyn Future<Output = Result<(), TelegramControlDeliveryError>> + Send + 'a>>
        {
            Box::pin(async move {
                self.requests.lock().unwrap().push(request);
                Ok(())
            })
        }
    }

    impl FakeTelegramClient {
        fn requests(&self) -> Vec<TelegramSendRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl TelegramSendClient for FakeTelegramClient {
        fn send_request<'a>(
            &'a self,
            request: TelegramSendRequest,
        ) -> Pin<
            Box<dyn Future<Output = Result<TelegramMessageRef, TelegramDeliveryError>> + Send + 'a>,
        > {
            Box::pin(async move {
                let target = match &request {
                    TelegramSendRequest::Text { target, .. }
                    | TelegramSendRequest::Html { target, .. }
                    | TelegramSendRequest::Photo { target, .. }
                    | TelegramSendRequest::Document { target, .. }
                    | TelegramSendRequest::Voice { target, .. }
                    | TelegramSendRequest::Video { target, .. }
                    | TelegramSendRequest::Sticker { target, .. }
                    | TelegramSendRequest::Location { target, .. } => target.clone(),
                };
                self.requests.lock().unwrap().push(request);
                let msg_id = {
                    let mut next_msg_id = self.next_msg_id.lock().unwrap();
                    if *next_msg_id == 0 {
                        *next_msg_id = 900;
                    }
                    let msg_id = *next_msg_id;
                    *next_msg_id += 1;
                    msg_id
                };
                Ok(TelegramMessageRef {
                    chat: TelegramChatRef {
                        chat_id: target.chat_id,
                    },
                    msg_id,
                })
            })
        }
    }

    #[derive(Clone)]
    struct FakeArchiveTopicCreator;

    impl ArchiveTopicCreator for FakeArchiveTopicCreator {
        fn create_archive_topic(
            &self,
            _request: CreateArchiveTopicRequest,
        ) -> Pin<Box<dyn Future<Output = Result<i32, RemoteToTelegramResolveError>> + Send + '_>>
        {
            Box::pin(async { Ok(88) })
        }

        fn edit_archive_topic_title(
            &self,
            _archive_chat_id: i64,
            _topic_id: i32,
            _title: String,
        ) -> Pin<Box<dyn Future<Output = Result<(), RemoteToTelegramResolveError>> + Send + '_>>
        {
            Box::pin(async { Ok(()) })
        }
    }

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    fn remote_chat_key() -> RemoteChatKey {
        RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "42")
    }

    fn remote_text_message(msg_id: &str, text: &str) -> crate::domain::BridgeMessage {
        let chat = remote_chat_key();
        crate::domain::BridgeMessage {
            source: SourceMessageRef::Remote {
                chat: chat.clone(),
                msg_id: msg_id.to_owned(),
            },
            chat: SourceChat::Remote(chat),
            sender: Sender::remote(
                RemotePeerKey::new(ImType::Qq, PeerType::User, "u1"),
                "Alice",
            ),
            timestamp: 1,
            reply_to: None,
            thread: None,
            parts: vec![MessagePart::text(text)],
            flags: MessageFlags::default(),
        }
    }

    fn telegram_target() -> TelegramDeliveryTarget {
        TelegramDeliveryTarget {
            chat_id: -100,
            topic_id: Some(88),
        }
    }

    fn control_target() -> TelegramControlTarget {
        TelegramControlTarget {
            chat_id: -100,
            packed_type: 2,
            message_id: Some(42),
            topic_id: Some(88),
        }
    }

    #[test]
    fn grammers_peer_id_uses_bot_api_dialog_id() {
        let peer_id = peer_id_from_chat_id(-1001234567890).unwrap();

        assert_eq!(peer_id.bot_api_dialog_id(), Some(-1001234567890));
        assert_eq!(peer_id.bare_id(), Some(1234567890));
    }

    #[test]
    fn grammers_reply_target_prefers_explicit_reply_over_topic() {
        let target = TelegramDeliveryTarget {
            chat_id: -100,
            topic_id: Some(88),
        };
        let reply = TelegramMessageRef {
            chat: TelegramChatRef { chat_id: -100 },
            msg_id: 42,
        };

        assert_eq!(reply_to_message_id(&target, Some(&reply)), Some(42));
        assert_eq!(reply_to_message_id(&target, None), Some(88));
    }

    #[test]
    fn archive_topic_title_uses_hint_or_remote_chat_fallback_and_truncates() {
        let request = CreateArchiveTopicRequest {
            archive_chat_id: -100,
            remote_chat_id: RemoteChatId(7),
            title_hint: "  QQ group  ".to_owned(),
        };
        assert_eq!(archive_topic_title(&request), "QQ group");

        let fallback = CreateArchiveTopicRequest {
            archive_chat_id: -100,
            remote_chat_id: RemoteChatId(7),
            title_hint: "  ".to_owned(),
        };
        assert_eq!(archive_topic_title(&fallback), "remote chat 7");

        let long = CreateArchiveTopicRequest {
            archive_chat_id: -100,
            remote_chat_id: RemoteChatId(7),
            title_hint: "x".repeat(200),
        };
        assert_eq!(archive_topic_title(&long).chars().count(), 128);
    }

    #[test]
    fn create_forum_topic_response_extracts_created_topic_message_id() {
        let response = tl::types::Updates {
            updates: vec![
                tl::types::UpdateNewChannelMessage {
                    message: tl::types::MessageService {
                        out: false,
                        mentioned: false,
                        media_unread: false,
                        reactions_are_possible: false,
                        silent: false,
                        post: false,
                        legacy: false,
                        id: 88,
                        from_id: None,
                        peer_id: tl::types::PeerChannel { channel_id: 7 }.into(),
                        saved_peer_id: None,
                        reply_to: None,
                        date: 1,
                        action: tl::types::MessageActionTopicCreate {
                            title_missing: false,
                            title: "topic".to_owned(),
                            icon_color: 0,
                            icon_emoji_id: None,
                        }
                        .into(),
                        reactions: None,
                        ttl_period: None,
                    }
                    .into(),
                    pts: 1,
                    pts_count: 1,
                }
                .into(),
            ],
            users: Vec::new(),
            chats: Vec::new(),
            date: 1,
            seq: 1,
        }
        .into();

        assert_eq!(
            topic_id_from_create_forum_topic_response(&response),
            Some(88)
        );
    }

    #[test]
    fn grammers_entities_convert_custom_emoji_id_to_document_entity() {
        let entities = telegram_text_entities(&[TelegramTextEntity {
            offset_utf16: 0,
            length_utf16: 2,
            kind: TelegramTextEntityKind::CustomEmoji {
                custom_emoji_id: "12345".to_owned(),
            },
        }])
        .unwrap();

        let [tl::enums::MessageEntity::CustomEmoji(entity)] = entities.as_slice() else {
            panic!("expected custom emoji entity");
        };
        assert_eq!(entity.offset, 0);
        assert_eq!(entity.length, 2);
        assert_eq!(entity.document_id, 12345);
    }

    #[test]
    fn grammers_entities_convert_spoiler_entity() {
        let entities = telegram_text_entities(&[TelegramTextEntity {
            offset_utf16: 13,
            length_utf16: 5,
            kind: TelegramTextEntityKind::Spoiler,
        }])
        .unwrap();

        let [tl::enums::MessageEntity::Spoiler(entity)] = entities.as_slice() else {
            panic!("expected spoiler entity");
        };
        assert_eq!(entity.offset, 13);
        assert_eq!(entity.length, 5);
    }

    #[test]
    fn grammers_entities_reject_invalid_custom_emoji_id() {
        let error = telegram_text_entities(&[TelegramTextEntity {
            offset_utf16: 0,
            length_utf16: 2,
            kind: TelegramTextEntityKind::CustomEmoji {
                custom_emoji_id: "not-a-number".to_owned(),
            },
        }])
        .unwrap_err();

        assert!(
            error
                .message
                .contains("invalid Telegram custom emoji id \"not-a-number\"")
        );
    }

    #[test]
    fn telegram_platform_file_id_round_trips_input_file_location() {
        let location = input_document_file_location();
        let file_id = telegram_platform_file_id_from_location(&location);

        assert!(file_id.starts_with(TELEGRAM_PLATFORM_FILE_ID_PREFIX));
        assert_eq!(
            super::decode_telegram_platform_file_id(&file_id)
                .unwrap()
                .to_raw_input_location(),
            Some(location)
        );
    }

    #[test]
    fn telegram_platform_file_id_from_downloadable_uses_raw_location() {
        let handle = TelegramPlatformFileLocation {
            location: input_document_file_location(),
        };

        let file_id = telegram_platform_file_id_from_downloadable(&handle).unwrap();

        assert_eq!(
            super::decode_telegram_platform_file_id(&file_id)
                .unwrap()
                .to_raw_input_location(),
            handle.to_raw_input_location()
        );
    }

    #[test]
    fn invalid_telegram_platform_file_id_is_rejected() {
        let error = super::decode_telegram_platform_file_id("photo-1").unwrap_err();

        assert!(error.message.contains("unsupported Telegram media handle"));
    }

    #[test]
    fn grammers_location_media_uses_venue_when_metadata_exists() {
        let media = input_location_media(crate::domain::LocationPart {
            latitude: 1.5,
            longitude: 2.5,
            title: Some("Place".to_owned()),
            address: Some("Road".to_owned()),
        });

        let tl::enums::InputMedia::Venue(venue) = media else {
            panic!("expected venue media");
        };
        assert_eq!(venue.title, "Place");
        assert_eq!(venue.address, "Road");
    }

    fn input_document_file_location() -> tl::enums::InputFileLocation {
        tl::types::InputDocumentFileLocation {
            id: 11,
            access_hash: 22,
            file_reference: vec![1, 2, 3],
            thumb_size: String::new(),
        }
        .into()
    }

    #[test]
    fn builds_text_send_request_with_reply_and_entities() {
        let reply = TelegramMessageRef {
            chat: TelegramChatRef { chat_id: -100 },
            msg_id: 41,
        };
        let item = RenderItem::primary(TelegramRenderMessage {
            reply_to: Some(reply.clone()),
            target: TelegramRenderTarget::Text,
            content: "hello".to_owned(),
            entities: Vec::new(),
        });

        let request = TelegramSendRequestBuilder.build(&telegram_target(), &item);

        assert_eq!(
            request,
            TelegramSendRequest::Text {
                target: telegram_target(),
                reply_to: Some(reply),
                text: "hello".to_owned(),
                entities: Vec::new(),
            }
        );
    }

    #[test]
    fn builds_photo_send_request_with_caption() {
        let item = RenderItem::primary(TelegramRenderMessage {
            reply_to: None,
            target: TelegramRenderTarget::Photo {
                media: TelegramMediaInput::Source(MediaSource::Url(
                    "https://example.com/a.png".to_owned(),
                )),
                caption: Some("caption".to_owned()),
                spoiler: false,
            },
            content: "caption".to_owned(),
            entities: Vec::new(),
        });

        let request = TelegramSendRequestBuilder.build(&telegram_target(), &item);

        let TelegramSendRequest::Photo {
            target,
            media,
            caption,
            ..
        } = request
        else {
            unreachable!();
        };
        assert_eq!(target, telegram_target());
        assert_eq!(
            media,
            TelegramMediaInput::Source(MediaSource::Url("https://example.com/a.png".to_owned()))
        );
        assert_eq!(caption.as_deref(), Some("caption"));
    }

    #[test]
    fn builds_document_send_request_with_animated_flag() {
        // The render-target → send-request link for documents: `animated` (and spoiler/filename)
        // must survive the builder, or an Animation renders as a plain file downstream.
        let item = RenderItem::primary(TelegramRenderMessage {
            reply_to: None,
            target: TelegramRenderTarget::Document {
                media: TelegramMediaInput::Source(MediaSource::Bytes {
                    bytes: b"GIF89a fake animated".to_vec(),
                }),
                filename: Some("image.gif".to_owned()),
                caption: None,
                spoiler: true,
                animated: true,
            },
            content: String::new(),
            entities: Vec::new(),
        });

        let request = TelegramSendRequestBuilder.build(&telegram_target(), &item);

        let TelegramSendRequest::Document {
            animated,
            spoiler,
            filename,
            ..
        } = request
        else {
            unreachable!();
        };
        assert!(animated);
        assert!(spoiler);
        assert_eq!(filename.as_deref(), Some("image.gif"));
    }

    #[test]
    fn spoiler_media_builders_set_the_spoiler_flag() {
        // A `collapse`d sender's media is built as raw TL types with spoiler=true (grammers' high-
        // level builders hardcode false). Verify each variant carries the flag, and that an uploaded
        // document gets the right MIME (so a spoiler'd video still plays inline rather than as a file).
        let uploaded = || Uploaded {
            raw: tl::types::InputFile {
                id: 1,
                parts: 1,
                name: "video.mp4".to_owned(),
                md5_checksum: String::new(),
            }
            .into(),
        };
        match spoiler_photo_external("https://x/a.png".to_owned()) {
            tl::enums::InputMedia::PhotoExternal(m) => assert!(m.spoiler),
            other => panic!("expected PhotoExternal, got {other:?}"),
        }
        match spoiler_document_external("https://x/v.mp4".to_owned()) {
            tl::enums::InputMedia::DocumentExternal(m) => assert!(m.spoiler),
            other => panic!("expected DocumentExternal, got {other:?}"),
        }
        match spoiler_photo_uploaded(uploaded()) {
            tl::enums::InputMedia::UploadedPhoto(m) => assert!(m.spoiler),
            other => panic!("expected UploadedPhoto, got {other:?}"),
        }
        match uploaded_document(uploaded(), "video.mp4".to_owned(), None, true) {
            tl::enums::InputMedia::UploadedDocument(m) => {
                assert!(m.spoiler);
                assert_eq!(m.mime_type, "video/mp4");
            }
            other => panic!("expected UploadedDocument, got {other:?}"),
        }
    }

    #[test]
    fn uploaded_document_media_routes_animated_over_spoiler() {
        // The dispatch seam the delivery path rides on: animated WINS for BOTH spoiler values
        // (the animated shape carries the spoiler flag itself); non-animated spoiler keeps the
        // spoiler document shape WITHOUT the Animated attribute; plain stays plain.
        let uploaded = || Uploaded {
            raw: tl::types::InputFile {
                id: 1,
                parts: 1,
                name: "image.gif".to_owned(),
                md5_checksum: String::new(),
            }
            .into(),
        };
        let has_animated = |m: &tl::types::InputMediaUploadedDocument| {
            m.attributes
                .iter()
                .any(|a| matches!(a, tl::enums::DocumentAttribute::Animated))
        };
        for spoiler in [false, true] {
            match uploaded_document_media(uploaded(), "image.gif".to_owned(), None, spoiler, true) {
                tl::enums::InputMedia::UploadedDocument(m) => {
                    assert!(has_animated(&m), "animated must win over the spoiler shape");
                    assert_eq!(m.spoiler, spoiler);
                    assert_eq!(m.mime_type, "image/gif");
                }
                other => panic!("expected UploadedDocument, got {other:?}"),
            }
        }
        match uploaded_document_media(
            uploaded(),
            "video.mp4".to_owned(),
            Some(Attribute::Video {
                round_message: false,
                supports_streaming: true,
                duration: Duration::ZERO,
                w: 0,
                h: 0,
            }),
            true,
            false,
        ) {
            tl::enums::InputMedia::UploadedDocument(m) => {
                assert!(!has_animated(&m));
                assert!(m.spoiler);
                assert_eq!(m.mime_type, "video/mp4");
                assert!(
                    m.attributes
                        .iter()
                        .any(|a| matches!(a, tl::enums::DocumentAttribute::Video(_))),
                    "the caller's attribute must survive the raw path"
                );
            }
            other => panic!("expected UploadedDocument, got {other:?}"),
        }
        match uploaded_document_media(uploaded(), "file.bin".to_owned(), None, false, false) {
            tl::enums::InputMedia::UploadedDocument(m) => {
                assert!(!has_animated(&m));
                assert!(!m.spoiler);
            }
            other => panic!("expected UploadedDocument, got {other:?}"),
        }
    }

    #[test]
    fn video_upload_carries_parsed_size_and_duration_on_both_spoiler_paths() {
        // Drive the Video send-request shape, not a hand-built Attribute: `video_uploaded_document`
        // is the same filename+geometry+raw-TL composition the Video branch uses (via
        // `video_document_spec`) after upload. A future arm that hardcodes w=h=0 without that
        // helper is a review defect; this test fails if the helper itself ships zeros.
        let bytes = crate::services::mp4::fixtures::video_geometry_file(1920, 1080, 1000, 60_000);
        let uploaded = || Uploaded {
            raw: tl::types::InputFile {
                id: 1,
                parts: 1,
                name: "video.mp4".to_owned(),
                md5_checksum: String::new(),
            }
            .into(),
        };
        for spoiler in [false, true] {
            let request = TelegramSendRequest::Video {
                target: telegram_target(),
                reply_to: None,
                media: TelegramMediaInput::Source(MediaSource::Bytes {
                    bytes: bytes.clone(),
                }),
                filename: Some("clip.mp4".to_owned()),
                caption: None,
                entities: Vec::new(),
                spoiler,
            };
            let TelegramSendRequest::Video {
                media,
                filename,
                spoiler,
                ..
            } = &request
            else {
                unreachable!("just constructed a Video request");
            };
            match video_uploaded_document(uploaded(), media, filename.clone(), *spoiler) {
                tl::enums::InputMedia::UploadedDocument(m) => {
                    assert_eq!(m.spoiler, *spoiler);
                    assert_eq!(m.mime_type, "video/mp4");
                    let video = m.attributes.iter().find_map(|a| match a {
                        tl::enums::DocumentAttribute::Video(v) => Some(v),
                        _ => None,
                    });
                    let video = video.expect("DocumentAttributeVideo must survive the raw path");
                    assert!(!video.round_message);
                    assert!(video.supports_streaming);
                    assert_eq!(video.w, 1920);
                    assert_eq!(video.h, 1080);
                    assert_eq!(video.duration, 60.0);
                    assert!(
                        m.attributes.iter().any(|a| matches!(
                            a,
                            tl::enums::DocumentAttribute::Filename(f) if f.file_name == "clip.mp4"
                        )),
                        "the request filename must survive"
                    );
                }
                other => panic!("expected UploadedDocument, got {other:?}"),
            }
        }
        // URL videos have no bytes to sniff. The live path is document_url (attributes are a
        // no-op); this only checks the spec the Video arm still builds before that branch.
        let url_request = TelegramSendRequest::Video {
            target: telegram_target(),
            reply_to: None,
            media: TelegramMediaInput::Source(MediaSource::Url(
                "https://example.com/v.mp4".to_owned(),
            )),
            filename: None,
            caption: None,
            entities: Vec::new(),
            spoiler: false,
        };
        let TelegramSendRequest::Video {
            media, filename, ..
        } = &url_request
        else {
            unreachable!("just constructed a Video request");
        };
        let (name, attribute) = video_document_spec(media, filename.clone());
        assert_eq!(name, "video.mp4");
        match attribute {
            Attribute::Video { w, h, duration, .. } => {
                assert_eq!((w, h, duration), (0, 0, Duration::ZERO));
            }
            _ => panic!("expected Video attribute, got a different variant"),
        }
    }

    #[test]
    fn animated_document_carries_gif_mime_and_animated_attribute() {
        // An Animation part ships as a raw uploaded document: gif MIME (guessed from the enricher's
        // forced `.gif` filename), documentAttributeAnimated so Telegram renders an autoplaying
        // GIF, force_file=false, and the spoiler flag plumbed for both values.
        let uploaded = || Uploaded {
            raw: tl::types::InputFile {
                id: 1,
                parts: 1,
                name: "image.gif".to_owned(),
                md5_checksum: String::new(),
            }
            .into(),
        };
        for spoiler in [false, true] {
            match super::animated_document_uploaded(uploaded(), "image.gif".to_owned(), spoiler) {
                tl::enums::InputMedia::UploadedDocument(m) => {
                    assert_eq!(m.mime_type, "image/gif");
                    assert!(!m.force_file);
                    assert_eq!(m.spoiler, spoiler);
                    assert!(
                        m.attributes
                            .iter()
                            .any(|a| matches!(a, tl::enums::DocumentAttribute::Animated)),
                        "missing documentAttributeAnimated: {:?}",
                        m.attributes
                    );
                    assert!(m.attributes.iter().any(|a| matches!(
                        a,
                        tl::enums::DocumentAttribute::Filename(f) if f.file_name == "image.gif"
                    )));
                }
                other => panic!("expected UploadedDocument, got {other:?}"),
            }
        }
    }

    fn album_photo_request(
        media: TelegramMediaInput,
        entities: Vec<TelegramTextEntity>,
        spoiler: bool,
    ) -> TelegramSendRequest {
        TelegramSendRequest::Photo {
            target: telegram_target(), // topic_id = Some(88)
            reply_to: None,
            media,
            caption: Some("cap".to_owned()),
            entities,
            spoiler,
        }
    }

    #[test]
    fn album_member_plan_classifies_membership_and_errors() {
        use super::{AlbumSourcePlan, album_member_plan};

        // A non-photo request is never an album member → send individually.
        let sticker = TelegramSendRequest::Sticker {
            target: telegram_target(),
            reply_to: None,
            media: TelegramMediaInput::Source(MediaSource::Url("https://x/s.webp".to_owned())),
            header_button: None,
        };
        assert!(matches!(album_member_plan(&sticker), Ok(None)));

        // A sticker container INSIDE a photo request → also individual (Ok(None)), never poisons
        // the album.
        let sticker_bytes = album_photo_request(
            TelegramMediaInput::Source(MediaSource::Bytes {
                bytes: b"RIFF\0\0\0\0WEBP...".to_vec(),
            }),
            Vec::new(),
            false,
        );
        assert!(matches!(album_member_plan(&sticker_bytes), Ok(None)));

        // An external URL → a URL member carrying caption/reply/spoiler; no upload needed.
        let url = album_photo_request(
            TelegramMediaInput::Source(MediaSource::Url("https://x/a.png".to_owned())),
            Vec::new(),
            true,
        );
        let plan = album_member_plan(&url)
            .unwrap()
            .expect("a URL album member");
        assert!(matches!(
            plan.source,
            AlbumSourcePlan::Url("https://x/a.png")
        ));
        assert_eq!(plan.caption, "cap");
        assert_eq!(plan.reply_to, Some(88)); // topic id, since reply_to is None
        assert!(plan.spoiler);

        // A genuine image byte source → still needs uploading.
        let bytes = album_photo_request(
            TelegramMediaInput::Source(MediaSource::Bytes {
                bytes: vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00],
            }),
            Vec::new(),
            false,
        );
        let plan = album_member_plan(&bytes)
            .unwrap()
            .expect("a byte album member");
        assert!(matches!(plan.source, AlbumSourcePlan::NeedsUpload(_)));

        // Sources an album photo cannot carry → Err (before any upload).
        for unsupported in [
            TelegramMediaInput::Source(MediaSource::PlatformFile {
                id: "plat-1".to_owned(),
            }),
            TelegramMediaInput::ExistingTelegramFile {
                id: "tg-1".to_owned(),
            },
        ] {
            assert!(
                album_member_plan(&album_photo_request(unsupported, Vec::new(), false)).is_err()
            );
        }
    }

    #[test]
    fn album_member_plan_validates_entities_before_the_source() {
        use super::album_member_plan;

        // A bad entity (a non-numeric custom-emoji id fails `telegram_text_entities`) must fail the
        // member. Entities are validated BEFORE the source, so it takes precedence over — and is
        // reported without ever reaching — an unsupported source or an upload.
        let bad_entities = vec![TelegramTextEntity {
            offset_utf16: 0,
            length_utf16: 1,
            kind: TelegramTextEntityKind::CustomEmoji {
                custom_emoji_id: "not-a-number".to_owned(),
            },
        }];
        // Even paired with an unsupported source, the entity error wins.
        let request = album_photo_request(
            TelegramMediaInput::Source(MediaSource::PlatformFile {
                id: "plat-1".to_owned(),
            }),
            bad_entities,
            false,
        );
        let Err(error) = album_member_plan(&request) else {
            panic!("a bad entity must fail the member before the source is inspected");
        };
        assert!(
            error.message.contains("custom emoji id"),
            "the entity error must win over the unsupported-source error: {}",
            error.message
        );
    }

    /// The `messages.uploadMedia` answer for a successfully registered photo. The response never
    /// echoes a spoiler flag — the visible flag must come from the member's plan.
    fn registered_photo_response() -> tl::enums::MessageMedia {
        tl::types::MessageMediaPhoto {
            spoiler: false,
            live_photo: false,
            photo: Some(
                tl::types::Photo {
                    has_stickers: false,
                    id: 7,
                    access_hash: 99,
                    file_reference: vec![1, 2, 3],
                    date: 0,
                    sizes: Vec::new(),
                    video_sizes: None,
                    dc_id: 2,
                }
                .into(),
            ),
            ttl_seconds: None,
            video: None,
        }
        .into()
    }

    #[test]
    fn album_spoiler_survives_registration_for_both_source_kinds() {
        use super::{AlbumMediaSource, album_photo_raw_media, registered_album_photo};

        let uploaded = super::Uploaded {
            raw: tl::types::InputFile {
                id: 1,
                parts: 1,
                name: "photo.jpg".to_owned(),
                md5_checksum: String::new(),
            }
            .into(),
        };

        for source in [
            AlbumMediaSource::Url("https://x/a.png".to_owned()),
            AlbumMediaSource::Uploaded(uploaded),
        ] {
            // Each source kind produces its registration payload (the media sent to uploadMedia)...
            match (&source, album_photo_raw_media(&source, true)) {
                (AlbumMediaSource::Url(_), tl::enums::InputMedia::PhotoExternal(m)) => {
                    assert_eq!(m.url, "https://x/a.png");
                }
                (AlbumMediaSource::Uploaded(_), tl::enums::InputMedia::UploadedPhoto(_)) => {}
                (_, other) => panic!("unexpected registration payload: {other:?}"),
            }

            // ...and the registered product is what sendMultiMedia actually carries: grammers'
            // send_album passes an `InputMedia::Photo` through its rewrite loop untouched (see the
            // grammers pin note in Cargo.toml), so THIS spoiler flag is the one users see.
            let media = registered_album_photo(registered_photo_response(), true).unwrap();
            assert!(media.spoiler);
            match media.id {
                tl::enums::InputPhoto::Photo(photo) => {
                    assert_eq!(photo.id, 7);
                    assert_eq!(photo.access_hash, 99);
                    assert_eq!(photo.file_reference, vec![1, 2, 3]);
                }
                other => panic!("expected a real photo reference, got {other:?}"),
            }
            let plain = registered_album_photo(registered_photo_response(), false).unwrap();
            assert!(!plain.spoiler);
        }
    }

    #[test]
    fn registered_album_photo_rejects_unusable_registration_responses() {
        use super::registered_album_photo;

        // Telegram answered with non-photo media (e.g. a contact) — the member must fail, not the
        // whole chunk (the caller records a per-member error).
        let contact: tl::enums::MessageMedia = tl::types::MessageMediaContact {
            phone_number: String::new(),
            first_name: String::new(),
            last_name: String::new(),
            vcard: String::new(),
            user_id: 1,
        }
        .into();
        assert!(registered_album_photo(contact, true).is_err());

        // A photo-shaped response without a photo reference.
        let missing: tl::enums::MessageMedia = tl::types::MessageMediaPhoto {
            spoiler: false,
            live_photo: false,
            photo: None,
            ttl_seconds: None,
            video: None,
        }
        .into();
        assert!(registered_album_photo(missing, true).is_err());

        // An explicitly empty photo (maps to `InputPhoto::Empty`, which sendMultiMedia rejects).
        let empty: tl::enums::MessageMedia = tl::types::MessageMediaPhoto {
            spoiler: false,
            live_photo: false,
            photo: Some(tl::types::PhotoEmpty { id: 1 }.into()),
            ttl_seconds: None,
            video: None,
        }
        .into();
        assert!(registered_album_photo(empty, true).is_err());

        // An empty media response carries nothing usable at all.
        assert!(registered_album_photo(tl::enums::MessageMedia::Empty, true).is_err());
    }

    #[test]
    fn plan_album_segments_keeps_source_order_and_flushes_around_individuals() {
        use super::AlbumMemberKind::{Albumable, Failed, Individual};
        use super::{AlbumSegment, plan_album_segments};

        // [A, I, A, A]: the individual breaks the run IN PLACE — the send order must be
        // album[0], individual[1], album[2, 3]; the individual must never jump the queue.
        let segments = plan_album_segments(&[Albumable, Individual, Albumable, Albumable], 10);
        assert_eq!(segments.len(), 3);
        assert!(matches!(&segments[0], AlbumSegment::Album(p) if p == &[0]));
        assert!(matches!(&segments[1], AlbumSegment::Individual(1)));
        assert!(matches!(&segments[2], AlbumSegment::Album(p) if p == &[2, 3]));

        // A failed member emits nothing visible, so (unlike an individual) it does NOT break the
        // run around it.
        let segments = plan_album_segments(&[Albumable, Failed, Albumable], 10);
        assert_eq!(segments.len(), 1);
        assert!(matches!(&segments[0], AlbumSegment::Album(p) if p == &[0, 2]));

        // Degenerate inputs plan sanely.
        let segments = plan_album_segments(&[Individual, Individual], 10);
        assert_eq!(segments.len(), 2);
        assert!(matches!(&segments[0], AlbumSegment::Individual(0)));
        assert!(matches!(&segments[1], AlbumSegment::Individual(1)));
        assert!(plan_album_segments(&[], 10).is_empty());
        assert!(plan_album_segments(&[Failed], 10).is_empty());
    }

    #[test]
    fn plan_album_segments_chunks_long_runs_to_the_album_limit() {
        use super::{AlbumMemberKind, AlbumSegment, plan_album_segments};

        // 11 albumables at Telegram's limit of 10 → a full chunk plus a singleton remainder (the
        // singleton still goes out via send_album as a one-member sendMultiMedia).
        let kinds = vec![AlbumMemberKind::Albumable; 11];
        let segments = plan_album_segments(&kinds, 10);
        assert_eq!(segments.len(), 2);
        assert!(matches!(
            &segments[0],
            AlbumSegment::Album(p) if p.len() == 10 && p[0] == 0 && p[9] == 9
        ));
        assert!(matches!(&segments[1], AlbumSegment::Album(p) if p == &[10]));

        // An individual right at a chunk boundary must not flush an empty album.
        let mut kinds = vec![AlbumMemberKind::Albumable; 10];
        kinds.push(AlbumMemberKind::Individual);
        let segments = plan_album_segments(&kinds, 10);
        assert_eq!(segments.len(), 2);
        assert!(matches!(&segments[0], AlbumSegment::Album(p) if p.len() == 10));
        assert!(matches!(&segments[1], AlbumSegment::Individual(10)));
    }

    #[test]
    fn album_flood_retry_rebuilds_from_the_registered_clone_without_reregistering() {
        use super::{AlbumMediaSpec, build_album_input_media};

        let registered = tl::types::InputMediaPhoto {
            spoiler: true,
            live_photo: false,
            id: tl::types::InputPhoto {
                id: 7,
                access_hash: 99,
                file_reference: vec![1, 2],
            }
            .into(),
            ttl_seconds: None,
            video: None,
        };
        let spec = AlbumMediaSpec {
            caption: "cap".to_owned(),
            entities: Vec::new(),
            reply_to: Some(88),
            media: registered.clone(),
        };

        // The retry closure rebuilds each attempt's InputMedia from a Clone of the spec. The spec
        // carries ONLY the registered photo reference — no URL, no `Uploaded` handle — so a rebuild
        // structurally cannot re-invoke `messages.uploadMedia` (no orphan registrations), and the
        // reference it re-sends is bit-identical to the registered one, spoiler included.
        let retry_view = spec.clone();
        assert_eq!(retry_view.media, registered);
        assert!(retry_view.media.spoiler);
        // The real rebuild entry point consumes only clones of the spec's fields.
        let _rebuilt = build_album_input_media(&retry_view);
        assert_eq!(retry_view.media, registered);
    }

    /// One member's registered photo reference as one chunk attempt saw it, captured so tests can
    /// assert a retry re-sends the exact same registration (id / access_hash / file_reference /
    /// spoiler) without a fresh `uploadMedia`.
    #[derive(Debug, Clone, PartialEq)]
    struct AlbumChunkMemberRef {
        key: String,
        photo_id: i64,
        access_hash: i64,
        file_reference: Vec<u8>,
        spoiler: bool,
    }

    /// The observable side effects of [`execute_album_send`], in call order. `Spec` is invisible
    /// (upload + registration); `Individual` and `ChunkAttempt` are on-screen sends.
    #[derive(Debug, Clone, PartialEq)]
    enum AlbumRpcEvent {
        ResolvePeer,
        Spec { key: String },
        Individual { key: String },
        ChunkAttempt { members: Vec<AlbumChunkMemberRef> },
    }

    /// Scripted per-request spec verdict; unscripted requests resolve as albumable.
    enum AlbumSpecScript {
        Individual,
        Fail(&'static str),
    }

    /// Scripted [`AlbumSendRpc`] fake. Requests are keyed by their caption; chunk outcomes pop
    /// front-first, one per attempt (an empty queue means every slot succeeds with the next
    /// sequential message id, shared with individual sends so positional alignment is assertable).
    struct FakeAlbumRpc {
        events: Arc<Mutex<Vec<AlbumRpcEvent>>>,
        spec_scripts: HashMap<String, AlbumSpecScript>,
        chunk_outcomes: Mutex<VecDeque<Result<Vec<Option<i32>>, InvocationError>>>,
        next_registration_id: Mutex<i64>,
        next_msg_id: Mutex<i32>,
    }

    impl FakeAlbumRpc {
        fn new() -> Self {
            Self {
                events: Arc::default(),
                spec_scripts: HashMap::new(),
                chunk_outcomes: Mutex::new(VecDeque::new()),
                next_registration_id: Mutex::new(0),
                next_msg_id: Mutex::new(900),
            }
        }

        fn script_individual(mut self, key: &str) -> Self {
            self.spec_scripts
                .insert(key.to_owned(), AlbumSpecScript::Individual);
            self
        }

        fn script_spec_failure(mut self, key: &str, message: &'static str) -> Self {
            self.spec_scripts
                .insert(key.to_owned(), AlbumSpecScript::Fail(message));
            self
        }

        fn script_chunk_outcome(self, outcome: Result<Vec<Option<i32>>, InvocationError>) -> Self {
            self.chunk_outcomes.lock().unwrap().push_back(outcome);
            self
        }

        fn events(&self) -> Vec<AlbumRpcEvent> {
            self.events.lock().unwrap().clone()
        }

        fn chunk_attempts(&self) -> Vec<Vec<AlbumChunkMemberRef>> {
            self.events()
                .into_iter()
                .filter_map(|event| match event {
                    AlbumRpcEvent::ChunkAttempt { members } => Some(members),
                    _ => None,
                })
                .collect()
        }

        fn next_msg_id(&self) -> i32 {
            let mut next = self.next_msg_id.lock().unwrap();
            let id = *next;
            *next += 1;
            id
        }
    }

    impl AlbumSendRpc for FakeAlbumRpc {
        fn resolve_peer<'a>(
            &'a self,
            chat_id: i64,
        ) -> Pin<Box<dyn Future<Output = Result<PeerRef, TelegramDeliveryError>> + Send + 'a>>
        {
            Box::pin(async move {
                self.events.lock().unwrap().push(AlbumRpcEvent::ResolvePeer);
                Ok(peer_id_from_chat_id(chat_id).unwrap().to_ambient_ref())
            })
        }

        fn album_media_spec<'a>(
            &'a self,
            _peer: PeerRef,
            request: &'a TelegramSendRequest,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Option<AlbumMediaSpec>, TelegramDeliveryError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                let key = album_request_key(request);
                self.events
                    .lock()
                    .unwrap()
                    .push(AlbumRpcEvent::Spec { key: key.clone() });
                match self.spec_scripts.get(&key) {
                    Some(AlbumSpecScript::Individual) => Ok(None),
                    Some(AlbumSpecScript::Fail(message)) => {
                        Err(TelegramDeliveryError::failed(*message))
                    }
                    None => {
                        // A fresh registration id per CALL (not per key): if the loop ever
                        // re-registered a member, the attempts' references would visibly diverge.
                        let seq = {
                            let mut next = self.next_registration_id.lock().unwrap();
                            *next += 1;
                            *next
                        };
                        let spoiler =
                            matches!(request, TelegramSendRequest::Photo { spoiler: true, .. });
                        Ok(Some(AlbumMediaSpec {
                            caption: key,
                            entities: Vec::new(),
                            reply_to: Some(88),
                            media: tl::types::InputMediaPhoto {
                                spoiler,
                                live_photo: false,
                                id: tl::types::InputPhoto {
                                    id: seq,
                                    access_hash: seq * 1000 + 7,
                                    file_reference: vec![seq as u8],
                                }
                                .into(),
                                ttl_seconds: None,
                                video: None,
                            },
                        }))
                    }
                }
            })
        }

        fn send_individual<'a>(
            &'a self,
            request: TelegramSendRequest,
        ) -> Pin<
            Box<dyn Future<Output = Result<TelegramMessageRef, TelegramDeliveryError>> + Send + 'a>,
        > {
            Box::pin(async move {
                self.events.lock().unwrap().push(AlbumRpcEvent::Individual {
                    key: album_request_key(&request),
                });
                Ok(TelegramMessageRef {
                    chat: TelegramChatRef { chat_id: -100 },
                    msg_id: self.next_msg_id(),
                })
            })
        }

        fn send_album_chunk<'a>(
            &'a self,
            _peer: PeerRef,
            chunk: &'a [AlbumMediaSpec],
        ) -> Pin<Box<dyn Future<Output = Result<Vec<Option<i32>>, InvocationError>> + Send + 'a>>
        {
            Box::pin(async move {
                let members = chunk
                    .iter()
                    .map(|spec| {
                        let tl::enums::InputPhoto::Photo(photo) = &spec.media.id else {
                            panic!("chunk member without a registered photo reference");
                        };
                        AlbumChunkMemberRef {
                            key: spec.caption.clone(),
                            photo_id: photo.id,
                            access_hash: photo.access_hash,
                            file_reference: photo.file_reference.clone(),
                            spoiler: spec.media.spoiler,
                        }
                    })
                    .collect();
                self.events
                    .lock()
                    .unwrap()
                    .push(AlbumRpcEvent::ChunkAttempt { members });
                match self.chunk_outcomes.lock().unwrap().pop_front() {
                    Some(outcome) => outcome,
                    None => Ok(chunk.iter().map(|_| Some(self.next_msg_id())).collect()),
                }
            })
        }
    }

    fn album_request_key(request: &TelegramSendRequest) -> String {
        match request {
            TelegramSendRequest::Photo { caption, .. } => caption.clone().unwrap_or_default(),
            other => panic!("album seam tests build only photo requests, got: {other:?}"),
        }
    }

    fn keyed_album_request(key: &str, spoiler: bool) -> TelegramSendRequest {
        TelegramSendRequest::Photo {
            target: telegram_target(),
            reply_to: None,
            media: TelegramMediaInput::Source(MediaSource::Url(format!("https://x/{key}.png"))),
            caption: Some(key.to_owned()),
            entities: Vec::new(),
            spoiler,
        }
    }

    fn album_rpc_error(code: i32, name: &str, value: Option<u32>) -> InvocationError {
        InvocationError::Rpc(grammers_client::sender::RpcError {
            code,
            name: name.to_owned(),
            value,
            caused_by: None,
        })
    }

    #[tokio::test]
    async fn album_send_registers_every_member_before_any_visible_send() {
        let rpc = FakeAlbumRpc::new().script_individual("mid");
        let requests = vec![
            keyed_album_request("a", false),
            keyed_album_request("mid", false),
            keyed_album_request("b", false),
        ];

        let results = execute_album_send(&rpc, requests).await;

        assert_eq!(results.len(), 3);
        assert!(results.iter().all(Result::is_ok));
        let events = rpc.events();
        assert_eq!(events[0], AlbumRpcEvent::ResolvePeer);
        // Registration (upload + uploadMedia) is invisible; sends are not. EVERY member must
        // resolve before the FIRST visible send, or a mid-run registration failure/stall could
        // leave a half-delivered, misordered album on screen.
        let first_visible = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AlbumRpcEvent::Individual { .. } | AlbumRpcEvent::ChunkAttempt { .. }
                )
            })
            .expect("something visible was sent");
        let resolved_before_sending: Vec<&str> = events
            .iter()
            .take(first_visible)
            .filter_map(|event| match event {
                AlbumRpcEvent::Spec { key } => Some(key.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(resolved_before_sending, ["a", "mid", "b"]);
    }

    #[tokio::test]
    async fn album_send_executes_planned_segments_in_source_order_and_chunk_limit() {
        // 11 contiguous albumable members (positions 0-10) exercise the 10-item chunk limit; the
        // individual (position 11) must then hold its place ahead of the trailing albumable
        // member (position 12) — nothing may overtake it on screen.
        let rpc = FakeAlbumRpc::new().script_individual("ind");
        let mut requests: Vec<TelegramSendRequest> = (0..11)
            .map(|index| keyed_album_request(&format!("p{index:02}"), false))
            .collect();
        requests.push(keyed_album_request("ind", false));
        requests.push(keyed_album_request("tail", false));

        let results = execute_album_send(&rpc, requests).await;

        // The visible sends, in order: chunk p00..p09 (the album limit), chunk p10 (remainder),
        // the individual in place, then the trailing chunk.
        let visible: Vec<Vec<String>> = rpc
            .events()
            .into_iter()
            .filter_map(|event| match event {
                AlbumRpcEvent::ChunkAttempt { members } => {
                    Some(members.into_iter().map(|member| member.key).collect())
                }
                AlbumRpcEvent::Individual { key } => Some(vec![key]),
                _ => None,
            })
            .collect();
        let first_chunk: Vec<String> = (0..10).map(|index| format!("p{index:02}")).collect();
        assert_eq!(visible.len(), 4);
        assert_eq!(visible[0], first_chunk);
        assert_eq!(visible[1], ["p10"]);
        assert_eq!(visible[2], ["ind"]);
        assert_eq!(visible[3], ["tail"]);

        // Results are 1:1 with request positions: the fake mints message ids in visible-send
        // order, so a position-aligned result vec must carry strictly sequential ids.
        assert_eq!(results.len(), 13);
        for (position, result) in results.iter().enumerate() {
            assert_eq!(
                result.as_ref().unwrap().msg_id,
                900 + i32::try_from(position).unwrap(),
                "result at position {position} is misaligned"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn album_chunk_flood_wait_is_retried_with_the_mandated_sleep() {
        // A 90s FLOOD_WAIT sits above grammers' own ≤60s AutoSleep band, so THIS wrapper must
        // sleep the full mandated value and re-drive the chunk.
        let rpc = FakeAlbumRpc::new().script_chunk_outcome(Err(album_rpc_error(
            420,
            "FLOOD_WAIT",
            Some(90),
        )));
        let requests = vec![
            keyed_album_request("a", false),
            keyed_album_request("b", false),
        ];

        let started = tokio::time::Instant::now();
        let results = execute_album_send(&rpc, requests).await;

        assert!(results.iter().all(Result::is_ok));
        assert_eq!(rpc.chunk_attempts().len(), 2);
        // The full server-mandated wait must elapse between the attempts (virtual clock).
        assert!(started.elapsed() >= std::time::Duration::from_secs(90));
    }

    #[tokio::test(start_paused = true)]
    async fn album_flood_retry_rebuilds_from_registration_without_new_upload_media() {
        // The retry must reuse the pre-registered specs: no second `uploadMedia` per member
        // (which would orphan a registration) and a bit-identical registered reference on the
        // wire, spoiler flag included.
        let rpc = FakeAlbumRpc::new().script_chunk_outcome(Err(album_rpc_error(
            420,
            "FLOOD_WAIT",
            Some(90),
        )));
        let requests = vec![
            keyed_album_request("spoilered", true),
            keyed_album_request("plain", false),
        ];

        let results = execute_album_send(&rpc, requests).await;

        assert!(results.iter().all(Result::is_ok));
        let events = rpc.events();
        for key in ["spoilered", "plain"] {
            let spec_calls = events
                .iter()
                .filter(
                    |event| matches!(event, AlbumRpcEvent::Spec { key: k } if k.as_str() == key),
                )
                .count();
            assert_eq!(spec_calls, 1, "member {key} must register exactly once");
        }
        let attempts = rpc.chunk_attempts();
        assert_eq!(attempts.len(), 2);
        // Every registered field the wire depends on — photo id, access_hash, file_reference,
        // spoiler — is identical across the attempts.
        assert_eq!(attempts[0], attempts[1]);
        assert!(
            attempts[0][0].spoiler,
            "the spoiler flag rides the registered media"
        );
        assert!(!attempts[0][1].spoiler);
    }

    #[tokio::test(start_paused = true)]
    async fn album_chunk_timeout_is_not_retried_and_maps_positions_to_delivery_unknown() {
        use crate::domain::PipelineDiagnosticKind;

        // -503 Timeout is post-hand-off ambiguous: the album may already exist, so re-driving it
        // (fresh random_ids) would duplicate. Exactly one attempt; every chunk position reports
        // DeliveryUnknown, never DeliveryFailed.
        let rpc =
            FakeAlbumRpc::new().script_chunk_outcome(Err(album_rpc_error(-503, "Timeout", None)));
        let requests = vec![
            keyed_album_request("a", false),
            keyed_album_request("b", false),
        ];

        let results = execute_album_send(&rpc, requests).await;

        assert_eq!(
            rpc.chunk_attempts().len(),
            1,
            "the timeout family must not be re-driven"
        );
        assert_eq!(results.len(), 2);
        for result in &results {
            assert_eq!(
                result.as_ref().unwrap_err().kind,
                PipelineDiagnosticKind::DeliveryUnknown
            );
        }

        // Contrast: INTERDC_CALL_ERROR is a pre-creation server error — the one server-retryable
        // case — so it IS re-driven and the chunk succeeds on the second attempt.
        let rpc = FakeAlbumRpc::new().script_chunk_outcome(Err(album_rpc_error(
            500,
            "INTERDC_CALL_ERROR",
            Some(4),
        )));
        let requests = vec![keyed_album_request("a", false)];

        let results = execute_album_send(&rpc, requests).await;

        assert!(results[0].is_ok());
        assert_eq!(rpc.chunk_attempts().len(), 2);
    }

    #[tokio::test]
    async fn album_partial_rejection_and_failed_member_map_per_position() {
        // One member fails at registration ("boom"); it emits nothing visible, so it must NOT
        // split the run around it — the remaining three still ride ONE chunk. Telegram then
        // rejects that chunk's middle slot (a `None` id).
        let rpc = FakeAlbumRpc::new()
            .script_spec_failure("bad", "boom")
            .script_chunk_outcome(Ok(vec![Some(900), None, Some(901)]));
        let requests = vec![
            keyed_album_request("a", false),
            keyed_album_request("bad", false),
            keyed_album_request("b", false),
            keyed_album_request("c", false),
        ];

        let results = execute_album_send(&rpc, requests).await;

        let attempts = rpc.chunk_attempts();
        assert_eq!(attempts.len(), 1, "a failed member must not split the run");
        let chunk_keys: Vec<&str> = attempts[0]
            .iter()
            .map(|member| member.key.as_str())
            .collect();
        assert_eq!(chunk_keys, ["a", "b", "c"]);

        // Per-position mapping: chunk slots land back on their request positions, the failed
        // member keeps its own registration error, and the rejected slot gets its own diagnostic.
        assert_eq!(results.len(), 4);
        assert_eq!(results[0].as_ref().unwrap().msg_id, 900);
        assert!(results[1].as_ref().unwrap_err().message.contains("boom"));
        assert!(
            results[2]
                .as_ref()
                .unwrap_err()
                .message
                .contains("rejected an album item")
        );
        assert_eq!(results[3].as_ref().unwrap().msg_id, 901);
    }

    #[test]
    fn lone_sticker_routes_to_the_forum_topic_not_general() {
        // The reply id a Sticker send feeds its InputMessage is the shared topic-resolved value, so a
        // lone sticker threads into its archive topic (the target's forum-topic id) — it must not fall
        // through to the forum's General as it did when the sticker branch only used `reply.msg_id`.
        let sticker = |reply_to| TelegramSendRequest::Sticker {
            target: telegram_target(), // topic_id = Some(88)
            reply_to,
            media: TelegramMediaInput::Source(MediaSource::Url(
                "https://example.com/s.webp".to_owned(),
            )),
            header_button: Some("Alice:".to_owned()),
        };

        let unreplied = sticker(None);
        assert_eq!(
            super::reply_to_message_id(
                super::telegram_send_target(&unreplied),
                super::telegram_reply_to(&unreplied),
            ),
            Some(88)
        );

        // A real reply still wins over the topic.
        let replied = sticker(Some(TelegramMessageRef {
            chat: TelegramChatRef { chat_id: -100 },
            msg_id: 41,
        }));
        assert_eq!(
            super::reply_to_message_id(
                super::telegram_send_target(&replied),
                super::telegram_reply_to(&replied),
            ),
            Some(41)
        );
    }

    #[tokio::test]
    async fn action_sender_returns_telegram_receipt() {
        let client = FakeTelegramClient::default();
        let sender = TelegramActionSender::new(client.clone());
        let item = RenderItem::primary(TelegramRenderMessage {
            reply_to: None,
            target: TelegramRenderTarget::Text,
            content: "hello".to_owned(),
            entities: Vec::new(),
        });

        let receipt = sender.send(&telegram_target(), &item).await.unwrap();

        assert_eq!(receipt.chat.chat_id, -100);
        assert_eq!(receipt.msg_id, 900);
        assert_eq!(client.requests().len(), 1);
    }

    #[tokio::test]
    async fn action_sender_send_album_builds_one_photo_request_per_member() {
        let client = FakeTelegramClient::default();
        let sender = TelegramActionSender::new(client.clone());
        let photo = |url: &str, caption: Option<&str>| {
            RenderItem::primary(TelegramRenderMessage {
                reply_to: None,
                target: TelegramRenderTarget::Photo {
                    media: TelegramMediaInput::Source(MediaSource::Url(url.to_owned())),
                    caption: caption.map(str::to_owned),
                    spoiler: false,
                },
                content: caption.unwrap_or_default().to_owned(),
                entities: Vec::new(),
            })
        };
        let first = photo("https://example.com/a.png", Some("cap"));
        let second = photo("https://example.com/b.png", None);
        let items = [&first, &second];

        let results = sender.send_album(&telegram_target(), &items).await;

        // Both members deliver, and each is forwarded as its own photo send request in order
        // (the fake client has no real album batching; the routing is what we assert here).
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(Result::is_ok));
        let requests = client.requests();
        assert_eq!(requests.len(), 2);
        assert!(matches!(
            &requests[0],
            TelegramSendRequest::Photo { caption: Some(caption), .. } if caption == "cap"
        ));
        assert!(matches!(
            &requests[1],
            TelegramSendRequest::Photo { caption: None, .. }
        ));
    }

    #[test]
    fn builds_control_reply_request_and_caches_typed_callbacks() {
        let cache = TelegramControlCallbackCache::default();
        let builder = TelegramControlSendRequestBuilder::new(cache.clone());
        let response = TelegramControlResponse::html(
            control_target(),
            TelegramControlResponseMode::Reply,
            "Link:",
        )
        .with_buttons(vec![vec![TelegramControlButton {
            text: "Cancel".to_owned(),
            callback: TelegramControlCallback::Cancel,
        }]]);

        let request = builder.build(&response);

        let TelegramControlSendRequest::Reply {
            target,
            html,
            buttons,
        } = request
        else {
            unreachable!();
        };
        assert_eq!(target, control_target());
        assert_eq!(html, "Link:");
        assert_eq!(buttons[0][0].text, "Cancel");
        assert_eq!(
            cache.take(&buttons[0][0].data),
            Some(TelegramControlCallback::Cancel)
        );
    }

    #[test]
    fn builds_control_edit_request_without_buttons() {
        let builder =
            TelegramControlSendRequestBuilder::new(TelegramControlCallbackCache::default());
        let response = TelegramControlResponse::html(
            control_target(),
            TelegramControlResponseMode::Edit,
            "<del>Cancelled by the user</del>",
        );

        let request = builder.build(&response);

        assert_eq!(
            request,
            TelegramControlSendRequest::Edit {
                target: control_target(),
                html: "<del>Cancelled by the user</del>".to_owned(),
                buttons: Vec::new(),
            }
        );
    }

    #[tokio::test]
    async fn control_action_sender_sends_control_request() {
        let cache = TelegramControlCallbackCache::default();
        let client = FakeTelegramControlClient::default();
        let sender = TelegramControlActionSender::new(client.clone(), cache.clone());
        let response = TelegramControlResponse::html(
            control_target(),
            TelegramControlResponseMode::Reply,
            "Archive:",
        )
        .with_buttons(vec![vec![TelegramControlButton {
            text: "Cancel".to_owned(),
            callback: TelegramControlCallback::Cancel,
        }]]);

        sender.send_response(&response).await.unwrap();

        let requests = client.requests();
        assert_eq!(requests.len(), 1);
        let TelegramControlSendRequest::Reply { buttons, .. } = &requests[0] else {
            unreachable!();
        };
        assert_eq!(
            cache.take(&buttons[0][0].data),
            Some(TelegramControlCallback::Cancel)
        );
    }

    #[tokio::test]
    async fn remote_pipeline_sends_through_telegram_action_sender() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&remote_chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        let client = FakeTelegramClient::default();
        let sender = TelegramActionSender::new(client.clone());
        let pipeline = RemoteToTelegramPipeline::new(
            store.clone(),
            TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: None,
            },
            FakeArchiveTopicCreator,
            sender,
        );

        let outcome = pipeline
            .process(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_text_message("m1", "hello"),
            ))
            .await
            .unwrap();

        let RemoteToTelegramPipelineOutcome::Delivered(delivered) = outcome else {
            unreachable!();
        };
        assert!(delivered.effects.diagnostics.is_empty());
        assert_eq!(client.requests().len(), 1);
        let TelegramSendRequest::Text { target, text, .. } = &client.requests()[0] else {
            unreachable!();
        };
        assert_eq!(target.chat_id, -100);
        assert_eq!(text, "Alice:\nhello");
        let mapping = store
            .message_mapping_by_remote_part(
                remote_chat_id,
                "m1",
                &crate::domain::RemotePartId::primary(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mapping.tg_chat_id, -100);
        assert_eq!(mapping.tg_msg_id, 900);
    }
}
