use std::fmt::Display;
use std::future::Future;

use grammers_client::InvocationError;
use grammers_client::client::UpdateStream;
use grammers_client::media::{Contact, Document, Downloadable, Media, Photo, Sticker, Venue};
use grammers_client::peer::Peer;
use grammers_client::session::types::{PeerId, PeerKind};
use grammers_client::update::{
    CallbackQuery as GrammersCallbackQuery, Message as GrammersUpdateMessage,
    Update as GrammersUpdate,
};
use grammers_tl_types as tl;

use super::{
    TelegramCallbackInput, TelegramCommandInput, TelegramControlInput, TelegramIncomingChat,
    TelegramIncomingMessage, TelegramIncomingPart, TelegramIncomingSender, TelegramIncomingUpdate,
    TelegramRenameSubmitInput, telegram_platform_file_id_from_downloadable,
};
use crate::app::control::PendingRenameCache;
use crate::app::{
    BridgeTransportApp, TelegramTransportError, TelegramTransportOutcome, TelegramUpdateTransport,
};
use crate::background::BackgroundTasks;
use crate::domain::{ContactPart, Dimensions, LocationPart};

const SYNC_STATE_INTERVAL_SECS: u64 = 30;
const MAX_STREAM_RETRIES: u32 = 10;
const STREAM_BACKOFF_BASE_SECS: u64 = 2;
const STREAM_BACKOFF_MAX_SECS: u64 = 120;
const STREAM_FLOOD_WAIT_CAP_SECS: u64 = 300;

pub const TELEGRAM_PACKED_TYPE_USER: i32 = 0b0000_0010;
pub const TELEGRAM_PACKED_TYPE_CHAT: i32 = 0b0000_0100;
pub const TELEGRAM_PACKED_TYPE_MEGAGROUP: i32 = 0b0010_1000;
pub const TELEGRAM_PACKED_TYPE_BROADCAST: i32 = 0b0011_0000;
pub const TELEGRAM_PACKED_TYPE_GIGAGROUP: i32 = 0b0011_1000;

#[derive(Debug, Clone, Default)]
pub struct GrammersTelegramUpdateMapper {
    admin_user_id: i64,
    /// Shared with the `/rule` control service: lets the ingress consume a pending rename so the
    /// admin's next plain-text message becomes the new display name and NEVER enters relay. Empty by
    /// default (no capture) — production wires the shared cache via [`Self::with_pending_rename_cache`].
    pending_rename: PendingRenameCache,
}

impl GrammersTelegramUpdateMapper {
    pub fn new(admin_user_id: i64) -> Self {
        Self {
            admin_user_id,
            pending_rename: PendingRenameCache::default(),
        }
    }

    /// Wire the pending-rename cache shared with the control service (privacy-critical rename
    /// capture). Without it the mapper never intercepts messages as renames.
    pub fn with_pending_rename_cache(mut self, pending_rename: PendingRenameCache) -> Self {
        self.pending_rename = pending_rename;
        self
    }

    pub fn map_update(&self, update: &GrammersUpdate) -> GrammersTelegramUpdateOutcome {
        match update {
            GrammersUpdate::NewMessage(message) => self.map_message(message),
            GrammersUpdate::CallbackQuery(callback) => self.map_callback(callback),
            GrammersUpdate::MessageEdited(_) => GrammersTelegramUpdateOutcome::Ignored(
                GrammersTelegramUpdateIgnored::UnsupportedUpdate {
                    label: "message_edited",
                },
            ),
            GrammersUpdate::MessageDeleted(deletion) => GrammersTelegramUpdateOutcome::Ignored(
                GrammersTelegramUpdateIgnored::MessageDeleted {
                    channel_id: deletion.channel_id(),
                    message_ids: deletion.messages().to_vec(),
                },
            ),
            GrammersUpdate::InlineQuery(_) => GrammersTelegramUpdateOutcome::Ignored(
                GrammersTelegramUpdateIgnored::UnsupportedUpdate {
                    label: "inline_query",
                },
            ),
            GrammersUpdate::InlineSend(_) => GrammersTelegramUpdateOutcome::Ignored(
                GrammersTelegramUpdateIgnored::UnsupportedUpdate {
                    label: "inline_send",
                },
            ),
            GrammersUpdate::Raw(_) => GrammersTelegramUpdateOutcome::Ignored(
                GrammersTelegramUpdateIgnored::UnsupportedUpdate { label: "raw" },
            ),
            _ => GrammersTelegramUpdateOutcome::Ignored(
                GrammersTelegramUpdateIgnored::UnsupportedUpdate { label: "unknown" },
            ),
        }
    }

    fn map_message(&self, message: &GrammersUpdateMessage) -> GrammersTelegramUpdateOutcome {
        if message.outgoing() {
            return GrammersTelegramUpdateOutcome::Ignored(
                GrammersTelegramUpdateIgnored::OutgoingMessage {
                    message_id: message.id(),
                },
            );
        }

        let Some(sender_user_id) = sender_user_id(message) else {
            return GrammersTelegramUpdateOutcome::Ignored(
                GrammersTelegramUpdateIgnored::MissingSender {
                    message_id: message.id(),
                },
            );
        };
        if sender_user_id != self.admin_user_id {
            return GrammersTelegramUpdateOutcome::Ignored(
                GrammersTelegramUpdateIgnored::UnauthorizedSender {
                    sender_user_id,
                    message_id: message.id(),
                },
            );
        }

        let Some(chat_id) = message.peer_id().bot_api_dialog_id() else {
            return GrammersTelegramUpdateOutcome::Ignored(
                GrammersTelegramUpdateIgnored::MissingChatId {
                    message_id: message.id(),
                },
            );
        };
        let packed_type = packed_type_for_message(message);
        let topic_id = topic_id_from_reply_header(message.reply_header());

        // Route through the pure decision so the privacy-critical rename capture is testable. A
        // captured rename is turned into a control input here and NEVER falls through to relay.
        match route_admin_message(
            &self.pending_rename,
            chat_id,
            packed_type,
            message.id(),
            topic_id,
            bot_command_text(message),
            message.text(),
        ) {
            AdminRoute::Command(command) => {
                return GrammersTelegramUpdateOutcome::Update(TelegramIncomingUpdate::Control(
                    TelegramControlInput::Command(TelegramCommandInput {
                        chat_id,
                        packed_type,
                        message_id: Some(message.id()),
                        topic_id,
                        // Mirror the relay branch so `/rule` as a reply carries its target message id.
                        reply_to_message_id: reply_to_message_id_from_reply_header(
                            message.reply_header(),
                        ),
                        command,
                    }),
                ));
            }
            AdminRoute::RenameSubmit(submit) => {
                return GrammersTelegramUpdateOutcome::Update(TelegramIncomingUpdate::Control(
                    TelegramControlInput::RenameSubmit(submit),
                ));
            }
            AdminRoute::Relay => {}
        }

        GrammersTelegramUpdateOutcome::Update(TelegramIncomingUpdate::Message(
            TelegramIncomingMessage {
                chat: TelegramIncomingChat {
                    chat_id,
                    packed_type,
                },
                message_id: message.id(),
                topic_id,
                sender: TelegramIncomingSender {
                    user_id: sender_user_id,
                    display_name: sender_display_name(message, sender_user_id),
                },
                timestamp: message.date().timestamp(),
                reply_to_message_id: reply_to_message_id_from_reply_header(message.reply_header()),
                forwarded: message.forward_header().is_some(),
                parts: parts_from_message(message),
            },
        ))
    }

