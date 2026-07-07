use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

// tokio's Instant (a thin std wrapper in production) so the TTL runs on virtual time under
// `start_paused` tests — std::time::Instant cannot be advanced by the paused clock.
use tokio::time::Instant;

use crate::adapters::telegram::{TelegramCallbackInput, TelegramCommandInput};
use crate::app::control_service::escape_html;
use crate::domain::{ImType, RemoteChatId};
use crate::render::telegram::truncate_utf16;

/// Cap, in UTF-16 code units, on any fragment of operator input echoed back in usage text.
///
/// A command line is arbitrary user text: `/emoji verify <4000 digits>` echoes its argument, and
/// escaping can quadruple it (`<` becomes `&lt;`), so an unbounded echo sails past Telegram's
/// 4096-unit cap and the whole reply is rejected — answering a typo with SILENCE, which is the exact
/// failure mode this usage text exists to prevent. Long enough to show any real mistake in full.
const MAX_ECHOED_ARG_UTF16: usize = 64;

#[derive(Debug, Clone, Default)]
pub struct TelegramControlParser {
    bot_username: Option<String>,
}

impl TelegramControlParser {
    pub fn new(bot_username: Option<String>) -> Self {
        Self {
            bot_username: bot_username.map(normalize_bot_username),
        }
    }

