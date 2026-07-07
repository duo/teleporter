//! Data access layer: persistent storage for message mappings, route links,
//! custom emoji slots, and endpoint archives (currently backed by SQLite).

pub mod sqlite;

mod emoji;
mod link;
mod mapping;
mod peer;
mod rule;

pub use emoji::{
    CustomEmojiSlotAssignment, CustomEmojiSlotAvailability, CustomEmojiSlotClaimants,
    StoredCustomEmojiSet, StoredCustomEmojiSlot,
};
pub use link::{
    StoredArchiveTopic, StoredDirectLink, StoredEndpointArchive, StoredEndpointArchiveStatus,
};
pub use mapping::StoredMessageMapping;
pub use peer::{
    RemotePeerProfileUpsert, StoredRemoteChatLinkPage, StoredRemoteChatLinkRow, StoredRemotePeer,
    StoredRemotePeerPage, StoredRemotePeerRow,
};
pub use rule::StoredSenderRule;
pub use sqlite::{
    DEFAULT_SQLITE_BUSY_TIMEOUT, DEFAULT_SQLITE_MAX_CONNECTIONS, SqliteStore, SqliteStoreConfig,
    StoreError,
};
