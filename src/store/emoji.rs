use sqlx::Row;

use crate::domain::{RemotePeerId, RemotePeerKey};

use super::sqlite::{SqliteStore, StoreError, now_unix_seconds};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCustomEmojiSet {
    pub id: i64,
    pub set_index: i64,
    pub set_name: String,
    /// Human-readable reason this set is closed to further appends, or `None` when it is usable.
    ///
    /// Written when a pre-mutation layout check finds the remote set is not in a shape the
    /// publisher can safely append to. The allocator skips a sealed set (jumping to the next set's
    /// base rather than filtering, which would yield nothing — see
    /// [`SqliteStore::custom_emoji_slot_availability`]), and `/emoji unseal <set>` is the ONLY clear
    /// path: it touches neither Telegram nor any slot row.
    pub sealed_reason: Option<String>,
    /// Unix seconds when [`Self::sealed_reason`] was written; `None` while not sealed.
    pub sealed_at: Option<i64>,
    /// Consecutive failed appends to this set.
    ///
    /// NOT YET IMPLEMENTED — the column exists (migration `0004`) and is read back here, but NO
    /// code in the tree ever writes it, so it is `0` on every row. Incrementing and clearing it is
    /// step 6 of the campaign (`07-31-ce-inv-diag`). Read what follows as the contract that work
    /// must honour, not as behaviour you can rely on today.
    ///
    /// Cleared ONLY by a successful append. A successful REPLACE must NOT clear it (nor must
    /// `/emoji unseal`): the 2026-07 outage was exactly "replace keeps succeeding for the 199
    /// existing slots while the 200th append fails forever", which a replace-clears-it counter
    /// would mask permanently.
    pub append_failure_count: i64,
}

/// Slot-pool availability, as returned by [`SqliteStore::custom_emoji_slot_availability`].
///
/// Two numbers rather than one, because "no slot could be handed out" has two causes that demand
/// OPPOSITE operator actions, and conflating them is how a sealed set would masquerade as an
/// exhausted pool:
///
/// | `lowest_usable` | `lowest_free` | meaning | action |
/// |---|---|---|---|
/// | `Some(n)` | — | allocate `n` | none |
/// | `None` | `Some(_)` | free slots exist but every one sits in a sealed set | `/emoji unseal <set>` |
/// | `None` | `None` | the pool is genuinely full | raise `total_slots` |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CustomEmojiSlotAvailability {
    /// Lowest unoccupied slot number in `[0, total_slots)`, ignoring seals.
    pub lowest_free: Option<i64>,
    /// Lowest unoccupied slot number in `[0, total_slots)` that also sits in an UNSEALED set.
    pub lowest_usable: Option<i64>,
}

impl CustomEmojiSlotAvailability {
    /// The pool has no free slot at all — every position in `[0, total_slots)` is taken.
    ///
    /// Distinct from "nothing usable": see the type-level table.
    pub fn is_pool_exhausted(self) -> bool {
        self.lowest_free.is_none()
    }

    /// Free slots exist, but every one of them is inside a sealed set.
    pub fn is_blocked_by_seal(self) -> bool {
        self.lowest_usable.is_none() && self.lowest_free.is_some()
    }
}

/// Who claims one `custom_emoji_id`, RELATIVE to the row asking, as returned by
/// [`SqliteStore::custom_emoji_slot_claimants_of`].
///
/// Two fields rather than one `Option<i64>`, because `custom_emoji_id` is deliberately NON-UNIQUE
/// (identical avatars render to byte-identical PNGs and Telegram dedups them into one document, so
/// two slots legitimately share an id — see `0001_baseline_schema.sql`). A single "some claimant"
/// answer therefore cannot express "my own row AND a sibling both claim this document", and the
/// caller that most needs to know is the one whose whole job is refusing to overwrite a sibling:
/// picking the wrong one of the two would silently do exactly that. Losing the distinction in the
/// TYPE is the failure class this campaign exists to remove, so it is spelled out here rather than
/// left to a `LIMIT 1` whose row order is unspecified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CustomEmojiSlotClaimants {
    /// The asking row (`own_slot_id`) claims this document itself. Always `false` when the caller
    /// passed no `own_slot_id`.
    pub self_claimed: bool,
    /// The LOWEST id among claiming rows that are not the asking row, or `None` when no other row
    /// claims it. Only presence matters to every current caller; the id is carried for the operator
    /// -facing message.
    pub other_claimant: Option<i64>,
}

