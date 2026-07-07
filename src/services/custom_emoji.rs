use std::collections::HashMap;
use std::future::Future;
use std::io::Cursor;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat};
use tokio::time::sleep;

use super::avatar::AvatarFetcher;
use super::hash::{FNV1A64_OFFSET_BASIS, fnv1a64_update};
use crate::domain::{Endpoint, ImType, PeerType, RemotePeerId, RemotePeerKey};
use crate::store::{
    CustomEmojiSlotAssignment, SqliteStore, StoreError, StoredCustomEmojiSet,
    StoredCustomEmojiSlot, StoredRemotePeer,
};

/// The vocabulary type of [`CustomEmojiSlotClaims::claimants_of`], re-exported so the Telegram
/// adapter — which consumes the port but must not reach into the store — can name it.
pub use crate::store::CustomEmojiSlotClaimants;

pub const TELEGRAM_CUSTOM_EMOJI_SET_CAPACITY: i64 = 200;
pub const DEFAULT_CUSTOM_EMOJI_REFRESH_LIMIT: u64 = 500;

/// A 420 FLOOD_WAIT at or above this many seconds is treated as an ACCOUNT-LEVEL throttle (e.g.
/// Telegram limiting `createStickerSet` to a multi-hour penalty) and aborts the whole refresh pass.
/// Transient per-set floods below this keep pacing through the remaining candidates.
const CUSTOM_EMOJI_ABORT_FLOOD_SECS: u32 = 300;
pub const DEFAULT_CUSTOM_EMOJI_AVATAR_SIZE: u32 = 100;

/// Delay inserted between successive custom-emoji publishes within one refresh pass. Sticker-set
/// RPCs (`createStickerSet`/`addStickerToSet`/`replaceSticker`/`uploadMedia`) are throttled far
/// more aggressively than `sendMessage`, so a back-to-back publish loop is the exact pattern that
/// drives `FLOOD_WAIT`s; the community norm for sticker mutations is ~1.5–3s spacing. Much larger
/// than the avatar HTTP loop's 100ms because that loop hits remote CDNs (no shared MTProto budget),
/// whereas every sticker RPC draws on the one account-wide flood budget. `Duration::ZERO` disables.
pub const DEFAULT_CUSTOM_EMOJI_REQUEST_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CustomEmojiSlotPlanner {
    set_capacity: i64,
}

impl CustomEmojiSlotPlanner {
    pub fn new(set_capacity: i64) -> Result<Self, CustomEmojiSlotPlanError> {
        if set_capacity <= 0 {
            return Err(CustomEmojiSlotPlanError::InvalidSetCapacity(set_capacity));
        }

        Ok(Self { set_capacity })
    }

    pub fn set_capacity(self) -> i64 {
        self.set_capacity
    }

    pub fn locate(
        self,
        slot_number: i64,
    ) -> Result<CustomEmojiSlotLocation, CustomEmojiSlotPlanError> {
        if slot_number < 0 {
            return Err(CustomEmojiSlotPlanError::NegativeSlotNumber(slot_number));
        }

        Ok(CustomEmojiSlotLocation {
            slot_number,
            set_index: slot_number / self.set_capacity,
            set_slot_index: slot_number % self.set_capacity,
        })
    }

    pub fn set_name(
        self,
        set_index: i64,
        bot_username: &str,
    ) -> Result<CustomEmojiSetName, CustomEmojiSlotPlanError> {
        if set_index < 0 {
            return Err(CustomEmojiSlotPlanError::NegativeSetIndex(set_index));
        }
        if bot_username.is_empty() {
            return Err(CustomEmojiSlotPlanError::BlankBotUsername);
        }
        if !bot_username
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(CustomEmojiSlotPlanError::InvalidBotUsername(
                bot_username.to_owned(),
            ));
        }

        Ok(CustomEmojiSetName(format!(
            "teleporter_ce_{set_index}_by_{bot_username}"
        )))
    }

    /// NOTE: superseded for slot PLACEMENT, which now uses DENSE SEQUENTIAL allocation
    /// ([`crate::store::SqliteStore::custom_emoji_slot_availability`]). This hash bucketing
    /// scattered peers across sparse sets so nearly every peer landed first-in-its-own-set and
    /// triggered a `createStickerSet` — the storm this rework fixes. Kept as a pure, tested utility.
    pub fn preferred_slot_number(
        self,
        key: &RemotePeerKey,
        total_slots: i64,
    ) -> Result<i64, CustomEmojiSlotPlanError> {
        if total_slots <= 0 {
            return Err(CustomEmojiSlotPlanError::InvalidTotalSlots(total_slots));
        }

        Ok((stable_remote_peer_hash(key) % (total_slots as u64)) as i64)
    }

    pub fn probe_slot_number(
        self,
        preferred_slot_number: i64,
        attempt: i64,
        total_slots: i64,
    ) -> Result<i64, CustomEmojiSlotPlanError> {
        if preferred_slot_number < 0 {
            return Err(CustomEmojiSlotPlanError::NegativeSlotNumber(
                preferred_slot_number,
            ));
        }
        if attempt < 0 {
            return Err(CustomEmojiSlotPlanError::NegativeProbeAttempt(attempt));
        }
        if total_slots <= 0 {
            return Err(CustomEmojiSlotPlanError::InvalidTotalSlots(total_slots));
        }

        Ok((preferred_slot_number + attempt) % total_slots)
    }
}

