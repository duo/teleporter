-- Baseline schema for teleporter (the QQ/WeChat <-> Telegram bridge).
-- Single squashed migration; per-table/column design rationale lives in
-- docs/data-model.md. Conventions: `<table>_unq_<cols>` unique indexes, `<table>_idx_<cols>`
-- non-unique indexes, all foreign keys ON DELETE RESTRICT.

CREATE TABLE remote_peer (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    -- im_type / peer_type are validated app-side by the ImType / PeerType enums (which reject
    -- unknown values on parse). No DB CHECK on purpose: adding a platform (e.g. discord) or peer
    -- kind is then just a new enum variant, with no table-rebuild migration.
    im_type TEXT NOT NULL,
    peer_type TEXT NOT NULL,
    remote_id TEXT NOT NULL,
    profile_name TEXT,
    avatar_url TEXT,
    avatar_hash TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    -- Avatar/emoji refresh rotation cursor: NULL = never checked (sorts first); the refresh sweeps
    -- candidates with `ORDER BY COALESCE(avatar_checked_at, 0)` so limited pages cover the table.
    avatar_checked_at INTEGER
);

CREATE UNIQUE INDEX remote_peer_unq_peer
    ON remote_peer (im_type, peer_type, remote_id);

CREATE INDEX remote_peer_idx_updated_at
    ON remote_peer (updated_at);

CREATE TABLE remote_chat (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    endpoint TEXT NOT NULL,
    remote_peer_id INTEGER NOT NULL,
    display_name TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    FOREIGN KEY (remote_peer_id) REFERENCES remote_peer (id) ON DELETE RESTRICT
);

CREATE UNIQUE INDEX remote_chat_unq_endpoint_peer
    ON remote_chat (endpoint, remote_peer_id);

CREATE INDEX remote_chat_idx_display_name
    ON remote_chat (display_name);

CREATE TABLE direct_link (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    tg_packed_type INTEGER NOT NULL,
    tg_chat_id INTEGER NOT NULL,
    remote_chat_id INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    FOREIGN KEY (remote_chat_id) REFERENCES remote_chat (id) ON DELETE RESTRICT
);

CREATE UNIQUE INDEX direct_link_unq_tg_chat
    ON direct_link (tg_packed_type, tg_chat_id);

CREATE UNIQUE INDEX direct_link_unq_remote_chat
    ON direct_link (remote_chat_id);

CREATE TABLE endpoint_archive (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    endpoint TEXT NOT NULL,
    tg_chat_id INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE UNIQUE INDEX endpoint_archive_unq_endpoint
    ON endpoint_archive (endpoint);

CREATE UNIQUE INDEX endpoint_archive_unq_tg_chat
    ON endpoint_archive (tg_chat_id);

CREATE TABLE archive_topic (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    archive_id INTEGER NOT NULL,
    tg_topic_id INTEGER NOT NULL,
    remote_chat_id INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    FOREIGN KEY (archive_id) REFERENCES endpoint_archive (id) ON DELETE RESTRICT,
    FOREIGN KEY (remote_chat_id) REFERENCES remote_chat (id) ON DELETE RESTRICT
);

CREATE UNIQUE INDEX archive_topic_unq_remote_chat
    ON archive_topic (remote_chat_id);

CREATE UNIQUE INDEX archive_topic_unq_topic
    ON archive_topic (archive_id, tg_topic_id);

CREATE TABLE message_mapping (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    remote_chat_id INTEGER NOT NULL,
    remote_msg_id TEXT NOT NULL,
    remote_part_id TEXT NOT NULL,
    tg_chat_id INTEGER NOT NULL,
    tg_msg_id INTEGER NOT NULL,
    content TEXT NOT NULL,
    -- status validated app-side by the MessageStatus enum (0 = sent, 1 = recalled); no DB CHECK.
    status INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    -- Remote sender of a bridged (remote -> Telegram) message, so a `/rule` reply can open that
    -- exact sender's panel (a group member's id differs from the group chat). Nullable: only the
    -- remote -> Telegram direction populates it; rows without it fall back to chat-derived resolution.
    remote_sender_id TEXT,
    FOREIGN KEY (remote_chat_id) REFERENCES remote_chat (id) ON DELETE RESTRICT
);

CREATE UNIQUE INDEX message_mapping_unq_remote_part
    ON message_mapping (remote_chat_id, remote_msg_id, remote_part_id);

CREATE UNIQUE INDEX message_mapping_unq_tg_msg
    ON message_mapping (tg_chat_id, tg_msg_id);

CREATE INDEX message_mapping_idx_remote_message
    ON message_mapping (remote_chat_id, remote_msg_id);

-- Supports the opt-in age-based retention prune (DELETE ... WHERE created_at < ?);
-- without it every prune pass would full-scan the INSERT-only message_mapping table.
CREATE INDEX message_mapping_idx_created_at
    ON message_mapping (created_at);

CREATE TABLE custom_emoji_set (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    set_index INTEGER NOT NULL,
    set_name TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE UNIQUE INDEX custom_emoji_set_unq_index
    ON custom_emoji_set (set_index);

CREATE UNIQUE INDEX custom_emoji_set_unq_name
    ON custom_emoji_set (set_name);

CREATE TABLE custom_emoji_slot (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    slot_number INTEGER NOT NULL,
    remote_peer_id INTEGER NOT NULL,
    set_id INTEGER NOT NULL,
    set_slot_index INTEGER NOT NULL,
    avatar_hash TEXT NOT NULL,
    custom_emoji_id TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    FOREIGN KEY (remote_peer_id) REFERENCES remote_peer (id) ON DELETE RESTRICT,
    FOREIGN KEY (set_id) REFERENCES custom_emoji_set (id) ON DELETE RESTRICT
);

CREATE UNIQUE INDEX custom_emoji_slot_unq_slot_number
    ON custom_emoji_slot (slot_number);

CREATE UNIQUE INDEX custom_emoji_slot_unq_peer
    ON custom_emoji_slot (remote_peer_id);

CREATE UNIQUE INDEX custom_emoji_slot_unq_set_slot
    ON custom_emoji_slot (set_id, set_slot_index);

-- NOTE: custom_emoji_id is intentionally NOT unique. Two remote peers with identical avatars render
-- to byte-identical PNGs, which Telegram dedups to one sticker document, so two slots legitimately
-- share a custom_emoji_id. (slot_number), (remote_peer_id), and (set_id, set_slot_index) stay unique.

-- Runtime-managed, global per-sender routing rules (remote -> Telegram direction), managed live via
-- the `/rule` command. A sender is always a user (a group never "sends"; its members do), so the key
-- is (im_type, remote_id) with peer_type implicitly `user`. The three effects are independent flags:
-- filter (drop), collapse (spoiler body), rename (override displayed name). `filter` wins at apply
-- time. Enum columns carry no DB CHECK by house convention (validated app-side).
CREATE TABLE remote_sender_rule (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    im_type TEXT NOT NULL,
    remote_id TEXT NOT NULL,
    filter INTEGER NOT NULL DEFAULT 0,
    collapse INTEGER NOT NULL DEFAULT 0,
    rename_name TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE UNIQUE INDEX remote_sender_rule_unq_sender
    ON remote_sender_rule (im_type, remote_id);
