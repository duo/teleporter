use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use crate::adapters::telegram::TelegramRenameSubmitInput;
use crate::app::control::{
    PendingRenameCache, RenamePending, RuleToggleEffect, TelegramControlButton,
    TelegramControlCallback, TelegramControlResponse, TelegramControlResponseMode,
    TelegramControlServiceRequest, TelegramControlTarget,
};
use crate::app::rule_policy::{
    SenderRuleSnapshot, empty_sender_rule_snapshot, rebuild_sender_rule_snapshot,
};
use crate::domain::{Endpoint, ImType, PeerType, RemotePeerKey};
use crate::render::telegram::{TELEGRAM_TEXT_LIMIT_UTF16, truncate_utf16, utf16_len};
use crate::services::{
    CustomEmojiPurgeError, CustomEmojiPurger, CustomEmojiSetReconciliation,
    CustomEmojiSetVerification, CustomEmojiSetVerifier, CustomEmojiUnsealOutcome,
    CustomEmojiVerifyError, EndpointProfileRefreshReport, EndpointProfileRefreshRunner,
    EndpointRefreshTarget, UnavailableCustomEmojiPurger, UnavailableCustomEmojiSetVerifier,
    UnavailableEndpointProfileRefreshRunner,
};
use crate::store::{
    SqliteStore, StoreError, StoredRemoteChatLinkRow, StoredRemotePeerRow, StoredSenderRule,
};

const DEFAULT_PAGE_SIZE: u64 = 10;

/// Max length (in chars) for a `/rule` rename. Telegram display names are short; this bounds the
/// stored override and the spoiler-rendered original.
const RENAME_MAX_CHARS: usize = 128;

/// Per-reason cap, in UTF-16 code units, for the seal reasons shown in the `/emoji` panel.
///
/// A seal reason is machine-composed from a layout diagnosis and has no length bound at the source.
/// Enough to identify the problem, small enough that one pathological set cannot crowd out the
/// other twenty entries in a panel that exists to show the operator ALL of them.
const MAX_PANEL_REASON_UTF16: usize = 200;

/// Room held back from the `/emoji` panel budget for the "…and N more, not shown" footer, so the
/// line that reports the elision is never itself the thing that overflows the message.
const PANEL_ELISION_RESERVE_UTF16: usize = 96;

/// Per-id cap, in UTF-16 code units, for the RAW stored ids `/emoji verify` echoes back.
///
/// A canonical id is 19 digits; this is generous enough to show a mangled one in full while keeping
/// a row of garbage TEXT from spending the whole message.
const MAX_VERIFY_ID_UTF16: usize = 64;

/// Cap, in UTF-16 code units, for a `set_name` echoed back to the operator — by every `/emoji
/// verify` arm and by the two `/emoji unseal` arms that name the set they acted on.
///
/// `custom_emoji_set.set_name` is SQLite TEXT with no length constraint, and `escape_html` then
/// AMPLIFIES it (up to sixfold for `"` → `&quot;`). Unbounded, one pathological row pushes the reply
/// past Telegram's 4096-unit cap and the operator is answered with silence — for `unseal` that means
/// silence about a command that DID take effect. Our own names are ~24 units, so this only ever
/// bites the pathological case.
const MAX_ECHOED_SET_NAME_UTF16: usize = 64;

/// How many non-canonically stored ids the verify SUMMARY names before falling back to a count.
///
/// The notice belongs to the summary, not to the four detail lists, so it has to stay small: five
/// entries capped at [`MAX_VERIFY_ID_UTF16`] each cannot spend more than a fraction of the message
/// even when every id is HTML that escapes fourfold.
const MAX_VERIFY_NON_CANONICAL_SHOWN: usize = 5;

#[derive(Clone)]
pub struct TelegramControlService {
    store: SqliteStore,
    page_size: u64,
    endpoint_refresh: Arc<dyn EndpointProfileRefreshRunner>,
    custom_emoji_purger: Arc<dyn CustomEmojiPurger>,
    /// Read-only per-set reconciliation for `/emoji verify`. Separate from the purger on purpose:
    /// that trait's vocabulary is "enumerate and DESTROY", and keeping the diagnostic on its own
    /// seam is what makes "verify cannot mutate" provable from the type rather than by audit.
    custom_emoji_verifier: Arc<dyn CustomEmojiSetVerifier>,
    /// The swappable in-memory sender-rule snapshot read by the message hot path. `/rule` mutations
    /// rebuild it from the store after each change so the running pipeline picks them up without a
    /// restart. Defaults to an empty standalone snapshot (so a service built without
    /// [`Self::with_rule_snapshot`] still works in isolation/tests).
    rule_snapshot: SenderRuleSnapshot,
    /// Shared with the grammers ingress: the panel's Rename button records a pending rename here
    /// ([`PendingRenameCache::put`]) and Close drops it ([`PendingRenameCache::evict`]); ingress
    /// consumes it to capture the next plain-text message as the new name. Defaults to an empty
    /// standalone cache (a service without [`Self::with_pending_rename_cache`] simply never captures).
    pending_rename: PendingRenameCache,
}

impl TelegramControlService {
    pub fn new(store: SqliteStore) -> Self {
        Self {
            store,
            page_size: DEFAULT_PAGE_SIZE,
            endpoint_refresh: Arc::new(UnavailableEndpointProfileRefreshRunner),
            custom_emoji_purger: Arc::new(UnavailableCustomEmojiPurger),
            custom_emoji_verifier: Arc::new(UnavailableCustomEmojiSetVerifier),
            rule_snapshot: empty_sender_rule_snapshot(),
            pending_rename: PendingRenameCache::default(),
        }
    }

    pub fn with_page_size(mut self, page_size: u64) -> Self {
        self.page_size = page_size;
        self
    }

    /// Wire the live sender-rule snapshot shared with the message pipeline, so `/rule` mutations are
    /// installed atomically and read by in-flight messages without a restart.
    pub fn with_rule_snapshot(mut self, rule_snapshot: SenderRuleSnapshot) -> Self {
        self.rule_snapshot = rule_snapshot;
        self
    }

    /// Wire the pending-rename cache shared with the grammers ingress, so the panel's Rename button
    /// arms a capture that the ingress consumes (and Close cancels).
    pub fn with_pending_rename_cache(mut self, pending_rename: PendingRenameCache) -> Self {
        self.pending_rename = pending_rename;
        self
    }

    pub fn with_endpoint_refresh_runner(
        mut self,
        endpoint_refresh: Arc<dyn EndpointProfileRefreshRunner>,
    ) -> Self {
        self.endpoint_refresh = endpoint_refresh;
        self
    }

    pub fn with_custom_emoji_purger(
        mut self,
        custom_emoji_purger: Arc<dyn CustomEmojiPurger>,
    ) -> Self {
        self.custom_emoji_purger = custom_emoji_purger;
        self
    }

    pub fn with_custom_emoji_verifier(
        mut self,
        custom_emoji_verifier: Arc<dyn CustomEmojiSetVerifier>,
    ) -> Self {
        self.custom_emoji_verifier = custom_emoji_verifier;
        self
    }

    pub async fn execute(
        &self,
        request: TelegramControlServiceRequest,
    ) -> Result<TelegramControlResponse, TelegramControlServiceError> {
        match request {
            TelegramControlServiceRequest::ShowStatus { target } => self.status(target).await,
            TelegramControlServiceRequest::ShowArchiveList { target } => {
                self.archive_list(target).await
            }
            TelegramControlServiceRequest::ShowLinkList {
                target,
                keyword,
                page,
            } => self.link_list(target, keyword, page).await,
            TelegramControlServiceRequest::ShowRefreshEndpointList { target } => {
                self.refresh_endpoint_list(target).await
            }
            TelegramControlServiceRequest::ShowEmojiSets { target } => {
                self.emoji_sets(target).await
            }
            TelegramControlServiceRequest::UnsealEmojiSet { target, set_index } => {
                self.unseal_emoji_set(target, set_index).await
            }
            TelegramControlServiceRequest::VerifyEmojiSet { target, set_index } => {
                self.verify_emoji_set(target, set_index).await
            }
            TelegramControlServiceRequest::ShowRuleList {
                target,
                keyword,
                page,
            } => self.rule_list(target, keyword, page, None).await,
            TelegramControlServiceRequest::OpenRuleForReply {
                target,
                reply_to_message_id,
            } => {
                match self
                    .resolve_sender_from_reply(target.chat_id, reply_to_message_id)
                    .await?
                {
                    // Reached from a reply, not the roster: no list to go `< Back` to.
                    Some((im_type, remote_id)) => {
                        self.rule_panel(target, im_type, remote_id, 0, None, false)
                            .await
                    }
                    // No bridged sender behind that message (no mapping, or a legacy group reply with
                    // no recorded sender): fall back to the searchable roster, prefixed with why so
                    // the admin isn't dropped onto an unexplained list — never a dead end (§4.1/§4.5).
                    None => {
                        self.rule_list(
                            target,
                            None,
                            0,
                            Some("Couldn't resolve that message's sender — search the roster:"),
                        )
                        .await
                    }
                }
            }
            TelegramControlServiceRequest::RefreshEndpoint { target, endpoint } => {
                self.refresh_endpoint(target, endpoint).await
            }
        }
    }

    pub async fn execute_callback(
        &self,
        target: TelegramControlTarget,
        callback: TelegramControlCallback,
    ) -> Result<TelegramControlResponse, TelegramControlServiceError> {
        let response = match callback {
            TelegramControlCallback::ArchiveCreate { endpoint } => {
                let endpoint = endpoint
                    .parse::<Endpoint>()
                    .map_err(|_| TelegramControlServiceError::InvalidEndpoint(endpoint))?;
                self.store
                    .upsert_endpoint_archive(&endpoint, target.chat_id)
                    .await?;
                self.archive_list(target).await
            }
            TelegramControlCallback::ArchiveDelete { archive_id } => {
                self.store
                    .delete_archive_topics_by_archive(archive_id)
                    .await?;
                self.store.delete_endpoint_archive(archive_id).await?;
                self.archive_list(target).await
            }
            TelegramControlCallback::LinkCreate {
                remote_chat_id,
                page,
                keyword,
            } => {
                self.store
                    .upsert_direct_link(target.packed_type, target.chat_id, remote_chat_id)
                    .await?;
                self.link_list(target, keyword, page).await
            }
            TelegramControlCallback::LinkDelete {
                link_id,
                page,
                keyword,
            } => {
                self.store.delete_direct_link(link_id).await?;
                self.link_list(target, keyword, page).await
            }
            TelegramControlCallback::LinkPage { page, keyword } => {
                self.link_list(target, keyword, page).await
            }
            TelegramControlCallback::RefreshEndpoint { endpoint } => {
                self.refresh_endpoint(target, endpoint).await
            }
            TelegramControlCallback::EmojiPurgeAll => {
                // Destructive cleanup: purge every set, then re-render the (now usually empty) list
                // so the operator sees what remains (any leftover = a set whose Telegram delete
                // failed and was kept for retry).
                self.custom_emoji_purger.purge_all().await?;
                self.emoji_sets(target).await
            }
            TelegramControlCallback::EmojiDeleteSet { set_id } => {
                self.custom_emoji_purger.delete_set(set_id).await?;
                self.emoji_sets(target).await
            }
            TelegramControlCallback::RulePage { page, keyword } => {
                self.rule_list(target, keyword, page, None).await
            }
            TelegramControlCallback::RuleOpen {
                im_type,
                remote_id,
                page,
                keyword,
            } => {
                // RuleOpen is only ever built by the roster list, so the panel can return to it.
                self.rule_panel(target, im_type, remote_id, page, keyword, true)
                    .await
            }
            TelegramControlCallback::RuleToggle {
                effect,
                im_type,
                remote_id,
                page,
                keyword,
                from_list,
            } => {
                self.rule_toggle(im_type, &remote_id, effect).await?;
                self.rule_panel(target, im_type, remote_id, page, keyword, from_list)
                    .await
            }
            TelegramControlCallback::RuleRenamePrompt {
                im_type,
                remote_id,
                page,
                keyword,
                from_list,
            } => {
                let label = self.sender_label(im_type, &remote_id).await?;
                let current = self
                    .store
                    .remote_sender_rule(im_type, &remote_id)
                    .await?
                    .and_then(|rule| rule.rename_name);
                // Arm the capture for THIS admin chat and stash the panel's render context, so the
                // captured name can be applied and the panel edited back in place. The capture is
                // consumed at ingress (never relays). Keyed by chat (a callback carries no topic, so
                // arm and capture can't be topic-matched — see [`PendingRenameCache`]). The panel
                // message itself is edited into a focused input prompt below. Arm only AFTER the
                // fallible reads above: a failed prompt must not leave an invisible armed capture
                // behind (the next unrelated admin message would be eaten as the name).
                self.pending_rename.put(
                    target.chat_id,
                    RenamePending {
                        im_type,
                        remote_id: remote_id.clone(),
                        panel_message_id: target.message_id,
                        page,
                        keyword: keyword.clone(),
                        from_list,
                    },
                );
                let current_line = match &current {
                    Some(name) => format!("Current: \"{}\"\n", escape_html(name)),
                    None => String::new(),
                };
                Ok(TelegramControlResponse::html(
                    target,
                    TelegramControlResponseMode::Reply,
                    format!(
                        "✏️ Renaming {}\n{}Send the new display name (max {RENAME_MAX_CHARS} chars), \
                         or tap Cancel / send /cancel to abort.",
                        escape_html(&label),
                        current_line,
                    ),
                )
                .with_buttons(vec![vec![TelegramControlButton {
                    text: "Cancel".to_owned(),
                    callback: TelegramControlCallback::RuleRenameCancel {
                        im_type,
                        remote_id,
                        page,
                        keyword,
                        from_list,
                    },
                }]]))
            }
            TelegramControlCallback::RuleRenameCancel {
                im_type,
                remote_id,
                page,
                keyword,
                from_list,
            } => {
                // Abort the in-place prompt: drop the capture and re-render the panel. Self-contained,
                // so it restores the panel even after a `/cancel` already dropped the pending.
                self.pending_rename.evict(target.chat_id);
                self.rule_panel(target, im_type, remote_id, page, keyword, from_list)
                    .await
            }
            TelegramControlCallback::RuleClearName {
                im_type,
                remote_id,
                page,
                keyword,
                from_list,
            } => {
                self.rule_clear_name(im_type, &remote_id).await?;
                self.rule_panel(target, im_type, remote_id, page, keyword, from_list)
                    .await
            }
            TelegramControlCallback::RuleClearAll {
                im_type,
                remote_id,
                page,
                keyword,
                from_list,
            } => {
                self.store
                    .clear_remote_sender_rule(im_type, &remote_id)
                    .await?;
                rebuild_sender_rule_snapshot(&self.rule_snapshot, &self.store).await?;
                self.rule_panel(target, im_type, remote_id, page, keyword, from_list)
                    .await
            }
            TelegramControlCallback::RuleClose => {
                // Closing the panel also drops any rename armed from it.
                self.pending_rename.evict(target.chat_id);
                Ok(TelegramControlResponse::html(
                    target,
                    TelegramControlResponseMode::Edit,
                    "<del>Closed</del>",
                ))
            }
            TelegramControlCallback::Cancel => Ok(TelegramControlResponse::html(
                target,
                TelegramControlResponseMode::Edit,
                "<del>Cancelled by the user</del>",
            )),
        }?;
        // A button press is attached to the menu message, so every callback edits that message in
        // place instead of spawning a new one (matching the legacy bridge) — including the rename
        // prompt, which edits the panel into a focused input box and back. Commands stay `Reply`.
        Ok(response.with_mode(TelegramControlResponseMode::Edit))
    }