impl Default for CustomEmojiSlotPlanner {
    fn default() -> Self {
        Self {
            set_capacity: TELEGRAM_CUSTOM_EMOJI_SET_CAPACITY,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CustomEmojiSlotLocation {
    pub slot_number: i64,
    pub set_index: i64,
    pub set_slot_index: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEmojiSetName(pub String);

impl CustomEmojiSetName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for CustomEmojiSetName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum CustomEmojiSlotPlanError {
    #[error("custom emoji set capacity must be greater than 0: {0}")]
    InvalidSetCapacity(i64),

    #[error("custom emoji total slot count must be greater than 0: {0}")]
    InvalidTotalSlots(i64),

    #[error("custom emoji slot number cannot be negative: {0}")]
    NegativeSlotNumber(i64),

    #[error("custom emoji set index cannot be negative: {0}")]
    NegativeSetIndex(i64),

    #[error("custom emoji probe attempt cannot be negative: {0}")]
    NegativeProbeAttempt(i64),

    #[error("bot username cannot be blank for custom emoji set names")]
    BlankBotUsername,

    #[error("invalid bot username for custom emoji set names: {0}")]
    InvalidBotUsername(String),
}

fn stable_remote_peer_hash(key: &RemotePeerKey) -> u64 {
    let mut hash = FNV1A64_OFFSET_BASIS;
    hash = fnv1a64_update(hash, key.im_type.as_str().as_bytes());
    hash = fnv1a64_update(hash, b"\0");
    hash = fnv1a64_update(hash, key.peer_type.as_str().as_bytes());
    hash = fnv1a64_update(hash, b"\0");
    hash = fnv1a64_update(hash, key.remote_id.as_bytes());
    hash
}

#[derive(Debug, Clone)]
pub struct CustomEmojiRefreshService<P> {
    store: SqliteStore,
    publisher: P,
    options: CustomEmojiRefreshOptions,
    planner: CustomEmojiSlotPlanner,
    /// Serializes NEW-slot allocation account-wide (see [`Self::refresh_peer`]). Shared across the
    /// singleton per-peer trigger's cloned jobs via the `Arc`, so two senders' concurrent
    /// first-message badging cannot both claim the same dense lowest-free slot and collide on the
    /// `UNIQUE(slot_number)` index. The bulk paths are badged-only and never allocate, so they never
    /// contend it.
    allocation_lock: Arc<tokio::sync::Mutex<()>>,
}

impl<P> CustomEmojiRefreshService<P> {
    pub fn new(store: SqliteStore, publisher: P, options: CustomEmojiRefreshOptions) -> Self {
        Self {
            store,
            publisher,
            options,
            planner: CustomEmojiSlotPlanner::default(),
            allocation_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }
}

impl<P> CustomEmojiRefreshService<P>
where
    P: CustomEmojiPublisher,
{
    /// Bulk-refresh every peer with an avatar hash, CREATING badges for any that pass the
    /// surface gate — for user peers that means eagerly badging the whole roster, which is
    /// exactly the set-creation storm the lazy per-message path exists to avoid. Test-only
    /// today; do not wire to a command or periodic job without revisiting that trade-off
    /// (the periodic path is `refresh_im_type_candidates`, which never creates badges).
    pub async fn refresh_candidates(&self) -> Result<CustomEmojiRefreshReport, StoreError> {
        self.refresh_candidates_page(self.options.limit, 0).await
    }

    pub async fn refresh_candidates_page(
        &self,
        limit: u64,
        offset: u64,
    ) -> Result<CustomEmojiRefreshReport, StoreError> {
        let peers = self
            .store
            .list_remote_peers_with_avatar_hash(limit, offset)
            .await?;
        self.refresh_peers(peers).await
    }

    pub async fn refresh_endpoint_candidates(
        &self,
        endpoint: &Endpoint,
    ) -> Result<CustomEmojiRefreshReport, StoreError> {
        let peers = self
            .store
            .list_remote_peers_with_avatar_hash_for_endpoint(endpoint, self.options.limit, 0)
            .await?;
        self.refresh_peers(peers).await
    }

    /// The BULK endpoint/periodic refresh path: refreshes the avatars of peers who are ALREADY
    /// badged (have a slot), and NEVER creates new badges. New badges are created lazily by the
    /// message-triggered per-peer path ([`Self::refresh_stored_peer`]) — so only senders who actually
    /// appear in bridged messages get badged, instead of bulk-badging the whole address book (which,
    /// with a large roster, scattered hundreds of one-sticker sets and tripped Telegram's set-creation
    /// limit). A badged peer always has a slot, so this only ever refreshes, never allocates.
    pub async fn refresh_im_type_candidates(
        &self,
        im_type: ImType,
    ) -> Result<CustomEmojiRefreshReport, StoreError> {
        let peers = self
            .store
            .list_badged_remote_peers_for_im_type(im_type, self.options.limit, 0)
            .await?;
        self.refresh_peers(peers).await
    }

    async fn refresh_peers(
        &self,
        peers: Vec<StoredRemotePeer>,
    ) -> Result<CustomEmojiRefreshReport, StoreError> {
        let mut report = CustomEmojiRefreshReport {
            checked: peers.len(),
            ..CustomEmojiRefreshReport::default()
        };

        // Pace successive publishes: peers that hit the Telegram gateway need spacing, while
        // `Unchanged` (avatar hash matched) and `MissingAvatarHash` short-circuit before any RPC,
        // so pacing them would waste wall-clock on the common no-op case. `Refreshed` always hits
        // the gateway; pacing after a gateway `Failed` matters too — a persistent definite publish
        // error (e.g. a misresolved owner yielding `USER_ID_INVALID`) would otherwise fire
        // `createStickerSet` back-to-back. Two `Failed` kinds ABORT the whole pass instead of pacing
        // through every remaining candidate: a full slot pool (`pool_exhausted` — every remaining
        // peer fails identically) and an account-level 420 throttle (`retry_after_secs` above the
        // abort bound — continuing only re-feeds and re-escalates the limit, the exact 464-create
        // storm we are fixing).
        let total = peers.len();
        let mut previous_hit_gateway = false;
        for (index, peer) in peers.into_iter().enumerate() {
            if previous_hit_gateway && !self.options.request_interval.is_zero() {
                sleep(self.options.request_interval).await;
            }
            let outcome = self.refresh_peer(peer).await?;
            previous_hit_gateway = matches!(
                outcome,
                CustomEmojiRefreshOutcome::Refreshed | CustomEmojiRefreshOutcome::Failed(_)
            );
            match outcome {
                CustomEmojiRefreshOutcome::NoBadgeSurface => report.skipped_no_badge_surface += 1,
                CustomEmojiRefreshOutcome::MissingAvatarHash => report.skipped_missing_hash += 1,
                CustomEmojiRefreshOutcome::Unchanged => report.unchanged += 1,
                CustomEmojiRefreshOutcome::SlotBlocked => report.skipped_blocked_slot += 1,
                CustomEmojiRefreshOutcome::Refreshed => report.refreshed += 1,
                CustomEmojiRefreshOutcome::Failed(failure) => {
                    // `all_candidate_sets_sealed` aborts for the same reason `pool_exhausted` does:
                    // it is a pool-wide condition, so every remaining candidate would fail
                    // identically. It stays a SEPARATE flag because the operator action differs
                    // (`/emoji unseal <set>` vs raising `total_slots`).
                    let abort = failure.pool_exhausted
                        || failure.all_candidate_sets_sealed
                        || failure
                            .retry_after_secs
                            .is_some_and(|secs| secs >= CUSTOM_EMOJI_ABORT_FLOOD_SECS);
                    report.record_failure(failure);
                    if abort {
                        report.aborted_remaining = total.saturating_sub(index + 1);
                        break;
                    }
                }
            }
        }

        Ok(report)
    }

    pub async fn refresh_stored_peer(
        &self,
        peer: StoredRemotePeer,
    ) -> Result<CustomEmojiRefreshReport, StoreError> {
        let mut report = CustomEmojiRefreshReport {
            checked: 1,
            ..CustomEmojiRefreshReport::default()
        };
        match self.refresh_peer(peer).await? {
            CustomEmojiRefreshOutcome::NoBadgeSurface => report.skipped_no_badge_surface += 1,
            CustomEmojiRefreshOutcome::MissingAvatarHash => report.skipped_missing_hash += 1,
            CustomEmojiRefreshOutcome::Unchanged => report.unchanged += 1,
            CustomEmojiRefreshOutcome::SlotBlocked => report.skipped_blocked_slot += 1,
            CustomEmojiRefreshOutcome::Refreshed => report.refreshed += 1,
            // record_failure (not a bare push) so the per-peer path — where the pool ceiling is first
            // hit by lazy badging — sets the report facts that drive `operator_alerts()`.
            CustomEmojiRefreshOutcome::Failed(failure) => report.record_failure(failure),
        }
        Ok(report)
    }

    async fn refresh_peer(
        &self,
        peer: StoredRemotePeer,
    ) -> Result<CustomEmojiRefreshOutcome, StoreError> {
        // A badge is only allocated for a peer with a render surface. User peers always have one
        // (`resolve_sender_badge` renders them before every bridged message). A group peer's
        // badge renders in exactly one place — the management-chat group header — so a group
        // qualifies only while at least one of its chats is management-routed (no direct link,
        // archive-less endpoint); linked/archived groups reaching this shared path via
        // `RemotePeerRefreshJob` (the group-avatar refresh) are gated out before they consume a
        // dense-pool slot and its sticker-set RPC budget. When Telegram grows support for
        // arbitrary custom emoji as forum-topic icons, archive-routed groups gain a surface and
        // this gate should widen. Group slots allocated while a surface existed are left in place
        // if the group later gets linked: reclaiming a slot would desync the DB from the Telegram
        // sticker set, breaking the positional DB<->set claim the publisher relies on.
        if peer.key.peer_type != PeerType::User
            && !self
                .store
                .remote_peer_has_management_routed_chat(&peer.key)
                .await?
        {
            return Ok(CustomEmojiRefreshOutcome::NoBadgeSurface);
        }

        let Some(avatar_hash) = peer
            .avatar_hash
            .as_deref()
            .map(str::trim)
            .filter(|hash| !hash.is_empty())
            .map(str::to_owned)
        else {
            return Ok(CustomEmojiRefreshOutcome::MissingAvatarHash);
        };

        let existing = self
            .store
            .custom_emoji_slot_by_remote_peer_id(peer.id)
            .await?;
        if existing
            .as_ref()
            .is_some_and(|slot| slot.avatar_hash == avatar_hash)
        {
            return Ok(CustomEmojiRefreshOutcome::Unchanged);
        }

        // Serialize NEW-slot allocation: dense sequential `next_free` hands the SAME lowest-free slot
        // to every concurrent allocator, and `slot_number` is UNIQUE — so two concurrent per-peer
        // refreshes of DIFFERENT senders (two first messages) would otherwise both claim it and the
        // second `upsert_custom_emoji_slot` would violate the constraint. Hold the lock across
        // next_free -> publish -> upsert so the claim is atomic; `next_free` re-evaluates under the
        // lock (after the winner's upsert commits), so the loser takes the next slot.
        //
        // Two concurrent refreshes of the SAME peer (the lazy badge trigger has no in-flight dedup)
        // both read `existing == None` above, so the loser must RE-READ under the lock: consuming
        // its stale None would allocate a second slot, and the `ON CONFLICT(remote_peer_id)` upsert
        // would silently MOVE the row there — the old slot becomes a DB hole whose position in the
        // Telegram set still holds the winner's sticker, permanently misaligning that slot's next
        // owner. A matching avatar hash after the re-read is the other job's finished work
        // (Unchanged); a mismatch downgrades to the in-place reuse path below.
        //
        // The reuse path (an existing slot) allocates nothing and takes no lock; publishes are
        // already serialized account-wide by the publisher gate, so holding across the RPC adds no
        // new blocking.
        let (existing, _alloc_guard) = match existing {
            // B5 — two refreshes of the SAME peer can both reach the reuse path (the lazy badge
            // trigger has no in-flight dedup, and the bulk pass spawns its own service instance), so
            // the loser can carry a stale `custom_emoji_id` into a replace whose target the winner
            // has already swapped. Before the layout gate that race was masked: resolving the stale
            // id failed the RPC before the publish lock was even taken. The rewrite removed that
            // round trip, which makes it live.
            //
            // It is deliberately NOT closed by re-reading here. Nothing awaits between the read
            // above and `publish_custom_emoji` below on this path (unlike the allocation path, which
            // parks on `allocation_lock` first), so a second read would return the same row it just
            // returned. The window that matters opens INSIDE the publisher — avatar fetch, PNG
            // render, then the account-wide gate in `SerializedCustomEmojiAssetPublisher`, which the
            // winner may hold for a whole flood backoff — and no read on this side of that gate can
            // cover it.
            //
            // It is closed by TWO things downstream, and both are needed:
            //  * the winner's publish permit is held until its `upsert_custom_emoji_slot` commits
            //    (`CustomEmojiPublishGuard`), so a loser entering the gate always sees a database
            //    that already records the winner's document rather than a position that looks
            //    unclaimed;
            //  * `plan_replace`, under the gateway's publish lock, then compares that claim against
            //    this row's id and returns `Retry` (never `Block`) because our own row has moved on.
            // Without the first, the second is judging a world that has not finished changing. Do
            // not "restore" a re-read here believing it protects anything; it does not.
            Some(slot) => (Some(slot), None),
            None => {
                let guard = self.allocation_lock.lock().await;
                let current = self
                    .store
                    .custom_emoji_slot_by_remote_peer_id(peer.id)
                    .await?;
                if current
                    .as_ref()
                    .is_some_and(|slot| slot.avatar_hash == avatar_hash)
                {
                    return Ok(CustomEmojiRefreshOutcome::Unchanged);
                }
                (current, Some(guard))
            }
        };

        // BLOCKED-SLOT GATE — must stay BEFORE the publish request is built.
        //
        // A blocked slot is one the publisher already refused over DURABLE state and recorded: its
        // position holds a sibling's document, or its stored id is not a number, or the remote set
        // is gone (see `StoredCustomEmojiSlot::blocked_reason`). Skipping here rather than
        // downstream is the whole point of the flag — one bad row must not drag down the other 199
        // healthy slots in its set, and it must not burn an avatar download + Lanczos3 resize +
        // upload, plus a turn at the account-wide publish gate, on every single pass for a publish
        // that is guaranteed to be refused.
        //
        // The peer keeps its badge (`custom_emoji_id` stays the render authority); only the avatar
        // stops updating.
        //
        // This reads `blocked_reason` from the row FETCHED THIS PASS and must keep doing so. There
        // is deliberately no `/emoji unblock` (see the task's prd.md): the operator repairs the
        // remote layout out of band and then clears this one row with a single UPDATE, which only
        // works because nothing caches the flag.
        if let Some(slot) = existing.as_ref()
            && let Some(reason) = slot.blocked_reason.as_deref()
        {
            log::warn!(
                "custom emoji slot {} (set {}, index {}) for peer#{} is BLOCKED: {reason}; skipping \
                 refresh until the remote layout is repaired and the flag cleared",
                slot.slot_number,
                slot.set_index,
                slot.set_slot_index,
                peer.id.0,
            );
            return Ok(CustomEmojiRefreshOutcome::SlotBlocked);
        }

        let placement = match self.slot_placement(&peer, existing.as_ref()).await? {
            Ok(placement) => placement,
            Err(failure) => return Ok(CustomEmojiRefreshOutcome::Failed(failure)),
        };

        let publish_request = CustomEmojiPublishRequest {
            remote_peer: peer.clone(),
            avatar_hash: avatar_hash.clone(),
            slot_number: placement.slot_number,
            set_id: placement.set_id,
            set_index: placement.set_index,
            set_name: placement.set_name.clone(),
            set_slot_index: placement.set_slot_index,
            existing_custom_emoji_id: existing.as_ref().map(|slot| slot.custom_emoji_id.clone()),
            own_slot_id: existing.as_ref().map(|slot| slot.id),
        };
        let receipt = match self.publisher.publish_custom_emoji(publish_request).await {
            Ok(receipt) => receipt,
            Err(error) => {
                // A blocked replace is ROW-scoped: this row can never succeed as it stands, but the
                // set itself is usually fine and must stay appendable for its other 199 slots.
                // Record it on the row so the pre-publish gate skips this peer from now on instead
                // of burning a download + render + upload every pass on a refusal.
                //
                // The two flags below are checked INDEPENDENTLY, not as an either/or. A replace
                // against a set that no longer exists is genuinely both: block the row AND seal the
                // set. Collapsing them into a match would silently drop one conclusion — which is
                // what the publisher boundary used to do, leaving the peer to retry forever against
                // a set it had just sealed.
                if error.replace_blocked
                    && let Some(slot_id) = existing.as_ref().map(|slot| slot.id)
                {
                    self.store
                        .block_custom_emoji_slot(slot_id, &error.message)
                        .await?;
                    log::error!(
                        "custom emoji slot {} (set {}, index {}) BLOCKED for peer#{}: {}; its badge \
                         still renders but the avatar will not update until the remote layout is \
                         repaired and the flag cleared",
                        placement.slot_number,
                        placement.set_index,
                        placement.set_slot_index,
                        peer.id.0,
                        error.message,
                    );
                }
                // Layout drift is a conclusion about durable state, not a transient failure: the
                // publisher proved the remote set is not shaped the way the database says. SEAL the
                // set so nothing appends to it again, and let the allocator move to the next one.
                //
                // Retrying instead is what turned the 2026-07 pointer error into a 9-day outage:
                // the same blocked slot number was handed out forever because a failed publish
                // writes no row.
                //
                // The store reports whether THIS call closed the set. Only that edge is carried to
                // the operator alert: sealing does not stop the slots already recorded inside the
                // set from refreshing (see `TelegramCustomEmojiGatewayError::set_missing_for_replace`
                // and `slot_placement`, which returns an existing slot's set without consulting
                // `sealed_reason`), and a queued append can arrive with a placement it read before
                // the seal landed. Alerting on the state instead of the transition would mean one
                // notification per affected peer per pass.
                let mut sealed_set_index = None;
                if error.layout_drift {
                    let sealed_now = self
                        .store
                        .seal_custom_emoji_set(placement.set_id, &error.message)
                        .await?;
                    if sealed_now {
                        sealed_set_index = Some(placement.set_index);
                    }
                    // Logged unconditionally, edge or not: this line is the record that a publish was
                    // refused for THIS peer, which is true on every pass regardless of who first
                    // closed the set.
                    log::error!(
                        "custom emoji set {} (index {}) SEALED after a layout check refused the \
                         publish for peer#{}: {}; no new slots will be allocated there until \
                         `/emoji unseal {}`",
                        placement.set_name,
                        placement.set_index,
                        peer.id.0,
                        error.message,
                        placement.set_index,
                    );
                }
                // Carry a 420 retry-after through so the pass can abort on an account-level throttle.
                return Ok(CustomEmojiRefreshOutcome::Failed(
                    CustomEmojiRefreshFailure {
                        remote_peer_id: peer.id,
                        message: error.message,
                        retry_after_secs: error.retry_after_secs,
                        pool_exhausted: false,
                        all_candidate_sets_sealed: false,
                        sealed_set_index,
                    },
                ));
            }
        };
        // The FOURTH exit that can leave the remote set changed with nothing recorded (the other
        // three are the read-back refusals inside the gateway). The publish SUCCEEDED — a document
        // exists — but the receipt does not name it, so there is nothing to upsert and the row is
        // never written. The permit is dropped explicitly below rather than at the end of the
        // statement, matching the destructured success path: the guard's lifetime is written down,
        // not left to drop order.
        //
        // Unreachable with the real gateway today, which returns `i64::to_string()` of an id its
        // post-condition just proved; the check guards the trait boundary (fakes, future
        // publishers). If it ever fires, the stranded document is reclaimed by the append path's
        // truncation self-heal on a later pass, since nothing here seals the set.
        if receipt.custom_emoji_id.trim().is_empty() {
            drop(receipt);
            return Ok(CustomEmojiRefreshOutcome::Failed(
                CustomEmojiRefreshFailure::message(
                    peer.id,
                    "custom emoji publisher returned a blank custom emoji id",
                ),
            ));
        }
        // Destructured rather than field-accessed so the permit's lifetime is written down instead of
        // being an accident of drop order: it stays alive until the `drop` below, which is AFTER the
        // slot row commits. Releasing it any earlier reopens race B5 — a second refresh of this peer
        // would take the gate while the remote set already holds the new document and the database
        // still names the old one, and would read that as an unclaimed position to heal.
        let CustomEmojiPublishReceipt {
            custom_emoji_id,
            publish_guard,
        } = receipt;

        self.store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: placement.slot_number,
                remote_peer_id: peer.id,
                set_id: placement.set_id,
                set_slot_index: placement.set_slot_index,
                avatar_hash,
                custom_emoji_id,
            })
            .await?;
        // Remote mutation and database record are now both durable; the next publish may proceed.
        drop(publish_guard);

        Ok(CustomEmojiRefreshOutcome::Refreshed)
    }

    async fn slot_placement(
        &self,
        peer: &StoredRemotePeer,
        existing: Option<&StoredCustomEmojiSlot>,
    ) -> Result<Result<CustomEmojiSlotPlacement, CustomEmojiRefreshFailure>, StoreError> {
        if let Some(slot) = existing {
            return Ok(Ok(CustomEmojiSlotPlacement {
                slot_number: slot.slot_number,
                set_id: slot.set_id,
                set_index: slot.set_index,
                set_name: slot.set_name.clone(),
                set_slot_index: slot.set_slot_index,
            }));
        }

        // DENSE, SEQUENTIAL allocation: take the lowest free slot, so slots fill set 0 fully before
        // set 1 — only the first peer of each set triggers `createStickerSet`, the rest append. (The
        // old hash-scatter spread peers thinly so nearly every peer landed first-in-its-own-set and
        // hammered `createStickerSet`.)
        //
        // Two readings, not one: "no slot available" has two causes needing OPPOSITE operator
        // actions. A genuinely full pool aborts the pass (every remaining candidate would fail
        // identically) and asks for a bigger `total_slots`; free-but-all-sealed asks for
        // `/emoji unseal <set>` instead, and raising `total_slots` would not help at all.
        let availability = self
            .store
            .custom_emoji_slot_availability(self.options.total_slots, self.planner.set_capacity())
            .await?;
        let Some(slot_number) = availability.lowest_usable else {
            return Ok(Err(if availability.is_pool_exhausted() {
                CustomEmojiRefreshFailure::pool_exhausted(peer.id, self.options.total_slots)
            } else {
                CustomEmojiRefreshFailure::all_candidate_sets_sealed(peer.id)
            }));
        };

        let location = match self.planner.locate(slot_number) {
            Ok(location) => location,
            Err(error) => return Ok(Err(custom_emoji_refresh_failure(peer.id, error))),
        };
        let set_name = match self
            .planner
            .set_name(location.set_index, &self.options.bot_username)
        {
            Ok(set_name) => set_name.to_string(),
            Err(error) => return Ok(Err(custom_emoji_refresh_failure(peer.id, error))),
        };
        let set = self
            .store
            .upsert_custom_emoji_set(location.set_index, &set_name)
            .await?;

        Ok(Ok(CustomEmojiSlotPlacement {
            slot_number,
            set_id: set.id,
            set_index: set.set_index,
            set_name: set.set_name,
            set_slot_index: location.set_slot_index,
        }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEmojiRefreshOptions {
    pub bot_username: String,
    pub total_slots: i64,
    pub limit: u64,
    /// Delay inserted between successive publishes within one refresh pass (see
    /// [`DEFAULT_CUSTOM_EMOJI_REQUEST_INTERVAL`]). `Duration::ZERO` disables pacing.
    pub request_interval: Duration,
}

impl CustomEmojiRefreshOptions {
    pub fn new(
        bot_username: impl Into<String>,
        total_slots: i64,
    ) -> Result<Self, CustomEmojiRefreshOptionsError> {
        let bot_username = bot_username.into();
        let planner = CustomEmojiSlotPlanner::default();

        if total_slots <= 0 {
            return Err(CustomEmojiRefreshOptionsError::InvalidTotalSlots(
                total_slots,
            ));
        }
        planner
            .set_name(0, &bot_username)
            .map_err(CustomEmojiRefreshOptionsError::InvalidBotUsername)?;

        Ok(Self {
            bot_username,
            total_slots,
            limit: DEFAULT_CUSTOM_EMOJI_REFRESH_LIMIT,
            request_interval: DEFAULT_CUSTOM_EMOJI_REQUEST_INTERVAL,
        })
    }

    pub fn with_limit(mut self, limit: u64) -> Result<Self, CustomEmojiRefreshOptionsError> {
        if limit == 0 {
            return Err(CustomEmojiRefreshOptionsError::ZeroLimit);
        }
        self.limit = limit;
        Ok(self)
    }

    /// Override the inter-publish delay. `Duration::ZERO` disables pacing (used by unit tests so
    /// they do not block on real time).
    pub fn with_request_interval(mut self, request_interval: Duration) -> Self {
        self.request_interval = request_interval;
        self
    }
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum CustomEmojiRefreshOptionsError {
    #[error("custom emoji refresh total slots must be greater than 0: {0}")]
    InvalidTotalSlots(i64),

    #[error("custom emoji refresh bot username is invalid: {0}")]
    InvalidBotUsername(#[from] CustomEmojiSlotPlanError),

    #[error("custom emoji refresh limit must be greater than 0")]
    ZeroLimit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEmojiPublishRequest {
    pub remote_peer: StoredRemotePeer,
    pub avatar_hash: String,
    pub slot_number: i64,
    pub set_id: i64,
    pub set_index: i64,
    pub set_name: String,
    pub set_slot_index: i64,
    pub existing_custom_emoji_id: Option<String>,
    /// Database row id of the slot being refreshed, or `None` when this publish is ALLOCATING a new
    /// slot (no row exists yet).
    ///
    /// Carried so a replace can tell "the document at my position is mine" from "it is a sibling's".
    /// Without it the two collapse, and the ordinary in-place replace — every already-badged peer,
    /// every refresh — would be misread as a concurrent-update retry.
    pub own_slot_id: Option<i64>,
}

/// A successful publish, plus the account-wide publish permit that produced it.
///
/// Deliberately NOT `Clone`/`PartialEq`: the guard is a capability, and duplicating or comparing it
/// would defeat the point.
#[derive(Debug)]
pub struct CustomEmojiPublishReceipt {
    pub custom_emoji_id: String,
    /// Held-open account-wide publish permit — see [`CustomEmojiPublishGuard`]. `None` from
    /// publishers that are not gated (test fakes, `NoCustomEmojiPublisher`); the caller's contract
    /// is the same either way: keep it alive until the slot row is written.
    pub publish_guard: Option<CustomEmojiPublishGuard>,
}

impl CustomEmojiPublishReceipt {
    /// An ungated receipt. The gate decorator attaches its permit with [`Self::with_publish_guard`].
    pub fn new(custom_emoji_id: impl Into<String>) -> Self {
        Self {
            custom_emoji_id: custom_emoji_id.into(),
            publish_guard: None,
        }
    }

    pub fn with_publish_guard(mut self, guard: CustomEmojiPublishGuard) -> Self {
        self.publish_guard = Some(guard);
        self
    }
}

/// The account-wide publish permit, extended past the RPC so it also covers the caller's database
/// finalize.
///
/// WHY IT LEAVES THE PUBLISHER AT ALL (race B5). A refresh reads its slot row, publishes
/// `old -> new`, and only then writes the new id. If the permit is released when the RPC returns,
/// a second refresh of the SAME peer — the lazy badge trigger has no in-flight dedup, and the bulk
/// pass builds its own service instance — can take the gate inside that window carrying the stale
/// `old`. Under the gateway's publish lock it then sees the winner's document at its own index with
/// NOBODY claiming it (the winner's row is not written yet), reads that as a lost write to heal, and
/// replaces again. The two upserts land in either order, and the losing one leaves the database
/// pointing at a document the remote set no longer holds: the dangling pointer this whole campaign
/// exists to remove.
///
/// Extending the permit to cover the upsert closes it, because it makes "published" and "recorded"
/// one indivisible step from the next publisher's point of view: whatever the second refresh reads
/// under the gate, the first refresh's row is already committed, so the claim check resolves to
/// `Retry` instead of to a phantom lost write.
///
/// It must be THIS permit and not the refresh service's `allocation_lock`: the allocation lock is
/// per-service-instance, and the bulk pass constructs its own instance (`app/effects.rs`,
/// `services/refresh.rs`), so two instances would serialize against nothing. The publish gate is
/// shared by construction — one decorator, cloned as an `Arc<dyn CustomEmojiPublisher>` into every
/// trigger.
///
/// ⚠️ CONTRACT: hold ONE at a time, and never await another publish while holding one. The gate has
/// a single permit account-wide, so a scope that keeps two receipts alive across a second publish
/// waits on a permit it is itself holding — a self-deadlock, not a slowdown. `refresh_peer` obeys
/// this by construction: publish, write the row, drop. Anything that wants to fan publishes out has
/// to do it on separate tasks that each drop their receipt.
#[derive(Debug)]
pub struct CustomEmojiPublishGuard {
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl CustomEmojiPublishGuard {
    fn new(permit: tokio::sync::OwnedSemaphorePermit) -> Self {
        Self { _permit: permit }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEmojiPublishError {
    pub message: String,
    /// Server-mandated wait (seconds) when the publish failed on a Telegram 420 FLOOD_WAIT, so the
    /// refresh pass can abort on an account-level throttle instead of hammering it. `None` otherwise.
    pub retry_after_secs: Option<u32>,
    /// The set's actual layout contradicts what the database says. The service seals the set on
    /// this so nothing appends to it again until an operator looks; every other failure is simply
    /// retried next pass.
    ///
    /// IT DOES NOT MEAN "no remote mutation happened". The publisher's mutating RPCs succeed first
    /// and are judged by a read-back afterwards, and a failed read-back raises this — so an append,
    /// a replace or a partially completed truncation may already be durable on Telegram when this
    /// arrives. See `TelegramCustomEmojiGatewayError::layout_drift` for the enumerated paths and
    /// for why a document stranded that way is not reclaimed until `/emoji unseal <set>`.
    ///
    /// A typed flag rather than a substring of `message`: sealing is one-way and capacity
    /// -destroying, so a transient error must never be able to trigger it by wording alone.
    pub layout_drift: bool,
    /// This ROW cannot publish as it stands, over durable state the publisher already diagnosed
    /// (its position holds another slot's document, its stored id is not a number, or the set is
    /// gone). The service records `blocked_reason` on that row.
    ///
    /// Independent of [`Self::layout_drift`], not an alternative to it: a replace against a set
    /// that no longer exists sets BOTH, and each is acted on separately. Whoever translates a
    /// gateway error into this type must copy the flags rather than classify them into one.
    pub replace_blocked: bool,
}

impl CustomEmojiPublishError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry_after_secs: None,
            layout_drift: false,
            replace_blocked: false,
        }
    }

    /// A publish failure carrying a 420 retry-after (account-level throttle signal).
    pub fn rate_limited(message: impl Into<String>, retry_after_secs: u32) -> Self {
        Self {
            message: message.into(),
            retry_after_secs: Some(retry_after_secs),
            layout_drift: false,
            replace_blocked: false,
        }
    }

    /// The remote layout contradicts the database; the set must be sealed rather than appended to.
    pub fn layout_drift(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry_after_secs: None,
            layout_drift: true,
            replace_blocked: false,
        }
    }

    /// This slot's position holds another slot's document; the ROW must be blocked, not the set.
    pub fn replace_blocked(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry_after_secs: None,
            layout_drift: false,
            replace_blocked: true,
        }
    }
}

/// A read-only failure from the slot-claims port.
///
/// Deliberately its own type and NEVER convertible into a layout-drift conclusion: a database read
/// failing says nothing about the remote set's shape, and sealing on it would destroy capacity over
/// a transient local problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEmojiSlotClaimsError {
    pub message: String,
}

impl CustomEmojiSlotClaimsError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for CustomEmojiSlotClaimsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

/// The two database facts a tail-truncation decision needs, as a NARROW read-only port.
///
/// Defined here (services) and implemented over the store, so the Telegram adapter can consult it
/// without depending on `SqliteStore` or on SQL. It is a port, not a store handle: two methods, both
/// reads, no writes — the adapter cannot use it to mutate business state.
///
/// Why the adapter needs it at all: truncation must decide and act inside ONE hold of the publish
/// lock. The remote snapshot, these two reads, the pure decision, the removals and the append all
/// have to see the same world; handing the facts in beforehand would make them stale by the time the
/// lock is taken, and the candidate ids do not even exist until the snapshot is read under it.
pub trait CustomEmojiSlotClaims: Send + Sync {
    /// `custom_emoji_id`s claimed by this set's slots at indices `[0, k)`, ordered by index.
    ///
    /// Keyed by `set_index` — the pool position, which is what the publisher already carries — so
    /// database row ids never reach the adapter.
    fn set_prefix_ids<'a>(
        &'a self,
        set_index: i64,
        k: i64,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<i64>, CustomEmojiSlotClaimsError>> + Send + 'a>>;

    /// Who claims `custom_emoji_id`, split into "the asking row" and "somebody else".
    ///
    /// `own_slot_id` is the row asking, or `None` when the caller has no row of its own (the
    /// truncation guard). It is a parameter rather than something the caller filters afterwards
    /// because a document can be claimed by SEVERAL rows at once — `custom_emoji_id` is non-unique
    /// by design — so an `Option<i64>` answer cannot say "mine and a sibling's" and would let a
    /// replace overwrite the sibling's badge. See [`CustomEmojiSlotClaimants`].
    fn claimants_of<'a>(
        &'a self,
        custom_emoji_id: i64,
        own_slot_id: Option<i64>,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CustomEmojiSlotClaimants, CustomEmojiSlotClaimsError>>
                + Send
                + 'a,
        >,
    >;
}

impl<T> CustomEmojiSlotClaims for Arc<T>
where
    T: CustomEmojiSlotClaims + ?Sized,
{
    fn set_prefix_ids<'a>(
        &'a self,
        set_index: i64,
        k: i64,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<i64>, CustomEmojiSlotClaimsError>> + Send + 'a>>
    {
        self.as_ref().set_prefix_ids(set_index, k)
    }

    fn claimants_of<'a>(
        &'a self,
        custom_emoji_id: i64,
        own_slot_id: Option<i64>,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CustomEmojiSlotClaimants, CustomEmojiSlotClaimsError>>
                + Send
                + 'a,
        >,
    > {
        self.as_ref().claimants_of(custom_emoji_id, own_slot_id)
    }
}

impl CustomEmojiSlotClaims for SqliteStore {
    fn set_prefix_ids<'a>(
        &'a self,
        set_index: i64,
        k: i64,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<i64>, CustomEmojiSlotClaimsError>> + Send + 'a>>
    {
        Box::pin(async move {
            self.custom_emoji_set_prefix_ids(set_index, k)
                .await
                .map_err(|error| CustomEmojiSlotClaimsError::new(error.to_string()))
        })
    }

    fn claimants_of<'a>(
        &'a self,
        custom_emoji_id: i64,
        own_slot_id: Option<i64>,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CustomEmojiSlotClaimants, CustomEmojiSlotClaimsError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.custom_emoji_slot_claimants_of(custom_emoji_id, own_slot_id)
                .await
                .map_err(|error| CustomEmojiSlotClaimsError::new(error.to_string()))
        })
    }
}

pub trait CustomEmojiPublisher: Send + Sync {
    fn publish_custom_emoji<'a>(
        &'a self,
        request: CustomEmojiPublishRequest,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CustomEmojiPublishReceipt, CustomEmojiPublishError>>
                + Send
                + 'a,
        >,
    >;
}

impl<T> CustomEmojiPublisher for Arc<T>
where
    T: CustomEmojiPublisher + ?Sized,
{
    fn publish_custom_emoji<'a>(
        &'a self,
        request: CustomEmojiPublishRequest,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CustomEmojiPublishReceipt, CustomEmojiPublishError>>
                + Send
                + 'a,
        >,
    > {
        self.as_ref().publish_custom_emoji(request)
    }
}

#[derive(Debug, Clone)]
pub struct AvatarCustomEmojiPublisher<F, P> {
    avatar_fetcher: F,
    avatar_renderer: CustomEmojiAvatarRenderer,
    asset_publisher: P,
}

impl<F, P> AvatarCustomEmojiPublisher<F, P> {
    pub fn new(avatar_fetcher: F, asset_publisher: P) -> Self {
        Self {
            avatar_fetcher,
            avatar_renderer: CustomEmojiAvatarRenderer::default(),
            asset_publisher,
        }
    }

    pub fn with_avatar_renderer(mut self, avatar_renderer: CustomEmojiAvatarRenderer) -> Self {
        self.avatar_renderer = avatar_renderer;
        self
    }
}

impl<F, P> CustomEmojiPublisher for AvatarCustomEmojiPublisher<F, P>
where
    F: AvatarFetcher,
    P: CustomEmojiAssetPublisher,
{
    fn publish_custom_emoji<'a>(
        &'a self,
        request: CustomEmojiPublishRequest,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CustomEmojiPublishReceipt, CustomEmojiPublishError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let avatar_url = request
                .remote_peer
                .avatar_url
                .as_deref()
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .ok_or_else(|| CustomEmojiPublishError::new("remote peer has no avatar URL"))?;
            let avatar_bytes =
                self.avatar_fetcher
                    .fetch_avatar(avatar_url)
                    .await
                    .map_err(|error| {
                        CustomEmojiPublishError::new(format!(
                            "failed to fetch avatar: {}",
                            error.message
                        ))
                    })?;
            let avatar = self
                .avatar_renderer
                .render_png_blocking(avatar_bytes)
                .await
                .map_err(|error| CustomEmojiPublishError::new(error.to_string()))?;

            self.asset_publisher
                .publish_custom_emoji_asset(CustomEmojiAssetPublishRequest { request, avatar })
                .await
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CustomEmojiAvatarRenderer {
    size: u32,
}

impl CustomEmojiAvatarRenderer {
    pub fn new(size: u32) -> Result<Self, CustomEmojiAvatarRenderError> {
        if size == 0 {
            return Err(CustomEmojiAvatarRenderError::ZeroSize);
        }

        Ok(Self { size })
    }

    pub fn size(self) -> u32 {
        self.size
    }

    pub fn render_png(
        self,
        input: &[u8],
    ) -> Result<CustomEmojiAvatarAsset, CustomEmojiAvatarRenderError> {
        // Decode the fetched (untrusted) avatar with explicit pixel/alloc limits. The HTTP fetch is
        // already byte-bounded (SSRF + max_bytes hardening), but a small file can still decode to a
        // huge bitmap; the limits make that fail rather than OOM.
        let image = crate::services::transcode::decode_image_within_limits(input)?;
        let rgba = image.to_rgba8();
        let side = rgba.width().min(rgba.height());
        if side == 0 {
            return Err(CustomEmojiAvatarRenderError::EmptyImage);
        }
        let x = (rgba.width() - side) / 2;
        let y = (rgba.height() - side) / 2;
        let cropped = image::imageops::crop_imm(&rgba, x, y, side, side).to_image();
        let resized = image::imageops::resize(&cropped, self.size, self.size, FilterType::Lanczos3);

        let mut cursor = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(resized).write_to(&mut cursor, ImageFormat::Png)?;

        Ok(CustomEmojiAvatarAsset {
            bytes: cursor.into_inner(),
            width: self.size,
            height: self.size,
            mime_type: "image/png",
        })
    }

    /// Async wrapper around [`Self::render_png`] that runs the CPU-bound decode/crop/resize/encode
    /// on the blocking pool, so an avatar refresh never stalls an async worker thread. Takes
    /// ownership because `spawn_blocking` needs a `'static` closure; the
    /// renderer is `Copy`.
    pub async fn render_png_blocking(
        self,
        input: Vec<u8>,
    ) -> Result<CustomEmojiAvatarAsset, CustomEmojiAvatarRenderError> {
        match tokio::task::spawn_blocking(move || self.render_png(&input)).await {
            Ok(result) => result,
            Err(_join_error) => Err(CustomEmojiAvatarRenderError::Panicked),
        }
    }
}

impl Default for CustomEmojiAvatarRenderer {
    fn default() -> Self {
        Self {
            size: DEFAULT_CUSTOM_EMOJI_AVATAR_SIZE,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CustomEmojiAvatarRenderError {
    #[error("custom emoji avatar size must be greater than 0")]
    ZeroSize,

    #[error("custom emoji avatar image is empty")]
    EmptyImage,

    #[error("failed to process custom emoji avatar image: {0}")]
    Image(#[from] image::ImageError),

    #[error("custom emoji avatar render task panicked or was cancelled")]
    Panicked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEmojiAvatarAsset {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub mime_type: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEmojiAssetPublishRequest {
    pub request: CustomEmojiPublishRequest,
    pub avatar: CustomEmojiAvatarAsset,
}

pub trait CustomEmojiAssetPublisher: Send + Sync {
    fn publish_custom_emoji_asset<'a>(
        &'a self,
        request: CustomEmojiAssetPublishRequest,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CustomEmojiPublishReceipt, CustomEmojiPublishError>>
                + Send
                + 'a,
        >,
    >;
}

/// Account-wide serialization gate for custom-emoji asset publishing. Telegram's sticker-set RPCs
/// draw on a single per-account flood budget, so running them concurrently buys nothing (the
/// gateway's `publish_lock` already serializes the per-set mutate+readback) and only adds flood
/// pressure. This decorator forces the upload + create/add/replace of EVERY publish — across all
/// three refresh triggers (per-connect, periodic, message-driven) — through a single permit.
///
/// It must be the same instance everywhere, which it is by construction: the bridge builds one
/// `Arc<dyn CustomEmojiPublisher>` wrapping this decorator and clones that `Arc` into each trigger,
/// so the one `Semaphore` inside is shared. The (latency-insensitive) avatar HTTP fetch + PNG
/// render stay OUTSIDE the gate — they live in the outer [`AvatarCustomEmojiPublisher`], so a slow
/// avatar download for one peer does not block another peer's sticker upload.
///
/// The permit is deliberately held across the inner publish's flood-wait backoff (a 420 retry can
/// sleep up to `CUSTOM_EMOJI_MAX_FLOOD_WAIT_SECS` per attempt). That serializes ALL custom-emoji
/// publishing through the flood rather than letting queued publishes pile into the same
/// account-wide flood and prolong it — when Telegram is throttling sticker ops, the right move is
/// for every publish to wait it out together. This stalls only the background, idempotent
/// custom-emoji refresh; the user-facing message send path uses its own flood handling and is not
/// gated here.
#[derive(Debug, Clone)]
pub struct SerializedCustomEmojiAssetPublisher<P> {
    inner: P,
    gate: Arc<tokio::sync::Semaphore>,
}

impl<P> SerializedCustomEmojiAssetPublisher<P> {
    pub fn new(inner: P) -> Self {
        Self {
            inner,
            gate: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }
}

impl<P> CustomEmojiAssetPublisher for SerializedCustomEmojiAssetPublisher<P>
where
    P: CustomEmojiAssetPublisher,
{
    fn publish_custom_emoji_asset<'a>(
        &'a self,
        request: CustomEmojiAssetPublishRequest,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CustomEmojiPublishReceipt, CustomEmojiPublishError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            // The semaphore is never closed, so `acquire` cannot error. The permit is held across
            // the whole inner publish — including any flood-wait backoff — so only one sticker-set
            // operation is in flight account-wide; see the type doc for why holding through a flood
            // is intentional.
            //
            // OWNED, so a SUCCESSFUL publish can hand it to the caller instead of dropping it here:
            // the caller still has to write the slot row, and releasing the gate before that write
            // commits reopens race B5. See [`CustomEmojiPublishGuard`].
            //
            // A FAILED publish drops its permit right here, and the reason that is safe has NOTHING
            // to do with the remote set being untouched — it usually is not. Layout drift is raised
            // by a read-back AFTER the mutation landed (see
            // `TelegramCustomEmojiGatewayError::layout_drift`), so the failure path has the same
            // "remote changed, database does not say so" window the success path does. It is safe
            // because of COLUMNS:
            //
            //  * when the permit is released is only observable through database state its holder
            //    writes AFTER the RPC;
            //  * the failure arm of `refresh_peer` has exactly two statements available to it, both
            //    single-row UPDATEs by id — `block_custom_emoji_slot` (`blocked_reason`,
            //    `blocked_at`, `updated_at`) and `seal_custom_emoji_set` (`sealed_reason`,
            //    `sealed_at`, `updated_at`);
            //  * every read of THIS database inside the gateway's `publish_lock` is one of two
            //    (`custom_emoji_set_prefix_ids`, `custom_emoji_slot_claimants_of`), and between
            //    them they touch only `custom_emoji_id`, `set_slot_index`, `set_id`, `id` and
            //    `custom_emoji_set.set_index`. Neither inserts nor deletes a row;
            //  * the two written column sets and the two read column sets are DISJOINT, so a queued
            //    publisher reads a byte-identical database whenever the permit is released. Holding
            //    it longer buys nothing.
            //
            // The independent second reason: on a failure path the remote/database divergence
            // outlives any finite hold, because the loser never writes that row at all. It
            // converges through the next pass's `plan_replace` / `plan_truncation`, never through
            // this gate.
            //
            // TRIPWIRE: if any failure arm ever starts recording an ID (say "note the position we
            // actually observed"), the column disjointness collapses and this line becomes a real
            // B5 window — the permit would then have to travel with the failure too. Nothing in the
            // schema or the tests enforces that disjointness; this note is its only guard.
            let permit = self
                .gate
                .clone()
                .acquire_owned()
                .await
                .expect("custom emoji publish gate semaphore is never closed");
            self.inner
                .publish_custom_emoji_asset(request)
                .await
                .map(|receipt| receipt.with_publish_guard(CustomEmojiPublishGuard::new(permit)))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CustomEmojiRefreshReport {
    pub checked: usize,
    pub skipped_missing_hash: usize,
    /// Peers skipped because no surface would ever render their badge: user senders always have
    /// one (the per-message sender badge), group peers only while some chat of theirs is
    /// management-routed (the `👥 [🙂 group] sender:` header). Groups whose chats are all linked
    /// or archive-routed reach the shared refresh path via the group-avatar refresh and are
    /// skipped here. Not a failure.
    pub skipped_no_badge_surface: usize,
    /// Peers skipped because their slot carries a `blocked_reason`: the document at the slot's own
    /// physical position belongs to another slot, so replacing it would overwrite a sibling's badge.
    ///
    /// Not a failure — the badge still renders and the condition is persistent, so it is counted
    /// (and visible in `/emoji`) rather than re-reported as a fresh failure every pass. Recovery is
    /// an out-of-band remote repair followed by clearing the row; see `blocked_reason`'s docs.
    pub skipped_blocked_slot: usize,
    pub unchanged: usize,
    pub refreshed: usize,
    pub failures: Vec<CustomEmojiRefreshFailure>,
    /// The slot pool filled up during this pass: new senders could not be badged. The operator must
    /// raise `[refresh.custom_emoji] total_slots`. The pass aborts on the first such failure.
    pub pool_exhausted: bool,
    /// Free slots exist, but every one of them sits in a SEALED set: new senders could not be
    /// badged. The pass aborts on the first such failure, exactly like `pool_exhausted`.
    ///
    /// Lifted to the report so `operator_alerts()` can name it. This is the one condition sealing can
    /// create that stops the WHOLE bridge from badging new senders, and the failure this campaign
    /// exists to fix ran unnoticed for 9 days — so it must not be reachable only by reading the
    /// aggregated failure detail.
    pub all_candidate_sets_sealed: bool,
    /// Sets this pass CLOSED, by pool position, in the order they were closed.
    ///
    /// Only transitions land here, never "was already sealed" — the store's compare-and-swap decides
    /// which is which, so a set that several peers independently conclude is drifted appears exactly
    /// once. More than one entry is normal: layout drift is not one of the pass-aborting conditions
    /// in `refresh_peers`, so a single pass can close several sets.
    ///
    /// Separate from `all_candidate_sets_sealed`, which is the downstream pool-wide consequence
    /// ("every free slot now sits in a sealed set") rather than the event.
    pub newly_sealed_set_indexes: Vec<i64>,
    /// The largest Telegram 420 wait (seconds) seen this pass, if any. A large value means an
    /// account-level throttle (e.g. `createStickerSet`) and the pass aborted.
    pub rate_limited_secs: Option<u32>,
    /// How many remaining candidates were skipped because the pass aborted (pool full / throttle).
    pub aborted_remaining: usize,
}

/// The most common failure-message class for a custom-emoji refresh, so a pass that fails the same
/// way for hundreds of peers logs ONE aggregated line instead of joining hundreds of near-identical
/// reasons. `createStickerSet`/`addStickerToSet` FLOOD_WAITs collapse together; everything else is
/// keyed by a distinctive fragment of its message.
///
/// Every arm matches a fragment rather than a prefix on purpose: a gateway message is wrapped twice
/// on its way here (`TelegramCustomEmojiGatewayError` -> `CustomEmojiPublishError`, see
/// `adapters/telegram/custom_emoji.rs:127` and `:250`), so nothing reaching this function still
/// starts with the raw RPC error name.
fn failure_class(message: &str) -> &'static str {
    if message.contains("FLOOD_WAIT") {
        if message.contains("createStickerSet") {
            "createStickerSet FLOOD_WAIT"
        } else if message.contains("addStickerToSet") {
            "addStickerToSet FLOOD_WAIT"
        } else {
            "FLOOD_WAIT"
        }
    } else if message.contains("pool is full") {
        "slot pool full"
    // The 2026-07 outage's shape, named rather than left in "other" so an aggregated log line says
    // what happened. Defence in depth only: the layout gate in `add_or_create_locked` refuses a
    // mis-shaped set BEFORE any append RPC, so reaching this classifier at all means the gate was
    // bypassed or Telegram rejected a set the gate believed was fine.
    //
    // Deliberately NOT a gateway predicate feeding `layout_drift`: RPC error strings never
    // participate in the seal decision (`adapters/telegram/custom_emoji.rs:1793-1796`), because
    // sealing is one-way and capacity-destroying.
    } else if message.contains("STICKERS_TOO_MUCH")
        || message.contains("STICKERPACK_STICKERS_TOO_MUCH")
    {
        "sticker set full"
    // ANCHORED, not the bare `contains("owner")` this used to carry. The bare substring caught any
    // message that merely mentioned an owner — a group owner, a set owner, anything — and there is
    // no reason a future drift or seal message could not use the word.
    //
    // Deleting it outright would have been a REGRESSION, not a cleanup: the only failure in this
    // repository that is genuinely about the configured set owner is
    // `set_owner_peer_id`'s (`adapters/telegram/custom_emoji.rs:1806`), and its text does NOT
    // contain `USER_ID_INVALID`, so the token check below would not have caught it. (The other
    // "owner" mention, the session peer lookup at `:405`, is a `log::warn!` followed by an ambient
    // fallback — the function still returns `Ok`, so it never becomes a failure and never reaches
    // this classifier at all.)
    } else if message.contains("USER_ID_INVALID")
        || message.contains("invalid custom emoji set owner id")
    {
        "owner/USER_ID_INVALID"
    } else {
        "other"
    }
}

impl CustomEmojiRefreshReport {
    pub fn is_complete_success(&self) -> bool {
        self.failures.is_empty()
    }

    /// A compact, AGGREGATED log line: failures grouped by class with a count and one example peer,
    /// plus the worst 420 wait — instead of joining hundreds of near-identical reasons into one
    /// unreadable multi-kilobyte line. Empty string when there are no failures.
    pub fn failure_detail(&self) -> String {
        if self.failures.is_empty() {
            return String::new();
        }
        // Group by class, preserving first-seen order, keeping a count + one example per class.
        let mut classes: Vec<(&'static str, usize, i64, String)> = Vec::new();
        for failure in &self.failures {
            let class = failure_class(&failure.message);
            match classes.iter_mut().find(|(name, ..)| *name == class) {
                Some((_, count, _, _)) => *count += 1,
                None => classes.push((class, 1, failure.remote_peer_id.0, failure.message.clone())),
            }
        }
        let mut detail = classes
            .into_iter()
            .map(|(class, count, peer_id, example)| {
                format!("{count}× {class} (e.g. peer#{peer_id}: {example})")
            })
            .collect::<Vec<_>>()
            .join("; ");
        if self.aborted_remaining > 0 {
            detail.push_str(&format!(
                "; aborted, {} remaining candidates skipped",
                self.aborted_remaining
            ));
        }
        detail
    }

    /// Push a failure AND lift its report-level facts (`pool_exhausted`, `all_candidate_sets_sealed`,
    /// `retry_after_secs`, `sealed_set_index`) so BOTH the bulk loop and the per-peer path surface
    /// the same operator alerts. Both paths must use this — the per-peer path is where the pool
    /// ceiling is first hit (lazy badging) and where a lone sender's replace can close a set, so it
    /// must set the report facts or those alerts are silently dead.
    fn record_failure(&mut self, failure: CustomEmojiRefreshFailure) {
        if failure.pool_exhausted {
            self.pool_exhausted = true;
        }
        if failure.all_candidate_sets_sealed {
            self.all_candidate_sets_sealed = true;
        }
        if let Some(set_index) = failure.sealed_set_index {
            self.newly_sealed_set_indexes.push(set_index);
        }
        if let Some(secs) = failure.retry_after_secs {
            self.rate_limited_secs = Some(self.rate_limited_secs.unwrap_or(0).max(secs));
        }
        self.failures.push(failure);
    }

    /// The operator-actionable alerts for this pass, empty when nothing needs operator action. Each
    /// is emitted as its OWN line so it is never buried inside the per-class failure detail.
    ///
    /// A VECTOR, not the single value this used to return. Two reasons, and the first alone is
    /// enough: these conditions are not mutually exclusive — a pass can close a set AND be throttled
    /// — and a single-value return silently dropped whichever came second in the old chain of early
    /// returns. The second is routing: only some of these are safe to escalate off-box (see
    /// [`OperatorAlertKind::escalates`]), and a bare `String` cannot say which.
    pub fn operator_alerts(&self) -> Vec<OperatorAlert> {
        let mut alerts = Vec::new();

        if self.pool_exhausted {
            alerts.push(OperatorAlert {
                kind: OperatorAlertKind::PoolExhausted,
                text: "slot pool is FULL — new senders are not being badged; raise \
                       [refresh.custom_emoji] total_slots"
                    .to_owned(),
            });
        }
        // Its own alert, NOT folded into the one above: both mean "no new sender can be badged",
        // but raising `total_slots` here would only add space nobody can reach. The fix is to read
        // the seal reason in `/emoji` and, once the set is understood, `/emoji unseal <set>`.
        if self.all_candidate_sets_sealed {
            alerts.push(OperatorAlert {
                kind: OperatorAlertKind::AllCandidateSetsSealed,
                text: "every custom emoji set holding a free slot is SEALED — new senders are not \
                       being badged; check `/emoji` for the seal reason, then `/emoji unseal <set>`"
                    .to_owned(),
            });
        }
        if let Some(secs) = self.rate_limited_secs
            && secs >= CUSTOM_EMOJI_ABORT_FLOOD_SECS
        {
            alerts.push(OperatorAlert {
                kind: OperatorAlertKind::RateLimited,
                text: format!(
                    "Telegram throttled sticker-set creation (~{secs}s); pass aborted, \
                     {} candidates skipped — retrying next interval",
                    self.aborted_remaining
                ),
            });
        }
        for &set_index in &self.newly_sealed_set_indexes {
            alerts.push(OperatorAlert {
                kind: OperatorAlertKind::SetSealed { set_index },
                text: format!(
                    "custom emoji set {set_index} was SEALED — no new badges will be allocated \
                     there; its remaining slots are out of service until the remote layout is \
                     repaired and `/emoji unseal {set_index}` is run. Check `/emoji` for the reason."
                ),
            });
        }

        alerts
    }
}

/// One operator-actionable condition from a refresh pass: what it is, and what to say about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorAlert {
    pub kind: OperatorAlertKind,
    pub text: String,
}

/// Which condition an [`OperatorAlert`] describes.
///
/// Typed rather than sniffed back out of `text`, because the text carries varying detail (a peer
/// count, a wait in seconds, a set index) and routing must not depend on any of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorAlertKind {
    /// Every slot in the pool is assigned.
    PoolExhausted,
    /// Free slots exist but every one sits in a sealed set.
    AllCandidateSetsSealed,
    /// An account-level Telegram throttle aborted the pass.
    RateLimited,
    /// A set was closed to further appends by THIS pass, identified by pool position.
    SetSealed { set_index: i64 },
}

impl OperatorAlertKind {
    /// Whether this alert may be escalated beyond the log — today, to the management chat.
    ///
    /// Only [`Self::SetSealed`] qualifies, and the distinction is edge-versus-level rather than
    /// severity. A seal is a durable state transition reported once by the store's compare-and-swap;
    /// the other three are conditions RE-DERIVED from scratch on every pass, so escalating them
    /// means one message per occurrence with nothing to suppress it. The lazy badging path makes
    /// that concrete: it runs on a sender's first message, throttled per peer rather than globally
    /// (`services::profile`), so while the pool is full every new sender produces another
    /// `PoolExhausted` — a message storm, not a notification. Those three stay in the log, where
    /// repetition is the normal cost of a persistent condition.
    ///
    /// Escalating them properly needs durable per-condition state to hang an edge on, which none of
    /// them has today. Do not "just add" one here without it.
    pub fn escalates(self) -> bool {
        matches!(self, Self::SetSealed { .. })
    }
}

/// Why an escalated alert could not be delivered.
///
/// Owned by this layer rather than reusing `app::EffectSinkError`, because `services::refresh` is
/// one of the three callers of [`dispatch_operator_alerts`] and a port typed against an app error
/// would make services depend on app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEmojiAlertError {
    pub message: String,
}

impl CustomEmojiAlertError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for CustomEmojiAlertError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Somewhere an operator alert can be delivered BEYOND the log — today, the management chat.
///
/// The port lives here, not in `app`, for the layering reason above; `app` supplies the Telegram
/// implementation. `scope` names where the pass ran (an endpoint, or a peer key on the lazy path)
/// and is for the message only — it must never be used to decide whether to deliver, because the
/// lazy path's scope differs per peer and would defeat any identity built on it.
pub trait CustomEmojiAlertSink: Send + Sync {
    fn deliver<'a>(
        &'a self,
        scope: &'a str,
        alert: &'a OperatorAlert,
    ) -> Pin<Box<dyn Future<Output = Result<(), CustomEmojiAlertError>> + Send + 'a>>;
}

/// What [`dispatch_operator_alerts`] actually did, so a test can assert on the ROUTING without
/// parsing log output.
///
/// Supplementary, never a substitute for asserting the log itself: this struct is built by the same
/// loop that logs, so on its own it would prove nothing about whether the log line was emitted.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AlertDispatchOutcome {
    pub logged: Vec<OperatorAlertKind>,
    pub escalated: Vec<OperatorAlertKind>,
    pub escalation_failures: usize,
}

/// Emit every operator alert in `report`: ALWAYS to the log, and additionally to `escalation` for
/// the kinds that opt in.
///
/// The log arm is unconditional and runs FIRST. Both halves of that matter:
///
/// * Unconditional, because this is the only channel these alerts have ever had. Routing it through
///   the `[diagnostics]` switches the way `app::ConfiguredDiagnosticSink` does would turn a
///   `log = false` deployment from "has WARN lines" into completely silent, and its `(false, true)`
///   arm would send to Telegram while writing nothing locally. Neither is acceptable for a signal
///   whose absence went unnoticed for nine days once already.
/// * First, so a delivery that blocks, fails, or panics cannot cost the local record.
///
/// A failed escalation is logged and swallowed: refresh work must not fail because a notification
/// did not go out. Note the alert itself is NOT retried — see the task's design notes (D9.1); the
/// underlying seal is durable and visible in `/emoji`, but that one message is gone.
pub async fn dispatch_operator_alerts(
    scope: &str,
    report: &CustomEmojiRefreshReport,
    escalation: Option<&dyn CustomEmojiAlertSink>,
) -> AlertDispatchOutcome {
    let mut outcome = AlertDispatchOutcome::default();

    for alert in report.operator_alerts() {
        log::warn!("custom emoji ALERT [{scope}]: {}", alert.text);
        outcome.logged.push(alert.kind);

        if !alert.kind.escalates() {
            continue;
        }
        let Some(sink) = escalation else {
            continue;
        };
        match sink.deliver(scope, &alert).await {
            Ok(()) => outcome.escalated.push(alert.kind),
            Err(error) => {
                outcome.escalation_failures += 1;
                log::warn!(
                    "custom emoji ALERT [{scope}] could not be delivered to the management chat: \
                     {error}; the alert above is still in this log and the seal is visible in \
                     `/emoji`",
                );
            }
        }
    }

    outcome
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEmojiRefreshFailure {
    pub remote_peer_id: RemotePeerId,
    pub message: String,
    /// Server-mandated wait (seconds) when this failure is a Telegram 420 FLOOD_WAIT. A LARGE value
    /// signals an account-level throttle (e.g. `createStickerSet`), which aborts the whole pass so we
    /// stop hammering — and re-escalating — the limit. `None` for non-flood failures.
    pub retry_after_secs: Option<u32>,
    /// The slot pool is full: every `total_slots` slot is assigned, so no new sender can be badged
    /// until the operator raises `[refresh.custom_emoji] total_slots`. Aborts the pass (every
    /// remaining candidate would fail identically).
    pub pool_exhausted: bool,
    /// Free slots exist, but every one of them sits in a SEALED set, so no new sender can be badged
    /// until a set is reopened. Aborts the pass for the same reason `pool_exhausted` does.
    ///
    /// A SEPARATE flag rather than a reuse of `pool_exhausted`, because the two demand opposite
    /// operator actions: raising `total_slots` here would just add space nobody can reach, while the
    /// actual fix is diagnosing the seal and running `/emoji unseal <set>`.
    pub all_candidate_sets_sealed: bool,
    /// This failure CLOSED a set: it performed the not-sealed -> sealed transition, and this is the
    /// set's pool position (`set_index`).
    ///
    /// `None` covers both "no seal happened" and "the set was already sealed" — the distinction is
    /// made by `SqliteStore::seal_custom_emoji_set`'s return value, which is the only place that can
    /// observe the transition atomically. Carrying the EDGE rather than the state is what lets the
    /// operator alert fire once per seal instead of once per affected peer per pass: nothing on the
    /// replace path consults `sealed_reason`, so the same conclusion is otherwise reached over and
    /// over by every slot still living in the closed set.
    ///
    /// The edge is therefore SINGLE-USE and is spent at the moment the store commits, which is
    /// before anything can escalate it. Anything that stops this failure's report from reaching
    /// `dispatch_operator_alerts` — a delivery error, a crash, or a later peer in the same pass
    /// returning `Err` and taking the whole report down with it — loses that escalation for good;
    /// `/emoji unseal <set>` is what re-arms it. Accepted deliberately: making it replayable needs a
    /// durable outbox column, and the seal itself stays visible in `/emoji`, in `sealed_reason`, and
    /// in the unconditional `log::error!` at the seal site.
    pub sealed_set_index: Option<i64>,
}

impl CustomEmojiRefreshFailure {
    fn message(remote_peer_id: RemotePeerId, message: impl Into<String>) -> Self {
        Self {
            remote_peer_id,
            message: message.into(),
            retry_after_secs: None,
            pool_exhausted: false,
            all_candidate_sets_sealed: false,
            sealed_set_index: None,
        }
    }

    fn pool_exhausted(remote_peer_id: RemotePeerId, total_slots: i64) -> Self {
        Self {
            remote_peer_id,
            message: format!(
                "custom emoji slot pool is full ({total_slots} slots); raise \
                 [refresh.custom_emoji] total_slots to badge more senders"
            ),
            retry_after_secs: None,
            pool_exhausted: true,
            all_candidate_sets_sealed: false,
            sealed_set_index: None,
        }
    }

    /// Free slots exist, but every one of them sits in a SEALED set.
    ///
    /// Deliberately not `pool_exhausted`: that one tells the operator to raise `total_slots`, which
    /// here would allocate more space nobody can reach. The fix is `/emoji unseal <set>` after
    /// checking why the set was sealed.
    fn all_candidate_sets_sealed(remote_peer_id: RemotePeerId) -> Self {
        Self {
            remote_peer_id,
            message: "every custom emoji set holding a free slot is SEALED; new senders cannot be \
                      badged until a set is reopened — check `/emoji` for the seal reason, repair \
                      the set, then `/emoji unseal <set>`"
                .to_owned(),
            retry_after_secs: None,
            pool_exhausted: false,
            all_candidate_sets_sealed: true,
            sealed_set_index: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CustomEmojiSlotPlacement {
    slot_number: i64,
    set_id: i64,
    set_index: i64,
    set_name: String,
    set_slot_index: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CustomEmojiRefreshOutcome {
    /// The peer has no surface where a badge would render (a group with every chat linked or
    /// archive-routed), so no slot is allocated. See the gate in `refresh_peer`.
    NoBadgeSurface,
    MissingAvatarHash,
    Unchanged,
    /// The slot's pointer is unsafe to replace (its own physical position holds another slot's
    /// document), so the refresh is skipped before any RPC. Not a failure: the badge still renders
    /// and the state is persistent, so re-reporting it as a fresh failure every pass would be noise.
    SlotBlocked,
    Refreshed,
    Failed(CustomEmojiRefreshFailure),
}

fn custom_emoji_refresh_failure(
    remote_peer_id: RemotePeerId,
    error: CustomEmojiSlotPlanError,
) -> CustomEmojiRefreshFailure {
    CustomEmojiRefreshFailure::message(remote_peer_id, error.to_string())
}

// --- Custom-emoji set cleanup / purge ------------------------------------------------------------

/// A custom-emoji set as surfaced to the purge UI: the DB row plus its current slot count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEmojiSetSummary {
    pub set_id: i64,
    pub set_index: i64,
    pub set_name: String,
    pub slot_count: i64,
    /// Why this set is closed to appends, or `None` when it is usable.
    ///
    /// Surfaced in the panel because a persistent, capacity-destroying flag visible only in logs
    /// would repeat the 2026-07 outage's actual failure mode: it ran silently for 9 days.
    pub sealed_reason: Option<String>,
    /// How many of this set's slots carry a `blocked_reason` (their avatars have stopped updating).
    pub blocked_slot_count: i64,
}

/// Outcome of deleting a single sticker set from Telegram. `AlreadyGone` is success — a set deleted
/// out-of-band (e.g. manually via @Stickers) or twice should still clear the DB row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustomEmojiSetDeleteOutcome {
    Deleted,
    AlreadyGone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEmojiSetDeleteError {
    pub message: String,
}

impl CustomEmojiSetDeleteError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Services-layer seam for deleting a sticker set from Telegram, implemented by the Telegram
/// adapter's gateway. Mirrors [`CustomEmojiAssetPublisher`]: the service depends only on this trait,
/// keeping it free of any adapter dependency and unit-testable with a fake.
pub trait CustomEmojiSetDeleter: Send + Sync {
    fn delete_sticker_set<'a>(
        &'a self,
        short_name: &'a str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CustomEmojiSetDeleteOutcome, CustomEmojiSetDeleteError>>
                + Send
                + 'a,
        >,
    >;
}

impl<T> CustomEmojiSetDeleter for Arc<T>
where
    T: CustomEmojiSetDeleter + ?Sized,
{
    fn delete_sticker_set<'a>(
        &'a self,
        short_name: &'a str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CustomEmojiSetDeleteOutcome, CustomEmojiSetDeleteError>>
                + Send
                + 'a,
        >,
    > {
        self.as_ref().delete_sticker_set(short_name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEmojiPurgeError {
    pub message: String,
}

impl CustomEmojiPurgeError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for CustomEmojiPurgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CustomEmojiPurgeError {}

impl From<StoreError> for CustomEmojiPurgeError {
    fn from(error: StoreError) -> Self {
        Self::new(error.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEmojiPurgeFailure {
    pub set_name: String,
    pub message: String,
}

/// Result of a purge pass: how many sets were freshly deleted, how many were already gone (still
/// cleared from the DB), and which sets failed to delete on Telegram (their DB rows are KEPT so a
/// re-run retries them). Mirrors [`CustomEmojiRefreshReport`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CustomEmojiPurgeReport {
    pub deleted: usize,
    pub already_gone: usize,
    pub failures: Vec<CustomEmojiPurgeFailure>,
}

impl CustomEmojiPurgeReport {
    pub fn is_complete_success(&self) -> bool {
        self.failures.is_empty()
    }

    /// A compact, log/UI-friendly join of the failing set names + reasons (empty when none).
    pub fn failure_detail(&self) -> String {
        self.failures
            .iter()
            .map(|failure| format!("{}: {}", failure.set_name, failure.message))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// The control plane's whole view of the bridge's custom-emoji sets: enumerate, purge, and reopen.
/// The control service depends on this trait so it stays testable with a fake; the production impl
/// is [`StoreCustomEmojiPurger`].
///
/// `unseal_set` sits here rather than behind its own trait because it is the same actor doing the
/// same job from the same `/emoji` panel — and because it is the NON-destructive counterpart to
/// `delete_set`. Before it existed, clearing a seal meant destroying the remote set and up to 200
/// slot rows; shipping a persistent, capacity-destroying flag whose only escape hatch was that would
/// not have been acceptable.
pub trait CustomEmojiPurger: Send + Sync {
    fn list<'a>(
        &'a self,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Vec<CustomEmojiSetSummary>, CustomEmojiPurgeError>>
                + Send
                + 'a,
        >,
    >;

    fn purge_all<'a>(
        &'a self,
    ) -> Pin<
        Box<dyn Future<Output = Result<CustomEmojiPurgeReport, CustomEmojiPurgeError>> + Send + 'a>,
    >;

    /// Delete a single set by its DB id. A no-op (empty report) if the id is unknown — the set was
    /// already cleared (e.g. by a concurrent purge).
    fn delete_set<'a>(
        &'a self,
        set_id: i64,
    ) -> Pin<
        Box<dyn Future<Output = Result<CustomEmojiPurgeReport, CustomEmojiPurgeError>> + Send + 'a>,
    >;

    /// Reopen a sealed set, keyed by its POOL POSITION (`set_index`), which is what the operator
    /// sees and types — not the DB row id.
    ///
    /// Clears `sealed_reason` / `sealed_at` and nothing else: no Telegram call, no slot row touched,
    /// and no reset of the set's append-failure counter (so "unsealed but still cannot append" stays
    /// visible instead of being masked).
    fn unseal_set<'a>(
        &'a self,
        set_index: i64,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CustomEmojiUnsealOutcome, CustomEmojiPurgeError>>
                + Send
                + 'a,
        >,
    >;
}

/// What `/emoji unseal <set_index>` actually did, so the panel can say so instead of always
/// claiming success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustomEmojiUnsealOutcome {
    /// The set was sealed and is now open; carries the reason it had been sealed for the audit line.
    Unsealed { set_name: String, was: String },
    /// The set exists and was not sealed — a no-op, not an error.
    NotSealed { set_name: String },
    /// No set with that pool position exists.
    UnknownSet,
}

impl<T> CustomEmojiPurger for Arc<T>
where
    T: CustomEmojiPurger + ?Sized,
{
    fn list<'a>(
        &'a self,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Vec<CustomEmojiSetSummary>, CustomEmojiPurgeError>>
                + Send
                + 'a,
        >,
    > {
        self.as_ref().list()
    }

    fn purge_all<'a>(
        &'a self,
    ) -> Pin<
        Box<dyn Future<Output = Result<CustomEmojiPurgeReport, CustomEmojiPurgeError>> + Send + 'a>,
    > {
        self.as_ref().purge_all()
    }

    fn delete_set<'a>(
        &'a self,
        set_id: i64,
    ) -> Pin<
        Box<dyn Future<Output = Result<CustomEmojiPurgeReport, CustomEmojiPurgeError>> + Send + 'a>,
    > {
        self.as_ref().delete_set(set_id)
    }

    fn unseal_set<'a>(
        &'a self,
        set_index: i64,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CustomEmojiUnsealOutcome, CustomEmojiPurgeError>>
                + Send
                + 'a,
        >,
    > {
        self.as_ref().unseal_set(set_index)
    }
}

/// Placeholder purger used when custom-emoji cleanup is not configured (no gateway wired). Mirrors
/// [`UnavailableEndpointProfileRefreshRunner`](crate::services::UnavailableEndpointProfileRefreshRunner).
#[derive(Debug, Clone, Copy, Default)]
pub struct UnavailableCustomEmojiPurger;

impl CustomEmojiPurger for UnavailableCustomEmojiPurger {
    fn list<'a>(
        &'a self,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Vec<CustomEmojiSetSummary>, CustomEmojiPurgeError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async {
            Err(CustomEmojiPurgeError::new(
                "custom emoji purge is not configured",
            ))
        })
    }

    fn purge_all<'a>(
        &'a self,
    ) -> Pin<
        Box<dyn Future<Output = Result<CustomEmojiPurgeReport, CustomEmojiPurgeError>> + Send + 'a>,
    > {
        Box::pin(async {
            Err(CustomEmojiPurgeError::new(
                "custom emoji purge is not configured",
            ))
        })
    }

    fn delete_set<'a>(
        &'a self,
        _set_id: i64,
    ) -> Pin<
        Box<dyn Future<Output = Result<CustomEmojiPurgeReport, CustomEmojiPurgeError>> + Send + 'a>,
    > {
        Box::pin(async {
            Err(CustomEmojiPurgeError::new(
                "custom emoji purge is not configured",
            ))
        })
    }

    fn unseal_set<'a>(
        &'a self,
        _set_index: i64,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CustomEmojiUnsealOutcome, CustomEmojiPurgeError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async {
            Err(CustomEmojiPurgeError::new(
                "custom emoji administration is not configured",
            ))
        })
    }
}

/// Store-backed purger: enumerates the `custom_emoji_set` ledger and, for each set, asks the
/// Telegram `deleter` to drop the sticker set, then clears the DB row on success/already-gone. A
/// hard Telegram delete failure keeps the DB row (so a re-run retries) and is collected into the
/// report; the loop continues to the next set.
#[derive(Debug, Clone)]
pub struct StoreCustomEmojiPurger<D> {
    store: SqliteStore,
    deleter: D,
}

impl<D> StoreCustomEmojiPurger<D> {
    pub fn new(store: SqliteStore, deleter: D) -> Self {
        Self { store, deleter }
    }
}

impl<D> StoreCustomEmojiPurger<D>
where
    D: CustomEmojiSetDeleter,
{
    /// Delete one set on Telegram and, on success/already-gone, clear its DB row; fold the result
    /// into `report`. A hard delete failure keeps the DB row (retry-able) and is recorded. Shared by
    /// `purge_all` and `delete_set`.
    async fn purge_one(
        &self,
        set: &StoredCustomEmojiSet,
        report: &mut CustomEmojiPurgeReport,
    ) -> Result<(), CustomEmojiPurgeError> {
        match self.deleter.delete_sticker_set(&set.set_name).await {
            Ok(outcome) => {
                // Telegram delete succeeded (or the set was already gone); clear the ledger.
                self.store.delete_custom_emoji_set(set.id).await?;
                match outcome {
                    CustomEmojiSetDeleteOutcome::Deleted => report.deleted += 1,
                    CustomEmojiSetDeleteOutcome::AlreadyGone => report.already_gone += 1,
                }
            }
            Err(error) => {
                // Keep the DB row so a re-run retries this still-live set; record the reason.
                report.failures.push(CustomEmojiPurgeFailure {
                    set_name: set.set_name.clone(),
                    message: error.message,
                });
            }
        }
        Ok(())
    }
}

impl<D> CustomEmojiPurger for StoreCustomEmojiPurger<D>
where
    D: CustomEmojiSetDeleter,
{
    fn list<'a>(
        &'a self,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Vec<CustomEmojiSetSummary>, CustomEmojiPurgeError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let sets = self.store.list_custom_emoji_sets().await?;
            let mut summaries = Vec::with_capacity(sets.len());
            for set in sets {
                let slot_count = self.store.count_custom_emoji_slots_in_set(set.id).await?;
                let blocked_slot_count = self
                    .store
                    .count_blocked_custom_emoji_slots_in_set(set.id)
                    .await?;
                summaries.push(CustomEmojiSetSummary {
                    set_id: set.id,
                    set_index: set.set_index,
                    set_name: set.set_name,
                    slot_count,
                    sealed_reason: set.sealed_reason,
                    blocked_slot_count,
                });
            }
            Ok(summaries)
        })
    }

    fn purge_all<'a>(
        &'a self,
    ) -> Pin<
        Box<dyn Future<Output = Result<CustomEmojiPurgeReport, CustomEmojiPurgeError>> + Send + 'a>,
    > {
        Box::pin(async move {
            let mut report = CustomEmojiPurgeReport::default();
            for set in self.store.list_custom_emoji_sets().await? {
                self.purge_one(&set, &mut report).await?;
            }
            Ok(report)
        })
    }

    fn unseal_set<'a>(
        &'a self,
        set_index: i64,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CustomEmojiUnsealOutcome, CustomEmojiPurgeError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let Some(set) = self.store.custom_emoji_set_by_index(set_index).await? else {
                return Ok(CustomEmojiUnsealOutcome::UnknownSet);
            };
            let Some(was) = set.sealed_reason else {
                return Ok(CustomEmojiUnsealOutcome::NotSealed {
                    set_name: set.set_name,
                });
            };

            self.store.unseal_custom_emoji_set(set.id).await?;
            log::warn!(
                "custom emoji set {} (index {set_index}) UNSEALED by operator; it had been sealed \
                 because: {was}",
                set.set_name,
            );
            Ok(CustomEmojiUnsealOutcome::Unsealed {
                set_name: set.set_name,
                was,
            })
        })
    }