impl CustomEmojiSlotClaimants {
    /// No row anywhere in the pool references this document.
    pub fn is_unclaimed(self) -> bool {
        !self.self_claimed && self.other_claimant.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEmojiSlotAssignment {
    pub slot_number: i64,
    pub remote_peer_id: RemotePeerId,
    pub set_id: i64,
    pub set_slot_index: i64,
    pub avatar_hash: String,
    pub custom_emoji_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCustomEmojiSlot {
    pub id: i64,
    pub slot_number: i64,
    pub remote_peer_id: RemotePeerId,
    pub set_id: i64,
    pub set_index: i64,
    pub set_name: String,
    pub set_slot_index: i64,
    pub avatar_hash: String,
    pub custom_emoji_id: String,
    /// Human-readable reason this slot cannot publish, or `None` when it is usable.
    ///
    /// The common case, and the one that named the column: the document at this slot's own physical
    /// position is claimed by a DIFFERENT slot row, so replacing it would overwrite a sibling's
    /// badge. The general rule is broader — DURABLE state that no future pass can improve on:
    ///
    /// * the target belongs to another row (or to another row AND this one — identical avatars
    ///   dedup to a single Telegram document, so a shared claim is legal and still not ours);
    /// * this row's stored `custom_emoji_id` is not a number, so there is no target at all;
    /// * the remote set is gone, which also seals the set.
    ///
    /// What they have in common is that retrying cannot help, and each retry is not free: the
    /// refresh path checks this BEFORE building the publish request, so one bad row neither drags
    /// down the other 199 healthy slots in its set nor burns an avatar download + resize + upload
    /// and the account-wide publish gate every pass.
    ///
    /// The badge itself keeps rendering (`custom_emoji_id` stays the render authority) — the avatar
    /// simply stops updating.
    ///
    /// MUST be re-read from the database on every refresh pass. There is deliberately no product
    /// -level clear action (decided 2026-07-31): the operator repairs the remote layout out of band
    /// and then clears this single row with
    /// `UPDATE custom_emoji_slot SET blocked_reason = NULL, blocked_at = NULL WHERE id = ?`.
    /// Caching this value in a service instance or report would break that escape hatch and leave
    /// destroying the whole set as the only recovery.
    pub blocked_reason: Option<String>,
    /// Unix seconds when [`Self::blocked_reason`] was written; `None` while not blocked.
    pub blocked_at: Option<i64>,
}

impl SqliteStore {
    pub async fn upsert_custom_emoji_set(
        &self,
        set_index: i64,
        set_name: &str,
    ) -> Result<StoredCustomEmojiSet, StoreError> {
        let now = now_unix_seconds();

        sqlx::query(
            r#"
            INSERT INTO custom_emoji_set (
                set_index, set_name, created_at, updated_at
            )
            VALUES (?, ?, ?, ?)
            ON CONFLICT(set_index) DO UPDATE SET
                set_name = excluded.set_name,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(set_index)
        .bind(set_name)
        .bind(now)
        .bind(now)
        .execute(self.pool())
        .await?;

        self.custom_emoji_set_by_index(set_index)
            .await?
            .ok_or(StoreError::MissingAfterWrite)
    }

    pub async fn custom_emoji_set_by_index(
        &self,
        set_index: i64,
    ) -> Result<Option<StoredCustomEmojiSet>, StoreError> {
        let row = sqlx::query(
            r#"
            SELECT id, set_index, set_name, sealed_reason, sealed_at, append_failure_count
            FROM custom_emoji_set
            WHERE set_index = ?
            "#,
        )
        .bind(set_index)
        .fetch_optional(self.pool())
        .await?;

        row.map(row_to_custom_emoji_set).transpose()
    }

    pub async fn upsert_custom_emoji_slot(
        &self,
        assignment: &CustomEmojiSlotAssignment,
    ) -> Result<StoredCustomEmojiSlot, StoreError> {
        let now = now_unix_seconds();

        sqlx::query(
            r#"
            INSERT INTO custom_emoji_slot (
                slot_number, remote_peer_id, set_id, set_slot_index,
                avatar_hash, custom_emoji_id, created_at, updated_at
            )
            VALUES (?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(remote_peer_id) DO UPDATE SET
                slot_number = excluded.slot_number,
                set_id = excluded.set_id,
                set_slot_index = excluded.set_slot_index,
                avatar_hash = excluded.avatar_hash,
                custom_emoji_id = excluded.custom_emoji_id,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(assignment.slot_number)
        .bind(assignment.remote_peer_id.0)
        .bind(assignment.set_id)
        .bind(assignment.set_slot_index)
        .bind(&assignment.avatar_hash)
        .bind(&assignment.custom_emoji_id)
        .bind(now)
        .bind(now)
        .execute(self.pool())
        .await?;

        self.custom_emoji_slot_by_remote_peer_id(assignment.remote_peer_id)
            .await?
            .ok_or(StoreError::MissingAfterWrite)
    }

    pub async fn custom_emoji_slot_by_remote_peer(
        &self,
        key: &RemotePeerKey,
    ) -> Result<Option<StoredCustomEmojiSlot>, StoreError> {
        let row = sqlx::query(
            r#"
            SELECT
                slot.id AS slot_id,
                slot.slot_number,
                slot.remote_peer_id,
                slot.set_id,
                set_pool.set_index,
                set_pool.set_name,
                slot.set_slot_index,
                slot.avatar_hash,
                slot.custom_emoji_id,
                slot.blocked_reason,
                slot.blocked_at
            FROM custom_emoji_slot slot
            JOIN custom_emoji_set set_pool ON set_pool.id = slot.set_id
            JOIN remote_peer peer ON peer.id = slot.remote_peer_id
            WHERE peer.im_type = ?
              AND peer.peer_type = ?
              AND peer.remote_id = ?
            "#,
        )
        .bind(key.im_type.as_str())
        .bind(key.peer_type.as_str())
        .bind(&key.remote_id)
        .fetch_optional(self.pool())
        .await?;

        row.map(row_to_custom_emoji_slot).transpose()
    }

    pub async fn custom_emoji_slot_by_remote_peer_id(
        &self,
        remote_peer_id: RemotePeerId,
    ) -> Result<Option<StoredCustomEmojiSlot>, StoreError> {
        let row = sqlx::query(
            r#"
            SELECT
                slot.id AS slot_id,
                slot.slot_number,
                slot.remote_peer_id,
                slot.set_id,
                set_pool.set_index,
                set_pool.set_name,
                slot.set_slot_index,
                slot.avatar_hash,
                slot.custom_emoji_id,
                slot.blocked_reason,
                slot.blocked_at
            FROM custom_emoji_slot slot
            JOIN custom_emoji_set set_pool ON set_pool.id = slot.set_id
            WHERE slot.remote_peer_id = ?
            "#,
        )
        .bind(remote_peer_id.0)
        .fetch_optional(self.pool())
        .await?;

        row.map(row_to_custom_emoji_slot).transpose()
    }

    pub async fn custom_emoji_slot_by_slot_number(
        &self,
        slot_number: i64,
    ) -> Result<Option<StoredCustomEmojiSlot>, StoreError> {
        let row = sqlx::query(
            r#"
            SELECT
                slot.id AS slot_id,
                slot.slot_number,
                slot.remote_peer_id,
                slot.set_id,
                set_pool.set_index,
                set_pool.set_name,
                slot.set_slot_index,
                slot.avatar_hash,
                slot.custom_emoji_id,
                slot.blocked_reason,
                slot.blocked_at
            FROM custom_emoji_slot slot
            JOIN custom_emoji_set set_pool ON set_pool.id = slot.set_id
            WHERE slot.slot_number = ?
            "#,
        )
        .bind(slot_number)
        .fetch_optional(self.pool())
        .await?;

        row.map(row_to_custom_emoji_slot).transpose()
    }

    /// Slot-pool availability in `[0, total_slots)`, as the TWO numbers the caller needs to tell
    /// "the pool is genuinely full" apart from "every free slot happens to sit in a sealed set".
    ///
    /// This drives DENSE, SEQUENTIAL slot allocation (slot 0,1,2,… fill set 0 before set 1), so a
    /// new set is only created once the previous one is full — instead of the old hash-scatter that
    /// spread peers thinly across many sparse sets and made nearly every peer trigger a
    /// `createStickerSet`. Candidate "first free" positions are `0` and `occupied+1`; the smallest
    /// one that is actually free and below the ceiling is the answer (the first gap, so a slot freed
    /// by a set purge is refilled before extending the pool). One query, no per-slot probing.
    ///
    /// Sealed sets are skipped by ADDING a candidate, never by filtering alone: the base candidate
    /// set is only `{0} ∪ {occupied + 1}`, so a sealed set holding free slots would filter down to
    /// NOTHING and report a full pool instead of moving on. `(set_index + 1) * capacity` — the first
    /// slot of the set AFTER a sealed one — is the candidate that lets allocation continue.
    ///
    /// `capacity` is the per-set slot capacity (`TELEGRAM_CUSTOM_EMOJI_SET_CAPACITY`); it maps a
    /// slot number to its set via `slot_number / capacity`, matching `CustomEmojiSlotPlanner`.
    pub async fn custom_emoji_slot_availability(
        &self,
        total_slots: i64,
        capacity: i64,
    ) -> Result<CustomEmojiSlotAvailability, StoreError> {
        let row = sqlx::query(
            r#"
            WITH base_candidates(n) AS (
                SELECT 0
                UNION ALL
                SELECT slot_number + 1 FROM custom_emoji_slot
            ),
            candidates(n) AS (
                SELECT n FROM base_candidates
                UNION ALL
                SELECT (set_index + 1) * ? FROM custom_emoji_set WHERE sealed_reason IS NOT NULL
            ),
            lowest_free AS (
                SELECT n FROM base_candidates c
                WHERE n >= 0 AND n < ?
                  AND NOT EXISTS (SELECT 1 FROM custom_emoji_slot s WHERE s.slot_number = c.n)
                ORDER BY n LIMIT 1
            ),
            lowest_usable AS (
                SELECT n FROM candidates c
                WHERE n >= 0 AND n < ?
                  AND NOT EXISTS (SELECT 1 FROM custom_emoji_slot s WHERE s.slot_number = c.n)
                  AND NOT EXISTS (SELECT 1 FROM custom_emoji_set p
                                  WHERE p.set_index = c.n / ? AND p.sealed_reason IS NOT NULL)
                ORDER BY n LIMIT 1
            )
            SELECT (SELECT n FROM lowest_free)   AS lowest_free,
                   (SELECT n FROM lowest_usable) AS lowest_usable
            "#,
        )
        .bind(capacity)
        .bind(total_slots)
        .bind(total_slots)
        .bind(capacity)
        .fetch_one(self.pool())
        .await?;

        Ok(CustomEmojiSlotAvailability {
            lowest_free: row.try_get("lowest_free")?,
            lowest_usable: row.try_get("lowest_usable")?,
        })
    }

    /// Close a set to further appends, recording a human-readable reason.
    ///
    /// Returns `true` IFF THIS call performed the not-sealed -> sealed transition. That boolean is
    /// the operator alert's EDGE. Sealing is otherwise a level: the same conclusion is reached again
    /// by every later peer that touches the set, because nothing on the replace path consults
    /// `sealed_reason` (`services::CustomEmojiRefreshService::slot_placement` returns an existing
    /// slot's set unconditionally) and a queued append can carry a placement it read before the seal
    /// landed. Alerting on the level would mean one notification per affected peer per pass; alerting
    /// on this edge means one per seal, and `unseal_custom_emoji_set` re-arms it.
    ///
    /// The edge comes from a CONDITIONAL update rather than a read-then-write because SQLite
    /// serialises writers, which makes `WHERE sealed_reason IS NULL` an atomic compare-and-swap: two
    /// concurrent seals of the same set cannot both report one affected row.
    ///
    /// Idempotent in effect but NOT in timestamp: re-sealing an already-sealed set overwrites the
    /// reason and `sealed_at` with the newer diagnosis, which is what an operator reading the
    /// `/emoji` panel wants (the latest reason, not the first one). That is why this is TWO
    /// statements. Detecting the edge with the conditional update ALONE would quietly turn the panel
    /// first-writer-wins, and the first writer is merely the first observation scheduled — it can
    /// bury a later, more actionable diagnosis (say, "the set is gone") behind whichever peer
    /// happened to fail first. The second statement keeps the overwrite for every later caller.
    ///
    /// Deliberately leaves `append_failure_count` alone — sealing is a consequence of failures, not
    /// an acknowledgement of them. (Vacuous today: nothing writes that counter yet, see
    /// [`StoredCustomEmojiSet::append_failure_count`].)
    pub async fn seal_custom_emoji_set(
        &self,
        set_id: i64,
        reason: &str,
    ) -> Result<bool, StoreError> {
        let now = now_unix_seconds();

        let sealed_by_this_call = sqlx::query(
            r#"
            UPDATE custom_emoji_set
            SET sealed_reason = ?, sealed_at = ?, updated_at = ?
            WHERE id = ? AND sealed_reason IS NULL
            "#,
        )
        .bind(reason)
        .bind(now)
        .bind(now)
        .bind(set_id)
        .execute(self.pool())
        .await?
        .rows_affected()
            == 1;

        if !sealed_by_this_call {
            // Already sealed (or no such set): keep the historical overwrite so `/emoji` shows the
            // latest diagnosis. Guarded by `IS NOT NULL` so a set that has been unsealed between the
            // two statements is not silently re-sealed without reporting an edge.
            sqlx::query(
                r#"
                UPDATE custom_emoji_set
                SET sealed_reason = ?, sealed_at = ?, updated_at = ?
                WHERE id = ? AND sealed_reason IS NOT NULL
                "#,
            )
            .bind(reason)
            .bind(now)
            .bind(now)
            .bind(set_id)
            .execute(self.pool())
            .await?;
        }

        Ok(sealed_by_this_call)
    }

    /// Reopen a sealed set: clears `sealed_reason` / `sealed_at` and NOTHING else.
    ///
    /// This is the operator's non-destructive escape hatch behind `/emoji unseal <set>`, and it is a
    /// release gate for the sealing feature rather than a follow-up: before it existed the only way
    /// to clear this state was `delete_custom_emoji_set`, which destroys the remote set and up to
    /// 200 slot rows.
    ///
    /// It must NOT touch Telegram, must NOT touch any slot row, and must NOT reset
    /// `append_failure_count` — that counter is cleared only by a successful append, so that
    /// "unsealed but still cannot append" stays visible instead of being masked. (That last clause
    /// is a rule for the code that will maintain the counter; nothing writes it yet, see
    /// [`StoredCustomEmojiSet::append_failure_count`].)
    pub async fn unseal_custom_emoji_set(&self, set_id: i64) -> Result<(), StoreError> {
        sqlx::query(
            r#"
            UPDATE custom_emoji_set
            SET sealed_reason = NULL, sealed_at = NULL, updated_at = ?
            WHERE id = ?
            "#,
        )
        .bind(now_unix_seconds())
        .bind(set_id)
        .execute(self.pool())
        .await?;

        Ok(())
    }

    /// Stop a slot from publishing, recording a human-readable reason. See
    /// [`StoredCustomEmojiSlot::blocked_reason`] for which conditions qualify — all of them durable.
    ///
    /// There is deliberately no `unblock_custom_emoji_slot` counterpart (decided 2026-07-31).
    /// Clearing the flag without first repairing the remote layout would simply re-block on the next
    /// pass, so the recovery procedure is out-of-band repair followed by a single-row
    /// `UPDATE custom_emoji_slot SET blocked_reason = NULL, blocked_at = NULL WHERE id = ?`.
    /// That works only as long as the refresh path re-reads the slot row every pass — do not cache
    /// it.
    pub async fn block_custom_emoji_slot(
        &self,
        slot_id: i64,
        reason: &str,
    ) -> Result<(), StoreError> {
        let now = now_unix_seconds();

        sqlx::query(
            r#"
            UPDATE custom_emoji_slot
            SET blocked_reason = ?, blocked_at = ?, updated_at = ?
            WHERE id = ?
            "#,
        )
        .bind(reason)
        .bind(now)
        .bind(now)
        .bind(slot_id)
        .execute(self.pool())
        .await?;

        Ok(())
    }

    /// Every recorded custom-emoji set, ordered by `set_index`. The `custom_emoji_set` table is the
    /// bridge's create-ledger (a row is written just before `createStickerSet`), so this is the
    /// authoritative cleanup-enumeration for the purge flow.
    pub async fn list_custom_emoji_sets(&self) -> Result<Vec<StoredCustomEmojiSet>, StoreError> {
        let rows = sqlx::query(
            r#"
            SELECT id, set_index, set_name, sealed_reason, sealed_at, append_failure_count
            FROM custom_emoji_set
            ORDER BY set_index
            "#,
        )
        .fetch_all(self.pool())
        .await?;

        rows.into_iter().map(row_to_custom_emoji_set).collect()
    }

    /// Number of avatar slots assigned within the given set (for the purge UI's per-set counts).
    pub async fn count_custom_emoji_slots_in_set(&self, set_id: i64) -> Result<i64, StoreError> {
        let count: i64 = sqlx::query_scalar(
            r#"
            SELECT COUNT(*)
            FROM custom_emoji_slot
            WHERE set_id = ?
            "#,
        )
        .bind(set_id)
        .fetch_one(self.pool())
        .await?;

        Ok(count)
    }

    /// EVERY slot row in the given set as `(set_slot_index, custom_emoji_id)`, ordered by index,
    /// UNFILTERED and UNPARSED — the raw stored text, negative indices and all.
    ///
    /// Backs the read-only `/emoji verify` reconciliation, and deliberately does NOT reuse
    /// [`Self::custom_emoji_set_prefix_ids`]. That one is LOSSY ON PURPOSE: it drops rows outside
    /// `[0, k)` and rows whose id does not parse, which is the fail-closed answer for a truncation
    /// gate (a short vector fails the caller's equality check). For a DIAGNOSTIC it is exactly
    /// backwards — it would silently erase the very damage the operator ran the command to see, and
    /// shifting the remaining rows would misreport every position after the hole.
    ///
    /// Parsing therefore happens in [`crate::services::reconcile_custom_emoji_set`], which can put a
    /// row it cannot parse into the report instead of dropping it.
    pub async fn custom_emoji_slot_layout_in_set(
        &self,
        set_id: i64,
    ) -> Result<Vec<(i64, String)>, StoreError> {
        let rows = sqlx::query(
            r#"
            SELECT set_slot_index, custom_emoji_id
            FROM custom_emoji_slot
            WHERE set_id = ?
            ORDER BY set_slot_index
            "#,
        )
        .bind(set_id)
        .fetch_all(self.pool())
        .await?;

        rows.into_iter()
            .map(|row| {
                Ok((
                    row.try_get("set_slot_index")?,
                    row.try_get("custom_emoji_id")?,
                ))
            })
            .collect()
    }

    /// The `custom_emoji_id`s this set's slots claim at indices `[0, k)`, ordered by index.
    ///
    /// Backs the truncation guard "the remote set's first `k` documents are exactly the ones this
    /// database says are there". A HOLE in the range simply yields a shorter vector, which fails the
    /// caller's equality check against `remote[..k]` — the fail-closed answer, and the reason this
    /// returns the ids rather than a count. A `COUNT(*) + MAX(set_slot_index)` shortcut cannot work:
    /// the schema has no `CHECK (set_slot_index >= 0)`, so `{-1, 1}` satisfies count 2 / max 1 just
    /// as well as `{0, 1}` does.
    pub async fn custom_emoji_set_prefix_ids(
        &self,
        set_index: i64,
        k: i64,
    ) -> Result<Vec<i64>, StoreError> {
        // Keyed by `set_index` (the pool position, which is what the publisher and the operator both
        // speak) rather than the row id, so storage identity stays inside this layer. An unknown
        // set_index yields an empty prefix, which fails the caller's equality check — fail-closed.
        let ids: Vec<String> = sqlx::query_scalar(
            r#"
            SELECT slot.custom_emoji_id
            FROM custom_emoji_slot slot
            JOIN custom_emoji_set set_pool ON set_pool.id = slot.set_id
            WHERE set_pool.set_index = ?
              AND slot.set_slot_index >= 0
              AND slot.set_slot_index < ?
            ORDER BY slot.set_slot_index
            "#,
        )
        .bind(set_index)
        .bind(k)
        .fetch_all(self.pool())
        .await?;

        // A row whose id is not a number cannot be compared positionally against a remote document
        // id. Dropping it shortens the prefix, which fails the caller's equality check — again the
        // fail-closed direction.
        Ok(ids.iter().filter_map(|id| id.trim().parse().ok()).collect())
    }

    /// Who claims `custom_emoji_id`, split into "the asking row" and "somebody else".
    ///
    /// Backs two guards with one query:
    /// * truncation — "every document in the remote tail is referenced by NO slot row". Pass
    ///   `own_slot_id = None`: a tail check has no asking row, and with no row to except, EVERY
    ///   claimant reads as `other_claimant`, which is the fail-closed direction.
    /// * replace — "the document at my position is not a sibling's". Pass the row being refreshed;
    ///   `other_claimant.is_some()` then means refusing, WHETHER OR NOT `self_claimed` is also set.
    ///
    /// The `IS` / `IS NOT` operators (not `=` / `<>`) are what make the `None` case fall out
    /// correctly instead of collapsing to NULL: SQLite's `IS` compares NULL-safely, so a NULL
    /// `own_slot_id` matches no row for `self_claimed` and excludes no row from `other_claimant`.
    ///
    /// Scope is the WHOLE table, never one set: `upsert_custom_emoji_slot`'s
    /// `ON CONFLICT(remote_peer_id) DO UPDATE SET set_id = excluded.set_id` can MOVE a row to a
    /// different set while its id still points at a document in the old one.
    ///
    /// Both halves probe the `custom_emoji_slot_idx_emoji_id` index, so a tail check is a handful of
    /// probes rather than a scan of every slot in the pool.
    ///
    /// ⚠️ INVARIANT THIS RELIES ON: `custom_emoji_slot.custom_emoji_id` is TEXT, and this matches it
    /// by EXACT string equality against `i64::to_string()`. Every writer in the tree stores the
    /// canonical decimal form (the adapter's `custom_emoji_id.to_string()` flows into
    /// `upsert_custom_emoji_slot` unchanged), so that holds today — but a row stored non-canonically
    /// (`" 777"`, `"+777"`) would be INVISIBLE here while still parsing on the read paths, which
    /// trim before parsing. A sibling's claim going unseen is precisely the overwrite this query
    /// exists to prevent, so a future writer must normalise rather than assume this can absorb it.
    /// Comparing with `CAST(TRIM(...) AS INTEGER)` instead would be leniently correct but abandons
    /// the index — a scan of every slot in the pool, per tail document.
    pub async fn custom_emoji_slot_claimants_of(
        &self,
        custom_emoji_id: i64,
        own_slot_id: Option<i64>,
    ) -> Result<CustomEmojiSlotClaimants, StoreError> {
        let emoji_id = custom_emoji_id.to_string();
        let row = sqlx::query(
            r#"
            SELECT
                EXISTS(
                    SELECT 1 FROM custom_emoji_slot
                    WHERE custom_emoji_id = ? AND id IS ?
                ) AS self_claimed,
                (
                    SELECT MIN(id) FROM custom_emoji_slot
                    WHERE custom_emoji_id = ? AND id IS NOT ?
                ) AS other_claimant
            "#,
        )
        .bind(&emoji_id)
        .bind(own_slot_id)
        .bind(&emoji_id)
        .bind(own_slot_id)
        .fetch_one(self.pool())
        .await?;

        Ok(CustomEmojiSlotClaimants {
            self_claimed: row.try_get::<i64, _>("self_claimed")? != 0,
            other_claimant: row.try_get("other_claimant")?,
        })
    }

    /// How many slots in the given set carry a `blocked_reason` (for the `/emoji` panel).
    ///
    /// Surfacing this is part of shipping the blocking state at all: a flag that stops a peer's
    /// avatar from updating and is only visible in logs would repeat the exact failure mode of the
    /// 2026-07 outage, which ran silently for 9 days.
    pub async fn count_blocked_custom_emoji_slots_in_set(
        &self,
        set_id: i64,
    ) -> Result<i64, StoreError> {
        let count: i64 = sqlx::query_scalar(
            r#"
            SELECT COUNT(*)
            FROM custom_emoji_slot
            WHERE set_id = ? AND blocked_reason IS NOT NULL
            "#,
        )
        .bind(set_id)
        .fetch_one(self.pool())
        .await?;

        Ok(count)
    }

    /// Drop a custom-emoji set and all of its slots in one transaction. The FK
    /// `custom_emoji_slot.set_id` is `ON DELETE RESTRICT`, so the children must be deleted before the
    /// parent; the transaction keeps a crash from leaving a half-deleted set behind. `remote_peer`
    /// is untouched (only the slot link is dropped).
    pub async fn delete_custom_emoji_set(&self, set_id: i64) -> Result<(), StoreError> {
        let mut tx = self.pool().begin().await?;

        sqlx::query(
            r#"
            DELETE FROM custom_emoji_slot
            WHERE set_id = ?
            "#,
        )
        .bind(set_id)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            r#"
            DELETE FROM custom_emoji_set
            WHERE id = ?
            "#,
        )
        .bind(set_id)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(())
    }
}

fn row_to_custom_emoji_set(
    row: sqlx::sqlite::SqliteRow,
) -> Result<StoredCustomEmojiSet, StoreError> {
    Ok(StoredCustomEmojiSet {
        id: row.try_get("id")?,
        set_index: row.try_get("set_index")?,
        set_name: row.try_get("set_name")?,
        sealed_reason: row.try_get("sealed_reason")?,
        sealed_at: row.try_get("sealed_at")?,
        append_failure_count: row.try_get("append_failure_count")?,
    })
}

fn row_to_custom_emoji_slot(
    row: sqlx::sqlite::SqliteRow,
) -> Result<StoredCustomEmojiSlot, StoreError> {
    Ok(StoredCustomEmojiSlot {
        id: row.try_get("slot_id")?,
        slot_number: row.try_get("slot_number")?,
        remote_peer_id: RemotePeerId(row.try_get("remote_peer_id")?),
        set_id: row.try_get("set_id")?,
        set_index: row.try_get("set_index")?,
        set_name: row.try_get("set_name")?,
        set_slot_index: row.try_get("set_slot_index")?,
        avatar_hash: row.try_get("avatar_hash")?,
        custom_emoji_id: row.try_get("custom_emoji_id")?,
        blocked_reason: row.try_get("blocked_reason")?,
        blocked_at: row.try_get("blocked_at")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ImType, PeerType, RemotePeerKey};
    use crate::store::{SqliteStore, SqliteStoreConfig, StoreError};

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    /// Two slots sharing ONE `custom_emoji_id`, against real SQLite.
    ///
    /// This is legal state, not corruption: identical avatars render to byte-identical PNGs and
    /// Telegram dedups them into a single document, so `custom_emoji_id` is deliberately non-unique
    /// (`0001_baseline_schema.sql`). The old query answered with `SELECT id ... LIMIT 1` and no
    /// `ORDER BY`, so which of the two rows came back was unspecified — and a replace that got its
    /// OWN row back would conclude the position was its own and overwrite the sibling's badge.
    ///
    /// The pure decision function is exercised elsewhere with hand-built inputs; this test exists
    /// because the defect lived in the SQL, one layer below where those inputs are made up.
    #[tokio::test]
    async fn a_document_claimed_by_two_slots_reports_both_the_self_claim_and_the_sibling() {
        let store = migrated_store().await;
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        let mut slots = Vec::new();
        for (index, suffix) in ["1001", "1002"].iter().enumerate() {
            let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, *suffix);
            let remote_peer_id = store
                .upsert_remote_peer(&peer_key, Some("twin"), None, None)
                .await
                .unwrap();
            slots.push(
                store
                    .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                        slot_number: index as i64,
                        remote_peer_id,
                        set_id: set.id,
                        set_slot_index: index as i64,
                        avatar_hash: "same-avatar".to_owned(),
                        // The SAME document, claimed by both rows.
                        custom_emoji_id: "777".to_owned(),
                    })
                    .await
                    .unwrap(),
            );
        }
        let (first, second) = (&slots[0], &slots[1]);

        // Asked from the FIRST row's point of view: it holds the document, and so does the second.
        // Both facts survive, so `plan_replace` can refuse instead of guessing.
        let from_first = store
            .custom_emoji_slot_claimants_of(777, Some(first.id))
            .await
            .unwrap();
        assert!(from_first.self_claimed);
        assert_eq!(from_first.other_claimant, Some(second.id));
        assert!(!from_first.is_unclaimed());

        // Symmetric from the second row: "somebody else" is the first one.
        let from_second = store
            .custom_emoji_slot_claimants_of(777, Some(second.id))
            .await
            .unwrap();
        assert!(from_second.self_claimed);
        assert_eq!(from_second.other_claimant, Some(first.id));

        // With NO asking row (the truncation guard), nothing is excepted: every claimant reads as
        // someone else's, which is the fail-closed answer that refuses the removal.
        let anonymous = store
            .custom_emoji_slot_claimants_of(777, None)
            .await
            .unwrap();
        assert!(!anonymous.self_claimed);
        assert_eq!(anonymous.other_claimant, Some(first.id.min(second.id)));
        assert!(!anonymous.is_unclaimed());

        // A document nobody references at all, asked both ways.
        let orphan = store
            .custom_emoji_slot_claimants_of(999, Some(first.id))
            .await
            .unwrap();
        assert!(orphan.is_unclaimed());
        assert!(
            store
                .custom_emoji_slot_claimants_of(999, None)
                .await
                .unwrap()
                .is_unclaimed()
        );
    }

    /// A document claimed ONLY by the asking row is the ordinary in-place replace, and must not be
    /// reported as a sibling's.
    #[tokio::test]
    async fn a_document_claimed_only_by_the_asking_row_reports_no_other_claimant() {
        let store = migrated_store().await;
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "2001");
        let remote_peer_id = store
            .upsert_remote_peer(&peer_key, Some("solo"), None, None)
            .await
            .unwrap();
        let slot = store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 0,
                remote_peer_id,
                set_id: set.id,
                set_slot_index: 0,
                avatar_hash: "hash".to_owned(),
                custom_emoji_id: "555".to_owned(),
            })
            .await
            .unwrap();

        let claimants = store
            .custom_emoji_slot_claimants_of(555, Some(slot.id))
            .await
            .unwrap();

        assert!(claimants.self_claimed);
        assert_eq!(claimants.other_claimant, None);
    }

