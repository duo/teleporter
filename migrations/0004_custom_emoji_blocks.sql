-- Custom-emoji blocking state: the durable half of the positional-invariant repair
-- (docs/custom-emoji-positional-invariant-proposal.md v3.1, step 4).
--
-- The invariant this campaign enforces is
--     custom_emoji_slot.set_slot_index == the physical index of custom_emoji_id in the Telegram set
-- Nothing established it on write, checked it on read, or repaired it when broken; the ONE place
-- that detected a break (replace_existing's unique_position check) responded with a blind append
-- that kept the stale set_slot_index — turning a one-off pointer error into a permanent,
-- self-amplifying capacity leak. That is what took new badge allocation down for 9 silent days
-- from 2026-07-22 (set 7: remote 200 documents vs 199 DB slots, so set_slot_index 199 could never
-- be appended). These columns are where the publisher records "I could not safely proceed here"
-- instead of guessing.
--
-- SCOPE SPLIT, NOT ENUM SPLIT — the two facts are orthogonal and MUST NOT share one column:
--
--   custom_emoji_set.sealed_reason   "this set can no longer be appended to"   (append gate)
--   custom_emoji_slot.blocked_reason "this slot's pointer is unsafe to replace" (replace side)
--
-- Collapsing them into one set-level column makes the allocator skip a whole run of free slots:
-- on a production-shaped fixture (sets 0..7, slots 0..1549, set 7 sealed) the collapsed query
-- returns 1600 — skipping 50 free positions and immediately triggering createStickerSet — while
-- the scope-split query correctly returns 1550.
--
-- No DB CHECK on the *_reason columns: they carry a human-readable TEXT reason, and per the project
-- convention enum-ish values are validated in Rust, never by the schema (see
-- .trellis/spec/backend/database-guidelines.md § 命名约定 / 常见错误 7).
--
-- NULL semantics: NULL = not sealed / not blocked. Every pre-existing row reads that way, so this
-- migration is behaviour-neutral until the new code starts writing.
--
-- REVERSIBILITY (a release gate, not a nice-to-have): sealed_reason is the first persistent,
-- capacity-destroying state in this system. Before this campaign the only way to clear an
-- equivalent condition was delete_custom_emoji_set — destroying the remote set and up to 200 rows.
-- `/emoji unseal <set>` (shipped in the same release) clears sealed_reason/sealed_at and touches
-- neither Telegram nor any slot row.
--
-- blocked_reason deliberately has NO product-level clear action (decided 2026-07-31; see
-- .trellis/tasks/07-31-ce-inv-core/prd.md). Its blast radius is one peer's badge freezing — the
-- badge still renders, no capacity is lost — and clearing the flag without first repairing the
-- remote layout would just re-block on the next pass. The operator procedure is: diagnose with
-- `/emoji verify <set>`, repair the remote set out of band (Bot API), then clear the single row:
--     UPDATE custom_emoji_slot SET blocked_reason = NULL, blocked_at = NULL WHERE id = ?;
-- That works because refresh_peer re-reads the slot row every pass with no caching. Do NOT purge
-- the set.
--
-- Like 0003 (and unlike 0002) this migration is NOT idempotent: SQLite's ALTER TABLE ... ADD COLUMN
-- has no IF NOT EXISTS form, so re-running it against a DB that already carries the columns fails.
--
-- ROLLBACK NOTE: to roll the BINARY back past this migration (sqlx VersionMissing otherwise), run
--   DELETE FROM _sqlx_migrations WHERE version = 4;
-- and, only if you intend to re-upgrade later (ADD COLUMN cannot re-apply over a surviving column):
--   ALTER TABLE custom_emoji_set  DROP COLUMN sealed_reason;
--   ALTER TABLE custom_emoji_set  DROP COLUMN sealed_at;
--   ALTER TABLE custom_emoji_set  DROP COLUMN append_failure_count;
--   ALTER TABLE custom_emoji_slot DROP COLUMN blocked_reason;
--   ALTER TABLE custom_emoji_slot DROP COLUMN blocked_at;
--   DROP INDEX custom_emoji_slot_idx_emoji_id;
-- The old binary never reads these columns, so the DROPs are for the re-upgrade path, not the
-- rollback itself. NOTE that rolling the code back past this campaign restores the blind-append
-- defect: it is "reopening the bug", not a safe operation.

-- Set-level append gate. Written when a layout check finds the remote set is not in a shape the
-- publisher can safely append to; cleared only by `/emoji unseal <set>`.
ALTER TABLE custom_emoji_set ADD COLUMN sealed_reason TEXT;
ALTER TABLE custom_emoji_set ADD COLUMN sealed_at INTEGER;

-- Consecutive failed appends for this set (step 6). Lives on the TABLE, not on
-- CustomEmojiRefreshReport: the lazy per-peer badge path builds a fresh one-peer report on every
-- trigger, so a report-scoped counter is always 1 and its alert can never fire.
--
-- Cleared ONLY by a successful append to this set. A successful REPLACE must NOT clear it, and
-- neither must `/emoji unseal` — the 2026-07 outage was exactly the shape "replace keeps
-- succeeding for the 199 existing slots while the 200th append fails forever", which a
-- replace-clears-it counter would mask permanently.
ALTER TABLE custom_emoji_set ADD COLUMN append_failure_count INTEGER NOT NULL DEFAULT 0;

-- Slot-level replace gate. Written when the document sitting at this slot's own physical position
-- is claimed by a DIFFERENT slot row, i.e. replacing it would overwrite a sibling's badge. Checked
-- in refresh_peer BEFORE the publish request is built, so one bad pointer neither drags down the
-- other 199 healthy slots in its set nor burns an avatar download + Lanczos3 resize + upload every
-- pass.
ALTER TABLE custom_emoji_slot ADD COLUMN blocked_reason TEXT;
ALTER TABLE custom_emoji_slot ADD COLUMN blocked_at INTEGER;

-- Serves the truncation guard "every id in the remote tail is referenced by NO row in the WHOLE
-- custom_emoji_slot table" and the replace-path claimant lookup. Without it each guard check is an
-- unindexed scan of ~20k rows; with it the tail check is at most 4 index probes (the tail is capped
-- at 4 by design).
--
-- Deliberately NON-unique, matching the baseline's note: two peers with identical avatars render to
-- byte-identical PNGs that Telegram dedups to one sticker document, so two slots may legitimately
-- share a custom_emoji_id. Whole-table scope is required, not per-set: upsert_custom_emoji_slot's
-- ON CONFLICT(remote_peer_id) DO UPDATE SET set_id = excluded.set_id can MOVE a row to another set
-- while its id still points at a document in the old one.
CREATE INDEX custom_emoji_slot_idx_emoji_id
    ON custom_emoji_slot (custom_emoji_id);