    async fn archive_list(
        &self,
        target: TelegramControlTarget,
    ) -> Result<TelegramControlResponse, TelegramControlServiceError> {
        let entries = self
            .archive_endpoint_entries_with_targets(self.endpoint_refresh.list_targets().await)
            .await?;
        if entries.is_empty() {
            return Ok(TelegramControlResponse::html(
                target,
                TelegramControlResponseMode::Reply,
                "Archive:\nThere are no endpoints available",
            ));
        }

        let current = entries
            .iter()
            .find(|status| status.tg_chat_id == Some(target.chat_id));
        let html = match current {
            Some(status) => format!(
                "Archive: {}",
                escape_html(status.label.as_deref().unwrap_or(&status.endpoint))
            ),
            None => "Archive:".to_owned(),
        };
        let buttons = entries
            .into_iter()
            .map(|status| {
                let label = status.label.unwrap_or_else(|| status.endpoint.clone());
                let (text, callback) = match status.archive_id {
                    Some(archive_id) => (
                        format!("[archive] {label}"),
                        TelegramControlCallback::ArchiveDelete { archive_id },
                    ),
                    None => (
                        format!("[off] {label}"),
                        TelegramControlCallback::ArchiveCreate {
                            endpoint: status.endpoint,
                        },
                    ),
                };
                vec![TelegramControlButton { text, callback }]
            })
            .chain(std::iter::once(vec![TelegramControlButton {
                text: "Cancel".to_owned(),
                callback: TelegramControlCallback::Cancel,
            }]))
            .collect();

        Ok(
            TelegramControlResponse::html(target, TelegramControlResponseMode::Reply, html)
                .with_buttons(buttons),
        )
    }

    async fn link_list(
        &self,
        target: TelegramControlTarget,
        keyword: Option<String>,
        page: u64,
    ) -> Result<TelegramControlResponse, TelegramControlServiceError> {
        let offset = page.saturating_mul(self.page_size);
        let list = self
            .store
            .list_remote_chats_for_link(keyword.as_deref(), self.page_size, offset)
            .await?;
        let current_link = self
            .store
            .direct_link_by_telegram(target.packed_type, target.chat_id)
            .await?;
        let mut html = match current_link {
            Some(link) => {
                // Render the linked remote chat by name (consistent with the list buttons below)
                // rather than the raw internal remote_chat_id, falling back to its remote id when
                // the chat has no resolved name yet.
                let name = self
                    .store
                    .remote_chat_display_name(link.remote_chat_id)
                    .await?;
                let target = self
                    .store
                    .remote_delivery_target(link.remote_chat_id)
                    .await?;
                let display = name.as_deref().unwrap_or(&target.remote_id);
                // Header is rendered as HTML, so escape the name/id/endpoint (a name with `<`/`&`
                // would otherwise break the menu); the icon conveys the peer kind.
                // 🔗 because the header IS the current link, mirroring how that row renders in the
                // list below (and the legacy bridge).
                format!(
                    "Link: 🔗{} {}({}) from ({})",
                    peer_icon(target.peer_type),
                    escape_html(display),
                    escape_html(&target.remote_id),
                    escape_html(&target.endpoint.to_string()),
                )
            }
            None => "Link:".to_owned(),
        };
        if list.items.is_empty() {
            html.push_str("\nThere are no remote chats available");
        }

        let mut buttons = list
            .items
            .iter()
            .map(|row| vec![link_button(row, page, keyword.clone())])
            .collect::<Vec<_>>();
        let mut nav = Vec::new();
        if page > 0 {
            nav.push(TelegramControlButton {
                text: "< Prev".to_owned(),
                callback: TelegramControlCallback::LinkPage {
                    page: page - 1,
                    keyword: keyword.clone(),
                },
            });
        }
        nav.push(TelegramControlButton {
            text: "Cancel".to_owned(),
            callback: TelegramControlCallback::Cancel,
        });
        if offset + (list.items.len() as u64) < list.total {
            nav.push(TelegramControlButton {
                text: "Next >".to_owned(),
                callback: TelegramControlCallback::LinkPage {
                    page: page + 1,
                    keyword,
                },
            });
        }
        if !nav.is_empty() {
            buttons.push(nav);
        }

        Ok(
            TelegramControlResponse::html(target, TelegramControlResponseMode::Reply, html)
                .with_buttons(buttons),
        )
    }

    /// The `/rule` roster picker: a paged list of cached USER senders (mirrors [`Self::link_list`]),
    /// each row prefixed with markers for any effects it already has and opening that sender's panel.
    async fn rule_list(
        &self,
        target: TelegramControlTarget,
        keyword: Option<String>,
        page: u64,
        // A one-line notice prepended above the roster header — used when a `/rule` reply could not
        // resolve a sender, so the admin understands why they landed on the roster (§4.1/§4.5).
        notice: Option<&str>,
    ) -> Result<TelegramControlResponse, TelegramControlServiceError> {
        let offset = page.saturating_mul(self.page_size);
        let list = self
            .store
            .search_remote_peers(keyword.as_deref(), self.page_size, offset)
            .await?;
        // Cross-annotate each roster row with its current rule (if any). The rule table holds one
        // row per managed sender (typically a handful), so loading it whole per render is cheap and
        // keeps the markers always fresh.
        let rule_index: HashMap<(ImType, String), StoredSenderRule> = self
            .store
            .list_remote_sender_rules()
            .await?
            .into_iter()
            .map(|rule| ((rule.im_type, rule.remote_id.clone()), rule))
            .collect();

        let mut html = String::new();
        if let Some(notice) = notice {
            html.push_str(&escape_html(notice));
            html.push('\n');
        }
        match &keyword {
            Some(keyword) => html.push_str(&format!("Rules: \"{}\"", escape_html(keyword))),
            None => html.push_str("Rules:"),
        }
        if list.items.is_empty() {
            html.push_str("\nThere are no senders available");
        }

        let mut buttons = list
            .items
            .iter()
            .map(|row| vec![rule_button(row, &rule_index, page, keyword.clone())])
            .collect::<Vec<_>>();
        let mut nav = Vec::new();
        if page > 0 {
            nav.push(TelegramControlButton {
                text: "< Prev".to_owned(),
                callback: TelegramControlCallback::RulePage {
                    page: page - 1,
                    keyword: keyword.clone(),
                },
            });
        }
        nav.push(TelegramControlButton {
            text: "Cancel".to_owned(),
            callback: TelegramControlCallback::Cancel,
        });
        if offset + (list.items.len() as u64) < list.total {
            nav.push(TelegramControlButton {
                text: "Next >".to_owned(),
                callback: TelegramControlCallback::RulePage {
                    page: page + 1,
                    keyword,
                },
            });
        }
        if !nav.is_empty() {
            buttons.push(nav);
        }

        Ok(
            TelegramControlResponse::html(target, TelegramControlResponseMode::Reply, html)
                .with_buttons(buttons),
        )
    }

    /// A single sender's rule panel: the three independent effects shown as live controls, read
    /// fresh from the DB on every render so a stale panel self-corrects. Reached from the roster list
    /// via [`TelegramControlCallback::RuleOpen`] or from a reply via
    /// [`TelegramControlServiceRequest::OpenRuleForReply`]; every mutation re-renders through here.
    /// The sender is always a user, keyed by `(im_type, remote_id)`. `from_list` controls the `< Back`
    /// affordance: shown only when the panel was reached from the roster (a reply has no list to
    /// return to) — and carried through the mutation callbacks so it stays stable across re-renders.
    async fn rule_panel(
        &self,
        target: TelegramControlTarget,
        im_type: ImType,
        remote_id: String,
        page: u64,
        keyword: Option<String>,
        from_list: bool,
    ) -> Result<TelegramControlResponse, TelegramControlServiceError> {
        let rule = self.store.remote_sender_rule(im_type, &remote_id).await?;
        let (filter, collapse, rename_name) = match &rule {
            Some(rule) => (rule.filter, rule.collapse, rule.rename_name.clone()),
            None => (false, false, None),
        };
        // A rule can target a sender that was never cached (the rule table has no FK), so fall back
        // to the raw id when there is no roster row / no profile name.
        let display_name = self
            .store
            .remote_peer_by_key(&RemotePeerKey::new(
                im_type,
                PeerType::User,
                remote_id.as_str(),
            ))
            .await?
            .and_then(|peer| peer.profile_name);
        let display = display_name.as_deref().unwrap_or(&remote_id);

        let html = format!(
            "Rule for 👤 {} ({}) @ {}\nCurrent: {}",
            escape_html(display),
            escape_html(&remote_id),
            im_type,
            rule_summary(filter, collapse, rename_name.as_deref()),
        );

        let mut buttons = vec![
            vec![TelegramControlButton {
                text: format!("🚫 Filter: {}", on_off(filter)),
                callback: TelegramControlCallback::RuleToggle {
                    effect: RuleToggleEffect::Filter,
                    im_type,
                    remote_id: remote_id.clone(),
                    page,
                    keyword: keyword.clone(),
                    from_list,
                },
            }],
            vec![TelegramControlButton {
                text: format!("🙈 Collapse: {}", on_off(collapse)),
                callback: TelegramControlCallback::RuleToggle {
                    effect: RuleToggleEffect::Collapse,
                    im_type,
                    remote_id: remote_id.clone(),
                    page,
                    keyword: keyword.clone(),
                    from_list,
                },
            }],
        ];
        // Rename row: the ✏️ button edits the panel into an in-place input prompt (RuleRenamePrompt,
        // carrying this panel's context so it can be restored); the ✕ — shown only when a name is
        // already set — clears just the rename.
        let mut rename_row = vec![TelegramControlButton {
            text: match &rename_name {
                Some(name) => format!("✏️ \"{name}\""),
                None => "✏️ Rename".to_owned(),
            },
            callback: TelegramControlCallback::RuleRenamePrompt {
                im_type,
                remote_id: remote_id.clone(),
                page,
                keyword: keyword.clone(),
                from_list,
            },
        }];
        if rename_name.is_some() {
            rename_row.push(TelegramControlButton {
                text: "✕".to_owned(),
                callback: TelegramControlCallback::RuleClearName {
                    im_type,
                    remote_id: remote_id.clone(),
                    page,
                    keyword: keyword.clone(),
                    from_list,
                },
            });
        }
        buttons.push(rename_row);
        if filter || collapse || rename_name.is_some() {
            buttons.push(vec![TelegramControlButton {
                text: "🗑 Clear all".to_owned(),
                callback: TelegramControlCallback::RuleClearAll {
                    im_type,
                    remote_id: remote_id.clone(),
                    page,
                    keyword: keyword.clone(),
                    from_list,
                },
            }]);
        }
        // `< Back` returns to the roster page the panel was opened from; a reply-opened panel
        // (from_list=false) has no such list, so it shows Close alone.
        let mut footer = Vec::new();
        if from_list {
            footer.push(TelegramControlButton {
                text: "< Back".to_owned(),
                callback: TelegramControlCallback::RulePage { page, keyword },
            });
        }
        footer.push(TelegramControlButton {
            text: "Close".to_owned(),
            callback: TelegramControlCallback::RuleClose,
        });
        buttons.push(footer);

        Ok(
            TelegramControlResponse::html(target, TelegramControlResponseMode::Reply, html)
                .with_buttons(buttons),
        )
    }

    /// Resolve a `/rule` reply into the replied-to message's *sender* `(im_type, remote_id)`.
    ///
    /// Prefers the per-message `remote_sender_id` captured on the mapping (set for remote -> Telegram
    /// sends, so it pinpoints a group member, whose id differs from the chat). For a legacy row with
    /// no sender, a private (1:1) chat's peer *is* the sender and is still resolvable; a group reply
    /// can't identify the member and returns `None`. Also `None` when the message has no mapping (a
    /// reply to a non-bridged or Telegram-origin message), so the caller falls back to the roster.
    async fn resolve_sender_from_reply(
        &self,
        tg_chat_id: i64,
        tg_reply_msg_id: i32,
    ) -> Result<Option<(ImType, String)>, TelegramControlServiceError> {
        let Some(mapping) = self
            .store
            .message_mapping_by_telegram(tg_chat_id, tg_reply_msg_id)
            .await?
        else {
            return Ok(None);
        };
        // The mapping stores only the sender id; its im_type comes from the chat's endpoint.
        let Some(chat_key) = self.store.remote_chat_by_id(mapping.remote_chat_id).await? else {
            return Ok(None);
        };
        let im_type = chat_key.endpoint.im_type;
        if let Some(remote_sender_id) = mapping.remote_sender_id {
            return Ok(Some((im_type, remote_sender_id)));
        }
        // Mapping with no recorded sender: only a private chat's peer is unambiguously the sender.
        if chat_key.peer_type == PeerType::User {
            return Ok(Some((im_type, chat_key.remote_id)));
        }
        Ok(None)
    }

    /// Flip one boolean effect for a sender and persist the new end state (deleting the row when it
    /// becomes empty), then reinstall the rule snapshot so the pipeline sees it immediately.
    async fn rule_toggle(
        &self,
        im_type: ImType,
        remote_id: &str,
        effect: RuleToggleEffect,
    ) -> Result<(), TelegramControlServiceError> {
        let current = self.store.remote_sender_rule(im_type, remote_id).await?;
        let (mut filter, mut collapse, rename_name) = match current {
            Some(rule) => (rule.filter, rule.collapse, rule.rename_name),
            None => (false, false, None),
        };
        match effect {
            RuleToggleEffect::Filter => filter = !filter,
            RuleToggleEffect::Collapse => collapse = !collapse,
        }
        self.persist_sender_rule(im_type, remote_id, filter, collapse, rename_name.as_deref())
            .await
    }

    /// Clear only a sender's rename, leaving filter/collapse intact (the row is deleted if rename
    /// was its only effect). A no-op for a sender with no rule.
    async fn rule_clear_name(
        &self,
        im_type: ImType,
        remote_id: &str,
    ) -> Result<(), TelegramControlServiceError> {
        let Some(rule) = self.store.remote_sender_rule(im_type, remote_id).await? else {
            return Ok(());
        };
        self.persist_sender_rule(im_type, remote_id, rule.filter, rule.collapse, None)
            .await
    }

    /// Persist a sender's desired end state: upsert when any effect is set, otherwise delete the row
    /// (no all-false rows linger), then rebuild the in-memory snapshot so the change takes effect
    /// without a restart.
    async fn persist_sender_rule(
        &self,
        im_type: ImType,
        remote_id: &str,
        filter: bool,
        collapse: bool,
        rename_name: Option<&str>,
    ) -> Result<(), TelegramControlServiceError> {
        if !filter && !collapse && rename_name.is_none() {
            self.store
                .clear_remote_sender_rule(im_type, remote_id)
                .await?;
        } else {
            self.store
                .upsert_remote_sender_rule(im_type, remote_id, filter, collapse, rename_name)
                .await?;
        }
        rebuild_sender_rule_snapshot(&self.rule_snapshot, &self.store).await?;
        Ok(())
    }

    /// Apply a validated rename, keeping any existing filter/collapse, and rebuild the snapshot.
    async fn apply_rename(
        &self,
        im_type: ImType,
        remote_id: &str,
        name: &str,
    ) -> Result<(), TelegramControlServiceError> {
        let current = self.store.remote_sender_rule(im_type, remote_id).await?;
        let (filter, collapse) = current
            .map(|rule| (rule.filter, rule.collapse))
            .unwrap_or((false, false));
        self.persist_sender_rule(im_type, remote_id, filter, collapse, Some(name))
            .await
    }