    #[tokio::test]
    async fn upserts_custom_emoji_set_and_slot_for_remote_peer() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "12345");
        let remote_peer_id = store
            .upsert_remote_peer(&peer_key, Some("Alice"), None, None)
            .await
            .unwrap();
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();

        let slot = store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 12345,
                remote_peer_id,
                set_id: set.id,
                set_slot_index: 45,
                avatar_hash: "avatar-hash-1".to_owned(),
                custom_emoji_id: "emoji-1".to_owned(),
            })
            .await
            .unwrap();

        assert_eq!(slot.slot_number, 12345);
        assert_eq!(slot.remote_peer_id, remote_peer_id);
        assert_eq!(slot.set_id, set.id);
        assert_eq!(slot.set_index, 0);
        assert_eq!(slot.set_name, "teleporter_ce_0_by_bot");
        assert_eq!(slot.set_slot_index, 45);
        assert_eq!(slot.avatar_hash, "avatar-hash-1");
        assert_eq!(slot.custom_emoji_id, "emoji-1");

        let by_peer = store
            .custom_emoji_slot_by_remote_peer(&peer_key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(by_peer, slot);

        let by_number = store
            .custom_emoji_slot_by_slot_number(12345)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(by_number, slot);
    }

    #[tokio::test]
    async fn custom_emoji_slot_upsert_updates_existing_peer_slot() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "12345");
        let remote_peer_id = store
            .upsert_remote_peer(&peer_key, Some("Alice"), None, None)
            .await
            .unwrap();
        let first_set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        let second_set = store
            .upsert_custom_emoji_set(1, "teleporter_ce_1_by_bot")
            .await
            .unwrap();

        let first = store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 12345,
                remote_peer_id,
                set_id: first_set.id,
                set_slot_index: 45,
                avatar_hash: "avatar-hash-1".to_owned(),
                custom_emoji_id: "emoji-1".to_owned(),
            })
            .await
            .unwrap();
        let updated = store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 54321,
                remote_peer_id,
                set_id: second_set.id,
                set_slot_index: 21,
                avatar_hash: "avatar-hash-2".to_owned(),
                custom_emoji_id: "emoji-2".to_owned(),
            })
            .await
            .unwrap();

        assert_eq!(updated.id, first.id);
        assert_eq!(updated.slot_number, 54321);
        assert_eq!(updated.set_id, second_set.id);
        assert_eq!(updated.set_index, 1);
        assert_eq!(updated.set_slot_index, 21);
        assert_eq!(updated.avatar_hash, "avatar-hash-2");
        assert_eq!(updated.custom_emoji_id, "emoji-2");
        assert!(
            store
                .custom_emoji_slot_by_slot_number(12345)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn custom_emoji_slot_numbers_remain_unique_across_peers() {
        let store = migrated_store().await;
        let first_peer = store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "12345"),
                Some("Alice"),
                None,
                None,
            )
            .await
            .unwrap();
        let second_peer = store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "67890"),
                Some("Bob"),
                None,
                None,
            )
            .await
            .unwrap();
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();

        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 7,
                remote_peer_id: first_peer,
                set_id: set.id,
                set_slot_index: 7,
                avatar_hash: "avatar-hash-1".to_owned(),
                custom_emoji_id: "emoji-1".to_owned(),
            })
            .await
            .unwrap();
        let result = store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 7,
                remote_peer_id: second_peer,
                set_id: set.id,
                set_slot_index: 8,
                avatar_hash: "avatar-hash-2".to_owned(),
                custom_emoji_id: "emoji-2".to_owned(),
            })
            .await;

        assert!(matches!(result, Err(StoreError::Database(_))));
    }

    #[tokio::test]
    async fn custom_emoji_ids_may_be_shared_across_slots() {
        // Two peers with identical avatars dedup to ONE Telegram document → the same
        // custom_emoji_id. That must be allowed: `custom_emoji_id` is intentionally NOT unique (see
        // 0001_baseline_schema.sql); otherwise the refresh fails for any group whose members share a
        // default avatar (`UNIQUE constraint failed: custom_emoji_slot.custom_emoji_id`).
        let store = migrated_store().await;
        let first_peer = store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "12345"),
                Some("Alice"),
                None,
                None,
            )
            .await
            .unwrap();
        let second_peer = store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "67890"),
                Some("Bob"),
                None,
                None,
            )
            .await
            .unwrap();
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();

        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 7,
                remote_peer_id: first_peer,
                set_id: set.id,
                set_slot_index: 7,
                avatar_hash: "avatar-hash-1".to_owned(),
                custom_emoji_id: "shared-emoji".to_owned(),
            })
            .await
            .unwrap();
        // The second peer reusing the same custom_emoji_id now succeeds.
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 8,
                remote_peer_id: second_peer,
                set_id: set.id,
                set_slot_index: 8,
                avatar_hash: "avatar-hash-2".to_owned(),
                custom_emoji_id: "shared-emoji".to_owned(),
            })
            .await
            .unwrap();

        let first = store
            .custom_emoji_slot_by_remote_peer_id(first_peer)
            .await
            .unwrap()
            .unwrap();
        let second = store
            .custom_emoji_slot_by_remote_peer_id(second_peer)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.custom_emoji_id, "shared-emoji");
        assert_eq!(second.custom_emoji_id, "shared-emoji");
    }

    #[tokio::test]
    async fn lists_custom_emoji_sets_ordered_by_set_index() {
        let store = migrated_store().await;
        store
            .upsert_custom_emoji_set(2, "teleporter_ce_2_by_bot")
            .await
            .unwrap();
        store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        store
            .upsert_custom_emoji_set(1, "teleporter_ce_1_by_bot")
            .await
            .unwrap();

        let sets = store.list_custom_emoji_sets().await.unwrap();

        let indices: Vec<i64> = sets.iter().map(|set| set.set_index).collect();
        assert_eq!(indices, vec![0, 1, 2]);
        assert_eq!(sets[0].set_name, "teleporter_ce_0_by_bot");
    }

    #[tokio::test]
    async fn counts_custom_emoji_slots_in_set() {
        let store = migrated_store().await;
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        for (suffix, slot_number) in [("12345", 1), ("67890", 2)] {
            let remote_peer_id = store
                .upsert_remote_peer(
                    &RemotePeerKey::new(ImType::Qq, PeerType::User, suffix),
                    Some("Member"),
                    None,
                    None,
                )
                .await
                .unwrap();
            store
                .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                    slot_number,
                    remote_peer_id,
                    set_id: set.id,
                    set_slot_index: slot_number,
                    avatar_hash: format!("avatar-hash-{slot_number}"),
                    custom_emoji_id: format!("emoji-{slot_number}"),
                })
                .await
                .unwrap();
        }

        assert_eq!(
            store.count_custom_emoji_slots_in_set(set.id).await.unwrap(),
            2
        );
    }

    #[tokio::test]
    async fn deletes_custom_emoji_set_with_its_slots_and_leaves_other_sets_intact() {
        let store = migrated_store().await;
        let doomed = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        let survivor = store
            .upsert_custom_emoji_set(1, "teleporter_ce_1_by_bot")
            .await
            .unwrap();
        let doomed_peer = store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "12345"),
                Some("Alice"),
                None,
                None,
            )
            .await
            .unwrap();
        let survivor_peer = store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "67890"),
                Some("Bob"),
                None,
                None,
            )
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 1,
                remote_peer_id: doomed_peer,
                set_id: doomed.id,
                set_slot_index: 1,
                avatar_hash: "avatar-hash-1".to_owned(),
                custom_emoji_id: "emoji-1".to_owned(),
            })
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 2,
                remote_peer_id: survivor_peer,
                set_id: survivor.id,
                set_slot_index: 2,
                avatar_hash: "avatar-hash-2".to_owned(),
                custom_emoji_id: "emoji-2".to_owned(),
            })
            .await
            .unwrap();

        store.delete_custom_emoji_set(doomed.id).await.unwrap();

        // The doomed set and its slot are gone.
        assert!(store.custom_emoji_set_by_index(0).await.unwrap().is_none());
        assert_eq!(
            store
                .count_custom_emoji_slots_in_set(doomed.id)
                .await
                .unwrap(),
            0
        );
        assert!(
            store
                .custom_emoji_slot_by_slot_number(1)
                .await
                .unwrap()
                .is_none()
        );
        // The survivor set and its slot are untouched.
        let remaining = store.list_custom_emoji_sets().await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, survivor.id);
        assert!(
            store
                .custom_emoji_slot_by_slot_number(2)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn next_free_slot_is_dense_sequential_refills_gaps_and_honors_ceiling() {
        let store = migrated_store().await;
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        let occupy = async |slot_number: i64| {
            let peer_id = store
                .upsert_remote_peer(
                    &RemotePeerKey::new(ImType::Qq, PeerType::User, format!("p{slot_number}")),
                    Some("x"),
                    None,
                    None,
                )
                .await
                .unwrap();
            store
                .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                    slot_number,
                    remote_peer_id: peer_id,
                    set_id: set.id,
                    set_slot_index: slot_number,
                    avatar_hash: format!("h{slot_number}"),
                    custom_emoji_id: format!("e{slot_number}"),
                })
                .await
                .unwrap();
        };

        let usable = async |total_slots: i64| {
            store
                .custom_emoji_slot_availability(total_slots, 200)
                .await
                .unwrap()
        };

        // Empty pool -> slot 0.
        assert_eq!(usable(400).await.lowest_usable, Some(0));

        // Occupy 0,1 -> next is the dense next slot, 2.
        occupy(0).await;
        occupy(1).await;
        assert_eq!(usable(400).await.lowest_usable, Some(2));

        // Occupy 3 too (gap at 2) -> the gap is refilled first, not appended.
        occupy(3).await;
        assert_eq!(usable(400).await.lowest_usable, Some(2));

        // Ceiling 2 -> only slots 0,1 are eligible and both are taken -> pool full. With no seal in
        // play both readings agree, and `is_pool_exhausted` is the one that means "raise
        // total_slots".
        let full = usable(2).await;
        assert_eq!(full.lowest_usable, None);
        assert_eq!(full.lowest_free, None);
        assert!(full.is_pool_exhausted());
        assert!(!full.is_blocked_by_seal());
    }

    /// A sealed set must make the allocator JUMP TO THE NEXT SET, not report a full pool.
    ///
    /// This is the case a filter-only implementation gets wrong: the base candidate set is just
    /// `{0} ∪ {occupied + 1}`, so once every base candidate lands inside the sealed set, filtering
    /// leaves NOTHING and the caller sees a false `pool_exhausted` — aborting the whole refresh pass
    /// and telling the operator to raise `total_slots`, which would not help at all.
    #[tokio::test]
    async fn sealed_set_is_skipped_by_jumping_to_the_next_set_not_by_reporting_a_full_pool() {
        let store = migrated_store().await;
        let set0 = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        let occupy = async |slot_number: i64, set_id: i64| {
            let peer_id = store
                .upsert_remote_peer(
                    &RemotePeerKey::new(ImType::Qq, PeerType::User, format!("p{slot_number}")),
                    Some("x"),
                    None,
                    None,
                )
                .await
                .unwrap();
            store
                .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                    slot_number,
                    remote_peer_id: peer_id,
                    set_id,
                    set_slot_index: slot_number % 200,
                    avatar_hash: format!("h{slot_number}"),
                    custom_emoji_id: format!("e{slot_number}"),
                })
                .await
                .unwrap();
        };

        // Set 0 is only PARTLY full (slots 0,1 taken; 2..199 free) — the shape that breaks a
        // filter-only query, because the free slots are the ones inside the sealed set.
        occupy(0, set0.id).await;
        occupy(1, set0.id).await;
        store
            .seal_custom_emoji_set(set0.id, "layout drift")
            .await
            .unwrap();

        let availability = store
            .custom_emoji_slot_availability(400, 200)
            .await
            .unwrap();
        // The lowest FREE slot is still 2 — sealing does not occupy anything.
        assert_eq!(availability.lowest_free, Some(2));
        // But the lowest USABLE slot is the first slot of set 1, not 2.
        assert_eq!(availability.lowest_usable, Some(200));
        assert!(!availability.is_pool_exhausted());
        assert!(!availability.is_blocked_by_seal());

        // Unsealing restores the dense gap.
        store.unseal_custom_emoji_set(set0.id).await.unwrap();
        let availability = store
            .custom_emoji_slot_availability(400, 200)
            .await
            .unwrap();
        assert_eq!(availability.lowest_usable, Some(2));
    }

    /// The edge the operator alert hangs on: only the FIRST seal of a set reports `true`.
    ///
    /// Without this, alerting is a level — every later peer that reaches the same conclusion (and on
    /// the replace path there is nothing stopping them, since `slot_placement` never reads
    /// `sealed_reason`) would raise another notification for a set that is already closed.
    #[tokio::test]
    async fn only_the_first_seal_of_a_set_reports_the_edge() {
        let store = migrated_store().await;
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();

        assert!(
            store
                .seal_custom_emoji_set(set.id, "layout drift")
                .await
                .unwrap(),
            "the first seal is the transition"
        );
        assert!(
            !store
                .seal_custom_emoji_set(set.id, "layout drift again")
                .await
                .unwrap(),
            "the set was already closed; this is the same conclusion reached twice"
        );
    }

    /// Re-sealing still overwrites the reason with the newer diagnosis.
    ///
    /// The edge detection above is a CONDITIONAL update, and detecting the edge with that statement
    /// alone would silently make `/emoji` first-writer-wins. The first writer is only the first
    /// observation scheduled — keeping it would let an early, vaguer reason bury a later, more
    /// actionable one.
    #[tokio::test]
    async fn resealing_still_records_the_latest_reason_for_the_panel() {
        let store = migrated_store().await;
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();

        store
            .seal_custom_emoji_set(set.id, "remote layout drift: expected 87, got 187")
            .await
            .unwrap();
        store
            .seal_custom_emoji_set(set.id, "remote sticker set is gone")
            .await
            .unwrap();

        let stored = store
            .custom_emoji_set_by_index(0)
            .await
            .unwrap()
            .expect("set 0 exists");
        assert_eq!(
            stored.sealed_reason.as_deref(),
            Some("remote sticker set is gone"),
            "the panel must show the latest diagnosis, not the first"
        );
    }

    /// `/emoji unseal <set>` re-arms the edge, so a RECURRENCE is notified rather than suppressed
    /// forever. This is the property that makes a durable edge acceptable where an in-memory
    /// cooldown window would not be: nothing expires, but reopening the set clears the predicate.
    #[tokio::test]
    async fn unsealing_rearms_the_edge_so_a_recurrence_is_reported_again() {
        let store = migrated_store().await;
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();

        assert!(
            store
                .seal_custom_emoji_set(set.id, "layout drift")
                .await
                .unwrap()
        );
        store.unseal_custom_emoji_set(set.id).await.unwrap();
        assert!(
            store
                .seal_custom_emoji_set(set.id, "layout drift, again")
                .await
                .unwrap(),
            "a set that was reopened and drifted again is a NEW incident"
        );
    }

    /// The edge must hold under CONCURRENCY, not just in sequence.
    ///
    /// The two callers that can race are structurally different — an append that read its placement
    /// before the seal landed, and a replace that never takes `allocation_lock` at all — so "two
    /// concurrent seals, exactly one edge" is the actual claim, and a sequential test does not prove
    /// it. Uses a FILE database with two connections: the in-memory store used elsewhere in this
    /// module defaults to one connection, which would make the race unobservable by construction.
    #[tokio::test]
    async fn concurrent_seals_of_one_set_produce_exactly_one_edge() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edge.db");
        let store = SqliteStore::connect_with_config(
            SqliteStoreConfig::new(format!("sqlite://{}", path.display())).with_max_connections(2),
        )
        .await
        .unwrap();
        store.migrate().await.unwrap();
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();

        let (first, second) = tokio::join!(
            {
                let store = store.clone();
                async move {
                    store
                        .seal_custom_emoji_set(set.id, "drift seen by the append side")
                        .await
                        .unwrap()
                }
            },
            {
                let store = store.clone();
                async move {
                    store
                        .seal_custom_emoji_set(set.id, "drift seen by the replace side")
                        .await
                        .unwrap()
                }
            }
        );

        assert!(
            first ^ second,
            "exactly one caller may claim the transition, got ({first}, {second})"
        );
    }

    /// Free slots exist but every one sits in a sealed set: NOT the same as an exhausted pool, and
    /// the operator action is the opposite one (`/emoji unseal`, not raising `total_slots`).
    #[tokio::test]
    async fn all_free_slots_inside_sealed_sets_reads_as_blocked_not_exhausted() {
        let store = migrated_store().await;
        let set0 = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        let peer_id = store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "p0"),
                Some("x"),
                None,
                None,
            )
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 0,
                remote_peer_id: peer_id,
                set_id: set0.id,
                set_slot_index: 0,
                avatar_hash: "h0".to_owned(),
                custom_emoji_id: "e0".to_owned(),
            })
            .await
            .unwrap();
        store
            .seal_custom_emoji_set(set0.id, "layout drift")
            .await
            .unwrap();

        // Ceiling 200 == exactly one set, and that set is sealed: slot 1 is free but unusable, and
        // the next-set candidate (200) is at the ceiling so it is out of range too.
        let availability = store
            .custom_emoji_slot_availability(200, 200)
            .await
            .unwrap();
        assert_eq!(availability.lowest_free, Some(1));
        assert_eq!(availability.lowest_usable, None);
        assert!(availability.is_blocked_by_seal());
        assert!(!availability.is_pool_exhausted());
    }

    /// `total_slots` need not be a multiple of `capacity`; the next-set candidate must still respect
    /// the ceiling rather than handing out a slot past the end of the pool.
    #[tokio::test]
    async fn next_set_candidate_respects_a_ceiling_that_is_not_a_capacity_multiple() {
        let store = migrated_store().await;
        let set0 = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        store
            .seal_custom_emoji_set(set0.id, "layout drift")
            .await
            .unwrap();

        // Ceiling 150 sits INSIDE set 0. Set 0 is sealed and the next-set candidate (200) is beyond
        // the ceiling, so nothing is usable — but slot 0 is still free, so this is a seal block, not
        // an exhausted pool.
        let availability = store
            .custom_emoji_slot_availability(150, 200)
            .await
            .unwrap();
        assert_eq!(availability.lowest_free, Some(0));
        assert_eq!(availability.lowest_usable, None);
        assert!(availability.is_blocked_by_seal());
    }

    /// Two consecutive sealed sets must be stepped over, not just the first one.
    #[tokio::test]
    async fn consecutive_sealed_sets_are_all_skipped() {
        let store = migrated_store().await;
        let set0 = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        let set1 = store
            .upsert_custom_emoji_set(1, "teleporter_ce_1_by_bot")
            .await
            .unwrap();
        store
            .seal_custom_emoji_set(set0.id, "drift 0")
            .await
            .unwrap();
        store
            .seal_custom_emoji_set(set1.id, "drift 1")
            .await
            .unwrap();

        // Both set 0 (0..199) and set 1 (200..399) are sealed and entirely free; allocation must
        // land at the start of set 2.
        let availability = store
            .custom_emoji_slot_availability(600, 200)
            .await
            .unwrap();
        assert_eq!(availability.lowest_free, Some(0));
        assert_eq!(availability.lowest_usable, Some(400));
    }

    /// An ordinary set upsert must NOT clear a seal.
    ///
    /// `slot_placement` calls `upsert_custom_emoji_set` on every allocation, so an
    /// `ON CONFLICT ... DO UPDATE` that touched `sealed_reason` would silently reopen sealed sets on
    /// the next pass and quietly delete the entire append gate. `/emoji unseal` is the only clear
    /// path by design, so that has to be pinned rather than assumed from reading the SQL.
    #[tokio::test]
    async fn upserting_a_set_leaves_its_seal_and_failure_counter_alone() {
        let store = migrated_store().await;
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        store
            .seal_custom_emoji_set(set.id, "layout drift")
            .await
            .unwrap();

        let reupserted = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();

        assert_eq!(reupserted.id, set.id);
        assert_eq!(reupserted.sealed_reason.as_deref(), Some("layout drift"));
        assert!(reupserted.sealed_at.is_some());
        // And the allocator still steps over it.
        assert_eq!(
            store
                .custom_emoji_slot_availability(400, 200)
                .await
                .unwrap()
                .lowest_usable,
            Some(200),
        );
    }

    #[tokio::test]
    async fn sealing_records_a_reason_and_unsealing_clears_both_columns() {
        let store = migrated_store().await;
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        assert_eq!(set.sealed_reason, None);
        assert_eq!(set.sealed_at, None);
        assert_eq!(set.append_failure_count, 0);

        store
            .seal_custom_emoji_set(set.id, "remote layout drift: expected 87, got 187")
            .await
            .unwrap();
        let sealed = store.custom_emoji_set_by_index(0).await.unwrap().unwrap();
        assert_eq!(
            sealed.sealed_reason.as_deref(),
            Some("remote layout drift: expected 87, got 187")
        );
        assert!(sealed.sealed_at.is_some());

        store.unseal_custom_emoji_set(set.id).await.unwrap();
        let unsealed = store.custom_emoji_set_by_index(0).await.unwrap().unwrap();
        assert_eq!(unsealed.sealed_reason, None);
        assert_eq!(unsealed.sealed_at, None);
    }
}