    fn delete_set<'a>(
        &'a self,
        set_id: i64,
    ) -> Pin<
        Box<dyn Future<Output = Result<CustomEmojiPurgeReport, CustomEmojiPurgeError>> + Send + 'a>,
    > {
        Box::pin(async move {
            let mut report = CustomEmojiPurgeReport::default();
            // The set list is the source of truth for the short name; if the id is unknown the set
            // was already cleared, so report an empty no-op.
            if let Some(set) = self
                .store
                .list_custom_emoji_sets()
                .await?
                .into_iter()
                .find(|set| set.id == set_id)
            {
                self.purge_one(&set, &mut report).await?;
            }
            Ok(report)
        })
    }
}

// --- Read-only set reconciliation (`/emoji verify <set_index>`) ----------------------------------

/// One remote sticker set as Telegram reports it: the short name the SERVER echoed back, plus its
/// document ids IN REMOTE ORDER (index = physical position in the set).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEmojiSetLayout {
    /// Carried so a reader can prove it got the set it asked for; `stickers.replaceSticker` has no
    /// stickerset parameter, which is why this field exists on the adapter's snapshot at all.
    pub short_name: String,
    pub document_ids: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEmojiSetReadError {
    pub message: String,
}

impl CustomEmojiSetReadError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for CustomEmojiSetReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CustomEmojiSetReadError {}

