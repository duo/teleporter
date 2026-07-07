//! Message bridge pipelines: ingest, resolve, enrich, render, deliver, and apply effects
//! for both remote-to-Telegram and Telegram-to-remote directions.

pub mod admission;
mod effects;
pub mod remote_to_telegram;
pub mod remote_to_telegram_event;
pub mod telegram_to_remote;

pub use admission::{NewChatAdmission, NewChatDecision};
pub use effects::{PipelineEffectsExecutor, StoreCommandApplier, apply_store_commands};
pub use remote_to_telegram::{
    ArchiveTopicCreator, CreateArchiveTopicRequest, RemoteToTelegramDelivered,
    RemoteToTelegramPipeline, RemoteToTelegramPipelineError, RemoteToTelegramPipelineOutcome,
    RemoteToTelegramResolveError, RemoteToTelegramResolver,
};
pub use remote_to_telegram_event::{
    RemoteToTelegramEventOutcome, RemoteToTelegramEventPipeline,
    RemoteToTelegramEventPipelineError, RemoteToTelegramEventResolveError,
    RemoteToTelegramEventResolver,
};
pub use telegram_to_remote::{
    TelegramIngressMeta, TelegramToRemoteDelivered, TelegramToRemotePipeline,
    TelegramToRemotePipelineError, TelegramToRemotePipelineOutcome, TelegramToRemoteResolveError,
    TelegramToRemoteResolver,
};
