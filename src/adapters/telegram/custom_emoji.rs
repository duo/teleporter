use std::future::Future;
use std::io::Cursor;
use std::pin::Pin;
use std::sync::Arc;

use grammers_client::session::types::{PeerId, PeerKind};
use grammers_client::{Client, InvocationError};
use grammers_session::Session;
use grammers_session::storages::SqliteSession;
use grammers_tl_types as tl;

use super::flood_wait::{invoke_with_flood_wait, recover_upload_invocation_error};
use crate::domain::{RemotePeerId, RemotePeerKey};
use crate::services::{
    CustomEmojiAssetPublishRequest, CustomEmojiAssetPublisher, CustomEmojiAvatarAsset,
    CustomEmojiPublishError, CustomEmojiPublishReceipt, CustomEmojiSlotClaimants,
    CustomEmojiSlotClaims,
};

pub const DEFAULT_CUSTOM_EMOJI_SET_TITLE_PREFIX: &str = "TelePorter Custom Emoji";
pub const CUSTOM_EMOJI_GATEWAY_SOFTWARE: &str = "TelePorter";

/// Flood-wait bound for the custom-emoji sticker path, deliberately LARGER than the message send
/// path's 300s: sticker-set RPCs (`createStickerSet`/`addStickerToSet`/`replaceSticker`/
/// `uploadMedia`/`getStickerSet`) are throttled far more aggressively than `sendMessage`, and
/// publishing an avatar badge is a background, fully idempotent, latency-insensitive task — a slot
/// that lands minutes late is fine, whereas a user-facing message stalling that long is not.
const CUSTOM_EMOJI_MAX_FLOOD_WAIT_SECS: u32 = 600;

/// Retry budget for the custom-emoji flood-wait handling (larger than the message path's 3, since
/// a late badge is harmless and re-publishing on the next refresh re-uploads from scratch). Worst
/// case a publish sleeps `CUSTOM_EMOJI_MAX_FLOOD_WAIT_SECS * CUSTOM_EMOJI_MAX_FLOOD_RETRIES` while
/// holding the account-wide publish gate (see `SerializedCustomEmojiAssetPublisher`); that only
/// stalls background badge publishing, never message delivery, so the long bound is acceptable.
const CUSTOM_EMOJI_MAX_FLOOD_RETRIES: u32 = 5;

#[derive(Debug, Clone)]
pub struct TelegramCustomEmojiAssetPublisher<G> {
    gateway: G,
    sticker_emoji: String,
}

impl<G> TelegramCustomEmojiAssetPublisher<G> {
    pub fn new(
        gateway: G,
        sticker_emoji: impl Into<String>,
    ) -> Result<Self, TelegramCustomEmojiAssetPublisherConfigError> {
        let sticker_emoji = sticker_emoji.into();
        if sticker_emoji.trim().is_empty() {
            return Err(TelegramCustomEmojiAssetPublisherConfigError::BlankStickerEmoji);
        }

        Ok(Self {
            gateway,
            sticker_emoji,
        })
    }

    pub fn sticker_emoji(&self) -> &str {
        &self.sticker_emoji
    }

    fn sticker_request(
        &self,
        request: &CustomEmojiAssetPublishRequest,
    ) -> TelegramCustomEmojiStickerRequest {
        TelegramCustomEmojiStickerRequest {
            remote_peer_id: request.request.remote_peer.id,
            remote_peer_key: request.request.remote_peer.key.clone(),
            avatar_hash: request.request.avatar_hash.clone(),
            slot_number: request.request.slot_number,
            set_index: request.request.set_index,
            set_name: request.request.set_name.clone(),
            set_slot_index: request.request.set_slot_index,
            sticker_emoji: self.sticker_emoji.clone(),
            asset: telegram_asset_from(&request.avatar),
        }
    }
}

impl<G> CustomEmojiAssetPublisher for TelegramCustomEmojiAssetPublisher<G>
where
    G: TelegramCustomEmojiGateway,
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
            let sticker = self.sticker_request(&request);
            let receipt = match (
                request.request.existing_custom_emoji_id.clone(),
                request.request.own_slot_id,
            ) {
                // A replace needs the row identity to tell its own document from a sibling's. The
                // two always travel together — an existing id comes from an existing row — so a
                // missing one is a wiring bug, not a runtime condition to paper over.
                (Some(custom_emoji_id), Some(own_slot_id)) => {
                    self.gateway
                        .replace_custom_emoji_sticker(TelegramCustomEmojiStickerReplaceRequest {
                            old_custom_emoji_id: custom_emoji_id,
                            own_slot_id,
                            sticker,
                        })
                        .await
                }
                (Some(_), None) => {
                    return Err(CustomEmojiPublishError::new(format!(
                        "internal: replace requested for set {} slot {} without the slot row id",
                        request.request.set_name, request.request.slot_number,
                    )));
                }
                (None, _) => {
                    self.gateway
                        .publish_custom_emoji_sticker(TelegramCustomEmojiStickerPublishRequest {
                            sticker,
                        })
                        .await
                }
            }
            .map_err(|error| {
                // A FIELD-BY-FIELD translation, deliberately not a match over "which kind is this".
                // `layout_drift` and `replace_blocked` are independent conclusions about durable
                // state — a replace against a set that no longer exists is BOTH — and the earlier
                // if/else-if chain silently dropped the second one, leaving the peer to retry a
                // publish that can never succeed. Anything that classifies here can only lose
                // information the gateway already decided.
                CustomEmojiPublishError {
                    message: error.to_string(),
                    retry_after_secs: error.retry_after_secs,
                    layout_drift: error.layout_drift,
                    replace_blocked: error.replace_blocked,
                }
            })?;

            Ok(CustomEmojiPublishReceipt::new(receipt.custom_emoji_id))
        })
    }
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum TelegramCustomEmojiAssetPublisherConfigError {
    #[error("Telegram custom emoji sticker emoji cannot be blank")]
    BlankStickerEmoji,
}

pub trait TelegramCustomEmojiGateway: Send + Sync {
    fn publish_custom_emoji_sticker<'a>(
        &'a self,
        request: TelegramCustomEmojiStickerPublishRequest,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        TelegramCustomEmojiStickerReceipt,
                        TelegramCustomEmojiGatewayError,
                    >,
                > + Send
                + 'a,
        >,
    >;

    fn replace_custom_emoji_sticker<'a>(
        &'a self,
        request: TelegramCustomEmojiStickerReplaceRequest,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        TelegramCustomEmojiStickerReceipt,
                        TelegramCustomEmojiGatewayError,
                    >,
                > + Send
                + 'a,
        >,
    >;

    fn delete_sticker_set<'a>(
        &'a self,
        short_name: &'a str,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        TelegramCustomEmojiDeleteOutcome,
                        TelegramCustomEmojiGatewayError,
                    >,
                > + Send
                + 'a,
        >,
    >;
}

/// Outcome of deleting a sticker set on Telegram. `AlreadyGone` (the set was already missing) is a
/// success for idempotent cleanup — a set removed manually via @Stickers or a double delete is not
/// an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelegramCustomEmojiDeleteOutcome {
    Deleted,
    AlreadyGone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramCustomEmojiStickerPublishRequest {
    pub sticker: TelegramCustomEmojiStickerRequest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramCustomEmojiStickerReplaceRequest {
    pub old_custom_emoji_id: String,
    /// Database row id of the slot being refreshed — the identity the position rule compares the
    /// target document's claimant against.
    pub own_slot_id: i64,
    pub sticker: TelegramCustomEmojiStickerRequest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramCustomEmojiStickerRequest {
    pub remote_peer_id: RemotePeerId,
    pub remote_peer_key: RemotePeerKey,
    pub avatar_hash: String,
    pub slot_number: i64,
    pub set_index: i64,
    pub set_name: String,
    pub set_slot_index: i64,
    pub sticker_emoji: String,
    pub asset: TelegramCustomEmojiStickerAsset,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramCustomEmojiStickerAsset {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub mime_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramCustomEmojiStickerReceipt {
    pub custom_emoji_id: String,
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
#[error("Telegram custom emoji gateway error: {message}")]
pub struct TelegramCustomEmojiGatewayError {
    pub message: String,
    /// Server-mandated wait (seconds) when this error is a Telegram 420 FLOOD_WAIT, so the refresh
    /// pass can abort on an account-level throttle. `None` for non-flood errors.
    pub retry_after_secs: Option<u32>,
    /// The remote set's layout contradicts what the database says. The service SEALS the set on
    /// this; every other error is retried.
    ///
    /// IT DOES NOT MEAN "no remote mutation happened". Every mutating RPC in this file succeeds
    /// FIRST and is judged by a read-back AFTERWARDS, and the read-back is one of the places that
    /// raises this flag:
    ///
    /// * append/create — `addStickerToSet` / `createStickerSet` returns, then
    ///   `verify_append_postcondition` can refuse the result;
    /// * replace — `replaceSticker` returns, then `verify_replace_postcondition` can refuse it;
    /// * truncation — each `removeStickerFromSet` returns, then `verify_removal_postcondition`
    ///   aborts the sequence, so a PARTIALLY shortened set is already durable;
    /// * `remove_tail_last_first`'s per-step "is this really the document at this position" check,
    ///   which from the second removal onward runs with earlier removals already durable.
    ///
    /// The refusals that genuinely precede every mutation are the planning gates
    /// (`plan_append_shape`'s `Seal`, `plan_truncation`'s `Seal`, and `remove_tail_last_first`'s
    /// pre-loop arithmetic check). Do not build any argument on "drift implies the remote is
    /// untouched"; that premise is false on four paths.
    ///
    /// CONSEQUENCE, worth knowing before extending this: a seal raised by a read-back can leave a
    /// document that no slot row records. Sealing drops that set's free slots out of
    /// `lowest_usable`, so the slot is never handed out again and the truncation self-heal — the
    /// only thing that reclaims such a document — cannot run until `/emoji unseal <set>` reopens
    /// the set. A RETRYABLE read-back failure (`decode_sticker_set`) does not seal, and that one
    /// really is healed by the next pass's truncation.
    ///
    /// Typed rather than sniffed out of `message`, because misclassifying a transient error as
    /// drift would permanently seal a healthy set — a one-way, capacity-destroying mistake made on
    /// the strength of a substring match.
    pub layout_drift: bool,
    /// This slot's own position in the set holds a document owned by a DIFFERENT slot, so replacing
    /// it would overwrite that peer's badge. The service records `blocked_reason` on the row.
    ///
    /// Separate from `layout_drift`, because the blast radius is one row rather than the whole set:
    /// the other 199 slots are fine and the set must stay appendable.
    pub replace_blocked: bool,
}

impl TelegramCustomEmojiGatewayError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry_after_secs: None,
            layout_drift: false,
            replace_blocked: false,
        }
    }

    /// The remote layout is not what the database expects; refuse and seal rather than guess.
    pub fn layout_drift(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry_after_secs: None,
            layout_drift: true,
            replace_blocked: false,
        }
    }

    /// THIS SLOT's position holds another slot's document; record the slot and stop.
    ///
    /// Distinct from [`Self::layout_drift`]: the set as a whole is fine and must stay appendable for
    /// its other 199 slots, so this seals nothing — it blocks one row.
    pub fn replace_blocked(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry_after_secs: None,
            layout_drift: false,
            replace_blocked: true,
        }
    }

    /// A replace found no remote set at all: seal the set AND block the row.
    ///
    /// The two flags are independent booleans precisely so a condition can be both, and this is that
    /// condition. Seal, because a set that is not there must never be appended to again. Block,
    /// because sealing does NOT stop the slots already recorded inside it from refreshing — without
    /// the row flag this peer re-enters the whole fetch/resize/publish-gate path every pass to be
    /// refused here again, which is the retry treadmill that turned the 2026-07 pointer error into a
    /// nine-day outage.
    pub fn set_missing_for_replace(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry_after_secs: None,
            layout_drift: true,
            replace_blocked: true,
        }
    }
}

#[derive(Clone)]
pub struct GrammersCustomEmojiGateway {
    client: Client,
    /// The same session grammers caches inbound peers into. Read via [`Session::peer_ref`] to
    /// recover the owner's real `access_hash` when building the `createStickerSet` owner (see
    /// [`Self::owner`]); mirrors `GrammersTelegramSendClient::peer_ref_from_chat_id` and the
    /// `CHANNEL_INVALID` fix — an ambient `access_hash = 0` is rejected by Telegram for peers it
    /// has not cached, so the ambient ref is only a fallback.
    session: Arc<SqliteSession>,
    /// Bot-API dialog id of the user who OWNS the created sticker sets. A bot cannot own a sticker
    /// set (`stickers.createStickerSet` with `InputUser::UserSelf` fails with `USER_IS_BOT`), so the
    /// set is created on behalf of a real user — mirroring the Bot API `createNewStickerSet.user_id`.
    owner_user_id: i64,
    /// Serializes the layout-check + set-mutation + read-back critical section. The positional
    /// invariant is established by comparing the remote layout against the database and then
    /// mutating; both halves must see the same world, so the whole section is serialized. The
    /// (parallelizable) media upload stays OUTSIDE the lock.
    publish_lock: Arc<tokio::sync::Mutex<()>>,
    set_title_prefix: String,
    /// Read-only view of which slot rows claim which documents, consulted INSIDE
    /// [`Self::publish_lock`] when a layout check finds unexpected trailing documents.
    ///
    /// A narrow two-method port, not a store handle: the adapter can read claims and nothing else.
    /// It is required at construction rather than bound later so there is no window in which the
    /// gateway exists but cannot evaluate its own guards — a gateway that silently could not
    /// self-heal would look exactly like one that never needed to.
    slot_claims: Arc<dyn CustomEmojiSlotClaims>,
}

impl GrammersCustomEmojiGateway {
    pub fn new(
        client: Client,
        session: Arc<SqliteSession>,
        owner_user_id: i64,
        slot_claims: Arc<dyn CustomEmojiSlotClaims>,
    ) -> Self {
        Self {
            client,
            session,
            owner_user_id,
            publish_lock: Arc::new(tokio::sync::Mutex::new(())),
            set_title_prefix: DEFAULT_CUSTOM_EMOJI_SET_TITLE_PREFIX.to_owned(),
            slot_claims,
        }
    }