    fn map_callback(&self, callback: &GrammersCallbackQuery) -> GrammersTelegramUpdateOutcome {
        if callback.is_from_inline() {
            return GrammersTelegramUpdateOutcome::Ignored(
                GrammersTelegramUpdateIgnored::UnsupportedUpdate {
                    label: "inline_callback",
                },
            );
        }

        let Some(sender_user_id) = callback.sender_id().bare_id() else {
            return GrammersTelegramUpdateOutcome::Ignored(
                GrammersTelegramUpdateIgnored::MissingCallbackSender,
            );
        };
        if sender_user_id != self.admin_user_id {
            return GrammersTelegramUpdateOutcome::Ignored(
                GrammersTelegramUpdateIgnored::UnauthorizedCallbackSender { sender_user_id },
            );
        }

        let Some(chat_id) = callback.peer_id().bot_api_dialog_id() else {
            return GrammersTelegramUpdateOutcome::Ignored(
                GrammersTelegramUpdateIgnored::MissingCallbackChatId,
            );
        };
        let Some(message_id) = callback_message_id(callback) else {
            return GrammersTelegramUpdateOutcome::Ignored(
                GrammersTelegramUpdateIgnored::UnsupportedUpdate {
                    label: "callback_without_message",
                },
            );
        };
        let Ok(data) = std::str::from_utf8(callback.data()) else {
            return GrammersTelegramUpdateOutcome::Ignored(
                GrammersTelegramUpdateIgnored::InvalidCallbackData,
            );
        };

        GrammersTelegramUpdateOutcome::Update(TelegramIncomingUpdate::Control(
            TelegramControlInput::Callback(TelegramCallbackInput {
                chat_id,
                packed_type: packed_type_from_peer(callback.peer_id(), callback.peer()),
                message_id: Some(message_id),
                topic_id: None,
                data: data.to_owned(),
            }),
        ))
    }
}

/// Schedules callback-query acks as fire-and-forget tasks on a [`BackgroundTasks`] handle.
///
/// Contract: [`Self::schedule`] is deliberately a *synchronous* fn. The demux
/// ([`GrammersTelegramUpdatePump::dispatch_update`]) calls it inline, and the sync signature makes
/// awaiting the ack at that call site impossible at the type level — there is no future to await —
/// so the actor-runtime "demux never awaits downstream" invariant (docs/actor-runtime.md §6.1)
/// holds by construction, not by convention.
#[derive(Clone)]
pub(crate) struct CallbackAckScheduler {
    background_tasks: BackgroundTasks,
}

impl CallbackAckScheduler {
    pub(crate) fn new(background_tasks: BackgroundTasks) -> Self {
        Self { background_tasks }
    }

    /// Spawn the ack onto the background tracker and return immediately (synchronous by contract,
    /// see [`Self`]). The ack joins the handle's shutdown: cancelled at its next await point,
    /// drained by the tracker.
    ///
    /// Failure is a WARN only: the ack is a pure UX signal, and losing it merely leaves the button
    /// spinner to its client-side timeout (the pre-fix status quo).
    pub(crate) fn schedule<F>(&self, ack: F)
    where
        F: Future<Output = Result<(), InvocationError>> + Send + 'static,
    {
        self.background_tasks.spawn(async move {
            if let Err(error) = ack.await {
                log::warn!("failed to answer Telegram callback query: {error}");
            }
        });
    }
}

#[derive(Clone)]
pub struct GrammersTelegramUpdatePump<A> {
    mapper: GrammersTelegramUpdateMapper,
    transport: TelegramUpdateTransport<A>,
    /// Spawns the fire-and-forget callback-query acks (see [`Self::answer_callback`]). Built over a
    /// standalone handle by default; production wires the supervisor's via
    /// [`Self::with_background_tasks`] so in-flight acks are cancelled/drained by the runtime
    /// shutdown.
    ack_scheduler: CallbackAckScheduler,
}

impl<A> GrammersTelegramUpdatePump<A>
where
    A: BridgeTransportApp,
{
    pub fn new(
        mapper: GrammersTelegramUpdateMapper,
        transport: TelegramUpdateTransport<A>,
    ) -> Self {
        Self {
            mapper,
            transport,
            ack_scheduler: CallbackAckScheduler::new(BackgroundTasks::default()),
        }
    }

    /// Wire the runtime's background-task handle so callback-query acks join the supervisor's
    /// shutdown (cancelled at their next await point, drained by the tracker). Without it the acks
    /// still spawn, on this pump's standalone default handle — fine for tests.
    pub fn with_background_tasks(mut self, background_tasks: BackgroundTasks) -> Self {
        self.ack_scheduler = CallbackAckScheduler::new(background_tasks);
        self
    }

    pub fn mapper(&self) -> &GrammersTelegramUpdateMapper {
        &self.mapper
    }

    pub fn transport(&self) -> &TelegramUpdateTransport<A> {
        &self.transport
    }

    /// Demux one update and dispatch it WITHOUT blocking on the pipeline outcome: messages are
    /// enqueued onto their per-chat lane (so distinct chats bridge concurrently, §4.5) and
    /// control inputs are handled inline. The returned outcome reports only routing
    /// (dispatched/ignored), not the pipeline result.
    pub async fn dispatch_update(
        &self,
        update: &GrammersUpdate,
    ) -> Result<GrammersTelegramDispatchOutcome<()>, TelegramTransportError<A::Error>> {
        // Ack callback queries BEFORE mapping, so even inputs the mapper ignores clear their
        // button spinner — see `answer_callback` for why the ack lives here and must be spawned.
        if let GrammersUpdate::CallbackQuery(callback) = update {
            self.answer_callback(callback);
        }
        self.dispatch_mapped_outcome(self.mapper.map_update(update))
            .await
    }

    /// Ack a callback query (an empty `messages.setBotCallbackAnswer`) as a fire-and-forget
    /// background task; without the ack the Telegram client spins the pressed button until its own
    /// ~10-30s timeout, so the panel looks stuck even after its Edit already landed.
    ///
    /// The ack deliberately fires HERE, at the demux, for three reasons:
    /// * it must also cover the mapper's Ignored branches (unauthorized sender, undecodable
    ///   callback data, the inline variant) — those never reach the control lane, but their
    ///   spinner needs clearing all the same;
    /// * the serial control lane can queue behind minutes-slow controls (e.g. `/emoji purge-all`);
    ///   acking after lane consumption would routinely outlive the server-side `query_id` window
    ///   and fail anyway;
    /// * it MUST be spawned, never awaited inline: grammers' `Client::invoke` AutoSleep flood
    ///   policy sleeps ≤60s inside the call (see `flood_wait.rs`), and awaiting that here would
    ///   freeze ALL Telegram intake — the actor-runtime "demux never awaits downstream" invariant,
    ///   enforced at the type level by [`CallbackAckScheduler::schedule`]'s synchronous signature.
    fn answer_callback(&self, callback: &GrammersCallbackQuery) {
        let callback = callback.clone();
        self.ack_scheduler
            .schedule(async move { callback.answer().send().await });
    }

    pub async fn dispatch_mapped_outcome(
        &self,
        outcome: GrammersTelegramUpdateOutcome,
    ) -> Result<GrammersTelegramDispatchOutcome<()>, TelegramTransportError<A::Error>> {
        match outcome {
            GrammersTelegramUpdateOutcome::Update(update) => {
                self.dispatch_incoming_update(update).await
            }
            GrammersTelegramUpdateOutcome::Ignored(reason) => {
                Ok(GrammersTelegramDispatchOutcome::IgnoredByMapper(reason))
            }
        }
    }

    async fn dispatch_incoming_update(
        &self,
        update: TelegramIncomingUpdate,
    ) -> Result<GrammersTelegramDispatchOutcome<()>, TelegramTransportError<A::Error>> {
        match self.transport.dispatch_update(update).await? {
            TelegramTransportOutcome::Handled(outcome) => {
                Ok(GrammersTelegramDispatchOutcome::Handled(outcome))
            }
            TelegramTransportOutcome::Ignored(reason) => {
                Ok(GrammersTelegramDispatchOutcome::IgnoredByIngress(reason))
            }
        }
    }

    pub async fn run_until_stream_error(
        self,
        stream: impl TelegramUpdateSource,
    ) -> Result<GrammersTelegramUpdatePumpStats, InvocationError>
    where
        A::Error: Display,
    {
        self.run_until_shutdown(stream, std::future::pending())
            .await
    }

    /// Consumes the pump: it owns the update stream until shutdown, and taking `self` by value
    /// (rather than `&self`) keeps the returned future `Send` when spawned by the supervisor —
    /// a borrowed `&self` would capture `&Client` / `&dyn ResolvedMessageEnricher`, which the
    /// auto-`Send` check cannot prove for all lifetimes.
    pub async fn run_until_shutdown<St, S>(
        self,
        mut stream: St,
        shutdown: S,
    ) -> Result<GrammersTelegramUpdatePumpStats, InvocationError>
    where
        A::Error: Display,
        St: TelegramUpdateSource,
        S: Future<Output = ()> + Send,
    {
        tokio::pin!(shutdown);
        let mut stats = GrammersTelegramUpdatePumpStats::default();
        let mut retry = StreamRetryPolicy::default();
        let mut last_sync = tokio::time::Instant::now();
        loop {
            tokio::select! {
                _ = &mut shutdown => {
                    // Deliberately NO state sync here: this arm just cancelled stream.next(),
                    // which may have applied pts for a batch that never reached the buffer (a
                    // non-cancel-safe window). Persisting now would turn that batch into a
                    // permanent skip; exiting without persisting costs only a bounded, store-deduped
                    // replay since the last post-dispatch sync. The stream-error paths below
                    // still sync — next() only fails from invokes that run on an empty
                    // buffer, so their state never covers undispatched updates.
                    return Ok(stats);
                }
                update = stream.next() => {
                    let update = match update {
                        Ok(update) => {
                            retry.on_success();
                            update
                        }
                        Err(error) => match retry.on_error(&error) {
                            StreamRetryDecision::Retry { attempt, backoff } => {
                                log::warn!(
                                    "Telegram update stream error (retry {attempt}/\
                                     {MAX_STREAM_RETRIES}, backoff {}s): {error}",
                                    backoff.as_secs()
                                );
                                stream.sync_update_state().await;
                                last_sync = tokio::time::Instant::now();
                                tokio::select! {
                                    _ = &mut shutdown => {
                                        return Ok(stats);
                                    }
                                    _ = tokio::time::sleep(backoff) => {}
                                }
                                continue;
                            }
                            StreamRetryDecision::Fail => {
                                log::error!("Telegram update stream failed: {error}");
                                stream.sync_update_state().await;
                                return Err(error);
                            }
                        },
                    };

                    match self.dispatch_update(&update).await {
                        Ok(outcome) => stats.record(&outcome),
                        Err(error) => {
                            stats.failed += 1;
                            log::error!("failed to handle Telegram update: {error}");
                        }
                    }

                    // Time-gated persistence AFTER a completed dispatch, never as a competing
                    // select! arm: `stream.next()` is not cancel-safe in the pinned grammers
                    // (the message box advances pts before the decoded batch reaches the
                    // buffer), so cancelling it from a sibling tick would silently drop
                    // updates with no gap left to detect — and then persist the advanced pts
                    // past them. Activity-driven mirrors `prune_pending_if_due`; an idle
                    // stream has nothing new to persist (state only advances inside next()).
                    //
                    // Known residual: grammers applies a multi-update batch in one step (pts
                    // jumps to the batch END before next() yields the batch one by one), so a
                    // gate firing mid-batch-drain persists pts covering the still-buffered
                    // remainder; a crash inside that same milliseconds-wide drain window then
                    // skips the remainder on a catch_up restart. Closing it needs per-update
                    // State persistence through a session handle — not worth the plumbing for
                    // a coincidence of two ms-scale windows every ≥30s.
                    if last_sync.elapsed().as_secs() >= SYNC_STATE_INTERVAL_SECS {
                        stream.sync_update_state().await;
                        last_sync = tokio::time::Instant::now();
                    }
                }
            }
        }
    }
}

