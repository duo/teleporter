use std::fmt;

use super::message::{LocationPart, MediaSource, MessagePart, TelegramMessageRef, TextPart};
use super::pipeline::RemoteResolvedMessageRef;
use super::remote::PeerType;

#[derive(Debug, Clone, PartialEq)]
pub struct RenderPlan<TargetMessage> {
    pub items: Vec<RenderItem<TargetMessage>>,
}

impl<TargetMessage> RenderPlan<TargetMessage> {
    pub fn single(target: TargetMessage) -> Self {
        Self {
            items: vec![RenderItem::primary(target)],
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RenderItem<TargetMessage> {
    pub item_id: RenderItemId,
    pub source_parts: Vec<PartRef>,
    pub target: TargetMessage,
    pub primary: bool,
    pub losses: Vec<RenderLoss>,
    /// When set, this item is a member of a Telegram album (media group): the deliverer batches the
    /// run of consecutive items sharing one [`AlbumGroupId`] into a single `send_album` call instead
    /// of sending each as its own message. Assigned by the Telegram renderer to a run of ≥2 genuine
    /// images; `None` for items delivered individually (and always `None` on the OneBot side, which
    /// has no album concept).
    pub album_group: Option<AlbumGroupId>,
}

impl<TargetMessage> RenderItem<TargetMessage> {
    pub fn primary(target: TargetMessage) -> Self {
        Self {
            item_id: RenderItemId::primary(),
            source_parts: Vec::new(),
            target,
            primary: true,
            losses: Vec::new(),
            album_group: None,
        }
    }
}

/// Marks a set of render items that must be delivered together as one Telegram album (media group).
/// Items carrying the same id form one group; the value itself is just an opaque run counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AlbumGroupId(pub u32);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RenderItemId(String);

impl RenderItemId {
    pub fn primary() -> Self {
        Self("0".to_owned())
    }

    pub fn from_index(index: usize) -> Self {
        Self(index.to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RenderItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PartRef {
    pub index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderLoss {
    pub source_part: Option<PartRef>,
    pub reason: String,
    pub fallback: Vec<TextPart>,
}

pub type TelegramRenderPlan = RenderPlan<TelegramRenderMessage>;

#[derive(Debug, Clone, PartialEq)]
pub struct TelegramRenderMessage {
    pub reply_to: Option<TelegramMessageRef>,
    pub target: TelegramRenderTarget,
    pub content: String,
    pub entities: Vec<TelegramTextEntity>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramTextEntity {
    pub offset_utf16: usize,
    pub length_utf16: usize,
    pub kind: TelegramTextEntityKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelegramTextEntityKind {
    CustomEmoji {
        custom_emoji_id: String,
    },
    Spoiler,
    Bold,
    Underline,
    Strikethrough,
    /// A hyperlink over the spanned text (the link target is hidden behind the text), e.g. a card's
    /// `via {source}` attribution linking to the article url.
    TextUrl {
        url: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum TelegramRenderTarget {
    Text,
    Html,
    Photo {
        media: TelegramMediaInput,
        caption: Option<String>,
        /// Blur the media behind a tap-to-reveal spoiler — set for a `collapse`d sender. Telegram
        /// supports the spoiler flag only on photo/document/video, so Voice/Sticker omit it.
        spoiler: bool,
    },
    Document {
        media: TelegramMediaInput,
        filename: Option<String>,
        caption: Option<String>,
        spoiler: bool,
        /// Upload with `documentAttributeAnimated` (+ the filename-derived `image/gif` MIME) so
        /// Telegram renders the document as an autoplaying GIF animation instead of a plain file.
        /// Set for `MediaKind::Animation` parts; grammers' builder can't attach this attribute, so
        /// the sender goes through raw TL when this is set.
        animated: bool,
    },
    Voice {
        media: TelegramMediaInput,
        caption: Option<String>,
    },
    Video {
        media: TelegramMediaInput,
        filename: Option<String>,
        caption: Option<String>,
        spoiler: bool,
    },
    Sticker {
        media: TelegramMediaInput,
        /// Sender attribution shown under the sticker as an inline-button label. A native sticker
        /// can't carry a caption, so the header rides in a one-button keyboard (mirrors the legacy
        /// bridge). `None` when no header is needed.
        header_button: Option<String>,
    },
    Location(LocationPart),
}

#[derive(Debug, Clone, PartialEq)]
pub enum TelegramMediaInput {
    Source(MediaSource),
    ExistingTelegramFile { id: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct OneBotRenderMessage {
    pub message_type: OneBotMessageType,
    pub reply_to: Option<RemoteResolvedMessageRef>,
    pub parts: Vec<MessagePart>,
    pub content: String,
}

impl OneBotRenderMessage {
    pub fn new(
        message_type: OneBotMessageType,
        reply_to: Option<RemoteResolvedMessageRef>,
        parts: Vec<MessagePart>,
    ) -> Self {
        Self {
            message_type,
            reply_to,
            parts,
            content: String::new(),
        }
    }
}

pub type OneBotRenderPlan = RenderPlan<OneBotRenderMessage>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OneBotMessageType {
    Private,
    Group,
}

impl OneBotMessageType {
    pub fn from_peer_type(peer_type: PeerType) -> Self {
        match peer_type {
            PeerType::User => Self::Private,
            PeerType::Group => Self::Group,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{OneBotMessageType, PeerType, TelegramRenderMessage, TelegramRenderPlan};
    use crate::domain::{RenderItemId, TelegramRenderTarget};

    #[test]
    fn creates_single_telegram_plan() {
        let plan = TelegramRenderPlan::single(TelegramRenderMessage {
            reply_to: None,
            target: TelegramRenderTarget::Text,
            content: "hello".to_owned(),
            entities: Vec::new(),
        });

        assert_eq!(plan.items.len(), 1);
        assert_eq!(plan.items[0].item_id, RenderItemId::primary());
        assert!(plan.items[0].primary);
        assert_eq!(plan.items[0].target.content, "hello");
    }

    #[test]
    fn maps_peer_type_to_onebot_message_type() {
        assert_eq!(
            OneBotMessageType::from_peer_type(PeerType::User),
            OneBotMessageType::Private
        );
        assert_eq!(
            OneBotMessageType::from_peer_type(PeerType::Group),
            OneBotMessageType::Group
        );
    }
}
