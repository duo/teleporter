use super::remote::{PeerType, RemoteChatKey, RemotePeerKey};

#[derive(Debug, Clone, PartialEq)]
pub struct BridgeMessage {
    pub source: SourceMessageRef,
    pub chat: SourceChat,
    pub sender: Sender,
    pub timestamp: i64,
    pub reply_to: Option<SourceMessageRef>,
    pub thread: Option<ThreadRef>,
    pub parts: Vec<MessagePart>,
    pub flags: MessageFlags,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceChat {
    Remote(RemoteChatKey),
    Telegram(TelegramChatRef),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceMessageRef {
    Remote { chat: RemoteChatKey, msg_id: String },
    Telegram { chat: TelegramChatRef, msg_id: i32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramChatRef {
    pub chat_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramMessageRef {
    pub chat: TelegramChatRef,
    pub msg_id: i32,
}

impl From<TelegramMessageRef> for SourceMessageRef {
    fn from(value: TelegramMessageRef) -> Self {
        Self::Telegram {
            chat: value.chat,
            msg_id: value.msg_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sender {
    pub identity: SenderIdentity,
    pub display_name: String,
}

impl Sender {
    pub fn remote(peer: RemotePeerKey, display_name: impl Into<String>) -> Self {
        Self {
            identity: SenderIdentity::Remote(peer),
            display_name: display_name.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SenderIdentity {
    Remote(RemotePeerKey),
    Telegram { user_id: i64 },
    System,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadRef {
    pub id: String,
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MessageFlags {
    pub forwarded: bool,
    pub ephemeral: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MessagePart {
    Text(TextPart),
    Media(MediaPart),
    Sticker(StickerPart),
    Location(LocationPart),
    Card(CardPart),
    Contact(ContactPart),
    Forward(ForwardPart),
    Poll(PollPart),
    Unsupported(UnsupportedPart),
}

impl MessagePart {
    pub fn text(value: impl Into<String>) -> Self {
        Self::Text(TextPart::plain(value))
    }

    pub fn is_media_like(&self) -> bool {
        matches!(self, Self::Media(_) | Self::Sticker(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextPart {
    pub text: String,
    pub marks: Vec<TextMark>,
    pub semantic: Option<TextSemantic>,
}

impl TextPart {
    pub fn plain(value: impl Into<String>) -> Self {
        Self {
            text: value.into(),
            marks: Vec::new(),
            semantic: None,
        }
    }

    pub fn concat_plain(parts: &[Self]) -> String {
        parts.iter().map(|part| part.text.as_str()).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TextMark {
    Bold,
    Italic,
    Underline,
    Strikethrough,
    Spoiler,
    Code,
    Pre { language: Option<String> },
    Quote,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TextSemantic {
    Link {
        url: String,
    },
    Mention {
        target: MentionTarget,
    },
    Emoji {
        shortcode: String,
        platform_id: Option<String>,
    },
    CustomEmoji {
        platform_id: String,
    },
    BotCommand,
    Hashtag,
    Cashtag,
    PhoneNumber,
    Email,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MentionTarget {
    pub peer_type: PeerType,
    pub remote_id: String,
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaPart {
    pub kind: MediaKind,
    pub source: MediaSource,
    pub filename: Option<String>,
    pub mime: Option<String>,
    pub caption: Vec<TextPart>,
    pub size: Option<u64>,
    pub duration_ms: Option<u64>,
    pub dimensions: Option<Dimensions>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaKind {
    Image,
    Video,
    Voice,
    Audio,
    File,
    /// A multi-frame animated image (today: a plain-image GIF promoted by the OneBot enricher).
    /// Distinct from `Image` because Telegram's photo type flattens animation to a single frame —
    /// animations must ship as an animated document to keep moving.
    Animation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaSource {
    Url(String),
    PlatformFile { id: String },
    Bytes { bytes: Vec<u8> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Dimensions {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StickerPart {
    pub source: MediaSource,
    pub alt: Option<String>,
    /// Source MIME type, when known. Telegram distinguishes its three sticker formats by MIME
    /// (`image/webp` static, `application/x-tgsticker` animated Lottie, `video/webm` video), and the
    /// media enricher dispatches the right transcode by it.
    pub mime: Option<String>,
    pub platform_id: Option<String>,
    /// Declared size (bytes) from the source platform, when known (e.g. a OneBot segment's
    /// `file_size`) — lets the enricher skip a download whose declared size already exceeds
    /// the cap, mirroring `MediaPart::size`.
    pub size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LocationPart {
    pub latitude: f64,
    pub longitude: f64,
    pub title: Option<String>,
    pub address: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CardPart {
    pub url: Option<String>,
    pub title: String,
    pub description: Option<String>,
    /// The "via" attribution label (e.g. the share source "小红书"). Rendered as the link text of
    /// the card's `via <source>` line; falls back to the title when absent.
    pub source: Option<String>,
    pub image: Option<MediaSource>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContactPart {
    pub display_name: String,
    pub phones: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ForwardPart {
    pub source_id: Option<String>,
    pub title: Option<String>,
    pub items: Vec<BridgeMessage>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PollPart {
    pub question: Vec<TextPart>,
    pub options: Vec<Vec<TextPart>>,
    pub multiple_choice: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsupportedPart {
    pub label: String,
    pub fallback: Vec<TextPart>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BridgeEvent {
    MessageCreated(BridgeMessage),
    MessageEdited {
        target: SourceMessageRef,
        replacement: BridgeMessage,
    },
    MessageDeleted {
        target: SourceMessageRef,
    },
    MessageRecalled {
        target: SourceMessageRef,
        actor: Option<Sender>,
    },
    ReactionUpdated {
        target: SourceMessageRef,
        reactions: Vec<Reaction>,
    },
}

impl BridgeEvent {
    pub fn source_ref(&self) -> SourceMessageRef {
        match self {
            Self::MessageCreated(message) => message.source.clone(),
            Self::MessageEdited { target, .. }
            | Self::MessageDeleted { target }
            | Self::MessageRecalled { target, .. }
            | Self::ReactionUpdated { target, .. } => target.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reaction {
    pub emoji: String,
    pub count: u32,
}

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MessageStatus {
    Sent = 0,
    Recalled = 1,
}

impl MessageStatus {
    pub fn as_i32(self) -> i32 {
        self as i32
    }

    pub fn from_i32(value: i32) -> Option<Self> {
        match value {
            0 => Some(Self::Sent),
            1 => Some(Self::Recalled),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BridgeEvent, MessagePart, MessageStatus, SourceMessageRef, TelegramChatRef};
    use super::{TextMark, TextPart, TextSemantic, UnsupportedPart};

    #[test]
    fn text_parts_can_be_concatenated_for_plain_fallback() {
        let parts = vec![TextPart::plain("hello"), TextPart::plain(" world")];

        assert_eq!(TextPart::concat_plain(&parts), "hello world");
    }

    #[test]
    fn text_part_keeps_style_and_semantic_together() {
        let text = TextPart {
            text: "docs".to_owned(),
            marks: vec![TextMark::Bold],
            semantic: Some(TextSemantic::Link {
                url: "https://example.com".to_owned(),
            }),
        };

        assert_eq!(text.text, "docs");
        assert!(matches!(text.marks.as_slice(), [TextMark::Bold]));
        assert!(matches!(text.semantic, Some(TextSemantic::Link { .. })));
    }

    #[test]
    fn text_part_is_not_media_like() {
        assert!(!MessagePart::text("hello").is_media_like());
    }

    #[test]
    fn recall_is_event_not_message_part() {
        let event = BridgeEvent::MessageRecalled {
            target: SourceMessageRef::Telegram {
                chat: TelegramChatRef { chat_id: -100 },
                msg_id: 42,
            },
            actor: None,
        };

        assert!(matches!(event, BridgeEvent::MessageRecalled { .. }));
    }

    #[test]
    fn unsupported_part_keeps_user_visible_fallback() {
        let part = UnsupportedPart {
            label: "unknown json card".to_owned(),
            fallback: vec![TextPart::plain("[不支持的卡片消息]")],
        };

        assert_eq!(TextPart::concat_plain(&part.fallback), "[不支持的卡片消息]");
    }

    #[test]
    fn message_status_round_trips_database_value() {
        assert_eq!(MessageStatus::Sent.as_i32(), 0);
        assert_eq!(MessageStatus::Recalled.as_i32(), 1);
        assert_eq!(MessageStatus::from_i32(0), Some(MessageStatus::Sent));
        assert_eq!(MessageStatus::from_i32(1), Some(MessageStatus::Recalled));
        assert_eq!(MessageStatus::from_i32(9), None);
    }
}