/// The slice of grammers' `UpdateStream` the pump loop consumes, abstracted so the
/// retry/sync shell can be driven by a scripted fake in tests — a real `UpdateStream` is
/// only constructible from a connected client.
pub trait TelegramUpdateSource: Send {
    fn next(&mut self) -> impl Future<Output = Result<GrammersUpdate, InvocationError>> + Send;
    fn sync_update_state(&self) -> impl Future<Output = ()> + Send;
}

impl TelegramUpdateSource for UpdateStream {
    fn next(&mut self) -> impl Future<Output = Result<GrammersUpdate, InvocationError>> + Send {
        UpdateStream::next(self)
    }

    // grammers @LAYER 227 made `sync_update_state` fallible (it persists pts/qts/seq to the
    // session). A persist failure is non-fatal for the pump — the state re-syncs next cycle —
    // so log it rather than propagate, keeping the fire-and-forget call sites unchanged.
    async fn sync_update_state(&self) {
        if let Err(error) = UpdateStream::sync_update_state(self).await {
            log::warn!("failed to sync Telegram update state to session: {error}");
        }
    }
}

/// Pure retry/backoff state for the update-stream loop, extracted from the select! shell so
/// the budget, backoff growth, 420 floor, and reset semantics are unit-testable without a
/// real `UpdateStream` (which cannot be constructed outside a connected client).
#[derive(Debug, Default)]
struct StreamRetryPolicy {
    consecutive_errors: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamRetryDecision {
    Retry {
        attempt: u32,
        backoff: std::time::Duration,
    },
    Fail,
}

impl StreamRetryPolicy {
    fn on_success(&mut self) {
        self.consecutive_errors = 0;
    }