/// The ONLY read path from the Telegram gateway into the app — every other seam
/// ([`CustomEmojiPublisher`], [`CustomEmojiSetDeleter`]) mutates.
///
/// `Ok(None)` means "the remote set does not exist" and NOTHING else; every other failure (network
/// blip, decode problem, `stickerSetNotModified`) is an `Err` and must stay retryable. That split is
/// owned by the adapter's snapshot reader and is deliberately NOT re-derived here: mistaking a flaky
/// call for an absent set is a one-way error, and the publish path already depends on getting it
/// right.
///
/// Deliberately separate from [`CustomEmojiPurger`], whose vocabulary is "enumerate and DESTROY":
/// keeping the diagnostic on its own trait is what makes "verify cannot mutate" provable by reading
/// the trait rather than by auditing an implementation.
pub trait CustomEmojiSetReader: Send + Sync {
    fn sticker_set_layout<'a>(
        &'a self,
        short_name: &'a str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Option<CustomEmojiSetLayout>, CustomEmojiSetReadError>>
                + Send
                + 'a,
        >,
    >;
}

impl<T> CustomEmojiSetReader for Arc<T>
where
    T: CustomEmojiSetReader + ?Sized,
{
    fn sticker_set_layout<'a>(
        &'a self,
        short_name: &'a str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Option<CustomEmojiSetLayout>, CustomEmojiSetReadError>>
                + Send
                + 'a,
        >,
    > {
        self.as_ref().sticker_set_layout(short_name)
    }
}

/// One slot row whose recorded index is not where its document actually sits remotely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CustomEmojiMisplacedSlot {
    /// `custom_emoji_slot.set_slot_index` — where the database says the document is.
    pub db_index: i64,
    /// Where it actually is in the remote set.
    pub remote_index: usize,
}

/// Position-by-position comparison of one set's slot rows against its remote document order.
///
/// The four fields are exactly the four things the 2026-07 incident had to be reconstructed by hand
/// to learn: the verdict, which slots moved, which documents nobody references, and which rows point
/// at nothing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CustomEmojiSetReconciliation {
    pub remote_len: usize,
    pub db_len: usize,
    /// Ordered by `db_index` (the input row order).
    pub misplaced: Vec<CustomEmojiMisplacedSlot>,
    /// `(remote position, document id)` for documents no slot row anywhere claims.
    pub orphans: Vec<(usize, i64)>,
    /// `(set_slot_index, the RAW stored id text)` for rows whose id is in the remote set NOWHERE.
    ///
    /// Strictly "the DB has it, Telegram does not". A row whose document exists but sits somewhere
    /// else is `misplaced`, never missing — including the second of two rows legitimately sharing
    /// one document (see [`reconcile_custom_emoji_set`]).
    ///
    /// Raw rather than parsed on purpose: rows that do not parse at all land here (they cannot match
    /// any document), and echoing the stored bytes is what lets the operator see WHY.
    pub missing: Vec<(i64, String)>,
    /// `(set_slot_index, the RAW stored id text)` for rows that parse but are not stored as the
    /// canonical decimal form of what they parse to — `" 777"`, `"+777"`, `"007"`.
    ///
    /// NOT a fifth detail list: it is a summary-level signal (the renderer names the count and the
    /// stored bytes in the summary, never as its own listing). It exists because such a row still
    /// identifies its document — so it matches positionally and would otherwise report ALIGNED —
    /// while being invisible to `custom_emoji_slot_claimants_of`, which compares ids as exact TEXT.
    /// A claim that is not seen is a sibling's badge that gets overwritten, so "this set is fine" is
    /// exactly the wrong answer to give about it.
    pub non_canonical: Vec<(i64, String)>,
}

impl CustomEmojiSetReconciliation {
    /// Every slot sits at its own index, no document is unaccounted for on either side, and every
    /// row stores its id in the canonical form the claim guard can actually match.
    ///
    /// Derived rather than stored so it cannot drift out of agreement with the lists it summarises.
    pub fn is_aligned(&self) -> bool {
        self.misplaced.is_empty()
            && self.orphans.is_empty()
            && self.missing.is_empty()
            && self.non_canonical.is_empty()
    }
}

/// Compare a remote set's ordered document ids against this database's slot rows for that set.
///
/// Pure: no IO, no clock, no store — so the shapes that matter (a 2026-07-style
/// remote-200/DB-199 drift, a non-numeric id, a negative index) are ordinary unit tests rather than
/// a fake gateway.
///
/// `db` is `(set_slot_index, custom_emoji_id AS STORED)` ordered by index, straight from
/// [`crate::store::SqliteStore::custom_emoji_slot_layout_in_set`]. Parsing happens HERE so a row
/// that cannot be parsed is reported instead of silently dropped.
///
/// The answer is a MULTISET difference, not a zip: the production case this exists for had 200
/// remote documents against 199 rows, so anything that assumes equal lengths — or that walks the two
/// in lockstep — is wrong from the first misaligned position onward.
///
/// Two questions are answered with DIFFERENT semantics, on purpose:
///
/// * "is this document an orphan?" is CONSUMING — a document is an orphan only when no row at all
///   references it, so each row takes a copy.
/// * "what is this row?" is NOT consuming — a row whose id appears anywhere in the remote set is
///   in place or misplaced, and never missing. Identical avatars render to byte-identical PNGs that
///   Telegram dedups into ONE document, so two rows sharing an id is legal; classifying the second
///   one as "Telegram does not have it" because the first took the position would report a dangling
///   pointer that does not exist.
pub fn reconcile_custom_emoji_set(
    remote: &[i64],
    db: &[(i64, String)],
) -> CustomEmojiSetReconciliation {
    // Remote positions holding each document id, ascending. A sticker set should not hold one
    // document twice, but this is a diagnostic: it has to describe what is actually there, not what
    // should be.
    let mut positions_by_id: HashMap<i64, Vec<usize>> = HashMap::new();
    for (position, id) in remote.iter().enumerate() {
        positions_by_id.entry(*id).or_default().push(position);
    }
    // "Some row accounts for this position." Consumed as rows are placed, and read ONLY to decide
    // orphanhood at the end.
    let mut claimed = vec![false; remote.len()];

    // Trim before parsing, matching every other read path in the tree, so a non-canonical `" 777"`
    // still MATCHES its document instead of being reported as missing; the raw text is kept for the
    // report either way.
    let parsed: Vec<Option<i64>> = db
        .iter()
        .map(|(_, raw)| raw.trim().parse::<i64>().ok())
        .collect();

    // Matching it is not the same as being happy about it: a row stored non-canonically is invisible
    // to the exact-TEXT claim guard, so the verdict must not come back ALIGNED. Compared against the
    // canonical decimal form, so `" 777"` / `"+777"` / `"007"` are caught and `"777"` is not.
    let non_canonical: Vec<(i64, String)> = db
        .iter()
        .zip(&parsed)
        .filter_map(|((index, raw), parsed)| {
            let parsed = (*parsed)?;
            (*raw != parsed.to_string()).then(|| (*index, raw.clone()))
        })
        .collect();

    let mut matched = vec![false; db.len()];

    // Pass 1 — rows already sitting where they claim to sit, taken FIRST. Identical avatars dedup to
    // one Telegram document, so two rows can legitimately hold the same id; without this pass the
    // sibling could be handed the in-place row's own position and BOTH would be reported as drifted.
    for (row, id) in parsed.iter().enumerate() {
        let Some(id) = id else { continue };
        // A negative `set_slot_index` has no remote position to be in-place at; it falls through to
        // pass 2 and is reported with its real index rather than dropped.
        let Ok(index) = usize::try_from(db[row].0) else {
            continue;
        };
        if remote.get(index) == Some(id) && !claimed[index] {
            claimed[index] = true;
            matched[row] = true;
        }
    }

    // Pass 2 — everything left takes the LOWEST still-unclaimed position holding its document
    // (deterministic; `LIMIT 1`-style "whichever row comes back first" is the failure class this
    // campaign exists to remove).
    //
    // When every copy is already spoken for, the row still points AT A DOCUMENT THAT EXISTS, so it
    // reports as misplaced at the lowest position holding it — not as missing. `missing` is reserved
    // for ids the remote set does not hold anywhere, which is the only shape that means "this badge
    // renders nothing". Falling back here is what makes a shared document (legal: identical avatars
    // dedup into one document) read as "your sibling is over there" instead of "Telegram lost it".
    let mut misplaced = Vec::new();
    let mut missing = Vec::new();
    for (row, id) in parsed.iter().enumerate() {
        if matched[row] {
            continue;
        }
        let position = id.and_then(|id| {
            positions_by_id.get(&id).and_then(|positions| {
                positions
                    .iter()
                    .copied()
                    .find(|at| !claimed[*at])
                    .or_else(|| positions.first().copied())
            })
        });
        match position {
            Some(position) => {
                claimed[position] = true;
                misplaced.push(CustomEmojiMisplacedSlot {
                    db_index: db[row].0,
                    remote_index: position,
                });
            }
            None => missing.push((db[row].0, db[row].1.clone())),
        }
    }

    let orphans = remote
        .iter()
        .enumerate()
        .filter(|(position, _)| !claimed[*position])
        .map(|(position, id)| (position, *id))
        .collect();

    CustomEmojiSetReconciliation {
        remote_len: remote.len(),
        db_len: db.len(),
        misplaced,
        orphans,
        missing,
        non_canonical,
    }
}

/// What `/emoji verify <set_index>` found. Every arm is a REPORT, including the two failure shapes:
/// a control command whose only answer to "Telegram would not talk to me" is an `Err` that the
/// dispatcher logs would leave the operator staring at silence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustomEmojiSetVerification {
    /// No `custom_emoji_set` row with that pool position. Costs zero RPCs.
    UnknownSet,
    /// The ledger knows this set but Telegram does not — every slot row in it is dangling.
    RemoteMissing {
        set_name: String,
        db_slot_count: usize,
    },
    /// The remote layout could not be read (network, flood budget exhausted, a decode problem, or
    /// the server answering about a different set). Retryable; nothing was written either way.
    RemoteUnreadable { set_name: String, message: String },
    Compared {
        set_name: String,
        reconciliation: CustomEmojiSetReconciliation,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEmojiVerifyError {
    pub message: String,
}

impl CustomEmojiVerifyError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for CustomEmojiVerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CustomEmojiVerifyError {}

impl From<StoreError> for CustomEmojiVerifyError {
    fn from(error: StoreError) -> Self {
        Self::new(error.to_string())
    }
}

/// The control plane's read-only view of ONE custom-emoji set.
///
/// ONE set per invocation, never a sweep. The control channel is a single FIFO consumer with a 10s
/// drain grace and `getStickerSet` runs under a 600s x 5 flood budget, so a per-set loop could hold
/// the channel for tens of minutes and starve every command queued behind it — the same
/// subsystem-monopoly risk the truncation path capped at four removals.
pub trait CustomEmojiSetVerifier: Send + Sync {
    fn verify_set<'a>(
        &'a self,
        set_index: i64,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CustomEmojiSetVerification, CustomEmojiVerifyError>>
                + Send
                + 'a,
        >,
    >;
}

impl<T> CustomEmojiSetVerifier for Arc<T>
where
    T: CustomEmojiSetVerifier + ?Sized,
{
    fn verify_set<'a>(
        &'a self,
        set_index: i64,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CustomEmojiSetVerification, CustomEmojiVerifyError>>
                + Send
                + 'a,
        >,
    > {
        self.as_ref().verify_set(set_index)
    }
}

/// Placeholder used when no Telegram gateway is wired, mirroring [`UnavailableCustomEmojiPurger`].
#[derive(Debug, Clone, Copy, Default)]
pub struct UnavailableCustomEmojiSetVerifier;

impl CustomEmojiSetVerifier for UnavailableCustomEmojiSetVerifier {
    fn verify_set<'a>(
        &'a self,
        _set_index: i64,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CustomEmojiSetVerification, CustomEmojiVerifyError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async {
            Err(CustomEmojiVerifyError::new(
                "custom emoji verification is not configured",
            ))
        })
    }
}

/// Store-backed verifier: reads this set's slot rows, reads the remote layout ONCE, and diffs them.
///
/// Writes nothing and issues no mutating RPC — the only Telegram call reachable from here is the
/// `reader`'s single `getStickerSet`.
///
/// Reports POSITIONS only. `sealed_reason` / `blocked_reason` are deliberately not surfaced here
/// even though the set row carries them: the `/emoji` panel already shows both, and repeating them
/// would tie a diagnostic that needs nothing but `(set_index, set_name)` to the blocking subsystem's
/// schema semantics.
#[derive(Debug, Clone)]
pub struct StoreCustomEmojiSetVerifier<R> {
    store: SqliteStore,
    reader: R,
}

impl<R> StoreCustomEmojiSetVerifier<R> {
    pub fn new(store: SqliteStore, reader: R) -> Self {
        Self { store, reader }
    }
}

impl<R> CustomEmojiSetVerifier for StoreCustomEmojiSetVerifier<R>
where
    R: CustomEmojiSetReader,
{
    fn verify_set<'a>(
        &'a self,
        set_index: i64,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CustomEmojiSetVerification, CustomEmojiVerifyError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            // Database first: an unknown pool position answers with ZERO round trips, so a typo
            // cannot spend the account's sticker-set flood budget.
            let Some(set) = self.store.custom_emoji_set_by_index(set_index).await? else {
                return Ok(CustomEmojiSetVerification::UnknownSet);
            };
            let db = self.store.custom_emoji_slot_layout_in_set(set.id).await?;

            // NOT taken under the gateway's publish lock. Holding it would stack a second 600s x 5
            // flood budget onto a control command, and would not even buy consistency: a publish's
            // slot row is written by its CALLER, after that lock is released.
            //
            // So a verify racing an active refresh can report drift that is merely in flight — an
            // append in the window shows up as one orphan, a replace as one orphan AND one missing
            // row (the ledger still names the document the replace just destroyed). Re-running
            // settles it.
            //
            // The DB is read FIRST for that reason: it makes the ledger the older of the two
            // snapshots, so an in-flight mutation reads as "Telegram has something the DB has not
            // recorded yet" rather than "the DB points at nothing". Both orderings can invent
            // transient DRIFT and neither can invent a false ALIGNED — a row and its document must
            // agree on POSITION for the verdict, and no interleaving makes disagreeing halves
            // agree — but the alarming direction is the one worth not choosing.
            match self.reader.sticker_set_layout(&set.set_name).await {
                Ok(Some(layout)) => {
                    // `getStickerSet` was asked by short name, so a different name coming back means
                    // we are not looking at the set we asked about and every position below would be
                    // nonsense. Report it as unreadable rather than as drift.
                    if !layout.short_name.eq_ignore_ascii_case(&set.set_name) {
                        return Ok(CustomEmojiSetVerification::RemoteUnreadable {
                            set_name: set.set_name,
                            message: format!(
                                "Telegram answered with sticker set {} instead",
                                layout.short_name,
                            ),
                        });
                    }
                    Ok(CustomEmojiSetVerification::Compared {
                        set_name: set.set_name,
                        reconciliation: reconcile_custom_emoji_set(&layout.document_ids, &db),
                    })
                }
                Ok(None) => Ok(CustomEmojiSetVerification::RemoteMissing {
                    set_name: set.set_name,
                    db_slot_count: db.len(),
                }),
                Err(error) => Ok(CustomEmojiSetVerification::RemoteUnreadable {
                    set_name: set.set_name,
                    message: error.message,
                }),
            }
        })
    }
}

