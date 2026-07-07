use std::future::Future;
use std::pin::Pin;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use serde_json::Map;

use crate::adapters::onebot::endpoint::{
    EndpointCallError, EndpointClientError, OneBotEndpointClient, OneBotOutboundWireBudget,
    onebot_base64_wire_len,
};
use crate::adapters::onebot::protocol::{
    FileSegment, ImageSegment, JsonSegment, LocationSegment, MessageSegment, RecordSegment,
    SendMessageType, SendMsg, SendMsgResponse, TextSegment, VideoSegment,
};
use crate::delivery::{OneBotDeliveryError, OneBotSender};
use crate::domain::{
    CardPart, ContactPart, ImType, LocationPart, MediaKind, MediaPart, MediaSource, MessagePart,
    OneBotMessageType, OneBotRenderMessage, RemoteDeliveryTarget, RemoteResolvedMessageRef,
    RenderItem, StickerPart, TextPart,
};

#[derive(Debug, Clone, Copy, Default)]
pub struct OneBotSendActionBuilder {
    budget: OneBotOutboundWireBudget,
}

impl OneBotSendActionBuilder {
    pub fn with_outbound_wire_budget(mut self, budget: OneBotOutboundWireBudget) -> Self {
        self.budget = budget;
        self
    }

    pub fn build(
        &self,
        target: &RemoteDeliveryTarget,
        item: &RenderItem<OneBotRenderMessage>,
    ) -> Result<SendMsg, OneBotSendBuildError> {
        // Cumulative pre-encode budget: reject a too-large multi-segment message
        // BEFORE allocating any base64 string, so many individually-legal media can't first
        // accumulate into a huge action. The post-serialize check in `OneBotEndpointClient::call`
        // remains the authoritative bound.
        let estimated = estimated_inline_wire_bytes(&item.target.parts);
        let max_frame = self.budget.max_wire_frame_bytes();
        if estimated > max_frame {
            return Err(OneBotSendBuildError::WireFrameTooLarge {
                estimated,
                max: max_frame,
            });
        }

        let mut message = Vec::new();
        if let Some(reply) = &item.target.reply_to {
            message.push(MessageSegment::reply(reply.msg_id.clone()));
        }

        for part in &item.target.parts {
            message.extend(part_to_segments(target, part, self.budget)?);
        }

        if message.is_empty() && !item.target.content.is_empty() {
            message.push(text_segment(item.target.content.clone()));
        }

        Ok(SendMsg {
            message_type: Some(send_message_type(item.target.message_type)),
            user_id: (item.target.message_type == OneBotMessageType::Private)
                .then(|| target.remote_id.clone()),
            group_id: (item.target.message_type == OneBotMessageType::Group)
                .then(|| target.remote_id.clone()),
            message,
            auto_escape: false,
        })
    }
}

/// Whether a single piece of inline media fits the outbound raw cap derived from the
/// configured wire frame (base64 of this many bytes plus JSON slack still fits). Cheap early
/// guard so we don't build a huge base64 string first; the authoritative total-frame check
/// runs after serialization in `OneBotEndpointClient::call`.
fn inline_media_within_wire_budget(raw_len: usize, budget: OneBotOutboundWireBudget) -> bool {
    budget.allows_inline_raw(raw_len)
}

/// Small fixed approximation of per-segment JSON wrapper overhead (object keys, type tag, quotes,
/// commas), added per segment by the inline-base64 precheck. An approximation, NOT a conservative
/// upper bound — the authoritative bound is the post-serialize `wire_frame_within_budget` check.
const ONEBOT_SEGMENT_WIRE_OVERHEAD: usize = 64;

/// An **inline-base64 cumulative precheck** — NOT a full conservative wire estimate. It sums the
/// dominant amplification term (each inline media/sticker's base64 length + `base64://` prefix) plus
/// raw text and a small fixed per-segment overhead, so the builder can reject a too-large *multi-
/// segment* message before doing the expensive per-segment base64 encoding. It does
/// NOT account for caption/filename/sticker-summary segments, the reply segment, fallback content,
/// or JSON string-escaping expansion — those are covered by the authoritative post-serialize
/// `wire_frame_within_budget` check in `OneBotEndpointClient::call`, which remains the real bound.
/// Saturating, so absurd sizes can't wrap.
fn estimated_inline_wire_bytes(parts: &[MessagePart]) -> usize {
    parts
        .iter()
        .map(estimated_part_wire_bytes)
        .fold(0usize, usize::saturating_add)
}

fn estimated_part_wire_bytes(part: &MessagePart) -> usize {
    let payload = match part {
        MessagePart::Media(media) => inline_source_wire_len(&media.source),
        MessagePart::Sticker(sticker) => inline_source_wire_len(&sticker.source),
        MessagePart::Text(text) => text.text.len(),
        _ => 0,
    };
    payload.saturating_add(ONEBOT_SEGMENT_WIRE_OVERHEAD)
}

