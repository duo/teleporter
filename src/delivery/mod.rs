//! Per-source serial delivery lanes and platform-specific deliverers that send
//! rendered messages to Telegram or OneBot endpoints with backpressure and budgets.

pub mod lane;
pub mod onebot;
pub mod telegram;
pub mod topic_recovery;

pub use lane::{DeliveryLaneError, DeliveryLaneManager, DeliveryLaneTicket};
pub use onebot::{
    OneBotDeliverError, OneBotDeliverer, OneBotDeliveryError, OneBotDeliveryOutcome, OneBotSender,
    ResidentByteBudget, inline_media_reservation_bytes,
};
pub use telegram::{
    AlbumDeliveryResults, TelegramDeliverError, TelegramDeliverer, TelegramDeliveryError,
    TelegramDeliveryOutcome, TelegramSender,
};
pub use topic_recovery::{
    ArchiveTopicRecovery, ArchiveTopicRecoveryOutcome, ArchiveTopicRecoveryService,
};