    /// Resolves the configured owner id to an [`InputUser`](tl::enums::InputUser) carrying the
    /// owner's real `access_hash`. `createStickerSet.user_id` needs a resolved authority; the
    /// ambient `access_hash = 0` only works for a peer grammers already cached. We therefore prefer
    /// the session-cached ref (populated by `auto_cache_peers` once the owner has been seen via any
    /// update — e.g. the owner DMing the bot) and fall back to the ambient ref only when the peer is
    /// not cached or the session lookup errors. Mirrors
    /// `GrammersTelegramSendClient::peer_ref_from_chat_id`.
    async fn owner(&self) -> Result<tl::enums::InputUser, TelegramCustomEmojiGatewayError> {
        let peer_id = set_owner_peer_id(self.owner_user_id)?;
        let peer_ref = match self.session.peer_ref(peer_id).await {
            Ok(Some(cached)) => cached,
            Ok(None) => peer_id.to_ambient_ref(),
            Err(error) => {
                log::warn!(
                    "Telegram session peer lookup failed for custom emoji set owner {}: {error}; \
                     falling back to ambient access hash",
                    self.owner_user_id
                );
                peer_id.to_ambient_ref()
            }
        };
        Ok(tl::enums::InputUser::from(peer_ref))
    }

    pub fn with_set_title_prefix(
        mut self,
        set_title_prefix: impl Into<String>,
    ) -> Result<Self, GrammersCustomEmojiGatewayConfigError> {
        let set_title_prefix = set_title_prefix.into();
        if set_title_prefix.trim().is_empty() {
            return Err(GrammersCustomEmojiGatewayConfigError::BlankSetTitlePrefix);
        }

        self.set_title_prefix = set_title_prefix;
        Ok(self)
    }

    pub fn set_title_prefix(&self) -> &str {
        &self.set_title_prefix
    }

    async fn publish_new(
        &self,
        request: TelegramCustomEmojiStickerPublishRequest,
    ) -> Result<TelegramCustomEmojiStickerReceipt, TelegramCustomEmojiGatewayError> {
        // Upload OUTSIDE the lock — it is the expensive part and does not read set state.
        let document = self.upload_custom_emoji_document(&request.sticker).await?;
        let item = input_sticker_set_item(&document, &request.sticker.sticker_emoji);

        // The exists-check + create-or-add + read-back must be atomic vs other publishes to the same
        // set, so hold the publish lock across it.
        let _guard = self.publish_lock.lock().await;
        let receipt = self.add_or_create_locked(&request.sticker, item).await?;
        log::info!(
            "published custom emoji to set {} (slot {}): custom_emoji_id={}",
            request.sticker.set_name,
            request.sticker.slot_number,
            receipt.custom_emoji_id,
        );
        Ok(receipt)
    }

    /// Add `item` to the sticker set (creating the set if it does not yet exist) and return the
    /// set-internal document id of the added sticker.
    ///
    /// Not a pure append: a set that is LONGER than this slot's index may first have its trailing
    /// documents DELETED (`truncate_tail`, and only those no slot row claims), and any layout the
    /// database cannot account for is refused as `layout_drift` rather than guessed at.
    ///
    /// The CALLER MUST already hold [`Self::publish_lock`]. The only caller is `publish_new`, which
    /// takes the lock immediately before calling — after its upload, so the expensive, parallelizable
    /// part stays outside the critical section — and holds it until it returns. This helper therefore
    /// must NOT take the lock itself: `publish_lock` is a non-reentrant `tokio::sync::Mutex`, so
    /// reaching for it here would deadlock the publish path permanently (the same hazard that keeps
    /// `truncate_tail` away from `deleteStickerSet`). `plan_tail_truncation` and `truncate_tail`
    /// inherit the requirement: the whole snapshot → decide → mutate → read-back sequence has to run
    /// under ONE continuous hold, or the database facts and the remote layout they are judged against
    /// stop describing the same world. (`replace_existing`'s drift fallback used to be a second
    /// caller; the replace rewrite deleted it, so "another caller already inside the lock" is no
    /// longer a reason for anything here.)
    ///
    /// `createStickerSet` (a fresh set with this one sticker) and `addStickerToSet` both return the
    /// updated `messages.StickerSet`, and it is the set-internal id read back out of it that is the
    /// usable custom emoji id — NOT the uploaded document id, which yields
    /// `RICH_MESSAGE_EMOJI_DOC_INVALID`.
    ///
    /// That id is NOT read back as "the LAST document". The TL schema makes no positional promise for
    /// `addStickerToSet`, so a tail-insert is an assumption — the very assumption that made the
    /// removed `last_document_id` return a SIBLING's id whenever the set had drifted.
    /// `verify_append_postcondition` instead REQUIRES the reply to still describe THIS set and to be
    /// exactly `before_ids` (the layout the mutation actually faced, shortened first if a truncation
    /// ran) plus one more document, and refuses anything else; only once that holds is
    /// `after[before_ids.len()]` — which is then necessarily the final element — known to be the
    /// sticker we just added.
    async fn add_or_create_locked(
        &self,
        sticker: &TelegramCustomEmojiStickerRequest,
        item: tl::enums::InputStickerSetItem,
    ) -> Result<TelegramCustomEmojiStickerReceipt, TelegramCustomEmojiGatewayError> {
        let sticker_set = input_sticker_set_by_short_name(&sticker.set_name);

        // LAYOUT GATE — the positional invariant is ESTABLISHED here, not assumed afterwards.
        //
        // `custom_emoji_slot.set_slot_index` must equal the document's physical index in the remote
        // set. Nothing used to check that: the old code asked "does the set exist?", threw away the
        // document vector it had just fetched, and appended blind. A single wrong pointer therefore
        // became a permanent, self-amplifying capacity leak — the 2026-07 outage.
        let before = self.sticker_set_snapshot(sticker_set.clone()).await?;
        // The layout the mutation below will actually see. It starts as the whole snapshot and is
        // SHORTENED if a truncation reclaims trailing documents, because the append post-condition
        // is judged against it.
        let mut before_ids: Vec<i64> = before
            .as_ref()
            .map(StickerSetSnapshot::ids)
            .unwrap_or_default();
        match plan_append_shape(
            before.as_ref().map(StickerSetSnapshot::len),
            sticker.set_slot_index,
        ) {
            AppendShape::Create | AppendShape::Append => {}
            // Unexpected trailing documents may be crash debris — an add/create that reached
            // Telegram but whose slot row never landed (the shutdown token abandons background
            // tasks at their next await, so every restart is an opportunity). Reclaim them if and
            // only if every guard proves they are debris; otherwise seal.
            //
            // Everything here runs inside the SAME `publish_lock` hold as the snapshot above and the
            // mutation below, so the database facts and the remote layout describe one world.
            AppendShape::NeedsTruncation { tail_len } => {
                let plan = self
                    .plan_tail_truncation(sticker, &before_ids, tail_len)
                    .await?;
                match plan {
                    TruncationPlan::Truncate { tail } => {
                        let snapshot = before
                            .as_ref()
                            .expect("NeedsTruncation implies the set exists");
                        self.truncate_tail(sticker, snapshot, &tail).await?;
                        // The set now holds EXACTLY its first `k` documents — every removal was
                        // verified against the snapshot before the next one was issued — so the
                        // post-condition below has to be judged against the retained prefix.
                        //
                        // Keeping the pre-truncation vector here would fail
                        // `after.len() == before.len() + 1` on every SUCCESSFUL self-heal: the tail
                        // would already be irreversibly deleted, the append would already have
                        // landed, and the refusal would then seal the very set the truncation just
                        // repaired while leaving the fresh document as a brand-new orphan. That is
                        // the exact escalation this campaign exists to remove, so the shortening is
                        // not an optimisation.
                        before_ids.truncate(before_ids.len().saturating_sub(tail.len()));
                    }
                    TruncationPlan::Seal { reason } => {
                        return Err(TelegramCustomEmojiGatewayError::layout_drift(format!(
                            "set {}: {reason}",
                            sticker.set_name,
                        )));
                    }
                }
            }
            AppendShape::Seal(reason) => {
                return Err(TelegramCustomEmojiGatewayError::layout_drift(
                    reason.describe(&sticker.set_name),
                ));
            }
        }

        let set = if before.is_some() {
            let add = tl::functions::stickers::AddStickerToSet {
                stickerset: sticker_set,
                sticker: item,
            };
            invoke_with_flood_wait(
                "stickers.addStickerToSet",
                &sticker.set_name,
                CUSTOM_EMOJI_MAX_FLOOD_WAIT_SECS,
                CUSTOM_EMOJI_MAX_FLOOD_RETRIES,
                || self.client.invoke(&add),
            )
            .await
            .map_err(telegram_gateway_error)?
        } else {
            let create = tl::functions::stickers::CreateStickerSet {
                masks: false,
                emojis: true,
                text_color: false,
                user_id: self.owner().await?,
                title: self.set_title(sticker),
                short_name: sticker.set_name.clone(),
                thumb: None,
                stickers: vec![item],
                software: Some(CUSTOM_EMOJI_GATEWAY_SOFTWARE.to_owned()),
            };
            invoke_with_flood_wait(
                "stickers.createStickerSet",
                &sticker.set_name,
                CUSTOM_EMOJI_MAX_FLOOD_WAIT_SECS,
                CUSTOM_EMOJI_MAX_FLOOD_RETRIES,
                || self.client.invoke(&create),
            )
            .await
            .map_err(telegram_gateway_error)?
        };

        // POST-CONDITION: prefix preservation.
        //
        // The new sticker's set-internal id is not knowable in advance, and the TL schema promises
        // NOTHING about where an added sticker lands (`stickers.addStickerToSet` has no positional
        // contract). Reading back "the last document" therefore assumes a tail-insert that was never
        // guaranteed, and reading back `after[set_slot_index]` re-creates the sibling mix-up this
        // whole campaign exists to remove.
        //
        // Instead: require that the append left the prefix untouched and grew the set by exactly
        // one. The new id is then `after[before.len()]` BY CONSTRUCTION, not by assumption.
        let after = decode_sticker_set(set)?;
        let custom_emoji_id = verify_append_postcondition(&before_ids, &after, &sticker.set_name)
            .map_err(TelegramCustomEmojiGatewayError::layout_drift)?;
        // Holds by construction given the checks above; `set_slot_index` is only ever
        // `slot_number % capacity`, which the allocator keeps equal to the append position.
        debug_assert_eq!(before_ids.len() as i64, sticker.set_slot_index);

        Ok(TelegramCustomEmojiStickerReceipt {
            custom_emoji_id: custom_emoji_id.to_string(),
        })
    }

    /// Fetches the database facts the truncation guards need and runs the pure decision.
    ///
    /// Caller MUST already hold [`Self::publish_lock`]: these reads have to describe the same world
    /// as the remote snapshot they are judged against.
    ///
    /// A read failure is a plain (RETRYABLE) gateway error, never layout drift. The database being
    /// briefly unavailable says nothing about the remote set's shape, and sealing on it would
    /// destroy capacity over a transient local problem.
    async fn plan_tail_truncation(
        &self,
        sticker: &TelegramCustomEmojiStickerRequest,
        before_ids: &[i64],
        tail_len: usize,
    ) -> Result<TruncationPlan, TelegramCustomEmojiGatewayError> {
        let claims_error = |error: crate::services::CustomEmojiSlotClaimsError| {
            TelegramCustomEmojiGatewayError::new(format!(
                "could not read slot claims while checking set {} for reclaimable trailing \
                 documents: {error}",
                sticker.set_name,
            ))
        };

        let db_prefix = self
            .slot_claims
            .set_prefix_ids(sticker.set_index, sticker.set_slot_index)
            .await
            .map_err(claims_error)?;

        // Guard 4 is evaluated by the pure function too, but bounding the loop here keeps a wildly
        // drifted set from turning into hundreds of index probes before being refused.
        let tail_start = before_ids.len().saturating_sub(tail_len);
        let mut tail_claimants = Vec::with_capacity(tail_len.min(MAX_TRUNCATABLE_TAIL));
        for id in before_ids[tail_start..].iter().take(MAX_TRUNCATABLE_TAIL) {
            // `own_slot_id = None`: a truncation is an APPEND-path guard, so there is no row of our
            // own to except — and a document our own row happened to claim would be just as live as
            // a sibling's. With nothing excepted, every claimant lands in `other_claimant` and the
            // guard refuses, which is the fail-closed direction.
            tail_claimants.push(
                self.slot_claims
                    .claimants_of(*id, None)
                    .await
                    .map_err(claims_error)?,
            );
        }

        Ok(plan_truncation(
            before_ids,
            sticker.set_slot_index,
            &db_prefix,
            &tail_claimants,
        ))
    }

    /// Removes the approved trailing documents, LAST FIRST, verifying after every single removal.
    ///
    /// Caller MUST already hold [`Self::publish_lock`].
    ///
    /// Removing from the end means the set only ever shrinks by its last element, so each read-back
    /// is a plain prefix check — and a mid-sequence abort leaves a shorter but still ALIGNED set
    /// rather than a hole. The first read-back that does not match aborts and seals; there is no
    /// "try the next one anyway".
    ///
    /// There is deliberately NO empty-set branch: a `k == 0` truncation is refused upstream rather
    /// than turned into `deleteStickerSet`. That call re-acquires this very lock, which is a
    /// non-reentrant `tokio::Mutex` — it would deadlock the publish path permanently.
    async fn truncate_tail(
        &self,
        sticker: &TelegramCustomEmojiStickerRequest,
        before: &StickerSetSnapshot,
        tail: &[i64],
    ) -> Result<(), TelegramCustomEmojiGatewayError> {
        log::warn!(
            "set {} has {} document(s) past slot index {}; every one is unreferenced crash debris, \
             reclaiming them so the slot can be appended",
            sticker.set_name,
            tail.len(),
            sticker.set_slot_index,
        );

        remove_tail_last_first(&sticker.set_name, before, tail, |document| async move {
            let remove = tl::functions::stickers::RemoveStickerFromSet {
                sticker: input_document_from_document(&document),
            };
            let after = invoke_with_flood_wait(
                "stickers.removeStickerFromSet",
                &sticker.set_name,
                CUSTOM_EMOJI_MAX_FLOOD_WAIT_SECS,
                CUSTOM_EMOJI_MAX_FLOOD_RETRIES,
                || self.client.invoke(&remove),
            )
            .await
            .map_err(telegram_gateway_error)?;

            decode_sticker_set(after)
        })
        .await
    }