fn inline_source_wire_len(source: &MediaSource) -> usize {
    match source {
        MediaSource::Bytes { bytes } => {
            onebot_base64_wire_len(bytes.len()).saturating_add("base64://".len())
        }
        _ => 0,
    }
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum OneBotSendBuildError {
    #[error("OneBot media source is not sendable: {0}")]
    UnsupportedMediaSource(&'static str),

    #[error(
        "OneBot inline media is too large: {size} raw bytes exceeds the {max}-byte inline raw cap (derived from the outbound wire frame)"
    )]
    MediaTooLargeForInlineBase64 { size: usize, max: usize },

    #[error(
        "OneBot message is too large: estimated wire size {estimated} bytes exceeds the {max}-byte frame budget"
    )]
    WireFrameTooLarge { estimated: usize, max: usize },
}

#[derive(Clone)]
pub struct OneBotActionSender<C> {
    client: C,
    builder: OneBotSendActionBuilder,
}

impl<C> OneBotActionSender<C> {
    pub fn new(client: C) -> Self {
        Self {
            client,
            builder: OneBotSendActionBuilder::default(),
        }
    }

    pub fn with_outbound_wire_budget(mut self, budget: OneBotOutboundWireBudget) -> Self {
        self.builder = self.builder.with_outbound_wire_budget(budget);
        self
    }

    pub fn client(&self) -> &C {
        &self.client
    }

    #[cfg(test)]
    pub(crate) fn outbound_wire_budget(&self) -> OneBotOutboundWireBudget {
        self.builder.budget
    }
}

impl<C> OneBotSender for OneBotActionSender<C>
where
    C: OneBotSendMsgClient + Clone + Send + Sync,
{
    fn send<'a>(
        &'a self,
        target: &'a RemoteDeliveryTarget,
        item: &'a RenderItem<OneBotRenderMessage>,
    ) -> Pin<
        Box<dyn Future<Output = Result<RemoteResolvedMessageRef, OneBotDeliveryError>> + Send + 'a>,
    > {
        Box::pin(async move {
            // The per-endpoint resident-byte budget is reserved by the PIPELINE before download and
            // held across enrich → render → deliver, so the raw download bytes are bounded per
            // endpoint across lanes. The sender does NOT acquire a byte permit here — re-acquiring
            // the same pool while the pipeline holds the reservation across this very call would
            // double-count and self-deadlock. The independent in-flight call-count cap still lives in
            // `OneBotEndpointClient::call`.
            let action = self
                .builder
                .build(target, item)
                .map_err(|error| OneBotDeliveryError::failed(error.to_string()))?;
            let response =
                self.client
                    .send_msg(action)
                    .await
                    .map_err(|error| match error.phase {
                        // The action definitely did not reach the remote (rejected before the wire, or
                        // explicitly refused): safe to report as failed (a resend is harmless).
                        OneBotSendFailurePhase::Definite => {
                            OneBotDeliveryError::failed(error.message)
                        }
                        // The frame may already be on the socket (timeout / disconnect after hand-off):
                        // report Unknown so the user is warned NOT to blindly resend (§6.4, H3).
                        OneBotSendFailurePhase::Unknown => {
                            OneBotDeliveryError::unknown(error.message)
                        }
                    })?;

            Ok(RemoteResolvedMessageRef {
                remote_chat_id: target.remote_chat_id,
                msg_id: response.message_id,
            })
        })
    }
}

/// Whether an outbound OneBot send failed *before* its wire frame could reach the socket (so the
/// action was definitely not performed and a resend is safe) or *after* the frame may already have
/// been written (so delivery is unconfirmed and a blind resend risks a duplicate side effect).
/// Mirrors the failure contract in docs/actor-runtime.md §6.4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OneBotSendFailurePhase {
    /// Frame never left this process (serialize / mailbox-send failure, writer rejection, or
    /// still-buffered at teardown) or the remote explicitly rejected the action — definitely not
    /// delivered.
    Definite,
    /// Frame was handed to the writer and may already be on the socket (caller timeout, or
    /// disconnect while awaiting the reply) — delivery unconfirmed.
    Unknown,
}

/// A failed outbound OneBot send, carrying the failure message plus its *phase* so the caller can
/// classify it as `DeliveryFailed` (definite) vs `DeliveryUnknown` (unconfirmed) instead of
/// collapsing every failure into "failed" — which would mislabel an in-flight frame as
/// definitely-not-sent and invite a duplicate-delivering resend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OneBotSendError {
    pub phase: OneBotSendFailurePhase,
    pub message: String,
}