    /// A captured rename (the admin's plain-text reply to the in-place prompt). Applies the new name
    /// and edits the panel back in place — showing the new name — so the flow stays a single message.
    /// A too-long/empty name leaves the rule unchanged and the panel re-renders with a one-line note.
    pub async fn submit_rename(
        &self,
        submit: TelegramRenameSubmitInput,
    ) -> Result<TelegramControlResponse, TelegramControlServiceError> {
        let name = submit.text.trim().to_owned();
        let im_type = submit.im_type;
        let remote_id = submit.remote_id;
        let invalid = if name.is_empty() {
            Some("⚠️ Empty name ignored — unchanged.".to_owned())
        } else if name.chars().count() > RENAME_MAX_CHARS {
            Some(format!(
                "⚠️ Name too long (max {RENAME_MAX_CHARS} chars) — unchanged."
            ))
        } else {
            None
        };

        match submit.panel_message_id {
            // The normal path: edit the panel (the message the prompt lives on) back in place.
            Some(panel_message_id) => {
                if invalid.is_none() {
                    self.apply_rename(im_type, &remote_id, &name).await?;
                }
                let panel_target = TelegramControlTarget {
                    chat_id: submit.chat_id,
                    packed_type: submit.packed_type,
                    message_id: Some(panel_message_id),
                    topic_id: submit.topic_id,
                };
                let mut response = self
                    .rule_panel(
                        panel_target,
                        im_type,
                        remote_id,
                        submit.page,
                        submit.keyword,
                        submit.from_list,
                    )
                    .await?;
                if let Some(notice) = invalid {
                    response.html = format!("{notice}\n{}", response.html);
                }
                Ok(response.with_mode(TelegramControlResponseMode::Edit))
            }
            // Defensive fallback (no panel recorded): confirm via a fresh reply instead.
            None => {
                let target = TelegramControlTarget {
                    chat_id: submit.chat_id,
                    packed_type: submit.packed_type,
                    message_id: submit.message_id,
                    topic_id: submit.topic_id,
                };
                if let Some(notice) = invalid {
                    return Ok(TelegramControlResponse::html(
                        target,
                        TelegramControlResponseMode::Reply,
                        format!("<b>{}</b>", escape_html(&notice)),
                    ));
                }
                self.apply_rename(im_type, &remote_id, &name).await?;
                let label = self.sender_label(im_type, &remote_id).await?;
                Ok(TelegramControlResponse::html(
                    target,
                    TelegramControlResponseMode::Reply,
                    format!(
                        "Renamed {} → \"{}\"",
                        escape_html(&label),
                        escape_html(&name)
                    ),
                ))
            }
        }
    }

    /// A sender's `"name (id)"` label (or just the id when uncached), for prompts/confirmations.
    async fn sender_label(
        &self,
        im_type: ImType,
        remote_id: &str,
    ) -> Result<String, TelegramControlServiceError> {
        let name = self
            .store
            .remote_peer_by_key(&RemotePeerKey::new(im_type, PeerType::User, remote_id))
            .await?
            .and_then(|peer| peer.profile_name);
        Ok(match name {
            Some(name) => format!("{name} ({remote_id})"),
            None => remote_id.to_owned(),
        })
    }

    async fn refresh_endpoint_list(
        &self,
        target: TelegramControlTarget,
    ) -> Result<TelegramControlResponse, TelegramControlServiceError> {
        let targets = self.endpoint_refresh.list_targets().await;
        if targets.is_empty() {
            return Ok(TelegramControlResponse::html(
                target,
                TelegramControlResponseMode::Reply,
                "Refresh:\nThere are no connected endpoints available",
            ));
        }

        let buttons = targets
            .into_iter()
            .map(|refresh_target| {
                let label = refresh_target.button_label();
                let endpoint = refresh_target.endpoint.to_string();
                vec![TelegramControlButton {
                    text: format!("Refresh {label}"),
                    callback: TelegramControlCallback::RefreshEndpoint { endpoint },
                }]
            })
            .chain(std::iter::once(vec![TelegramControlButton {
                text: "Cancel".to_owned(),
                callback: TelegramControlCallback::Cancel,
            }]))
            .collect();

        Ok(
            TelegramControlResponse::html(target, TelegramControlResponseMode::Reply, "Refresh:")
                .with_buttons(buttons),
        )
    }

    async fn emoji_sets(
        &self,
        target: TelegramControlTarget,
    ) -> Result<TelegramControlResponse, TelegramControlServiceError> {
        self.emoji_sets_within(target, TELEGRAM_TEXT_LIMIT_UTF16)
            .await
    }

    /// The `/emoji` panel, rendered to fit `budget` UTF-16 code units of message text.
    ///
    /// The budget is a parameter rather than a constant because `unseal_emoji_set` prepends its own
    /// report and re-renders this panel underneath it — one Telegram message, one 4096-unit cap, so
    /// the two have to share it rather than each assume the whole thing.
    async fn emoji_sets_within(
        &self,
        target: TelegramControlTarget,
        budget: usize,
    ) -> Result<TelegramControlResponse, TelegramControlServiceError> {
        let sets = self.custom_emoji_purger.list().await?;
        if sets.is_empty() {
            return Ok(TelegramControlResponse::html(
                target,
                TelegramControlResponseMode::Reply,
                "Custom emoji:\nThere are no sticker sets",
            ));
        }

        let count = sets.len();
        // Telegram caps an inline keyboard at ~100 buttons, so a large set count (e.g. hundreds of
        // sparse sets left by a misconfiguration) would overflow it and BURY the purge-all button.
        // Put the destructive "PURGE ALL" + Cancel rows FIRST so they are always reachable, and cap
        // the per-set delete buttons; the message text flags when the per-set list is truncated.
        // Button labels are plain text (not HTML), so no escaping.
        const MAX_PER_SET_BUTTONS: usize = 90;
        let shown = count.min(MAX_PER_SET_BUTTONS);
        let mut buttons = vec![
            vec![TelegramControlButton {
                text: format!("PURGE ALL {count} sets"),
                callback: TelegramControlCallback::EmojiPurgeAll,
            }],
            vec![TelegramControlButton {
                text: "Cancel".to_owned(),
                callback: TelegramControlCallback::Cancel,
            }],
        ];
        buttons.extend(sets.iter().take(MAX_PER_SET_BUTTONS).map(|summary| {
            vec![TelegramControlButton {
                text: format!("🗑 {} ({})", summary.set_name, summary.slot_count),
                callback: TelegramControlCallback::EmojiDeleteSet {
                    set_id: summary.set_id,
                },
            }]
        }));

        let mut text = if count > shown {
            format!(
                "Custom emoji: {count} sets (showing first {shown} for individual delete; \
                 use PURGE ALL to clear every set)"
            )
        } else {
            format!("Custom emoji: {count} sets")
        };

        // Blocking state is APPENDED to the panel rather than folded into the button labels: a
        // sealed set stops NEW senders from being badged and a blocked slot freezes one peer's
        // avatar, and neither is visible anywhere else. The 2026-07 outage ran silently for 9 days
        // precisely because this kind of state only existed in logs.
        //
        // BUDGETED, because this is the RECOVERY panel. The loop walks every set and each seal
        // carries an unbounded operator-facing reason string, so a pool that went badly wrong — the
        // one case where the panel matters most — is exactly the one that would push the message
        // past Telegram's 4096 UTF-16 cap and get the whole reply rejected as MESSAGE_TOO_LONG.
        // Losing the tail of a list is recoverable; losing the panel is not.
        let mut omitted = 0usize;
        for summary in &sets {
            let mut lines = String::new();
            if let Some(reason) = &summary.sealed_reason {
                lines.push_str(&format!(
                    "\n🔒 SEALED set {} — no new slots here until <code>/emoji unseal {}</code>\n    {}",
                    summary.set_index,
                    summary.set_index,
                    // Truncated BEFORE escaping so the cut can never land inside an `&lt;` entity;
                    // the budget below then measures whatever the escape actually produced.
                    escape_html(&truncate_utf16(reason, MAX_PANEL_REASON_UTF16)),
                ));
            }
            if summary.blocked_slot_count > 0 {
                lines.push_str(&format!(
                    "\n⚠️ set {}: {} slot(s) BLOCKED — those avatars stopped updating (badges still render)",
                    summary.set_index, summary.blocked_slot_count,
                ));
            }
            if lines.is_empty() {
                continue;
            }
            // Keep room for the "not shown" footer itself, or reporting the elision would be the
            // thing that overflows.
            if utf16_len(&text) + utf16_len(&lines) + PANEL_ELISION_RESERVE_UTF16 > budget {
                omitted += 1;
                continue;
            }
            text.push_str(&lines);
        }
        if omitted > 0 {
            text.push_str(&format!(
                "\n… and {omitted} more set(s) with sealed/blocked state, not shown (message limit)"
            ));
        }

        Ok(
            TelegramControlResponse::html(target, TelegramControlResponseMode::Reply, text)
                .with_buttons(buttons),
        )
    }

    async fn unseal_emoji_set(
        &self,
        target: TelegramControlTarget,
        set_index: i64,
    ) -> Result<TelegramControlResponse, TelegramControlServiceError> {
        let outcome = self.custom_emoji_purger.unseal_set(set_index).await?;
        let note = match outcome {
            CustomEmojiUnsealOutcome::Unsealed { set_name, was } => format!(
                "🔓 Unsealed set {set_index} (<code>{}</code>)\nIt had been sealed because: {}",
                // Bounded for the same reason the seal reason below is: the note goes out WHOLE
                // (the budget arithmetic underneath only clamps the PANEL), so an unbounded name is
                // enough on its own to get the whole reply rejected as MESSAGE_TOO_LONG. Truncated
                // BEFORE escaping so the cut can never land inside an `&lt;` entity.
                escape_html(&truncate_utf16(&set_name, MAX_ECHOED_SET_NAME_UTF16)),
                // Same cap as the panel's own reasons: this is the one seal reason the operator
                // asked about, so it is worth showing, but not worth spending the whole message on.
                escape_html(&truncate_utf16(&was, MAX_PANEL_REASON_UTF16)),
            ),
            CustomEmojiUnsealOutcome::NotSealed { set_name } => format!(
                "Set {set_index} (<code>{}</code>) was not sealed — nothing to do",
                escape_html(&truncate_utf16(&set_name, MAX_ECHOED_SET_NAME_UTF16)),
            ),
            CustomEmojiUnsealOutcome::UnknownSet => {
                format!("<b>No custom emoji set with index {set_index}</b>")
            }
        };

        // Re-render the panel underneath so the operator sees the resulting state rather than having
        // to re-run `/emoji`, mirroring what the purge callbacks do. The note and the panel go out
        // as ONE message, so the panel only gets what the note leaves over (plus the two newlines
        // joining them) — otherwise a long seal reason plus a full panel would overflow together and
        // the operator would be told nothing at all about a command that DID take effect.
        //
        // This arithmetic clamps the PANEL only: `saturating_sub` bottoms out at 0, and the note is
        // emitted whole regardless. So the fit of the whole reply rests on every operator-supplied
        // string in the note above being capped at the source — the caps are the invariant here, not
        // this subtraction.
        let panel = self
            .emoji_sets_within(
                target,
                TELEGRAM_TEXT_LIMIT_UTF16.saturating_sub(utf16_len(&note) + 2),
            )
            .await?;
        Ok(TelegramControlResponse::html(
            panel.target,
            panel.mode,
            format!("{note}\n\n{}", panel.html),
        )
        .with_buttons(panel.buttons))
    }

    /// `/emoji verify <set_index>` — read-only reconciliation of ONE set against Telegram.
    ///
    /// One set per invocation by construction: there is no loop here and no request shape that
    /// could ask for one (see [`TelegramControlServiceRequest::VerifyEmojiSet`]).
    async fn verify_emoji_set(
        &self,
        target: TelegramControlTarget,
        set_index: i64,
    ) -> Result<TelegramControlResponse, TelegramControlServiceError> {
        let verification = self.custom_emoji_verifier.verify_set(set_index).await?;
        Ok(TelegramControlResponse::html(
            target,
            TelegramControlResponseMode::Reply,
            render_emoji_verification(set_index, verification, TELEGRAM_TEXT_LIMIT_UTF16),
        ))
    }

    async fn status(
        &self,
        target: TelegramControlTarget,
    ) -> Result<TelegramControlResponse, TelegramControlServiceError> {
        let targets = self.endpoint_refresh.list_targets().await;
        let entries = self
            .archive_endpoint_entries_with_targets(targets.clone())
            .await?;
        let remote_chat_total = self
            .store
            .list_remote_chats_for_link(None, 0, 0)
            .await?
            .total;
        let archived = entries
            .iter()
            .filter(|entry| entry.archive_id.is_some())
            .count();
        let online = match targets.as_slice() {
            [] => " (none)".to_owned(),
            targets => targets
                .iter()
                .map(|target| format!("\n- {}", escape_html(&target.button_label())))
                .collect::<String>(),
        };

        Ok(TelegramControlResponse::html(
            target,
            TelegramControlResponseMode::Reply,
            format!(
                "Status:\nOnline endpoints: {}{}\nArchives: {}/{} endpoints\nRemote chats: {}",
                targets.len(),
                online,
                archived,
                entries.len(),
                remote_chat_total,
            ),
        ))
    }

    async fn refresh_endpoint(
        &self,
        target: TelegramControlTarget,
        endpoint: String,
    ) -> Result<TelegramControlResponse, TelegramControlServiceError> {
        let endpoint = endpoint
            .parse::<Endpoint>()
            .map_err(|_| TelegramControlServiceError::InvalidEndpoint(endpoint))?;
        let report = self
            .endpoint_refresh
            .refresh_endpoint(endpoint.clone())
            .await?;

        Ok(TelegramControlResponse::html(
            target,
            TelegramControlResponseMode::Reply,
            refresh_endpoint_html(&endpoint, &report),
        ))
    }