    /// Replace this slot's document IN PLACE, refusing rather than guessing when the position does
    /// not belong to us.
    ///
    /// Rewritten snapshot-first. The old flow resolved the stored id via
    /// `messages.getCustomEmojiDocuments` BEFORE taking the lock and propagated its failure with
    /// `?`, so a dangling stored id failed there and every recovery path below was unreachable.
    /// Dropping that call also removes a round trip from the hottest path in the system: every
    /// already-badged peer runs this on every avatar change.
    ///
    /// The two blind-append fallbacks are GONE. They were the only appends in the system that did
    /// not hold the allocation lock, and they kept the stale `set_slot_index` while adding a
    /// document at the end — turning a one-off pointer error into a permanent, self-amplifying
    /// capacity leak. Refusing is strictly better: the badge keeps rendering, and the slot is
    /// recorded for an operator instead of quietly corrupting its set.
    async fn replace_existing(
        &self,
        request: TelegramCustomEmojiStickerReplaceRequest,
    ) -> Result<TelegramCustomEmojiStickerReceipt, TelegramCustomEmojiGatewayError> {
        let old_id = replace_target_id(
            &request.old_custom_emoji_id,
            &request.sticker.set_name,
            request.sticker.set_slot_index,
        )?;

        // Upload OUTSIDE the lock — expensive, and it reads no set state.
        let new_document = self.upload_custom_emoji_document(&request.sticker).await?;
        let new_sticker = input_sticker_set_item(&new_document, &request.sticker.sticker_emoji);
        let sticker_set = input_sticker_set_by_short_name(&request.sticker.set_name);

        // Snapshot, decide and mutate under ONE lock hold: the position rule is only sound if the
        // layout it read is the layout being mutated.
        let _guard = self.publish_lock.lock().await;
        let Some(before) = self.sticker_set_snapshot(sticker_set).await? else {
            // BOTH conclusions at once, and both are about durable state. The set is gone, so
            // nothing may ever be appended to it again (seal); and this row's target is gone with
            // it, so no future pass can succeed either (block). Sealing alone was not enough:
            // sealing only stops NEW allocations into the set, while the slots already living in it
            // keep refreshing — so this peer would fetch, resize and re-enter the publish gate every
            // single pass, forever, to be refused here again.
            return Err(TelegramCustomEmojiGatewayError::set_missing_for_replace(
                format!(
                    "set {} does not exist remotely, so slot index {} cannot be replaced",
                    request.sticker.set_name, request.sticker.set_slot_index,
                ),
            ));
        };
        let before_ids = before.ids();

        let target_claimants = match before_ids
            .get(usize::try_from(request.sticker.set_slot_index).unwrap_or(usize::MAX))
        {
            Some(&target) => self
                .slot_claims
                .claimants_of(target, Some(request.own_slot_id))
                .await
                .map_err(|error| {
                    // Retryable: a database read failing says nothing about the remote layout.
                    TelegramCustomEmojiGatewayError::new(format!(
                        "could not read slot claims while replacing in set {}: {error}",
                        request.sticker.set_name,
                    ))
                })?,
            // No document at our index at all; `plan_replace` refuses on the out-of-range check
            // below and never looks at this.
            None => CustomEmojiSlotClaimants::default(),
        };

        let index = match plan_replace(
            &before_ids,
            request.sticker.set_slot_index,
            old_id,
            target_claimants,
        ) {
            ReplacePlan::ReplaceAt { index, .. } => index,
            ReplacePlan::Retry { reason } => {
                // NOT a block: the slot is already in the state a refresh would produce, so the
                // caller should simply re-read and move on.
                return Err(TelegramCustomEmojiGatewayError::new(format!(
                    "set {}: {reason}",
                    request.sticker.set_name,
                )));
            }
            ReplacePlan::Block { reason } => {
                return Err(TelegramCustomEmojiGatewayError::replace_blocked(format!(
                    "set {}: {reason}",
                    request.sticker.set_name,
                )));
            }
        };

        let replace = tl::functions::stickers::ReplaceSticker {
            sticker: input_document_from_document(&before.documents[index]),
            new_sticker,
        };
        let after = invoke_with_flood_wait(
            "stickers.replaceSticker",
            &request.sticker.set_name,
            CUSTOM_EMOJI_MAX_FLOOD_WAIT_SECS,
            CUSTOM_EMOJI_MAX_FLOOD_RETRIES,
            || self.client.invoke(&replace),
        )
        .await
        .map_err(telegram_gateway_error)?;

        let after = decode_sticker_set(after)?;
        let custom_emoji_id =
            verify_replace_postcondition(&before_ids, index, &after, &request.sticker.set_name)
                .map_err(TelegramCustomEmojiGatewayError::layout_drift)?;

        log::info!(
            "replaced custom emoji in set {} (slot {}, index {index}): \
             custom_emoji_id={custom_emoji_id}",
            request.sticker.set_name,
            request.sticker.slot_number,
        );

        Ok(TelegramCustomEmojiStickerReceipt {
            custom_emoji_id: custom_emoji_id.to_string(),
        })
    }

    async fn upload_custom_emoji_document(
        &self,
        sticker: &TelegramCustomEmojiStickerRequest,
    ) -> Result<tl::types::Document, TelegramCustomEmojiGatewayError> {
        let filename = format!(
            "teleporter-ce-{}-{}.png",
            sticker.set_index, sticker.set_slot_index
        );
        // upload_stream wraps chunk-invoke failures in io::Error; recover the InvocationError so a
        // mandated 420 wait on a chunk gets the same in-lane sleep as every other RPC in this file,
        // and so `telegram_gateway_error` keeps the retry_after the refresh pass's account-level
        // circuit breaker aborts on (otherwise an upload-phase flood looks like a plain failure and
        // the pass keeps feeding it with fresh uploads).
        let uploaded = invoke_with_flood_wait(
            "upload_stream",
            &format!("set {} slot {}", sticker.set_index, sticker.set_slot_index),
            CUSTOM_EMOJI_MAX_FLOOD_WAIT_SECS,
            CUSTOM_EMOJI_MAX_FLOOD_RETRIES,
            || {
                let filename = filename.clone();
                async move {
                    // Fresh cursor per attempt: a flood retry must restart the upload from byte 0
                    // (grammers mints a new file_id per upload_stream call, so restarts are clean).
                    let mut stream = Cursor::new(sticker.asset.bytes.as_slice());
                    self.client
                        .upload_stream(&mut stream, sticker.asset.bytes.len(), filename)
                        .await
                        .map_err(recover_upload_invocation_error)
                }
            },
        )
        .await
        .map_err(|error| {
            let base = telegram_gateway_error(error);
            TelegramCustomEmojiGatewayError {
                message: format!("failed to upload custom emoji asset: {}", base.message),
                retry_after_secs: base.retry_after_secs,
                // An upload failure says nothing about the set's layout.
                layout_drift: false,
                replace_blocked: false,
            }
        })?;

        let upload = tl::functions::messages::UploadMedia {
            business_connection_id: None,
            peer: tl::enums::InputPeer::PeerSelf,
            media: tl::types::InputMediaUploadedDocument {
                nosound_video: false,
                force_file: false,
                spoiler: false,
                file: uploaded.raw,
                thumb: None,
                mime_type: sticker.asset.mime_type.clone(),
                attributes: vec![
                    tl::types::DocumentAttributeCustomEmoji {
                        free: false,
                        text_color: false,
                        alt: sticker.sticker_emoji.clone(),
                        stickerset: tl::enums::InputStickerSet::Empty,
                    }
                    .into(),
                ],
                stickers: None,
                video_cover: None,
                video_timestamp: None,
                ttl_seconds: None,
            }
            .into(),
        };
        let media = invoke_with_flood_wait(
            "messages.uploadMedia",
            &format!("set {} slot {}", sticker.set_index, sticker.set_slot_index),
            CUSTOM_EMOJI_MAX_FLOOD_WAIT_SECS,
            CUSTOM_EMOJI_MAX_FLOOD_RETRIES,
            || self.client.invoke(&upload),
        )
        .await
        .map_err(telegram_gateway_error)?;

        document_from_uploaded_media(media)
    }

    /// The set's current layout, or `None` when it does not exist yet.
    ///
    /// This used to be an exists-check returning `bool` — it made the SAME `getStickerSet` call and
    /// threw the document vector away. Returning the snapshot instead costs ZERO extra RPCs and is
    /// what makes a pre-mutation layout check affordable on the hot path.
    ///
    /// Only the missing-set family maps to `None`; every other failure (network blip, decode
    /// problem, `NotModified`) propagates as a RETRYABLE error and must never be mistaken for
    /// "the set is absent" or for layout drift. Without that rule one flaky call could either
    /// re-create a live set or permanently seal a healthy one.
    async fn sticker_set_snapshot(
        &self,
        sticker_set: tl::enums::InputStickerSet,
    ) -> Result<Option<StickerSetSnapshot>, TelegramCustomEmojiGatewayError> {
        let get = tl::functions::messages::GetStickerSet {
            stickerset: sticker_set,
            hash: 0,
        };
        match invoke_with_flood_wait(
            "messages.getStickerSet",
            "custom emoji sticker set layout",
            CUSTOM_EMOJI_MAX_FLOOD_WAIT_SECS,
            CUSTOM_EMOJI_MAX_FLOOD_RETRIES,
            || self.client.invoke(&get),
        )
        .await
        {
            Ok(set) => decode_sticker_set(set).map(Some),
            Err(error) if is_missing_sticker_set_error(&error) => Ok(None),
            Err(error) => Err(telegram_gateway_error(error)),
        }
    }

    fn set_title(&self, sticker: &TelegramCustomEmojiStickerRequest) -> String {
        format!("{} {}", self.set_title_prefix, sticker.set_index)
    }

    async fn delete_set(
        &self,
        short_name: &str,
    ) -> Result<TelegramCustomEmojiDeleteOutcome, TelegramCustomEmojiGatewayError> {
        let set = input_sticker_set_by_short_name(short_name);
        // Hold the SAME lock the publish path uses, so a delete cannot race a concurrent
        // create/add/replace read-back (which relies on the set's documents not shifting mid-call).
        let _guard = self.publish_lock.lock().await;
        let del = tl::functions::stickers::DeleteStickerSet { stickerset: set };
        match invoke_with_flood_wait(
            "stickers.deleteStickerSet",
            short_name,
            CUSTOM_EMOJI_MAX_FLOOD_WAIT_SECS,
            CUSTOM_EMOJI_MAX_FLOOD_RETRIES,
            || self.client.invoke(&del),
        )
        .await
        {
            Ok(_) => {
                log::info!("deleted custom emoji sticker set {short_name}");
                Ok(TelegramCustomEmojiDeleteOutcome::Deleted)
            }
            // A set already deleted out-of-band (or a double delete) is success — the DB row is then
            // cleared regardless, resolving drift.
            Err(error) if is_missing_sticker_set_error(&error) => {
                Ok(TelegramCustomEmojiDeleteOutcome::AlreadyGone)
            }
            Err(error) => Err(telegram_gateway_error(error)),
        }
    }
}

impl TelegramCustomEmojiGateway for GrammersCustomEmojiGateway {
    fn publish_custom_emoji_sticker<'a>(
        &'a self,
        request: TelegramCustomEmojiStickerPublishRequest,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        TelegramCustomEmojiStickerReceipt,
                        TelegramCustomEmojiGatewayError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move { self.publish_new(request).await })
    }

    fn replace_custom_emoji_sticker<'a>(
        &'a self,
        request: TelegramCustomEmojiStickerReplaceRequest,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        TelegramCustomEmojiStickerReceipt,
                        TelegramCustomEmojiGatewayError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move { self.replace_existing(request).await })
    }

    fn delete_sticker_set<'a>(
        &'a self,
        short_name: &'a str,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        TelegramCustomEmojiDeleteOutcome,
                        TelegramCustomEmojiGatewayError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move { self.delete_set(short_name).await })
    }
}

/// Bridge the Telegram gateway to the services-layer [`crate::services::CustomEmojiSetDeleter`] seam, mapping the
/// adapter outcome/error types across so the store-backed purger can drive deletes without depending
/// on the adapter's concrete types.
impl crate::services::CustomEmojiSetDeleter for GrammersCustomEmojiGateway {
    fn delete_sticker_set<'a>(
        &'a self,
        short_name: &'a str,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        crate::services::CustomEmojiSetDeleteOutcome,
                        crate::services::CustomEmojiSetDeleteError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            match self.delete_set(short_name).await {
                Ok(TelegramCustomEmojiDeleteOutcome::Deleted) => {
                    Ok(crate::services::CustomEmojiSetDeleteOutcome::Deleted)
                }
                Ok(TelegramCustomEmojiDeleteOutcome::AlreadyGone) => {
                    Ok(crate::services::CustomEmojiSetDeleteOutcome::AlreadyGone)
                }
                Err(error) => Err(crate::services::CustomEmojiSetDeleteError::new(
                    error.to_string(),
                )),
            }
        })
    }
}

/// Bridge the gateway to the services-layer [`crate::services::CustomEmojiSetReader`] seam — the one
/// READ path out of this adapter, used by `/emoji verify`.
///
/// Reuses [`GrammersCustomEmojiGateway::sticker_set_snapshot`] rather than issuing its own
/// `getStickerSet`, so the missing-set-vs-retryable split (and the `NotModified` trap that split was
/// written to survive) has exactly ONE definition. It also does not take `publish_lock`: this is a
/// read, and blocking a publish behind an operator's diagnostic — or the diagnostic behind a
/// publish's flood budget — buys nothing, since a publish's slot row is written by its caller after
/// that lock is already released.
impl crate::services::CustomEmojiSetReader for GrammersCustomEmojiGateway {
    fn sticker_set_layout<'a>(
        &'a self,
        short_name: &'a str,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        Option<crate::services::CustomEmojiSetLayout>,
                        crate::services::CustomEmojiSetReadError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let set = input_sticker_set_by_short_name(short_name);
            match self.sticker_set_snapshot(set).await {
                Ok(Some(snapshot)) => Ok(Some(crate::services::CustomEmojiSetLayout {
                    document_ids: snapshot.ids(),
                    short_name: snapshot.short_name,
                })),
                Ok(None) => Ok(None),
                Err(error) => Err(crate::services::CustomEmojiSetReadError::new(
                    error.to_string(),
                )),
            }
        })
    }
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum GrammersCustomEmojiGatewayConfigError {
    #[error("Telegram custom emoji set title prefix cannot be blank")]
    BlankSetTitlePrefix,
}

fn telegram_asset_from(asset: &CustomEmojiAvatarAsset) -> TelegramCustomEmojiStickerAsset {
    TelegramCustomEmojiStickerAsset {
        bytes: asset.bytes.clone(),
        width: asset.width,
        height: asset.height,
        mime_type: asset.mime_type.to_owned(),
    }
}

fn input_sticker_set_by_short_name(short_name: &str) -> tl::enums::InputStickerSet {
    tl::types::InputStickerSetShortName {
        short_name: short_name.to_owned(),
    }
    .into()
}