    pub fn parse(&self, input: TelegramCommandInput) -> TelegramControlOutcome {
        let target = TelegramControlTarget::from_command(&input);
        let raw = input.command.trim().to_owned();
        let Some(command_line) = raw.strip_prefix('/') else {
            return TelegramControlOutcome::Ignored(TelegramControlIgnored::NotCommand {
                target,
                raw,
            });
        };
        let (head, rest) = split_command(command_line);
        let (name, bot_suffix) = split_bot_suffix(head);
        if let (Some(bot_suffix), Some(expected)) = (bot_suffix, self.bot_username.as_deref())
            && !bot_suffix.eq_ignore_ascii_case(expected)
        {
            return TelegramControlOutcome::Ignored(TelegramControlIgnored::ForOtherBot {
                target,
                command: name.to_owned(),
                bot_username: bot_suffix.to_owned(),
            });
        }

        let request = match name {
            "start" | "help" => TelegramControlRequest::Help,
            "status" => TelegramControlRequest::Status,
            "archive" => TelegramControlRequest::ArchiveList,
            "link" => TelegramControlRequest::LinkList {
                keyword: optional_text(rest),
            },
            "refresh" => TelegramControlRequest::RefreshEndpoint {
                endpoint: optional_text(rest),
            },
            "emoji" => emoji_request(rest),
            "rule" => TelegramControlRequest::RuleList {
                // Everything after `/rule` is a single roster search keyword (no sub-commands);
                // an empty argument opens the unfiltered roster (or, when a reply, the sender panel).
                keyword: optional_text(rest),
                reply_to_message_id: input.reply_to_message_id,
            },
            "cancel" => TelegramControlRequest::CancelRename,
            _ => TelegramControlRequest::Unknown {
                command: name.to_owned(),
                args: split_args(rest),
            },
        };

        TelegramControlOutcome::Action(TelegramControlAction {
            target,
            raw,
            request,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelegramControlOutcome {
    Action(TelegramControlAction),
    Ignored(TelegramControlIgnored),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramControlAction {
    pub target: TelegramControlTarget,
    pub raw: String,
    pub request: TelegramControlRequest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramControlTarget {
    pub chat_id: i64,
    pub packed_type: i32,
    pub message_id: Option<i32>,
    pub topic_id: Option<i32>,
}

impl TelegramControlTarget {
    pub fn from_command(input: &TelegramCommandInput) -> Self {
        Self {
            chat_id: input.chat_id,
            packed_type: input.packed_type,
            message_id: input.message_id,
            topic_id: input.topic_id,
        }
    }

    pub fn from_callback(input: &TelegramCallbackInput) -> Self {
        Self {
            chat_id: input.chat_id,
            packed_type: input.packed_type,
            message_id: input.message_id,
            topic_id: input.topic_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelegramControlRequest {
    Help,
    Status,
    ArchiveList,
    LinkList {
        keyword: Option<String>,
    },
    RefreshEndpoint {
        endpoint: Option<String>,
    },
    EmojiSets,
    /// `/emoji unseal <set_index>` — reopen a set closed to appends by a layout check.
    ///
    /// Clears `sealed_reason` / `sealed_at` and nothing else: it touches neither Telegram nor any
    /// slot row, and deliberately does NOT reset the set's append-failure counter, so "unsealed but
    /// still cannot append" stays visible.
    EmojiUnseal {
        set_index: i64,
    },
    /// `/emoji verify <set_index>` — compare ONE set's slot rows against Telegram's document order.
    ///
    /// Read-only and single-set by construction: it writes nothing, sends no mutating RPC, and has
    /// no sweep form. See [`TelegramControlServiceRequest::VerifyEmojiSet`].
    EmojiVerify {
        set_index: i64,
    },
    /// `/emoji <something we don't understand>` — renders usage instead of silently falling back to
    /// the set panel, so a typo is never mistaken for success.
    EmojiUsage {
        problem: String,
    },
    RuleList {
        keyword: Option<String>,
        /// The message `/rule` replied to, if any. With no keyword, a reply opens that message's
        /// sender panel directly; a keyword always takes precedence and searches the roster.
        reply_to_message_id: Option<i32>,
    },
    /// `/cancel` — abort an in-flight `/rule` rename capture. The actual eviction of the pending
    /// rename happens at ingress (any command drops it); this just renders the confirmation.
    CancelRename,
    Unknown {
        command: String,
        args: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelegramControlIgnored {
    NotCommand {
        target: TelegramControlTarget,
        raw: String,
    },
    ForOtherBot {
        target: TelegramControlTarget,
        command: String,
        bot_username: String,
    },
    CallbackNeedsRunner {
        target: TelegramControlTarget,
        data: String,
    },
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TelegramControlPlanner;

impl TelegramControlPlanner {
    pub fn plan(&self, outcome: TelegramControlOutcome) -> TelegramControlPlan {
        match outcome {
            TelegramControlOutcome::Action(action) => self.action(action),
            TelegramControlOutcome::Ignored(ignored) => TelegramControlPlan::Ignored(ignored),
        }
    }

    fn action(&self, action: TelegramControlAction) -> TelegramControlPlan {
        let target = action.target;
        match action.request {
            TelegramControlRequest::Help => TelegramControlPlan::Respond(help_response(target)),
            TelegramControlRequest::Status => {
                TelegramControlPlan::Service(TelegramControlServiceRequest::ShowStatus { target })
            }
            TelegramControlRequest::ArchiveList => {
                TelegramControlPlan::Service(TelegramControlServiceRequest::ShowArchiveList {
                    target,
                })
            }
            TelegramControlRequest::LinkList { keyword } => {
                TelegramControlPlan::Service(TelegramControlServiceRequest::ShowLinkList {
                    target,
                    keyword,
                    page: 0,
                })
            }
            TelegramControlRequest::RefreshEndpoint { endpoint } => {
                match endpoint {
                    Some(endpoint) => TelegramControlPlan::Service(
                        TelegramControlServiceRequest::RefreshEndpoint { target, endpoint },
                    ),
                    None => TelegramControlPlan::Service(
                        TelegramControlServiceRequest::ShowRefreshEndpointList { target },
                    ),
                }
            }
            TelegramControlRequest::EmojiSets => {
                TelegramControlPlan::Service(TelegramControlServiceRequest::ShowEmojiSets {
                    target,
                })
            }
            TelegramControlRequest::EmojiUnseal { set_index } => {
                TelegramControlPlan::Service(TelegramControlServiceRequest::UnsealEmojiSet {
                    target,
                    set_index,
                })
            }
            TelegramControlRequest::EmojiVerify { set_index } => {
                TelegramControlPlan::Service(TelegramControlServiceRequest::VerifyEmojiSet {
                    target,
                    set_index,
                })
            }
            TelegramControlRequest::EmojiUsage { problem } => {
                TelegramControlPlan::Respond(TelegramControlResponse::html(
                    target,
                    TelegramControlResponseMode::Reply,
                    format!(
                        "<b>{problem}</b>\n\nUsage:\n<code>/emoji</code> — list sets\n\
                         <code>/emoji unseal &lt;set_index&gt;</code> — reopen a sealed set\n\
                         <code>/emoji verify &lt;set_index&gt;</code> — compare one set against \
                         Telegram (read-only)"
                    ),
                ))
            }
            TelegramControlRequest::RuleList {
                keyword,
                reply_to_message_id,
            } => match (keyword, reply_to_message_id) {
                // A keyword always searches the roster, even when the command is also a reply.
                (Some(keyword), _) => {
                    TelegramControlPlan::Service(TelegramControlServiceRequest::ShowRuleList {
                        target,
                        keyword: Some(keyword),
                        page: 0,
                    })
                }
                // No keyword + a reply: jump straight to the replied-to message's sender panel.
                (None, Some(reply_to_message_id)) => {
                    TelegramControlPlan::Service(TelegramControlServiceRequest::OpenRuleForReply {
                        target,
                        reply_to_message_id,
                    })
                }
                // Bare `/rule`: the full roster.
                (None, None) => {
                    TelegramControlPlan::Service(TelegramControlServiceRequest::ShowRuleList {
                        target,
                        keyword: None,
                        page: 0,
                    })
                }
            },
            TelegramControlRequest::CancelRename => {
                TelegramControlPlan::Respond(TelegramControlResponse::html(
                    target,
                    TelegramControlResponseMode::Reply,
                    "<del>Cancelled</del>",
                ))
            }
            TelegramControlRequest::Unknown { command, .. } => {
                TelegramControlPlan::Respond(TelegramControlResponse::html(
                    target,
                    TelegramControlResponseMode::Reply,
                    format!("<b>Command not supported: /{command}</b>"),
                ))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelegramControlPlan {
    Respond(TelegramControlResponse),
    Service(TelegramControlServiceRequest),
    Ignored(TelegramControlIgnored),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelegramControlServiceRequest {
    ShowStatus {
        target: TelegramControlTarget,
    },
    ShowArchiveList {
        target: TelegramControlTarget,
    },
    ShowLinkList {
        target: TelegramControlTarget,
        keyword: Option<String>,
        page: u64,
    },
    ShowRefreshEndpointList {
        target: TelegramControlTarget,
    },
    ShowEmojiSets {
        target: TelegramControlTarget,
    },
    /// Reopen a sealed custom-emoji set, then re-render the set panel so the operator sees the new
    /// state. `set_index` is the pool position (`custom_emoji_set.set_index`), not the row id.
    UnsealEmojiSet {
        target: TelegramControlTarget,
        set_index: i64,
    },
    /// Read-only reconciliation of ONE custom-emoji set against Telegram, keyed by pool position.
    ///
    /// Single-set is a hard constraint, not a convenience: this lane is a single FIFO consumer and
    /// the `getStickerSet` behind it runs under a 600s x 5 flood budget, so a per-set sweep could
    /// hold the control channel for tens of minutes and starve every command queued behind it.
    VerifyEmojiSet {
        target: TelegramControlTarget,
        set_index: i64,
    },
    ShowRuleList {
        target: TelegramControlTarget,
        keyword: Option<String>,
        page: u64,
    },
    /// `/rule` sent as a reply to a bridged message: resolve the replied-to message's sender and open
    /// its panel directly (falling back to the roster list when the sender can't be resolved).
    OpenRuleForReply {
        target: TelegramControlTarget,
        reply_to_message_id: i32,
    },
    RefreshEndpoint {
        target: TelegramControlTarget,
        endpoint: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramControlResponse {
    pub target: TelegramControlTarget,
    pub mode: TelegramControlResponseMode,
    pub html: String,
    pub buttons: Vec<Vec<TelegramControlButton>>,
}

impl TelegramControlResponse {
    pub fn html(
        target: TelegramControlTarget,
        mode: TelegramControlResponseMode,
        html: impl Into<String>,
    ) -> Self {
        Self {
            target,
            mode,
            html: html.into(),
            buttons: Vec::new(),
        }
    }

    pub fn with_buttons(mut self, buttons: Vec<Vec<TelegramControlButton>>) -> Self {
        self.buttons = buttons;
        self
    }

    pub fn with_mode(mut self, mode: TelegramControlResponseMode) -> Self {
        self.mode = mode;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelegramControlResponseMode {
    Reply,
    Edit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramControlButton {
    pub text: String,
    pub callback: TelegramControlCallback,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TelegramControlCallback {
    ArchiveCreate {
        endpoint: String,
    },
    ArchiveDelete {
        archive_id: i64,
    },
    LinkCreate {
        remote_chat_id: RemoteChatId,
        page: u64,
        keyword: Option<String>,
    },
    LinkDelete {
        link_id: i64,
        page: u64,
        keyword: Option<String>,
    },
    LinkPage {
        page: u64,
        keyword: Option<String>,
    },
    RefreshEndpoint {
        endpoint: String,
    },
    EmojiPurgeAll,
    EmojiDeleteSet {
        set_id: i64,
    },
    /// Paginate the `/rule` roster list (mirrors [`Self::LinkPage`]).
    RulePage {
        page: u64,
        keyword: Option<String>,
    },
    /// Open a single sender's rule panel from the roster list. The sender is always a user, keyed
    /// by `(im_type, remote_id)`; `page`/`keyword` are carried so the panel's `< Back` returns to
    /// the same list page.
    RuleOpen {
        im_type: ImType,
        remote_id: String,
        page: u64,
        keyword: Option<String>,
    },
    /// Flip one independent effect (filter or collapse) for a sender, then re-render the panel.
    /// `from_list` carries whether this panel was reached from the roster (shows `< Back`) or from a
    /// reply (Close only), so the affordance stays stable across re-renders.
    RuleToggle {
        effect: RuleToggleEffect,
        im_type: ImType,
        remote_id: String,
        page: u64,
        keyword: Option<String>,
        from_list: bool,
    },
    /// Arm a rename for a sender: record a pending rename for the admin chat (keyed by chat_id alone —
    /// see [`PendingRenameCache`]) and edit the panel in place into a focused input prompt. The next
    /// plain-text admin message in that chat becomes the new name (captured at ingress so it never
    /// relays). Carries the panel render context so the panel can be restored after capture (or by Cancel).
    RuleRenamePrompt {
        im_type: ImType,
        remote_id: String,
        page: u64,
        keyword: Option<String>,
        from_list: bool,
    },
    /// Abort an in-flight rename from the in-place prompt: drop the pending capture and re-render the
    /// panel. Self-contained (carries its own context) so it works even after a `/cancel`.
    RuleRenameCancel {
        im_type: ImType,
        remote_id: String,
        page: u64,
        keyword: Option<String>,
        from_list: bool,
    },
    /// Clear only the sender's rename (leaving filter/collapse intact), then re-render the panel.
    RuleClearName {
        im_type: ImType,
        remote_id: String,
        page: u64,
        keyword: Option<String>,
        from_list: bool,
    },
    /// Drop the sender's rule row entirely (all three effects), then re-render the panel.
    RuleClearAll {
        im_type: ImType,
        remote_id: String,
        page: u64,
        keyword: Option<String>,
        from_list: bool,
    },
    /// Close the rule panel (terminal). Distinct from [`Self::Cancel`] so closing the panel can also
    /// evict a pending rename here without touching the button wiring.
    RuleClose,
    Cancel,
}

/// Which independent effect a [`TelegramControlCallback::RuleToggle`] flips. Filter and collapse are
/// the two boolean toggles wired in the panel; rename is set via its own flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuleToggleEffect {
    Filter,
    Collapse,
}

const CALLBACK_TTL_SECS: u64 = 30 * 60;

#[derive(Debug, Clone, Default)]
pub struct TelegramControlCallbackCache {
    callbacks: Arc<Mutex<HashMap<String, (Instant, TelegramControlCallback)>>>,
    next_id: Arc<AtomicU64>,
}

impl TelegramControlCallbackCache {
    pub fn put(&self, callback: TelegramControlCallback) -> String {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut hasher = DefaultHasher::new();
        id.hash(&mut hasher);
        callback.hash(&mut hasher);
        let token = format!("tc{id:x}{:x}", hasher.finish());
        let now = Instant::now();
        let mut map = self
            .callbacks
            .lock()
            .expect("callback cache mutex should not be poisoned");
        let ttl = std::time::Duration::from_secs(CALLBACK_TTL_SECS);
        map.retain(|_, (created, _)| now.duration_since(*created) < ttl);
        map.insert(token.clone(), (now, callback));
        token
    }

    pub fn take(&self, token: &str) -> Option<TelegramControlCallback> {
        let mut map = self
            .callbacks
            .lock()
            .expect("callback cache mutex should not be poisoned");
        let (created, callback) = map.remove(token)?;
        let ttl = std::time::Duration::from_secs(CALLBACK_TTL_SECS);
        if Instant::now().duration_since(created) >= ttl {
            return None;
        }
        Some(callback)
    }

    pub fn len(&self) -> usize {
        self.callbacks
            .lock()
            .expect("callback cache mutex should not be poisoned")
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The pending `/rule` rename for one admin chat: the sender whose display name the NEXT plain-text
/// message in that chat will set, plus the panel's render context so the captured name can be applied
/// and the panel edited back in place (no extra messages).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenamePending {
    pub im_type: ImType,
    pub remote_id: String,
    /// The rule panel's message id, so the capture can edit it back in place. `None` only if the
    /// arming callback somehow carried no message id (then we fall back to a fresh reply).
    pub panel_message_id: Option<i32>,
    /// The roster page/keyword/from_list the panel was opened with, restored on the re-rendered
    /// panel so `< Back` (and pagination) still point where the admin came from.
    pub page: u64,
    pub keyword: Option<String>,
    pub from_list: bool,
}

/// Per-admin-chat capture state for `/rule` renames, mirroring [`TelegramControlCallbackCache`]
/// (in-memory `Arc<Mutex<…>>`, 30-minute TTL, no restart recovery). Keyed by `chat_id` alone: the
/// grammers ingress consumes it ([`Self::take`]) to turn the next plain-text message in that chat into
/// a rename (so the name never relays) and drops it ([`Self::evict`]) when a command arrives instead;
/// the control service records it ([`Self::put`]) on the panel's Rename button and drops it on Close.
///
/// Keyed by chat (not chat+topic) on purpose: a callback query carries no topic, so an arm from the
/// panel and the capture of the typed message cannot be topic-matched (a forum-topic arm-vs-capture
/// mismatch would miss and — worse — let the typed name relay). The accepted edge is that, in a forum
/// admin chat, a rename armed in one topic is satisfied by the next admin text in ANY topic of that
/// chat; it is still privacy-safe (the text is consumed, never relayed) and recoverable (Cancel).
#[derive(Debug, Clone, Default)]
pub struct PendingRenameCache {
    pending: Arc<Mutex<HashMap<i64, (Instant, RenamePending)>>>,
}

impl PendingRenameCache {
    fn ttl() -> std::time::Duration {
        std::time::Duration::from_secs(CALLBACK_TTL_SECS)
    }

    /// Arm (or replace) the pending rename for `chat_id`, pruning expired entries so the map stays
    /// bounded by the TTL window.
    pub fn put(&self, chat_id: i64, pending: RenamePending) {
        let now = Instant::now();
        let mut map = self.lock();
        map.retain(|_, (created, _)| now.duration_since(*created) < Self::ttl());
        map.insert(chat_id, (now, pending));
    }

    /// Consume the pending rename for `chat_id`, returning `None` when absent or expired.
    pub fn take(&self, chat_id: i64) -> Option<RenamePending> {
        let (created, pending) = self.lock().remove(&chat_id)?;
        (Instant::now().duration_since(created) < Self::ttl()).then_some(pending)
    }

    /// Drop any pending rename for `chat_id`, returning whether an unexpired one was present.
    pub fn evict(&self, chat_id: i64) -> bool {
        match self.lock().remove(&chat_id) {
            Some((created, _)) => Instant::now().duration_since(created) < Self::ttl(),
            None => false,
        }
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<i64, (Instant, RenamePending)>> {
        self.pending
            .lock()
            .expect("pending rename cache mutex should not be poisoned")
    }
}

fn help_response(target: TelegramControlTarget) -> TelegramControlResponse {
    TelegramControlResponse::html(
        target,
        TelegramControlResponseMode::Reply,
        "help - Show command list.\n\
         status - Show bridge status.\n\
         link - Manage remote chat link.\n\
         archive - Archive remote chat.\n\
         refresh - Refresh OneBot profile/avatar cache.\n\
         emoji - Manage/verify/cleanup custom emoji sticker sets.\n\
         rule - Manage remote sender rules (filter/collapse/rename).",
    )
}

fn normalize_bot_username(username: String) -> String {
    username.trim_start_matches('@').to_owned()
}

fn split_command(command_line: &str) -> (&str, &str) {
    match command_line.find(char::is_whitespace) {
        Some(index) => (&command_line[..index], command_line[index..].trim()),
        None => (command_line, ""),
    }
}

fn split_bot_suffix(command: &str) -> (&str, Option<&str>) {
    match command.split_once('@') {
        Some((name, bot)) => (name, Some(bot)),
        None => (command, None),
    }
}

/// Parses `/emoji` and its sub-commands.
///
/// Bare `/emoji` keeps opening the set panel — that is the long-standing behaviour and the only
/// form most operators ever type. Sub-commands are additive.
///
/// Misuse is resolved HERE rather than in the service so the usage text is unit-testable without
/// standing up a control service, and so a typo can never be silently swallowed into "show the
/// panel".
fn emoji_request(rest: &str) -> TelegramControlRequest {
    let mut args = rest.split_whitespace();
    let Some(subcommand) = args.next() else {
        return TelegramControlRequest::EmojiSets;
    };

    // Both sub-commands take exactly one set index, so they share one arm and one set of misuse
    // messages — a second hand-rolled copy is how one of them ends up silently falling back to the
    // panel while the other does not.
    //
    // The echoed fragments are raw operator input and this text is rendered in HTML parse mode, so
    // they MUST be escaped: an unescaped `<` makes Telegram reject the whole reply with "can't
    // parse entities", turning a typo into silence instead of usage text.
    //
    // And they must be BOUNDED for the same reason, one step further out: a 4000-character argument
    // is just as rejected as an unparseable one. Every echo below goes through `echoed`, which
    // truncates BEFORE escaping so a cut can never land inside an `&lt;` entity.
    let build: fn(i64) -> TelegramControlRequest = if subcommand.eq_ignore_ascii_case("unseal") {
        |set_index| TelegramControlRequest::EmojiUnseal { set_index }
    } else if subcommand.eq_ignore_ascii_case("verify") {
        |set_index| TelegramControlRequest::EmojiVerify { set_index }
    } else {
        return TelegramControlRequest::EmojiUsage {
            problem: format!("unknown sub-command <code>{}</code>", echoed(subcommand)),
        };
    };
    // Matched case-insensitively above, so this is one of the two literals — no escaping needed.
    let name = subcommand.to_ascii_lowercase();

    let Some(raw_index) = args.next() else {
        return TelegramControlRequest::EmojiUsage {
            problem: format!("<code>{name}</code> needs a set index"),
        };
    };
    // Trailing junk is a TYPO, not decoration to ignore. `/emoji unseal 7 typo` almost certainly
    // means the operator mistyped something they expected to matter, and silently unsealing set 7
    // reports success for a command they did not write — the same "looks like it worked" failure
    // mode as falling back to the panel on an unknown sub-command.
    if let Some(extra) = args.next() {
        return TelegramControlRequest::EmojiUsage {
            problem: format!(
                "<code>{name}</code> takes exactly one set index, but got \
                 <code>{}</code> after it",
                echoed(extra),
            ),
        };
    }

    match raw_index.parse::<i64>() {
        // A set index is a position in the pool, never negative; rejecting it here keeps the
        // service from having to defend against one.
        Ok(set_index) if set_index >= 0 => build(set_index),
        _ => TelegramControlRequest::EmojiUsage {
            problem: format!("<code>{}</code> is not a set index", echoed(raw_index)),
        },
    }
}

/// Bounds and escapes one fragment of operator input for an HTML-parse-mode reply.
///
/// Truncation comes FIRST: escaping expands (`<` becomes four units), so truncating afterwards could
/// cut an entity in half and get the reply rejected — the very outcome the bound exists to avoid.
fn echoed(fragment: &str) -> String {
    escape_html(&truncate_utf16(fragment, MAX_ECHOED_ARG_UTF16))
}

fn optional_text(text: &str) -> Option<String> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn split_args(text: &str) -> Vec<String> {
    text.split_whitespace().map(ToOwned::to_owned).collect()
}

#[cfg(test)]
mod tests {
    use super::{
        PendingRenameCache, RenamePending, TelegramControlAction, TelegramControlCallback,
        TelegramControlCallbackCache, TelegramControlIgnored, TelegramControlOutcome,
        TelegramControlParser, TelegramControlPlan, TelegramControlPlanner, TelegramControlRequest,
        TelegramControlResponse, TelegramControlResponseMode, TelegramControlServiceRequest,
        TelegramControlTarget,
    };
    use crate::adapters::telegram::TelegramCommandInput;
    use crate::domain::ImType;
    use crate::render::telegram::{TELEGRAM_TEXT_LIMIT_UTF16, utf16_len};

    fn input(command: &str) -> TelegramCommandInput {
        TelegramCommandInput {
            chat_id: -100,
            packed_type: 2,
            message_id: Some(42),
            topic_id: Some(7),
            reply_to_message_id: None,
            command: command.to_owned(),
        }
    }

    fn target() -> TelegramControlTarget {
        TelegramControlTarget {
            chat_id: -100,
            packed_type: 2,
            message_id: Some(42),
            topic_id: Some(7),
        }
    }

    #[test]
    fn parses_link_keyword_command() {
        let outcome = TelegramControlParser::default().parse(input("/link project group"));

        assert_eq!(
            outcome,
            TelegramControlOutcome::Action(TelegramControlAction {
                target: target(),
                raw: "/link project group".to_owned(),
                request: TelegramControlRequest::LinkList {
                    keyword: Some("project group".to_owned())
                }
            })
        );
    }

    #[test]
    fn parses_status_archive_and_help_commands() {
        let parser = TelegramControlParser::default();

        assert_eq!(
            parser.parse(input("/status")),
            TelegramControlOutcome::Action(TelegramControlAction {
                target: target(),
                raw: "/status".to_owned(),
                request: TelegramControlRequest::Status
            })
        );
        assert_eq!(
            parser.parse(input("/archive")),
            TelegramControlOutcome::Action(TelegramControlAction {
                target: target(),
                raw: "/archive".to_owned(),
                request: TelegramControlRequest::ArchiveList
            })
        );
        assert_eq!(
            parser.parse(input("/start")),
            TelegramControlOutcome::Action(TelegramControlAction {
                target: target(),
                raw: "/start".to_owned(),
                request: TelegramControlRequest::Help
            })
        );
    }

    #[test]
    fn parses_refresh_endpoint_command() {
        let outcome = TelegramControlParser::default().parse(input("/refresh qq:10001"));

        assert_eq!(
            outcome,
            TelegramControlOutcome::Action(TelegramControlAction {
                target: target(),
                raw: "/refresh qq:10001".to_owned(),
                request: TelegramControlRequest::RefreshEndpoint {
                    endpoint: Some("qq:10001".to_owned())
                }
            })
        );
    }

    #[test]
    fn parses_emoji_command() {
        let outcome = TelegramControlParser::default().parse(input("/emoji"));

        assert_eq!(
            outcome,
            TelegramControlOutcome::Action(TelegramControlAction {
                target: target(),
                raw: "/emoji".to_owned(),
                request: TelegramControlRequest::EmojiSets,
            })
        );
    }

    #[test]
    fn planner_routes_emoji_to_service_request() {
        let outcome = TelegramControlParser::default().parse(input("/emoji"));
        let plan = TelegramControlPlanner.plan(outcome);

        assert_eq!(
            plan,
            TelegramControlPlan::Service(TelegramControlServiceRequest::ShowEmojiSets {
                target: target(),
            })
        );
    }

    fn emoji_request(command: &str) -> TelegramControlRequest {
        match TelegramControlParser::default().parse(input(command)) {
            TelegramControlOutcome::Action(action) => action.request,
            other => panic!("expected an action for {command:?}, got {other:?}"),
        }
    }

    #[test]
    fn parses_emoji_unseal_with_a_set_index() {
        assert_eq!(
            emoji_request("/emoji unseal 7"),
            TelegramControlRequest::EmojiUnseal { set_index: 7 }
        );
        // The sub-command is matched case-insensitively, like the command name itself.
        assert_eq!(
            emoji_request("/emoji UNSEAL 0"),
            TelegramControlRequest::EmojiUnseal { set_index: 0 }
        );
    }

    #[test]
    fn parses_emoji_verify_with_a_set_index() {
        assert_eq!(
            emoji_request("/emoji verify 7"),
            TelegramControlRequest::EmojiVerify { set_index: 7 }
        );
        assert_eq!(
            emoji_request("/emoji VERIFY 0"),
            TelegramControlRequest::EmojiVerify { set_index: 0 }
        );
    }

    /// Every misuse must produce usage text, never a silent fall back to the set panel — a typo that
    /// renders "here are your sets" reads as success and hides that nothing was unsealed.
    ///
    /// Both sub-commands are listed: they share one parsing arm, and a regression that loosened only
    /// the newer one would otherwise go unnoticed.
    #[test]
    fn emoji_misuse_renders_usage_instead_of_falling_back_to_the_panel() {
        for command in [
            "/emoji unseal",        // missing index
            "/emoji unseal abc",    // not a number
            "/emoji unseal -1",     // a set index is never negative
            "/emoji reseal 7",      // unknown sub-command
            "/emoji unseal 7 typo", // trailing junk: the operator meant something we did not parse
            "/emoji unseal 7 8",    // two indices — which one did they mean?
            "/emoji verify",        // missing index
            "/emoji verify abc",    // not a number
            "/emoji verify -1",     // a set index is never negative
            "/emoji verify 7 typo", // trailing junk
            "/emoji verify 7 8",    // two indices
            "/emoji verify all",    // there is deliberately NO sweep form
        ] {
            assert!(
                matches!(
                    emoji_request(command),
                    TelegramControlRequest::EmojiUsage { .. }
                ),
                "{command:?} must render usage",
            );
        }
    }

    /// The usage text echoes raw operator input into an HTML-parse-mode reply, so it has to be
    /// escaped. Unescaped, Telegram rejects the whole message with "can't parse entities" and the
    /// operator gets NO answer — a typo would look like the bot ignoring them.
    #[test]
    fn emoji_usage_escapes_the_input_it_echoes_back() {
        let TelegramControlRequest::EmojiUsage { problem } = emoji_request("/emoji <b>oops") else {
            panic!("an unknown sub-command must render usage");
        };
        assert!(problem.contains("&lt;b&gt;oops"), "{problem}");
        assert!(!problem.contains("<b>oops"), "{problem}");

        let TelegramControlRequest::EmojiUsage { problem } = emoji_request("/emoji unseal <i>7")
        else {
            panic!("a non-numeric index must render usage");
        };
        assert!(problem.contains("&lt;i&gt;7"), "{problem}");
        assert!(!problem.contains("<i>7"), "{problem}");
    }

    /// Escaping the echo is not enough: a command line is arbitrary user text, and a reply over
    /// Telegram's 4096 UTF-16 cap is rejected outright. An operator who typos a long argument would
    /// then get SILENCE — the exact failure this usage text exists to replace, reached by a
    /// different route.
    ///
    /// Every echoing position is covered, and each one twice: once with a long argument, once with
    /// input made entirely of `<`, because escaping quadruples that and a bound applied after
    /// escaping would still overflow.
    ///
    /// `unseal` is covered alongside `verify` deliberately — they share one parsing arm, and this
    /// bug predates `verify`.
    #[test]
    fn emoji_usage_bounds_the_input_it_echoes_back() {
        let long_digits = "9".repeat(4082);
        let long_markup = "<".repeat(4000);
        for command in [
            // The index position, on both sub-commands.
            format!("/emoji verify {long_digits}"),
            format!("/emoji unseal {long_digits}"),
            format!("/emoji verify {long_markup}"),
            // The trailing-junk position.
            format!("/emoji unseal 7 {long_digits}"),
            format!("/emoji verify 7 {long_markup}"),
            // The sub-command position.
            format!("/emoji {long_markup}"),
            format!("/emoji {long_digits}"),
        ] {
            let plan = TelegramControlPlanner
                .plan(TelegramControlParser::default().parse(input(&command)));
            let TelegramControlPlan::Respond(response) = plan else {
                panic!("expected usage text for a {} unit command", command.len());
            };
            assert!(
                utf16_len(&response.html) <= TELEGRAM_TEXT_LIMIT_UTF16,
                "usage reply is {} UTF-16 units for a {} byte command",
                utf16_len(&response.html),
                command.len(),
            );
            // Bounded, but still an ANSWER: the usage text itself must survive the truncation.
            assert!(response.html.contains("Usage:"), "{}", response.html);
        }
    }

    #[test]
    fn bare_emoji_still_opens_the_set_panel() {
        assert_eq!(emoji_request("/emoji"), TelegramControlRequest::EmojiSets);
        assert_eq!(
            emoji_request("/emoji   "),
            TelegramControlRequest::EmojiSets
        );
    }

    #[test]
    fn planner_routes_emoji_unseal_to_its_service_request() {
        let outcome = TelegramControlParser::default().parse(input("/emoji unseal 7"));

        assert_eq!(
            TelegramControlPlanner.plan(outcome),
            TelegramControlPlan::Service(TelegramControlServiceRequest::UnsealEmojiSet {
                target: target(),
                set_index: 7,
            })
        );
    }

    #[test]
    fn planner_routes_emoji_verify_to_its_service_request() {
        let outcome = TelegramControlParser::default().parse(input("/emoji verify 7"));

        assert_eq!(
            TelegramControlPlanner.plan(outcome),
            TelegramControlPlan::Service(TelegramControlServiceRequest::VerifyEmojiSet {
                target: target(),
                set_index: 7,
            })
        );
    }

    #[test]
    fn planner_answers_emoji_misuse_without_reaching_the_service() {
        let outcome = TelegramControlParser::default().parse(input("/emoji unseal abc"));

        let plan = TelegramControlPlanner.plan(outcome);
        let TelegramControlPlan::Respond(response) = plan else {
            panic!("misuse must be answered directly, not routed to the service: {plan:?}");
        };
        assert!(response.html.contains("not a set index"));
        assert!(response.html.contains("/emoji unseal"));
        assert!(response.html.contains("/emoji verify"));
    }

    #[test]
    fn parses_rule_keyword_command() {
        let outcome = TelegramControlParser::default().parse(input("/rule 张三"));

        assert_eq!(
            outcome,
            TelegramControlOutcome::Action(TelegramControlAction {
                target: target(),
                raw: "/rule 张三".to_owned(),
                request: TelegramControlRequest::RuleList {
                    keyword: Some("张三".to_owned()),
                    reply_to_message_id: None,
                }
            })
        );
    }

    #[test]
    fn planner_routes_rule_to_service_request_with_first_page() {
        let outcome = TelegramControlParser::default().parse(input("/rule"));
        let plan = TelegramControlPlanner.plan(outcome);

        assert_eq!(
            plan,
            TelegramControlPlan::Service(TelegramControlServiceRequest::ShowRuleList {
                target: target(),
                keyword: None,
                page: 0,
            })
        );
    }

    fn input_reply(command: &str, reply_to_message_id: i32) -> TelegramCommandInput {
        TelegramCommandInput {
            reply_to_message_id: Some(reply_to_message_id),
            ..input(command)
        }
    }

    #[test]
    fn parses_rule_reply_carries_reply_target() {
        let outcome = TelegramControlParser::default().parse(input_reply("/rule", 555));

        assert_eq!(
            outcome,
            TelegramControlOutcome::Action(TelegramControlAction {
                target: target(),
                raw: "/rule".to_owned(),
                request: TelegramControlRequest::RuleList {
                    keyword: None,
                    reply_to_message_id: Some(555),
                }
            })
        );
    }

    #[test]
    fn planner_routes_bare_rule_reply_to_open_for_reply() {
        let outcome = TelegramControlParser::default().parse(input_reply("/rule", 555));
        let plan = TelegramControlPlanner.plan(outcome);

        assert_eq!(
            plan,
            TelegramControlPlan::Service(TelegramControlServiceRequest::OpenRuleForReply {
                target: target(),
                reply_to_message_id: 555,
            })
        );
    }

    #[test]
    fn planner_keyword_wins_over_reply_for_rule() {
        // A keyword always searches the roster, even when the command is also a reply.
        let outcome = TelegramControlParser::default().parse(input_reply("/rule 张三", 555));
        let plan = TelegramControlPlanner.plan(outcome);

        assert_eq!(
            plan,
            TelegramControlPlan::Service(TelegramControlServiceRequest::ShowRuleList {
                target: target(),
                keyword: Some("张三".to_owned()),
                page: 0,
            })
        );
    }

    #[test]
    fn planner_renders_cancel_as_struck_through_reply() {
        let outcome = TelegramControlParser::default().parse(input("/cancel"));
        let plan = TelegramControlPlanner.plan(outcome);

        assert_eq!(
            plan,
            TelegramControlPlan::Respond(TelegramControlResponse::html(
                target(),
                TelegramControlResponseMode::Reply,
                "<del>Cancelled</del>",
            ))
        );
    }

    #[test]
    fn pending_rename_cache_put_then_take_roundtrips_once() {
        let cache = PendingRenameCache::default();
        let pending = RenamePending {
            im_type: ImType::Qq,
            remote_id: "u1".to_owned(),
            panel_message_id: Some(900),
            page: 0,
            keyword: None,
            from_list: true,
        };
        cache.put(-100, pending.clone());

        assert_eq!(cache.len(), 1);
        assert_eq!(cache.take(-100), Some(pending));
        // Consumed: a second take is empty, and a different chat was never armed.
        assert!(cache.take(-100).is_none());
        assert!(cache.take(-200).is_none());
    }

    #[test]
    fn pending_rename_cache_evict_reports_presence_and_clears() {
        let cache = PendingRenameCache::default();
        cache.put(
            -100,
            RenamePending {
                im_type: ImType::WeChat,
                remote_id: "wxid".to_owned(),
                panel_message_id: Some(900),
                page: 0,
                keyword: None,
                from_list: true,
            },
        );

        assert!(cache.evict(-100));
        assert!(cache.is_empty());
        // Evicting an unarmed chat reports nothing was pending.
        assert!(!cache.evict(-100));
    }

    #[tokio::test(start_paused = true)]
    async fn pending_rename_cache_expires_after_the_ttl() {
        let cache = PendingRenameCache::default();
        cache.put(
            -100,
            RenamePending {
                im_type: ImType::Qq,
                remote_id: "u1".to_owned(),
                panel_message_id: Some(900),
                page: 0,
                keyword: None,
                from_list: true,
            },
        );

        tokio::time::advance(std::time::Duration::from_secs(super::CALLBACK_TTL_SECS + 1)).await;

        // After the TTL the next message is no longer captured as a rename (it relays normally).
        assert!(cache.take(-100).is_none());
    }

    #[test]
    fn strips_matching_bot_suffix() {
        let outcome = TelegramControlParser::new(Some("@TelePorterBot".to_owned()))
            .parse(input("/link@teleporterbot Alice"));

        assert_eq!(
            outcome,
            TelegramControlOutcome::Action(TelegramControlAction {
                target: target(),
                raw: "/link@teleporterbot Alice".to_owned(),
                request: TelegramControlRequest::LinkList {
                    keyword: Some("Alice".to_owned())
                }
            })
        );
    }

    #[test]
    fn ignores_command_for_other_bot() {
        let outcome = TelegramControlParser::new(Some("TelePorterBot".to_owned()))
            .parse(input("/link@OtherBot Alice"));

        assert_eq!(
            outcome,
            TelegramControlOutcome::Ignored(TelegramControlIgnored::ForOtherBot {
                target: target(),
                command: "link".to_owned(),
                bot_username: "OtherBot".to_owned()
            })
        );
    }

    #[test]
    fn keeps_unknown_command_as_control_action() {
        let outcome = TelegramControlParser::default().parse(input("/diag last failed"));

        assert_eq!(
            outcome,
            TelegramControlOutcome::Action(TelegramControlAction {
                target: target(),
                raw: "/diag last failed".to_owned(),
                request: TelegramControlRequest::Unknown {
                    command: "diag".to_owned(),
                    args: vec!["last".to_owned(), "failed".to_owned()]
                }
            })
        );
    }

    #[test]
    fn planner_turns_help_into_reply_response() {
        let outcome = TelegramControlParser::default().parse(input("/help"));
        let plan = TelegramControlPlanner.plan(outcome);

        assert_eq!(
            plan,
            TelegramControlPlan::Respond(TelegramControlResponse::html(
                target(),
                TelegramControlResponseMode::Reply,
                "help - Show command list.\n\
                 status - Show bridge status.\n\
                 link - Manage remote chat link.\n\
                 archive - Archive remote chat.\n\
                 refresh - Refresh OneBot profile/avatar cache.\n\
                 emoji - Manage/verify/cleanup custom emoji sticker sets.\n\
                 rule - Manage remote sender rules (filter/collapse/rename).",
            ))
        );
    }

    #[test]
    fn planner_routes_status_to_service_request() {
        let outcome = TelegramControlParser::default().parse(input("/status"));
        let plan = TelegramControlPlanner.plan(outcome);

        assert_eq!(
            plan,
            TelegramControlPlan::Service(TelegramControlServiceRequest::ShowStatus {
                target: target(),
            })
        );
    }

    #[test]
    fn planner_routes_link_list_to_service_request() {
        let outcome = TelegramControlParser::default().parse(input("/link Alice"));
        let plan = TelegramControlPlanner.plan(outcome);

        assert_eq!(
            plan,
            TelegramControlPlan::Service(TelegramControlServiceRequest::ShowLinkList {
                target: target(),
                keyword: Some("Alice".to_owned()),
                page: 0,
            })
        );
    }

    #[test]
    fn planner_routes_refresh_endpoint_to_service_request() {
        let outcome = TelegramControlParser::default().parse(input("/refresh qq:10001"));
        let plan = TelegramControlPlanner.plan(outcome);

        assert_eq!(
            plan,
            TelegramControlPlan::Service(TelegramControlServiceRequest::RefreshEndpoint {
                target: target(),
                endpoint: "qq:10001".to_owned(),
            })
        );
    }

    #[test]
    fn planner_routes_empty_refresh_to_endpoint_list() {
        let outcome = TelegramControlParser::default().parse(input("/refresh"));
        let plan = TelegramControlPlanner.plan(outcome);

        assert_eq!(
            plan,
            TelegramControlPlan::Service(TelegramControlServiceRequest::ShowRefreshEndpointList {
                target: target(),
            })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn callback_cache_expires_tokens_after_the_ttl() {
        let cache = TelegramControlCallbackCache::default();
        let token = cache.put(TelegramControlCallback::Cancel);

        tokio::time::advance(std::time::Duration::from_secs(super::CALLBACK_TTL_SECS + 1)).await;

        // Expired token consumes as None — the runner renders "control action expired".
        assert!(cache.take(&token).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn callback_cache_prunes_expired_entries_on_insert() {
        let cache = TelegramControlCallbackCache::default();
        let _stale = cache.put(TelegramControlCallback::Cancel);

        tokio::time::advance(std::time::Duration::from_secs(super::CALLBACK_TTL_SECS + 1)).await;
        let _fresh = cache.put(TelegramControlCallback::Cancel);

        // The insert evicted the expired entry, so the map stays bounded by the TTL window.
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn callback_cache_stores_and_consumes_typed_callbacks() {
        let cache = TelegramControlCallbackCache::default();
        let token = cache.put(TelegramControlCallback::ArchiveCreate {
            endpoint: "qq:10001".to_owned(),
        });

        assert_eq!(cache.len(), 1);
        assert_eq!(
            cache.take(&token),
            Some(TelegramControlCallback::ArchiveCreate {
                endpoint: "qq:10001".to_owned()
            })
        );
        assert!(cache.take(&token).is_none());
        assert!(cache.is_empty());
    }

    #[test]
    fn callback_cache_uses_distinct_tokens_for_repeated_callbacks() {
        let cache = TelegramControlCallbackCache::default();
        let callback = TelegramControlCallback::Cancel;

        let first = cache.put(callback.clone());
        let second = cache.put(callback);

        assert_ne!(first, second);
        assert_eq!(cache.len(), 2);
    }
}