impl OneBotSendError {
    pub fn definite(message: impl Into<String>) -> Self {
        Self {
            phase: OneBotSendFailurePhase::Definite,
            message: message.into(),
        }
    }

    pub fn unknown(message: impl Into<String>) -> Self {
        Self {
            phase: OneBotSendFailurePhase::Unknown,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for OneBotSendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<EndpointClientError> for OneBotSendError {
    fn from(error: EndpointClientError) -> Self {
        let message = error.to_string();
        let phase = match &error {
            // Pre-wire failures (serialize/build, frame never accepted by the writer, or rejected by
            // the wire-frame budget before hand-off) and explicit remote rejections: the action was
            // definitely not performed.
            EndpointClientError::Serialize(_)
            | EndpointClientError::Send(_)
            | EndpointClientError::WireTooLarge { .. }
            | EndpointClientError::Call(EndpointCallError::Api(_)) => {
                OneBotSendFailurePhase::Definite
            }
            // A closed channel is definite only when the frame was never handed off (writer
            // full/dead, or drained while still buffered at teardown); once queued it is unconfirmed.
            EndpointClientError::Call(EndpointCallError::Closed(closed)) => {
                if closed.frame_handed_off {
                    OneBotSendFailurePhase::Unknown
                } else {
                    OneBotSendFailurePhase::Definite
                }
            }
            // Frame was registered (hence handed to the writer) but no reply arrived in time, or the
            // reply channel dropped after registration: delivery is unconfirmed.
            EndpointClientError::Call(EndpointCallError::Timeout)
            | EndpointClientError::Call(EndpointCallError::ResponseChannelClosed) => {
                OneBotSendFailurePhase::Unknown
            }
        };
        Self { phase, message }
    }
}

pub trait OneBotSendMsgClient: Send + Sync {
    fn send_msg<'a>(
        &'a self,
        action: SendMsg,
    ) -> Pin<Box<dyn Future<Output = Result<SendMsgResponse, OneBotSendError>> + Send + 'a>>;
}

impl OneBotSendMsgClient for OneBotEndpointClient {
    fn send_msg<'a>(
        &'a self,
        action: SendMsg,
    ) -> Pin<Box<dyn Future<Output = Result<SendMsgResponse, OneBotSendError>> + Send + 'a>> {
        Box::pin(async move { self.call(action).await.map_err(OneBotSendError::from) })
    }
}

fn part_to_segments(
    target: &RemoteDeliveryTarget,
    part: &MessagePart,
    budget: OneBotOutboundWireBudget,
) -> Result<Vec<MessageSegment>, OneBotSendBuildError> {
    match part {
        MessagePart::Text(text) => Ok(vec![text_segment(text.text.clone())]),
        MessagePart::Media(media) => media_to_segments(media, budget),
        MessagePart::Sticker(sticker) => {
            sticker_to_segment(sticker, budget).map(|segment| vec![segment])
        }
        MessagePart::Location(location) => Ok(vec![location_segment(target, location)]),
        MessagePart::Card(card) => Ok(vec![text_segment(card_fallback(card))]),
        MessagePart::Contact(contact) => Ok(vec![text_segment(contact_fallback(contact))]),
        MessagePart::Forward(forward) => Ok(vec![text_segment(
            forward
                .title
                .clone()
                .unwrap_or_else(|| "[转发消息]".to_owned()),
        )]),
        MessagePart::Poll(poll) => Ok(vec![text_segment(TextPart::concat_plain(&poll.question))]),
        MessagePart::Unsupported(unsupported) => Ok(vec![text_segment(TextPart::concat_plain(
            &unsupported.fallback,
        ))]),
    }
}

fn media_to_segment(
    media: &MediaPart,
    budget: OneBotOutboundWireBudget,
) -> Result<MessageSegment, OneBotSendBuildError> {
    let file = sendable_file(&media.source, budget)?;
    Ok(match media.kind {
        // An animation is an image segment on the remote platforms — QQ/WeChat clients play GIF
        // image segments natively, so no special casing beyond the image path.
        MediaKind::Image | MediaKind::Animation => MessageSegment::Image(ImageSegment {
            file,
            name: media.filename.clone(),
            url: None,
            summary: None,
            emoji_id: None,
            extra: Map::new(),
        }),
        MediaKind::Video => MessageSegment::Video(VideoSegment {
            file,
            name: onebot_media_filename(media),
            url: None,
            extra: Map::new(),
        }),
        MediaKind::Voice | MediaKind::Audio => MessageSegment::Record(RecordSegment {
            file,
            name: onebot_media_filename(media),
            url: None,
            extra: Map::new(),
        }),
        MediaKind::File => MessageSegment::File(FileSegment {
            file,
            name: onebot_media_filename(media),
            url: None,
            extra: Map::new(),
        }),
    })
}