fn input_sticker_set_item(
    document: &tl::types::Document,
    sticker_emoji: &str,
) -> tl::enums::InputStickerSetItem {
    tl::types::InputStickerSetItem {
        document: input_document_from_document(document),
        emoji: sticker_emoji.to_owned(),
        mask_coords: None,
        keywords: None,
    }
    .into()
}

fn input_document_from_document(document: &tl::types::Document) -> tl::enums::InputDocument {
    tl::types::InputDocument {
        id: document.id,
        access_hash: document.access_hash,
        file_reference: document.file_reference.clone(),
    }
    .into()
}

// `sticker_set_documents` was removed with the layout gate: it mapped `NotModified` to an EMPTY
// vector, which would report a healthy 200-document set as length 0 and seal it. `decode_sticker_set`
// treats that variant as a retryable read failure instead.

/// A decoded `messages.getStickerSet` response: the set's own short name plus its documents IN
/// REMOTE ORDER, with `access_hash` / `file_reference` retained.
///
/// Everything positional in this module reads from here. Keeping the full `tl::types::Document`
/// rather than bare ids is what lets a later step build an `InputDocument` (which needs
/// `access_hash` + `file_reference`) without a second round trip, and keeping `short_name` is what
/// lets a mutation's read-back prove it touched the set we aimed at — `stickers.replaceSticker` has
/// no stickerset parameter, so the server infers the set from the document alone.
#[derive(Debug, Clone, PartialEq)]
struct StickerSetSnapshot {
    short_name: String,
    documents: Vec<tl::types::Document>,
}

impl StickerSetSnapshot {
    fn ids(&self) -> Vec<i64> {
        self.documents.iter().map(|document| document.id).collect()
    }

    fn len(&self) -> usize {
        self.documents.len()
    }
}

/// Decodes a `messages.getStickerSet` response into a positional snapshot.
///
/// `NotModified` is an ERROR here, not an empty set. It is the server saying "nothing changed since
/// the hash you sent", which carries no document vector at all; treating it as `[]` would report a
/// remote length of 0 and turn a perfectly healthy 200-document set into a layout-drift seal. This
/// module always sends `hash: 0`, so the variant should be unreachable — but it is representable,
/// and the cost of being wrong is one-way.
fn decode_sticker_set(
    set: tl::enums::messages::StickerSet,
) -> Result<StickerSetSnapshot, TelegramCustomEmojiGatewayError> {
    let tl::enums::messages::StickerSet::Set(set) = set else {
        // Retryable on purpose: NOT `layout_drift`.
        return Err(TelegramCustomEmojiGatewayError::new(
            "Telegram returned messages.stickerSetNotModified for a hash:0 getStickerSet; \
             cannot read the set layout, retrying",
        ));
    };

    let tl::enums::StickerSet::Set(meta) = set.set;
    let mut documents = Vec::with_capacity(set.documents.len());
    for document in set.documents {
        // `DocumentEmpty` carries no id, so a set containing one cannot be reasoned about
        // positionally. Retryable rather than drift: it is a decode limitation, not evidence the
        // set is misaligned.
        let document = tl::types::Document::try_from(document).map_err(|_| {
            TelegramCustomEmojiGatewayError::new(format!(
                "sticker set {} contains a non-reusable (empty) document; cannot read its layout",
                meta.short_name,
            ))
        })?;
        documents.push(document);
    }

    Ok(StickerSetSnapshot {
        short_name: meta.short_name,
        documents,
    })
}

/// The removal SEQUENCE for an approved truncation: last document first, verified after each one.
///
/// Split out of [`GrammersCustomEmojiGateway::truncate_tail`] so the ordering, the per-step
/// re-check and the abort-on-first-mismatch rule can be driven by a test. The gateway supplies
/// `remove_and_read_back` (an RPC + read-back); everything that decides whether to keep going lives
/// here. Without this seam the only tested part of a truncation was the arithmetic that chose the
/// tail — and the part that can irreversibly delete a live badge is this one.
///
/// LAST FIRST is not a preference. Each removal then shrinks the set by its final element, so every
/// read-back is a plain prefix check, and an abort part-way through leaves a SHORTER BUT STILL
/// ALIGNED set rather than a hole in the middle that no slot index would ever match again.
async fn remove_tail_last_first<F, Fut>(
    set_name: &str,
    before: &StickerSetSnapshot,
    tail: &[i64],
    mut remove_and_read_back: F,
) -> Result<(), TelegramCustomEmojiGatewayError>
where
    F: FnMut(tl::types::Document) -> Fut,
    Fut: Future<Output = Result<StickerSetSnapshot, TelegramCustomEmojiGatewayError>>,
{
    let before_ids = before.ids();
    let Some(keep) = before_ids.len().checked_sub(tail.len()) else {
        return Err(TelegramCustomEmojiGatewayError::layout_drift(format!(
            "internal: a {}-document tail cannot be reclaimed from set {set_name}, which holds {}",
            tail.len(),
            before_ids.len(),
        )));
    };

    for (offset, id) in tail.iter().enumerate().rev() {
        let position = keep + offset;
        // Re-check that the snapshot really holds this id here — a cheap guard against an
        // indexing slip, and the only thing standing between an off-by-one and deleting a live
        // badge.
        let Some(document) = before.documents.get(position).filter(|d| d.id == *id) else {
            return Err(TelegramCustomEmojiGatewayError::layout_drift(format!(
                "internal: expected document {id} at position {position} of set {set_name}",
            )));
        };
        let after = remove_and_read_back(document.clone()).await?;
        verify_removal_postcondition(&before_ids, position, &after, set_name).map_err(
            |problem| {
                // First mismatch aborts: a set that did not shrink the way we asked is a set we no
                // longer understand, and the next removal would be a guess.
                TelegramCustomEmojiGatewayError::layout_drift(format!(
                    "reclaiming document {id}: {problem}"
                ))
            },
        )?;
    }

    Ok(())
}

/// What an append/create may do, given the remote layout and the slot's own index.
///
/// The ONE legal append is onto a set whose length equals the slot's index — that is the positional
/// invariant, checked before the mutation rather than assumed after it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AppendShape {
    /// The set does not exist yet and this is slot index 0: create it.
    Create,
    /// `remote.len() == k`: appending puts the new document exactly at index `k`.
    Append,
    /// `remote.len() > k`: the tail beyond `k` may be reclaimable crash orphans. Whether it actually
    /// is depends on guards this function cannot evaluate (they need database facts), so it only
    /// reports the shape.
    NeedsTruncation { tail_len: usize },
    /// Refuse and seal. Never guess.
    Seal(SealReason),
}

/// Why an append was refused. Rendered into the set's `sealed_reason`, so it is written for an
/// operator reading `/emoji`, not for a log grep.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SealReason {
    /// The database says this slot is at index `k`, but the remote set holds FEWER than `k`
    /// documents — someone deleted stickers out of band. Truncating cannot fix a set that is too
    /// SHORT, and appending would land the document at the wrong index.
    RemoteShorterThanSlot { remote_len: usize, expected: i64 },
    /// The set does not exist remotely, yet the database expects this slot at a non-zero index —
    /// creating it would put the document at index 0 and silently break every later slot.
    MissingSetForNonZeroSlot { expected: i64 },
    /// `set_slot_index` is negative. The schema has no `CHECK (set_slot_index >= 0)`, so this is
    /// representable; refuse instead of converting it into a huge `usize`.
    NegativeSlotIndex { set_slot_index: i64 },
}

/// Upper bound on how many trailing documents a single truncation may remove.
///
/// Each removal is its own RPC under `invoke_with_flood_wait` (up to 600s × 5), while the refresh
/// pass's `request_interval` throttle is PER PEER — so an unbounded tail could monopolise the
/// account's sticker-set budget for an hour on behalf of one peer. Capping at 4 makes throttling, a
/// partial-failure contract, and a separate flood budget all unnecessary: anything larger is not a
/// crash orphan (a crash loses at most the one document it was appending) and deserves a human.
const MAX_TRUNCATABLE_TAIL: usize = 4;

/// What to do about documents sitting past the slot's own index.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TruncationPlan {
    /// Every guard passed: remove these ids (caller removes them in REVERSE order, so the set only
    /// ever shrinks from the end and each read-back is a simple prefix check).
    Truncate { tail: Vec<i64> },
    /// Some guard failed. Seal instead of guessing — a wrong removal cannot be undone.
    Seal { reason: String },
}

/// The truncation guards. Pure: every database fact is passed in, already fetched under the publish
/// lock by the caller.
///
/// `tail_claimants[i]` says who claims `remote_ids[k + i]`. It is read with no `own_slot_id`, so any
/// claim at all — including one held by the row currently appending — shows up as `other_claimant`
/// and refuses the truncation.
///
/// A tail is only reclaimable when it is provably crash debris: the prefix is exactly what the
/// database says, nothing anywhere references the tail, the tail is small, and removing it leaves
/// the set standing. Anything else seals — a removal cannot be undone, so every ambiguity resolves
/// toward refusing.
fn plan_truncation(
    remote_ids: &[i64],
    set_slot_index: i64,
    db_prefix: &[i64],
    tail_claimants: &[CustomEmojiSlotClaimants],
) -> TruncationPlan {
    let Ok(k) = usize::try_from(set_slot_index) else {
        return TruncationPlan::Seal {
            reason: format!("negative slot index {set_slot_index}"),
        };
    };

    // GUARD 5 — never truncate a set that is too SHORT. Also makes every slice below safe.
    let Some(prefix) = remote_ids.get(..k) else {
        return TruncationPlan::Seal {
            reason: format!(
                "remote set holds {} documents, fewer than slot index {k}",
                remote_ids.len(),
            ),
        };
    };
    let tail = &remote_ids[k..];

    // GUARD 0 — a truncation must never empty the set. `k == 0` with anything remote means the tail
    // IS the whole set, and removing its last document makes Telegram drop the set itself. That
    // takes the code somewhere it has no contract for: whether the short name can be recreated
    // afterwards has never been verified against this account, and the recovery would depend on it.
    //
    // The design is explicit that this case seals rather than empties (`k == 0` → seal, and
    // `deleteStickerSet` is never issued from here — it re-acquires the non-reentrant publish lock
    // this code already holds). Sealing costs one set's remaining capacity and is undone by
    // `/emoji unseal`; guessing here costs documents that cannot come back.
    if k == 0 && !tail.is_empty() {
        return TruncationPlan::Seal {
            reason: format!(
                "reclaiming {} document(s) at slot index 0 would empty set; refusing to remove a \
                 set's last document",
                tail.len(),
            ),
        };
    }

    // GUARD 4 — bounded tail. Checked early so a huge drift never fans out into RPCs.
    if tail.len() > MAX_TRUNCATABLE_TAIL {
        return TruncationPlan::Seal {
            reason: format!(
                "{} unexpected trailing documents past slot index {k} exceeds the \
                 {MAX_TRUNCATABLE_TAIL}-document truncation limit; this is not crash debris",
                tail.len(),
            ),
        };
    }

    // GUARD 1 — the prefix is EXACTLY what the database claims. This is what makes "the tail is
    // everything past k" meaningful at all; without it a shifted set would look truncatable while
    // every surviving slot pointed one place to the left.
    //
    // Compared as a vector, not as COUNT + MAX: the schema has no `CHECK (set_slot_index >= 0)`, so
    // {-1, 1} matches count 2 / max 1 exactly as well as {0, 1} does.
    if prefix != db_prefix {
        return TruncationPlan::Seal {
            reason: format!(
                "remote prefix of {k} document(s) does not match the {} slot row(s) this database \
                 has for the set",
                db_prefix.len(),
            ),
        };
    }

    // GUARD 2 — nothing anywhere claims a tail document. Whole-table scope, not per-set: the slot
    // upsert's `ON CONFLICT(remote_peer_id) DO UPDATE SET set_id = excluded.set_id` can MOVE a row
    // to another set while its id still points at a document in the old one.
    for (offset, claimants) in tail_claimants.iter().enumerate() {
        if !claimants.is_unclaimed() {
            return TruncationPlan::Seal {
                reason: format!(
                    "trailing document {} past slot index {k} is still claimed by slot row \
                     {}; it is a live badge, not crash debris",
                    tail.get(offset).copied().unwrap_or_default(),
                    claimants
                        .other_claimant
                        .map_or_else(|| "(self)".to_owned(), |slot_id| slot_id.to_string()),
                ),
            };
        }
    }
    if tail_claimants.len() != tail.len() {
        return TruncationPlan::Seal {
            reason: format!(
                "claim lookup covered {} of {} trailing documents",
                tail_claimants.len(),
                tail.len(),
            ),
        };
    }

    // GUARD 3 — a tail id must not ALSO appear in the prefix. `removeStickerFromSet` takes an
    // `InputDocument`, with no way to say WHICH occurrence, so removing a shared id could delete the
    // live copy and leave the orphan.
    for id in tail {
        if prefix.contains(id) {
            return TruncationPlan::Seal {
                reason: format!(
                    "trailing document {id} also appears within the first {k} documents; \
                     removeStickerFromSet cannot target one occurrence"
                ),
            };
        }
    }

    TruncationPlan::Truncate {
        tail: tail.to_vec(),
    }
}

/// What a replace may do at this slot's own position.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ReplacePlan {
    /// Swap the document currently at `index` (which is `target`).
    ReplaceAt { index: usize, target: i64 },
    /// A concurrent refresh of the SAME peer already moved this slot on; our `old_id` is a stale
    /// read. Retry rather than block — the slot is by definition already correct.
    Retry { reason: String },
    /// The position belongs to someone else. Record it and stop; never append.
    Block { reason: String },
}

/// The document id this row says it owns, or the durable reason it owns none.
///
/// A stored id that is not a number is DURABLE state, not a transient failure: the same string will
/// fail to parse on every future pass, and each of those passes has already paid for an avatar fetch
/// and a Lanczos3 resize upstream and is holding the account-wide publish permit by the time it gets
/// here. Blocking the ROW (rather than returning a plain retryable error) stops that treadmill and
/// puts the condition in front of an operator; the set itself is untouched and stays appendable for
/// its other 199 slots, which is why this is `replace_blocked` and NOT `layout_drift`.
///
/// Split out of [`GrammersCustomEmojiGateway::replace_existing`] because that method needs a live
/// Telegram client: inline, the only thing a test could pin would be an error it constructed itself,
/// which would pass just as happily if the classification were reverted to a plain retry.
fn replace_target_id(
    stored_custom_emoji_id: &str,
    set_name: &str,
    set_slot_index: i64,
) -> Result<i64, TelegramCustomEmojiGatewayError> {
    stored_custom_emoji_id.trim().parse::<i64>().map_err(|_| {
        TelegramCustomEmojiGatewayError::replace_blocked(format!(
            "set {set_name}: the id stored for slot index {set_slot_index}, \
             {stored_custom_emoji_id:?}, is not a number, so this slot has no target to replace"
        ))
    })
}