    async fn archive_endpoint_entries_with_targets(
        &self,
        targets: Vec<EndpointRefreshTarget>,
    ) -> Result<Vec<ArchiveEndpointEntry>, TelegramControlServiceError> {
        let mut entries = self
            .store
            .list_endpoint_archive_statuses()
            .await?
            .into_iter()
            .map(|status| {
                (
                    status.endpoint.clone(),
                    ArchiveEndpointEntry {
                        endpoint: status.endpoint,
                        archive_id: status.archive_id,
                        tg_chat_id: status.tg_chat_id,
                        label: None,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();

        for target in targets {
            let endpoint = target.endpoint.to_string();
            let label = target.button_label();
            entries
                .entry(endpoint.clone())
                .and_modify(|entry| entry.label = Some(label.clone()))
                .or_insert(ArchiveEndpointEntry {
                    endpoint,
                    archive_id: None,
                    tg_chat_id: None,
                    label: Some(label),
                });
        }

        Ok(entries.into_values().collect())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ArchiveEndpointEntry {
    endpoint: String,
    archive_id: Option<i64>,
    tg_chat_id: Option<i64>,
    label: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum TelegramControlServiceError {
    #[error("store error: {0}")]
    Store(#[from] StoreError),

    #[error("endpoint refresh failed: {0}")]
    EndpointRefresh(#[from] crate::services::EndpointRefreshRunError),

    #[error("custom emoji purge failed: {0}")]
    CustomEmojiPurge(#[from] CustomEmojiPurgeError),

    /// Only reachable when no verifier is wired at all, or when the STORE read fails. A remote read
    /// failure is a reported outcome, not an error — the dispatcher merely logs errors, which would
    /// answer the operator with silence.
    #[error("custom emoji verification failed: {0}")]
    CustomEmojiVerify(#[from] CustomEmojiVerifyError),

    #[error("invalid endpoint in Telegram control callback: {0}")]
    InvalidEndpoint(String),
}

/// Renders a `/emoji verify` result into ONE Telegram message of at most `budget` UTF-16 units.
///
/// SUMMARY FIRST, always complete. A drifted 200-slot set produces more detail than a Telegram
/// message can carry, and the operator's first screen has to be the verdict and the counts — the
/// numbers the 2026-07 incident had to be reconstructed by hand to learn — not a detail list that
/// crowds them out or, worse, overflows and gets the whole reply rejected as MESSAGE_TOO_LONG.
///
/// Free function (not a method) so the truncation and every failure shape are unit-testable without
/// standing up a service.
///
/// EVERY arm is budgeted, including the two failure arms: they echo `set_name`, which is unbounded
/// TEXT, and a reply Telegram rejects leaves the operator with the same silence the failure itself
/// was reported to break.
fn render_emoji_verification(
    set_index: i64,
    verification: CustomEmojiSetVerification,
    budget: usize,
) -> String {
    match verification {
        // The only variable part is a 64-bit integer, so this one cannot overflow anything.
        CustomEmojiSetVerification::UnknownSet => {
            format!("<b>No custom emoji set with index {set_index}</b>")
        }
        CustomEmojiSetVerification::RemoteMissing {
            set_name,
            db_slot_count,
        } => {
            let mut text = verify_header(set_index, &set_name, budget);
            if push_if_fits(
                &mut text,
                &format!(
                    "\n<b>MISSING</b> — Telegram has no such sticker set, but this database holds \
                     {db_slot_count} slot row(s) for it.",
                ),
                budget,
            ) {
                push_if_fits(
                    &mut text,
                    "\nEvery badge in it is dangling; <code>/emoji</code> can clear the row.",
                    budget,
                );
            }
            text
        }
        CustomEmojiSetVerification::RemoteUnreadable { set_name, message } => {
            let mut text = verify_header(set_index, &set_name, budget);
            if push_if_fits(
                &mut text,
                "\n<b>UNREADABLE</b> — the remote layout could not be read, so nothing was \
                 compared. Retry later; nothing was changed.",
                budget,
            ) {
                push_if_fits(
                    &mut text,
                    &format!(
                        "\n{}",
                        escape_html(&truncate_utf16(&message, MAX_PANEL_REASON_UTF16)),
                    ),
                    budget,
                );
            }
            text
        }
        CustomEmojiSetVerification::Compared {
            set_name,
            reconciliation,
        } => render_emoji_reconciliation(set_index, &set_name, &reconciliation, budget),
    }
}

/// The `🔎 Custom emoji set N (<code>name</code>)` line every arm opens with.
///
/// `set_name` is truncated BEFORE escaping so a cut can never land inside an `&lt;` entity, and the
/// name is dropped entirely if even the truncated header will not fit: losing a name the operator
/// already knows costs them nothing, losing the message costs them the answer.
fn verify_header(set_index: i64, set_name: &str, budget: usize) -> String {
    let header = format!(
        "🔎 Custom emoji set {set_index} (<code>{}</code>)",
        escape_html(&truncate_utf16(set_name, MAX_ECHOED_SET_NAME_UTF16)),
    );
    if utf16_len(&header) <= budget {
        return header;
    }
    format!("🔎 Custom emoji set {set_index}")
}

/// Appends `piece` only when the message stays inside `budget`; reports whether it went in.
///
/// A piece that does not fit is dropped WHOLE rather than cut, because these fragments carry HTML
/// and a cut landing inside a tag or an entity makes Telegram reject the entire reply with "can't
/// parse entities".
fn push_if_fits(text: &mut String, piece: &str, budget: usize) -> bool {
    if utf16_len(text) + utf16_len(piece) > budget {
        return false;
    }
    text.push_str(piece);
    true
}

/// Names the rows whose stored id is not the canonical decimal form of the document they point at.
///
/// Lives in the SUMMARY, never as a fifth detail section: the four lists are positional facts and
/// this is a fact about how a row is STORED. It matters because
/// `custom_emoji_slot_claimants_of` compares ids as exact TEXT — such a row's claim is invisible to
/// the guard that stops a replace from taking a sibling's document — so the set must not be called
/// aligned even though every position lines up.
fn non_canonical_notice(rows: &[(i64, String)]) -> String {
    let shown: Vec<String> = rows
        .iter()
        .take(MAX_VERIFY_NON_CANONICAL_SHOWN)
        .map(|(index, raw)| {
            // Bounded and escaped, truncated BEFORE escaping so the cut cannot split an entity.
            format!(
                "{index}: <code>{}</code>",
                escape_html(&truncate_utf16(raw, MAX_VERIFY_ID_UTF16)),
            )
        })
        .collect();
    let omitted = rows.len() - shown.len();
    let tail = if omitted > 0 {
        format!(", … and {omitted} more")
    } else {
        String::new()
    };
    format!(
        "\n⚠️ {} row(s) store a non-canonical id ({}{}). Their positions line up, but the claim \
         guard matches ids as exact TEXT, so these rows are invisible to it and a sibling's badge \
         can be overwritten.",
        rows.len(),
        shown.join(", "),
        tail,
    )
}

fn render_emoji_reconciliation(
    set_index: i64,
    set_name: &str,
    report: &CustomEmojiSetReconciliation,
    budget: usize,
) -> String {
    let verdict = if report.is_aligned() {
        "ALIGNED"
    } else {
        "DRIFTED"
    };
    let mut text = verify_header(set_index, set_name, budget);
    push_if_fits(
        &mut text,
        &format!(
            "\n<b>{verdict}</b> — Telegram {} document(s) / DB {} slot row(s)\n\
             {} misplaced, {} orphan(s), {} missing",
            report.remote_len,
            report.db_len,
            report.misplaced.len(),
            report.orphans.len(),
            report.missing.len(),
        ),
        budget,
    );
    if !report.non_canonical.is_empty() {
        push_if_fits(
            &mut text,
            &non_canonical_notice(&report.non_canonical),
            budget,
        );
    }
    if report.is_aligned() {
        return text;
    }

    let mut lines: Vec<String> = Vec::new();
    if !report.misplaced.is_empty() {
        lines.push("\n\nMisplaced (DB index → actual remote position):".to_owned());
        lines.extend(
            report
                .misplaced
                .iter()
                .map(|slot| format!("\n  {} → {}", slot.db_index, slot.remote_index)),
        );
    }
    if !report.orphans.is_empty() {
        lines
            .push("\n\nOrphans (remote position: document id, claimed by no slot row):".to_owned());
        lines.extend(
            report
                .orphans
                .iter()
                .map(|(position, id)| format!("\n  {position}: {id}")),
        );
    }
    if !report.missing.is_empty() {
        lines.push("\n\nMissing (DB index: stored id, no remote document):".to_owned());
        lines.extend(report.missing.iter().map(|(index, raw)| {
            // The stored id is arbitrary TEXT: bounded and escaped, and truncated BEFORE escaping so
            // the cut can never land inside an `&lt;` entity.
            format!(
                "\n  {index}: {}",
                escape_html(&truncate_utf16(raw, MAX_VERIFY_ID_UTF16)),
            )
        }));
    }

    // Stop at the first line that does not fit rather than cherry-picking later ones: a positional
    // listing that skips around is worse than a prefix plus an honest count.
    let mut shown = 0usize;
    for line in &lines {
        if utf16_len(&text) + utf16_len(line) + PANEL_ELISION_RESERVE_UTF16 > budget {
            break;
        }
        text.push_str(line);
        shown += 1;
    }
    let omitted = lines.len() - shown;
    if omitted > 0 {
        // Budgeted too: with a summary that already fills the message there is no room even for the
        // elision note, and appending it unconditionally is how the guard against overflowing
        // becomes the thing that overflows.
        push_if_fits(
            &mut text,
            &format!("\n… and {omitted} more line(s), not shown (message limit)"),
            budget,
        );
    }
    text
}

/// Emoji for a peer kind, mirroring the archive topic titles (`👤` user / `👥` group). The icon
/// replaces the old textual `user`/`group` labels in the /link list and header.
fn peer_icon(peer_type: PeerType) -> &'static str {
    match peer_type {
        PeerType::User => "👤",
        PeerType::Group => "👥",
    }
}

fn link_button(
    row: &StoredRemoteChatLinkRow,
    page: u64,
    keyword: Option<String>,
) -> TelegramControlButton {
    let display_name = row.display_name.as_deref().unwrap_or(&row.remote_id);
    // 🔗 marks an already-linked chat (matches the legacy bridge); unlinked rows have no prefix.
    let prefix = if row.direct_link_id.is_some() {
        "🔗"
    } else {
        ""
    };
    // Button labels are plain text (not HTML), so no escaping; the icons convey link + peer kind.
    let text = format!(
        "{prefix}{} {}({}) from ({})",
        peer_icon(row.peer_type),
        display_name,
        row.remote_id,
        row.endpoint
    );
    let callback = match row.direct_link_id {
        Some(link_id) => TelegramControlCallback::LinkDelete {
            link_id,
            page,
            keyword,
        },
        None => TelegramControlCallback::LinkCreate {
            remote_chat_id: row.remote_chat_id,
            page,
            keyword,
        },
    };

    TelegramControlButton { text, callback }
}

/// Build a roster-list button for one sender: a marker prefix for any current effects + the user
/// icon + display name + remote id, opening that sender's rule panel. Button text is plain (not
/// HTML), so no escaping; the markers/icon convey the state.
fn rule_button(
    row: &StoredRemotePeerRow,
    rule_index: &HashMap<(ImType, String), StoredSenderRule>,
    page: u64,
    keyword: Option<String>,
) -> TelegramControlButton {
    let markers = rule_index
        .get(&(row.im_type, row.remote_id.clone()))
        .map(rule_markers)
        .unwrap_or_default();
    let name = row.profile_name.as_deref().unwrap_or(&row.remote_id);
    let text = format!("{markers}👤 {name} ({})", row.remote_id);
    TelegramControlButton {
        text,
        callback: TelegramControlCallback::RuleOpen {
            im_type: row.im_type,
            remote_id: row.remote_id.clone(),
            page,
            keyword,
        },
    }
}

/// Concatenated effect markers for a stored rule: 🚫 filter, 🙈 collapse, ✏️ rename (in that order).
fn rule_markers(rule: &StoredSenderRule) -> String {
    let mut markers = String::new();
    if rule.filter {
        markers.push('🚫');
    }
    if rule.collapse {
        markers.push('🙈');
    }
    if rule.rename_name.is_some() {
        // ✏️ is pencil (U+270F) + variation selector (U+FE0F), so it must be pushed as a string.
        markers.push_str("✏️");
    }
    markers
}

/// Human-readable summary of a sender's current effects for the panel `Current:` line. All three are
/// listed when set even though `filter` makes the others moot at apply time (they remain settable).
fn rule_summary(filter: bool, collapse: bool, rename_name: Option<&str>) -> String {
    let mut parts = Vec::new();
    if filter {
        parts.push("🚫 Filter".to_owned());
    }
    if collapse {
        parts.push("🙈 Collapse".to_owned());
    }
    if let Some(name) = rename_name {
        // The summary is rendered as HTML, so escape the user-controlled rename.
        parts.push(format!("✏️ \"{}\"", escape_html(name)));
    }
    if parts.is_empty() {
        "no rules".to_owned()
    } else {
        parts.join(" + ")
    }
}

fn on_off(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

/// Escapes text for Telegram's HTML parse mode.
///
/// `TelegramControlResponse::html` does NOT escape, so every operator- or peer-supplied fragment
/// must pass through here before being interpolated. An unescaped `<` makes Telegram reject the
/// whole message with "can't parse entities", i.e. the operator gets no answer at all.
///
/// `pub(crate)` because the planner in [`crate::app::control`] also renders HTML that embeds raw
/// command text; one escaper, not two.
pub(crate) fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn refresh_endpoint_html(endpoint: &Endpoint, report: &EndpointProfileRefreshReport) -> String {
    let custom_emoji = report
        .custom_emoji
        .as_ref()
        .map(|report| {
            format!(
                "\nCustom emoji: refreshed {}, failures {}",
                report.refreshed,
                report.failures.len()
            )
        })
        .unwrap_or_default();
    let status = if report.is_complete_success() {
        "complete"
    } else {
        "partial"
    };

    format!(
        "Refresh {status}: {}\nProfiles: friends {}, groups {}, group members {}, failures {}\nAvatars: checked {}, changed {}, failures {}{}",
        escape_html(&endpoint.to_string()),
        report.profile.friends_seen,
        report.profile.groups_seen,
        report.profile.group_members_seen,
        report.profile.failures.len(),
        report.avatar.checked,
        report.avatar.changed,
        report.avatar.failures.len(),
        custom_emoji,
    )
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    use super::{TELEGRAM_TEXT_LIMIT_UTF16, TelegramControlService, utf16_len};
    use crate::adapters::telegram::TelegramRenameSubmitInput;
    use crate::app::control::{
        PendingRenameCache, RuleToggleEffect, TelegramControlCallback, TelegramControlPlan,
        TelegramControlPlanner, TelegramControlRequest, TelegramControlResponseMode,
        TelegramControlServiceRequest, TelegramControlTarget,
    };
    use crate::app::rule_policy::{
        empty_sender_rule_snapshot, load_sender_rule_set, sender_rule_snapshot,
    };
    use crate::domain::{
        Endpoint, ImType, MessageMappingDraft, MessageStatus, PeerType, RemoteChatId,
        RemoteChatKey, RemotePartId, RemotePeerKey,
    };
    use crate::services::{
        AvatarRefreshReport, CustomEmojiPurgeError, CustomEmojiPurgeReport, CustomEmojiPurger,
        CustomEmojiSetSummary, CustomEmojiSetVerification, CustomEmojiSetVerifier,
        CustomEmojiUnsealOutcome, CustomEmojiVerifyError, EndpointProfileRefreshReport,
        EndpointProfileRefreshRunner, EndpointRefreshRunError, EndpointRefreshTarget,
        OneBotProfileRefreshReport, reconcile_custom_emoji_set,
    };
    use crate::store::SqliteStore;

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    fn target() -> TelegramControlTarget {
        TelegramControlTarget {
            chat_id: -100,
            packed_type: 2,
            message_id: Some(42),
            topic_id: None,
        }
    }

    fn qq_group(remote_id: &str) -> RemoteChatKey {
        RemoteChatKey::new(
            Endpoint::new(ImType::Qq, "10001"),
            PeerType::Group,
            remote_id,
        )
    }

    fn qq_user(remote_id: &str) -> RemotePeerKey {
        RemotePeerKey::new(ImType::Qq, PeerType::User, remote_id)
    }

    #[derive(Clone)]
    struct FakeEndpointRefreshRunner {
        report: Result<EndpointProfileRefreshReport, EndpointRefreshRunError>,
        targets: Vec<EndpointRefreshTarget>,
        calls: Arc<Mutex<Vec<Endpoint>>>,
    }

    impl FakeEndpointRefreshRunner {
        fn success(report: EndpointProfileRefreshReport) -> Self {
            Self {
                report: Ok(report),
                targets: Vec::new(),
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn with_targets(mut self, targets: Vec<EndpointRefreshTarget>) -> Self {
            self.targets = targets;
            self
        }

        fn calls(&self) -> Vec<Endpoint> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl EndpointProfileRefreshRunner for FakeEndpointRefreshRunner {
        fn list_targets<'a>(
            &'a self,
        ) -> Pin<Box<dyn Future<Output = Vec<EndpointRefreshTarget>> + Send + 'a>> {
            Box::pin(async move { self.targets.clone() })
        }

        fn refresh_endpoint<'a>(
            &'a self,
            endpoint: Endpoint,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<EndpointProfileRefreshReport, EndpointRefreshRunError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.calls.lock().unwrap().push(endpoint);
                self.report.clone()
            })
        }
    }

    fn successful_refresh_report() -> EndpointProfileRefreshReport {
        EndpointProfileRefreshReport {
            profile: OneBotProfileRefreshReport {
                friends_seen: 0,
                groups_seen: 0,
                group_members_seen: 0,
                failures: Vec::new(),
            },
            avatar: AvatarRefreshReport::default(),
            custom_emoji: None,
        }
    }

    #[tokio::test]
    async fn renders_status_with_online_endpoint_and_archive_counts() {
        let store = migrated_store().await;
        let key = qq_group("42");
        store.upsert_remote_chat(&key, Some("group")).await.unwrap();
        store
            .upsert_endpoint_archive(&key.endpoint, -100)
            .await
            .unwrap();
        let refresh =
            FakeEndpointRefreshRunner::success(successful_refresh_report()).with_targets(vec![
                EndpointRefreshTarget::new(
                    Endpoint::new(ImType::Qq, "10001"),
                    Some("Main QQ".to_owned()),
                ),
            ]);
        let service =
            TelegramControlService::new(store).with_endpoint_refresh_runner(Arc::new(refresh));

        let response = service
            .execute(TelegramControlServiceRequest::ShowStatus { target: target() })
            .await
            .unwrap();

        assert_eq!(response.mode, TelegramControlResponseMode::Reply);
        assert_eq!(
            response.html,
            "Status:\nOnline endpoints: 1\n- Main QQ (qq:10001)\nArchives: 1/1 endpoints\nRemote chats: 1"
        );
    }

    #[tokio::test]
    async fn renders_status_without_online_endpoints() {
        let service = TelegramControlService::new(migrated_store().await);

        let response = service
            .execute(TelegramControlServiceRequest::ShowStatus { target: target() })
            .await
            .unwrap();

        assert_eq!(
            response.html,
            "Status:\nOnline endpoints: 0 (none)\nArchives: 0/0 endpoints\nRemote chats: 0"
        );
    }

    #[tokio::test]
    async fn renders_archive_list_response_with_typed_buttons() {
        let store = migrated_store().await;
        let key = qq_group("42");
        store.upsert_remote_chat(&key, Some("group")).await.unwrap();
        store
            .upsert_endpoint_archive(&key.endpoint, -100)
            .await
            .unwrap();
        let service = TelegramControlService::new(store);

        let response = service
            .execute(TelegramControlServiceRequest::ShowArchiveList { target: target() })
            .await
            .unwrap();

        assert_eq!(response.mode, TelegramControlResponseMode::Reply);
        assert_eq!(response.html, "Archive: qq:10001");
        assert!(matches!(
            response.buttons[0][0].callback,
            TelegramControlCallback::ArchiveDelete { .. }
        ));
        assert_eq!(
            response.buttons[1][0].callback,
            TelegramControlCallback::Cancel
        );
    }

    #[tokio::test]
    async fn renders_archive_list_for_connected_endpoint_without_remote_chat() {
        let refresh =
            FakeEndpointRefreshRunner::success(successful_refresh_report()).with_targets(vec![
                EndpointRefreshTarget::new(
                    Endpoint::new(ImType::Qq, "10001"),
                    Some("Main QQ".to_owned()),
                ),
            ]);
        let service = TelegramControlService::new(migrated_store().await)
            .with_endpoint_refresh_runner(Arc::new(refresh));

        let response = service
            .execute(TelegramControlServiceRequest::ShowArchiveList { target: target() })
            .await
            .unwrap();

        assert_eq!(response.mode, TelegramControlResponseMode::Reply);
        assert_eq!(response.html, "Archive:");
        assert_eq!(response.buttons[0][0].text, "[off] Main QQ (qq:10001)");
        assert_eq!(
            response.buttons[0][0].callback,
            TelegramControlCallback::ArchiveCreate {
                endpoint: "qq:10001".to_owned()
            }
        );
    }

    #[tokio::test]
    async fn renders_link_list_response_with_pagination_buttons() {
        let store = migrated_store().await;
        let alpha = store
            .upsert_remote_chat(&qq_group("42"), Some("Alpha"))
            .await
            .unwrap();
        store
            .upsert_remote_chat(&qq_group("43"), Some("Beta"))
            .await
            .unwrap();
        store.upsert_direct_link(2, -100, alpha).await.unwrap();
        let service = TelegramControlService::new(store).with_page_size(1);

        let response = service
            .execute(TelegramControlServiceRequest::ShowLinkList {
                target: target(),
                keyword: None,
                page: 0,
            })
            .await
            .unwrap();

        assert!(response.html.starts_with("Link: 🔗👥 Alpha(42)"));
        assert!(response.buttons[0][0].text.starts_with("🔗👥 Alpha"));
        assert!(matches!(
            response.buttons[0][0].callback,
            TelegramControlCallback::LinkDelete { .. }
        ));
        assert_eq!(
            response.buttons[1][1].callback,
            TelegramControlCallback::LinkPage {
                page: 1,
                keyword: None
            }
        );
    }

    #[tokio::test]
    async fn renders_refresh_endpoint_list_with_typed_buttons() {
        let refresh =
            FakeEndpointRefreshRunner::success(successful_refresh_report()).with_targets(vec![
                EndpointRefreshTarget::new(
                    Endpoint::new(ImType::Qq, "10001"),
                    Some("Main QQ".to_owned()),
                ),
                EndpointRefreshTarget::endpoint_only(Endpoint::new(ImType::WeChat, "wxid_self")),
            ]);
        let service = TelegramControlService::new(migrated_store().await)
            .with_endpoint_refresh_runner(Arc::new(refresh));

        let response = service
            .execute(TelegramControlServiceRequest::ShowRefreshEndpointList { target: target() })
            .await
            .unwrap();

        assert_eq!(response.mode, TelegramControlResponseMode::Reply);
        assert_eq!(response.html, "Refresh:");
        assert_eq!(response.buttons[0][0].text, "Refresh Main QQ (qq:10001)");
        assert_eq!(
            response.buttons[0][0].callback,
            TelegramControlCallback::RefreshEndpoint {
                endpoint: "qq:10001".to_owned()
            }
        );
        assert_eq!(
            response.buttons[1][0].callback,
            TelegramControlCallback::RefreshEndpoint {
                endpoint: "wechat:wxid_self".to_owned()
            }
        );
        assert_eq!(
            response.buttons[2][0].callback,
            TelegramControlCallback::Cancel
        );
    }

    #[tokio::test]
    async fn callback_creates_and_deletes_direct_link() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&qq_group("42"), Some("Alpha"))
            .await
            .unwrap();
        let service = TelegramControlService::new(store.clone());

        service
            .execute_callback(
                target(),
                TelegramControlCallback::LinkCreate {
                    remote_chat_id,
                    page: 0,
                    keyword: None,
                },
            )
            .await
            .unwrap();
        let link = store
            .direct_link_by_remote_chat(remote_chat_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(link.tg_chat_id, -100);

        service
            .execute_callback(
                target(),
                TelegramControlCallback::LinkDelete {
                    link_id: link.id,
                    page: 0,
                    keyword: None,
                },
            )
            .await
            .unwrap();
        assert!(
            store
                .direct_link_by_remote_chat(remote_chat_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn callback_edits_menu_in_place_while_command_sends_new() {
        let store = migrated_store().await;
        store
            .upsert_remote_chat(&qq_group("42"), Some("Alpha"))
            .await
            .unwrap();
        let service = TelegramControlService::new(store);

        // A pagination button (like every callback) edits the menu message in place.
        let callback = service
            .execute_callback(
                target(),
                TelegramControlCallback::LinkPage {
                    page: 0,
                    keyword: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(callback.mode, TelegramControlResponseMode::Edit);

        // The /link command instead sends a fresh message.
        let command = service
            .execute(TelegramControlServiceRequest::ShowLinkList {
                target: target(),
                keyword: None,
                page: 0,
            })
            .await
            .unwrap();
        assert_eq!(command.mode, TelegramControlResponseMode::Reply);
    }

    #[tokio::test]
    async fn callback_creates_and_deletes_archive_with_topics() {
        let store = migrated_store().await;
        let key = qq_group("42");
        let remote_chat_id = store.upsert_remote_chat(&key, Some("Alpha")).await.unwrap();
        let service = TelegramControlService::new(store.clone());

        service
            .execute_callback(
                target(),
                TelegramControlCallback::ArchiveCreate {
                    endpoint: key.endpoint.to_string(),
                },
            )
            .await
            .unwrap();
        let archive = store
            .endpoint_archive_by_endpoint(&key.endpoint)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(archive.tg_chat_id, -100);
        store
            .upsert_archive_topic(&key.endpoint, 88, remote_chat_id, "👥 group name")
            .await
            .unwrap();

        service
            .execute_callback(
                target(),
                TelegramControlCallback::ArchiveDelete {
                    archive_id: archive.id,
                },
            )
            .await
            .unwrap();
        assert!(
            store
                .endpoint_archive_by_endpoint(&key.endpoint)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .archive_topic_by_remote_chat(remote_chat_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn callback_cancel_edits_control_message() {
        let service = TelegramControlService::new(migrated_store().await);

        let response = service
            .execute_callback(target(), TelegramControlCallback::Cancel)
            .await
            .unwrap();

        assert_eq!(response.mode, TelegramControlResponseMode::Edit);
        assert_eq!(response.html, "<del>Cancelled by the user</del>");
    }

    #[tokio::test]
    async fn refresh_endpoint_runs_refresh_runner_and_summarizes_report() {
        let refresh = FakeEndpointRefreshRunner::success(EndpointProfileRefreshReport {
            profile: OneBotProfileRefreshReport {
                friends_seen: 2,
                groups_seen: 1,
                group_members_seen: 3,
                failures: Vec::new(),
            },
            avatar: AvatarRefreshReport {
                checked: 6,
                changed: 4,
                ..AvatarRefreshReport::default()
            },
            custom_emoji: None,
        });
        let service = TelegramControlService::new(migrated_store().await)
            .with_endpoint_refresh_runner(Arc::new(refresh.clone()));

        let response = service
            .execute(TelegramControlServiceRequest::RefreshEndpoint {
                target: target(),
                endpoint: "qq:10001".to_owned(),
            })
            .await
            .unwrap();

        assert_eq!(refresh.calls(), vec![Endpoint::new(ImType::Qq, "10001")]);
        assert_eq!(response.mode, TelegramControlResponseMode::Reply);
        assert!(response.html.contains("Refresh complete: qq:10001"));
        assert!(
            response
                .html
                .contains("Profiles: friends 2, groups 1, group members 3, failures 0")
        );
        assert!(response.html.contains("Avatars: checked 6, changed 4"));
    }

    #[tokio::test]
    async fn refresh_endpoint_callback_runs_refresh_runner() {
        let refresh = FakeEndpointRefreshRunner::success(EndpointProfileRefreshReport {
            profile: OneBotProfileRefreshReport {
                friends_seen: 1,
                groups_seen: 0,
                group_members_seen: 0,
                failures: Vec::new(),
            },
            avatar: AvatarRefreshReport {
                checked: 1,
                changed: 1,
                ..AvatarRefreshReport::default()
            },
            custom_emoji: None,
        });
        let service = TelegramControlService::new(migrated_store().await)
            .with_endpoint_refresh_runner(Arc::new(refresh.clone()));

        let response = service
            .execute_callback(
                target(),
                TelegramControlCallback::RefreshEndpoint {
                    endpoint: "qq:10001".to_owned(),
                },
            )
            .await
            .unwrap();

        assert_eq!(refresh.calls(), vec![Endpoint::new(ImType::Qq, "10001")]);
        assert!(response.html.contains("Refresh complete: qq:10001"));
    }

    #[derive(Clone, Default)]
    struct FakeCustomEmojiPurger {
        summaries: Vec<CustomEmojiSetSummary>,
        purge_all_calls: Arc<Mutex<usize>>,
        delete_set_calls: Arc<Mutex<Vec<i64>>>,
        unseal_calls: Arc<Mutex<Vec<i64>>>,
    }

    impl FakeCustomEmojiPurger {
        fn with_summaries(summaries: Vec<CustomEmojiSetSummary>) -> Self {
            Self {
                summaries,
                ..Self::default()
            }
        }

        fn purge_all_calls(&self) -> usize {
            *self.purge_all_calls.lock().unwrap()
        }
    }

    impl CustomEmojiPurger for FakeCustomEmojiPurger {
        fn list<'a>(
            &'a self,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Vec<CustomEmojiSetSummary>, CustomEmojiPurgeError>>
                    + Send
                    + 'a,
            >,
        > {
            let summaries = self.summaries.clone();
            Box::pin(async move { Ok(summaries) })
        }

        fn purge_all<'a>(
            &'a self,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<CustomEmojiPurgeReport, CustomEmojiPurgeError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                *self.purge_all_calls.lock().unwrap() += 1;
                Ok(CustomEmojiPurgeReport::default())
            })
        }

        fn delete_set<'a>(
            &'a self,
            set_id: i64,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<CustomEmojiPurgeReport, CustomEmojiPurgeError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.delete_set_calls.lock().unwrap().push(set_id);
                Ok(CustomEmojiPurgeReport::default())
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
                self.unseal_calls.lock().unwrap().push(set_index);
                let Some(summary) = self
                    .summaries
                    .iter()
                    .find(|summary| summary.set_index == set_index)
                else {
                    return Ok(CustomEmojiUnsealOutcome::UnknownSet);
                };
                Ok(match &summary.sealed_reason {
                    Some(was) => CustomEmojiUnsealOutcome::Unsealed {
                        set_name: summary.set_name.clone(),
                        was: was.clone(),
                    },
                    None => CustomEmojiUnsealOutcome::NotSealed {
                        set_name: summary.set_name.clone(),
                    },
                })
            })
        }
    }

    fn emoji_summary(
        set_id: i64,
        set_index: i64,
        set_name: &str,
        slot_count: i64,
    ) -> CustomEmojiSetSummary {
        CustomEmojiSetSummary {
            set_id,
            set_index,
            set_name: set_name.to_owned(),
            slot_count,
            sealed_reason: None,
            blocked_slot_count: 0,
        }
    }

    /// Sealed sets and blocked slots must be VISIBLE in the panel. A persistent, capacity-destroying
    /// flag that only exists in logs is exactly how the 2026-07 outage stayed invisible for 9 days.
    #[tokio::test]
    async fn emoji_panel_surfaces_sealed_sets_and_blocked_slot_counts() {
        let mut sealed = emoji_summary(1, 0, "teleporter_ce_0_by_bot", 200);
        sealed.sealed_reason = Some("remote layout drift: expected 87, got 187".to_owned());
        let mut blocked = emoji_summary(2, 1, "teleporter_ce_1_by_bot", 12);
        blocked.blocked_slot_count = 3;
        let service = TelegramControlService::new(migrated_store().await).with_custom_emoji_purger(
            Arc::new(FakeCustomEmojiPurger::with_summaries(vec![sealed, blocked])),
        );

        let response = service
            .execute(TelegramControlServiceRequest::ShowEmojiSets { target: target() })
            .await
            .unwrap();

        assert!(response.html.contains("SEALED set 0"), "{}", response.html);
        assert!(
            response.html.contains("/emoji unseal 0"),
            "the panel must name the exact recovery command: {}",
            response.html,
        );
        assert!(
            response
                .html
                .contains("remote layout drift: expected 87, got 187"),
            "{}",
            response.html,
        );
        assert!(
            response.html.contains("set 1: 3 slot(s) BLOCKED"),
            "{}",
            response.html,
        );
    }

    /// The RECOVERY panel must fit in a Telegram message even when everything has gone wrong.
    ///
    /// Seal reasons are machine-composed and unbounded, and the panel walks every set — so the pool
    /// state that makes this screen matter most is the same one that would push it past the 4096
    /// UTF-16 cap and get the whole reply rejected as MESSAGE_TOO_LONG. The operator would then be
    /// looking at a bridge that has stopped badging and a `/emoji` command that answers with
    /// nothing at all.
    #[tokio::test]
    async fn emoji_panel_stays_within_the_telegram_message_limit_when_every_set_is_sealed() {
        let summaries = (0..60)
            .map(|index| {
                let mut summary = emoji_summary(
                    index + 1,
                    index,
                    &format!("teleporter_ce_{index}_by_bot"),
                    200,
                );
                summary.sealed_reason = Some("x".repeat(4000));
                summary.blocked_slot_count = 7;
                summary
            })
            .collect::<Vec<_>>();
        let service = TelegramControlService::new(migrated_store().await)
            .with_custom_emoji_purger(Arc::new(FakeCustomEmojiPurger::with_summaries(summaries)));

        let response = service
            .execute(TelegramControlServiceRequest::ShowEmojiSets { target: target() })
            .await
            .unwrap();

        let length = utf16_len(&response.html);
        assert!(
            length <= TELEGRAM_TEXT_LIMIT_UTF16,
            "the panel must fit in one message, got {length} UTF-16 units",
        );
        // Still useful, not merely short: the first sets are named with their recovery command...
        assert!(
            response.html.contains("/emoji unseal 0"),
            "{}",
            response.html
        );
        // ...and what did not fit is reported rather than silently dropped, which would read as
        // "these are all your sealed sets".
        assert!(
            response.html.contains("not shown (message limit)"),
            "{}",
            response.html,
        );
    }

    /// The unseal report and the panel it re-renders share ONE message, so they must share its
    /// budget. Otherwise a long seal reason plus a full panel overflow together and the operator is
    /// told nothing about a command that DID take effect.
    #[tokio::test]
    async fn unseal_report_and_the_panel_beneath_it_share_one_message_budget() {
        let summaries = (0..60)
            .map(|index| {
                let mut summary = emoji_summary(
                    index + 1,
                    index,
                    &format!("teleporter_ce_{index}_by_bot"),
                    200,
                );
                summary.sealed_reason = Some("y".repeat(4000));
                summary
            })
            .collect::<Vec<_>>();
        let service = TelegramControlService::new(migrated_store().await)
            .with_custom_emoji_purger(Arc::new(FakeCustomEmojiPurger::with_summaries(summaries)));

        let response = service
            .execute(TelegramControlServiceRequest::UnsealEmojiSet {
                target: target(),
                set_index: 0,
            })
            .await
            .unwrap();

        let length = utf16_len(&response.html);
        assert!(
            length <= TELEGRAM_TEXT_LIMIT_UTF16,
            "note + panel must fit in one message, got {length} UTF-16 units",
        );
        assert!(
            response.html.contains("Unsealed set 0"),
            "the operator must still learn what the command did: {}",
            &response.html[..response.html.len().min(200)],
        );
    }

    /// Opening `chars` characters of `html`, for assertion messages.
    ///
    /// Char-sliced, not byte-sliced: these tests feed in names that escape into multi-byte output,
    /// and a byte cut landing mid-character would make a FAILING assertion panic on the wrong thing
    /// and hide what it was reporting.
    fn head(html: &str, chars: usize) -> String {
        html.chars().take(chars).collect()
    }

    /// Runs `/emoji unseal 0` against a pool holding exactly one set with `set_name`, sealed when
    /// `sealed_reason` is `Some`, and returns the reply the operator would receive.
    async fn unseal_reply_html(
        store: &SqliteStore,
        set_name: &str,
        sealed_reason: Option<&str>,
    ) -> String {
        let mut summary = emoji_summary(1, 0, set_name, 200);
        summary.sealed_reason = sealed_reason.map(str::to_owned);
        let service = TelegramControlService::new(store.clone()).with_custom_emoji_purger(
            Arc::new(FakeCustomEmojiPurger::with_summaries(vec![summary])),
        );

        service
            .execute(TelegramControlServiceRequest::UnsealEmojiSet {
                target: target(),
                set_index: 0,
            })
            .await
            .unwrap()
            .html
    }

    /// `custom_emoji_set.set_name` is SQLite TEXT with no length bound, and both name-echoing unseal
    /// arms emit their note WHOLE — the budget arithmetic below them clamps only the panel.
    ///
    /// The killing input is not an absurd name but one that JUST fits by itself: the note is legal
    /// on its own, `saturating_sub` quietly hands the panel a budget of zero, the panel's opening
    /// line goes out anyway, and the sum crosses 4096. Telegram then rejects the reply and the
    /// operator is told nothing about a command that DID take effect — the exact silence this note
    /// exists to prevent.
    ///
    /// This is the shape the oversize sibling test below CANNOT catch: mutate the cap into verify's
    /// "drop the name whole if it does not fit" and a 20 000-unit name is simply dropped, leaving a
    /// legal reply — while a name of ~4 030 is kept and takes the message down.
    #[tokio::test]
    async fn unseal_bounds_a_set_name_sized_to_eat_the_whole_budget() {
        let store = migrated_store().await;
        // Swept rather than pinned to one length: the two arms wrap the name in different amounts of
        // fixed text, so no single length sits inside both of their "note alone is still legal"
        // windows, and the boundary moves whenever that wording is edited.
        for length in [3_900usize, 4_000, 4_030, 4_060, 4_090] {
            for reason in [Some("layout drift"), None] {
                let html = unseal_reply_html(&store, &"n".repeat(length), reason).await;

                let units = utf16_len(&html);
                assert!(
                    units <= TELEGRAM_TEXT_LIMIT_UTF16,
                    "reply must fit in one message (name length {length}, sealed {}), \
                     got {units} UTF-16 units",
                    reason.is_some(),
                );
                let verdict = if reason.is_some() {
                    "Unsealed set 0"
                } else {
                    "was not sealed"
                };
                assert!(
                    html.contains(verdict),
                    "the verdict must survive the name (name length {length}): {}",
                    head(&html, 200),
                );
            }
        }
    }

    /// The other shape: a name far past the cap, plus the characters `escape_html` AMPLIFIES (`"`
    /// escapes sixfold), so the escaped form is the thing that has to be bounded, not the raw one.
    #[tokio::test]
    async fn unseal_bounds_a_wildly_oversized_set_name_that_escapes_sixfold() {
        let store = migrated_store().await;
        for reason in [Some("layout drift"), None] {
            let html = unseal_reply_html(&store, &"\"".repeat(20_000), reason).await;

            let units = utf16_len(&html);
            assert!(
                units <= TELEGRAM_TEXT_LIMIT_UTF16,
                "reply must fit in one message (sealed {}), got {units} UTF-16 units",
                reason.is_some(),
            );
            let verdict = if reason.is_some() {
                "Unsealed set 0"
            } else {
                "was not sealed"
            };
            assert!(
                html.contains(verdict),
                "the verdict must survive the name: {}",
                head(&html, 200),
            );
            // The panel underneath is still rendered: bounding the name leaves the budget it needs.
            assert!(
                html.contains("Custom emoji: 1 sets"),
                "{}",
                head(&html, 400),
            );
        }
    }

    #[tokio::test]
    async fn unseal_reports_what_happened_and_re_renders_the_panel() {
        let mut sealed = emoji_summary(1, 0, "teleporter_ce_0_by_bot", 200);
        sealed.sealed_reason = Some("layout drift".to_owned());
        let purger = FakeCustomEmojiPurger::with_summaries(vec![sealed]);
        let service = TelegramControlService::new(migrated_store().await)
            .with_custom_emoji_purger(Arc::new(purger.clone()));

        let response = service
            .execute(TelegramControlServiceRequest::UnsealEmojiSet {
                target: target(),
                set_index: 0,
            })
            .await
            .unwrap();

        assert_eq!(*purger.unseal_calls.lock().unwrap(), vec![0]);
        assert!(
            response.html.contains("Unsealed set 0"),
            "{}",
            response.html
        );
        assert!(
            response
                .html
                .contains("It had been sealed because: layout drift"),
            "{}",
            response.html,
        );
        // The panel is re-rendered underneath so the operator sees the resulting state.
        assert!(
            response.html.contains("Custom emoji: 1 sets"),
            "{}",
            response.html
        );
    }

    #[tokio::test]
    async fn unseal_of_an_unknown_set_says_so_instead_of_claiming_success() {
        let service = TelegramControlService::new(migrated_store().await).with_custom_emoji_purger(
            Arc::new(FakeCustomEmojiPurger::with_summaries(vec![emoji_summary(
                1,
                0,
                "teleporter_ce_0_by_bot",
                3,
            )])),
        );

        let response = service
            .execute(TelegramControlServiceRequest::UnsealEmojiSet {
                target: target(),
                set_index: 99,
            })
            .await
            .unwrap();

        assert!(
            response.html.contains("No custom emoji set with index 99"),
            "{}",
            response.html,
        );
    }

    #[derive(Clone)]
    struct FakeCustomEmojiSetVerifier {
        verification: CustomEmojiSetVerification,
        calls: Arc<Mutex<Vec<i64>>>,
    }

    impl FakeCustomEmojiSetVerifier {
        fn new(verification: CustomEmojiSetVerification) -> Self {
            Self {
                verification,
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl CustomEmojiSetVerifier for FakeCustomEmojiSetVerifier {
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
                self.calls.lock().unwrap().push(set_index);
                Ok(self.verification.clone())
            })
        }
    }

    fn verify_service(verification: CustomEmojiSetVerification) -> FakeCustomEmojiSetVerifier {
        FakeCustomEmojiSetVerifier::new(verification)
    }

    async fn verify(
        verification: CustomEmojiSetVerification,
        set_index: i64,
    ) -> crate::app::control::TelegramControlResponse {
        TelegramControlService::new(migrated_store().await)
            .with_custom_emoji_verifier(Arc::new(verify_service(verification)))
            .execute(TelegramControlServiceRequest::VerifyEmojiSet {
                target: target(),
                set_index,
            })
            .await
            .unwrap()
    }

    /// An aligned set answers with the verdict and the two counts, and nothing else — there is no
    /// detail to show and no state to clear.
    #[tokio::test]
    async fn verify_reports_an_aligned_set() {
        let remote: Vec<i64> = (0..3).map(|index| 900_000 + index).collect();
        let db: Vec<(i64, String)> = remote
            .iter()
            .enumerate()
            .map(|(index, id)| (index as i64, id.to_string()))
            .collect();
        let response = verify(
            CustomEmojiSetVerification::Compared {
                set_name: "teleporter_ce_0_by_bot".to_owned(),
                reconciliation: reconcile_custom_emoji_set(&remote, &db),
            },
            0,
        )
        .await;

        assert_eq!(response.mode, TelegramControlResponseMode::Reply);
        assert!(response.html.contains("ALIGNED"), "{}", response.html);
        assert!(!response.html.contains("DRIFTED"), "{}", response.html);
        assert!(
            response
                .html
                .contains("Telegram 3 document(s) / DB 3 slot row(s)"),
            "{}",
            response.html,
        );
    }

    /// The 2026-07 set-7 shape end to end: the operator must be able to read the misplacement and
    /// the stranded document straight off the reply.
    #[tokio::test]
    async fn verify_reports_drift_with_positions_orphans_and_missing() {
        // Two rows in place, one pointing at a document that moved, one stranded document, and one
        // row pointing at nothing.
        let remote = vec![900_000, 900_001, 555_555, 900_003];
        let db = vec![
            (0, "900000".to_owned()),
            (1, "900001".to_owned()),
            (2, "900003".to_owned()),
            (3, "424242".to_owned()),
        ];
        let response = verify(
            CustomEmojiSetVerification::Compared {
                set_name: "teleporter_ce_7_by_bot".to_owned(),
                reconciliation: reconcile_custom_emoji_set(&remote, &db),
            },
            7,
        )
        .await;

        let html = response.html;
        assert!(html.contains("DRIFTED"), "{html}");
        assert!(
            html.contains("1 misplaced, 1 orphan(s), 1 missing"),
            "{html}"
        );
        // Slot index 2's document actually sits at remote position 3.
        assert!(html.contains("2 → 3"), "{html}");
        // The stranded document, at its physical position.
        assert!(html.contains("2: 555555"), "{html}");
        // The row that points at nothing, echoed with the id it stores.
        assert!(html.contains("3: 424242"), "{html}");
    }

    /// A fully drifted set produces more detail than Telegram will carry. The SUMMARY must survive
    /// intact — it is what the operator needs first — and the reply must stay inside the 4096
    /// UTF-16 cap, or Telegram rejects the whole thing and the answer is silence.
    #[tokio::test]
    async fn verify_truncates_detail_but_never_the_summary() {
        // A set deleted and re-created out of band: every remote document is unclaimed and every
        // slot row dangles.
        let remote: Vec<i64> = (0..200).map(|index| 900_000 + index).collect();
        let db: Vec<(i64, String)> = (0..200)
            .map(|index| (index, (6_267_075_347_561_324_000i64 + index).to_string()))
            .collect();
        let reconciliation = reconcile_custom_emoji_set(&remote, &db);
        assert_eq!(reconciliation.orphans.len(), 200);
        assert_eq!(reconciliation.missing.len(), 200);

        let response = verify(
            CustomEmojiSetVerification::Compared {
                set_name: "teleporter_ce_7_by_bot".to_owned(),
                reconciliation,
            },
            7,
        )
        .await;

        let html = response.html;
        assert!(
            utf16_len(&html) <= TELEGRAM_TEXT_LIMIT_UTF16,
            "verify reply is {} UTF-16 units",
            utf16_len(&html),
        );
        assert!(html.contains("DRIFTED"), "{html}");
        assert!(
            html.contains("0 misplaced, 200 orphan(s), 200 missing"),
            "{html}"
        );
        assert!(html.contains("not shown (message limit)"), "{html}");
    }

    /// A row whose id parses but is not stored canonically (`" 777"`, `"+777"`, `"007"`) sits at the
    /// right position, so every positional list is empty — and reporting ALIGNED would tell the
    /// operator the set is fine. It is not: the claim guard matches ids as exact TEXT, so this row's
    /// claim is invisible to it and a sibling's badge can be overwritten.
    ///
    /// The notice belongs to the SUMMARY. The four detail lists are fixed by the PRD, so a fifth
    /// section must not appear.
    #[tokio::test]
    async fn verify_names_non_canonical_ids_in_the_summary_and_refuses_to_call_them_aligned() {
        // `"0777"` parses to 777 and therefore matches the document at position 0.
        let reconciliation = reconcile_custom_emoji_set(
            &[777, 888],
            &[(0, "0777".to_owned()), (1, "888".to_owned())],
        );
        let response = verify(
            CustomEmojiSetVerification::Compared {
                set_name: "teleporter_ce_0_by_bot".to_owned(),
                reconciliation,
            },
            0,
        )
        .await;

        let html = response.html;
        assert!(html.contains("DRIFTED"), "{html}");
        assert!(!html.contains("ALIGNED"), "{html}");
        // Every positional list is genuinely empty; the verdict comes from the storage form alone.
        assert!(
            html.contains("0 misplaced, 0 orphan(s), 0 missing"),
            "{html}"
        );
        assert!(html.contains("non-canonical"), "{html}");
        // The stored bytes, so the operator can see the leading zero rather than guess.
        assert!(html.contains("0777"), "{html}");
        // Summary only — no fifth detail section.
        assert!(!html.contains("Misplaced ("), "{html}");
        assert!(!html.contains("Orphans ("), "{html}");
        assert!(!html.contains("Missing ("), "{html}");
    }

    /// The notice is part of the summary, so it has to be bounded on its own: a set can hold 200 of
    /// these, and each stored id is arbitrary TEXT that escaping quadruples.
    #[tokio::test]
    async fn verify_bounds_the_non_canonical_notice() {
        let remote: Vec<i64> = (0..200).map(|index| 900_000 + index).collect();
        let db: Vec<(i64, String)> = (0..200)
            .map(|index| (index, format!("{}{}", "<".repeat(200), 900_000 + index)))
            .collect();
        let reconciliation = reconcile_custom_emoji_set(&remote, &db);
        // `"<<<…900000"` does not parse at all, so those rows are missing, not non-canonical. Use a
        // form that DOES parse to keep this test about the notice.
        assert!(reconciliation.non_canonical.is_empty());

        let db: Vec<(i64, String)> = (0..200)
            .map(|index| (index, format!(" {}", 900_000 + index)))
            .collect();
        let reconciliation = reconcile_custom_emoji_set(&remote, &db);
        assert_eq!(reconciliation.non_canonical.len(), 200);

        let response = verify(
            CustomEmojiSetVerification::Compared {
                set_name: "teleporter_ce_7_by_bot".to_owned(),
                reconciliation,
            },
            7,
        )
        .await;

        let html = response.html;
        assert!(
            utf16_len(&html) <= TELEGRAM_TEXT_LIMIT_UTF16,
            "verify reply is {} UTF-16 units",
            utf16_len(&html),
        );
        assert!(
            html.contains("200 row(s) store a non-canonical id"),
            "{html}"
        );
        assert!(html.contains("and 195 more"), "{html}");
    }

    /// `custom_emoji_set.set_name` is TEXT with no length constraint and it is echoed by EVERY arm,
    /// including the two failure arms that have no other budget logic.
    ///
    /// Two pathological shapes, because they break differently:
    ///
    /// * 4000 `<` escapes to 16000 units and blows straight past the cap — Telegram rejects the
    ///   reply and a command whose whole purpose is to answer the operator answers with silence;
    /// * 4000 `x` FITS the cap all by itself, and that is the nastier one: a name-sized message
    ///   leaves no room for the verdict, so the operator gets a reply that says nothing at all.
    ///
    /// Both are only reachable through a bound on the name itself, which is why the name is capped
    /// rather than merely fitted.
    #[tokio::test]
    async fn verify_bounds_the_set_name_in_every_arm() {
        for pathological in ["<".repeat(4000), "x".repeat(4000)] {
            let cases = [
                CustomEmojiSetVerification::RemoteMissing {
                    set_name: pathological.clone(),
                    db_slot_count: 200,
                },
                CustomEmojiSetVerification::RemoteUnreadable {
                    set_name: pathological.clone(),
                    message: "&".repeat(4000),
                },
                CustomEmojiSetVerification::Compared {
                    set_name: pathological.clone(),
                    reconciliation: reconcile_custom_emoji_set(&[900_000], &[]),
                },
            ];
            let verdicts = ["MISSING", "UNREADABLE", "DRIFTED"];

            for (verification, verdict) in cases.into_iter().zip(verdicts) {
                let response = verify(verification, 7).await;

                assert!(
                    utf16_len(&response.html) <= TELEGRAM_TEXT_LIMIT_UTF16,
                    "{verdict} reply is {} UTF-16 units",
                    utf16_len(&response.html),
                );
                // Bounded, but still an ANSWER: the verdict is the one thing that must survive.
                assert!(response.html.contains(verdict), "{}", response.html);
                // Truncated BEFORE escaping, so no entity was cut in half — half an entity is
                // another way to get "can't parse entities" and the same silence.
                assert!(
                    html_entities_are_intact(&response.html),
                    "{}",
                    response.html
                );
            }
        }
    }

    /// Every `&` in an HTML-parse-mode reply must open a complete entity; a cut that lands inside
    /// one makes Telegram reject the whole message.
    fn html_entities_are_intact(html: &str) -> bool {
        html.split('&').skip(1).all(|rest| {
            ["amp;", "lt;", "gt;", "quot;"]
                .iter()
                .any(|entity| rest.starts_with(entity))
        })
    }

    #[tokio::test]
    async fn verify_of_an_unknown_set_index_says_so() {
        let response = verify(CustomEmojiSetVerification::UnknownSet, 99).await;

        assert!(
            response.html.contains("No custom emoji set with index 99"),
            "{}",
            response.html,
        );
    }

    #[tokio::test]
    async fn verify_reports_a_set_telegram_does_not_have() {
        let response = verify(
            CustomEmojiSetVerification::RemoteMissing {
                set_name: "teleporter_ce_7_by_bot".to_owned(),
                db_slot_count: 200,
            },
            7,
        )
        .await;

        assert!(response.html.contains("MISSING"), "{}", response.html);
        assert!(
            response.html.contains("200 slot row(s)"),
            "{}",
            response.html
        );
    }

    /// A read failure must reach the operator as TEXT. Returning an `Err` here would only be logged
    /// by the dispatcher, and the operator would be answered with silence.
    #[tokio::test]
    async fn verify_reports_a_failed_read_instead_of_answering_with_silence() {
        let response = verify(
            CustomEmojiSetVerification::RemoteUnreadable {
                set_name: "teleporter_ce_7_by_bot".to_owned(),
                message: "FLOOD_WAIT_600".to_owned(),
            },
            7,
        )
        .await;

        assert!(response.html.contains("UNREADABLE"), "{}", response.html);
        assert!(
            response.html.contains("FLOOD_WAIT_600"),
            "{}",
            response.html
        );
    }

    /// One set per invocation. The request carries a single index and the handler makes exactly one
    /// call: the control lane is a single FIFO consumer and `getStickerSet` runs under a 600s x 5
    /// flood budget, so a sweep could starve every command queued behind it.
    #[tokio::test]
    async fn verify_asks_about_exactly_one_set() {
        let verifier = verify_service(CustomEmojiSetVerification::UnknownSet);
        let service = TelegramControlService::new(migrated_store().await)
            .with_custom_emoji_verifier(Arc::new(verifier.clone()));

        service
            .execute(TelegramControlServiceRequest::VerifyEmojiSet {
                target: target(),
                set_index: 7,
            })
            .await
            .unwrap();

        assert_eq!(*verifier.calls.lock().unwrap(), vec![7]);
    }

    /// The stored id is arbitrary TEXT echoed into an HTML-parse-mode reply. Unescaped, Telegram
    /// rejects the whole message with "can't parse entities" and the operator gets no answer at all.
    #[tokio::test]
    async fn verify_escapes_the_stored_ids_it_echoes_back() {
        let reconciliation =
            reconcile_custom_emoji_set(&[900_000], &[(0, "<b>900000</b>".to_owned())]);
        let response = verify(
            CustomEmojiSetVerification::Compared {
                set_name: "teleporter_ce_0_by_bot".to_owned(),
                reconciliation,
            },
            0,
        )
        .await;

        assert!(
            response.html.contains("&lt;b&gt;900000"),
            "{}",
            response.html
        );
        assert!(!response.html.contains("<b>900000"), "{}", response.html);
    }

    #[tokio::test]
    async fn renders_emoji_sets_with_per_set_and_purge_all_buttons() {
        let purger = FakeCustomEmojiPurger::with_summaries(vec![
            emoji_summary(1, 0, "teleporter_ce_0_by_bot", 3),
            emoji_summary(2, 1, "teleporter_ce_1_by_bot", 1),
        ]);
        let service = TelegramControlService::new(migrated_store().await)
            .with_custom_emoji_purger(Arc::new(purger));

        let response = service
            .execute(TelegramControlServiceRequest::ShowEmojiSets { target: target() })
            .await
            .unwrap();

        assert_eq!(response.mode, TelegramControlResponseMode::Reply);
        assert_eq!(response.html, "Custom emoji: 2 sets");
        // PURGE ALL + Cancel come FIRST so they are always reachable; per-set deletes follow.
        assert_eq!(response.buttons[0][0].text, "PURGE ALL 2 sets");
        assert_eq!(
            response.buttons[0][0].callback,
            TelegramControlCallback::EmojiPurgeAll
        );
        assert_eq!(
            response.buttons[1][0].callback,
            TelegramControlCallback::Cancel
        );
        assert_eq!(response.buttons[2][0].text, "🗑 teleporter_ce_0_by_bot (3)");
        assert_eq!(
            response.buttons[2][0].callback,
            TelegramControlCallback::EmojiDeleteSet { set_id: 1 }
        );
        assert_eq!(
            response.buttons[3][0].callback,
            TelegramControlCallback::EmojiDeleteSet { set_id: 2 }
        );
    }

    #[tokio::test]
    async fn emoji_sets_caps_per_set_buttons_and_keeps_purge_all_reachable_when_huge() {
        // A storm can leave hundreds of sparse sets (prod hit 913); the per-set delete buttons must
        // be capped under Telegram's ~100-button inline-keyboard limit and PURGE ALL must stay
        // reachable. Regression for the keyboard-overflow that buried PURGE ALL.
        let summaries: Vec<_> = (0..95)
            .map(|i| emoji_summary(i + 1, i, &format!("teleporter_ce_{i}_by_bot"), 1))
            .collect();
        let service = TelegramControlService::new(migrated_store().await)
            .with_custom_emoji_purger(Arc::new(FakeCustomEmojiPurger::with_summaries(summaries)));

        let response = service
            .execute(TelegramControlServiceRequest::ShowEmojiSets { target: target() })
            .await
            .unwrap();

        // PURGE ALL first (always reachable), Cancel second, then the per-set buttons capped at 90.
        assert_eq!(response.buttons[0][0].text, "PURGE ALL 95 sets");
        assert_eq!(
            response.buttons[0][0].callback,
            TelegramControlCallback::EmojiPurgeAll
        );
        assert_eq!(
            response.buttons[1][0].callback,
            TelegramControlCallback::Cancel
        );
        assert_eq!(
            response.buttons.len(),
            2 + 90,
            "per-set delete buttons must be capped at 90 (+ purge-all + cancel)",
        );
        assert!(response.html.contains("95 sets"));
        assert!(response.html.contains("showing first 90"));
    }

    #[tokio::test]
    async fn renders_empty_emoji_sets_message() {
        let service = TelegramControlService::new(migrated_store().await)
            .with_custom_emoji_purger(Arc::new(FakeCustomEmojiPurger::default()));

        let response = service
            .execute(TelegramControlServiceRequest::ShowEmojiSets { target: target() })
            .await
            .unwrap();

        assert_eq!(response.html, "Custom emoji:\nThere are no sticker sets");
        assert!(response.buttons.is_empty());
    }

    #[tokio::test]
    async fn emoji_purge_all_callback_runs_purge_and_re_renders_in_place() {
        let purger = FakeCustomEmojiPurger::with_summaries(vec![emoji_summary(
            1,
            0,
            "teleporter_ce_0_by_bot",
            2,
        )]);
        let service = TelegramControlService::new(migrated_store().await)
            .with_custom_emoji_purger(Arc::new(purger.clone()));

        let response = service
            .execute_callback(target(), TelegramControlCallback::EmojiPurgeAll)
            .await
            .unwrap();

        assert_eq!(purger.purge_all_calls(), 1);
        // The callback re-renders the list and (like every callback) edits the menu in place.
        assert_eq!(response.mode, TelegramControlResponseMode::Edit);
        assert_eq!(response.html, "Custom emoji: 1 sets");
    }

    #[tokio::test]
    async fn renders_rule_list_with_effect_markers_and_open_callbacks() {
        let store = migrated_store().await;
        store
            .upsert_remote_peer(&qq_user("u1"), Some("Alice"), None, None)
            .await
            .unwrap();
        store
            .upsert_remote_peer(&qq_user("u2"), Some("Bob"), None, None)
            .await
            .unwrap();
        // Alice carries filter + rename; Bob carries nothing.
        store
            .upsert_remote_sender_rule(ImType::Qq, "u1", true, false, Some("客服"))
            .await
            .unwrap();
        let service = TelegramControlService::new(store);

        let response = service
            .execute(TelegramControlServiceRequest::ShowRuleList {
                target: target(),
                keyword: None,
                page: 0,
            })
            .await
            .unwrap();

        assert_eq!(response.mode, TelegramControlResponseMode::Reply);
        assert_eq!(response.html, "Rules:");
        // Roster is ordered by recency then id; both inserted in the same second so id ascending →
        // Alice (u1) first, Bob (u2) second.
        assert_eq!(response.buttons[0][0].text, "🚫✏️👤 Alice (u1)");
        assert_eq!(
            response.buttons[0][0].callback,
            TelegramControlCallback::RuleOpen {
                im_type: ImType::Qq,
                remote_id: "u1".to_owned(),
                page: 0,
                keyword: None,
            }
        );
        assert_eq!(response.buttons[1][0].text, "👤 Bob (u2)");
        // Last row is the Cancel nav (no Prev/Next on a single page).
        assert_eq!(
            response.buttons.last().unwrap()[0].callback,
            TelegramControlCallback::Cancel
        );
    }

    #[tokio::test]
    async fn renders_empty_rule_list_with_keyword_echo() {
        let service = TelegramControlService::new(migrated_store().await);

        let response = service
            .execute(TelegramControlServiceRequest::ShowRuleList {
                target: target(),
                keyword: Some("ghost".to_owned()),
                page: 0,
            })
            .await
            .unwrap();

        assert_eq!(
            response.html,
            "Rules: \"ghost\"\nThere are no senders available"
        );
        assert_eq!(response.buttons.len(), 1);
        assert_eq!(
            response.buttons[0][0].callback,
            TelegramControlCallback::Cancel
        );
    }

    /// Persist a remote -> Telegram mapping for the reply-routing tests, optionally recording the
    /// per-message sender id (`None` models a row with no recorded sender).
    async fn save_reply_mapping(
        store: &SqliteStore,
        remote_chat_id: RemoteChatId,
        tg_msg_id: i32,
        remote_sender_id: Option<&str>,
    ) {
        store
            .save_message_mapping(&MessageMappingDraft {
                remote_chat_id,
                remote_msg_id: format!("m{tg_msg_id}"),
                remote_part_id: RemotePartId::primary(),
                remote_sender_id: remote_sender_id.map(str::to_owned),
                tg_chat_id: -100,
                tg_msg_id,
                content: "preview".to_owned(),
                status: MessageStatus::Sent,
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn open_rule_for_reply_opens_panel_for_recorded_group_member() {
        let store = migrated_store().await;
        // A reply to a bridged group message: the panel must target the MEMBER (member_99), whose id
        // differs from the group chat (42) — that is the whole point of the recorded sender id.
        let remote_chat_id = store
            .upsert_remote_chat(&qq_group("42"), Some("Group"))
            .await
            .unwrap();
        store
            .upsert_remote_peer(&qq_user("member_99"), Some("Alice"), None, None)
            .await
            .unwrap();
        save_reply_mapping(&store, remote_chat_id, 900, Some("member_99")).await;
        let service = TelegramControlService::new(store);

        let response = service
            .execute(TelegramControlServiceRequest::OpenRuleForReply {
                target: target(),
                reply_to_message_id: 900,
            })
            .await
            .unwrap();

        // The command path renders a NEW message (Reply), not an Edit of a menu.
        assert_eq!(response.mode, TelegramControlResponseMode::Reply);
        assert!(response.html.contains("Rule for 👤 Alice (member_99) @ qq"));
        // from_list=false: the footer is Close only — no `< Back` to a list never visited.
        let footer = response.buttons.last().unwrap();
        assert_eq!(footer.len(), 1);
        assert_eq!(footer[0].text, "Close");
        // The mutation callbacks carry from_list=false so the affordance stays stable on re-render.
        assert_eq!(
            response.buttons[0][0].callback,
            TelegramControlCallback::RuleToggle {
                effect: RuleToggleEffect::Filter,
                im_type: ImType::Qq,
                remote_id: "member_99".to_owned(),
                page: 0,
                keyword: None,
                from_list: false,
            }
        );
    }

    #[tokio::test]
    async fn open_rule_for_reply_falls_back_to_private_chat_peer_for_legacy_row() {
        let store = migrated_store().await;
        // A legacy row (no recorded sender) to a PRIVATE chat: the chat peer *is* the sender.
        let private = RemoteChatKey::new(
            Endpoint::new(ImType::Qq, "10001"),
            PeerType::User,
            "friend_1",
        );
        let remote_chat_id = store
            .upsert_remote_chat(&private, Some("Bob"))
            .await
            .unwrap();
        store
            .upsert_remote_peer(&qq_user("friend_1"), Some("Bob"), None, None)
            .await
            .unwrap();
        save_reply_mapping(&store, remote_chat_id, 901, None).await;
        let service = TelegramControlService::new(store);

        let response = service
            .execute(TelegramControlServiceRequest::OpenRuleForReply {
                target: target(),
                reply_to_message_id: 901,
            })
            .await
            .unwrap();

        assert!(response.html.contains("Rule for 👤 Bob (friend_1) @ qq"));
    }

    #[tokio::test]
    async fn open_rule_for_reply_falls_back_to_roster_for_legacy_group_row() {
        let store = migrated_store().await;
        // A legacy row (no recorded sender) to a GROUP: the member is unknowable, so fall back to the
        // searchable roster rather than guess the group itself.
        let remote_chat_id = store
            .upsert_remote_chat(&qq_group("42"), Some("Group"))
            .await
            .unwrap();
        save_reply_mapping(&store, remote_chat_id, 902, None).await;
        let service = TelegramControlService::new(store);

        let response = service
            .execute(TelegramControlServiceRequest::OpenRuleForReply {
                target: target(),
                reply_to_message_id: 902,
            })
            .await
            .unwrap();

        // The roster, not a panel — prefixed with a hint so the jump is explained (§4.1/§4.5).
        assert_eq!(
            response.html,
            "Couldn't resolve that message's sender — search the roster:\nRules:\nThere are no senders available"
        );
        assert!(!response.html.contains("Rule for"));
    }

    #[tokio::test]
    async fn open_rule_for_reply_falls_back_to_roster_when_no_mapping() {
        let store = migrated_store().await;
        let service = TelegramControlService::new(store);

        // Replying to a message with no mapping (non-bridged / Telegram-origin) opens the roster.
        let response = service
            .execute(TelegramControlServiceRequest::OpenRuleForReply {
                target: target(),
                reply_to_message_id: 12345,
            })
            .await
            .unwrap();

        assert_eq!(
            response.html,
            "Couldn't resolve that message's sender — search the roster:\nRules:\nThere are no senders available"
        );
    }

    #[tokio::test]
    async fn rule_open_renders_panel_for_sender_without_rule() {
        let store = migrated_store().await;
        store
            .upsert_remote_peer(&qq_user("u1"), Some("Alice"), None, None)
            .await
            .unwrap();
        let service = TelegramControlService::new(store);

        let response = service
            .execute_callback(
                target(),
                TelegramControlCallback::RuleOpen {
                    im_type: ImType::Qq,
                    remote_id: "u1".to_owned(),
                    page: 0,
                    keyword: None,
                },
            )
            .await
            .unwrap();

        assert_eq!(response.mode, TelegramControlResponseMode::Edit);
        assert!(response.html.contains("Rule for 👤 Alice (u1) @ qq"));
        assert!(response.html.contains("Current: no rules"));
        assert!(response.buttons[0][0].text.contains("Filter: off"));
        assert!(response.buttons[1][0].text.contains("Collapse: off"));
        // The rename row always offers the SET button (RuleRenamePrompt); with no name set there is
        // no ✕ clear and no "Clear all" row, so the panel is Filter / Collapse / Rename / Back+Close.
        assert_eq!(response.buttons[2][0].text, "✏️ Rename");
        assert_eq!(
            response.buttons[2][0].callback,
            TelegramControlCallback::RuleRenamePrompt {
                im_type: ImType::Qq,
                remote_id: "u1".to_owned(),
                page: 0,
                keyword: None,
                from_list: true,
            }
        );
        assert_eq!(response.buttons[2].len(), 1);
        let last = response.buttons.last().unwrap();
        assert_eq!(
            last[0].callback,
            TelegramControlCallback::RulePage {
                page: 0,
                keyword: None
            }
        );
        assert_eq!(last[1].callback, TelegramControlCallback::RuleClose);
        assert_eq!(response.buttons.len(), 4);
    }

    #[tokio::test]
    async fn rule_toggle_filter_persists_rebuilds_snapshot_and_reflects_in_panel() {
        let store = migrated_store().await;
        store
            .upsert_remote_peer(&qq_user("u1"), Some("Alice"), None, None)
            .await
            .unwrap();
        let snapshot = empty_sender_rule_snapshot();
        let service =
            TelegramControlService::new(store.clone()).with_rule_snapshot(snapshot.clone());

        // Toggle filter ON.
        let response = service
            .execute_callback(
                target(),
                TelegramControlCallback::RuleToggle {
                    effect: RuleToggleEffect::Filter,
                    im_type: ImType::Qq,
                    remote_id: "u1".to_owned(),
                    page: 0,
                    keyword: None,
                    from_list: true,
                },
            )
            .await
            .unwrap();

        assert_eq!(response.mode, TelegramControlResponseMode::Edit);
        assert!(response.html.contains("Current: 🚫 Filter"));
        assert!(response.buttons[0][0].text.contains("Filter: on"));
        let rule = store
            .remote_sender_rule(ImType::Qq, "u1")
            .await
            .unwrap()
            .unwrap();
        assert!(rule.filter);
        // The hot-path snapshot was rebuilt in place.
        assert_eq!(snapshot.load().len(), 1);

        // Toggle filter OFF → the now-empty row is deleted and the snapshot is cleared.
        service
            .execute_callback(
                target(),
                TelegramControlCallback::RuleToggle {
                    effect: RuleToggleEffect::Filter,
                    im_type: ImType::Qq,
                    remote_id: "u1".to_owned(),
                    page: 0,
                    keyword: None,
                    from_list: true,
                },
            )
            .await
            .unwrap();
        assert!(
            store
                .remote_sender_rule(ImType::Qq, "u1")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(snapshot.load().len(), 0);
    }

    #[tokio::test]
    async fn rule_clear_name_keeps_other_effects() {
        let store = migrated_store().await;
        store
            .upsert_remote_peer(&qq_user("u1"), Some("Alice"), None, None)
            .await
            .unwrap();
        store
            .upsert_remote_sender_rule(ImType::Qq, "u1", false, true, Some("X"))
            .await
            .unwrap();
        let service = TelegramControlService::new(store.clone());

        service
            .execute_callback(
                target(),
                TelegramControlCallback::RuleClearName {
                    im_type: ImType::Qq,
                    remote_id: "u1".to_owned(),
                    page: 0,
                    keyword: None,
                    from_list: true,
                },
            )
            .await
            .unwrap();

        let rule = store
            .remote_sender_rule(ImType::Qq, "u1")
            .await
            .unwrap()
            .unwrap();
        assert!(rule.collapse);
        assert!(rule.rename_name.is_none());
    }

    #[tokio::test]
    async fn rule_clear_all_deletes_rule_and_panel_shows_no_rules() {
        let store = migrated_store().await;
        store
            .upsert_remote_peer(&qq_user("u1"), Some("Alice"), None, None)
            .await
            .unwrap();
        store
            .upsert_remote_sender_rule(ImType::Qq, "u1", true, true, Some("X"))
            .await
            .unwrap();
        let snapshot = sender_rule_snapshot(load_sender_rule_set(&store).await.unwrap());
        let service =
            TelegramControlService::new(store.clone()).with_rule_snapshot(snapshot.clone());
        // Sanity: filter + collapse + rename expand to three engine rules before clearing.
        assert_eq!(snapshot.load().len(), 3);

        let response = service
            .execute_callback(
                target(),
                TelegramControlCallback::RuleClearAll {
                    im_type: ImType::Qq,
                    remote_id: "u1".to_owned(),
                    page: 0,
                    keyword: None,
                    from_list: true,
                },
            )
            .await
            .unwrap();

        assert!(
            store
                .remote_sender_rule(ImType::Qq, "u1")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(snapshot.load().len(), 0);
        assert!(response.html.contains("Current: no rules"));
    }

    #[tokio::test]
    async fn rule_close_edits_control_message() {
        let service = TelegramControlService::new(migrated_store().await);

        let response = service
            .execute_callback(target(), TelegramControlCallback::RuleClose)
            .await
            .unwrap();

        assert_eq!(response.mode, TelegramControlResponseMode::Edit);
        assert_eq!(response.html, "<del>Closed</del>");
    }

    fn rename_submit(text: &str, panel_message_id: Option<i32>) -> TelegramRenameSubmitInput {
        TelegramRenameSubmitInput {
            chat_id: -100,
            packed_type: 2,
            message_id: Some(42),
            topic_id: None,
            im_type: ImType::Qq,
            remote_id: "u1".to_owned(),
            text: text.to_owned(),
            panel_message_id,
            page: 0,
            keyword: None,
            from_list: true,
        }
    }

    #[tokio::test]
    async fn rule_rename_prompt_edits_panel_into_prompt_in_place_and_arms_capture() {
        let store = migrated_store().await;
        store
            .upsert_remote_peer(&qq_user("u1"), Some("Alice"), None, None)
            .await
            .unwrap();
        let pending = PendingRenameCache::default();
        let service = TelegramControlService::new(store).with_pending_rename_cache(pending.clone());

        let response = service
            .execute_callback(
                target(),
                TelegramControlCallback::RuleRenamePrompt {
                    im_type: ImType::Qq,
                    remote_id: "u1".to_owned(),
                    page: 0,
                    keyword: None,
                    from_list: true,
                },
            )
            .await
            .unwrap();

        // The panel message is edited IN PLACE into a focused prompt (not a fresh message).
        assert_eq!(response.mode, TelegramControlResponseMode::Edit);
        assert!(response.html.contains("Renaming Alice (u1)"));
        // The only control is Cancel, carrying the panel context so it can be restored.
        assert_eq!(
            response.buttons[0][0].callback,
            TelegramControlCallback::RuleRenameCancel {
                im_type: ImType::Qq,
                remote_id: "u1".to_owned(),
                page: 0,
                keyword: None,
                from_list: true,
            }
        );
        // The capture is armed for this admin chat, stashing the panel id (target() msg 42).
        assert_eq!(
            pending.take(-100),
            Some(crate::app::control::RenamePending {
                im_type: ImType::Qq,
                remote_id: "u1".to_owned(),
                panel_message_id: Some(42),
                page: 0,
                keyword: None,
                from_list: true,
            })
        );
    }

    #[tokio::test]
    async fn rule_rename_prompt_failure_does_not_arm_capture() {
        // An unmigrated store makes the prompt's reads fail before any prompt is rendered. The
        // capture must NOT be armed on that path: an invisible armed capture would eat the next
        // unrelated admin message as the new display name.
        let store = SqliteStore::in_memory().await.unwrap();
        let pending = PendingRenameCache::default();
        let service = TelegramControlService::new(store).with_pending_rename_cache(pending.clone());

        let result = service
            .execute_callback(
                target(),
                TelegramControlCallback::RuleRenamePrompt {
                    im_type: ImType::Qq,
                    remote_id: "u1".to_owned(),
                    page: 0,
                    keyword: None,
                    from_list: true,
                },
            )
            .await;

        assert!(result.is_err(), "the prompt must fail on a broken store");
        assert!(
            pending.is_empty(),
            "a failed prompt must not leave an armed capture behind"
        );
    }

    #[tokio::test]
    async fn rule_rename_cancel_restores_panel_and_drops_capture() {
        let store = migrated_store().await;
        store
            .upsert_remote_peer(&qq_user("u1"), Some("Alice"), None, None)
            .await
            .unwrap();
        let pending = PendingRenameCache::default();
        pending.put(
            -100,
            crate::app::control::RenamePending {
                im_type: ImType::Qq,
                remote_id: "u1".to_owned(),
                panel_message_id: Some(42),
                page: 0,
                keyword: None,
                from_list: true,
            },
        );
        let service = TelegramControlService::new(store).with_pending_rename_cache(pending.clone());

        let response = service
            .execute_callback(
                target(),
                TelegramControlCallback::RuleRenameCancel {
                    im_type: ImType::Qq,
                    remote_id: "u1".to_owned(),
                    page: 0,
                    keyword: None,
                    from_list: true,
                },
            )
            .await
            .unwrap();

        // Back to the panel in place, and the capture is dropped.
        assert_eq!(response.mode, TelegramControlResponseMode::Edit);
        assert!(response.html.contains("Rule for 👤 Alice (u1)"));
        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn rule_close_evicts_a_pending_rename() {
        let pending = PendingRenameCache::default();
        pending.put(
            -100,
            crate::app::control::RenamePending {
                im_type: ImType::Qq,
                remote_id: "u1".to_owned(),
                panel_message_id: Some(42),
                page: 0,
                keyword: None,
                from_list: true,
            },
        );
        let service = TelegramControlService::new(migrated_store().await)
            .with_pending_rename_cache(pending.clone());

        service
            .execute_callback(target(), TelegramControlCallback::RuleClose)
            .await
            .unwrap();

        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn submit_rename_edits_panel_in_place_keeping_other_effects_and_rebuilds_snapshot() {
        let store = migrated_store().await;
        store
            .upsert_remote_peer(&qq_user("u1"), Some("Alice"), None, None)
            .await
            .unwrap();
        // Pre-existing filter must survive the rename.
        store
            .upsert_remote_sender_rule(ImType::Qq, "u1", true, false, None)
            .await
            .unwrap();
        let snapshot = sender_rule_snapshot(load_sender_rule_set(&store).await.unwrap());
        let service =
            TelegramControlService::new(store.clone()).with_rule_snapshot(snapshot.clone());

        // panel_message_id Some(99): the captured name edits THAT message back into the panel.
        let response = service
            .submit_rename(rename_submit("  客服小张  ", Some(99)))
            .await
            .unwrap();

        assert_eq!(response.mode, TelegramControlResponseMode::Edit);
        assert_eq!(response.target.message_id, Some(99));
        // The re-rendered panel shows the new name (no separate "Renamed" message).
        assert!(response.html.contains("Rule for 👤 Alice (u1)"));
        assert!(response.html.contains("客服小张"));
        let rule = store
            .remote_sender_rule(ImType::Qq, "u1")
            .await
            .unwrap()
            .unwrap();
        assert!(rule.filter, "filter must be preserved");
        assert_eq!(rule.rename_name.as_deref(), Some("客服小张"));
        // filter + rename expand to two engine rules in the rebuilt snapshot.
        assert_eq!(snapshot.load().len(), 2);
    }

    #[tokio::test]
    async fn submit_rename_falls_back_to_reply_without_a_panel() {
        let store = migrated_store().await;
        store
            .upsert_remote_peer(&qq_user("u1"), Some("Alice"), None, None)
            .await
            .unwrap();
        let service = TelegramControlService::new(store.clone());

        // No panel id recorded (defensive path) → confirm via a fresh reply.
        let response = service
            .submit_rename(rename_submit("客服小张", None))
            .await
            .unwrap();

        assert_eq!(response.mode, TelegramControlResponseMode::Reply);
        assert!(response.html.contains("Renamed Alice (u1) → \"客服小张\""));
        assert_eq!(
            store
                .remote_sender_rule(ImType::Qq, "u1")
                .await
                .unwrap()
                .unwrap()
                .rename_name
                .as_deref(),
            Some("客服小张")
        );
    }

    #[tokio::test]
    async fn submit_rename_rejects_a_too_long_name_and_leaves_the_panel_unchanged() {
        let store = migrated_store().await;
        let service = TelegramControlService::new(store.clone());

        let response = service
            .submit_rename(rename_submit(
                &"x".repeat(super::RENAME_MAX_CHARS + 1),
                Some(99),
            ))
            .await
            .unwrap();

        // The panel is re-rendered in place with a warning; nothing is persisted.
        assert_eq!(response.mode, TelegramControlResponseMode::Edit);
        assert!(response.html.contains("too long"));
        assert!(response.html.contains("Rule for 👤"));
        assert!(
            store
                .remote_sender_rule(ImType::Qq, "u1")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn planner_and_service_request_shape_stay_separate() {
        let request = TelegramControlRequest::ArchiveList;
        let plan =
            TelegramControlPlanner.plan(crate::app::control::TelegramControlOutcome::Action(
                crate::app::control::TelegramControlAction {
                    target: target(),
                    raw: "/archive".to_owned(),
                    request,
                },
            ));

        assert_eq!(
            plan,
            TelegramControlPlan::Service(TelegramControlServiceRequest::ShowArchiveList {
                target: target()
            })
        );
    }
}
