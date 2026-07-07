//! Platform-agnostic core domain model: messages, events, pipeline stages, routing targets,
//! and all value objects shared across adapters, renderers, and services.

pub mod ids;
pub mod message;
pub mod pipeline;
pub mod remote;
pub mod render;

pub use ids::{MessageMappingId, RemoteChatId, RemotePartId, RemotePeerId};
pub use message::{
    BridgeEvent, BridgeMessage, CardPart, ContactPart, Dimensions, ForwardPart, LocationPart,
    MediaKind, MediaPart, MediaSource, MentionTarget, MessageFlags, MessagePart, MessageStatus,
    PollPart, Reaction, Sender, SenderIdentity, SourceChat, SourceMessageRef, StickerPart,
    TelegramChatRef, TelegramMessageRef, TextMark, TextPart, TextSemantic, ThreadRef,
    UnsupportedPart,
};
pub use pipeline::{
    BridgeDirection, CommonContext, DeliveredMessageRef, DeliveryLaneKey, DeliveryReceipt,
    DeliveryReport, DeliveryTarget, DisplayContext, EventAction, EventResolveOutcome,
    EventResolvedStage, EventSkipReason, IngestedEvent, IngestedMessage, IngestedStage,
    ManagementHeader, MappingDraftError, MappingDraftReport, MessageMappingDraft, NotifyCommand,
    PipelineContext, PipelineDiagnostic, PipelineDiagnosticKind, PipelineEffects, PipelineEvent,
    PipelineMessage, RemoteDeliveryTarget, RemoteResolvedMessageRef, RenderedMessage,
    ResidentGuard, ResolveOutcome, ResolvedEvent, ResolvedEventTarget, ResolvedMessage,
    ResolvedReply, ResolvedStage, SenderBadge, SkipReason, SkippedEvent, SkippedMessage,
    StoreCommand, TelegramDeliveryTarget, TelegramEventNotification, TelegramIngressMeta,
    TelegramNotification,
};
pub use remote::{
    Endpoint, ImType, MAX_PERSISTABLE_KEY_COMPONENT_BYTES, PeerType, RemoteChatKey,
    RemoteGroupMemberProfile, RemoteGroupProfile, RemotePeerKey, RemoteUserProfile,
};
pub use render::{
    AlbumGroupId, OneBotMessageType, OneBotRenderMessage, OneBotRenderPlan, PartRef, RenderItem,
    RenderItemId, RenderLoss, RenderPlan, TelegramMediaInput, TelegramRenderMessage,
    TelegramRenderPlan, TelegramRenderTarget, TelegramTextEntity, TelegramTextEntityKind,
};