/// The unified position rule for replaces. Pure.
///
/// `target_claimants` describes who claims `before_ids[k]` relative to the row being refreshed.
///
/// `old_id` is NOT optional. The rule "replace only when the target is unclaimed by ANOTHER row"
/// and the concurrency rule "a target claimed by our OWN row means a stale read" are both true, and
/// only `old_id` tells them apart:
///
/// | `other_claimant` | `self_claimed` | `before_ids[k] == old_id` | outcome | why |
/// |---|---|---|---|---|
/// | `Some(_)` | — | — | `Block` | replacing would overwrite a sibling's badge |
/// | `None` | no | — | `ReplaceAt` | nothing owns it; claim the position (heals a lost write) |
/// | `None` | yes | yes | `ReplaceAt` | the ordinary in-place replace — the hot path |
/// | `None` | yes | no | `Retry` | a concurrent pass already updated our row |
///
/// `other_claimant` is tested FIRST and on its own, which is the whole reason the port reports the
/// two facts separately: `custom_emoji_id` is non-unique by design, so our row and a sibling can
/// claim the SAME document, and an answer that could only name one of them would resolve that state
/// to `ReplaceAt` — overwriting the sibling — roughly half the time.
///
/// Dropping `old_id` collapses the last two rows into `Retry`, which would make the ORDINARY case —
/// every one of the already-badged peers, every refresh cycle — retry forever.
///
/// This supersedes the old `unique_position` test, which only fired when the stored id was absent or
/// duplicated. The shape that actually took production down — the id present at the WRONG index —
/// slipped straight past it into a blind append.
fn plan_replace(
    before_ids: &[i64],
    set_slot_index: i64,
    old_id: i64,
    target_claimants: CustomEmojiSlotClaimants,
) -> ReplacePlan {
    let Ok(k) = usize::try_from(set_slot_index) else {
        return ReplacePlan::Block {
            reason: format!("negative slot index {set_slot_index}"),
        };
    };
    let Some(&target) = before_ids.get(k) else {
        return ReplacePlan::Block {
            reason: format!(
                "slot index {k} is past the end of a set holding {} documents",
                before_ids.len(),
            ),
        };
    };

    match target_claimants {
        // Someone else claims it — whether or not we do as well. A shared claim is a legitimate
        // state (identical avatars dedup to one document), and it is still not ours to overwrite.
        CustomEmojiSlotClaimants {
            other_claimant: Some(claimant),
            self_claimed,
        } => ReplacePlan::Block {
            reason: format!(
                "document {target} at slot index {k} belongs to slot row {claimant}, not this one \
                 alone (also claimed by this row: {self_claimed}); replacing it would overwrite \
                 that peer's badge"
            ),
        },
        CustomEmojiSlotClaimants {
            other_claimant: None,
            self_claimed: false,
        } => ReplacePlan::ReplaceAt { index: k, target },
        CustomEmojiSlotClaimants {
            other_claimant: None,
            self_claimed: true,
        } => {
            if target == old_id {
                ReplacePlan::ReplaceAt { index: k, target }
            } else {
                ReplacePlan::Retry {
                    reason: format!(
                        "slot index {k} holds document {target}, but this refresh started from \
                         {old_id}; a concurrent refresh of the same peer already moved it"
                    ),
                }
            }
        }
    }
}

/// Post-condition for a replace: the set kept its length and changed at exactly one index.
///
/// `stickers.replaceSticker` has NO stickerset parameter — the server infers the set from the
/// document — so confirming the short name is the only proof we touched the intended set.
fn verify_replace_postcondition(
    before_ids: &[i64],
    index: usize,
    after: &StickerSetSnapshot,
    set_name: &str,
) -> Result<i64, String> {
    if after.short_name != set_name {
        return Err(format!(
            "replace came back describing set {} instead of {set_name}",
            after.short_name,
        ));
    }

    let after_ids = after.ids();
    if after_ids.len() != before_ids.len() {
        return Err(format!(
            "replace in set {set_name} changed the document count from {} to {}",
            before_ids.len(),
            after_ids.len(),
        ));
    }
    for (position, (before, after)) in before_ids.iter().zip(after_ids.iter()).enumerate() {
        if position != index && before != after {
            return Err(format!(
                "replace in set {set_name} also changed index {position} (document {before} -> \
                 {after}); only index {index} should have moved"
            ));
        }
    }

    Ok(after_ids[index])
}

/// Post-condition for an append/create: the mutation preserved the prefix and grew the set by
/// exactly one. Returns the new document's id, which is `after[before.len()]` BY CONSTRUCTION.
///
/// Pure, so the shapes that matter — a same-length id shuffle, an unchanged count from Telegram
/// deduping the upload, an append at the very last index — are unit-testable without a Telegram
/// client.
///
/// This replaces "read back the LAST document", which assumed a tail-insert the TL schema never
/// promises and therefore returned a SIBLING's id whenever the set had drifted.
fn verify_append_postcondition(
    before_ids: &[i64],
    after: &StickerSetSnapshot,
    set_name: &str,
) -> Result<i64, String> {
    if after.short_name != set_name {
        return Err(format!(
            "publish came back describing set {} instead of {set_name}",
            after.short_name,
        ));
    }

    let after_ids = after.ids();
    if after_ids.len() != before_ids.len() + 1 {
        return Err(format!(
            "publish to set {set_name} left {} documents, expected {}",
            after_ids.len(),
            before_ids.len() + 1,
        ));
    }
    if after_ids[..before_ids.len()] != *before_ids {
        return Err(format!(
            "publish to set {set_name} CHANGED the first {} documents; the append did not land at \
             index {}",
            before_ids.len(),
            before_ids.len(),
        ));
    }

    Ok(after_ids[before_ids.len()])
}

/// Post-condition for a single tail removal: the set is now exactly the snapshot truncated at
/// `position`, and it is still the set we aimed at.
///
/// `removeStickerFromSet` takes only a document — the server infers the set — so confirming the
/// short name is not optional.
fn verify_removal_postcondition(
    before_ids: &[i64],
    position: usize,
    after: &StickerSetSnapshot,
    set_name: &str,
) -> Result<(), String> {
    if after.short_name != set_name {
        return Err(format!(
            "removal came back describing set {} instead of {set_name}",
            after.short_name,
        ));
    }

    let expected = &before_ids[..position];
    if after.ids() != expected {
        return Err(format!(
            "removal from set {set_name} left {} documents instead of the expected {}",
            after.len(),
            expected.len(),
        ));
    }

    Ok(())
}

impl SealReason {
    fn describe(&self, set_name: &str) -> String {
        match self {
            Self::RemoteShorterThanSlot {
                remote_len,
                expected,
            } => format!(
                "set {set_name} holds {remote_len} documents but slot index {expected} was expected \
                 at the end; stickers were removed out of band"
            ),
            Self::MissingSetForNonZeroSlot { expected } => format!(
                "set {set_name} does not exist remotely, but slot index {expected} was expected \
                 (only index 0 may create a set)"
            ),
            Self::NegativeSlotIndex { set_slot_index } => {
                format!("set {set_name} was asked for a negative slot index {set_slot_index}")
            }
        }
    }
}

/// The layout gate. Pure, so every branch is unit-testable without a Telegram client.
///
/// `set_slot_index` arrives as `i64` and is range-checked HERE: the schema has no
/// `CHECK (set_slot_index >= 0)`, and `as usize` would turn a negative value into a huge index that
/// then indexes or slices out of bounds. That happens inside the publish lock, on a background
/// refresh task: the unwind takes down the peer's whole refresh with no diagnostic worth reading,
/// and the operator is left with a backtrace instead of a `sealed_reason` naming the set.
/// (`publish_lock` is a `tokio::sync::Mutex`, which does not poison — the guard simply drops — so
/// the damage is the lost, unexplained refresh rather than a permanently jammed publisher.)
///
/// There is deliberately no `AtCapacity` branch: `set_slot_index` is always in `[0, capacity)`, so
/// `remote_len == 200` can never equal it. A genuinely full pool is the allocator's business.
fn plan_append_shape(remote_len: Option<usize>, set_slot_index: i64) -> AppendShape {
    let Ok(k) = usize::try_from(set_slot_index) else {
        return AppendShape::Seal(SealReason::NegativeSlotIndex { set_slot_index });
    };

    let Some(remote_len) = remote_len else {
        return if k == 0 {
            AppendShape::Create
        } else {
            AppendShape::Seal(SealReason::MissingSetForNonZeroSlot {
                expected: set_slot_index,
            })
        };
    };

    match remote_len.cmp(&k) {
        std::cmp::Ordering::Equal => AppendShape::Append,
        std::cmp::Ordering::Greater => AppendShape::NeedsTruncation {
            tail_len: remote_len - k,
        },
        std::cmp::Ordering::Less => AppendShape::Seal(SealReason::RemoteShorterThanSlot {
            remote_len,
            expected: set_slot_index,
        }),
    }
}

// `last_document_id` was removed with the layout gate. It assumed `addStickerToSet` tail-inserts —
// a contract the TL schema never makes — so it silently returned a SIBLING's id whenever the set had
// drifted, which is how one wrong pointer propagated. The new id now comes from the prefix
// -preservation post-condition in `add_or_create_locked`: `after[before.len()]`, by construction.

// `unique_position` was removed with the replace rewrite. It only detected an ABSENT or DUPLICATED
// stored id; the shape that actually took production down — the id present at the WRONG index —
// passed straight through it into a blind append. `plan_replace`'s claimant check covers all three.

// `replaced_document_id` was removed with the replace rewrite; `verify_replace_postcondition`
// checks the whole vector (length kept, exactly one index moved) instead of only the one slot.

fn document_from_uploaded_media(
    media: tl::enums::MessageMedia,
) -> Result<tl::types::Document, TelegramCustomEmojiGatewayError> {
    let tl::enums::MessageMedia::Document(media) = media else {
        return Err(TelegramCustomEmojiGatewayError::new(
            "Telegram did not return a document for uploaded custom emoji asset",
        ));
    };
    let Some(document) = media.document else {
        return Err(TelegramCustomEmojiGatewayError::new(
            "Telegram returned uploaded custom emoji media without document",
        ));
    };

    tl::types::Document::try_from(document).map_err(|_| {
        TelegramCustomEmojiGatewayError::new(
            "Telegram returned non-reusable document for uploaded custom emoji asset",
        )
    })
}

fn is_missing_sticker_set_error(error: &InvocationError) -> bool {
    error.is("STICKERSET_INVALID")
        || error.is("STICKERSET_NOT_FOUND")
        || error.is("STICKERSET_MISSING")
}

fn telegram_gateway_error(error: InvocationError) -> TelegramCustomEmojiGatewayError {
    // Preserve a 420 FLOOD_WAIT's mandated wait so the refresh loop can abort the whole pass on an
    // account-level throttle (e.g. createStickerSet penalised for hours) instead of hammering it.
    let retry_after_secs = match &error {
        InvocationError::Rpc(rpc) if rpc.code == 420 => rpc.value,
        _ => None,
    };
    TelegramCustomEmojiGatewayError {
        message: error.to_string(),
        retry_after_secs,
        // Every RPC-level failure is RETRYABLE. Layout drift is only ever concluded from a
        // successfully decoded set whose shape contradicts the database — never from an error
        // string, because sealing is one-way and capacity-destroying.
        layout_drift: false,
        replace_blocked: false,
    }
}