#[cfg(test)]
mod verify_tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    use super::{
        CustomEmojiMisplacedSlot, CustomEmojiSetLayout, CustomEmojiSetReadError,
        CustomEmojiSetReader, CustomEmojiSetVerification, CustomEmojiSetVerifier,
        StoreCustomEmojiSetVerifier, reconcile_custom_emoji_set,
    };
    use crate::domain::{ImType, PeerType, RemotePeerKey};
    use crate::store::{CustomEmojiSlotAssignment, SqliteStore};

    /// `(set_slot_index, custom_emoji_id)` rows exactly as the store hands them over.
    fn rows(entries: &[(i64, i64)]) -> Vec<(i64, String)> {
        entries
            .iter()
            .map(|(index, id)| (*index, id.to_string()))
            .collect()
    }

    /// An aligned set of `len` documents: position i holds the document slot index i claims.
    fn aligned(len: i64) -> (Vec<i64>, Vec<(i64, String)>) {
        let remote: Vec<i64> = (0..len).map(|index| 900_000 + index).collect();
        let db = remote
            .iter()
            .enumerate()
            .map(|(index, id)| (index as i64, id.to_string()))
            .collect();
        (remote, db)
    }

    #[test]
    fn an_aligned_set_reports_no_drift() {
        let (remote, db) = aligned(200);

        let report = reconcile_custom_emoji_set(&remote, &db);

        assert!(report.is_aligned());
        assert_eq!(report.remote_len, 200);
        assert_eq!(report.db_len, 200);
        assert!(report.misplaced.is_empty());
        assert!(report.orphans.is_empty());
        assert!(report.missing.is_empty());
    }

    #[test]
    fn an_empty_set_is_aligned() {
        let report = reconcile_custom_emoji_set(&[], &[]);

        assert!(report.is_aligned());
        assert_eq!(report.remote_len, 0);
        assert_eq!(report.db_len, 0);
    }

    #[test]
    fn a_single_slot_set_is_aligned() {
        let report = reconcile_custom_emoji_set(&[777], &rows(&[(0, 777)]));

        assert!(report.is_aligned());
    }

    /// The signature failure of this campaign, replayed: production set 7 as it stood before the
    /// 2026-07-31 repair — Telegram 200 documents against 199 slot rows.
    ///
    /// The fixture SIMULATES the incident (a blind fallback append that left the DB index behind,
    /// then twelve ordinary appends on top of it) and asserts the CONCLUSIONS the reconciliation
    /// derives from it. Writing the conclusions into the fixture and asserting them back would pin
    /// nothing but the constructors.
    #[test]
    fn replays_the_pre_repair_drift_of_production_set_7() {
        // The document that was stranded at physical position 87 (guava_u, 2026-07-31).
        const ORPHAN_ID: i64 = 6_267_075_347_561_324_949;

        // Before the incident: a healthy 187-document set, slot index 87 pointing at ORPHAN_ID.
        let (mut remote, mut db) = aligned(187);
        remote[87] = ORPHAN_ID;
        db[87] = (87, ORPHAN_ID.to_string());

        // 2026-07-21 17:59:37 — the layout check correctly refused an in-place replace, and the
        // fallback APPENDED the replacement to the end (physical 187) while the database went on
        // recording it at index 87. Nothing references the old document any more.
        let repointed = 7_100_000_000_000_000_001i64;
        remote.push(repointed);
        db[87] = (87, repointed.to_string());

        // Twelve ordinary appends followed. Each landed one position further along than the index
        // the allocator handed out, because the set was already one document longer than the ledger.
        for index in 187..=198i64 {
            let id = 910_000 + index;
            remote.push(id);
            db.push((index, id.to_string()));
        }

        let report = reconcile_custom_emoji_set(&remote, &db);

        assert!(!report.is_aligned());
        assert_eq!(report.remote_len, 200);
        assert_eq!(report.db_len, 199);
        // The orphan is still physically at 87 and referenced by nobody.
        assert_eq!(report.orphans, vec![(87, ORPHAN_ID)]);
        // Every row still points at a live document, so nothing is missing.
        assert!(report.missing.is_empty());
        // 13 misplaced slots: index 87 plus the twelve that were appended behind it.
        assert_eq!(report.misplaced.len(), 13);
        let expected: Vec<CustomEmojiMisplacedSlot> = std::iter::once(CustomEmojiMisplacedSlot {
            db_index: 87,
            remote_index: 187,
        })
        .chain((187..=198i64).map(|db_index| CustomEmojiMisplacedSlot {
            db_index,
            remote_index: db_index as usize + 1,
        }))
        .collect();
        assert_eq!(report.misplaced, expected);
    }

    /// A document nobody claims. This is the finalize-gap shape (remote mutation succeeded, the slot
    /// row never landed) and must not be confused with a misplacement.
    #[test]
    fn reports_a_document_no_slot_row_claims_as_an_orphan() {
        let (mut remote, db) = aligned(3);
        remote.push(555_555);

        let report = reconcile_custom_emoji_set(&remote, &db);

        assert!(!report.is_aligned());
        assert_eq!(report.orphans, vec![(3, 555_555)]);
        assert!(report.misplaced.is_empty());
        assert!(report.missing.is_empty());
    }

    /// A row pointing at a document the set no longer holds — the dangling-pointer shape.
    #[test]
    fn reports_a_row_with_no_remote_document_as_missing() {
        let (remote, mut db) = aligned(3);
        db.push((3, "424242".to_owned()));

        let report = reconcile_custom_emoji_set(&remote, &db);

        assert!(!report.is_aligned());
        assert_eq!(report.missing, vec![(3, "424242".to_owned())]);
        assert!(report.orphans.is_empty());
        assert_eq!(report.remote_len, 3);
        assert_eq!(report.db_len, 4);
    }

    /// A non-canonical but parsable id (`" 777"`, `"+777"`) still identifies its document, so it is
    /// reported at its real position rather than dropped — dropping it is what the truncation gate's
    /// deliberately lossy prefix query does, and for a diagnostic that would erase the very damage
    /// the operator ran the command to find. One that does not parse at all cannot match any
    /// document, so it lands in `missing` WITH ITS STORED TEXT.
    ///
    /// Matching it must NOT make the verdict ALIGNED, though: `custom_emoji_slot_claimants_of`
    /// compares ids as exact TEXT, so this row's claim is invisible to the guard that stops a
    /// replace from stealing a sibling's document. Answering "this set is fine" about a set that
    /// holds one is the single most misleading thing this command could do.
    #[test]
    fn non_canonical_ids_match_their_document_but_are_never_reported_as_aligned() {
        let remote = vec![777, 888, 999];
        let db = vec![
            (0, " 777".to_owned()),
            (1, "+888".to_owned()),
            (2, "not-a-number".to_owned()),
        ];

        let report = reconcile_custom_emoji_set(&remote, &db);

        assert_eq!(report.db_len, 3);
        // The two odd-but-parsable rows matched their own positions; neither shifted the third.
        assert!(report.misplaced.is_empty());
        assert_eq!(report.missing, vec![(2, "not-a-number".to_owned())]);
        assert_eq!(report.orphans, vec![(2, 999)]);
        // Flagged with the bytes as stored, so the operator can see the leading space / the `+`.
        assert_eq!(
            report.non_canonical,
            vec![(0, " 777".to_owned()), (1, "+888".to_owned())],
        );
    }

    /// The same rows with nothing else wrong: positions all line up, so every detail list is empty
    /// and the ONLY thing standing between this set and an ALIGNED verdict is the storage form.
    #[test]
    fn a_set_whose_only_flaw_is_a_non_canonical_id_is_not_aligned() {
        let remote = vec![777, 888];
        // `"0777"` parses to 777 and therefore sits exactly where it says it does.
        let db = vec![(0, "0777".to_owned()), (1, "888".to_owned())];

        let report = reconcile_custom_emoji_set(&remote, &db);

        assert!(report.misplaced.is_empty());
        assert!(report.orphans.is_empty());
        assert!(report.missing.is_empty(), "{:?}", report.missing);
        assert_eq!(report.non_canonical, vec![(0, "0777".to_owned())]);
        assert!(
            !report.is_aligned(),
            "a row the claim guard cannot see is not an aligned set",
        );
    }

    /// The canonical form itself must never be flagged, or every set reports DRIFTED and the signal
    /// is worth nothing.
    #[test]
    fn canonical_ids_are_never_flagged_as_non_canonical() {
        let (remote, db) = aligned(200);

        let report = reconcile_custom_emoji_set(&remote, &db);

        assert!(report.non_canonical.is_empty());
        assert!(report.is_aligned());
    }

    /// The schema has no `CHECK (set_slot_index >= 0)`, so a negative index is representable. It has
    /// no physical position to be in place at, but the row must still be reported with its REAL
    /// index rather than silently skipped.
    #[test]
    fn a_negative_slot_index_is_reported_not_dropped() {
        let remote = vec![777, 888];
        let db = vec![(-1, "888".to_owned()), (0, "777".to_owned())];

        let report = reconcile_custom_emoji_set(&remote, &db);

        assert_eq!(report.db_len, 2);
        assert_eq!(
            report.misplaced,
            vec![CustomEmojiMisplacedSlot {
                db_index: -1,
                remote_index: 1,
            }]
        );
        assert!(report.missing.is_empty());
        assert!(report.orphans.is_empty());
    }

    /// Identical avatars render to byte-identical PNGs and Telegram dedups them into ONE document,
    /// so two rows sharing an id is legal. Two things must hold at once:
    ///
    /// * the row already in place keeps its own position — handing it to the sibling would report
    ///   BOTH as drifted and invent a repair; and
    /// * the sibling is MISPLACED, pointing at the position that document really occupies.
    ///
    /// The sibling is emphatically NOT `missing`. `missing` means "Telegram does not have this
    /// document" — a dangling badge, the one shape an operator must act on — and `888` is right
    /// there at position 1. Reporting it as missing is an artefact of consuming the position while
    /// classifying the row, and it points the operator at a repair for a set that merely has two
    /// peers wearing the same avatar.
    #[test]
    fn a_shared_document_misplaces_the_sibling_and_never_calls_it_missing() {
        let remote = vec![777, 888];
        // Index 1 is in place; index 0 claims the same document.
        let db = vec![(0, "888".to_owned()), (1, "888".to_owned())];

        let report = reconcile_custom_emoji_set(&remote, &db);

        assert_eq!(
            report.misplaced,
            vec![CustomEmojiMisplacedSlot {
                db_index: 0,
                remote_index: 1,
            }],
            "the sibling points at position 1, where its document actually is",
        );
        assert!(
            report.missing.is_empty(),
            "a document that exists remotely is never missing: {:?}",
            report.missing,
        );
        // 777 really is claimed by nobody, so it stays an orphan: sharing changed the CLASSIFICATION
        // of the row, not the consuming rule that decides orphanhood.
        assert_eq!(report.orphans, vec![(0, 777)]);
    }

    /// Three rows on two copies of one document. The two in-place-eligible claims take the two
    /// copies; the third still resolves to a real position rather than being called missing.
    #[test]
    fn more_rows_than_copies_still_never_produces_a_missing_row() {
        let remote = vec![500, 500];
        let db = rows(&[(0, 500), (1, 500), (9, 500)]);

        let report = reconcile_custom_emoji_set(&remote, &db);

        assert!(report.missing.is_empty());
        assert!(report.orphans.is_empty());
        assert_eq!(
            report.misplaced,
            vec![CustomEmojiMisplacedSlot {
                db_index: 9,
                remote_index: 0,
            }],
            "the surplus row reports the LOWEST position holding its document, deterministically",
        );
    }

    /// Every remote document referenced, but the whole tail shifted by one — the shape a single
    /// stray append leaves behind. Lengths are equal here, so nothing is orphaned or missing; the
    /// verdict has to come from the POSITIONS.
    #[test]
    fn reports_a_uniformly_shifted_tail_as_drift() {
        let remote = vec![10, 11, 12, 13];
        let db = rows(&[(0, 10), (1, 12), (2, 13), (3, 11)]);

        let report = reconcile_custom_emoji_set(&remote, &db);

        assert!(!report.is_aligned());
        assert!(report.orphans.is_empty());
        assert!(report.missing.is_empty());
        assert_eq!(report.misplaced.len(), 3);
    }

    /// Two remote positions holding the SAME document id. Telegram should never produce this, but
    /// the reconciliation is a diagnostic and has to describe what is actually there — and the one
    /// thing it must not do is answer differently depending on which candidate it happened to look
    /// at first. That "whichever row came back first" non-determinism is the exact failure class
    /// this campaign exists to remove, so the tie-break is pinned: LOWEST unclaimed position, rows
    /// taken in index order.
    #[test]
    fn a_duplicated_remote_document_is_resolved_lowest_position_first() {
        // Neither row is in place (there is no position 5 or 7), so both fall to the tie-break.
        let remote = vec![500, 500];
        let db = rows(&[(5, 500), (7, 500)]);

        let report = reconcile_custom_emoji_set(&remote, &db);

        assert_eq!(
            report.misplaced,
            vec![
                CustomEmojiMisplacedSlot {
                    db_index: 5,
                    remote_index: 0,
                },
                CustomEmojiMisplacedSlot {
                    db_index: 7,
                    remote_index: 1,
                },
            ],
            "the lower slot index must take the lower remote position",
        );
        assert!(report.orphans.is_empty());
        assert!(report.missing.is_empty());
    }

    /// The same tie-break with only one claimant: the surplus copy is an orphan at the HIGHER
    /// position, never the lower one.
    #[test]
    fn a_duplicated_remote_document_strands_its_higher_copy() {
        let remote = vec![500, 500];
        let db = rows(&[(9, 500)]);

        let report = reconcile_custom_emoji_set(&remote, &db);

        assert_eq!(
            report.misplaced,
            vec![CustomEmojiMisplacedSlot {
                db_index: 9,
                remote_index: 0,
            }]
        );
        assert_eq!(report.orphans, vec![(1, 500)]);
        assert!(report.missing.is_empty());
    }

    #[derive(Clone, Default)]
    struct FakeCustomEmojiSetReader {
        layout: Option<CustomEmojiSetLayout>,
        error: Option<String>,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl FakeCustomEmojiSetReader {
        fn with_documents(short_name: &str, document_ids: Vec<i64>) -> Self {
            Self {
                layout: Some(CustomEmojiSetLayout {
                    short_name: short_name.to_owned(),
                    document_ids,
                }),
                ..Self::default()
            }
        }

        fn failing(message: &str) -> Self {
            Self {
                error: Some(message.to_owned()),
                ..Self::default()
            }
        }
    }

    impl CustomEmojiSetReader for FakeCustomEmojiSetReader {
        fn sticker_set_layout<'a>(
            &'a self,
            short_name: &'a str,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Option<CustomEmojiSetLayout>, CustomEmojiSetReadError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.calls.lock().unwrap().push(short_name.to_owned());
                match &self.error {
                    Some(message) => Err(CustomEmojiSetReadError::new(message.clone())),
                    None => Ok(self.layout.clone()),
                }
            })
        }
    }

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    /// Seeds a set whose slot rows sit at `indices`, each claiming `900_000 + index`.
    async fn seed_set(store: &SqliteStore, set_index: i64, set_name: &str, indices: &[i64]) {
        let set = store
            .upsert_custom_emoji_set(set_index, set_name)
            .await
            .unwrap();
        for index in indices {
            let remote_peer_id = store
                .upsert_remote_peer(
                    &RemotePeerKey::new(ImType::Qq, PeerType::User, format!("{set_index}-{index}")),
                    Some("Member"),
                    None,
                    None,
                )
                .await
                .unwrap();
            store
                .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                    slot_number: set_index * 200 + index,
                    remote_peer_id,
                    set_id: set.id,
                    set_slot_index: *index,
                    avatar_hash: format!("hash-{set_index}-{index}"),
                    custom_emoji_id: (900_000 + index).to_string(),
                })
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn verifies_an_aligned_set() {
        let store = migrated_store().await;
        seed_set(&store, 0, "teleporter_ce_0_by_bot", &[0, 1, 2]).await;
        let reader = FakeCustomEmojiSetReader::with_documents(
            "teleporter_ce_0_by_bot",
            vec![900_000, 900_001, 900_002],
        );
        let verifier = StoreCustomEmojiSetVerifier::new(store, reader.clone());

        let verification = verifier.verify_set(0).await.unwrap();

        let CustomEmojiSetVerification::Compared {
            set_name,
            reconciliation,
        } = verification
        else {
            panic!("expected a comparison, got {verification:?}");
        };
        assert_eq!(set_name, "teleporter_ce_0_by_bot");
        assert!(reconciliation.is_aligned());
        assert_eq!(
            *reader.calls.lock().unwrap(),
            vec!["teleporter_ce_0_by_bot".to_owned()],
            "exactly one getStickerSet, for the requested set only",
        );
    }

    /// An unknown pool position must not spend a Telegram round trip (and its flood budget) on a
    /// typo.
    #[tokio::test]
    async fn an_unknown_set_index_says_so_without_any_round_trip() {
        let store = migrated_store().await;
        seed_set(&store, 0, "teleporter_ce_0_by_bot", &[0]).await;
        let reader = FakeCustomEmojiSetReader::with_documents("teleporter_ce_0_by_bot", vec![]);
        let verifier = StoreCustomEmojiSetVerifier::new(store, reader.clone());

        let verification = verifier.verify_set(7).await.unwrap();

        assert_eq!(verification, CustomEmojiSetVerification::UnknownSet);
        assert!(reader.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_set_telegram_does_not_have_is_reported_with_its_dangling_row_count() {
        let store = migrated_store().await;
        seed_set(&store, 0, "teleporter_ce_0_by_bot", &[0, 1]).await;
        let verifier = StoreCustomEmojiSetVerifier::new(store, FakeCustomEmojiSetReader::default());

        let verification = verifier.verify_set(0).await.unwrap();

        assert_eq!(
            verification,
            CustomEmojiSetVerification::RemoteMissing {
                set_name: "teleporter_ce_0_by_bot".to_owned(),
                db_slot_count: 2,
            }
        );
    }

    /// A read failure is a REPORT, not an `Err`: the control dispatcher only logs errors, so
    /// returning one here would answer the operator with silence.
    #[tokio::test]
    async fn a_failed_read_is_reported_rather_than_swallowed() {
        let store = migrated_store().await;
        seed_set(&store, 0, "teleporter_ce_0_by_bot", &[0]).await;
        let verifier = StoreCustomEmojiSetVerifier::new(
            store.clone(),
            FakeCustomEmojiSetReader::failing("FLOOD_WAIT_600"),
        );

        let verification = verifier.verify_set(0).await.unwrap();

        assert_eq!(
            verification,
            CustomEmojiSetVerification::RemoteUnreadable {
                set_name: "teleporter_ce_0_by_bot".to_owned(),
                message: "FLOOD_WAIT_600".to_owned(),
            }
        );
        // Read-only: the ledger is exactly as it was.
        let set = store.custom_emoji_set_by_index(0).await.unwrap().unwrap();
        assert_eq!(
            store
                .custom_emoji_slot_layout_in_set(set.id)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    /// `getStickerSet` was asked by short name; a different name coming back means the positions
    /// below describe some other set entirely, so it must not be reported as drift.
    #[tokio::test]
    async fn a_reply_about_a_different_set_is_not_reported_as_drift() {
        let store = migrated_store().await;
        seed_set(&store, 0, "teleporter_ce_0_by_bot", &[0]).await;
        let verifier = StoreCustomEmojiSetVerifier::new(
            store,
            FakeCustomEmojiSetReader::with_documents("someone_elses_pack", vec![1, 2, 3]),
        );

        let verification = verifier.verify_set(0).await.unwrap();

        let CustomEmojiSetVerification::RemoteUnreadable { message, .. } = verification else {
            panic!("expected an unreadable report, got {verification:?}");
        };
        assert!(message.contains("someone_elses_pack"), "{message}");
    }

    /// The store read backing the comparison must NOT be the truncation gate's deliberately lossy
    /// prefix query: a set with a negative index and a non-numeric id has to reach `reconcile`
    /// intact.
    #[tokio::test]
    async fn the_store_read_keeps_rows_the_truncation_gate_would_drop() {
        let store = migrated_store().await;
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        for (index, id) in [(-1i64, "junk"), (0, "900000")] {
            let remote_peer_id = store
                .upsert_remote_peer(
                    &RemotePeerKey::new(ImType::Qq, PeerType::User, format!("peer{index}")),
                    Some("Member"),
                    None,
                    None,
                )
                .await
                .unwrap();
            store
                .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                    slot_number: index + 10,
                    remote_peer_id,
                    set_id: set.id,
                    set_slot_index: index,
                    avatar_hash: format!("hash{index}"),
                    custom_emoji_id: id.to_owned(),
                })
                .await
                .unwrap();
        }
        let verifier = StoreCustomEmojiSetVerifier::new(
            store,
            FakeCustomEmojiSetReader::with_documents("teleporter_ce_0_by_bot", vec![900_000]),
        );

        let verification = verifier.verify_set(0).await.unwrap();

        let CustomEmojiSetVerification::Compared { reconciliation, .. } = verification else {
            panic!("expected a comparison, got {verification:?}");
        };
        assert_eq!(reconciliation.db_len, 2, "neither row may be dropped");
        assert_eq!(reconciliation.missing, vec![(-1, "junk".to_owned())]);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use image::{ImageBuffer, ImageFormat, Rgba, RgbaImage};

    use super::{
        AvatarCustomEmojiPublisher, CustomEmojiAssetPublishRequest, CustomEmojiAssetPublisher,
        CustomEmojiAvatarAsset, CustomEmojiAvatarRenderError, CustomEmojiAvatarRenderer,
        CustomEmojiPublishError, CustomEmojiPublishReceipt, CustomEmojiPublishRequest,
        CustomEmojiPublisher, CustomEmojiPurger, CustomEmojiRefreshOptions,
        CustomEmojiRefreshOptionsError, CustomEmojiRefreshService, CustomEmojiSetDeleteError,
        CustomEmojiSetDeleteOutcome, CustomEmojiSetDeleter, CustomEmojiSlotLocation,
        CustomEmojiSlotPlanError, CustomEmojiSlotPlanner, DEFAULT_CUSTOM_EMOJI_AVATAR_SIZE,
        SerializedCustomEmojiAssetPublisher, StoreCustomEmojiPurger,
        TELEGRAM_CUSTOM_EMOJI_SET_CAPACITY,
    };
    use crate::domain::{Endpoint, ImType, PeerType, RemoteChatKey, RemotePeerKey};
    use crate::services::{AvatarFetchError, AvatarFetcher};
    use crate::store::{CustomEmojiSlotAssignment, SqliteStore};

    #[derive(Clone, Default)]
    struct FakeCustomEmojiPublisher {
        requests: Arc<Mutex<Vec<CustomEmojiPublishRequest>>>,
        fail: bool,
        /// When set, every publish fails with a 420 carrying this retry-after (account-level throttle
        /// simulation), so the refresh pass should abort.
        flood_secs: Option<u32>,
        /// Yield once mid-publish, widening the window between slot allocation and the slot upsert so
        /// a concurrency test deterministically interleaves two allocations (exercising the
        /// allocation lock that prevents a UNIQUE(slot_number) collision).
        yield_mid_publish: bool,
        /// When set, every publish parks on this semaphore (consuming one permit) after recording
        /// its request. `refresh_peer` holds the allocation lock across publish, so a test can pin
        /// the winning job mid-publish while a concurrent same-peer job runs its pre-lock
        /// `existing` read and parks on the lock — then release permits to let publishes proceed.
        publish_gate: Option<Arc<tokio::sync::Semaphore>>,
        custom_emoji_id: Option<String>,
        /// When set, every publish is REFUSED as layout drift (the publisher proved the remote set
        /// is not shaped the way the database says), which must seal the set rather than retry.
        layout_drift: bool,
        /// When set, every publish is REFUSED as a blocked replace, which must block the SLOT ROW
        /// and leave the set appendable.
        replace_blocked: bool,
    }

    impl FakeCustomEmojiPublisher {
        /// Refuses every publish as layout drift.
        fn refusing_layout_drift() -> Self {
            Self {
                layout_drift: true,
                ..Self::default()
            }
        }

        /// Refuses every publish as a blocked replace (this slot's position holds another row's
        /// document).
        fn refusing_replace_blocked() -> Self {
            Self {
                replace_blocked: true,
                ..Self::default()
            }
        }

        /// Both durable-state conclusions at once — what the gateway reports when a replace finds no
        /// remote set at all.
        fn refusing_set_missing() -> Self {
            Self {
                layout_drift: true,
                replace_blocked: true,
                ..Self::default()
            }
        }

        fn failing() -> Self {
            Self {
                requests: Arc::new(Mutex::new(Vec::new())),
                fail: true,
                flood_secs: None,
                yield_mid_publish: false,
                publish_gate: None,
                custom_emoji_id: None,
                layout_drift: false,
                replace_blocked: false,
            }
        }

        fn failing_with_flood(secs: u32) -> Self {
            Self {
                requests: Arc::new(Mutex::new(Vec::new())),
                fail: true,
                flood_secs: Some(secs),
                yield_mid_publish: false,
                publish_gate: None,
                custom_emoji_id: None,
                layout_drift: false,
                replace_blocked: false,
            }
        }

        fn yielding() -> Self {
            Self {
                yield_mid_publish: true,
                ..Self::default()
            }
        }

        fn gated() -> (Self, Arc<tokio::sync::Semaphore>) {
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            (
                Self {
                    publish_gate: Some(gate.clone()),
                    ..Self::default()
                },
                gate,
            )
        }

        fn with_custom_emoji_id(mut self, custom_emoji_id: &str) -> Self {
            self.custom_emoji_id = Some(custom_emoji_id.to_owned());
            self
        }

        fn requests(&self) -> Vec<CustomEmojiPublishRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl CustomEmojiPublisher for FakeCustomEmojiPublisher {
        fn publish_custom_emoji<'a>(
            &'a self,
            request: CustomEmojiPublishRequest,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<CustomEmojiPublishReceipt, CustomEmojiPublishError>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.requests.lock().unwrap().push(request.clone());
                if let Some(gate) = &self.publish_gate {
                    gate.acquire()
                        .await
                        .expect("test publish gate semaphore is never closed")
                        .forget();
                }
                if self.yield_mid_publish {
                    tokio::task::yield_now().await;
                }
                if let Some(secs) = self.flood_secs {
                    return Err(CustomEmojiPublishError::rate_limited(
                        "Telegram custom emoji gateway error: rpc error 420: FLOOD_WAIT \
                         caused by stickers.createStickerSet",
                        secs,
                    ));
                }
                // Built field-wise rather than via the single-conclusion constructors, so a fake can
                // reproduce the case where BOTH are true (a replace against a set that is gone).
                if self.replace_blocked || self.layout_drift {
                    return Err(CustomEmojiPublishError {
                        message: match (self.layout_drift, self.replace_blocked) {
                            (true, true) => "set teleporter_ce_0_by_bot does not exist remotely, \
                                             so slot index 0 cannot be replaced"
                                .to_owned(),
                            (true, false) => "set teleporter_ce_0_by_bot holds 5 documents but \
                                              slot index 0 was expected at the end"
                                .to_owned(),
                            _ => "document 555 at slot index 0 belongs to slot row 9, not this one"
                                .to_owned(),
                        },
                        retry_after_secs: None,
                        layout_drift: self.layout_drift,
                        replace_blocked: self.replace_blocked,
                    });
                }
                if self.fail {
                    return Err(CustomEmojiPublishError::new("publish failed"));
                }

                Ok(CustomEmojiPublishReceipt::new(
                    self.custom_emoji_id
                        .clone()
                        .unwrap_or_else(|| format!("emoji-{}", request.slot_number)),
                ))
            })
        }
    }

    #[derive(Clone, Default)]
    struct FakeAvatarFetcher {
        responses: HashMap<String, Result<Vec<u8>, AvatarFetchError>>,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl FakeAvatarFetcher {
        fn with_response(mut self, url: &str, response: Result<Vec<u8>, AvatarFetchError>) -> Self {
            self.responses.insert(url.to_owned(), response);
            self
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl AvatarFetcher for FakeAvatarFetcher {
        fn fetch_avatar<'a>(
            &'a self,
            url: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, AvatarFetchError>> + Send + 'a>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push(url.to_owned());
                self.responses
                    .get(url)
                    .cloned()
                    .unwrap_or_else(|| Err(AvatarFetchError::new("missing fake avatar response")))
            })
        }
    }

    #[derive(Clone, Default)]
    struct FakeCustomEmojiAssetPublisher {
        requests: Arc<Mutex<Vec<CustomEmojiAssetPublishRequest>>>,
    }

    impl FakeCustomEmojiAssetPublisher {
        fn requests(&self) -> Vec<CustomEmojiAssetPublishRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl CustomEmojiAssetPublisher for FakeCustomEmojiAssetPublisher {
        fn publish_custom_emoji_asset<'a>(
            &'a self,
            request: CustomEmojiAssetPublishRequest,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<CustomEmojiPublishReceipt, CustomEmojiPublishError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                let slot_number = request.request.slot_number;
                self.requests.lock().unwrap().push(request);
                Ok(CustomEmojiPublishReceipt::new(format!(
                    "asset-emoji-{slot_number}"
                )))
            })
        }
    }

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    fn refresh_options(total_slots: i64) -> CustomEmojiRefreshOptions {
        // Disable inter-publish pacing so the existing unit tests do not block on real time; the
        // pacing behavior itself is covered by `refresh_paces_successive_publishes`.
        CustomEmojiRefreshOptions::new("teleporter_bot", total_slots)
            .unwrap()
            .with_request_interval(Duration::ZERO)
    }

    fn png_bytes(image: RgbaImage) -> Vec<u8> {
        let mut cursor = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut cursor, ImageFormat::Png)
            .expect("test image should encode as PNG");
        cursor.into_inner()
    }

    fn gif_bytes(image: RgbaImage) -> Vec<u8> {
        let mut cursor = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut cursor, ImageFormat::Gif)
            .expect("test image should encode as GIF");
        cursor.into_inner()
    }

    fn publish_request(avatar_url: Option<&str>) -> CustomEmojiPublishRequest {
        CustomEmojiPublishRequest {
            remote_peer: crate::store::StoredRemotePeer {
                id: crate::domain::RemotePeerId(7),
                key: RemotePeerKey::new(ImType::Qq, PeerType::User, "10001"),
                profile_name: Some("Alice".to_owned()),
                avatar_url: avatar_url.map(str::to_owned),
                avatar_hash: Some("hash-new".to_owned()),
            },
            avatar_hash: "hash-new".to_owned(),
            slot_number: 9,
            set_id: 3,
            set_index: 0,
            set_name: "teleporter_ce_0_by_teleporter_bot".to_owned(),
            set_slot_index: 9,
            existing_custom_emoji_id: None,
            own_slot_id: Some(1),
        }
    }

    #[test]
    fn default_planner_uses_telegram_set_capacity() {
        let planner = CustomEmojiSlotPlanner::default();

        assert_eq!(planner.set_capacity(), TELEGRAM_CUSTOM_EMOJI_SET_CAPACITY);
        assert_eq!(
            planner.locate(199).unwrap(),
            CustomEmojiSlotLocation {
                slot_number: 199,
                set_index: 0,
                set_slot_index: 199,
            }
        );
        assert_eq!(
            planner.locate(200).unwrap(),
            CustomEmojiSlotLocation {
                slot_number: 200,
                set_index: 1,
                set_slot_index: 0,
            }
        );
    }

    #[test]
    fn set_name_uses_bot_username_suffix() {
        let name = CustomEmojiSlotPlanner::default()
            .set_name(3, "teleporter_bot")
            .unwrap();

        assert_eq!(name.as_str(), "teleporter_ce_3_by_teleporter_bot");
    }

    #[test]
    fn preferred_slot_number_is_stable_for_remote_peer_key() {
        let planner = CustomEmojiSlotPlanner::default();
        let key = RemotePeerKey::new(ImType::Qq, PeerType::User, "12345");
        let total_slots = planner.set_capacity() * 32;

        let first = planner.preferred_slot_number(&key, total_slots).unwrap();
        let second = planner.preferred_slot_number(&key, total_slots).unwrap();

        assert_eq!(first, second);
        assert!((0..total_slots).contains(&first));
    }

    #[test]
    fn peer_type_is_part_of_stable_slot_hash() {
        let planner = CustomEmojiSlotPlanner::default();
        let total_slots = planner.set_capacity() * 32;

        let user = planner
            .preferred_slot_number(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "42"),
                total_slots,
            )
            .unwrap();
        let group = planner
            .preferred_slot_number(
                &RemotePeerKey::new(ImType::Qq, PeerType::Group, "42"),
                total_slots,
            )
            .unwrap();

        assert_ne!(user, group);
    }

    #[test]
    fn probe_slot_number_wraps_within_total_slots() {
        let planner = CustomEmojiSlotPlanner::default();

        assert_eq!(planner.probe_slot_number(9, 0, 10).unwrap(), 9);
        assert_eq!(planner.probe_slot_number(9, 1, 10).unwrap(), 0);
        assert_eq!(planner.probe_slot_number(9, 3, 10).unwrap(), 2);
    }

    #[test]
    fn planner_rejects_invalid_values() {
        assert_eq!(
            CustomEmojiSlotPlanner::new(0),
            Err(CustomEmojiSlotPlanError::InvalidSetCapacity(0))
        );
        assert_eq!(
            CustomEmojiSlotPlanner::default().locate(-1),
            Err(CustomEmojiSlotPlanError::NegativeSlotNumber(-1))
        );
        assert_eq!(
            CustomEmojiSlotPlanner::default().set_name(-1, "bot"),
            Err(CustomEmojiSlotPlanError::NegativeSetIndex(-1))
        );
        assert_eq!(
            CustomEmojiSlotPlanner::default().set_name(0, ""),
            Err(CustomEmojiSlotPlanError::BlankBotUsername)
        );
        assert_eq!(
            CustomEmojiSlotPlanner::default()
                .preferred_slot_number(&RemotePeerKey::new(ImType::Qq, PeerType::User, "1"), 0,),
            Err(CustomEmojiSlotPlanError::InvalidTotalSlots(0))
        );
    }

    #[test]
    fn refresh_options_validate_bot_username_slots_and_limit() {
        assert_eq!(
            CustomEmojiRefreshOptions::new("teleporter_bot", 0),
            Err(CustomEmojiRefreshOptionsError::InvalidTotalSlots(0))
        );
        assert!(matches!(
            CustomEmojiRefreshOptions::new("bad-name", 10),
            Err(CustomEmojiRefreshOptionsError::InvalidBotUsername(_))
        ));
        assert_eq!(
            refresh_options(10).with_limit(0),
            Err(CustomEmojiRefreshOptionsError::ZeroLimit)
        );
    }

    #[test]
    fn avatar_renderer_normalizes_input_to_square_png() {
        let mut image = ImageBuffer::from_pixel(4, 2, Rgba([255, 0, 0, 255]));
        for y in 0..2 {
            for x in 2..4 {
                image.put_pixel(x, y, Rgba([0, 0, 255, 255]));
            }
        }
        let renderer = CustomEmojiAvatarRenderer::new(2).unwrap();

        let asset = renderer.render_png(&png_bytes(image)).unwrap();

        assert_eq!(asset.width, 2);
        assert_eq!(asset.height, 2);
        assert_eq!(asset.mime_type, "image/png");
        let decoded = image::load_from_memory(&asset.bytes).unwrap().to_rgba8();
        assert_eq!(decoded.width(), 2);
        assert_eq!(decoded.height(), 2);
        let left = decoded.get_pixel(0, 0);
        let right = decoded.get_pixel(1, 0);
        assert!(left[0] > left[2]);
        assert!(right[2] > right[0]);
        assert_eq!(
            CustomEmojiAvatarRenderer::default().size(),
            DEFAULT_CUSTOM_EMOJI_AVATAR_SIZE
        );
    }

    #[test]
    fn avatar_renderer_renders_gif_avatar_to_png_badge() {
        // QQ animated avatars are GIFs; previously the renderer rejected them ("The image format Gif
        // is not supported") so those senders never got a badge. The first frame must render to a
        // square PNG badge like any other avatar.
        let image = ImageBuffer::from_pixel(8, 8, Rgba([0, 200, 0, 255]));
        let renderer = CustomEmojiAvatarRenderer::new(16).unwrap();

        let asset = renderer
            .render_png(&gif_bytes(image))
            .expect("a GIF avatar must render to a PNG badge");

        assert_eq!(asset.mime_type, "image/png");
        assert_eq!((asset.width, asset.height), (16, 16));
        assert!(image::load_from_memory(&asset.bytes).is_ok());
    }

    #[test]
    fn avatar_renderer_rejects_invalid_input_and_zero_size() {
        assert!(matches!(
            CustomEmojiAvatarRenderer::new(0),
            Err(CustomEmojiAvatarRenderError::ZeroSize)
        ));
        assert!(matches!(
            CustomEmojiAvatarRenderer::default().render_png(b"not an image"),
            Err(CustomEmojiAvatarRenderError::Image(_))
        ));
    }

    #[tokio::test]
    async fn avatar_custom_emoji_publisher_fetches_renders_and_delegates_asset() {
        let image = ImageBuffer::from_pixel(8, 4, Rgba([8, 200, 20, 255]));
        let fetcher = FakeAvatarFetcher::default()
            .with_response("https://example.com/avatar.png", Ok(png_bytes(image)));
        let asset_publisher = FakeCustomEmojiAssetPublisher::default();
        let publisher = AvatarCustomEmojiPublisher::new(fetcher.clone(), asset_publisher.clone())
            .with_avatar_renderer(CustomEmojiAvatarRenderer::new(16).unwrap());

        let receipt = publisher
            .publish_custom_emoji(publish_request(Some("https://example.com/avatar.png")))
            .await
            .unwrap();

        assert_eq!(receipt.custom_emoji_id, "asset-emoji-9");
        assert_eq!(fetcher.calls(), vec!["https://example.com/avatar.png"]);
        let requests = asset_publisher.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].request.slot_number, 9);
        assert_eq!(requests[0].avatar.width, 16);
        assert_eq!(requests[0].avatar.height, 16);
        assert_eq!(requests[0].avatar.mime_type, "image/png");
        assert!(image::load_from_memory(&requests[0].avatar.bytes).is_ok());
    }

    #[tokio::test]
    async fn avatar_custom_emoji_publisher_requires_avatar_url() {
        let publisher = AvatarCustomEmojiPublisher::new(
            FakeAvatarFetcher::default(),
            FakeCustomEmojiAssetPublisher::default(),
        );

        let error = publisher
            .publish_custom_emoji(publish_request(None))
            .await
            .unwrap_err();

        assert_eq!(error.message, "remote peer has no avatar URL");
    }

    #[tokio::test]
    async fn serialized_asset_publisher_runs_one_publish_at_a_time() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone, Default)]
        struct ConcurrencyTrackingAssetPublisher {
            in_flight: Arc<AtomicUsize>,
            max_in_flight: Arc<AtomicUsize>,
        }

        impl CustomEmojiAssetPublisher for ConcurrencyTrackingAssetPublisher {
            fn publish_custom_emoji_asset<'a>(
                &'a self,
                request: CustomEmojiAssetPublishRequest,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<CustomEmojiPublishReceipt, CustomEmojiPublishError>>
                        + Send
                        + 'a,
                >,
            > {
                Box::pin(async move {
                    let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    self.max_in_flight.fetch_max(current, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    self.in_flight.fetch_sub(1, Ordering::SeqCst);
                    Ok(CustomEmojiPublishReceipt::new(format!(
                        "emoji-{}",
                        request.request.slot_number
                    )))
                })
            }
        }

        fn asset_request(slot_number: i64) -> CustomEmojiAssetPublishRequest {
            let mut request = publish_request(Some("https://example.com/avatar.png"));
            request.slot_number = slot_number;
            CustomEmojiAssetPublishRequest {
                request,
                avatar: CustomEmojiAvatarAsset {
                    bytes: vec![1, 2, 3, 4],
                    width: 100,
                    height: 100,
                    mime_type: "image/png",
                },
            }
        }

        let tracker = ConcurrencyTrackingAssetPublisher::default();
        let publisher = Arc::new(SerializedCustomEmojiAssetPublisher::new(tracker.clone()));

        // Two publishes on SEPARATE tasks, each dropping its receipt as soon as it has one. The gate
        // must keep only one in flight; without it both would enter the inner publisher before
        // either's sleep completes.
        //
        // Separate tasks, not `join!` on one: the permit now rides the receipt (see
        // `CustomEmojiPublishGuard`), so two publishes awaited inside a single scope that keeps both
        // receipts alive would self-deadlock on the one permit — which is exactly the contract this
        // arrangement documents.
        let mut handles = Vec::new();
        for slot_number in [0, 1] {
            let publisher = publisher.clone();
            handles.push(tokio::spawn(async move {
                publisher
                    .publish_custom_emoji_asset(asset_request(slot_number))
                    .await
                    .map(|receipt| receipt.custom_emoji_id)
            }));
        }
        for handle in handles {
            handle.await.unwrap().unwrap();
        }

        assert_eq!(tracker.max_in_flight.load(Ordering::SeqCst), 1);
    }

    /// THE B5 FIX, stated as the property it actually is: a live receipt still holds the
    /// account-wide publish permit, so no other publish can start until the holder drops it.
    ///
    /// This is what makes "published remotely" and "recorded in the database" one indivisible step
    /// from the next publisher's point of view. `refresh_peer` writes its slot row while holding the
    /// receipt, so a second refresh of the same peer can never enter the gate during the window
    /// where the remote set already holds the new document but the database still names the old one
    /// — the window in which it would have read its own position as an unclaimed lost write and
    /// replaced a second time, leaving the row pointing at a document that no longer exists.
    ///
    /// Asserted here rather than through a two-service race because a race test cannot fail
    /// reliably: it only catches the bug when the scheduler happens to interleave the two tasks
    /// inside a window of a few microseconds. This one fails every time without the fix — the
    /// second publish simply runs.
    #[tokio::test]
    async fn a_live_receipt_keeps_the_publish_gate_shut() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone, Default)]
        struct CountingAssetPublisher {
            entered: Arc<AtomicUsize>,
        }

        impl CustomEmojiAssetPublisher for CountingAssetPublisher {
            fn publish_custom_emoji_asset<'a>(
                &'a self,
                request: CustomEmojiAssetPublishRequest,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<CustomEmojiPublishReceipt, CustomEmojiPublishError>>
                        + Send
                        + 'a,
                >,
            > {
                Box::pin(async move {
                    self.entered.fetch_add(1, Ordering::SeqCst);
                    Ok(CustomEmojiPublishReceipt::new(format!(
                        "emoji-{}",
                        request.request.slot_number
                    )))
                })
            }
        }

        fn asset_request(slot_number: i64) -> CustomEmojiAssetPublishRequest {
            let mut request = publish_request(Some("https://example.com/avatar.png"));
            request.slot_number = slot_number;
            CustomEmojiAssetPublishRequest {
                request,
                avatar: CustomEmojiAvatarAsset {
                    bytes: vec![1, 2, 3, 4],
                    width: 100,
                    height: 100,
                    mime_type: "image/png",
                },
            }
        }

        let inner = CountingAssetPublisher::default();
        let publisher = Arc::new(SerializedCustomEmojiAssetPublisher::new(inner.clone()));

        let receipt = publisher
            .publish_custom_emoji_asset(asset_request(0))
            .await
            .unwrap();
        assert!(
            receipt.publish_guard.is_some(),
            "a gated publish must hand its permit to the caller",
        );

        let waiter = tokio::spawn({
            let publisher = publisher.clone();
            async move {
                publisher
                    .publish_custom_emoji_asset(asset_request(1))
                    .await
                    .map(|receipt| receipt.custom_emoji_id)
            }
        });
        // Give the second publish every chance to run — this is where it would have got in.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            inner.entered.load(Ordering::SeqCst),
            1,
            "the second publish must not start while the first receipt is alive",
        );

        // Dropping the receipt is what a finished `refresh_peer` does AFTER its slot row is written.
        drop(receipt);

        assert_eq!(waiter.await.unwrap().unwrap(), "emoji-1");
        assert_eq!(inner.entered.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn refresh_service_creates_slot_for_peer_with_avatar_hash() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        let remote_peer_id = store
            .upsert_remote_peer(&peer_key, Some("Alice"), None, Some("hash-new"))
            .await
            .unwrap();
        let publisher = FakeCustomEmojiPublisher::default();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let report = service.refresh_candidates().await.unwrap();

        assert_eq!(report.checked, 1);
        assert_eq!(report.refreshed, 1);
        assert!(report.is_complete_success());
        let slot = store
            .custom_emoji_slot_by_remote_peer(&peer_key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(slot.remote_peer_id, remote_peer_id);
        assert_eq!(slot.avatar_hash, "hash-new");
        assert_eq!(slot.custom_emoji_id, format!("emoji-{}", slot.slot_number));

        let requests = publisher.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].remote_peer.id, remote_peer_id);
        assert_eq!(requests[0].avatar_hash, "hash-new");
        assert_eq!(requests[0].existing_custom_emoji_id, None);
    }

    #[tokio::test]
    async fn refresh_service_does_not_badge_group_peer_without_a_surface() {
        // A group badge renders in exactly one place — the management-chat group header — so a
        // group with no management-routed chat (here: no remote_chat row at all) reaching the
        // shared refresh path (via the group-avatar refresh job) must not consume a dense-pool
        // slot or any sticker-set RPC budget.
        let store = migrated_store().await;
        let group_key = RemotePeerKey::new(ImType::Qq, PeerType::Group, "10086");
        store
            .upsert_remote_peer(&group_key, Some("Group"), None, Some("hash-group"))
            .await
            .unwrap();
        let group = store.remote_peer_by_key(&group_key).await.unwrap().unwrap();
        let publisher = FakeCustomEmojiPublisher::default();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let report = service.refresh_stored_peer(group).await.unwrap();

        assert_eq!(report.checked, 1);
        assert_eq!(report.skipped_no_badge_surface, 1);
        assert_eq!(report.refreshed, 0);
        assert!(report.is_complete_success(), "skipping is not a failure");
        assert!(publisher.requests().is_empty());
        assert!(
            store
                .custom_emoji_slot_by_remote_peer(&group_key)
                .await
                .unwrap()
                .is_none(),
            "a surfaceless group peer must never be assigned a slot"
        );
    }

    #[tokio::test]
    async fn refresh_service_does_not_badge_direct_linked_group_peer() {
        // The group HAS a chat row, but it is direct-linked: linked chats never render the
        // management header, so the badge has no surface and no slot is allocated.
        let store = migrated_store().await;
        let group_key = RemotePeerKey::new(ImType::Qq, PeerType::Group, "10086");
        store
            .upsert_remote_peer(&group_key, Some("Group"), None, Some("hash-group"))
            .await
            .unwrap();
        let remote_chat_id = store
            .upsert_remote_chat(
                &RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "10086"),
                Some("Group"),
            )
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        let group = store.remote_peer_by_key(&group_key).await.unwrap().unwrap();
        let publisher = FakeCustomEmojiPublisher::default();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let report = service.refresh_stored_peer(group).await.unwrap();

        assert_eq!(report.skipped_no_badge_surface, 1);
        assert!(publisher.requests().is_empty());
        assert!(
            store
                .custom_emoji_slot_by_remote_peer(&group_key)
                .await
                .unwrap()
                .is_none(),
            "a direct-linked group must not be assigned a slot"
        );
    }

    #[tokio::test]
    async fn refresh_service_does_not_badge_archive_routed_group_peer() {
        // The group HAS an unlinked chat row, but its endpoint has an archive: the chat routes to
        // an archive topic, not the management chat, and Telegram does not support arbitrary
        // custom emoji as topic icons yet — no surface, no slot.
        let store = migrated_store().await;
        let group_key = RemotePeerKey::new(ImType::Qq, PeerType::Group, "10086");
        store
            .upsert_remote_peer(&group_key, Some("Group"), None, Some("hash-group"))
            .await
            .unwrap();
        let chat_key =
            RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "10086");
        store
            .upsert_remote_chat(&chat_key, Some("Group"))
            .await
            .unwrap();
        store
            .upsert_endpoint_archive(&chat_key.endpoint, -1000)
            .await
            .unwrap();
        let group = store.remote_peer_by_key(&group_key).await.unwrap().unwrap();
        let publisher = FakeCustomEmojiPublisher::default();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let report = service.refresh_stored_peer(group).await.unwrap();

        assert_eq!(report.skipped_no_badge_surface, 1);
        assert!(publisher.requests().is_empty());
        assert!(
            store
                .custom_emoji_slot_by_remote_peer(&group_key)
                .await
                .unwrap()
                .is_none(),
            "an archive-routed group must not be assigned a slot"
        );
    }

    #[tokio::test]
    async fn refresh_service_badges_management_routed_group_peer() {
        // The group badge's render surface: a chat with no direct link on an archive-less
        // endpoint falls back to the management chat, whose group header shows the group's own
        // custom-emoji avatar — such a group DOES get a slot.
        let store = migrated_store().await;
        let group_key = RemotePeerKey::new(ImType::Qq, PeerType::Group, "10086");
        let group_peer_id = store
            .upsert_remote_peer(&group_key, Some("Group"), None, Some("hash-group"))
            .await
            .unwrap();
        store
            .upsert_remote_chat(
                &RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "10086"),
                Some("Group"),
            )
            .await
            .unwrap();
        let group = store.remote_peer_by_key(&group_key).await.unwrap().unwrap();
        let publisher = FakeCustomEmojiPublisher::default();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let report = service.refresh_stored_peer(group).await.unwrap();

        assert_eq!(report.checked, 1);
        assert_eq!(report.refreshed, 1);
        assert_eq!(report.skipped_no_badge_surface, 0);
        assert!(report.is_complete_success());
        let slot = store
            .custom_emoji_slot_by_remote_peer(&group_key)
            .await
            .unwrap()
            .expect("a management-routed group must be assigned a slot");
        assert_eq!(slot.remote_peer_id, group_peer_id);
        assert_eq!(publisher.requests().len(), 1);
    }

    #[tokio::test]
    async fn bulk_refresh_skips_already_badged_group_peer_without_a_surface() {
        // A group slot allocated while the group still had a badge surface is LEFT in place after
        // the group loses it, e.g. gets linked (reclaiming would desync the DB from the Telegram
        // sticker set), but the bulk badged-peer pass must stop spending sticker RPCs refreshing
        // it. Here the group has no remote_chat row at all — no surface.
        let store = migrated_store().await;
        let group_key = RemotePeerKey::new(ImType::Qq, PeerType::Group, "10086");
        let group_peer_id = store
            .upsert_remote_peer(&group_key, Some("Group"), None, Some("hash-new"))
            .await
            .unwrap();
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_teleporter_bot")
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 7,
                remote_peer_id: group_peer_id,
                set_id: set.id,
                set_slot_index: 7,
                avatar_hash: "hash-old".to_owned(),
                custom_emoji_id: "emoji-old".to_owned(),
            })
            .await
            .unwrap();
        let publisher = FakeCustomEmojiPublisher::default();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let report = service
            .refresh_im_type_candidates(ImType::Qq)
            .await
            .unwrap();

        assert_eq!(report.checked, 1);
        assert_eq!(report.skipped_no_badge_surface, 1);
        assert!(publisher.requests().is_empty());
        let slot = store
            .custom_emoji_slot_by_remote_peer(&group_key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            slot.avatar_hash, "hash-old",
            "the stale group slot must not be republished"
        );
    }

    #[tokio::test]
    async fn refresh_paces_successive_publishes_by_the_request_interval() {
        // A real (small) interval rather than a paused clock: the sqlx pool uses real-time
        // acquire timeouts that a paused tokio clock trips (`PoolTimedOut`). `sleep` never returns
        // early, so a lower-bound elapsed assertion is robust and the test still runs in ~100ms.
        let interval = Duration::from_millis(50);
        let store = migrated_store().await;
        for user_id in ["10001", "10002", "10003"] {
            store
                .upsert_remote_peer(
                    &RemotePeerKey::new(ImType::Qq, PeerType::User, user_id),
                    Some(user_id),
                    None,
                    Some(&format!("hash-{user_id}")),
                )
                .await
                .unwrap();
        }
        let publisher = FakeCustomEmojiPublisher::default();
        let options = CustomEmojiRefreshOptions::new("teleporter_bot", 400)
            .unwrap()
            .with_request_interval(interval);
        let service = CustomEmojiRefreshService::new(store, publisher.clone(), options);

        let started = std::time::Instant::now();
        let report = service.refresh_candidates().await.unwrap();

        assert_eq!(report.refreshed, 3);
        assert_eq!(publisher.requests().len(), 3);
        // Three publishes are spaced by two inter-publish gaps (the first publish is not delayed);
        // a back-to-back loop would elapse well under one gap.
        assert!(
            started.elapsed() >= interval * 2,
            "expected at least two {interval:?} inter-publish gaps, elapsed {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn refresh_service_skips_slot_when_avatar_hash_matches() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        let remote_peer_id = store
            .upsert_remote_peer(&peer_key, Some("Alice"), None, Some("hash-same"))
            .await
            .unwrap();
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_teleporter_bot")
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 7,
                remote_peer_id,
                set_id: set.id,
                set_slot_index: 7,
                avatar_hash: "hash-same".to_owned(),
                custom_emoji_id: "emoji-old".to_owned(),
            })
            .await
            .unwrap();
        let publisher = FakeCustomEmojiPublisher::default();
        let service =
            CustomEmojiRefreshService::new(store, publisher.clone(), refresh_options(400));

        let report = service.refresh_candidates().await.unwrap();

        assert_eq!(report.checked, 1);
        assert_eq!(report.unchanged, 1);
        assert!(publisher.requests().is_empty());
    }

    #[tokio::test]
    async fn refresh_service_reuses_existing_slot_when_avatar_hash_changes() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        let remote_peer_id = store
            .upsert_remote_peer(&peer_key, Some("Alice"), None, Some("hash-new"))
            .await
            .unwrap();
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_teleporter_bot")
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 7,
                remote_peer_id,
                set_id: set.id,
                set_slot_index: 7,
                avatar_hash: "hash-old".to_owned(),
                custom_emoji_id: "emoji-old".to_owned(),
            })
            .await
            .unwrap();
        let publisher = FakeCustomEmojiPublisher::default();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let report = service.refresh_candidates().await.unwrap();

        assert_eq!(report.refreshed, 1);
        let requests = publisher.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].slot_number, 7);
        assert_eq!(
            requests[0].existing_custom_emoji_id.as_deref(),
            Some("emoji-old")
        );
        let slot = store
            .custom_emoji_slot_by_remote_peer(&peer_key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(slot.slot_number, 7);
        assert_eq!(slot.avatar_hash, "hash-new");
        assert_eq!(slot.custom_emoji_id, "emoji-7");
    }

    #[tokio::test]
    async fn refresh_service_reports_full_slot_pool_without_writing_slot() {
        let store = migrated_store().await;
        let occupied_peer_id = store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "occupied"),
                Some("Occupied"),
                None,
                None,
            )
            .await
            .unwrap();
        let target_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "target");
        let target_peer_id = store
            .upsert_remote_peer(&target_key, Some("Target"), None, Some("hash-target"))
            .await
            .unwrap();
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_teleporter_bot")
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 0,
                remote_peer_id: occupied_peer_id,
                set_id: set.id,
                set_slot_index: 0,
                avatar_hash: "hash-occupied".to_owned(),
                custom_emoji_id: "emoji-occupied".to_owned(),
            })
            .await
            .unwrap();
        let publisher = FakeCustomEmojiPublisher::default();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(1));

        let report = service.refresh_candidates().await.unwrap();

        assert_eq!(report.checked, 1);
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.failures[0].remote_peer_id, target_peer_id);
        // The pool-full failure is flagged so the pass aborts and the operator gets a distinct alert.
        assert!(report.pool_exhausted);
        assert!(report.failures[0].pool_exhausted);
        assert!(
            report
                .operator_alerts()
                .iter()
                .any(|alert| alert.text.contains("pool is FULL"))
        );
        assert!(publisher.requests().is_empty());
        assert!(
            store
                .custom_emoji_slot_by_remote_peer(&target_key)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// Free slots that all sit in SEALED sets stop the whole bridge from badging new senders, and
    /// that must reach the operator through `operator_alerts()`. The log is this condition's ONLY
    /// channel — unlike a set closure it is re-derived from scratch every pass, so it deliberately
    /// does not escalate (see [`OperatorAlertKind::escalates`]).
    ///
    /// It must NOT be reported as a full pool: the two ask for opposite actions, and raising
    /// `total_slots` here only adds space nobody can reach. Leaving the condition alertless would
    /// recreate the 2026-07 failure mode exactly — badging silently stopped, nothing said so.
    #[tokio::test]
    async fn every_free_slot_being_sealed_aborts_with_its_own_alert_not_a_full_pool() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        store
            .upsert_remote_peer(&peer_key, Some("Alice"), None, Some("hash-new"))
            .await
            .unwrap();
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_teleporter_bot")
            .await
            .unwrap();
        store
            .seal_custom_emoji_set(set.id, "remote layout drift")
            .await
            .unwrap();

        let publisher = FakeCustomEmojiPublisher::default();
        // Ceiling == one set, and that set is sealed: slot 0 is free but unusable.
        let service = CustomEmojiRefreshService::new(
            store.clone(),
            publisher.clone(),
            refresh_options(TELEGRAM_CUSTOM_EMOJI_SET_CAPACITY),
        );

        let report = service.refresh_candidates().await.unwrap();

        assert_eq!(report.failures.len(), 1);
        assert!(report.failures[0].all_candidate_sets_sealed);
        assert!(!report.failures[0].pool_exhausted);
        assert!(
            report.all_candidate_sets_sealed,
            "the flag must be lifted to the report or the alert is silently dead",
        );
        assert!(!report.pool_exhausted);
        let alerts = report.operator_alerts();
        let alert = alerts
            .iter()
            .find(|alert| alert.kind == super::OperatorAlertKind::AllCandidateSetsSealed)
            .map(|alert| alert.text.as_str())
            .expect("this needs an operator");
        assert!(alert.contains("SEALED"), "{alert}");
        assert!(alert.contains("/emoji unseal"), "{alert}");
        assert!(
            !alert.contains("total_slots"),
            "raising total_slots is the WRONG action here: {alert}",
        );
        assert!(
            publisher.requests().is_empty(),
            "nothing may be published into a sealed set",
        );
    }

    #[tokio::test]
    async fn refresh_service_fills_a_set_densely_before_creating_the_next() {
        // Sequential allocation: successive peers take slots 0,1,2 — all in set 0 (set_slot_index
        // 0,1,2) — so only the first triggers a createStickerSet, instead of hash-scattering each
        // into its own sparse set.
        let store = migrated_store().await;
        let mut peer_ids = Vec::new();
        for n in 0..3 {
            peer_ids.push(
                store
                    .upsert_remote_peer(
                        &RemotePeerKey::new(ImType::Qq, PeerType::User, format!("u{n}")),
                        Some("Member"),
                        None,
                        Some(&format!("hash-{n}")),
                    )
                    .await
                    .unwrap(),
            );
        }
        let publisher = FakeCustomEmojiPublisher::default();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let report = service.refresh_candidates().await.unwrap();

        assert_eq!(report.refreshed, 3);
        assert!(report.failures.is_empty());
        let requests = publisher.requests();
        assert_eq!(requests.len(), 3);
        // Dense, sequential, all in set 0.
        for (index, request) in requests.iter().enumerate() {
            assert_eq!(request.set_index, 0, "all three peers fill set 0");
            assert_eq!(request.slot_number, index as i64);
            assert_eq!(request.set_slot_index, index as i64);
        }
    }

    #[tokio::test]
    async fn refresh_service_aborts_the_pass_on_an_account_level_flood() {
        // An account-level createStickerSet 420 (large retry-after) must ABORT the pass after the
        // first failure — not grind every remaining candidate into the same wall (the 464-create
        // storm). Three candidates, flood on the first: exactly one publish attempt, two skipped.
        let store = migrated_store().await;
        for n in 0..3 {
            store
                .upsert_remote_peer(
                    &RemotePeerKey::new(ImType::Qq, PeerType::User, format!("u{n}")),
                    Some("Member"),
                    None,
                    Some(&format!("hash-{n}")),
                )
                .await
                .unwrap();
        }
        let publisher = FakeCustomEmojiPublisher::failing_with_flood(74_569);
        let service = CustomEmojiRefreshService::new(
            store.clone(),
            publisher.clone(),
            refresh_options(400).with_request_interval(Duration::ZERO),
        );

        let report = service.refresh_candidates().await.unwrap();

        assert_eq!(report.checked, 3);
        assert_eq!(
            publisher.requests().len(),
            1,
            "the pass must abort after the first account-level flood, not hammer all candidates",
        );
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.rate_limited_secs, Some(74_569));
        assert_eq!(report.aborted_remaining, 2);
        assert!(
            report
                .operator_alerts()
                .iter()
                .any(|a| a.text.contains("throttled"))
        );
    }

    #[test]
    fn failure_class_keeps_the_real_owner_failure_after_the_bare_substring_is_gone() {
        // The ONLY failure in this repository that is genuinely about the configured set owner, in
        // its exact production wording (`adapters/telegram/custom_emoji.rs:1806`), through the two
        // wrappers it passes on the way here. Note it carries no `USER_ID_INVALID` token, which is
        // why deleting the owner arm outright would have dropped it into "other".
        let wrapped = "failed to publish custom emoji for peer#7: invalid custom emoji set owner \
                       id -1001234567890: must be a Telegram user id (createStickerSet.user_id \
                       needs a real user, not a group/channel or the bot itself)";
        assert_eq!(super::failure_class(wrapped), "owner/USER_ID_INVALID");

        // The token arm still stands on its own for the server-side rejection.
        assert_eq!(
            super::failure_class("rpc error 400: USER_ID_INVALID"),
            "owner/USER_ID_INVALID"
        );
    }

    #[test]
    fn failure_class_names_the_set_full_rejections_instead_of_burying_them_in_other() {
        // Both fixtures carry the wrappers a gateway error picks up on its way here, so a prefix
        // match would miss them — the reason this arm uses `contains`.
        assert_eq!(
            super::failure_class(
                "failed to publish custom emoji for peer#7: set teleporter_ce_7: rpc error 400: \
                 STICKERS_TOO_MUCH"
            ),
            "sticker set full"
        );
        assert_eq!(
            super::failure_class(
                "failed to publish custom emoji for peer#7: set teleporter_ce_7: rpc error 400: \
                 STICKERPACK_STICKERS_TOO_MUCH"
            ),
            "sticker set full"
        );
    }

    #[test]
    fn failure_class_no_longer_claims_every_message_that_merely_says_owner() {
        // The point of anchoring: a message that happens to mention an owner is not an owner
        // failure. The bare `contains("owner")` this replaced would have swallowed both of these.
        assert_eq!(
            super::failure_class("set teleporter_ce_3 is owned by another account"),
            "other"
        );
        assert_eq!(
            super::failure_class(
                "set teleporter_ce_3: remote layout holds 201 documents where the database \
                 expects 200; the set owner was not consulted"
            ),
            "other"
        );
    }

    #[test]
    fn failure_detail_aggregates_by_class_instead_of_joining_every_peer() {
        // Hundreds of identical createStickerSet floods collapse to ONE counted line, not a
        // multi-kilobyte join — the unreadable-log complaint this fixes.
        let mut report = super::CustomEmojiRefreshReport::default();
        for peer_id in 0..464 {
            report.failures.push(super::CustomEmojiRefreshFailure {
                remote_peer_id: crate::domain::RemotePeerId(peer_id),
                message: "rpc error 420: FLOOD_WAIT caused by stickers.createStickerSet".to_owned(),
                retry_after_secs: Some(74_569),
                pool_exhausted: false,
                all_candidate_sets_sealed: false,
                sealed_set_index: None,
            });
        }
        report.aborted_remaining = 0;

        let detail = report.failure_detail();
        assert!(
            detail.starts_with("464× createStickerSet FLOOD_WAIT"),
            "got: {detail}"
        );
        // One aggregated class with a single example peer — not 464 joined entries.
        assert_eq!(detail.matches('×').count(), 1, "got: {detail}");
        assert_eq!(detail.matches("peer#").count(), 1, "got: {detail}");
    }

    #[tokio::test]
    async fn per_peer_refresh_surfaces_operator_alert_when_pool_is_full() {
        // Regression: the LAZY per-peer path is where the pool ceiling is first hit, so it must lift
        // the failure's pool_exhausted flag to the report level or `operator_alerts()` is silently
        // dead.
        let store = migrated_store().await;
        let occupant = store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "occ"),
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_teleporter_bot")
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 0,
                remote_peer_id: occupant,
                set_id: set.id,
                set_slot_index: 0,
                avatar_hash: "h".to_owned(),
                custom_emoji_id: "e".to_owned(),
            })
            .await
            .unwrap();
        let newcomer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "newcomer");
        store
            .upsert_remote_peer(&newcomer_key, None, None, Some("hash-new"))
            .await
            .unwrap();
        let newcomer = store
            .remote_peer_by_key(&newcomer_key)
            .await
            .unwrap()
            .unwrap();
        let publisher = FakeCustomEmojiPublisher::default();
        let service = CustomEmojiRefreshService::new(store, publisher.clone(), refresh_options(1));

        let report = service.refresh_stored_peer(newcomer).await.unwrap();

        assert!(
            report.pool_exhausted,
            "per-peer path must lift pool_exhausted to the report level",
        );
        assert!(
            report
                .operator_alerts()
                .iter()
                .any(|a| a.text.contains("pool is FULL")),
            "the operator alert must fire on the per-peer (lazy) path",
        );
        assert!(publisher.requests().is_empty());
    }

    #[tokio::test]
    async fn concurrent_lazy_badging_of_two_senders_gets_distinct_slots_without_collision() {
        // Regression for the UNIQUE(slot_number) race: two senders' concurrent first-message badging
        // must serialize on the allocation lock and get DISTINCT slots — not both claim slot 0 and
        // have the second upsert violate the unique index. The yielding publisher forces the interleave
        // (without the lock this deterministically collides; with it, the loser takes the next slot).
        let store = migrated_store().await;
        let alice_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "alice");
        let bob_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "bob");
        store
            .upsert_remote_peer(&alice_key, None, None, Some("hash-a"))
            .await
            .unwrap();
        store
            .upsert_remote_peer(&bob_key, None, None, Some("hash-b"))
            .await
            .unwrap();
        let alice = store.remote_peer_by_key(&alice_key).await.unwrap().unwrap();
        let bob = store.remote_peer_by_key(&bob_key).await.unwrap().unwrap();
        let publisher = FakeCustomEmojiPublisher::yielding();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher, refresh_options(400));

        let (ra, rb) = tokio::join!(
            service.refresh_stored_peer(alice),
            service.refresh_stored_peer(bob),
        );

        // Both succeed — no StoreError from a unique-constraint violation.
        assert_eq!(ra.unwrap().refreshed, 1);
        assert_eq!(rb.unwrap().refreshed, 1);
        let slot_a = store
            .custom_emoji_slot_by_remote_peer(&alice_key)
            .await
            .unwrap()
            .unwrap();
        let slot_b = store
            .custom_emoji_slot_by_remote_peer(&bob_key)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(
            slot_a.slot_number, slot_b.slot_number,
            "the two senders must get distinct slots",
        );
        // Dense: they take the two lowest slots, 0 and 1.
        assert_eq!(slot_a.slot_number.min(slot_b.slot_number), 0);
        assert_eq!(slot_a.slot_number.max(slot_b.slot_number), 1);
    }

    #[tokio::test]
    async fn concurrent_same_peer_refreshes_allocate_only_one_slot() {
        // Regression for the SAME-peer double-allocation race: the lazy badge trigger has no
        // in-flight dedup, so two refresh jobs for one sender can both read `existing == None`
        // before either takes the allocation lock. The loser must re-read under the lock and see
        // the winner's slot — not consume its stale None, allocate a second slot, and have the
        // ON CONFLICT(remote_peer_id) upsert silently move the row (leaving an orphan sticker at
        // the old position in the Telegram set). The gated publisher pins the winner mid-publish
        // (the allocation lock is held across publish) until the loser has reached the lock.
        let store = migrated_store().await;
        let alice_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "alice");
        store
            .upsert_remote_peer(&alice_key, None, None, Some("hash-a"))
            .await
            .unwrap();
        let alice = store.remote_peer_by_key(&alice_key).await.unwrap().unwrap();
        let (publisher, gate) = FakeCustomEmojiPublisher::gated();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let (first, second, ()) = tokio::join!(
            service.refresh_stored_peer(alice.clone()),
            service.refresh_stored_peer(alice),
            async {
                // Wait for the winner to enter publish (it holds the allocation lock there)...
                while publisher.requests().is_empty() {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                // ...let the loser finish its pre-lock `existing` read (None) and park on the
                // allocation lock, then release enough permits for every publish attempt.
                tokio::time::sleep(Duration::from_millis(50)).await;
                gate.add_permits(2);
            },
        );

        let (first, second) = (first.unwrap(), second.unwrap());
        assert_eq!(
            first.refreshed + second.refreshed,
            1,
            "exactly one job publishes the badge",
        );
        assert_eq!(
            first.unchanged + second.unchanged,
            1,
            "the loser must observe the winner's slot as already up to date",
        );
        assert!(first.failures.is_empty() && second.failures.is_empty());
        assert_eq!(
            publisher.requests().len(),
            1,
            "a second publish would strand an orphan sticker in the Telegram set",
        );
        let slot = store
            .custom_emoji_slot_by_remote_peer(&alice_key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(slot.slot_number, 0);
        assert_eq!(slot.avatar_hash, "hash-a");
        assert_eq!(
            store
                .custom_emoji_slot_availability(400, TELEGRAM_CUSTOM_EMOJI_SET_CAPACITY)
                .await
                .unwrap()
                .lowest_usable,
            Some(1),
            "the peer must occupy exactly one slot, leaving no hole behind",
        );
    }

    #[tokio::test]
    async fn concurrent_same_peer_refresh_with_newer_hash_reuses_the_winners_slot_in_place() {
        // Same race, but the two jobs carry DIFFERENT avatar-hash snapshots (the avatar changed
        // between triggers). The loser's re-read under the lock finds the winner's slot with a
        // mismatched hash: it must downgrade to the in-place reuse path — replace at the winner's
        // slot, targeting the winner's published sticker — never allocate a second slot.
        let store = migrated_store().await;
        let alice_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "alice");
        store
            .upsert_remote_peer(&alice_key, None, None, Some("hash-a1"))
            .await
            .unwrap();
        let job_a = store.remote_peer_by_key(&alice_key).await.unwrap().unwrap();
        let mut job_b = job_a.clone();
        job_b.avatar_hash = Some("hash-a2".to_owned());
        let (publisher, gate) = FakeCustomEmojiPublisher::gated();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let (first, second, ()) = tokio::join!(
            service.refresh_stored_peer(job_a),
            service.refresh_stored_peer(job_b),
            async {
                while publisher.requests().is_empty() {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                gate.add_permits(2);
            },
        );

        assert_eq!(first.unwrap().refreshed, 1);
        assert_eq!(second.unwrap().refreshed, 1);
        let requests = publisher.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            (requests[0].slot_number, requests[1].slot_number),
            (0, 0),
            "the loser must replace in place at the winner's slot, not allocate a second one",
        );
        assert_eq!(requests[0].existing_custom_emoji_id, None);
        assert_eq!(
            requests[1].existing_custom_emoji_id.as_deref(),
            Some("emoji-0"),
            "the loser's replace must target the winner's published sticker",
        );
        let slot = store
            .custom_emoji_slot_by_remote_peer(&alice_key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(slot.slot_number, 0);
        assert_eq!(
            store
                .custom_emoji_slot_availability(400, TELEGRAM_CUSTOM_EMOJI_SET_CAPACITY)
                .await
                .unwrap()
                .lowest_usable,
            Some(1),
        );
    }

    /// RACE B5, on the REUSE path: two refreshes of an already-badged peer, run by TWO SEPARATE
    /// service instances sharing one account-wide publish gate.
    ///
    /// The window this closes sits between "the remote mutation returned" and "the slot row was
    /// written". If the gate permit were released when the publish returns — as it was — the second
    /// refresh could enter while the database still named the OLD document. Under the gateway's
    /// publish lock it would then find the winner's new document at its own index with nobody
    /// claiming it, read that as a lost write worth healing, and replace again; the two writes land
    /// in either order and the loser leaves the database pointing at a document the set no longer
    /// holds. That dangling pointer is the whole subject of this campaign.
    ///
    /// The assertion is deliberately made from INSIDE the gate: the publisher records what the
    /// database says at the moment it acquires the permit. Nothing else can observe the window.
    ///
    /// Two instances, not one, because the `allocation_lock` is per-instance and the bulk pass
    /// builds its own (`app/effects.rs`, `services/refresh.rs`) — so a fix that leaned on that lock
    /// would pass a single-instance test and still be wide open in production. And the peer starts
    /// WITH a slot, because the existing same-peer tests all begin from `existing = None` and
    /// therefore only exercise the allocation path.
    ///
    /// SCOPE, honestly stated: this is an end-to-end regression guard for that arrangement, not the
    /// proof. Reverting the permit extension does NOT reliably fail it — the losing interleaving is
    /// a few microseconds wide and a current-thread runtime rarely produces it. The property itself
    /// is pinned deterministically by `a_live_receipt_keeps_the_publish_gate_shut`; keep both.
    #[tokio::test]
    async fn a_second_refresh_cannot_enter_the_publish_gate_before_the_first_slot_write_lands() {
        /// Reads the peer's currently recorded `custom_emoji_id` on entry — i.e. under the permit —
        /// and hands back a fresh id per call.
        #[derive(Clone)]
        struct DatabaseObservingAssetPublisher {
            store: SqliteStore,
            peer_key: RemotePeerKey,
            observed: Arc<Mutex<Vec<Option<String>>>>,
            next_id: Arc<Mutex<i64>>,
        }

        impl CustomEmojiAssetPublisher for DatabaseObservingAssetPublisher {
            fn publish_custom_emoji_asset<'a>(
                &'a self,
                _request: CustomEmojiAssetPublishRequest,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<CustomEmojiPublishReceipt, CustomEmojiPublishError>>
                        + Send
                        + 'a,
                >,
            > {
                Box::pin(async move {
                    let recorded = self
                        .store
                        .custom_emoji_slot_by_remote_peer(&self.peer_key)
                        .await
                        .unwrap()
                        .map(|slot| slot.custom_emoji_id);
                    self.observed.lock().unwrap().push(recorded);
                    let id = {
                        let mut next = self.next_id.lock().unwrap();
                        *next += 1;
                        *next
                    };
                    // Long enough that the second refresh is definitely parked on the gate by the
                    // time this one finishes, so the release order is what is under test rather
                    // than which task happened to get scheduled first.
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    Ok(CustomEmojiPublishReceipt::new(id.to_string()))
                })
            }
        }

        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "alice");
        let peer_id = store
            .upsert_remote_peer(&peer_key, None, None, Some("hash-new"))
            .await
            .unwrap();
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 0,
                remote_peer_id: peer_id,
                set_id: set.id,
                set_slot_index: 0,
                avatar_hash: "hash-old".to_owned(),
                custom_emoji_id: "100".to_owned(),
            })
            .await
            .unwrap();

        let observer = DatabaseObservingAssetPublisher {
            store: store.clone(),
            peer_key: peer_key.clone(),
            observed: Arc::new(Mutex::new(Vec::new())),
            next_id: Arc::new(Mutex::new(200)),
        };
        // ONE gate, shared — exactly how `main` wires it: a single decorator behind an `Arc` that
        // every trigger clones.
        let publisher: Arc<dyn CustomEmojiPublisher> = Arc::new(AvatarCustomEmojiPublisher::new(
            FakeAvatarFetcher::default().with_response(
                "https://example.com/avatar.png",
                Ok(png_bytes(ImageBuffer::from_pixel(
                    8,
                    8,
                    Rgba([1, 2, 3, 255]),
                ))),
            ),
            SerializedCustomEmojiAssetPublisher::new(observer.clone()),
        ));
        let peer = {
            let mut peer = store.remote_peer_by_key(&peer_key).await.unwrap().unwrap();
            peer.avatar_url = Some("https://example.com/avatar.png".to_owned());
            peer
        };

        // Two INDEPENDENT service instances over the same store and the same publisher.
        let first = CustomEmojiRefreshService::new(
            store.clone(),
            publisher.clone(),
            refresh_options(400).with_request_interval(Duration::ZERO),
        );
        let second = CustomEmojiRefreshService::new(
            store.clone(),
            publisher.clone(),
            refresh_options(400).with_request_interval(Duration::ZERO),
        );

        let (a, b) = tokio::join!(
            first.refresh_stored_peer(peer.clone()),
            second.refresh_stored_peer(peer),
        );
        assert_eq!(a.unwrap().refreshed, 1);
        assert_eq!(b.unwrap().refreshed, 1);

        let observed = observer.observed.lock().unwrap().clone();
        assert_eq!(
            observed,
            vec![Some("100".to_owned()), Some("201".to_owned())],
            "the second publish must see the first one's slot write already committed; seeing \
             \"100\" twice is the B5 window standing open",
        );
        assert_eq!(
            store
                .custom_emoji_slot_by_remote_peer(&peer_key)
                .await
                .unwrap()
                .unwrap()
                .custom_emoji_id,
            "202",
            "and the row must end up naming the LAST document published, not an earlier one",
        );
    }

    #[tokio::test]
    async fn refresh_service_reports_publish_failure_without_writing_slot() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        store
            .upsert_remote_peer(&peer_key, Some("Alice"), None, Some("hash-new"))
            .await
            .unwrap();
        let publisher = FakeCustomEmojiPublisher::failing();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let report = service.refresh_candidates().await.unwrap();

        assert_eq!(report.checked, 1);
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.failures[0].message, "publish failed");
        assert_eq!(publisher.requests().len(), 1);
        assert!(
            store
                .custom_emoji_slot_by_remote_peer(&peer_key)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// A blocked slot must be skipped BEFORE the publisher is reached — no RPC, no avatar download,
    /// no upload — and must be counted as a skip rather than re-reported as a fresh failure.
    #[tokio::test]
    async fn refresh_service_skips_a_blocked_slot_without_calling_the_publisher() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        let peer_id = store
            .upsert_remote_peer(&peer_key, Some("Alice"), None, Some("hash-old"))
            .await
            .unwrap();
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        let slot = store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 0,
                remote_peer_id: peer_id,
                set_id: set.id,
                set_slot_index: 0,
                avatar_hash: "hash-old".to_owned(),
                custom_emoji_id: "emoji-old".to_owned(),
            })
            .await
            .unwrap();
        store
            .block_custom_emoji_slot(slot.id, "position 0 holds slot 7's document")
            .await
            .unwrap();
        // The avatar CHANGED, so without the gate this peer would go all the way to a publish.
        store
            .upsert_remote_peer(&peer_key, Some("Alice"), None, Some("hash-new"))
            .await
            .unwrap();

        let publisher = FakeCustomEmojiPublisher::default();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let report = service.refresh_candidates().await.unwrap();

        assert_eq!(report.checked, 1);
        assert_eq!(report.skipped_blocked_slot, 1);
        assert_eq!(report.refreshed, 0);
        assert!(report.failures.is_empty(), "a block is not a failure");
        assert!(
            publisher.requests().is_empty(),
            "the gate must fire BEFORE the publisher, so no avatar download/upload is burned",
        );

        // The row is untouched: the badge keeps rendering with its existing id, only the avatar
        // stops updating.
        let unchanged = store
            .custom_emoji_slot_by_remote_peer(&peer_key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unchanged.custom_emoji_id, "emoji-old");
        assert_eq!(unchanged.avatar_hash, "hash-old");
        assert_eq!(
            unchanged.blocked_reason.as_deref(),
            Some("position 0 holds slot 7's document")
        );
    }

    /// Clearing `blocked_reason` — the documented out-of-band recovery — must let the very next pass
    /// publish again. This is what makes the single-row UPDATE a real escape hatch instead of a
    /// theoretical one, so it is pinned by a test.
    #[tokio::test]
    async fn clearing_blocked_reason_lets_the_next_pass_refresh_normally() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        let peer_id = store
            .upsert_remote_peer(&peer_key, Some("Alice"), None, Some("hash-new"))
            .await
            .unwrap();
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        let slot = store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 0,
                remote_peer_id: peer_id,
                set_id: set.id,
                set_slot_index: 0,
                avatar_hash: "hash-old".to_owned(),
                custom_emoji_id: "emoji-old".to_owned(),
            })
            .await
            .unwrap();
        store
            .block_custom_emoji_slot(slot.id, "drift")
            .await
            .unwrap();

        let publisher = FakeCustomEmojiPublisher::default();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        assert_eq!(
            service
                .refresh_candidates()
                .await
                .unwrap()
                .skipped_blocked_slot,
            1
        );

        // The operator repairs the remote layout out of band, then clears the one row.
        sqlx::query(
            "UPDATE custom_emoji_slot SET blocked_reason = NULL, blocked_at = NULL WHERE id = ?",
        )
        .bind(slot.id)
        .execute(store.pool())
        .await
        .unwrap();

        let report = service.refresh_candidates().await.unwrap();
        assert_eq!(report.skipped_blocked_slot, 0);
        assert_eq!(report.refreshed, 1, "the next pass must publish again");
        assert_eq!(publisher.requests().len(), 1);
    }

    /// A layout-drift refusal must SEAL the set. Retrying instead is what turned a single wrong
    /// pointer into a 9-day outage: a failed publish writes no slot row, so the dense allocator
    /// hands out the same blocked slot number forever.
    #[tokio::test]
    async fn layout_drift_seals_the_set_so_the_allocator_can_move_on() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        store
            .upsert_remote_peer(&peer_key, Some("Alice"), None, Some("hash-new"))
            .await
            .unwrap();
        let publisher = FakeCustomEmojiPublisher::refusing_layout_drift();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let report = service.refresh_candidates().await.unwrap();

        assert_eq!(report.failures.len(), 1);
        let sealed = store.custom_emoji_set_by_index(0).await.unwrap().unwrap();
        assert!(
            sealed.sealed_reason.is_some(),
            "a layout-drift refusal must seal the set, not just fail the peer",
        );
        assert!(sealed.sealed_at.is_some());
        // No slot row was written, so without the seal the allocator would hand slot 0 out again
        // forever. With it, the next candidate is the start of set 1.
        let availability = store
            .custom_emoji_slot_availability(400, TELEGRAM_CUSTOM_EMOJI_SET_CAPACITY)
            .await
            .unwrap();
        assert_eq!(availability.lowest_free, Some(0));
        assert_eq!(availability.lowest_usable, Some(200));
    }

    /// One pass can close several sets, and each closure is reported exactly once.
    ///
    /// Layout drift is deliberately NOT one of the pass-aborting conditions in `refresh_peers` (only
    /// a full pool, an all-sealed pool, and an account-level throttle are), so the second peer moves
    /// on to the next set and closes that one too. `newly_sealed_set_indexes` is a Vec for this
    /// reason, not an Option.
    #[tokio::test]
    async fn a_pass_reports_every_set_it_closes() {
        let store = migrated_store().await;
        for (suffix, name) in [("10001", "Alice"), ("10002", "Bob")] {
            store
                .upsert_remote_peer(
                    &RemotePeerKey::new(ImType::Qq, PeerType::User, suffix),
                    Some(name),
                    None,
                    Some("hash-new"),
                )
                .await
                .unwrap();
        }
        let publisher = FakeCustomEmojiPublisher::refusing_layout_drift();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let report = service.refresh_candidates().await.unwrap();

        assert_eq!(
            report.newly_sealed_set_indexes,
            vec![0, 1],
            "each peer allocated into the next open set and closed it",
        );
    }

    /// The SAME set closed twice in one pass is ONE event.
    ///
    /// Both peers already own a slot in set 0, so both take the replace path — which never consults
    /// `sealed_reason` — and both reach the seal branch. The store's compare-and-swap is what makes
    /// the second one a no-op for alerting purposes; without it this would be two notifications for
    /// one closure, and in production it is up to 200.
    #[tokio::test]
    async fn the_same_set_closed_twice_in_one_pass_is_reported_once() {
        let store = migrated_store().await;
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        for (slot_number, suffix) in [(0_i64, "10001"), (1, "10002")] {
            let peer_id = store
                .upsert_remote_peer(
                    &RemotePeerKey::new(ImType::Qq, PeerType::User, suffix),
                    Some("peer"),
                    None,
                    Some("hash-new"),
                )
                .await
                .unwrap();
            store
                .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                    slot_number,
                    remote_peer_id: peer_id,
                    set_id: set.id,
                    set_slot_index: slot_number,
                    avatar_hash: "hash-old".to_owned(),
                    custom_emoji_id: format!("emoji-{slot_number}"),
                })
                .await
                .unwrap();
        }
        let publisher = FakeCustomEmojiPublisher::refusing_layout_drift();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let report = service.refresh_candidates().await.unwrap();

        assert_eq!(report.failures.len(), 2, "both peers were refused");
        assert_eq!(
            report.newly_sealed_set_indexes,
            vec![0],
            "two refusals, one closure",
        );
    }

    /// A set someone ELSE already closed produces no new event.
    ///
    /// This is the deterministic form of the race the store CAS exists for: an append that read its
    /// placement before a concurrent replace-side seal landed still reaches the seal branch, because
    /// neither `slot_placement` nor the gateway reads `sealed_reason`. Pre-sealing the set stands in
    /// for the other party having won.
    #[tokio::test]
    async fn a_set_that_was_already_closed_raises_no_new_event() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        let peer_id = store
            .upsert_remote_peer(&peer_key, Some("Alice"), None, Some("hash-new"))
            .await
            .unwrap();
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 0,
                remote_peer_id: peer_id,
                set_id: set.id,
                set_slot_index: 0,
                avatar_hash: "hash-old".to_owned(),
                custom_emoji_id: "emoji-old".to_owned(),
            })
            .await
            .unwrap();
        assert!(
            store
                .seal_custom_emoji_set(set.id, "closed by the other path first")
                .await
                .unwrap()
        );

        let publisher = FakeCustomEmojiPublisher::refusing_layout_drift();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let report = service.refresh_candidates().await.unwrap();

        assert_eq!(report.failures.len(), 1, "the peer was still refused");
        assert!(
            report.newly_sealed_set_indexes.is_empty(),
            "the set was already closed; this is the same conclusion, not a new incident",
        );
    }

    /// The LAZY per-peer path must report closures too.
    ///
    /// It is the path that actually runs in production for a single sender's first message, and it
    /// builds its own `{ checked: 1, .. }` report — so a fact lifted only by the bulk loop would be
    /// silently dead exactly where it matters most.
    #[tokio::test]
    async fn the_per_peer_path_reports_a_closure_too() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        store
            .upsert_remote_peer(&peer_key, Some("Alice"), None, Some("hash-new"))
            .await
            .unwrap();
        let peer = store
            .remote_peer_by_key(&peer_key)
            .await
            .unwrap()
            .expect("peer exists");
        let publisher = FakeCustomEmojiPublisher::refusing_layout_drift();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let report = service.refresh_stored_peer(peer).await.unwrap();

        assert_eq!(report.newly_sealed_set_indexes, vec![0]);
    }

    /// A blocked replace is SLOT-scoped: the row is flagged, the SET stays appendable.
    ///
    /// Sealing here instead would take 200 healthy slots out of service because one pointer went
    /// bad — the opposite of what the blast radius warrants.
    #[tokio::test]
    async fn a_blocked_replace_flags_the_row_and_leaves_the_set_appendable() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        let peer_id = store
            .upsert_remote_peer(&peer_key, Some("Alice"), None, Some("hash-new"))
            .await
            .unwrap();
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 0,
                remote_peer_id: peer_id,
                set_id: set.id,
                set_slot_index: 0,
                avatar_hash: "hash-old".to_owned(),
                custom_emoji_id: "emoji-old".to_owned(),
            })
            .await
            .unwrap();

        let publisher = FakeCustomEmojiPublisher::refusing_replace_blocked();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let report = service.refresh_candidates().await.unwrap();
        assert_eq!(report.failures.len(), 1);

        let blocked = store
            .custom_emoji_slot_by_remote_peer(&peer_key)
            .await
            .unwrap()
            .unwrap();
        assert!(
            blocked.blocked_reason.is_some(),
            "the ROW must carry the block",
        );
        assert!(blocked.blocked_at.is_some());
        assert_eq!(
            blocked.custom_emoji_id, "emoji-old",
            "the badge keeps rendering; only the avatar stops updating",
        );

        let set = store.custom_emoji_set_by_index(0).await.unwrap().unwrap();
        assert_eq!(
            set.sealed_reason, None,
            "one bad pointer must not take the other 199 slots out of service",
        );

        // And the very next pass skips this peer before touching Telegram at all.
        let before = publisher.requests().len();
        let second = service.refresh_candidates().await.unwrap();
        assert_eq!(second.skipped_blocked_slot, 1);
        assert_eq!(publisher.requests().len(), before);
    }

    /// A replace whose remote set has VANISHED is both conclusions at once, and the service must act
    /// on both.
    ///
    /// Seal, so nothing is ever appended to a set that is not there. Block, because sealing alone
    /// does NOT stop the slots already recorded inside that set from refreshing — this peer would
    /// otherwise fetch its avatar, resize it and take the account-wide publish gate on every single
    /// pass just to be refused again. That retry treadmill is precisely how the 2026-07 pointer error
    /// went unnoticed for nine days.
    #[tokio::test]
    async fn a_replace_against_a_vanished_set_both_seals_the_set_and_blocks_the_row() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        let peer_id = store
            .upsert_remote_peer(&peer_key, Some("Alice"), None, Some("hash-new"))
            .await
            .unwrap();
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 0,
                remote_peer_id: peer_id,
                set_id: set.id,
                set_slot_index: 0,
                avatar_hash: "hash-old".to_owned(),
                custom_emoji_id: "emoji-old".to_owned(),
            })
            .await
            .unwrap();

        let publisher = FakeCustomEmojiPublisher::refusing_set_missing();
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let report = service.refresh_candidates().await.unwrap();
        assert_eq!(report.failures.len(), 1);

        let sealed = store.custom_emoji_set_by_index(0).await.unwrap().unwrap();
        assert!(
            sealed.sealed_reason.is_some(),
            "a set that is not there must never be appended to again",
        );
        let blocked = store
            .custom_emoji_slot_by_remote_peer(&peer_key)
            .await
            .unwrap()
            .unwrap();
        assert!(
            blocked.blocked_reason.is_some(),
            "and the row must stop retrying a publish that can never succeed",
        );

        // The next pass proves it: skipped before the publisher is touched at all.
        let before = publisher.requests().len();
        let second = service.refresh_candidates().await.unwrap();
        assert_eq!(second.skipped_blocked_slot, 1);
        assert_eq!(publisher.requests().len(), before);
    }

    /// The counterpart, and the more dangerous direction: an ORDINARY failure must NOT seal.
    ///
    /// Sealing is one-way and capacity-destroying, so a network blip, a flood wait, or any other
    /// transient error has to leave the set usable. This is the regression that would let one flaky
    /// call take a healthy set out of service permanently.
    #[tokio::test]
    async fn an_ordinary_publish_failure_never_seals_the_set() {
        for publisher in [
            FakeCustomEmojiPublisher::failing(),
            FakeCustomEmojiPublisher::failing_with_flood(30),
        ] {
            let store = migrated_store().await;
            let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
            store
                .upsert_remote_peer(&peer_key, Some("Alice"), None, Some("hash-new"))
                .await
                .unwrap();
            let service = CustomEmojiRefreshService::new(
                store.clone(),
                publisher.clone(),
                refresh_options(400),
            );

            let report = service.refresh_candidates().await.unwrap();
            assert_eq!(report.failures.len(), 1);

            let set = store.custom_emoji_set_by_index(0).await.unwrap().unwrap();
            assert_eq!(
                set.sealed_reason, None,
                "a transient failure must never seal a healthy set",
            );
            assert_eq!(
                store
                    .custom_emoji_slot_availability(400, TELEGRAM_CUSTOM_EMOJI_SET_CAPACITY)
                    .await
                    .unwrap()
                    .lowest_usable,
                Some(0),
                "slot 0 must stay allocatable after a retryable failure",
            );
        }
    }

    #[tokio::test]
    async fn refresh_service_rejects_blank_custom_emoji_receipt_without_writing_slot() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        store
            .upsert_remote_peer(&peer_key, Some("Alice"), None, Some("hash-new"))
            .await
            .unwrap();
        let publisher = FakeCustomEmojiPublisher::default().with_custom_emoji_id(" ");
        let service =
            CustomEmojiRefreshService::new(store.clone(), publisher.clone(), refresh_options(400));

        let report = service.refresh_candidates().await.unwrap();

        assert_eq!(report.checked, 1);
        assert_eq!(report.failures.len(), 1);
        assert_eq!(
            report.failures[0].message,
            "custom emoji publisher returned a blank custom emoji id"
        );
        assert_eq!(publisher.requests().len(), 1);
        assert!(
            store
                .custom_emoji_slot_by_remote_peer(&peer_key)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn refresh_service_can_scope_candidates_to_endpoint() {
        let store = migrated_store().await;
        let target_endpoint = Endpoint::new(ImType::Qq, "10001");
        let other_endpoint = Endpoint::new(ImType::Qq, "10002");
        store
            .upsert_remote_chat(
                &RemoteChatKey::new(target_endpoint.clone(), PeerType::User, "alice"),
                Some("Alice"),
            )
            .await
            .unwrap();
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "alice"),
                None,
                None,
                Some("hash-alice"),
            )
            .await
            .unwrap();
        store
            .upsert_remote_chat(
                &RemoteChatKey::new(other_endpoint, PeerType::User, "bob"),
                Some("Bob"),
            )
            .await
            .unwrap();
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "bob"),
                None,
                None,
                Some("hash-bob"),
            )
            .await
            .unwrap();
        let publisher = FakeCustomEmojiPublisher::default();
        let service =
            CustomEmojiRefreshService::new(store, publisher.clone(), refresh_options(400));

        let report = service
            .refresh_endpoint_candidates(&target_endpoint)
            .await
            .unwrap();

        assert_eq!(report.checked, 1);
        assert_eq!(report.refreshed, 1);
        let requests = publisher.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].remote_peer.key.remote_id, "alice");
    }

    #[tokio::test]
    async fn bulk_refresh_only_touches_already_badged_peers_scoped_by_im_type() {
        // The BULK path refreshes EXISTING badges only — never creates new ones (those come lazily
        // from the message-triggered per-peer path). So an unbadged peer with an avatar is SKIPPED,
        // and a badged peer of another im_type is scoped out.
        let store = migrated_store().await;

        // alice (Qq) is already badged; her avatar changed -> the bulk pass refreshes it (reuses slot).
        let alice_id = store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "alice"),
                None,
                None,
                Some("hash-new"),
            )
            .await
            .unwrap();
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_teleporter_bot")
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 0,
                remote_peer_id: alice_id,
                set_id: set.id,
                set_slot_index: 0,
                avatar_hash: "hash-old".to_owned(),
                custom_emoji_id: "emoji-old".to_owned(),
            })
            .await
            .unwrap();

        // carol (Qq) has an avatar but is NOT badged -> bulk must SKIP her (no new badge created).
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "carol"),
                None,
                None,
                Some("hash-carol"),
            )
            .await
            .unwrap();

        // bob (WeChat) is badged but scoped out of a Qq pass.
        let bob_id = store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::WeChat, PeerType::User, "bob"),
                None,
                None,
                Some("hash-bob"),
            )
            .await
            .unwrap();
        let wechat_set = store
            .upsert_custom_emoji_set(1, "teleporter_ce_1_by_teleporter_bot")
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 200,
                remote_peer_id: bob_id,
                set_id: wechat_set.id,
                set_slot_index: 0,
                avatar_hash: "hash-bob-old".to_owned(),
                custom_emoji_id: "emoji-bob".to_owned(),
            })
            .await
            .unwrap();

        let publisher = FakeCustomEmojiPublisher::default();
        let service =
            CustomEmojiRefreshService::new(store, publisher.clone(), refresh_options(400));

        let report = service
            .refresh_im_type_candidates(ImType::Qq)
            .await
            .unwrap();

        // Only alice (badged, Qq) is processed; carol (unbadged) and bob (WeChat) are excluded.
        assert_eq!(report.checked, 1);
        assert_eq!(report.refreshed, 1);
        let requests = publisher.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].remote_peer.key.remote_id, "alice");
        // She reused her existing slot — the bulk path never allocates.
        assert_eq!(requests[0].slot_number, 0);
        assert_eq!(
            requests[0].existing_custom_emoji_id.as_deref(),
            Some("emoji-old")
        );
    }

    #[derive(Clone, Default)]
    struct FakeCustomEmojiSetDeleter {
        calls: Arc<Mutex<Vec<String>>>,
        /// Short name that should fail (hard error) instead of deleting.
        fail_set: Option<String>,
        /// Short name that should report `AlreadyGone` instead of `Deleted`.
        already_gone_set: Option<String>,
    }

    impl FakeCustomEmojiSetDeleter {
        fn failing(set_name: &str) -> Self {
            Self {
                fail_set: Some(set_name.to_owned()),
                ..Self::default()
            }
        }

        fn already_gone(set_name: &str) -> Self {
            Self {
                already_gone_set: Some(set_name.to_owned()),
                ..Self::default()
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl CustomEmojiSetDeleter for FakeCustomEmojiSetDeleter {
        fn delete_sticker_set<'a>(
            &'a self,
            short_name: &'a str,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<CustomEmojiSetDeleteOutcome, CustomEmojiSetDeleteError>>
                    + Send
                    + 'a,
            >,
        > {
            let short_name = short_name.to_owned();
            Box::pin(async move {
                self.calls.lock().unwrap().push(short_name.clone());
                if self.fail_set.as_deref() == Some(short_name.as_str()) {
                    return Err(CustomEmojiSetDeleteError::new("delete failed"));
                }
                if self.already_gone_set.as_deref() == Some(short_name.as_str()) {
                    return Ok(CustomEmojiSetDeleteOutcome::AlreadyGone);
                }
                Ok(CustomEmojiSetDeleteOutcome::Deleted)
            })
        }
    }

    async fn seed_set_with_slot(
        store: &SqliteStore,
        set_index: i64,
        set_name: &str,
        user_id: &str,
    ) {
        let set = store
            .upsert_custom_emoji_set(set_index, set_name)
            .await
            .unwrap();
        let remote_peer_id = store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, user_id),
                Some("Member"),
                None,
                None,
            )
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: set_index * 100 + 1,
                remote_peer_id,
                set_id: set.id,
                set_slot_index: 1,
                avatar_hash: format!("avatar-hash-{set_index}"),
                custom_emoji_id: format!("emoji-{set_index}"),
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn purger_lists_sets_with_slot_counts() {
        let store = migrated_store().await;
        seed_set_with_slot(&store, 0, "teleporter_ce_0_by_bot", "10001").await;
        store
            .upsert_custom_emoji_set(1, "teleporter_ce_1_by_bot")
            .await
            .unwrap();
        let purger = StoreCustomEmojiPurger::new(store, FakeCustomEmojiSetDeleter::default());

        let summaries = purger.list().await.unwrap();

        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].set_name, "teleporter_ce_0_by_bot");
        assert_eq!(summaries[0].slot_count, 1);
        assert_eq!(summaries[1].set_name, "teleporter_ce_1_by_bot");
        assert_eq!(summaries[1].slot_count, 0);
    }

    #[tokio::test]
    async fn purge_all_clears_every_set_and_its_slots_on_success() {
        let store = migrated_store().await;
        seed_set_with_slot(&store, 0, "teleporter_ce_0_by_bot", "10001").await;
        seed_set_with_slot(&store, 1, "teleporter_ce_1_by_bot", "10002").await;
        let deleter = FakeCustomEmojiSetDeleter::default();
        let purger = StoreCustomEmojiPurger::new(store.clone(), deleter.clone());

        let report = purger.purge_all().await.unwrap();

        assert_eq!(report.deleted, 2);
        assert_eq!(report.already_gone, 0);
        assert!(report.is_complete_success());
        assert_eq!(
            deleter.calls(),
            vec!["teleporter_ce_0_by_bot", "teleporter_ce_1_by_bot"]
        );
        assert!(store.list_custom_emoji_sets().await.unwrap().is_empty());
        assert!(
            store
                .custom_emoji_slot_by_slot_number(1)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn purge_all_keeps_db_row_for_a_failing_set_and_reports_it() {
        let store = migrated_store().await;
        seed_set_with_slot(&store, 0, "teleporter_ce_0_by_bot", "10001").await;
        seed_set_with_slot(&store, 1, "teleporter_ce_1_by_bot", "10002").await;
        let deleter = FakeCustomEmojiSetDeleter::failing("teleporter_ce_0_by_bot");
        let purger = StoreCustomEmojiPurger::new(store.clone(), deleter);

        let report = purger.purge_all().await.unwrap();

        assert_eq!(report.deleted, 1);
        assert!(!report.is_complete_success());
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.failures[0].set_name, "teleporter_ce_0_by_bot");
        assert_eq!(report.failures[0].message, "delete failed");
        // The failing set keeps its DB row (retry-able); the successful one is cleared.
        let remaining = store.list_custom_emoji_sets().await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].set_name, "teleporter_ce_0_by_bot");
    }

    #[tokio::test]
    async fn purge_all_clears_db_row_when_set_is_already_gone() {
        let store = migrated_store().await;
        seed_set_with_slot(&store, 0, "teleporter_ce_0_by_bot", "10001").await;
        let deleter = FakeCustomEmojiSetDeleter::already_gone("teleporter_ce_0_by_bot");
        let purger = StoreCustomEmojiPurger::new(store.clone(), deleter);

        let report = purger.purge_all().await.unwrap();

        assert_eq!(report.deleted, 0);
        assert_eq!(report.already_gone, 1);
        assert!(report.is_complete_success());
        assert!(store.list_custom_emoji_sets().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn delete_set_clears_only_the_targeted_set() {
        let store = migrated_store().await;
        seed_set_with_slot(&store, 0, "teleporter_ce_0_by_bot", "10001").await;
        let target = store
            .upsert_custom_emoji_set(1, "teleporter_ce_1_by_bot")
            .await
            .unwrap();
        let deleter = FakeCustomEmojiSetDeleter::default();
        let purger = StoreCustomEmojiPurger::new(store.clone(), deleter.clone());

        let report = purger.delete_set(target.id).await.unwrap();

        assert_eq!(report.deleted, 1);
        assert!(report.is_complete_success());
        assert_eq!(deleter.calls(), vec!["teleporter_ce_1_by_bot"]);
        let remaining = store.list_custom_emoji_sets().await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].set_name, "teleporter_ce_0_by_bot");
    }

    #[tokio::test]
    async fn delete_set_is_a_no_op_for_an_unknown_id() {
        let store = migrated_store().await;
        seed_set_with_slot(&store, 0, "teleporter_ce_0_by_bot", "10001").await;
        let deleter = FakeCustomEmojiSetDeleter::default();
        let purger = StoreCustomEmojiPurger::new(store.clone(), deleter.clone());

        let report = purger.delete_set(9999).await.unwrap();

        assert_eq!(report.deleted, 0);
        assert!(report.is_complete_success());
        assert!(deleter.calls().is_empty());
        assert_eq!(store.list_custom_emoji_sets().await.unwrap().len(), 1);
    }
}