    fn on_error(&mut self, error: &InvocationError) -> StreamRetryDecision {
        if !is_retryable_stream_error(error) || self.consecutive_errors >= MAX_STREAM_RETRIES {
            return StreamRetryDecision::Fail;
        }
        self.consecutive_errors += 1;
        let mut backoff = STREAM_BACKOFF_BASE_SECS
            .saturating_pow(self.consecutive_errors)
            .min(STREAM_BACKOFF_MAX_SECS);
        // A 420 carries the server-mandated wait; sleeping less than it feeds the active
        // flood with a doomed premature retry, so the backoff is floored at the mandated
        // value. The floor is capped: a flood above STREAM_FLOOD_WAIT_CAP_SECS rides out the
        // retry budget in capped sleeps and then exits — deliberately unlike the sender's
        // fail-fast, because exiting the pump also tears down the OneBot edge, and a bounded
        // ride-out keeps the bridge queueing while the flood drains.
        if let InvocationError::Rpc(rpc) = error
            && rpc.code == 420
            && let Some(wait) = rpc.value
        {
            backoff = backoff.max(u64::from(wait).min(STREAM_FLOOD_WAIT_CAP_SECS));
        }
        StreamRetryDecision::Retry {
            attempt: self.consecutive_errors,
            backoff: std::time::Duration::from_secs(backoff),
        }
    }
}

/// Classifies an update-stream error as worth a backoff-retry of `stream.next()`.
///
/// In the pinned grammers, retrying genuinely recovers: a dead home connection injects
/// `ConnectionClosed` into the stream, the message box flags a gap, and the next
/// `get_difference` invoke makes the sender pool mint a fresh connection on demand while the
/// pending-difference state gap-fills losslessly. Reconnect attempts that fail while the network
/// is still down surface as `Io`/`Transport`.
///
/// `Dropped` is ambiguous: the sender resolves requests in flight at connection death with the
/// real I/O error (`Sender::on_error`), but a request racing the death of its connection before
/// the runner reaps it is dropped with the channel and surfaces as `Dropped`. Treating it as
/// permanent would turn that transient race into process death — the exact failure mode this
/// retry loop exists to absorb — while the truly-dead-runner case merely burns the retry budget
/// (instant failures, so roughly the summed backoff) before exiting with the same error.
fn is_retryable_stream_error(error: &InvocationError) -> bool {
    match error {
        InvocationError::Io(_)
        | InvocationError::Transport(_)
        | InvocationError::Deserialize(_)
        | InvocationError::Dropped => true,
        // 420 = FLOOD_WAIT/SLOWMODE_WAIT family; ±500/±503 = Telegram internal errors/timeouts.
        InvocationError::Rpc(rpc) => matches!(rpc.code, 420 | 500 | -500 | 503 | -503),
        // A session-storage error (libsql persistence, new in grammers @LAYER 227) is not a
        // transient network condition; retrying stream.next() cannot fix a broken session
        // backend, so treat it as permanent and let it surface.
        InvocationError::InvalidDc
        | InvocationError::Authentication(_)
        | InvocationError::Session(_) => false,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum GrammersTelegramDispatchOutcome<O> {
    Handled(O),
    IgnoredByMapper(GrammersTelegramUpdateIgnored),
    IgnoredByIngress(super::TelegramPipelineIgnored),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GrammersTelegramUpdatePumpStats {
    pub handled: u64,
    pub ignored_by_mapper: u64,
    pub ignored_by_ingress: u64,
    pub failed: u64,
}

impl GrammersTelegramUpdatePumpStats {
    fn record<O>(&mut self, outcome: &GrammersTelegramDispatchOutcome<O>) {
        match outcome {
            GrammersTelegramDispatchOutcome::Handled(_) => self.handled += 1,
            GrammersTelegramDispatchOutcome::IgnoredByMapper(_) => self.ignored_by_mapper += 1,
            GrammersTelegramDispatchOutcome::IgnoredByIngress(_) => self.ignored_by_ingress += 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum GrammersTelegramUpdateOutcome {
    Update(TelegramIncomingUpdate),
    Ignored(GrammersTelegramUpdateIgnored),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrammersTelegramUpdateIgnored {
    OutgoingMessage {
        message_id: i32,
    },
    UnauthorizedSender {
        sender_user_id: i64,
        message_id: i32,
    },
    MissingSender {
        message_id: i32,
    },
    MissingChatId {
        message_id: i32,
    },
    MessageDeleted {
        channel_id: Option<i64>,
        message_ids: Vec<i32>,
    },
    MissingCallbackSender,
    UnauthorizedCallbackSender {
        sender_user_id: i64,
    },
    MissingCallbackChatId,
    InvalidCallbackData,
    UnsupportedUpdate {
        label: &'static str,
    },
}

fn sender_user_id(message: &GrammersUpdateMessage) -> Option<i64> {
    message.sender_id()?.bare_id()
}

fn sender_display_name(message: &GrammersUpdateMessage, sender_user_id: i64) -> String {
    message
        .sender()
        .map(|peer| match peer {
            Peer::User(user) => user.full_name(),
            Peer::Group(_) | Peer::Channel(_) => peer.name().unwrap_or_default().to_owned(),
        })
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| sender_user_id.to_string())
}

/// How an authorized admin message routes once authorization + chat resolution have passed. Kept as
/// a pure function so the privacy-critical rename-capture decision is unit-testable without a
/// grammers `Message`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AdminRoute {
    /// A `/command`. Any command also cancels a pending rename for this chat (the slash escape).
    Command(String),
    /// A captured rename: the message text becomes a sender's new display name and MUST NOT relay.
    RenameSubmit(TelegramRenameSubmitInput),
    /// A normal message — build and relay the `TelegramIncomingMessage`.
    Relay,
}

fn route_admin_message(
    pending_rename: &PendingRenameCache,
    chat_id: i64,
    packed_type: i32,
    message_id: i32,
    topic_id: Option<i32>,
    bot_command: Option<String>,
    text: &str,
) -> AdminRoute {
    if let Some(command) = bot_command {
        // A command wins and drops any in-flight rename for this chat (documented slash escape).
        pending_rename.evict(chat_id);
        return AdminRoute::Command(command);
    }
    // Capture the next plain-text message as the new name. A blank message (e.g. media with no
    // caption) is not a name: leave the pending armed and relay it normally. After the TTL, `take`
    // returns None and the message relays — capture is no longer active. Keyed by chat alone (a
    // callback carries no topic, so arm and capture can't be topic-matched — see PendingRenameCache).
    if !text.trim().is_empty()
        && let Some(pending) = pending_rename.take(chat_id)
    {
        return AdminRoute::RenameSubmit(TelegramRenameSubmitInput {
            chat_id,
            packed_type,
            message_id: Some(message_id),
            topic_id,
            im_type: pending.im_type,
            remote_id: pending.remote_id,
            text: text.to_owned(),
            // Carry the panel render context through so the control service edits the panel back in
            // place (rather than spawning a separate confirmation message).
            panel_message_id: pending.panel_message_id,
            page: pending.page,
            keyword: pending.keyword,
            from_list: pending.from_list,
        });
    }
    AdminRoute::Relay
}

fn bot_command_text(message: &GrammersUpdateMessage) -> Option<String> {
    let text = message.text();
    let first = message.fmt_entities()?.first()?;
    let tl::enums::MessageEntity::BotCommand(command) = first else {
        return None;
    };
    if command.offset != 0 {
        return None;
    }
    command
        .length
        .try_into()
        .ok()
        .and_then(|len: usize| text.get(..len))
        .filter(|command| command.starts_with('/'))
        .map(|_| text.to_owned())
}

fn topic_id_from_reply_header(header: Option<tl::enums::MessageReplyHeader>) -> Option<i32> {
    match header {
        Some(tl::enums::MessageReplyHeader::Header(header)) => {
            if header.forum_topic {
                header.reply_to_top_id.or(header.reply_to_msg_id)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn reply_to_message_id_from_reply_header(
    header: Option<tl::enums::MessageReplyHeader>,
) -> Option<i32> {
    match header {
        Some(tl::enums::MessageReplyHeader::Header(header)) => {
            if header.forum_topic {
                header.reply_to_top_id.and(header.reply_to_msg_id)
            } else {
                header.reply_to_msg_id
            }
        }
        _ => None,
    }
}

fn packed_type_for_message(message: &GrammersUpdateMessage) -> i32 {
    packed_type_from_peer(message.peer_id(), message.peer())
}

fn packed_type_from_peer(peer_id: PeerId, peer: Option<&Peer>) -> i32 {
    match peer {
        Some(Peer::User(_)) => TELEGRAM_PACKED_TYPE_USER,
        Some(Peer::Group(group)) => match &group.raw {
            tl::enums::Chat::Channel(channel) => {
                if channel.gigagroup {
                    TELEGRAM_PACKED_TYPE_GIGAGROUP
                } else {
                    TELEGRAM_PACKED_TYPE_MEGAGROUP
                }
            }
            tl::enums::Chat::ChannelForbidden(channel) => {
                let _ = channel;
                TELEGRAM_PACKED_TYPE_MEGAGROUP
            }
            _ => TELEGRAM_PACKED_TYPE_CHAT,
        },
        Some(Peer::Channel(channel)) => {
            if channel.raw.gigagroup {
                TELEGRAM_PACKED_TYPE_GIGAGROUP
            } else {
                TELEGRAM_PACKED_TYPE_BROADCAST
            }
        }
        None => match peer_id.kind() {
            PeerKind::User => TELEGRAM_PACKED_TYPE_USER,
            PeerKind::Chat => TELEGRAM_PACKED_TYPE_CHAT,
            PeerKind::Channel => TELEGRAM_PACKED_TYPE_MEGAGROUP,
        },
    }
}

fn parts_from_message(message: &GrammersUpdateMessage) -> Vec<TelegramIncomingPart> {
    let text = non_empty_string(message.text());
    match message.media() {
        Some(Media::WebPage(_)) => text
            .map(|text| TelegramIncomingPart::Text { text })
            .into_iter()
            .collect(),
        Some(media) => match part_from_media(&media, text) {
            Some(part) => vec![part],
            None => vec![TelegramIncomingPart::Unsupported {
                label: "unsupported_telegram_media".to_owned(),
                fallback: "[不支持的 Telegram 消息]".to_owned(),
            }],
        },
        None => text
            .map(|text| TelegramIncomingPart::Text { text })
            .into_iter()
            .collect(),
    }
}

fn part_from_media(media: &Media, caption: Option<String>) -> Option<TelegramIncomingPart> {
    match media {
        Media::Photo(photo) => photo_part(photo, caption),
        Media::Document(document) => document_part(document, caption),
        Media::Sticker(sticker) => sticker_part(sticker),
        Media::Geo(geo) => Some(TelegramIncomingPart::Location(LocationPart {
            latitude: geo.latitue(),
            longitude: geo.longitude(),
            title: None,
            address: None,
        })),
        Media::GeoLive(geo_live) => geo_live.geo.as_ref().map(|geo| {
            TelegramIncomingPart::Location(LocationPart {
                latitude: geo.latitue(),
                longitude: geo.longitude(),
                title: None,
                address: None,
            })
        }),
        Media::Venue(venue) => venue_part(venue),
        Media::Contact(contact) => Some(contact_part(contact)),
        Media::Poll(_) | Media::Dice(_) => None,
        _ => None,
    }
}

fn photo_part(photo: &Photo, caption: Option<String>) -> Option<TelegramIncomingPart> {
    Some(TelegramIncomingPart::Photo {
        file_id: telegram_file_id(photo)?,
        filename: None,
        mime: None,
        caption,
        size: None,
        dimensions: None,
    })
}

fn document_part(document: &Document, caption: Option<String>) -> Option<TelegramIncomingPart> {
    let file_id = telegram_file_id(document)?;
    let duration_ms = duration_ms(document.duration());
    let dimensions = dimensions(document.resolution());

    if document.raw.voice {
        return Some(TelegramIncomingPart::Voice {
            file_id,
            filename: document.name().map(ToOwned::to_owned),
            mime: document.mime_type().map(ToOwned::to_owned),
            caption,
            size: document.size().map(|size| size as u64),
            duration_ms,
        });
    }

    // Relay as a video only when Telegram marks the document playable (its `video`/`round` display
    // flags). A video sent as a *file* is a plain `video/*` document with only a Filename attribute,
    // no `Video` attribute (empirically verified), and is intentionally left as a file: unlike
    // images there is no reliable "video-uploaded-as-document" signal, so we only special-case
    // images sent as files (see `is_raw_photo_document`).
    if document.raw.video || document.raw.round {
        return Some(TelegramIncomingPart::Video {
            file_id,
            filename: document.name().map(ToOwned::to_owned),
            mime: document.mime_type().map(ToOwned::to_owned),
            caption,
            size: document.size().map(|size| size as u64),
            duration_ms,
            dimensions,
        });
    }

    if is_raw_photo_document(document) {
        return Some(TelegramIncomingPart::Photo {
            file_id,
            filename: document.name().map(ToOwned::to_owned),
            mime: document.mime_type().map(ToOwned::to_owned),
            caption,
            size: document.size().map(|size| size as u64),
            dimensions,
        });
    }

    Some(TelegramIncomingPart::Document {
        file_id,
        filename: document.name().map(ToOwned::to_owned),
        mime: document.mime_type().map(ToOwned::to_owned),
        caption,
        size: document.size().map(|size| size as u64),
    })
}

/// Whether an image-bearing document should be relayed to the remote as an inline photo rather than
/// a file attachment.
///
/// Detected via Telegram's `DocumentAttributeImageSize`, which the MTProto schema defines as "the
/// width and height of an image uploaded as document" — i.e. the marker Telegram puts on an image
/// sent as a *file*. Rationale: Telegram recompresses
/// images sent the normal way (as a `Photo`), so a user who wants to forward the *original* sends it
/// as a file; we relay that as a viewable inline photo carrying the original bytes rather than a
/// file to download. We key on the attribute (not the `image/*` mime) because the attribute *is*
/// Telegram's own "image-uploaded-as-document" signal.
fn is_raw_photo_document(document: &Document) -> bool {
    match document.raw.document.as_ref() {
        Some(tl::enums::Document::Document(raw)) => raw
            .attributes
            .iter()
            .any(|attr| matches!(attr, tl::enums::DocumentAttribute::ImageSize(_))),
        _ => false,
    }
}

fn sticker_part(sticker: &Sticker) -> Option<TelegramIncomingPart> {
    let file_id = telegram_file_id(&sticker.document)?;
    Some(TelegramIncomingPart::Sticker {
        file_id,
        emoji: Some(sticker.emoji().to_owned()).filter(|emoji| !emoji.is_empty()),
        mime: sticker.document.mime_type().map(ToOwned::to_owned),
    })
}

fn venue_part(venue: &Venue) -> Option<TelegramIncomingPart> {
    venue.geo.as_ref().map(|geo| {
        TelegramIncomingPart::Location(LocationPart {
            latitude: geo.latitue(),
            longitude: geo.longitude(),
            title: Some(venue.title().to_owned()).filter(|title| !title.is_empty()),
            address: Some(venue.address().to_owned()).filter(|address| !address.is_empty()),
        })
    })
}

fn contact_part(contact: &Contact) -> TelegramIncomingPart {
    let first = contact.first_name().trim();
    let last = contact.last_name().trim();
    let display_name = match (first.is_empty(), last.is_empty()) {
        (false, false) => format!("{first} {last}"),
        (false, true) => first.to_owned(),
        (true, false) => last.to_owned(),
        (true, true) => contact.phone_number().to_owned(),
    };

    TelegramIncomingPart::Contact(ContactPart {
        display_name,
        phones: vec![contact.phone_number().to_owned()],
    })
}

fn telegram_file_id(downloadable: &impl Downloadable) -> Option<String> {
    telegram_platform_file_id_from_downloadable(downloadable)
}

fn duration_ms(duration_seconds: Option<f64>) -> Option<u64> {
    duration_seconds
        .filter(|duration| duration.is_finite() && *duration >= 0.0)
        .map(|duration| (duration * 1000.0).round() as u64)
}

fn dimensions(resolution: Option<(i32, i32)>) -> Option<Dimensions> {
    let (width, height) = resolution?;
    Some(Dimensions {
        width: width.try_into().ok()?,
        height: height.try_into().ok()?,
    })
}

fn non_empty_string(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

fn callback_message_id(callback: &GrammersCallbackQuery) -> Option<i32> {
    match &callback.raw {
        tl::enums::Update::BotCallbackQuery(update) => Some(update.msg_id),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::sync::{Arc, Mutex};

    use super::{
        AdminRoute, GrammersTelegramDispatchOutcome, GrammersTelegramUpdateIgnored,
        GrammersTelegramUpdateMapper, GrammersTelegramUpdateOutcome, GrammersTelegramUpdatePump,
        TELEGRAM_PACKED_TYPE_CHAT, TELEGRAM_PACKED_TYPE_MEGAGROUP, TELEGRAM_PACKED_TYPE_USER,
        dimensions, duration_ms, packed_type_from_peer, reply_to_message_id_from_reply_header,
        route_admin_message, topic_id_from_reply_header,
    };
    use crate::adapters::onebot::OneBotPipelineInput;
    use crate::adapters::telegram::{
        TelegramIncomingChat, TelegramIncomingMessage, TelegramIncomingPart,
        TelegramIncomingSender, TelegramIncomingUpdate, TelegramPipelineIgnored,
        TelegramPipelineIngress, TelegramPipelineInput, TelegramRenameSubmitInput,
    };
    use crate::app::control::{PendingRenameCache, RenamePending};
    use crate::app::{BridgeTransportApp, TelegramUpdateTransport, TransportFuture};
    use crate::domain::ImType;
    use grammers_client::session::types::PeerId;
    use grammers_tl_types as tl;

    fn armed_cache(chat_id: i64) -> PendingRenameCache {
        let cache = PendingRenameCache::default();
        cache.put(
            chat_id,
            RenamePending {
                im_type: ImType::Qq,
                remote_id: "u1".to_owned(),
                panel_message_id: Some(900),
                page: 0,
                keyword: None,
                from_list: true,
            },
        );
        cache
    }

    #[test]
    fn route_admin_message_captures_plain_text_as_a_rename_when_armed() {
        let cache = armed_cache(-100);

        let route = route_admin_message(&cache, -100, 2, 42, None, None, "客服小张");

        assert_eq!(
            route,
            AdminRoute::RenameSubmit(TelegramRenameSubmitInput {
                chat_id: -100,
                packed_type: 2,
                message_id: Some(42),
                topic_id: None,
                im_type: ImType::Qq,
                remote_id: "u1".to_owned(),
                text: "客服小张".to_owned(),
                panel_message_id: Some(900),
                page: 0,
                keyword: None,
                from_list: true,
            })
        );
        // The pending was consumed by the capture.
        assert!(cache.is_empty());
    }

    #[test]
    fn route_admin_message_lets_a_command_escape_and_drops_the_pending_rename() {
        let cache = armed_cache(-100);

        // A command while a rename is armed cancels the rename and runs as a command (slash escape).
        let route = route_admin_message(
            &cache,
            -100,
            2,
            42,
            None,
            Some("/status".to_owned()),
            "/status",
        );

        assert_eq!(route, AdminRoute::Command("/status".to_owned()));
        assert!(
            cache.is_empty(),
            "the pending rename must be dropped by the command"
        );
    }

    #[test]
    fn route_admin_message_relays_plain_text_when_no_rename_is_armed() {
        let cache = PendingRenameCache::default();

        let route = route_admin_message(&cache, -100, 2, 42, None, None, "hello remote");

        assert_eq!(route, AdminRoute::Relay);
    }

    #[test]
    fn route_admin_message_keeps_a_blank_message_from_consuming_the_pending_rename() {
        let cache = armed_cache(-100);

        // A media-only message (no caption) is not a name: relay it and leave the capture armed.
        let route = route_admin_message(&cache, -100, 2, 42, None, None, "   ");

        assert_eq!(route, AdminRoute::Relay);
        assert!(
            !cache.is_empty(),
            "a blank message must not consume the pending rename"
        );
    }

    #[test]
    fn route_admin_message_captures_regardless_of_topic_keyed_by_chat() {
        // The cache is keyed by chat alone (a callback carries no topic). So a rename armed for the
        // chat is captured by the next admin text in ANY topic of that chat — the accepted, recoverable
        // edge that keeps the privacy guard intact (the text is consumed here, never relayed) and
        // avoids the worse forum bug where a topic-mismatch would let the typed name relay.
        let cache = armed_cache(-100);

        let route = route_admin_message(&cache, -100, 2, 43, Some(7), None, "客服小张");
        assert_eq!(
            route,
            AdminRoute::RenameSubmit(TelegramRenameSubmitInput {
                chat_id: -100,
                packed_type: 2,
                message_id: Some(43),
                topic_id: Some(7),
                im_type: ImType::Qq,
                remote_id: "u1".to_owned(),
                text: "客服小张".to_owned(),
                panel_message_id: Some(900),
                page: 0,
                keyword: None,
                from_list: true,
            })
        );
        assert!(cache.is_empty());
    }

    #[test]
    fn packed_type_uses_old_grammers_values_for_store_compatibility() {
        assert_eq!(
            packed_type_from_peer(PeerId::user_unchecked(42), None),
            TELEGRAM_PACKED_TYPE_USER
        );
        assert_eq!(
            packed_type_from_peer(PeerId::chat_unchecked(42), None),
            TELEGRAM_PACKED_TYPE_CHAT
        );
        assert_eq!(
            packed_type_from_peer(PeerId::channel_unchecked(42), None),
            TELEGRAM_PACKED_TYPE_MEGAGROUP
        );
    }

    #[test]
    fn forum_topic_id_and_real_reply_are_split() {
        let topic_root = Some(header(true, Some(88), None));
        assert_eq!(topic_id_from_reply_header(topic_root.clone()), Some(88));
        assert_eq!(reply_to_message_id_from_reply_header(topic_root), None);

        let topic_reply = Some(header(true, Some(42), Some(88)));
        assert_eq!(topic_id_from_reply_header(topic_reply.clone()), Some(88));
        assert_eq!(reply_to_message_id_from_reply_header(topic_reply), Some(42));

        let normal_reply = Some(header(false, Some(41), None));
        assert_eq!(topic_id_from_reply_header(normal_reply.clone()), None);
        assert_eq!(
            reply_to_message_id_from_reply_header(normal_reply),
            Some(41)
        );
    }

    /// Scripted [`super::TelegramUpdateSource`]: pops one step per `next()` call, then parks
    /// forever so only the shutdown timer can end the loop (paused-clock auto-advance).
    /// Syncs are logged as virtual-time instants so tests can pin WHICH sync happened, not
    /// just how many.
    struct ScriptedSource {
        script: std::collections::VecDeque<ScriptStep>,
        syncs: Arc<Mutex<Vec<tokio::time::Instant>>>,
    }

    enum ScriptStep {
        Ready(Result<grammers_client::update::Update, grammers_client::InvocationError>),
        After(
            std::time::Duration,
            Result<grammers_client::update::Update, grammers_client::InvocationError>,
        ),
    }

    impl super::TelegramUpdateSource for ScriptedSource {
        fn next(
            &mut self,
        ) -> impl Future<
            Output = Result<grammers_client::update::Update, grammers_client::InvocationError>,
        > + Send {
            let step = self.script.pop_front();
            async move {
                match step {
                    Some(ScriptStep::Ready(result)) => result,
                    Some(ScriptStep::After(delay, result)) => {
                        tokio::time::sleep(delay).await;
                        result
                    }
                    None => std::future::pending().await,
                }
            }
        }

        fn sync_update_state(&self) -> impl Future<Output = ()> + Send {
            let syncs = self.syncs.clone();
            async move {
                syncs.lock().unwrap().push(tokio::time::Instant::now());
            }
        }
    }

    type SyncLog = Arc<Mutex<Vec<tokio::time::Instant>>>;

    fn scripted(steps: Vec<ScriptStep>) -> (ScriptedSource, SyncLog) {
        let syncs: SyncLog = Arc::default();
        (
            ScriptedSource {
                script: steps.into(),
                syncs: syncs.clone(),
            },
            syncs,
        )
    }

    fn sync_count(log: &SyncLog) -> usize {
        log.lock().unwrap().len()
    }

    /// A benign update the mapper classifies as Ignored — enough to drive the shell's
    /// dispatch + stats path without a Telegram client.
    fn ignorable_update() -> grammers_client::update::Update {
        grammers_client::update::Update::Raw(grammers_client::update::Raw {
            raw: tl::types::UpdateConfig {}.into(),
            state: grammers_session::updates::State {
                date: 0,
                seq: 0,
                message_box: None,
            },
        })
    }

    fn io_error() -> grammers_client::InvocationError {
        grammers_client::InvocationError::Io(std::io::Error::other("reset"))
    }

    const FAR_SHUTDOWN: std::time::Duration = std::time::Duration::from_secs(3600);

    #[tokio::test(start_paused = true)]
    async fn pump_shell_retries_transient_errors_then_keeps_processing() {
        let (source, syncs) = scripted(vec![
            ScriptStep::Ready(Err(io_error())),
            ScriptStep::Ready(Err(io_error())),
            ScriptStep::Ready(Ok(ignorable_update())),
        ]);

        let stats = telegram_pump(RecordingApp::default())
            .run_until_shutdown(source, tokio::time::sleep(FAR_SHUTDOWN))
            .await
            .expect("transient errors must not end the pump");

        assert_eq!(stats.ignored_by_mapper, 1);
        // One sync per retry; the shutdown arm deliberately does not sync.
        assert_eq!(sync_count(&syncs), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn pump_shell_exits_on_a_permanent_error_after_a_final_sync() {
        let (source, syncs) = scripted(vec![ScriptStep::Ready(Err(
            grammers_client::InvocationError::InvalidDc,
        ))]);

        let result = telegram_pump(RecordingApp::default())
            .run_until_shutdown(source, tokio::time::sleep(FAR_SHUTDOWN))
            .await;

        assert!(matches!(
            result,
            Err(grammers_client::InvocationError::InvalidDc)
        ));
        assert_eq!(sync_count(&syncs), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn pump_shell_exhausts_the_retry_budget_and_surfaces_the_error() {
        let steps = (0..=super::MAX_STREAM_RETRIES)
            .map(|_| ScriptStep::Ready(Err(io_error())))
            .collect();
        let (source, syncs) = scripted(steps);

        let result = telegram_pump(RecordingApp::default())
            .run_until_shutdown(source, tokio::time::sleep(FAR_SHUTDOWN))
            .await;

        assert!(matches!(
            result,
            Err(grammers_client::InvocationError::Io(_))
        ));
        // MAX_STREAM_RETRIES retry syncs plus the final-failure sync.
        assert_eq!(sync_count(&syncs) as u32, super::MAX_STREAM_RETRIES + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn pump_shell_syncs_after_dispatch_behind_the_time_gate_and_not_on_shutdown() {
        let gate = std::time::Duration::from_secs(super::SYNC_STATE_INTERVAL_SECS + 1);
        let (source, syncs) = scripted(vec![
            // First dispatch: gate not elapsed -> no sync.
            ScriptStep::Ready(Ok(ignorable_update())),
            // Second dispatch arrives past the gate -> exactly one sync.
            ScriptStep::After(gate, Ok(ignorable_update())),
        ]);

        let started = tokio::time::Instant::now();
        let stats = telegram_pump(RecordingApp::default())
            .run_until_shutdown(source, tokio::time::sleep(FAR_SHUTDOWN))
            .await
            .unwrap();

        assert_eq!(stats.ignored_by_mapper, 2);
        // Pin WHICH sync ran by its virtual-time instant: the gated post-dispatch sync at
        // t=gate. Dropping the gate while re-adding a shutdown-arm sync would log
        // t=FAR_SHUTDOWN instead; an inverted gate guard would log t=0.
        assert_eq!(*syncs.lock().unwrap(), vec![started + gate]);
    }

    #[tokio::test(start_paused = true)]
    async fn pump_shell_shutdown_during_backoff_returns_cleanly() {
        let (source, syncs) = scripted(vec![ScriptStep::Ready(Err(io_error()))]);

        // Shutdown fires at t=1s, inside the first 2s backoff sleep.
        let started = tokio::time::Instant::now();
        let stats = telegram_pump(RecordingApp::default())
            .run_until_shutdown(
                source,
                tokio::time::sleep(std::time::Duration::from_secs(1)),
            )
            .await
            .unwrap();

        assert_eq!(stats.ignored_by_mapper, 0);
        assert_eq!(sync_count(&syncs), 1);
        // The shutdown arm must preempt the in-flight backoff sleep: returning only at the
        // 2s backoff boundary would mean the nested select! is gone and a real shutdown
        // could hang for a full backoff (up to 300s under a mandated flood wait).
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn stream_retry_policy_backs_off_exponentially_resets_and_exhausts_the_budget() {
        use std::time::Duration;

        use grammers_client::InvocationError;

        use super::{MAX_STREAM_RETRIES, StreamRetryDecision, StreamRetryPolicy};

        let io_error = || InvocationError::Io(std::io::Error::other("reset"));
        let mut policy = StreamRetryPolicy::default();

        // 2^n growth capped at 120s.
        let mut backoffs = Vec::new();
        for _ in 0..MAX_STREAM_RETRIES {
            match policy.on_error(&io_error()) {
                StreamRetryDecision::Retry { backoff, .. } => backoffs.push(backoff.as_secs()),
                StreamRetryDecision::Fail => panic!("budget exhausted early"),
            }
        }
        assert_eq!(backoffs[..6], [2, 4, 8, 16, 32, 64]);
        assert!(backoffs[6..].iter().all(|&s| s == 120));

        // Budget exhausted -> Fail, even for a retryable error.
        assert_eq!(policy.on_error(&io_error()), StreamRetryDecision::Fail);

        // One success resets the budget and the backoff.
        policy.on_success();
        assert_eq!(
            policy.on_error(&io_error()),
            StreamRetryDecision::Retry {
                attempt: 1,
                backoff: Duration::from_secs(2)
            }
        );

        // A permanent error fails immediately without touching the budget.
        let mut policy = StreamRetryPolicy::default();
        assert_eq!(
            policy.on_error(&InvocationError::InvalidDc),
            StreamRetryDecision::Fail
        );
    }

    #[test]
    fn stream_retry_policy_floors_backoff_at_the_mandated_flood_wait() {
        use std::time::Duration;

        use grammers_client::InvocationError;
        use grammers_client::sender::RpcError;

        use super::{StreamRetryDecision, StreamRetryPolicy};

        let flood = |wait: u32| {
            InvocationError::Rpc(RpcError {
                code: 420,
                name: "FLOOD_WAIT".to_owned(),
                value: Some(wait),
                caused_by: None,
            })
        };

        // First retry would back off 2s; the mandated 90s wait must win.
        let mut policy = StreamRetryPolicy::default();
        assert_eq!(
            policy.on_error(&flood(90)),
            StreamRetryDecision::Retry {
                attempt: 1,
                backoff: Duration::from_secs(90)
            }
        );

        // Mandated waits above the cap are clamped to the cap instead of honored.
        let mut policy = StreamRetryPolicy::default();
        assert_eq!(
            policy.on_error(&flood(3600)),
            StreamRetryDecision::Retry {
                attempt: 1,
                backoff: Duration::from_secs(super::STREAM_FLOOD_WAIT_CAP_SECS)
            }
        );
    }

    #[test]
    fn stream_error_classification_retries_transient_and_exits_on_permanent() {
        use grammers_client::InvocationError;
        use grammers_client::sender::RpcError;

        use super::is_retryable_stream_error;

        let rpc = |code: i32| {
            InvocationError::Rpc(RpcError {
                code,
                name: String::new(),
                value: None,
                caused_by: None,
            })
        };

        // Transient: connection races and Telegram-side hiccups must not kill the process.
        assert!(is_retryable_stream_error(&InvocationError::Io(
            std::io::Error::other("connection reset")
        )));
        assert!(is_retryable_stream_error(&InvocationError::Dropped));
        assert!(is_retryable_stream_error(&rpc(420)));
        assert!(is_retryable_stream_error(&rpc(500)));
        assert!(is_retryable_stream_error(&rpc(-503)));

        // Permanent: bad auth/config must exit instead of looping.
        assert!(!is_retryable_stream_error(&InvocationError::InvalidDc));
        assert!(!is_retryable_stream_error(&rpc(400)));
        assert!(!is_retryable_stream_error(&rpc(401)));
    }

    #[test]
    fn duration_and_dimensions_drop_invalid_values() {
        assert_eq!(duration_ms(Some(1.25)), Some(1250));
        assert_eq!(duration_ms(Some(-1.0)), None);
        assert_eq!(
            dimensions(Some((1920, 1080))),
            Some(crate::domain::Dimensions {
                width: 1920,
                height: 1080
            })
        );
        assert_eq!(dimensions(Some((-1, 1080))), None);
    }

    #[tokio::test]
    async fn pump_dispatches_mapped_update_into_telegram_transport() {
        let app = RecordingApp::default();
        let pump = telegram_pump(app.clone());

        let outcome = pump
            .dispatch_mapped_outcome(GrammersTelegramUpdateOutcome::Update(telegram_message(
                "hello remote",
            )))
            .await
            .unwrap();

        assert_eq!(outcome, GrammersTelegramDispatchOutcome::Handled(()));
        assert_eq!(app.telegram_inputs(), 1);
    }

    #[tokio::test]
    async fn pump_keeps_mapper_ignored_updates_out_of_app() {
        let app = RecordingApp::default();
        let pump = telegram_pump(app.clone());

        let outcome = pump
            .dispatch_mapped_outcome(GrammersTelegramUpdateOutcome::Ignored(
                GrammersTelegramUpdateIgnored::UnsupportedUpdate { label: "raw" },
            ))
            .await
            .unwrap();

        assert_eq!(
            outcome,
            GrammersTelegramDispatchOutcome::IgnoredByMapper(
                GrammersTelegramUpdateIgnored::UnsupportedUpdate { label: "raw" }
            )
        );
        assert_eq!(app.telegram_inputs(), 0);
    }

    #[tokio::test]
    async fn pump_exposes_ingress_ignored_updates_separately() {
        let app = RecordingApp::default();
        let pump = telegram_pump(app.clone());

        let outcome = pump
            .dispatch_mapped_outcome(GrammersTelegramUpdateOutcome::Update(
                TelegramIncomingUpdate::Service {
                    label: "chat_member".to_owned(),
                },
            ))
            .await
            .unwrap();

        assert_eq!(
            outcome,
            GrammersTelegramDispatchOutcome::IgnoredByIngress(TelegramPipelineIgnored::Service {
                label: "chat_member".to_owned()
            })
        );
        assert_eq!(app.telegram_inputs(), 0);
    }

    #[tokio::test]
    async fn callback_ack_schedule_returns_while_the_ack_is_still_pending() {
        use std::time::Duration;

        use crate::background::BackgroundTasks;

        let scheduler = super::CallbackAckScheduler::new(BackgroundTasks::new());
        let (scheduled_tx, scheduled_rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::runtime::Handle::current();

        // Call schedule from a dedicated OS thread (runtime context entered by hand): if schedule
        // ever blocked its caller on the ack, only this detached thread hangs and the timeout
        // below still fires bounded — called on the runtime itself, a blocking schedule would
        // wedge the whole test process past its own panic (runtime drop joins the stuck thread).
        std::thread::spawn(move || {
            let _guard = handle.enter();
            // The ack never resolves (stands in for grammers' flood-wait sleeping inside
            // `invoke`); schedule must return regardless — the demux-never-awaits-downstream
            // contract.
            scheduler.schedule(std::future::pending());
            let _ = scheduled_tx.send(());
        });

        tokio::time::timeout(Duration::from_secs(5), scheduled_rx)
            .await
            .expect("schedule must return while the ack is still pending")
            .expect("the scheduling thread must reach its completion signal");
    }

    #[tokio::test]
    async fn callback_ack_failure_is_swallowed_and_later_acks_still_run() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use crate::background::BackgroundTasks;

        let background = BackgroundTasks::new();
        let scheduler = super::CallbackAckScheduler::new(background.clone());
        let second_ran = Arc::new(AtomicBool::new(false));
        let second_ran_in_ack = second_ran.clone();

        // A spawned task's panic neither fails `drain()` nor unwinds this test (the task is
        // detached), so "swallowed as a WARN" is only observable through a panic hook: a
        // regression to `ack.await.unwrap()`-style handling would otherwise keep this test green.
        let panicked = Arc::new(AtomicBool::new(false));
        let panicked_in_hook = panicked.clone();
        let previous_hook: Arc<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync> =
            Arc::from(std::panic::take_hook());
        let chained_hook = previous_hook.clone();
        std::panic::set_hook(Box::new(move |info| {
            panicked_in_hook.store(true, Ordering::SeqCst);
            chained_hook(info);
        }));

        // The first ack fails (expired query_id window, dropped connection); the Err must be
        // swallowed as a WARN — never unwind, never poison later acks.
        scheduler.schedule(async { Err(grammers_client::InvocationError::Dropped) });
        scheduler.schedule(async move {
            second_ran_in_ack.store(true, Ordering::SeqCst);
            Ok(())
        });

        // Drain (no cancel) awaits both acks to their natural end — which also pins that acks run
        // on the handle the scheduler was built over, not on some private tracker.
        background.drain().await;

        // Restore before asserting so a failing assert reports through the normal hook.
        std::panic::set_hook(Box::new(move |info| previous_hook(info)));
        assert!(
            !panicked.load(Ordering::SeqCst),
            "a failed ack must be logged, not unwound",
        );
        assert!(
            second_ran.load(Ordering::SeqCst),
            "an ack scheduled after a failed ack must still run",
        );
    }

    #[tokio::test]
    async fn callback_acks_join_the_injected_background_tasks_shutdown() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        use crate::background::BackgroundTasks;

        let background = BackgroundTasks::new();
        // Built through the pump's `with_background_tasks`, not a hand-rolled scheduler, so the
        // production wiring itself is pinned: acks must land on the INJECTED supervisor handle.
        let pump = telegram_pump(RecordingApp::default()).with_background_tasks(background.clone());
        let started = Arc::new(AtomicBool::new(false));
        let started_in_ack = started.clone();
        pump.ack_scheduler.schedule(async move {
            started_in_ack.store(true, Ordering::SeqCst);
            // Stands in for an ack invoke parked at shutdown time (e.g. a flood-wait sleep).
            std::future::pending::<()>().await;
            Ok(())
        });

        // Spin-wait barrier so the probe and cancel() provably hit an ack parked at its await
        // point, not one that never started (same barrier as background.rs's cancel-then-drain
        // test).
        while !started.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }

        // Membership probe: while the ack is parked, a drain on the injected handle must NOT
        // complete. A wiring regression that left acks on the pump's standalone default handle
        // would drain instantly here and fail the assert.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), background.drain())
                .await
                .is_err(),
            "the parked ack must be tracked by the injected handle",
        );

        // The runtime shutdown sequence (cancel + drain) must stay bounded: the in-flight ack is
        // abandoned at its await point by the shared token instead of holding the drain hostage.
        background.cancel();
        tokio::time::timeout(Duration::from_secs(5), background.drain())
            .await
            .expect("shutdown drain must not hang on an in-flight ack");
    }

    fn header(
        forum_topic: bool,
        reply_to_msg_id: Option<i32>,
        reply_to_top_id: Option<i32>,
    ) -> tl::enums::MessageReplyHeader {
        tl::types::MessageReplyHeader {
            reply_to_scheduled: false,
            forum_topic,
            quote: false,
            reply_to_ephemeral: false,
            reply_to_msg_id,
            reply_to_peer_id: None,
            reply_from: None,
            reply_media: None,
            reply_to_top_id,
            quote_text: None,
            quote_entities: None,
            quote_offset: None,
            poll_option: None,
            todo_item_id: None,
        }
        .into()
    }

    fn telegram_pump(app: RecordingApp) -> GrammersTelegramUpdatePump<RecordingApp> {
        GrammersTelegramUpdatePump::new(
            GrammersTelegramUpdateMapper::new(42),
            TelegramUpdateTransport::new(TelegramPipelineIngress, app),
        )
    }

    fn telegram_message(text: &str) -> TelegramIncomingUpdate {
        TelegramIncomingUpdate::Message(TelegramIncomingMessage {
            chat: TelegramIncomingChat {
                chat_id: -100,
                packed_type: TELEGRAM_PACKED_TYPE_MEGAGROUP,
            },
            message_id: 7,
            topic_id: None,
            sender: TelegramIncomingSender {
                user_id: 42,
                display_name: "admin".to_owned(),
            },
            timestamp: 1,
            reply_to_message_id: None,
            forwarded: false,
            parts: vec![TelegramIncomingPart::Text {
                text: text.to_owned(),
            }],
        })
    }

    #[derive(Clone, Default)]
    struct RecordingApp {
        telegram_inputs: Arc<Mutex<Vec<TelegramPipelineInput>>>,
    }

    impl RecordingApp {
        fn telegram_inputs(&self) -> usize {
            self.telegram_inputs.lock().unwrap().len()
        }
    }

    impl BridgeTransportApp for RecordingApp {
        type Outcome = &'static str;
        type Error = Infallible;

        fn handle_onebot_input<'a>(
            &'a self,
            _input: OneBotPipelineInput,
        ) -> TransportFuture<'a, Self::Outcome, Self::Error> {
            Box::pin(async { Ok("onebot") })
        }

        fn handle_telegram_input<'a>(
            &'a self,
            input: TelegramPipelineInput,
        ) -> TransportFuture<'a, Self::Outcome, Self::Error> {
            Box::pin(async move {
                self.telegram_inputs.lock().unwrap().push(input);
                Ok("handled")
            })
        }

        fn dispatch_onebot_input<'a>(
            &'a self,
            input: OneBotPipelineInput,
        ) -> TransportFuture<'a, (), Self::Error> {
            Box::pin(async move { self.handle_onebot_input(input).await.map(|_| ()) })
        }
    }
}