fn media_to_segments(
    media: &MediaPart,
    budget: OneBotOutboundWireBudget,
) -> Result<Vec<MessageSegment>, OneBotSendBuildError> {
    // Deliberately DROP the media caption on the tg->remote path. Some remotes (notably WeChat)
    // cannot render image+text in one message and split our `[image, text]` segment list into TWO
    // separate platform messages — but OneBot `send_msg` returns only ONE message id, so that
    // second (caption) message would be untrackable: we'd have no mapping for it and could not
    // follow up with reply/recall/dedup. Sending the media alone keeps a 1:1 message<->id relation
    // so delivery stays fully trackable. (The caption is still kept in the render `content`
    // preview, which is never emitted for media because the image segment is always present.)
    Ok(vec![media_to_segment(media, budget)?])
}

fn sticker_to_segment(
    sticker: &StickerPart,
    budget: OneBotOutboundWireBudget,
) -> Result<MessageSegment, OneBotSendBuildError> {
    Ok(MessageSegment::Image(ImageSegment {
        file: sendable_file(&sticker.source, budget)?,
        name: None,
        url: None,
        summary: sticker.alt.clone(),
        emoji_id: sticker.platform_id.clone(),
        extra: Map::new(),
    }))
}

fn sendable_file(
    source: &MediaSource,
    budget: OneBotOutboundWireBudget,
) -> Result<String, OneBotSendBuildError> {
    match source {
        MediaSource::Bytes { bytes } => {
            // Bound the outbound base64/JSON expansion: reject before encoding rather than triple
            // an unbounded file in memory on the OneBot wire path.
            if !inline_media_within_wire_budget(bytes.len(), budget) {
                return Err(OneBotSendBuildError::MediaTooLargeForInlineBase64 {
                    size: bytes.len(),
                    max: budget.max_inline_raw_bytes(),
                });
            }
            Ok(format!("base64://{}", BASE64_STANDARD.encode(bytes)))
        }
        MediaSource::Url(_) => Err(OneBotSendBuildError::UnsupportedMediaSource("url")),
        MediaSource::PlatformFile { .. } => Err(OneBotSendBuildError::UnsupportedMediaSource(
            "platform file",
        )),
    }
}

fn onebot_media_filename(media: &MediaPart) -> Option<String> {
    if media.kind == MediaKind::Voice {
        // Telegram voice notes are OGG/Opus and usually carry NO filename (a bare
        // `DocumentAttributeAudio { voice: true }`). NapCat must transcode every PTT to SILK, and it
        // probes the container by the temp file's extension — given no name it writes an
        // extension-less file and the silk conversion fails. So always supply a real `.ogg` name
        // (and normalize the `.oga` Telegram sometimes uses), mirroring the legacy bridge.
        let filename = media
            .filename
            .clone()
            .unwrap_or_else(|| "voice.ogg".to_owned());
        return Some(fix_extension(filename, "oga", "ogg"));
    }
    media.filename.clone()
}

fn fix_extension(filename: String, from: &str, to: &str) -> String {
    let suffix = format!(".{from}");
    if filename.to_ascii_lowercase().ends_with(&suffix) {
        let stem_len = filename.len() - suffix.len();
        format!("{}.{}", &filename[..stem_len], to)
    } else {
        filename
    }
}

fn location_segment(target: &RemoteDeliveryTarget, location: &LocationPart) -> MessageSegment {
    if target.endpoint.im_type == ImType::Qq {
        return qq_location_json_segment(location);
    }

    MessageSegment::Location(LocationSegment {
        lat: location.latitude,
        lon: location.longitude,
        title: location.title.clone(),
        content: location.address.clone(),
        extra: Map::new(),
    })
}

fn qq_location_json_segment(location: &LocationPart) -> MessageSegment {
    let title = location
        .title
        .clone()
        .unwrap_or_else(|| "Location".to_owned());
    let address = location.address.clone().unwrap_or_else(|| {
        format!(
            "Latitude: {:.5} Longitude: {:.5}",
            location.latitude, location.longitude
        )
    });

    let data = serde_json::json!({
        "app": "com.tencent.map",
        "desc": "地图",
        "view": "LocationShare",
        "ver": "0.0.0.1",
        "prompt": format!("[位置]{title}"),
        "from": 1,
        "meta": {
            "Location.Search": {
                "id": "12250896297164027526",
                "name": title,
                "address": address,
                "lat": format!("{:.5}", location.latitude),
                "lng": format!("{:.5}", location.longitude),
                "from": "plusPanel",
            },
        },
        "config": {
            "forward": 1,
            "autosize": 1,
            "type": "card",
        },
    });

    MessageSegment::Json(JsonSegment {
        data: serde_json::Value::String(data.to_string()),
    })
}