/// AC3's home: proving the log arm of `dispatch_operator_alerts` is never swallowed.
///
/// A separate module because it installs a PROCESS-GLOBAL `log::Log`. There is no other way to
/// assert this: a pure formatting test would still pass with every `log::warn!` deleted, which is
/// exactly the empty test `quality-guidelines.md` forbids — the claim under test is "the line is
/// emitted", not "the string looks like this".
#[cfg(test)]
mod alert_dispatch_tests {
    use super::*;
    use std::sync::{Arc, Mutex, OnceLock};

    /// Every scope used here starts with this, and the logger keeps ONLY matching lines.
    ///
    /// Without the filter the buffer would accumulate every warning the other ~1200 tests emit,
    /// since installing a logger also raises the global max level from its default `Off`.
    const PROBE: &str = "ac3-probe";

    static CAPTURED: Mutex<Vec<String>> = Mutex::new(Vec::new());

    struct CapturingLogger;

    impl log::Log for CapturingLogger {
        fn enabled(&self, _metadata: &log::Metadata) -> bool {
            true
        }

        fn log(&self, record: &log::Record) {
            let line = record.args().to_string();
            if line.contains(PROBE) {
                CAPTURED.lock().unwrap().push(line);
            }
        }

        fn flush(&self) {}
    }