/// Parses and validates the configured sticker-set owner id into a [`PeerId`]. Pure (no session
/// access) so the id mapping stays unit-testable; the `access_hash` authority resolution lives in
/// [`GrammersCustomEmojiGateway::owner`].
fn set_owner_peer_id(owner_user_id: i64) -> Result<PeerId, TelegramCustomEmojiGatewayError> {
    let invalid = || {
        TelegramCustomEmojiGatewayError::new(format!(
            "invalid custom emoji set owner id {owner_user_id}: must be a Telegram user id \
             (createStickerSet.user_id needs a real user, not a group/channel or the bot itself)"
        ))
    };
    let peer_id = PeerId::from_bot_api_dialog_id(owner_user_id).ok_or_else(invalid)?;
    // A group/channel dialog id ALSO parses here, but converts to `InputUser::Empty`, which makes
    // createStickerSet fail later with an obscure error. Reject anything that is not a concrete user
    // (including the self-user sentinel, which has no bare id) up front so misconfiguration fails
    // fast with a clear message.
    if peer_id.kind() != PeerKind::User || peer_id.bare_id().is_none() {
        return Err(invalid());
    }
    Ok(peer_id)
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    use grammers_tl_types as tl;

    use super::{
        AppendShape, MAX_TRUNCATABLE_TAIL, ReplacePlan, SealReason,
        TelegramCustomEmojiAssetPublisher, TelegramCustomEmojiAssetPublisherConfigError,
        TelegramCustomEmojiDeleteOutcome, TelegramCustomEmojiGateway,
        TelegramCustomEmojiGatewayError, TelegramCustomEmojiStickerPublishRequest,
        TelegramCustomEmojiStickerReceipt, TelegramCustomEmojiStickerReplaceRequest,
        TruncationPlan, document_from_uploaded_media, input_document_from_document,
        input_sticker_set_item, plan_append_shape, plan_replace, plan_truncation,
        remove_tail_last_first, telegram_gateway_error, verify_append_postcondition,
        verify_removal_postcondition, verify_replace_postcondition,
    };
    use crate::domain::{ImType, PeerType, RemotePeerId, RemotePeerKey};
    use crate::services::{
        CustomEmojiAssetPublishRequest, CustomEmojiAssetPublisher, CustomEmojiAvatarAsset,
        CustomEmojiPublishRequest, CustomEmojiSlotClaimants,
    };
    use crate::store::StoredRemotePeer;

    use self::TelegramCustomEmojiGatewayAction::{Publish, Replace};

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum TelegramCustomEmojiGatewayAction {
        Publish(TelegramCustomEmojiStickerPublishRequest),
        Replace(TelegramCustomEmojiStickerReplaceRequest),
    }

    #[derive(Clone, Default)]
    struct FakeTelegramCustomEmojiGateway {
        actions: Arc<Mutex<Vec<TelegramCustomEmojiGatewayAction>>>,
        deletes: Arc<Mutex<Vec<String>>>,
        fail: bool,
        /// Error the replace path answers with instead of the generic `fail` one, so a test can
        /// drive a SPECIFIC typed classification through the publisher boundary.
        replace_error: Option<TelegramCustomEmojiGatewayError>,
        /// When set, `delete_sticker_set` reports the set as already gone rather than deleted.
        delete_already_gone: bool,
    }

    impl FakeTelegramCustomEmojiGateway {
        fn failing() -> Self {
            Self {
                fail: true,
                ..Self::default()
            }
        }

        fn actions(&self) -> Vec<TelegramCustomEmojiGatewayAction> {
            self.actions.lock().unwrap().clone()
        }

        fn deletes(&self) -> Vec<String> {
            self.deletes.lock().unwrap().clone()
        }
    }

    impl TelegramCustomEmojiGateway for FakeTelegramCustomEmojiGateway {
        fn publish_custom_emoji_sticker<'a>(
            &'a self,
            request: TelegramCustomEmojiStickerPublishRequest,
        ) -> Pin<
            Box<
                dyn Future<
                        Output = Result<
                            TelegramCustomEmojiStickerReceipt,
                            TelegramCustomEmojiGatewayError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                let slot_number = request.sticker.slot_number;
                self.actions.lock().unwrap().push(Publish(request));
                if self.fail {
                    return Err(TelegramCustomEmojiGatewayError::new("publish failed"));
                }

                Ok(TelegramCustomEmojiStickerReceipt {
                    custom_emoji_id: format!("emoji-{slot_number}"),
                })
            })
        }

        fn replace_custom_emoji_sticker<'a>(
            &'a self,
            request: TelegramCustomEmojiStickerReplaceRequest,
        ) -> Pin<
            Box<
                dyn Future<
                        Output = Result<
                            TelegramCustomEmojiStickerReceipt,
                            TelegramCustomEmojiGatewayError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                let slot_number = request.sticker.slot_number;
                self.actions.lock().unwrap().push(Replace(request));
                if let Some(error) = self.replace_error.clone() {
                    return Err(error);
                }
                if self.fail {
                    return Err(TelegramCustomEmojiGatewayError::new("replace failed"));
                }

                Ok(TelegramCustomEmojiStickerReceipt {
                    custom_emoji_id: format!("emoji-replaced-{slot_number}"),
                })
            })
        }

        fn delete_sticker_set<'a>(
            &'a self,
            short_name: &'a str,
        ) -> Pin<
            Box<
                dyn Future<
                        Output = Result<
                            TelegramCustomEmojiDeleteOutcome,
                            TelegramCustomEmojiGatewayError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            let short_name = short_name.to_owned();
            Box::pin(async move {
                self.deletes.lock().unwrap().push(short_name);
                if self.fail {
                    return Err(TelegramCustomEmojiGatewayError::new("delete failed"));
                }
                if self.delete_already_gone {
                    return Ok(TelegramCustomEmojiDeleteOutcome::AlreadyGone);
                }
                Ok(TelegramCustomEmojiDeleteOutcome::Deleted)
            })
        }
    }

    fn publish_request(existing_custom_emoji_id: Option<&str>) -> CustomEmojiAssetPublishRequest {
        CustomEmojiAssetPublishRequest {
            request: CustomEmojiPublishRequest {
                remote_peer: StoredRemotePeer {
                    id: RemotePeerId(7),
                    key: RemotePeerKey::new(ImType::Qq, PeerType::User, "10001"),
                    profile_name: Some("Alice".to_owned()),
                    avatar_url: Some("https://example.com/avatar.png".to_owned()),
                    avatar_hash: Some("hash-new".to_owned()),
                },
                avatar_hash: "hash-new".to_owned(),
                slot_number: 9,
                set_id: 3,
                set_index: 0,
                set_name: "teleporter_ce_0_by_teleporter_bot".to_owned(),
                set_slot_index: 9,
                existing_custom_emoji_id: existing_custom_emoji_id.map(str::to_owned),
                own_slot_id: Some(1),
            },
            avatar: CustomEmojiAvatarAsset {
                bytes: vec![1, 2, 3, 4],
                width: 100,
                height: 100,
                mime_type: "image/png",
            },
        }
    }

    #[test]
    fn publisher_config_rejects_blank_sticker_emoji() {
        assert!(matches!(
            TelegramCustomEmojiAssetPublisher::new(FakeTelegramCustomEmojiGateway::default(), " "),
            Err(TelegramCustomEmojiAssetPublisherConfigError::BlankStickerEmoji)
        ));
    }

    #[tokio::test]
    async fn publisher_maps_new_slot_to_publish_gateway_call() {
        let gateway = FakeTelegramCustomEmojiGateway::default();
        let publisher = TelegramCustomEmojiAssetPublisher::new(gateway.clone(), "avatar").unwrap();

        let receipt = publisher
            .publish_custom_emoji_asset(publish_request(None))
            .await
            .unwrap();

        assert_eq!(receipt.custom_emoji_id, "emoji-9");
        let actions = gateway.actions();
        assert_eq!(actions.len(), 1);
        let Publish(request) = &actions[0] else {
            panic!("expected publish gateway action");
        };
        assert_eq!(request.sticker.remote_peer_id, RemotePeerId(7));
        assert_eq!(
            request.sticker.remote_peer_key,
            RemotePeerKey::new(ImType::Qq, PeerType::User, "10001")
        );
        assert_eq!(request.sticker.avatar_hash, "hash-new");
        assert_eq!(request.sticker.slot_number, 9);
        assert_eq!(request.sticker.set_index, 0);
        assert_eq!(
            request.sticker.set_name,
            "teleporter_ce_0_by_teleporter_bot"
        );
        assert_eq!(request.sticker.set_slot_index, 9);
        assert_eq!(request.sticker.sticker_emoji, "avatar");
        assert_eq!(request.sticker.asset.bytes, vec![1, 2, 3, 4]);
        assert_eq!(request.sticker.asset.width, 100);
        assert_eq!(request.sticker.asset.height, 100);
        assert_eq!(request.sticker.asset.mime_type, "image/png");
    }

    #[tokio::test]
    async fn publisher_maps_existing_slot_to_replace_gateway_call() {
        let gateway = FakeTelegramCustomEmojiGateway::default();
        let publisher = TelegramCustomEmojiAssetPublisher::new(gateway.clone(), "avatar").unwrap();

        let receipt = publisher
            .publish_custom_emoji_asset(publish_request(Some("old-emoji")))
            .await
            .unwrap();

        assert_eq!(receipt.custom_emoji_id, "emoji-replaced-9");
        let actions = gateway.actions();
        assert_eq!(actions.len(), 1);
        let Replace(request) = &actions[0] else {
            panic!("expected replace gateway action");
        };
        assert_eq!(request.old_custom_emoji_id, "old-emoji");
        assert_eq!(request.sticker.slot_number, 9);
        assert_eq!(request.sticker.asset.mime_type, "image/png");
    }

    /// An existing custom emoji id with no slot row id cannot be a runtime condition — the two are
    /// read off the same row — so it is refused as a wiring bug instead of silently degrading to a
    /// publish, which would append a second document for a peer that already owns one.
    #[tokio::test]
    async fn publisher_refuses_a_replace_that_arrives_without_the_slot_row_id() {
        let gateway = FakeTelegramCustomEmojiGateway::default();
        let publisher = TelegramCustomEmojiAssetPublisher::new(gateway.clone(), "avatar").unwrap();
        let mut request = publish_request(Some("old-emoji"));
        request.request.own_slot_id = None;

        let error = publisher
            .publish_custom_emoji_asset(request)
            .await
            .unwrap_err();

        assert!(
            error.message.contains("without the slot row id"),
            "{error:?}"
        );
        assert!(!error.layout_drift, "a wiring bug must not seal the set");
        assert!(
            !error.replace_blocked,
            "a wiring bug must not block the row"
        );
        assert!(
            gateway.actions().is_empty(),
            "nothing may reach Telegram: appending here would give the peer a second document",
        );
    }

    #[tokio::test]
    async fn publisher_maps_gateway_error_to_publish_error() {
        let gateway = FakeTelegramCustomEmojiGateway::failing();
        let publisher = TelegramCustomEmojiAssetPublisher::new(gateway, "avatar").unwrap();

        let error = publisher
            .publish_custom_emoji_asset(publish_request(None))
            .await
            .unwrap_err();

        assert_eq!(
            error.message,
            "Telegram custom emoji gateway error: publish failed"
        );
    }

    /// The gateway→service boundary must carry BOTH durable-state conclusions, not pick one.
    ///
    /// A replace against a set that no longer exists is simultaneously "seal the set" and "block the
    /// row". The mapping used to be an if/else-if chain over the flags, so the second conclusion was
    /// silently dropped: the set got sealed and the peer went on retrying a publish that could never
    /// succeed, paying for an avatar fetch, a resize and the account-wide publish gate every pass.
    #[tokio::test]
    async fn publisher_carries_seal_and_block_together_through_the_service_boundary() {
        let gateway = FakeTelegramCustomEmojiGateway {
            replace_error: Some(TelegramCustomEmojiGatewayError::set_missing_for_replace(
                "set teleporter_ce_0_by_bot does not exist remotely",
            )),
            ..FakeTelegramCustomEmojiGateway::default()
        };
        let publisher = TelegramCustomEmojiAssetPublisher::new(gateway, "avatar").unwrap();

        let error = publisher
            .publish_custom_emoji_asset(publish_request(Some("4242")))
            .await
            .unwrap_err();

        assert!(
            error.layout_drift,
            "the set must still be sealed: {error:?}"
        );
        assert!(
            error.replace_blocked,
            "and the row must also be blocked: {error:?}",
        );
        assert!(
            error.message.contains("does not exist remotely"),
            "{error:?}"
        );
    }

    /// A 420 keeps its mandated wait through the same boundary — the refresh pass's account-level
    /// circuit breaker reads `retry_after_secs`, and the old classification chain discarded it for
    /// anything it labelled drift or block first.
    #[tokio::test]
    async fn publisher_preserves_the_flood_wait_alongside_the_typed_flags() {
        let mut flood = TelegramCustomEmojiGatewayError::new("FLOOD_WAIT");
        flood.retry_after_secs = Some(120);
        let gateway = FakeTelegramCustomEmojiGateway {
            replace_error: Some(flood),
            ..FakeTelegramCustomEmojiGateway::default()
        };
        let publisher = TelegramCustomEmojiAssetPublisher::new(gateway, "avatar").unwrap();

        let error = publisher
            .publish_custom_emoji_asset(publish_request(Some("4242")))
            .await
            .unwrap_err();

        assert_eq!(error.retry_after_secs, Some(120));
        assert!(!error.layout_drift && !error.replace_blocked, "{error:?}");
    }

    /// A stored id that cannot even be parsed is durable state, not a transient hiccup: every future
    /// pass would fail identically after paying for the avatar fetch and resize. It must block the
    /// ROW (and only the row — the set is fine and must stay appendable for its other slots).
    ///
    /// Driven through the real decision, not a hand-built error: asserting on an error the test
    /// itself constructed would pass just as happily with the classification reverted to a plain
    /// retryable failure, which is exactly the treadmill this is meant to stop.
    #[test]
    fn an_unparseable_stored_id_blocks_the_row_rather_than_retrying_forever() {
        for stored in ["", "   ", "emoji-old", "12x", "1.5", "9223372036854775808"] {
            let blocked = super::replace_target_id(stored, "teleporter_ce_0_by_bot", 87)
                .expect_err("{stored:?} is not a document id");
            assert!(blocked.replace_blocked, "{stored:?}: {blocked:?}");
            assert!(
                !blocked.layout_drift,
                "one bad row must not seal 199 others ({stored:?}): {blocked:?}",
            );
            assert!(
                blocked.retry_after_secs.is_none(),
                "{stored:?}: {blocked:?}"
            );
            assert!(blocked.message.contains("slot index 87"), "{blocked:?}");
        }
    }

    /// The ordinary case: a numeric id resolves to the replace target rather than blocking the row.
    ///
    /// The trim is defensive only — every writer stores the canonical decimal form. Do NOT read this
    /// as "padded ids are supported": such a row would parse here and then be invisible to
    /// `custom_emoji_slot_claimants_of`, which matches the TEXT column by exact string equality to
    /// keep its index (see that query's invariant note). A sibling whose claim goes unseen is the
    /// overwrite this whole rule exists to prevent.
    #[test]
    fn a_numeric_stored_id_resolves_to_the_replace_target() {
        assert_eq!(
            super::replace_target_id("4242", "teleporter_ce_0_by_bot", 0),
            Ok(4242)
        );
        assert_eq!(
            super::replace_target_id(" 4242 ", "teleporter_ce_0_by_bot", 0),
            Ok(4242)
        );
    }

    #[tokio::test]
    async fn fake_gateway_records_and_reports_delete_outcomes() {
        let gateway = FakeTelegramCustomEmojiGateway::default();
        assert_eq!(
            gateway.delete_sticker_set("teleporter_ce_0_by_bot").await,
            Ok(TelegramCustomEmojiDeleteOutcome::Deleted)
        );
        assert_eq!(gateway.deletes(), vec!["teleporter_ce_0_by_bot"]);

        let already_gone = FakeTelegramCustomEmojiGateway {
            delete_already_gone: true,
            ..FakeTelegramCustomEmojiGateway::default()
        };
        assert_eq!(
            already_gone
                .delete_sticker_set("teleporter_ce_1_by_bot")
                .await,
            Ok(TelegramCustomEmojiDeleteOutcome::AlreadyGone)
        );

        let failing = FakeTelegramCustomEmojiGateway::failing();
        assert!(
            failing
                .delete_sticker_set("teleporter_ce_2_by_bot")
                .await
                .is_err()
        );
    }

    #[test]
    fn grammers_helper_builds_input_sticker_set_item_from_uploaded_document() {
        let document = tl_document(42);

        let item = input_sticker_set_item(&document, "avatar");

        let tl::enums::InputStickerSetItem::Item(item) = item;
        assert_eq!(item.emoji, "avatar");
        let tl::enums::InputDocument::Document(input_document) = item.document else {
            panic!("expected reusable input document");
        };
        assert_eq!(input_document.id, 42);
        assert_eq!(input_document.access_hash, 10042);
        assert_eq!(input_document.file_reference, vec![4, 2]);
    }

    #[test]
    fn grammers_helper_extracts_document_from_uploaded_media() {
        let document = tl_document(77);
        let media = tl::types::MessageMediaDocument {
            nopremium: false,
            spoiler: false,
            video: false,
            round: false,
            voice: false,
            document: Some(document.clone().into()),
            alt_documents: None,
            video_cover: None,
            video_timestamp: None,
            ttl_seconds: None,
        }
        .into();

        let extracted = document_from_uploaded_media(media).unwrap();

        assert_eq!(extracted.id, document.id);
        assert_eq!(
            input_document_from_document(&extracted),
            input_document_from_document(&document)
        );
    }

    #[test]
    fn grammers_helper_rejects_non_document_uploaded_media() {
        let error = document_from_uploaded_media(tl::enums::MessageMedia::Empty).unwrap_err();

        assert_eq!(
            error.message,
            "Telegram did not return a document for uploaded custom emoji asset"
        );
    }

    /// The ONE legal append: the set's length equals the slot's index, so the new document lands
    /// exactly at that index.
    #[test]
    fn append_is_legal_only_when_the_remote_length_equals_the_slot_index() {
        assert_eq!(plan_append_shape(Some(0), 0), AppendShape::Append);
        assert_eq!(plan_append_shape(Some(87), 87), AppendShape::Append);
        assert_eq!(plan_append_shape(Some(199), 199), AppendShape::Append);
    }

    /// A missing set may only be created by slot index 0. Creating it for any other index would put
    /// the document at physical 0 while the database claims a different index — the exact
    /// misalignment this gate exists to prevent.
    #[test]
    fn a_missing_set_may_only_be_created_by_slot_index_zero() {
        assert_eq!(plan_append_shape(None, 0), AppendShape::Create);
        assert_eq!(
            plan_append_shape(None, 1),
            AppendShape::Seal(SealReason::MissingSetForNonZeroSlot { expected: 1 })
        );
        assert_eq!(
            plan_append_shape(None, 199),
            AppendShape::Seal(SealReason::MissingSetForNonZeroSlot { expected: 199 })
        );
    }

    /// A set SHORTER than the slot index means stickers were deleted out of band. Truncating cannot
    /// lengthen a set, and appending would land the document at the wrong index — so refuse.
    #[test]
    fn a_remote_set_shorter_than_the_slot_index_seals_and_never_appends() {
        assert_eq!(
            plan_append_shape(Some(80), 87),
            AppendShape::Seal(SealReason::RemoteShorterThanSlot {
                remote_len: 80,
                expected: 87,
            })
        );
        assert_eq!(
            plan_append_shape(Some(0), 5),
            AppendShape::Seal(SealReason::RemoteShorterThanSlot {
                remote_len: 0,
                expected: 5,
            })
        );
    }

    /// A set LONGER than the slot index is the crash-orphan shape. It must be reported as
    /// truncatable rather than sealed outright — sealing every such set would give up the
    /// self-healing this design depends on — and it must never fall through to a blind append.
    #[test]
    fn a_remote_set_longer_than_the_slot_index_reports_a_truncatable_tail() {
        assert_eq!(
            plan_append_shape(Some(88), 87),
            AppendShape::NeedsTruncation { tail_len: 1 }
        );
        assert_eq!(
            plan_append_shape(Some(200), 87),
            AppendShape::NeedsTruncation { tail_len: 113 }
        );
    }

    /// `set_slot_index` is an `i64` with no `CHECK (>= 0)` behind it, and `as usize` would turn -1
    /// into a huge index that slices out of bounds. The range check must turn it into a seal — a
    /// refusal an operator can read — instead of an unwind that loses the refresh and says nothing
    /// about which set was involved.
    #[test]
    fn a_negative_slot_index_seals_instead_of_wrapping_or_panicking() {
        assert_eq!(
            plan_append_shape(Some(200), -1),
            AppendShape::Seal(SealReason::NegativeSlotIndex { set_slot_index: -1 })
        );
        assert_eq!(
            plan_append_shape(None, -1),
            AppendShape::Seal(SealReason::NegativeSlotIndex { set_slot_index: -1 })
        );
    }

    /// There is no `AtCapacity` branch by design: `set_slot_index` is always in `[0, capacity)`, so
    /// a full 200-document set can only ever be `NeedsTruncation` relative to a valid index — never
    /// a silent "append anyway".
    #[test]
    fn a_full_set_is_never_treated_as_appendable() {
        for slot_index in [0, 1, 100, 199] {
            assert_eq!(
                plan_append_shape(Some(200), slot_index),
                AppendShape::NeedsTruncation {
                    tail_len: 200 - slot_index as usize,
                },
            );
        }
    }

    fn snapshot(short_name: &str, ids: &[i64]) -> super::StickerSetSnapshot {
        super::StickerSetSnapshot {
            short_name: short_name.to_owned(),
            documents: ids.iter().map(|&id| tl_document(id)).collect(),
        }
    }

    /// The ordinary append: the prefix survived and exactly one document arrived, so the new id is
    /// the one at the append position.
    #[test]
    fn append_postcondition_reads_the_new_id_at_the_append_position() {
        let after = snapshot("set", &[11, 22, 33]);

        assert_eq!(
            verify_append_postcondition(&[11, 22], &after, "set"),
            Ok(33)
        );
        // Appending at the very last index of a set behaves the same way.
        let after = snapshot("set", &[11, 22, 33, 44]);
        assert_eq!(
            verify_append_postcondition(&[11, 22, 33], &after, "set"),
            Ok(44)
        );
    }

    /// A SAME-LENGTH id shuffle: the count is right but the prefix changed, so our slot's document
    /// is no longer where we put it. Reading back "the last document" would happily return a
    /// sibling's id here — the exact mechanism by which one wrong pointer used to propagate.
    #[test]
    fn append_postcondition_rejects_a_same_length_prefix_change() {
        let after = snapshot("set", &[11, 99, 33]);

        let error = verify_append_postcondition(&[11, 22], &after, "set").unwrap_err();
        assert!(error.contains("CHANGED the first 2 documents"), "{error}");
    }

    /// Telegram deduplicating our upload against an identical existing document leaves the count
    /// UNCHANGED. That is not an append, and treating it as one would bind our slot to a document
    /// another slot already owns.
    #[test]
    fn append_postcondition_rejects_an_unchanged_document_count() {
        let after = snapshot("set", &[11, 22]);

        let error = verify_append_postcondition(&[11, 22], &after, "set").unwrap_err();
        assert!(error.contains("left 2 documents, expected 3"), "{error}");
    }

    /// The read-back must prove it describes the set we aimed at, not merely a well-shaped set.
    #[test]
    fn append_postcondition_rejects_a_read_back_for_a_different_set() {
        let after = snapshot("some_other_set", &[11, 22, 33]);

        let error = verify_append_postcondition(&[11, 22], &after, "set").unwrap_err();
        assert!(error.contains("some_other_set"), "{error}");
    }

    #[test]
    fn removal_postcondition_requires_the_set_to_shrink_to_exactly_the_kept_prefix() {
        let before = [11, 22, 33];

        assert_eq!(
            verify_removal_postcondition(&before, 2, &snapshot("set", &[11, 22]), "set"),
            Ok(())
        );

        // Nothing was removed.
        let error =
            verify_removal_postcondition(&before, 2, &snapshot("set", &[11, 22, 33]), "set")
                .unwrap_err();
        assert!(error.contains("left 3 documents"), "{error}");

        // Something OTHER than the tail went away.
        let error = verify_removal_postcondition(&before, 2, &snapshot("set", &[11, 33]), "set")
            .unwrap_err();
        assert!(error.contains("left 2 documents"), "{error}");

        // Right shape, wrong set.
        let error =
            verify_removal_postcondition(&before, 2, &snapshot("elsewhere", &[11, 22]), "set")
                .unwrap_err();
        assert!(error.contains("elsewhere"), "{error}");
    }

    const OTHER_SLOT: i64 = 7;

    /// Nobody anywhere in the pool claims the document.
    fn unclaimed() -> CustomEmojiSlotClaimants {
        CustomEmojiSlotClaimants::default()
    }

    /// Only the row being refreshed claims the document.
    fn ours() -> CustomEmojiSlotClaimants {
        CustomEmojiSlotClaimants {
            self_claimed: true,
            other_claimant: None,
        }
    }

    /// Only a sibling row claims the document.
    fn theirs(slot_id: i64) -> CustomEmojiSlotClaimants {
        CustomEmojiSlotClaimants {
            self_claimed: false,
            other_claimant: Some(slot_id),
        }
    }

    /// Our row AND a sibling both claim the document — legal, because identical avatars dedup to one
    /// Telegram document.
    fn shared_with(slot_id: i64) -> CustomEmojiSlotClaimants {
        CustomEmojiSlotClaimants {
            self_claimed: true,
            other_claimant: Some(slot_id),
        }
    }

    /// ROW 3 of the position matrix, and the one that carries essentially all production traffic:
    /// the document at our index is ours and is the id we started from.
    ///
    /// If `old_id` were dropped from the decision this case would be indistinguishable from row 4
    /// and every already-badged peer would retry forever instead of updating its avatar.
    #[test]
    fn replace_proceeds_in_place_when_the_target_is_our_own_current_document() {
        assert_eq!(
            plan_replace(&[11, 22, 33], 1, 22, ours()),
            ReplacePlan::ReplaceAt {
                index: 1,
                target: 22
            },
        );
    }

    /// ROW 1: nobody claims the position, so claiming it is safe and heals a slot whose write was
    /// lost after the remote mutation succeeded.
    #[test]
    fn replace_claims_an_unclaimed_position() {
        assert_eq!(
            plan_replace(&[11, 22, 33], 1, 99, unclaimed()),
            ReplacePlan::ReplaceAt {
                index: 1,
                target: 22
            },
        );
    }

    /// ROW 2, INCLUDING THE PRODUCTION FAILURE SHAPE.
    ///
    /// Set 7's slot 87 held a document that physically lived at index 187 while index 87 held a
    /// sibling's. The old `unique_position` test found the stored id present exactly once and
    /// happily replaced it — the sibling's document. The position rule blocks instead, because the
    /// document AT OUR INDEX belongs to another row.
    #[test]
    fn replace_blocks_when_our_position_holds_another_slots_document() {
        let plan = plan_replace(&[11, 22, 33], 1, 99, theirs(OTHER_SLOT));

        let ReplacePlan::Block { reason } = plan else {
            panic!("expected a block, got {plan:?}");
        };
        assert!(reason.contains("belongs to slot row 7"), "{reason}");
        assert!(reason.contains("overwrite"), "{reason}");
    }

    /// ROW 2 again, in the shape an `Option<i64>` answer CANNOT express: our row and a sibling both
    /// claim the target.
    ///
    /// This is legal state — identical avatars render to byte-identical PNGs, Telegram dedups them
    /// into one document, and two slots then share its id. While the claim lookup answered with one
    /// unordered `LIMIT 1` row, whether this resolved to "mine, replace it" or "theirs, refuse" was
    /// down to SQLite's row order, so roughly half the time it would have overwritten the sibling's
    /// badge — the exact accident class this campaign exists to remove.
    ///
    /// `other_claimant` is therefore decisive on its own: a shared document is never ours to replace,
    /// no matter that we also hold it.
    #[test]
    fn replace_blocks_when_the_target_is_claimed_by_us_and_a_sibling_at_once() {
        let plan = plan_replace(&[11, 22, 33], 1, 22, shared_with(OTHER_SLOT));

        let ReplacePlan::Block { reason } = plan else {
            panic!("expected a block, got {plan:?}");
        };
        assert!(reason.contains("belongs to slot row 7"), "{reason}");
    }

    /// ROW 4: our own row already points somewhere else, so the `old_id` we are holding came from a
    /// read that a concurrent refresh of the SAME peer has since superseded.
    ///
    /// This must RETRY, never block: the slot is already in the state a refresh would produce, and
    /// blocking it would freeze a perfectly healthy peer's avatar over a lost race.
    #[test]
    fn replace_retries_when_our_own_row_already_moved_on() {
        let plan = plan_replace(&[11, 22, 33], 1, 99, ours());

        let ReplacePlan::Retry { reason } = plan else {
            panic!("expected a retry, got {plan:?}");
        };
        assert!(reason.contains("concurrent refresh"), "{reason}");
    }

    /// Out-of-range and negative indices produce a recorded block rather than an unwind. An index
    /// this far off is a durable database problem, and the operator needs it written to the row —
    /// a panic would abandon the refresh and leave nothing behind but a backtrace.
    #[test]
    fn replace_blocks_on_an_index_outside_the_set() {
        assert!(matches!(
            plan_replace(&[11, 22], 5, 11, unclaimed()),
            ReplacePlan::Block { .. }
        ));
        assert!(matches!(
            plan_replace(&[11, 22], -1, 11, unclaimed()),
            ReplacePlan::Block { .. }
        ));
    }

    /// A duplicated id (identical avatars deduped to one Telegram document) is covered by the same
    /// rule: whoever else claims the document at our index wins, and we block.
    #[test]
    fn replace_blocks_on_a_shared_document_claimed_elsewhere() {
        assert!(matches!(
            plan_replace(&[22, 22, 33], 0, 22, theirs(OTHER_SLOT)),
            ReplacePlan::Block { .. }
        ));
    }

    #[test]
    fn replace_postcondition_requires_exactly_one_index_to_move() {
        let before = [11, 22, 33];

        assert_eq!(
            verify_replace_postcondition(&before, 1, &snapshot("set", &[11, 44, 33]), "set"),
            Ok(44)
        );

        // A sibling moved too.
        let error =
            verify_replace_postcondition(&before, 1, &snapshot("set", &[11, 44, 55]), "set")
                .unwrap_err();
        assert!(error.contains("also changed index 2"), "{error}");

        // The set grew or shrank — `replaceSticker` must never change the count.
        let error =
            verify_replace_postcondition(&before, 1, &snapshot("set", &[11, 44, 33, 55]), "set")
                .unwrap_err();
        assert!(error.contains("changed the document count"), "{error}");

        // Right shape, wrong set — `replaceSticker` has no stickerset parameter, so this is the
        // only proof we touched the intended one.
        let error =
            verify_replace_postcondition(&before, 1, &snapshot("elsewhere", &[11, 44, 33]), "set")
                .unwrap_err();
        assert!(error.contains("elsewhere"), "{error}");
    }

    fn seal_reason(plan: &TruncationPlan) -> &str {
        match plan {
            TruncationPlan::Seal { reason } => reason,
            TruncationPlan::Truncate { tail } => {
                panic!("expected a seal, got a truncation of {tail:?}")
            }
        }
    }

    /// The happy path: the prefix matches the database exactly and nothing claims the tail, so the
    /// trailing documents are provable crash debris.
    #[test]
    fn truncation_reclaims_an_unclaimed_tail_whose_prefix_matches_the_database() {
        let plan = plan_truncation(&[11, 22, 33], 2, &[11, 22], &[unclaimed()]);

        assert_eq!(plan, TruncationPlan::Truncate { tail: vec![33] });
    }

    /// GUARD 1. Without it a SHIFTED set looks truncatable while every surviving slot points one
    /// place to the left — removing the tail would then silently keep the misalignment.
    #[test]
    fn truncation_seals_when_the_remote_prefix_disagrees_with_the_database() {
        // Same length, different contents: the cheap COUNT/MAX style check would pass this.
        let plan = plan_truncation(&[11, 99, 33], 2, &[11, 22], &[unclaimed()]);
        assert!(seal_reason(&plan).contains("does not match"), "{plan:?}");

        // A hole in the database prefix shortens it, which must also fail.
        let plan = plan_truncation(&[11, 22, 33], 2, &[11], &[unclaimed()]);
        assert!(seal_reason(&plan).contains("does not match"), "{plan:?}");
    }

    /// GUARD 2. A claimed trailing document is a LIVE badge that merely sits in the wrong place —
    /// deleting it would destroy a working avatar.
    #[test]
    fn truncation_seals_when_any_trailing_document_is_still_claimed() {
        let plan = plan_truncation(&[11, 22, 33], 2, &[11, 22], &[theirs(7)]);

        assert!(
            seal_reason(&plan).contains("claimed by slot row 7"),
            "{plan:?}"
        );
    }

    /// GUARD 3. `removeStickerFromSet` takes an `InputDocument` with no occurrence selector, so a
    /// tail id that also appears in the prefix could have the WRONG copy deleted.
    #[test]
    fn truncation_seals_when_a_tail_id_also_appears_in_the_prefix() {
        let plan = plan_truncation(&[11, 22, 11], 2, &[11, 22], &[unclaimed()]);

        assert!(
            seal_reason(&plan).contains("also appears within the first"),
            "{plan:?}",
        );
    }

    /// GUARD 4. A crash loses at most the one document it was appending; a long tail is something
    /// else entirely and deserves a human, not five hundred removal RPCs.
    #[test]
    fn truncation_seals_a_tail_longer_than_the_reclaim_limit() {
        // Slot index 1, so guard 0 (never empty the set) is not what is under test here.
        let remote: Vec<i64> = (0..=(MAX_TRUNCATABLE_TAIL as i64 + 1)).collect();
        let claimants = vec![unclaimed(); remote.len() - 1];

        let plan = plan_truncation(&remote, 1, &[0], &claimants);
        assert!(seal_reason(&plan).contains("not crash debris"), "{plan:?}");

        // Exactly at the limit is still reclaimable.
        let at_limit: Vec<i64> = (0..=MAX_TRUNCATABLE_TAIL as i64).collect();
        assert_eq!(
            plan_truncation(&at_limit, 1, &[0], &[unclaimed(); MAX_TRUNCATABLE_TAIL]),
            TruncationPlan::Truncate {
                tail: at_limit[1..].to_vec()
            },
        );
    }

    /// GUARD 5. Truncating cannot LENGTHEN a set, so a remote shorter than the slot index is not a
    /// reclaim case at all — and the slicing must not panic on it either.
    #[test]
    fn truncation_seals_when_the_remote_set_is_shorter_than_the_slot_index() {
        let plan = plan_truncation(&[11], 5, &[11], &[]);

        assert!(
            seal_reason(&plan).contains("fewer than slot index"),
            "{plan:?}"
        );
    }

    /// GUARD 0. `k == 0` with a non-empty set means the tail IS the whole set, and removing a set's
    /// last document makes Telegram drop the set. Whether the short name can then be recreated has
    /// never been verified here, so the design refuses instead: `k == 0` seals.
    ///
    /// It is refused in the decision, NOT turned into `deleteStickerSet` — that call re-acquires the
    /// non-reentrant publish lock this code already holds and would jam the publish path for good.
    ///
    /// Sealing costs one set's remaining capacity and `/emoji unseal` undoes it; emptying the set
    /// costs documents that cannot come back.
    #[test]
    fn truncation_never_empties_a_set_however_small_it_is() {
        // Even a single-document set — the case where "just remove it" looks harmless.
        let plan = plan_truncation(&[11], 0, &[], &[unclaimed()]);
        assert!(
            seal_reason(&plan).contains("last document"),
            "a one-document set must still seal: {plan:?}",
        );

        // A full set is refused at index 0 for the same reason...
        let full: Vec<i64> = (0..200).collect();
        let plan = plan_truncation(&full, 0, &[], &vec![unclaimed(); full.len()]);
        assert!(seal_reason(&plan).contains("last document"), "{plan:?}");
        // ...and everywhere else guard 4 stops it long before "delete the set" could look like the
        // right answer, so no index ever reaches a whole-set removal.
        let plan = plan_truncation(&full, 1, &[0], &[unclaimed(); MAX_TRUNCATABLE_TAIL]);
        assert!(seal_reason(&plan).contains("not crash debris"), "{plan:?}");
    }

    /// The seam between the two halves of the self-heal: after a truncation the append
    /// post-condition MUST be judged against the RETAINED prefix, not the pre-truncation snapshot.
    ///
    /// `add_or_create_locked` shortens its `before_ids` for exactly this reason. Judging against the
    /// original snapshot fails `after.len() == before.len() + 1` on every successful reclaim — and by
    /// then the tail is irreversibly deleted and the new document has already landed, so the refusal
    /// seals the set it just repaired and leaves a brand-new orphan behind. That is strictly worse
    /// than never having truncated, which is why this arithmetic is pinned rather than left implicit.
    #[test]
    fn the_append_postcondition_is_judged_against_the_prefix_left_by_a_truncation() {
        // Slot index 2, remote holds one unclaimed orphan past it.
        let remote = [11, 22, 33];
        let TruncationPlan::Truncate { tail } =
            plan_truncation(&remote, 2, &[11, 22], &[unclaimed()])
        else {
            panic!("this shape is reclaimable");
        };

        // What the gateway keeps after `truncate_tail` returns.
        let mut retained = remote.to_vec();
        retained.truncate(retained.len() - tail.len());
        assert_eq!(retained, vec![11, 22]);

        // The append then lands at index 2, exactly where the slot claims to be.
        let after = snapshot("set", &[11, 22, 44]);
        assert_eq!(
            verify_append_postcondition(&retained, &after, "set"),
            Ok(44)
        );

        // Judging the very same successful append against the pre-truncation snapshot rejects it.
        let error = verify_append_postcondition(&remote, &after, "set").unwrap_err();
        assert!(error.contains("left 3 documents, expected 4"), "{error}");
    }

    #[test]
    fn truncation_seals_on_a_negative_slot_index() {
        let plan = plan_truncation(&[11, 22], -1, &[], &[]);

        assert!(
            seal_reason(&plan).contains("negative slot index"),
            "{plan:?}"
        );
    }

    /// A short claim vector means the caller could not look every trailing document up; treating a
    /// missing answer as "unclaimed" would delete on the strength of a lookup that never happened.
    #[test]
    fn truncation_seals_when_the_claim_lookup_is_incomplete() {
        let plan = plan_truncation(&[11, 22, 33], 1, &[11], &[unclaimed()]);

        assert!(
            seal_reason(&plan).contains("claim lookup covered"),
            "{plan:?}"
        );
    }

    #[test]
    fn set_owner_peer_id_accepts_users_and_rejects_non_users() {
        // A normal positive admin/user dialog id maps to a peer id.
        assert!(super::set_owner_peer_id(123_456_789).is_ok());
        // 0 is outside every Bot-API dialog id range, so it is rejected rather than silently
        // producing an ambient ref with no real authority.
        let zero = super::set_owner_peer_id(0).unwrap_err();
        assert!(zero.message.contains("invalid custom emoji set owner id 0"));
        // A group dialog id (negative) parses as a Bot-API dialog id but is NOT a user; it must be
        // rejected instead of silently becoming InputUser::Empty at createStickerSet time.
        let group = super::set_owner_peer_id(-100_123).unwrap_err();
        assert!(group.message.contains("must be a Telegram user id"));
        // A channel dialog id (the -100... supergroup/channel form) is likewise rejected.
        let channel = super::set_owner_peer_id(-1_001_000_000_001).unwrap_err();
        assert!(channel.message.contains("must be a Telegram user id"));
    }

    #[test]
    fn telegram_gateway_error_preserves_flood_retry_after() {
        // The refresh pass's account-level circuit breaker keys on retry_after_secs, so a 420 must
        // carry its mandated wait through the gateway error; every other error stays None.
        let flood = grammers_client::InvocationError::Rpc(grammers_client::sender::RpcError {
            code: 420,
            name: "FLOOD_WAIT".to_owned(),
            value: Some(120),
            caused_by: None,
        });
        assert_eq!(telegram_gateway_error(flood).retry_after_secs, Some(120));

        let bad_request =
            grammers_client::InvocationError::Rpc(grammers_client::sender::RpcError {
                code: 400,
                name: "PEER_ID_INVALID".to_owned(),
                value: None,
                caused_by: None,
            });
        assert_eq!(telegram_gateway_error(bad_request).retry_after_secs, None);
    }

    /// A stand-in for the `removeStickerFromSet` + read-back round trip.
    ///
    /// Records the id of every removal it is asked to make and answers with the set as it would then
    /// look. `fail_on` makes the Nth call (1-based) return the given error instead, which is how the
    /// abort tests prove the sequence STOPS rather than carrying on to the next document.
    #[derive(Clone)]
    struct FakeRemover {
        removed: Arc<Mutex<Vec<i64>>>,
        remaining: Arc<Mutex<Vec<i64>>>,
        fail_on: Option<usize>,
        /// Read-back to answer with instead of the truthful one, used to drive a post-condition
        /// mismatch.
        lie_with: Option<Vec<i64>>,
    }

    impl FakeRemover {
        fn new(ids: &[i64]) -> Self {
            Self {
                removed: Arc::new(Mutex::new(Vec::new())),
                remaining: Arc::new(Mutex::new(ids.to_vec())),
                fail_on: None,
                lie_with: None,
            }
        }

        fn removed(&self) -> Vec<i64> {
            self.removed.lock().unwrap().clone()
        }

        fn remover(
            &self,
        ) -> impl FnMut(
            tl::types::Document,
        ) -> std::pin::Pin<
            Box<
                dyn Future<
                        Output = Result<super::StickerSetSnapshot, TelegramCustomEmojiGatewayError>,
                    > + Send,
            >,
        > + use<> {
            let this = self.clone();
            move |document: tl::types::Document| {
                let this = this.clone();
                Box::pin(async move {
                    let call = {
                        let mut removed = this.removed.lock().unwrap();
                        removed.push(document.id);
                        removed.len()
                    };
                    if this.fail_on == Some(call) {
                        return Err(TelegramCustomEmojiGatewayError::new(
                            "STICKERSET_INVALID while removing",
                        ));
                    }
                    let ids = {
                        let mut remaining = this.remaining.lock().unwrap();
                        remaining.retain(|id| *id != document.id);
                        this.lie_with.clone().unwrap_or_else(|| remaining.clone())
                    };
                    Ok(snapshot("set", &ids))
                })
            }
        }
    }

    /// The removals go LAST FIRST. Every intermediate state is then a prefix of the original, which
    /// is what makes a mid-sequence abort survivable; front-first would punch a hole that no slot
    /// index could ever line up with again.
    #[tokio::test]
    async fn truncation_removes_the_tail_from_the_end_backwards() {
        let before = snapshot("set", &[11, 22, 33, 44]);
        let remover = FakeRemover::new(&[11, 22, 33, 44]);

        remove_tail_last_first("set", &before, &[33, 44], remover.remover())
            .await
            .unwrap();

        assert_eq!(remover.removed(), vec![44, 33]);
    }

    /// A failed removal RPC stops the sequence where it stands. Carrying on would mean issuing the
    /// next removal against a set whose actual shape we no longer know.
    #[tokio::test]
    async fn truncation_stops_at_the_first_failed_removal() {
        let before = snapshot("set", &[11, 22, 33, 44]);
        let remover = FakeRemover {
            fail_on: Some(1),
            ..FakeRemover::new(&[11, 22, 33, 44])
        };

        let error = remove_tail_last_first("set", &before, &[33, 44], remover.remover())
            .await
            .unwrap_err();

        assert!(error.message.contains("STICKERSET_INVALID"), "{error:?}");
        // A transport failure says nothing about the layout, so it must stay retryable.
        assert!(!error.layout_drift, "{error:?}");
        assert_eq!(
            remover.removed(),
            vec![44],
            "the second removal must never be issued",
        );
    }

    /// A read-back that does not match the expected shrink aborts on the spot and reports drift. The
    /// set is no longer one we understand, so the next removal would be a guess at which document to
    /// destroy.
    #[tokio::test]
    async fn truncation_stops_at_the_first_postcondition_mismatch() {
        let before = snapshot("set", &[11, 22, 33, 44]);
        let remover = FakeRemover {
            // The server claims the set lost a different document than the one we asked about.
            lie_with: Some(vec![11, 33, 44]),
            ..FakeRemover::new(&[11, 22, 33, 44])
        };

        let error = remove_tail_last_first("set", &before, &[33, 44], remover.remover())
            .await
            .unwrap_err();

        assert!(error.layout_drift, "{error:?}");
        assert!(
            error.message.contains("reclaiming document 44"),
            "{error:?}"
        );
        assert_eq!(
            remover.removed(),
            vec![44],
            "a mismatch must stop the sequence, not move on to the next document",
        );
    }

    /// The per-step re-check: if the snapshot does not actually hold the id we were told to remove at
    /// that position, refuse rather than delete whatever IS there. This is the last guard between an
    /// indexing slip and a destroyed live badge.
    #[tokio::test]
    async fn truncation_refuses_when_the_snapshot_does_not_hold_the_expected_document() {
        let before = snapshot("set", &[11, 22, 33, 44]);
        let remover = FakeRemover::new(&[11, 22, 33, 44]);

        let error = remove_tail_last_first("set", &before, &[33, 99], remover.remover())
            .await
            .unwrap_err();

        assert!(error.layout_drift, "{error:?}");
        assert!(error.message.contains("expected document 99"), "{error:?}");
        assert!(
            remover.removed().is_empty(),
            "nothing may be removed once the snapshot disagrees",
        );
    }

    fn tl_document(id: i64) -> tl::types::Document {
        tl::types::Document {
            id,
            access_hash: 10000 + id,
            file_reference: vec![4, 2],
            date: 0,
            mime_type: "image/png".to_owned(),
            size: 4,
            thumbs: None,
            video_thumbs: None,
            dc_id: 2,
            attributes: Vec::new(),
        }
    }
}