fn text_segment(text: String) -> MessageSegment {
    MessageSegment::Text(TextSegment {
        text,
        extra: Map::new(),
    })
}

fn send_message_type(message_type: OneBotMessageType) -> SendMessageType {
    match message_type {
        OneBotMessageType::Private => SendMessageType::Private,
        OneBotMessageType::Group => SendMessageType::Group,
    }
}

fn card_fallback(card: &CardPart) -> String {
    match (&card.url, &card.description) {
        (Some(url), Some(description)) => format!("{}\n{}\n{}", card.title, description, url),
        (Some(url), None) => format!("{}\n{}", card.title, url),
        (None, Some(description)) => format!("{}\n{}", card.title, description),
        (None, None) => card.title.clone(),
    }
}

fn contact_fallback(contact: &ContactPart) -> String {
    if contact.phones.is_empty() {
        contact.display_name.clone()
    } else {
        format!("{}\n{}", contact.display_name, contact.phones.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    use super::{
        OneBotActionSender, OneBotSendActionBuilder, OneBotSendBuildError, OneBotSendError,
        OneBotSendFailurePhase, OneBotSendMsgClient,
    };
    use crate::adapters::onebot::endpoint::{
        ONEBOT_MAX_INLINE_RAW_BYTES, OneBotOutboundWireBudget, onebot_base64_wire_len,
    };
    use crate::adapters::onebot::protocol::{MessageSegment, SendMsg, SendMsgResponse};
    use crate::delivery::OneBotSender;
    use crate::domain::{
        Endpoint, ImType, LocationPart, MediaKind, MediaPart, MediaSource, MessagePart,
        OneBotMessageType, OneBotRenderMessage, PipelineDiagnosticKind, RemoteChatId,
        RemoteDeliveryTarget, RemoteResolvedMessageRef, RenderItem, StickerPart, TextPart,
    };

    fn target() -> RemoteDeliveryTarget {
        RemoteDeliveryTarget::new(
            Endpoint::new(ImType::Qq, "10001"),
            RemoteChatId(9),
            crate::domain::PeerType::Group,
            "42",
        )
    }

    fn wechat_target() -> RemoteDeliveryTarget {
        RemoteDeliveryTarget::new(
            Endpoint::new(ImType::WeChat, "wx-bot"),
            RemoteChatId(9),
            crate::domain::PeerType::Group,
            "room-42",
        )
    }

    fn item(parts: Vec<MessagePart>) -> RenderItem<OneBotRenderMessage> {
        RenderItem::primary(OneBotRenderMessage {
            message_type: OneBotMessageType::Group,
            reply_to: Some(RemoteResolvedMessageRef {
                remote_chat_id: RemoteChatId(9),
                msg_id: "old".to_owned(),
            }),
            parts,
            content: "preview".to_owned(),
        })
    }

    #[test]
    fn builds_send_msg_with_reply_and_text() {
        let action = OneBotSendActionBuilder::default()
            .build(&target(), &item(vec![MessagePart::text("hello")]))
            .unwrap();

        assert_eq!(action.group_id.as_deref(), Some("42"));
        assert_eq!(action.user_id, None);
        assert_eq!(action.message[0], MessageSegment::reply("old"));
        assert_eq!(action.message[1], MessageSegment::text("hello"));
    }

    #[test]
    fn maps_animation_to_an_image_segment() {
        // QQ/WeChat play GIF image segments natively — an Animation part goes out as a plain
        // image segment, filename preserved.
        let action = OneBotSendActionBuilder::default()
            .build(
                &target(),
                &item(vec![MessagePart::Media(MediaPart {
                    kind: MediaKind::Animation,
                    source: MediaSource::Bytes {
                        bytes: b"GIF89a fake animated".to_vec(),
                    },
                    filename: Some("image.gif".to_owned()),
                    mime: Some("image/gif".to_owned()),
                    caption: Vec::new(),
                    size: None,
                    duration_ms: None,
                    dimensions: None,
                })]),
            )
            .unwrap();
        let MessageSegment::Image(image) = &action.message[1] else {
            panic!("expected an image segment, got {:?}", action.message[1]);
        };
        assert_eq!(image.name.as_deref(), Some("image.gif"));
    }

    #[test]
    fn maps_media_and_sticker_to_segments() {
        let action = OneBotSendActionBuilder::default()
            .build(
                &target(),
                &item(vec![
                    MessagePart::Media(MediaPart {
                        kind: MediaKind::Image,
                        source: MediaSource::Bytes {
                            bytes: b"hello".to_vec(),
                        },
                        filename: Some("a.jpg".to_owned()),
                        mime: None,
                        caption: Vec::new(),
                        size: None,
                        duration_ms: None,
                        dimensions: None,
                    }),
                    MessagePart::Sticker(StickerPart {
                        source: MediaSource::Bytes {
                            bytes: b"sticker".to_vec(),
                        },
                        alt: Some("[ok]".to_owned()),
                        mime: None,
                        platform_id: Some("emoji-1".to_owned()),
                        size: None,
                    }),
                ]),
            )
            .unwrap();

        let MessageSegment::Image(image) = &action.message[1] else {
            unreachable!();
        };
        assert_eq!(image.file, "base64://aGVsbG8=");
        let MessageSegment::Image(sticker) = &action.message[2] else {
            unreachable!();
        };
        assert_eq!(sticker.file, "base64://c3RpY2tlcg==");
        assert_eq!(sticker.summary.as_deref(), Some("[ok]"));
    }

    #[test]
    fn drops_media_caption_to_keep_remote_send_trackable() {
        let action = OneBotSendActionBuilder::default()
            .build(
                &target(),
                &item(vec![MessagePart::Media(MediaPart {
                    kind: MediaKind::Image,
                    source: MediaSource::Bytes {
                        bytes: b"hello".to_vec(),
                    },
                    filename: Some("a.jpg".to_owned()),
                    mime: None,
                    caption: vec![TextPart::plain("caption")],
                    size: None,
                    duration_ms: None,
                    dimensions: None,
                })]),
            )
            .unwrap();

        let MessageSegment::Image(image) = &action.message[1] else {
            unreachable!();
        };
        assert_eq!(image.file, "base64://aGVsbG8=");
        // item() sets a reply, so message = [reply, image]; the caption is intentionally dropped
        // (WeChat would split it into a second, untrackable message — OneBot returns one msg id).
        assert_eq!(action.message.len(), 2);
        assert!(
            !action
                .message
                .iter()
                .any(|segment| *segment == MessageSegment::text("caption")),
            "the media caption must not be sent as its own segment"
        );
    }

    #[test]
    fn fixes_telegram_voice_oga_filename_for_onebot_record() {
        let action = OneBotSendActionBuilder::default()
            .build(
                &target(),
                &item(vec![MessagePart::Media(MediaPart {
                    kind: MediaKind::Voice,
                    source: MediaSource::Bytes {
                        bytes: b"voice".to_vec(),
                    },
                    filename: Some("voice.oga".to_owned()),
                    mime: Some("audio/ogg".to_owned()),
                    caption: Vec::new(),
                    size: None,
                    duration_ms: Some(1200),
                    dimensions: None,
                })]),
            )
            .unwrap();

        let MessageSegment::Record(record) = &action.message[1] else {
            unreachable!();
        };
        assert_eq!(record.file, "base64://dm9pY2U=");
        assert_eq!(record.name.as_deref(), Some("voice.ogg"));
    }

    #[test]
    fn names_unnamed_telegram_voice_so_napcat_can_silk_encode_it() {
        // A Telegram voice note has no filename; without a `.ogg` name NapCat writes an
        // extension-less temp file and the silk conversion fails.
        let action = OneBotSendActionBuilder::default()
            .build(
                &target(),
                &item(vec![MessagePart::Media(MediaPart {
                    kind: MediaKind::Voice,
                    source: MediaSource::Bytes {
                        bytes: b"voice".to_vec(),
                    },
                    filename: None,
                    mime: Some("audio/ogg".to_owned()),
                    caption: Vec::new(),
                    size: None,
                    duration_ms: Some(1200),
                    dimensions: None,
                })]),
            )
            .unwrap();

        let MessageSegment::Record(record) = &action.message[1] else {
            unreachable!();
        };
        assert_eq!(record.name.as_deref(), Some("voice.ogg"));
    }

    #[test]
    fn renders_qq_location_as_location_share_json() {
        let action = OneBotSendActionBuilder::default()
            .build(
                &target(),
                &item(vec![MessagePart::Location(LocationPart {
                    latitude: 31.2304,
                    longitude: 121.4737,
                    title: Some("Shanghai".to_owned()),
                    address: Some("People Square".to_owned()),
                })]),
            )
            .unwrap();

        let MessageSegment::Json(json) = &action.message[1] else {
            unreachable!();
        };
        let serde_json::Value::String(raw) = &json.data else {
            unreachable!();
        };
        let value: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert_eq!(value["view"], "LocationShare");
        assert_eq!(value["prompt"], "[位置]Shanghai");
        assert_eq!(value["meta"]["Location.Search"]["lat"], "31.23040");
        assert_eq!(value["meta"]["Location.Search"]["lng"], "121.47370");
    }

    #[test]
    fn renders_wechat_location_as_location_segment() {
        let action = OneBotSendActionBuilder::default()
            .build(
                &wechat_target(),
                &item(vec![MessagePart::Location(LocationPart {
                    latitude: 31.2304,
                    longitude: 121.4737,
                    title: Some("Shanghai".to_owned()),
                    address: Some("People Square".to_owned()),
                })]),
            )
            .unwrap();

        let MessageSegment::Location(location) = &action.message[1] else {
            unreachable!();
        };
        assert_eq!(location.lat, 31.2304);
        assert_eq!(location.lon, 121.4737);
        assert_eq!(location.title.as_deref(), Some("Shanghai"));
        assert_eq!(location.content.as_deref(), Some("People Square"));
    }

    #[test]
    fn inline_media_wire_budget_rejects_oversized_and_accepts_normal() {
        // The single-media guard is the inline raw cap derived from the wire-frame budget
        // (base64 of this many bytes plus JSON slack still fits the frame).
        let budget = OneBotOutboundWireBudget::default();
        let max_raw = ONEBOT_MAX_INLINE_RAW_BYTES;
        assert!(super::inline_media_within_wire_budget(max_raw, budget));
        assert!(!super::inline_media_within_wire_budget(max_raw + 1, budget));
        assert!(super::inline_media_within_wire_budget(64 * 1024, budget));
        // base64 length math: 3 raw bytes -> 4 chars, padded up.
        assert_eq!(onebot_base64_wire_len(3), 4);
        assert_eq!(onebot_base64_wire_len(1), 4);
        assert_eq!(onebot_base64_wire_len(0), 0);
    }

    #[test]
    fn cumulative_wire_estimate_accumulates_across_media_segments() {
        // The estimate sums each inline media's base64+prefix+overhead across segments — proven
        // with tiny inputs so no large allocation is needed.
        let small = |n: usize| {
            MessagePart::Media(MediaPart {
                kind: MediaKind::File,
                source: MediaSource::Bytes {
                    bytes: vec![0u8; n],
                },
                filename: None,
                mime: None,
                caption: Vec::new(),
                size: None,
                duration_ms: None,
                dimensions: None,
            })
        };
        let per =
            onebot_base64_wire_len(3) + "base64://".len() + super::ONEBOT_SEGMENT_WIRE_OVERHEAD;
        assert_eq!(
            super::estimated_inline_wire_bytes(&[small(3), small(3)]),
            2 * per,
        );
    }

    #[test]
    fn rejects_cumulative_multi_segment_message_over_wire_budget() {
        // Two media that EACH fit the single-media budget but TOGETHER exceed it must be
        // rejected at build time (before base64 encoding) by the cumulative pre-pass.
        let raw = 25 * 1024 * 1024; // base64 ~33 MiB each (< 64 MiB single cap), ~66 MiB cumulative
        let media = |n: usize| {
            MessagePart::Media(MediaPart {
                kind: MediaKind::File,
                source: MediaSource::Bytes {
                    bytes: vec![0u8; n],
                },
                filename: Some("f.bin".to_owned()),
                mime: None,
                caption: Vec::new(),
                size: None,
                duration_ms: None,
                dimensions: None,
            })
        };

        let error = OneBotSendActionBuilder::default()
            .build(&target(), &item(vec![media(raw), media(raw)]))
            .unwrap_err();

        assert!(
            matches!(error, OneBotSendBuildError::WireFrameTooLarge { .. }),
            "cumulative multi-segment over-budget must be rejected before encode: {error:?}",
        );
    }

    // NOTE: the per-endpoint resident-byte budget is owned by the pipeline (`telegram_to_remote`),
    // which reserves before download and holds it across enrich → render → deliver so the RAW
    // download bytes are bounded per endpoint across lanes. The reservation/backpressure regressions
    // therefore live in the pipeline tests
    // (`baseline_reservation_blocks_a_known_size_media_to_a_saturated_endpoint`,
    // `size_unknown_media_is_gated_at_the_cap_before_download_then_shrinks`); the sender keeps only the
    // pre-encode wire-frame size precheck below.

    #[test]
    fn rejects_oversized_inline_media_when_building_a_send() {
        // A single media above the derived inline raw cap is rejected at build time, before
        // encoding. The cumulative pre-pass may still fit (JSON slack) so the per-media guard
        // in `sendable_file` is the one that fires.
        let too_large_raw = ONEBOT_MAX_INLINE_RAW_BYTES + 1;
        let oversized = MediaPart {
            kind: MediaKind::File,
            source: MediaSource::Bytes {
                bytes: vec![0u8; too_large_raw],
            },
            filename: Some("big.bin".to_owned()),
            mime: None,
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        };

        let error = OneBotSendActionBuilder::default()
            .build(&target(), &item(vec![MessagePart::Media(oversized)]))
            .unwrap_err();

        assert_eq!(
            error,
            OneBotSendBuildError::MediaTooLargeForInlineBase64 {
                size: too_large_raw,
                max: ONEBOT_MAX_INLINE_RAW_BYTES,
            },
        );
    }

    #[test]
    fn rejects_non_base64_media_sources_for_onebot_send() {
        let error = OneBotSendActionBuilder::default()
            .build(
                &target(),
                &item(vec![MessagePart::Media(MediaPart {
                    kind: MediaKind::Image,
                    source: MediaSource::Url("https://example.com/a.jpg".to_owned()),
                    filename: None,
                    mime: None,
                    caption: Vec::new(),
                    size: None,
                    duration_ms: None,
                    dimensions: None,
                })]),
            )
            .unwrap_err();

        assert_eq!(error, OneBotSendBuildError::UnsupportedMediaSource("url"));
    }

    #[derive(Clone, Default)]
    struct FakeClient {
        sent: Arc<Mutex<Vec<SendMsg>>>,
    }

    impl OneBotSendMsgClient for FakeClient {
        fn send_msg<'a>(
            &'a self,
            action: SendMsg,
        ) -> Pin<Box<dyn Future<Output = Result<SendMsgResponse, OneBotSendError>> + Send + 'a>>
        {
            Box::pin(async move {
                self.sent.lock().unwrap().push(action);
                Ok(SendMsgResponse {
                    message_id: "r900".to_owned(),
                })
            })
        }
    }

    #[derive(Clone)]
    struct FailingClient {
        error: OneBotSendError,
    }

    impl OneBotSendMsgClient for FailingClient {
        fn send_msg<'a>(
            &'a self,
            _action: SendMsg,
        ) -> Pin<Box<dyn Future<Output = Result<SendMsgResponse, OneBotSendError>> + Send + 'a>>
        {
            let error = self.error.clone();
            Box::pin(async move { Err(error) })
        }
    }

    #[tokio::test]
    async fn action_sender_maps_unknown_phase_to_delivery_unknown() {
        let sender = OneBotActionSender::new(FailingClient {
            error: OneBotSendError::unknown("disconnected after the frame was queued"),
        });

        let error = sender
            .send(&target(), &item(vec![MessagePart::text("hi")]))
            .await
            .unwrap_err();

        // A frame that may already be on the socket must surface as DeliveryUnknown so the user is
        // not told it "failed" (which would invite a duplicate-delivering resend) — §6.4 H3.
        assert_eq!(error.kind, PipelineDiagnosticKind::DeliveryUnknown);
    }

    #[tokio::test]
    async fn action_sender_maps_definite_phase_to_delivery_failed() {
        let sender = OneBotActionSender::new(FailingClient {
            error: OneBotSendError::definite("writer queue full; call rejected"),
        });

        let error = sender
            .send(&target(), &item(vec![MessagePart::text("hi")]))
            .await
            .unwrap_err();

        assert_eq!(error.kind, PipelineDiagnosticKind::DeliveryFailed);
    }

    #[test]
    fn classifies_endpoint_client_error_into_delivery_phase() {
        use crate::adapters::onebot::endpoint::{
            EndpointCallError, EndpointClientError, EndpointClosed, OneBotWireSendError,
        };

        let phase = |error: EndpointClientError| OneBotSendError::from(error).phase;

        // Handed-off-then-lost outcomes are unconfirmed.
        assert_eq!(
            phase(EndpointClientError::Call(EndpointCallError::Timeout)),
            OneBotSendFailurePhase::Unknown
        );
        assert_eq!(
            phase(EndpointClientError::Call(
                EndpointCallError::ResponseChannelClosed
            )),
            OneBotSendFailurePhase::Unknown
        );
        assert_eq!(
            phase(EndpointClientError::Call(EndpointCallError::Closed(
                EndpointClosed {
                    reason: "peer closed".to_owned(),
                    frame_handed_off: true,
                }
            ))),
            OneBotSendFailurePhase::Unknown
        );
        // Rejected-before-write and actor-gone outcomes are definite.
        assert_eq!(
            phase(EndpointClientError::Call(EndpointCallError::Closed(
                EndpointClosed {
                    reason: "writer queue full".to_owned(),
                    frame_handed_off: false,
                }
            ))),
            OneBotSendFailurePhase::Definite
        );
        assert_eq!(
            phase(EndpointClientError::Send(OneBotWireSendError::new(
                "connection gone"
            ))),
            OneBotSendFailurePhase::Definite
        );
    }

    #[tokio::test]
    async fn action_sender_returns_remote_receipt() {
        let client = FakeClient::default();
        let sender = OneBotActionSender::new(client.clone());

        let receipt = sender
            .send(&target(), &item(vec![MessagePart::text("hello")]))
            .await
            .unwrap();

        assert_eq!(receipt.remote_chat_id, RemoteChatId(9));
        assert_eq!(receipt.msg_id, "r900");
        assert_eq!(client.sent.lock().unwrap().len(), 1);
    }
}