    /// Installs the logger once per process and returns a cursor into the shared buffer.
    ///
    /// `set_max_level` is NOT optional: the `log` facade short-circuits inside the macro when the
    /// level is below the maximum, so without it `log::warn!` never reaches the logger at all and
    /// every assertion here would pass against an empty buffer — a green suite proving nothing.
    ///
    /// The buffer is never cleared. `cargo test --lib` runs these concurrently, so clearing it would
    /// delete another test's lines mid-run; each test reads forward from its own cursor and filters
    /// on its own unique scope instead.
    fn start_capture() -> usize {
        static INIT: OnceLock<()> = OnceLock::new();
        INIT.get_or_init(|| {
            let _ = log::set_boxed_logger(Box::new(CapturingLogger));
            log::set_max_level(log::LevelFilter::Warn);
        });
        CAPTURED.lock().unwrap().len()
    }

    fn captured(cursor: usize, scope: &str) -> Vec<String> {
        CAPTURED.lock().unwrap()[cursor..]
            .iter()
            .filter(|line| line.contains(scope))
            .cloned()
            .collect()
    }

    /// A report carrying one alert of every kind, including a closed set.
    fn report_with_every_alert() -> CustomEmojiRefreshReport {
        CustomEmojiRefreshReport {
            pool_exhausted: true,
            all_candidate_sets_sealed: true,
            rate_limited_secs: Some(CUSTOM_EMOJI_ABORT_FLOOD_SECS),
            newly_sealed_set_indexes: vec![7],
            ..CustomEmojiRefreshReport::default()
        }
    }

    fn report_with_a_sealed_set() -> CustomEmojiRefreshReport {
        CustomEmojiRefreshReport {
            newly_sealed_set_indexes: vec![7],
            ..CustomEmojiRefreshReport::default()
        }
    }

    #[derive(Default)]
    struct RecordingAlertSink {
        seen: Arc<Mutex<Vec<OperatorAlertKind>>>,
    }

    impl CustomEmojiAlertSink for RecordingAlertSink {
        fn deliver<'a>(
            &'a self,
            _scope: &'a str,
            alert: &'a OperatorAlert,
        ) -> Pin<Box<dyn Future<Output = Result<(), CustomEmojiAlertError>> + Send + 'a>> {
            Box::pin(async move {
                self.seen.lock().unwrap().push(alert.kind);
                Ok(())
            })
        }
    }

    struct FailingAlertSink;

    impl CustomEmojiAlertSink for FailingAlertSink {
        fn deliver<'a>(
            &'a self,
            _scope: &'a str,
            _alert: &'a OperatorAlert,
        ) -> Pin<Box<dyn Future<Output = Result<(), CustomEmojiAlertError>> + Send + 'a>> {
            Box::pin(
                async move { Err(CustomEmojiAlertError::new("management chat is unreachable")) },
            )
        }
    }

    /// Reads the capture buffer FROM INSIDE delivery, so a test can prove ordering rather than
    /// mere co-occurrence.
    struct LogOrderProbeSink {
        cursor: usize,
        scope: String,
        seen_at_delivery: Arc<Mutex<Vec<String>>>,
    }

    impl CustomEmojiAlertSink for LogOrderProbeSink {
        fn deliver<'a>(
            &'a self,
            _scope: &'a str,
            _alert: &'a OperatorAlert,
        ) -> Pin<Box<dyn Future<Output = Result<(), CustomEmojiAlertError>> + Send + 'a>> {
            Box::pin(async move {
                *self.seen_at_delivery.lock().unwrap() = captured(self.cursor, &self.scope);
                Err(CustomEmojiAlertError::new(
                    "refused after observing the log",
                ))
            })
        }
    }

    /// With no escalation wired at all — a `telegram_notify = false` deployment — every alert is
    /// still logged, exactly as before this feature existed.
    #[tokio::test]
    async fn every_alert_is_logged_when_nothing_is_escalated() {
        let scope = format!("{PROBE}-log-only");
        let cursor = start_capture();

        let outcome = dispatch_operator_alerts(&scope, &report_with_every_alert(), None).await;

        let lines = captured(cursor, &scope);
        assert_eq!(lines.len(), 4, "one line per alert: {lines:?}");
        assert_eq!(outcome.logged.len(), 4);
        assert!(outcome.escalated.is_empty());
        assert_eq!(outcome.escalation_failures, 0);
        assert!(
            lines.iter().any(|l| l.contains("pool is FULL")),
            "{lines:?}"
        );
        assert!(lines.iter().any(|l| l.contains("was SEALED")), "{lines:?}");
    }

    /// With escalation wired, the log still gets every alert AND the sealed set also goes out.
    #[tokio::test]
    async fn escalation_adds_to_the_log_rather_than_replacing_it() {
        let scope = format!("{PROBE}-escalated");
        let cursor = start_capture();
        let sink = RecordingAlertSink::default();
        let seen = Arc::clone(&sink.seen);

        let outcome =
            dispatch_operator_alerts(&scope, &report_with_every_alert(), Some(&sink)).await;

        assert_eq!(captured(cursor, &scope).len(), 4, "the log is unchanged");
        assert_eq!(outcome.logged.len(), 4);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![OperatorAlertKind::SetSealed { set_index: 7 }],
            "only the sealed set escalates",
        );
        assert_eq!(outcome.escalated.len(), 1);
    }

    /// A failed delivery must not cost the local record, and must not surface as an error.
    #[tokio::test]
    async fn a_failed_delivery_leaves_the_log_intact_and_is_swallowed() {
        let scope = format!("{PROBE}-delivery-failed");
        let cursor = start_capture();

        let outcome =
            dispatch_operator_alerts(&scope, &report_with_a_sealed_set(), Some(&FailingAlertSink))
                .await;

        let lines = captured(cursor, &scope);
        assert_eq!(
            lines.len(),
            2,
            "the alert itself, plus a line saying delivery failed: {lines:?}",
        );
        assert!(lines[0].contains("was SEALED"), "{lines:?}");
        assert!(
            lines[1].contains("could not be delivered"),
            "a swallowed delivery failure must still be visible: {lines:?}",
        );
        assert_eq!(outcome.escalation_failures, 1);
        assert!(outcome.escalated.is_empty());
        assert_eq!(outcome.logged.len(), 1, "the alert was logged regardless");
    }

    /// ORDER, not just co-occurrence: the WARN is already written when delivery runs.
    ///
    /// Asserting both happened would pass even if the log came second, which would mean a delivery
    /// that blocks or panics takes the local record down with it.
    #[tokio::test]
    async fn the_alert_is_logged_before_delivery_is_attempted() {
        let scope = format!("{PROBE}-ordering");
        let cursor = start_capture();
        let sink = LogOrderProbeSink {
            cursor,
            scope: scope.clone(),
            seen_at_delivery: Arc::new(Mutex::new(Vec::new())),
        };
        let seen_at_delivery = Arc::clone(&sink.seen_at_delivery);

        dispatch_operator_alerts(&scope, &report_with_a_sealed_set(), Some(&sink)).await;

        let observed = seen_at_delivery.lock().unwrap().clone();
        assert_eq!(
            observed.len(),
            1,
            "the alert must already be in the log when delivery starts: {observed:?}",
        );
        assert!(observed[0].contains("was SEALED"), "{observed:?}");
    }

    /// The three level-style alerts must never reach Telegram, under any configuration.
    ///
    /// They are re-derived from scratch every pass with nothing to suppress them; the lazy badging
    /// path alone would then produce one message per new sender per throttle window. This test is
    /// the guard on that decision — if someone flips one of them to escalate, it fails here rather
    /// than in the management chat.
    #[tokio::test]
    async fn level_style_alerts_never_escalate() {
        for kind in [
            OperatorAlertKind::PoolExhausted,
            OperatorAlertKind::AllCandidateSetsSealed,
            OperatorAlertKind::RateLimited,
        ] {
            assert!(
                !kind.escalates(),
                "{kind:?} would storm the management chat"
            );
        }
        assert!(OperatorAlertKind::SetSealed { set_index: 0 }.escalates());

        // And end to end: a report with all three and no seal delivers nothing.
        let scope = format!("{PROBE}-levels-only");
        let sink = RecordingAlertSink::default();
        let seen = Arc::clone(&sink.seen);
        let report = CustomEmojiRefreshReport {
            pool_exhausted: true,
            all_candidate_sets_sealed: true,
            rate_limited_secs: Some(CUSTOM_EMOJI_ABORT_FLOOD_SECS),
            ..CustomEmojiRefreshReport::default()
        };

        let outcome = dispatch_operator_alerts(&scope, &report, Some(&sink)).await;

        assert!(seen.lock().unwrap().is_empty());
        assert!(outcome.escalated.is_empty());
        assert_eq!(outcome.logged.len(), 3);
    }

    /// Both conditions on one report produce BOTH alerts.
    ///
    /// The single-value `operator_alert()` this replaced returned the first match from a chain of
    /// early returns, so a pass that was throttled AND closed a set reported only the throttle —
    /// and the seal, the only one worth escalating, was the one dropped.
    #[test]
    fn a_seal_and_a_throttle_on_one_pass_are_both_reported() {
        let report = CustomEmojiRefreshReport {
            rate_limited_secs: Some(CUSTOM_EMOJI_ABORT_FLOOD_SECS),
            newly_sealed_set_indexes: vec![3],
            ..CustomEmojiRefreshReport::default()
        };

        let kinds: Vec<_> = report
            .operator_alerts()
            .into_iter()
            .map(|alert| alert.kind)
            .collect();

        assert_eq!(
            kinds,
            vec![
                OperatorAlertKind::RateLimited,
                OperatorAlertKind::SetSealed { set_index: 3 },
            ],
        );
    }

    /// The sealed-set alert has to name the set and the way out of it.
    #[test]
    fn the_sealed_set_alert_names_the_set_and_the_recovery_command() {
        let alerts = report_with_a_sealed_set().operator_alerts();
        let alert = alerts
            .iter()
            .find(|alert| matches!(alert.kind, OperatorAlertKind::SetSealed { .. }))
            .expect("the seal must produce an alert");

        assert_eq!(alert.kind, OperatorAlertKind::SetSealed { set_index: 7 });
        assert!(alert.text.contains("set 7"), "{}", alert.text);
        assert!(alert.text.contains("/emoji unseal 7"), "{}", alert.text);
    }
}
