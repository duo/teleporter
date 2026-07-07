use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{Sink, SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::adapters::onebot::{
    ConnectionCommand, EndpointClosed, OneBotEndpointClient, OneBotEndpointRegistry,
    OneBotHandshakeError, OneBotHandshakeHeaders, OneBotPipelineInput, OneBotTextFrameSink,
    OneBotWireFrame, OverloadCounters, PendingCalls, RouterDropReason,
};
use crate::app::endpoint_lifecycle_coordinator::{
    CoordinatorConfig, EndpointLifecycleCoordinator, LifecycleSinkNotifier,
};
use crate::app::{
    BridgeTransportApp, IgnoreOneBotConnectHook, IgnoreOneBotLifecycleSink, OneBotConnectHook,
    OneBotEndpointAcceptError, OneBotEndpointAcceptor, OneBotEndpointSession, OneBotLifecycleSink,
    OneBotSocketMessage, OneBotSocketOutcome, TransportFuture,
};
use crate::background::BackgroundTasks;

const X_SELF_ID: &str = "x-self-id";
pub const ONEBOT_WS_PATH: &str = "/onebot/ws";

/// Bounded capacity of the per-connection inbound-event channel that sits between the
/// websocket read loop (the demux) and the per-connection Router task. The read loop only
/// classifies a frame and `try_send`s the resulting event here (O(1), never awaiting a
/// downstream DB resolve), so it stays free to demux API responses — the structural
/// no-deadlock invariant (docs/actor-runtime.md §6.1).
///
/// There are two independent, non-blocking saturation drop points — both `try_send`, never an
/// awaited send (a blocking send would re-create the §6.1 deadlock cycle, forbidden by §6.3):
/// this channel drops only when the *Router itself* falls behind (e.g. a slow `source_lane_key`
/// DB upsert), while the per-lane mailbox (`delivery/lane.rs`, cap 256) drops independently when
/// a *source lane* is saturated. A saturated lane is therefore dropped at the lane and does NOT
/// back-fill this channel. Both are the no-outbox end-of-line pressure valves (§6.3).
const ONEBOT_EVENT_CHANNEL_CAPACITY: usize = 1024;

/// Bounded capacity of the per-connection ConnectionActor mailbox carrying outbound API calls
/// (`ConnectionCommand`). A ChatActor job's `call` awaits a send here — outbound backpressure
/// (docs/actor-runtime.md §5.3) — but never the demux loop, so it cannot recreate the §6.1
/// deadlock cycle. The actor drains it in the same `select!` as inbound frames, so it only fills
/// when outbound volume outpaces the socket writer.
const ONEBOT_COMMAND_CHANNEL_CAPACITY: usize = 256;

/// Grace window for the per-connection writer task to finish its teardown drain before it is
/// aborted. Teardown cancels every still-queued frame (`pending.close`), so the drain SKIPS them
/// rather than flushing, and no close frame transits the writer (it only ever sends text frames);
/// the grace really bounds at most one already-in-flight `send().await` parked on a half-open
/// socket, so a wedged writer cannot stall the handler future or leak (the writer is not in the
/// supervisor's task tracker).
const WS_WRITER_DRAIN_GRACE: Duration = Duration::from_secs(2);

/// Default upper bounds on a single inbound OneBot WebSocket message / frame, overridable via config
/// ([`OneBotWsLimits`]). Pinning them makes the inbound-memory bound visible and tunable: a limit
/// caps whatever a single frame the read loop buffers — **including a `base64://` inline-media
/// payload** (the only large inbound payload; WeChat media with no CDN url arrives inline). An
/// oversized inbound frame is rejected by tungstenite at the protocol layer. Raising the limits lets
/// a larger inbound frame be RECEIVED (so it degrades to a placeholder instead of tearing the
/// connection down) at the cost of higher per-connection inbound memory — to also DELIVER larger
/// media, raise `[http.onebot].media_max_download_bytes` too (within Telegram's upload limit).
/// Decoded image pixels are separately bounded at decode time (`transcode::decode_image_within_limits`).
pub const DEFAULT_WS_MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
pub const DEFAULT_WS_MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Config-tunable inbound OneBot WebSocket size limits, threaded onto [`OneBotAxumState`] and applied
/// to every accepted upgrade. A frame whose declared length exceeds `max_frame_bytes` is rejected by
/// tungstenite before its payload is read (which desyncs the stream → the connection closes); a
/// message assembled past `max_message_bytes` is rejected after its frames are consumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OneBotWsLimits {
    pub max_message_bytes: usize,
    pub max_frame_bytes: usize,
}

impl Default for OneBotWsLimits {
    fn default() -> Self {
        Self {
            max_message_bytes: DEFAULT_WS_MAX_MESSAGE_BYTES,
            max_frame_bytes: DEFAULT_WS_MAX_FRAME_BYTES,
        }
    }
}

/// Apply the configured inbound size limits ([`OneBotWsLimits`]) to an upgrade before handing the
/// socket to a connection actor.
fn apply_ws_limits(upgrade: WebSocketUpgrade, limits: OneBotWsLimits) -> WebSocketUpgrade {
    upgrade
        .max_message_size(limits.max_message_bytes)
        .max_frame_size(limits.max_frame_bytes)
}

/// Whether an axum websocket receive error is tungstenite's "message/frame too long" capacity error
/// (an oversized inbound frame) rather than a generic transport error. The concrete tungstenite type
/// is wrapped by [`axum::Error`], so we walk the error chain and match its rendered text
/// (tungstenite renders this as `"Space limit exceeded: Message too long: N > M"`). This drives only
/// a distinct close reason + WARN — a wording change in tungstenite would merely fall back to the
/// generic reason, never misbehave.
fn is_oversized_frame_error(error: &axum::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(err) = source {
        let text = err.to_string();
        if text.contains("Space limit exceeded") || text.contains("Message too long") {
            return true;
        }
        source = err.source();
    }
    false
}

struct LifecycleCoordinatorSlot {
    background: BackgroundTasks,
    coordinator: Option<EndpointLifecycleCoordinator>,
}

#[derive(Clone)]
pub struct OneBotAxumState<A, L = IgnoreOneBotLifecycleSink, H = IgnoreOneBotConnectHook> {
    acceptor: OneBotEndpointAcceptor,
    registry: OneBotEndpointRegistry<OneBotEndpointClient>,
    app: A,
    lifecycle: L,
    connect_hook: H,
    /// Cancelled on runtime shutdown so each connection's read loop breaks promptly and closes,
    /// letting axum's graceful shutdown actually finish (an upgraded WebSocket is opaque to
    /// hyper's `graceful_shutdown`, which only *waits* for the handler future — it cannot drive
    /// the socket closed). Defaults to a never-cancelled token; the server wires the real one.
    /// See docs/actor-runtime.md §4.6.
    shutdown: CancellationToken,
    /// Shared lazy singleton for the ordered lifecycle worker. State construction is synchronous
    /// and never spawns; the first async WebSocket runner creates exactly one coordinator on the
    /// configured supervision-tree handle. The `Arc` keeps pre-existing state clones in the same
    /// ordering domain.
    lifecycle_coordinator_slot: Arc<Mutex<LifecycleCoordinatorSlot>>,
    /// Server-wide overload-drop counters, shared (via `Arc`) into every connection's event
    /// forwarder + router so the §6.3 non-blocking drop points report running totals rather than
    /// only emitting an undifferentiated `log::warn!` (docs/actor-runtime.md §6.3).
    overload: Arc<OverloadCounters>,
    /// Inbound WS frame/message size caps applied to every accepted upgrade. Defaults to
    /// [`OneBotWsLimits::default`]; the server wires the configured values.
    ws_limits: OneBotWsLimits,
}

impl<A> OneBotAxumState<A> {
    pub fn new(
        acceptor: OneBotEndpointAcceptor,
        registry: OneBotEndpointRegistry<OneBotEndpointClient>,
        app: A,
    ) -> Self {
        Self::with_hooks(
            acceptor,
            registry,
            app,
            IgnoreOneBotLifecycleSink,
            IgnoreOneBotConnectHook,
        )
    }
}

impl<A, L> OneBotAxumState<A, L, IgnoreOneBotConnectHook>
where
    L: OneBotLifecycleSink,
{
    pub fn with_lifecycle(
        acceptor: OneBotEndpointAcceptor,
        registry: OneBotEndpointRegistry<OneBotEndpointClient>,
        app: A,
        lifecycle: L,
    ) -> OneBotAxumState<A, L> {
        OneBotAxumState::with_hooks(acceptor, registry, app, lifecycle, IgnoreOneBotConnectHook)
    }
}

impl<A, L, H> OneBotAxumState<A, L, H>
where
    L: OneBotLifecycleSink,
    H: OneBotConnectHook<OneBotEndpointClient>,
{
    pub fn with_hooks(
        acceptor: OneBotEndpointAcceptor,
        registry: OneBotEndpointRegistry<OneBotEndpointClient>,
        app: A,
        lifecycle: L,
        connect_hook: H,
    ) -> Self {
        Self {
            acceptor,
            registry,
            app,
            lifecycle,
            connect_hook,
            shutdown: CancellationToken::new(),
            lifecycle_coordinator_slot: Arc::new(Mutex::new(LifecycleCoordinatorSlot {
                background: BackgroundTasks::new(),
                coordinator: None,
            })),
            overload: Arc::new(OverloadCounters::default()),
            ws_limits: OneBotWsLimits::default(),
        }
    }

    /// Wire the configured inbound WS size limits (defaults to [`OneBotWsLimits::default`]).
    pub fn with_ws_limits(mut self, ws_limits: OneBotWsLimits) -> Self {
        self.ws_limits = ws_limits;
        self
    }

    /// Wire the runtime shutdown token so live connections' read loops break + close on shutdown
    /// (rather than keeping axum's graceful shutdown — and thus the supervisor — blocked forever).
    pub fn with_shutdown_token(mut self, shutdown: CancellationToken) -> Self {
        self.shutdown = shutdown;
        self
    }

    /// Wire the supervision-tree [`BackgroundTasks`] used by the lazy lifecycle coordinator.
    /// Defaults to a standalone handle; the server calls this before any connection so shutdown
    /// cancels and drains the infinite worker. Rebinding after initialisation intentionally keeps the
    /// existing worker rather than splitting ordering state or leaking a replacement.
    pub fn with_background_tasks(self, background: BackgroundTasks) -> Self {
        let mut slot = self
            .lifecycle_coordinator_slot
            .lock()
            .unwrap_or_else(|poisoned| {
                log::error!("OneBot lifecycle coordinator slot mutex poisoned; recovering");
                poisoned.into_inner()
            });
        if slot.coordinator.is_some() {
            log::warn!(
                "ignoring OneBot lifecycle BackgroundTasks rebind after coordinator initialisation"
            );
        } else {
            slot.background = background;
        }
        drop(slot);
        self
    }

    /// Return the server-scoped lifecycle coordinator, creating it on the current Tokio runtime the
    /// first time an upgraded WebSocket is run.
    fn lifecycle_coordinator(&self) -> EndpointLifecycleCoordinator
    where
        L: Clone + Send + Sync + 'static,
    {
        let mut slot = self
            .lifecycle_coordinator_slot
            .lock()
            .unwrap_or_else(|poisoned| {
                log::error!("OneBot lifecycle coordinator slot mutex poisoned; recovering");
                poisoned.into_inner()
            });
        if let Some(coordinator) = &slot.coordinator {
            return coordinator.clone();
        }

        let coordinator = EndpointLifecycleCoordinator::spawn(
            Arc::new(LifecycleSinkNotifier::new(self.lifecycle.clone())),
            CoordinatorConfig::default(),
            &slot.background,
        );
        slot.coordinator = Some(coordinator.clone());
        coordinator
    }

    pub fn acceptor(&self) -> &OneBotEndpointAcceptor {
        &self.acceptor
    }

    pub fn registry(&self) -> &OneBotEndpointRegistry<OneBotEndpointClient> {
        &self.registry
    }

    /// The server-wide overload-drop counters shared into every connection. Lets a caller (a test,
    /// or the `/status` HTTP endpoint) read running drop totals.
    pub fn overload_counters(&self) -> Arc<OverloadCounters> {
        Arc::clone(&self.overload)
    }
}

/// Wraps the real bridge app for the live OneBot read loop: a classified inbound event is
/// `try_send`'d to the per-connection event channel instead of being resolved + enqueued
/// inline. This moves the source-lane DB resolve off the demux loop (docs/actor-runtime.md
/// §4.4) while keeping the loop's downstream hand-off strictly non-blocking (§6.1): the
/// channel is bounded and `try_send` drops on saturation rather than awaiting. The blocking
/// `handle_*` methods (not used by the live path) delegate straight to the inner app.
#[derive(Clone)]
struct OneBotEventForwardingApp<A> {
    inner: A,
    event_tx: mpsc::Sender<OneBotPipelineInput>,
    overload: Arc<OverloadCounters>,
}

impl<A> OneBotEventForwardingApp<A> {
    fn new(
        inner: A,
        event_tx: mpsc::Sender<OneBotPipelineInput>,
        overload: Arc<OverloadCounters>,
    ) -> Self {
        Self {
            inner,
            event_tx,
            overload,
        }
    }
}

impl<A> BridgeTransportApp for OneBotEventForwardingApp<A>
where
    A: BridgeTransportApp,
{
    type Outcome = A::Outcome;
    type Error = A::Error;

    fn handle_onebot_input<'a>(
        &'a self,
        input: OneBotPipelineInput,
    ) -> TransportFuture<'a, Self::Outcome, Self::Error> {
        self.inner.handle_onebot_input(input)
    }

    fn handle_telegram_input<'a>(
        &'a self,
        input: crate::adapters::telegram::TelegramPipelineInput,
    ) -> TransportFuture<'a, Self::Outcome, Self::Error> {
        self.inner.handle_telegram_input(input)
    }

    fn dispatch_onebot_input<'a>(
        &'a self,
        input: OneBotPipelineInput,
    ) -> TransportFuture<'a, (), Self::Error> {
        let event_tx = self.event_tx.clone();
        let overload = self.overload.clone();
        Box::pin(async move {
            if let Err(error) = event_tx.try_send(input) {
                match error {
                    mpsc::error::TrySendError::Full(_) => {
                        let total = overload.record_event_channel_saturated();
                        log::warn!(
                            "OneBot inbound event channel saturated; dropping event (source lanes overloaded; total dropped: {total})"
                        );
                    }
                    mpsc::error::TrySendError::Closed(_) => {
                        let total = overload.record_event_channel_closed();
                        log::warn!(
                            "OneBot inbound event router stopped; dropping event (total dropped: {total})"
                        );
                    }
                }
            }
            Ok(())
        })
    }
}

/// Spawn the per-connection inbound-event Router. The websocket read loop only classifies a
/// frame (resolving API responses against pending inline, O(1)) and `try_send`s events into the
/// returned bounded sender; this single task drains them **in order** and resolves each event's
/// source lane key (a local DB upsert) + enqueues it via the real app — off the read loop
/// (docs/actor-runtime.md §4.4). One task per connection ⇒ per-connection event order is
/// preserved while the demux loop stays free to demux API responses (the §6.1 invariant).
///
/// The task exits once every sender is dropped. The sole long-lived sender lives inside the
/// session's [`OneBotEventForwardingApp`], so dropping the session drains any buffered events
/// and then ends the task.
fn spawn_onebot_inbound_router<A>(
    app: A,
    capacity: usize,
    overload: Arc<OverloadCounters>,
) -> (
    mpsc::Sender<OneBotPipelineInput>,
    tokio::task::JoinHandle<()>,
)
where
    A: BridgeTransportApp + Send + 'static,
{
    let (event_tx, mut event_rx) = mpsc::channel::<OneBotPipelineInput>(capacity);
    let handle = tokio::spawn(async move {
        while let Some(input) = event_rx.recv().await {
            if let Err(error) = app.dispatch_onebot_input(input).await {
                // Attribute the drop: lane saturation (back-pressure) vs a store/pipeline error, so
                // operators can tell load-shedding from failure.
                let reason = A::classify_onebot_dispatch_drop(&error);
                let total = overload.record_router_drop(reason);
                match reason {
                    RouterDropReason::LaneSaturated => log::warn!(
                        "OneBot inbound event dropped: source delivery lane saturated (back-pressure); total lane-saturated drops: {total}"
                    ),
                    // Intentional policy drops arrive one per denied item under a key-minting
                    // flood — exactly the traffic admission sheds — so per-item WARN would
                    // saturate log I/O. Log the first and every 100th; the running total is on
                    // /status.
                    RouterDropReason::AdmissionDenied
                        if total == 1 || total.is_multiple_of(100) =>
                    {
                        log::warn!(
                            "OneBot inbound event dropped by first-contact admission ({error}); total admission-denied drops: {total}"
                        )
                    }
                    RouterDropReason::AdmissionDenied => {}
                    RouterDropReason::Other => log::warn!(
                        "OneBot inbound event dropped: dispatch failed ({error}); total dispatch-error drops: {total}"
                    ),
                }
            }
        }
    });
    (event_tx, handle)
}

pub async fn onebot_ws_handler<A>(
    State(state): State<OneBotAxumState<A>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Result<Response, OneBotAxumRejection>
where
    A: BridgeTransportApp + Clone + Send + Sync + 'static,
    A::Outcome: Send + 'static,
    A::Error: Send + 'static,
{
    let headers = onebot_handshake_headers_from_header_map(&headers);
    state
        .acceptor
        .handshake()
        .identify_endpoint(&headers)
        .map_err(OneBotEndpointAcceptError::Handshake)?;

    Ok(apply_ws_limits(upgrade, state.ws_limits)
        .on_upgrade(move |socket| run_onebot_websocket(socket, state, headers)))
}

pub async fn onebot_ws_handler_with_lifecycle<A, L>(
    State(state): State<OneBotAxumState<A, L>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Result<Response, OneBotAxumRejection>
where
    A: BridgeTransportApp + Clone + Send + Sync + 'static,
    A::Outcome: Send + 'static,
    A::Error: Send + 'static,
    L: OneBotLifecycleSink + Clone + Send + Sync + 'static,
{
    let headers = onebot_handshake_headers_from_header_map(&headers);
    state
        .acceptor
        .handshake()
        .identify_endpoint(&headers)
        .map_err(OneBotEndpointAcceptError::Handshake)?;

    Ok(apply_ws_limits(upgrade, state.ws_limits)
        .on_upgrade(move |socket| run_onebot_websocket_with_lifecycle(socket, state, headers)))
}

pub async fn onebot_ws_handler_with_hooks<A, L, H>(
    State(state): State<OneBotAxumState<A, L, H>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Result<Response, OneBotAxumRejection>
where
    A: BridgeTransportApp + Clone + Send + Sync + 'static,
    A::Outcome: Send + 'static,
    A::Error: Send + 'static,
    L: OneBotLifecycleSink + Clone + Send + Sync + 'static,
    H: OneBotConnectHook<OneBotEndpointClient> + Clone + Send + Sync + 'static,
{
    let headers = onebot_handshake_headers_from_header_map(&headers);
    state
        .acceptor
        .handshake()
        .identify_endpoint(&headers)
        .map_err(OneBotEndpointAcceptError::Handshake)?;

    Ok(apply_ws_limits(upgrade, state.ws_limits)
        .on_upgrade(move |socket| run_onebot_websocket_with_hooks(socket, state, headers)))
}

pub fn onebot_ws_router<A>() -> Router<OneBotAxumState<A>>
where
    A: BridgeTransportApp + Clone + Send + Sync + 'static,
    A::Outcome: Send + 'static,
    A::Error: Send + 'static,
{
    Router::new().route(ONEBOT_WS_PATH, get(onebot_ws_handler::<A>))
}

pub fn onebot_ws_router_with_lifecycle<A, L>() -> Router<OneBotAxumState<A, L>>
where
    A: BridgeTransportApp + Clone + Send + Sync + 'static,
    A::Outcome: Send + 'static,
    A::Error: Send + 'static,
    L: OneBotLifecycleSink + Clone + Send + Sync + 'static,
{
    Router::new().route(
        ONEBOT_WS_PATH,
        get(onebot_ws_handler_with_lifecycle::<A, L>),
    )
}

pub fn onebot_ws_router_with_hooks<A, L, H>() -> Router<OneBotAxumState<A, L, H>>
where
    A: BridgeTransportApp + Clone + Send + Sync + 'static,
    A::Outcome: Send + 'static,
    A::Error: Send + 'static,
    L: OneBotLifecycleSink + Clone + Send + Sync + 'static,
    H: OneBotConnectHook<OneBotEndpointClient> + Clone + Send + Sync + 'static,
{
    Router::new().route(ONEBOT_WS_PATH, get(onebot_ws_handler_with_hooks::<A, L, H>))
}

pub async fn run_onebot_websocket<A>(
    socket: WebSocket,
    state: OneBotAxumState<A>,
    headers: OneBotHandshakeHeaders,
) where
    A: BridgeTransportApp + Clone + Send + Sync + 'static,
    A::Outcome: Send + 'static,
    A::Error: Send + 'static,
{
    run_onebot_websocket_impl(socket, state, headers).await;
}

pub async fn run_onebot_websocket_with_lifecycle<A, L>(
    socket: WebSocket,
    state: OneBotAxumState<A, L>,
    headers: OneBotHandshakeHeaders,
) where
    A: BridgeTransportApp + Clone + Send + Sync + 'static,
    A::Outcome: Send + 'static,
    A::Error: Send + 'static,
    L: OneBotLifecycleSink + Clone + Send + Sync + 'static,
{
    run_onebot_websocket_impl(socket, state, headers).await;
}

pub async fn run_onebot_websocket_with_hooks<A, L, H>(
    socket: WebSocket,
    state: OneBotAxumState<A, L, H>,
    headers: OneBotHandshakeHeaders,
) where
    A: BridgeTransportApp + Clone + Send + Sync + 'static,
    A::Outcome: Send + 'static,
    A::Error: Send + 'static,
    L: OneBotLifecycleSink + Clone + Send + Sync + 'static,
    H: OneBotConnectHook<OneBotEndpointClient> + Clone + Send + Sync + 'static,
{
    run_onebot_websocket_impl(socket, state, headers).await;
}

async fn run_onebot_websocket_impl<A, L, H>(
    socket: WebSocket,
    state: OneBotAxumState<A, L, H>,
    headers: OneBotHandshakeHeaders,
) where
    A: BridgeTransportApp + Clone + Send + Sync + 'static,
    A::Outcome: Send + 'static,
    A::Error: Send + 'static,
    L: OneBotLifecycleSink + Clone + Send + Sync + 'static,
    H: OneBotConnectHook<OneBotEndpointClient> + Clone + Send + Sync + 'static,
{
    let lifecycle_coordinator = state.lifecycle_coordinator();
    let (sink, outgoing) = OneBotTextFrameSink::channel();
    let (command_tx, mut command_rx) =
        mpsc::channel::<ConnectionCommand>(ONEBOT_COMMAND_CHANNEL_CAPACITY);
    let next_echo = Arc::new(AtomicU64::new(1));
    let (event_tx, router) = spawn_onebot_inbound_router(
        state.app.clone(),
        ONEBOT_EVENT_CHANNEL_CAPACITY,
        state.overload.clone(),
    );

    // `command_tx` is moved into the session (it builds the client registered for outbound calls);
    // this task keeps only `command_rx`, so the mailbox closes once the endpoint is unregistered.
    let session = match state
        .acceptor
        .accept_with_hooks_and_coordinator(
            &headers,
            command_tx,
            next_echo,
            &state.registry,
            OneBotEventForwardingApp::new(state.app.clone(), event_tx, state.overload.clone()),
            state.lifecycle.clone(),
            state.connect_hook.clone(),
            lifecycle_coordinator,
        )
        .await
    {
        // Connected was synchronously admitted inside the registry commit. The coordinator worker,
        // not this pre-demux path, awaits the lifecycle sink.
        Ok(session) => session,
        Err(error) => {
            log::warn!("failed to accept OneBot websocket endpoint: {error}");
            router.abort();
            return;
        }
    };
    // Fires when a reconnect supersedes this registration: the loop then retires promptly even if a
    // client clone still holds this connection's `command_tx`.
    let retire = session.retire_token();
    let mut session = Some(session);

    // The connection's in-flight API-call table is owned solely by this task (the ConnectionActor):
    // register (mailbox `Call`), resolve (response frame) and cancel (mailbox `Cancel`) all happen
    // here, so it needs no lock (docs/actor-runtime.md §6.2).
    let mut pending = PendingCalls::new();

    let (sender, mut receiver) = socket.split();
    let writer_retire = retire.clone();
    let writer = tokio::spawn(run_ws_writer(outgoing, sender, writer_retire));

    // One demux event picked from the select. Shutdown stays highest priority; the command and
    // inbound arms are polled in a rotating order (see the loop) so neither is structurally starved.
    enum DemuxEvent {
        Shutdown,
        Retired,
        Command(Option<ConnectionCommand>),
        Inbound(Option<Result<Message, axum::Error>>),
        Prune,
    }

    // Reliable actor-side reclaim of pending entries abandoned by an external drop whose best-effort
    // `Cancel` was lost because the command mailbox was full. The drop guard
    // sets the entry's shared cancel flag regardless of mailbox state, so a time-gated sweep keyed
    // off that flag reclaims the orphan within one interval — not only at teardown.
    //
    // The reclaim is driven by the loop's OWN activity (the `prune_pending_if_due` call after the
    // match below), NOT by the `prune_tick` select arm alone: that arm is biased-last and a sustained
    // command/inbound stream could keep it from ever being selected. The `prune_tick`
    // arm therefore only serves as the wakeup for an otherwise-idle connection; the time-gate makes
    // the per-iteration cost O(1)-amortised, and the in-flight slot permit (freed on the guard's
    // drop) already bounds the orphan COUNT, so a sweep only frees the small table entries. 5s ample.
    const PENDING_PRUNE_INTERVAL: Duration = Duration::from_secs(5);
    let mut prune_tick = tokio::time::interval(PENDING_PRUNE_INTERVAL);
    prune_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_prune = tokio::time::Instant::now();

    let mut closed_by_frame = false;
    let mut close_reason = "websocket stream ended";
    // Shutdown is biased highest (first arm of both select!s). Between the outbound-command and
    // inbound arms we ALTERNATE which is polled first each iteration, so a steady stream on one
    // cannot structurally starve the other (the previous fixed command>receiver
    // bias). tokio's `biased` is all-or-nothing per select, so the fair rotation is expressed as two
    // select!s differing only in arm order; the single handling body lives in the `match` below.
    let mut command_first = true;
    loop {
        let event = if command_first {
            tokio::select! {
                biased;
                _ = state.shutdown.cancelled() => DemuxEvent::Shutdown,
                _ = retire.cancelled() => DemuxEvent::Retired,
                command = command_rx.recv() => DemuxEvent::Command(command),
                message = receiver.next() => DemuxEvent::Inbound(message),
                _ = prune_tick.tick() => DemuxEvent::Prune,
            }
        } else {
            tokio::select! {
                biased;
                _ = state.shutdown.cancelled() => DemuxEvent::Shutdown,
                _ = retire.cancelled() => DemuxEvent::Retired,
                message = receiver.next() => DemuxEvent::Inbound(message),
                command = command_rx.recv() => DemuxEvent::Command(command),
                _ = prune_tick.tick() => DemuxEvent::Prune,
            }
        };
        command_first = !command_first;

        match event {
            // On runtime shutdown, break and run the graceful close path below so the handler
            // future finishes — otherwise axum's graceful shutdown (and the supervisor awaiting
            // it) would block until this client disconnects on its own. See docs/actor-runtime.md §4.6.
            DemuxEvent::Shutdown => {
                close_reason = "server shutting down";
                break;
            }
            // A reconnect superseded this registration: retire promptly (biased above command/inbound)
            // so a stale, still-writable actor cannot keep flushing side-effect frames to the old
            // socket on behalf of a retained client clone. Teardown then drains/cancels
            // any buffered or queued frames, so no post-retirement command reaches the socket.
            DemuxEvent::Retired => {
                close_reason = "endpoint superseded by reconnect";
                break;
            }
            // Idle-connection wakeup only: the actual sweep happens in the time-gated
            // `prune_pending_if_due` after this match, so it runs on EVERY continuing iteration (each
            // command/inbound) too — not only when this biased-last arm is selected, which a sustained
            // stream could starve. The loop continues.
            DemuxEvent::Prune => {}
            // Outbound call register (the §6.2 no-lock path): see `apply_connection_command`. Every
            // step is non-blocking (the writer channel is bounded + `try_send`, fast-failing the
            // call on a full queue), so this arm never awaits a downstream hand-off (§6.1).
            DemuxEvent::Command(Some(command)) => {
                apply_connection_command(command, &sink, &mut pending);
            }
            // `None` = every client sender dropped, i.e. this endpoint was unregistered (typically a
            // reconnect replaced it in the registry). A closed `recv()` returns `None` immediately
            // forever, so we must NOT keep looping on it — break and run the graceful close path,
            // promptly retiring this now-orphaned ConnectionActor instead of spinning the executor.
            DemuxEvent::Command(None) => {
                close_reason = "endpoint unregistered (command channel closed)";
                break;
            }
            DemuxEvent::Inbound(message) => {
                match handle_inbound_message(message, &mut session, &mut pending).await {
                    InboundOutcome::Continue => {}
                    InboundOutcome::ClosedByFrame => {
                        closed_by_frame = true;
                        break;
                    }
                    InboundOutcome::Break(reason) => {
                        close_reason = reason;
                        break;
                    }
                }
            }
        }

        // Load-independent cleanup: reclaim cancelled pending entries on every
        // continuing iteration, time-gated to `PENDING_PRUNE_INTERVAL`. Driven by the loop's own
        // activity (each command/inbound) plus the idle `prune_tick` wakeup, so a sustained
        // command/inbound stream — which keeps the biased-last `prune_tick` arm from ever being
        // selected — can no longer starve the sweep. Reached only by continuing arms; the `break`
        // arms above run teardown's `pending.close()` instead.
        prune_pending_if_due(
            &mut pending,
            &mut last_prune,
            PENDING_PRUNE_INTERVAL,
            tokio::time::Instant::now(),
        );
    }

    teardown_onebot_session(
        closed_by_frame,
        session,
        close_reason,
        &mut pending,
        &mut command_rx,
        sink,
        writer,
        router,
    )
    .await;
}

/// Result of processing a single inbound websocket frame, signalling the demux loop whether to
/// continue or break (and with what close reason / `closed_by_frame` flag).
enum InboundOutcome {
    /// The frame was handled (dispatched or logged); the loop should continue.
    Continue,
    /// The peer sent a close frame (or the session handled an end-of-stream close internally);
    /// `closed_by_frame = true`, skip the explicit `session.close()` in teardown.
    ClosedByFrame,
    /// The loop should break with the given close reason (stream ended, receive error, etc.).
    Break(&'static str),
}

/// Handle one inbound websocket message (or stream-end `None`). Returns an [`InboundOutcome`]
/// telling the caller's demux loop whether to continue or break.
///
/// The session's `dispatch_message` path is non-blocking on the demux loop (it `try_send`s events
/// to the per-connection Router; the §6.1 invariant), so this helper never parks on a pipeline whose
/// API response it must demux. A malformed/variant frame logs a warning and continues rather than
/// tearing down the connection (and its in-flight API calls).
async fn handle_inbound_message<A, L, H>(
    message: Option<Result<Message, axum::Error>>,
    session: &mut Option<OneBotEndpointSession<OneBotEventForwardingApp<A>, L, H>>,
    pending: &mut PendingCalls,
) -> InboundOutcome
where
    A: BridgeTransportApp + Clone + Send + Sync + 'static,
    A::Outcome: Send + 'static,
    A::Error: Send + 'static,
    L: OneBotLifecycleSink + Clone + Send + Sync + 'static,
    H: OneBotConnectHook<OneBotEndpointClient> + Clone + Send + Sync + 'static,
{
    let Some(message) = message else {
        return InboundOutcome::Break("websocket stream ended");
    };
    match message {
        Ok(message) => {
            let Some(session) = session.as_mut() else {
                return InboundOutcome::Break("websocket stream ended");
            };
            let message = axum_message_to_onebot(message);
            let preview = frame_error_preview(&message);
            let outcome = session.dispatch_message(message, pending).await;
            match outcome {
                Ok(OneBotSocketOutcome::Closed) => InboundOutcome::ClosedByFrame,
                Ok(_) => InboundOutcome::Continue,
                Err(error) => {
                    // A malformed/variant frame — a classify/parse error OR a normalize error
                    // surfaced through `accept` (`OneBotIngressError::Endpoint`/`::Pipeline`) —
                    // must not tear down the whole connection (and its in-flight API calls). Log
                    // the cause with a content-free frame descriptor (see `frame_error_preview`)
                    // and keep reading. Enqueue/pipeline failures never reach this arm: classified
                    // events are handed to the per-connection Router (which logs enqueue failures)
                    // and run in the lane job (whose detached task logs pipeline failures), both
                    // off the read loop.
                    log::warn!(
                        "OneBot websocket payload error (continuing): {error}; frame: {preview} \
                         (enable onebot_wire=debug logging to capture raw frames)"
                    );
                    InboundOutcome::Continue
                }
            }
        }
        // A receive error tears down the connection (and fails its in-flight calls). Distinguish an
        // oversized inbound frame from a generic transport error: the former is a payload problem
        // (a single too-large media, e.g. a big video inlined as base64) that cannot be retried, and
        // tungstenite desyncs the stream past the offending frame so we cannot keep reading. We give
        // it a distinct reason + an actionable WARN rather than conflating it with a network flap.
        Err(error) if is_oversized_frame_error(&error) => {
            log::warn!(
                "OneBot websocket inbound frame exceeds the configured size limit \
                 (max_message/max_frame) — closing the connection; in-flight calls fail and the peer \
                 must reconnect. This is a single oversized inbound media (it cannot be received \
                 inline). Raise [http.onebot] ws_max_message_bytes / ws_max_frame_bytes (and \
                 media_max_download_bytes to actually deliver it) to handle larger inline media, or \
                 have the OneBot peer report file_size so it degrades to a placeholder before download."
            );
            InboundOutcome::Break("oversized inbound frame")
        }
        Err(_) => InboundOutcome::Break("websocket receive error"),
    }
}

/// Graceful teardown of a OneBot websocket connection.
///
/// Unregisters the endpoint (so no NEW outbound calls route here), fails every in-flight pending call
/// with `Closed` (§6.4), drains the command mailbox, and joins both the writer task and the inbound
/// Router — bounding the writer with a grace timeout ([`WS_WRITER_DRAIN_GRACE`]) so a half-open peer
/// cannot stall the handler future (the writer is not in the supervisor's task tracker).
///
/// A frame-driven close (`closed_by_frame`) already unregistered + drained pending inside
/// `dispatch_message`; in that case the session's `close` is skipped.
#[allow(clippy::too_many_arguments)]
async fn teardown_onebot_session<A, L, H>(
    closed_by_frame: bool,
    mut session: Option<OneBotEndpointSession<OneBotEventForwardingApp<A>, L, H>>,
    close_reason: &str,
    pending: &mut PendingCalls,
    command_rx: &mut mpsc::Receiver<ConnectionCommand>,
    sink: OneBotTextFrameSink,
    mut writer: tokio::task::JoinHandle<()>,
    router: tokio::task::JoinHandle<()>,
) where
    A: BridgeTransportApp + Clone + Send + Sync + 'static,
    A::Outcome: Send + 'static,
    A::Error: Send + 'static,
    L: OneBotLifecycleSink + Clone + Send + Sync + 'static,
    H: OneBotConnectHook<OneBotEndpointClient> + Clone + Send + Sync + 'static,
{
    // Unregister (so no NEW outbound calls route here) and fail every in-flight pending call with
    // `Closed` (§6.4). A frame-driven close already unregistered + drained pending inside
    // `dispatch_message`; otherwise do it now.
    if !closed_by_frame && let Some(session) = session.take() {
        session.close(close_reason, pending).await;
    }
    drop(session);
    pending.close(close_reason);

    // Fail every outbound call still buffered in the mailbox (not yet registered) with `Closed`
    // rather than letting it wait out the full call timeout (§6.4).
    drain_unregistered_commands(command_rx, close_reason);

    // Drop the sole writer-channel sender so the writer task drains its queue and exits.
    drop(sink);
    // Bound the writer drain INDEPENDENTLY of the Router drain, and run them concurrently: a
    // half-open peer whose kernel send buffer is full parks the writer's `send().await` in
    // flush indefinitely (only an OS-level TCP timeout would release it). Its grace must NOT start
    // only after `router.await`, which can itself be slow under downstream backpressure — otherwise
    // the writer (a bare `tokio::spawn`, not in the supervisor's tracker) could outlive its grace
    // and leak the task + socket past `http.abort()`. A short grace lets a healthy writer finish its
    // in-flight send and skip-drain the cancelled queue; a wedged one is aborted. The Router (its
    // `event_tx` now dropped with the session) drains buffered events and exits in parallel.
    let writer_grace = async {
        if tokio::time::timeout(WS_WRITER_DRAIN_GRACE, &mut writer)
            .await
            .is_err()
        {
            writer.abort();
        }
    };
    let router_drain = async {
        let _ = router.await;
    };
    tokio::join!(writer_grace, router_drain);
}

/// Drive the per-connection socket writer: pull queued wire frames and flush them, skipping frames
/// whose call was already cancelled, and — critically — racing EVERY send against the retirement
/// token so that once this connection is superseded (a reconnect or force-unregister retires it) the
/// writer NEVER BEGINS a new write to the now-stale old socket.
///
/// The generation fence has two layers:
/// 1. the dequeue `select!` stops pulling frames once retired;
/// 2. the **send** `select!` re-races retirement, closing the window where retirement fires AFTER a
///    frame is dequeued but BEFORE its write begins. With `biased`, an already-fired retire wins
///    without polling the send (no write starts); a retire that fires mid-send drops the in-progress
///    send future and breaks.
///
/// The only frame that can still reach the old socket after retirement is one whose send had already
/// been driven past its commit point when retirement fired — the irreducible mid-write window,
/// surfaced to the caller as `DeliveryUnknown` (never a definite failure). Extracted from the demux
/// task (and generic over the sink) so the fence is unit-testable with a controllable mock sink.
async fn run_ws_writer<S>(
    mut outgoing: mpsc::Receiver<OneBotWireFrame>,
    mut sender: S,
    retire: CancellationToken,
) where
    S: Sink<Message> + Unpin,
{
    loop {
        let frame = tokio::select! {
            biased;
            _ = retire.cancelled() => break,
            frame = outgoing.recv() => match frame {
                Some(frame) => frame,
                None => break,
            },
        };
        // A frame whose `call` already timed out / was abandoned was marked by the caller: skip
        // it rather than flush it late, which — with a retry — would double-
        // deliver a side-effecting action.
        if frame.is_cancelled() {
            continue;
        }
        // Race the send itself against retirement. `biased`: an already-fired
        // retire is taken WITHOUT polling the send (so no write to the superseded socket begins);
        // a retire firing mid-send drops the send future and breaks.
        let send_result = tokio::select! {
            biased;
            _ = retire.cancelled() => break,
            result = sender.send(Message::Text(frame.into_text().into())) => result,
        };
        if send_result.is_err() {
            log::debug!("OneBot websocket writer stopped before sending queued text frame");
            break;
        }
    }
}

/// Reclaim cancelled pending entries if at least `interval` has elapsed since `*last_prune`,
/// returning the number pruned and advancing `*last_prune` only when it actually sweeps. Called by
/// the ConnectionActor on every continuing demux iteration so cleanup is driven by the loop's own
/// activity rather than the biased-last `prune_tick` select arm, which a sustained command/inbound
/// stream could starve. Time-gated so the per-iteration cost stays O(1)-amortised.
/// Extracted as a free fn so the scheduling guarantee is unit-testable without driving the full loop.
fn prune_pending_if_due(
    pending: &mut PendingCalls,
    last_prune: &mut tokio::time::Instant,
    interval: Duration,
    now: tokio::time::Instant,
) -> usize {
    if now.duration_since(*last_prune) < interval {
        return 0;
    }
    *last_prune = now;
    pending.prune_cancelled()
}

/// Apply one outbound command against the actor-owned pending table + writer.
///
/// A `Call`'s wire frame is handed to the writer FIRST, then registered — so a dead OR saturated
/// writer fails the call directly (the reply sender is still in hand) and never leaves a phantom
/// pending entry (docs/actor-runtime.md §6.2). Non-blocking throughout (the writer channel is
/// bounded + `try_send`), so the demux loop's command arm never awaits a downstream hand-off (§6.1).
/// Fast-failing on a full queue (rather than queuing) also prevents a frame from being flushed after
/// its call has already timed out.
fn apply_connection_command(
    command: ConnectionCommand,
    sink: &OneBotTextFrameSink,
    pending: &mut PendingCalls,
) {
    match command {
        ConnectionCommand::Call {
            echo,
            wire_text,
            reply,
            cancelled,
        } => {
            // The caller may have abandoned the call (timeout / external drop) before we processed
            // this Call: if its shared flag is already set, skip it entirely — don't enqueue a frame
            // or register a known-orphan pending entry. Dropping `reply` here is fine;
            // the caller has already stopped awaiting it.
            if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            // Reuse the caller-created cancel flag: the caller sets it on
            // timeout directly (mailbox-independent), and the writer skips a cancelled frame. The
            // same `Arc` backs the queued frame and the pending entry.
            let frame = OneBotWireFrame::with_cancel(wire_text, Arc::clone(&cancelled));
            match sink.enqueue(frame) {
                Ok(()) => pending.register_cancellable(echo, reply, cancelled),
                Err(error) => {
                    // The writer rejected the frame (queue full or dead) — it was never written, so
                    // this is a *definite* non-delivery, not delivery-unconfirmed (§6.4).
                    let _ = reply.send(Err(EndpointClosed {
                        reason: error.message,
                        frame_handed_off: false,
                    }));
                }
            }
        }
        ConnectionCommand::Cancel { echo } => pending.cancel(&echo),
    }
}

/// Teardown helper: close the mailbox and fail every outbound `Call` still buffered (not yet
/// registered) with `Closed`, so a call in flight at disconnect fails fast instead of waiting out
/// its full timeout (docs/actor-runtime.md §6.4). Closing the receiver also makes any later client
/// send fail fast.
fn drain_unregistered_commands(command_rx: &mut mpsc::Receiver<ConnectionCommand>, reason: &str) {
    command_rx.close();
    while let Ok(command) = command_rx.try_recv() {
        if let ConnectionCommand::Call { reply, .. } = command {
            // Still buffered in the mailbox at teardown — never handed to the writer, so the frame
            // definitely did not reach the socket (§6.4).
            let _ = reply.send(Err(EndpointClosed {
                reason: reason.to_owned(),
                frame_handed_off: false,
            }));
        }
    }
}

pub fn onebot_handshake_headers_from_header_map(headers: &HeaderMap) -> OneBotHandshakeHeaders {
    OneBotHandshakeHeaders::new(
        header_value(headers, header::AUTHORIZATION.as_str()),
        header_value(headers, X_SELF_ID),
        header_value(headers, header::USER_AGENT.as_str()),
    )
}

/// Content-free identification of an inbound frame for the payload-error WARN. This deliberately
/// carries NO frame text: the WARN fires at default log level, where the project's non-wire logs
/// stay content-free by design (see the module docs in `mod.rs`) — raw text here leaked message
/// bodies, URLs, and base64 for malformed frames. The semantic cause lives in the error itself
/// (unsupported types name the type, parse errors carry line/column); for full frame content the
/// operator opts into `onebot_wire=debug`, which traces every inbound frame at the demux.
fn frame_error_preview(message: &OneBotSocketMessage) -> String {
    match message {
        OneBotSocketMessage::Text(text) => format!("<text frame, {} bytes>", text.len()),
        OneBotSocketMessage::Binary { len } => format!("<binary frame, {len} bytes>"),
        OneBotSocketMessage::Ping { len } => format!("<ping, {len} bytes>"),
        OneBotSocketMessage::Pong { len } => format!("<pong, {len} bytes>"),
        OneBotSocketMessage::Close { reason } => format!("<close frame, reason: {reason:?}>"),
        OneBotSocketMessage::Ended => "<stream ended>".to_owned(),
    }
}

pub fn axum_message_to_onebot(message: Message) -> OneBotSocketMessage {
    match message {
        Message::Text(text) => {
            let text = text.to_string();
            // Opt-in raw-frame trace (`onebot_wire=debug`); no-op otherwise. Covers every inbound
            // frame — remote events AND API responses — since this is the sole demux conversion point.
            super::log_wire_frame("recv", &text);
            OneBotSocketMessage::Text(text)
        }
        Message::Binary(bytes) => OneBotSocketMessage::Binary { len: bytes.len() },
        Message::Ping(bytes) => OneBotSocketMessage::Ping { len: bytes.len() },
        Message::Pong(bytes) => OneBotSocketMessage::Pong { len: bytes.len() },
        Message::Close(frame) => OneBotSocketMessage::Close {
            reason: frame.map(|frame| frame.reason.to_string()),
        },
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OneBotAxumRejection {
    #[error("OneBot handshake rejected: {0}")]
    Handshake(#[from] OneBotHandshakeError),
}

impl From<OneBotEndpointAcceptError> for OneBotAxumRejection {
    fn from(error: OneBotEndpointAcceptError) -> Self {
        match error {
            OneBotEndpointAcceptError::Handshake(error) => Self::Handshake(error),
        }
    }
}

impl IntoResponse for OneBotAxumRejection {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Handshake(OneBotHandshakeError::Unauthorized) => StatusCode::UNAUTHORIZED,
            Self::Handshake(_) => StatusCode::BAD_REQUEST,
        };
        (status, self.to_string()).into_response()
    }
}

fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::{
        OneBotAxumRejection, OneBotEventForwardingApp, OverloadCounters, axum_message_to_onebot,
        frame_error_preview, onebot_handshake_headers_from_header_map, onebot_ws_router,
        run_ws_writer, spawn_onebot_inbound_router,
    };
    use axum::extract::ws::Message;
    use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
    use axum::response::IntoResponse;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    use crate::adapters::onebot::OneBotHandshakeError;
    use crate::adapters::onebot::{OneBotPipelineIgnored, OneBotPipelineInput};

    #[test]
    fn frame_error_preview_is_content_free() {
        // The payload-error WARN fires at the default log level; the descriptor must never echo
        // frame text (message bodies, URLs, base64) — only kind and size.
        let preview = frame_error_preview(&crate::app::OneBotSocketMessage::Text(
            r#"{"post_type":"message","raw_message":"S3CRET-BODY"}"#.to_string(),
        ));
        assert!(
            !preview.contains("S3CRET-BODY"),
            "frame text leaked into the preview: {preview}"
        );
        assert_eq!(preview, "<text frame, 51 bytes>");
    }
    use crate::adapters::telegram::TelegramPipelineInput;
    use crate::app::OneBotEndpointAcceptError;
    use crate::app::OneBotSocketMessage;
    use crate::app::{BridgeTransportApp, TransportFuture};

    #[derive(Clone)]
    struct FakeApp;

    impl BridgeTransportApp for FakeApp {
        type Outcome = ();
        type Error = std::convert::Infallible;

        fn handle_onebot_input<'a>(
            &'a self,
            _input: OneBotPipelineInput,
        ) -> TransportFuture<'a, Self::Outcome, Self::Error> {
            Box::pin(async { Ok(()) })
        }

        fn handle_telegram_input<'a>(
            &'a self,
            _input: TelegramPipelineInput,
        ) -> TransportFuture<'a, Self::Outcome, Self::Error> {
            Box::pin(async { Ok(()) })
        }

        fn dispatch_onebot_input<'a>(
            &'a self,
            input: OneBotPipelineInput,
        ) -> TransportFuture<'a, (), Self::Error> {
            Box::pin(async move { self.handle_onebot_input(input).await.map(|_| ()) })
        }
    }

    #[test]
    fn extracts_handshake_headers_from_axum_header_map() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret"),
        );
        headers.insert("x-self-id", HeaderValue::from_static("10001"));
        headers.insert(
            header::USER_AGENT,
            HeaderValue::from_static("LLOneBot/4.0.0"),
        );

        let extracted = onebot_handshake_headers_from_header_map(&headers);

        assert_eq!(extracted.authorization.as_deref(), Some("Bearer secret"));
        assert_eq!(extracted.x_self_id.as_deref(), Some("10001"));
        assert_eq!(extracted.user_agent.as_deref(), Some("LLOneBot/4.0.0"));
    }

    #[test]
    fn maps_axum_websocket_messages_to_transport_messages() {
        assert_eq!(
            axum_message_to_onebot(Message::Text("hello".into())),
            OneBotSocketMessage::Text("hello".to_owned())
        );
        assert_eq!(
            axum_message_to_onebot(Message::Binary(vec![1, 2, 3].into())),
            OneBotSocketMessage::Binary { len: 3 }
        );
        assert_eq!(
            axum_message_to_onebot(Message::Ping(vec![1, 2].into())),
            OneBotSocketMessage::Ping { len: 2 }
        );
        assert_eq!(
            axum_message_to_onebot(Message::Pong(vec![1].into())),
            OneBotSocketMessage::Pong { len: 1 }
        );
        assert_eq!(
            axum_message_to_onebot(Message::Close(None)),
            OneBotSocketMessage::Close { reason: None }
        );
    }

    #[test]
    fn maps_handshake_rejections_to_http_status() {
        let unauthorized = OneBotAxumRejection::from(OneBotEndpointAcceptError::Handshake(
            OneBotHandshakeError::Unauthorized,
        ))
        .into_response();
        let bad_request = OneBotAxumRejection::from(OneBotEndpointAcceptError::Handshake(
            OneBotHandshakeError::MissingSelfId,
        ))
        .into_response();

        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(bad_request.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn builds_onebot_ws_router_with_state_type() {
        let _router = onebot_ws_router::<FakeApp>();
    }

    #[derive(Clone, Default)]
    struct CountingApp {
        handled: Arc<AtomicUsize>,
        dispatched: Arc<AtomicUsize>,
    }

    impl BridgeTransportApp for CountingApp {
        type Outcome = ();
        type Error = std::convert::Infallible;

        fn handle_onebot_input<'a>(
            &'a self,
            _input: OneBotPipelineInput,
        ) -> TransportFuture<'a, Self::Outcome, Self::Error> {
            self.handled.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }

        fn handle_telegram_input<'a>(
            &'a self,
            _input: TelegramPipelineInput,
        ) -> TransportFuture<'a, Self::Outcome, Self::Error> {
            Box::pin(async { Ok(()) })
        }

        fn dispatch_onebot_input<'a>(
            &'a self,
            _input: OneBotPipelineInput,
        ) -> TransportFuture<'a, (), Self::Error> {
            self.dispatched.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    }

    fn ignored_event() -> OneBotPipelineInput {
        OneBotPipelineInput::Ignored(OneBotPipelineIgnored::UnknownPayload)
    }

    #[tokio::test]
    async fn event_forwarding_app_forwards_dispatch_to_channel_without_touching_inner() {
        let inner = CountingApp::default();
        let (event_tx, mut event_rx) = mpsc::channel::<OneBotPipelineInput>(4);
        let app = OneBotEventForwardingApp::new(
            inner.clone(),
            event_tx,
            Arc::new(OverloadCounters::default()),
        );

        app.dispatch_onebot_input(ignored_event()).await.unwrap();

        // The event was handed to the Router channel, not resolved/enqueued inline.
        assert!(event_rx.recv().await.is_some());
        assert_eq!(inner.dispatched.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn event_forwarding_app_drops_events_when_channel_is_full_without_blocking() {
        let inner = CountingApp::default();
        let (event_tx, mut event_rx) = mpsc::channel::<OneBotPipelineInput>(1);
        let overload = Arc::new(OverloadCounters::default());
        let app = OneBotEventForwardingApp::new(inner, event_tx, overload.clone());

        // First buffers; the second finds the bounded channel full and is dropped (try_send,
        // never an awaited send) so the demux loop can never block on a saturated channel.
        app.dispatch_onebot_input(ignored_event()).await.unwrap();
        app.dispatch_onebot_input(ignored_event()).await.unwrap();

        assert!(event_rx.recv().await.is_some());
        assert!(
            event_rx.try_recv().is_err(),
            "the second event must have been dropped by the full bounded channel"
        );
        // The saturated drop is counted (§6.3 diagnostics), not silently swallowed.
        assert_eq!(overload.snapshot().event_channel_saturated, 1);
    }

    #[tokio::test]
    async fn event_forwarding_app_delegates_blocking_handle_to_inner() {
        let inner = CountingApp::default();
        let (event_tx, _event_rx) = mpsc::channel::<OneBotPipelineInput>(4);
        let app = OneBotEventForwardingApp::new(
            inner.clone(),
            event_tx,
            Arc::new(OverloadCounters::default()),
        );

        app.handle_onebot_input(ignored_event()).await.unwrap();

        assert_eq!(inner.handled.load(Ordering::SeqCst), 1);
        assert_eq!(inner.dispatched.load(Ordering::SeqCst), 0);
    }

    #[derive(Clone, Default)]
    struct SequenceApp {
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl BridgeTransportApp for SequenceApp {
        type Outcome = ();
        type Error = std::convert::Infallible;

        fn handle_onebot_input<'a>(
            &'a self,
            _input: OneBotPipelineInput,
        ) -> TransportFuture<'a, Self::Outcome, Self::Error> {
            Box::pin(async { Ok(()) })
        }

        fn handle_telegram_input<'a>(
            &'a self,
            _input: TelegramPipelineInput,
        ) -> TransportFuture<'a, Self::Outcome, Self::Error> {
            Box::pin(async { Ok(()) })
        }

        fn dispatch_onebot_input<'a>(
            &'a self,
            input: OneBotPipelineInput,
        ) -> TransportFuture<'a, (), Self::Error> {
            let label = match &input {
                OneBotPipelineInput::Ignored(OneBotPipelineIgnored::LateResponse { echo }) => {
                    echo.clone().unwrap_or_default()
                }
                _ => "other".to_owned(),
            };
            self.seen.lock().unwrap().push(label);
            Box::pin(async { Ok(()) })
        }
    }

    fn labeled_event(label: &str) -> OneBotPipelineInput {
        OneBotPipelineInput::Ignored(OneBotPipelineIgnored::LateResponse {
            echo: Some(label.to_owned()),
        })
    }

    #[test]
    fn with_shutdown_token_carries_the_runtime_shutdown_token_into_state() {
        use crate::adapters::onebot::{OneBotEndpointRegistry, OneBotHandshakeConfig};
        use crate::app::OneBotEndpointAcceptor;
        use std::time::Duration;

        let token = tokio_util::sync::CancellationToken::new();
        let acceptor = OneBotEndpointAcceptor::new(
            OneBotHandshakeConfig::without_authorization(),
            Duration::from_secs(1),
        );
        let state = super::OneBotAxumState::new(acceptor, OneBotEndpointRegistry::new(), FakeApp)
            .with_shutdown_token(token.clone());

        // The connection read loops observe the very token the runtime cancels on shutdown, so a
        // shutdown reaches them (the missing link that caused the unbounded shutdown hang).
        assert!(!state.shutdown.is_cancelled());
        token.cancel();
        assert!(state.shutdown.is_cancelled());
    }

    #[tokio::test]
    async fn state_clones_and_rebinding_keep_one_lifecycle_coordinator() {
        use crate::adapters::onebot::{OneBotEndpointRegistry, OneBotHandshakeConfig};
        use crate::app::OneBotEndpointAcceptor;
        use crate::background::BackgroundTasks;
        use std::time::Duration;

        let acceptor = OneBotEndpointAcceptor::new(
            OneBotHandshakeConfig::without_authorization(),
            Duration::from_secs(1),
        );
        let state = super::OneBotAxumState::new(acceptor, OneBotEndpointRegistry::new(), FakeApp);
        let clone_before_binding = state.clone();
        let supervised = BackgroundTasks::new();
        let rebound = BackgroundTasks::new();
        let state = state.with_background_tasks(supervised.clone());

        let first = state.lifecycle_coordinator();
        let from_preexisting_clone = clone_before_binding.lifecycle_coordinator();
        assert!(first.shares_worker_with(&from_preexisting_clone));

        let rebound_state = clone_before_binding.with_background_tasks(rebound.clone());
        let after_rebind = rebound_state.lifecycle_coordinator();
        assert!(
            first.shares_worker_with(&after_rebind),
            "rebinding after lazy initialisation must not replace the infinite worker",
        );

        supervised.cancel();
        supervised.drain().await;
        rebound.cancel();
        rebound.drain().await;
    }

    /// The Router drains buffered events in FIFO order (per-connection ordering, §4.4) and,
    /// once the sole sender is dropped (the session closing), drains what is buffered and then
    /// exits — so awaiting its handle completes (the teardown contract relied on by
    /// `run_onebot_websocket_impl`).
    #[tokio::test]
    async fn inbound_router_drains_events_in_order_then_exits_on_close() {
        let app = SequenceApp::default();
        let (event_tx, router) =
            spawn_onebot_inbound_router(app.clone(), 8, Arc::new(OverloadCounters::default()));

        for label in ["1", "2", "3"] {
            event_tx.try_send(labeled_event(label)).unwrap();
        }
        drop(event_tx);
        router.await.unwrap();

        assert_eq!(
            app.seen.lock().unwrap().as_slice(),
            &["1".to_owned(), "2".to_owned(), "3".to_owned()]
        );
    }

    // --- ConnectionActor command-handling helpers (the §6.2 no-lock outbound path) ---

    use crate::adapters::onebot::{
        ConnectionCommand, EndpointClosed, OneBotTextFrameSink, PendingCalls,
    };
    use tokio::sync::oneshot;

    #[test]
    fn apply_command_registers_call_and_forwards_wire_frame() {
        let (sink, mut outgoing) = OneBotTextFrameSink::channel();
        let mut pending = PendingCalls::new();
        let (reply_tx, _reply_rx) = oneshot::channel();

        super::apply_connection_command(
            ConnectionCommand::call("tp-1".to_owned(), "wire".to_owned(), reply_tx).0,
            &sink,
            &mut pending,
        );

        assert_eq!(pending.len(), 1);
        assert_eq!(outgoing.try_recv().unwrap().text(), "wire");
    }

    #[tokio::test]
    async fn cancel_marks_a_still_queued_frame_so_the_writer_skips_it() {
        // Regression: a frame queued behind a parked writer whose `call` then times
        // out must NOT be flushed late (which, with a user retry, would double-deliver). The
        // timeout's `Cancel` marks the still-queued frame so the writer skips it.
        let (sink, mut outgoing) = OneBotTextFrameSink::channel();
        let mut pending = PendingCalls::new();
        let (reply_tx, _reply_rx) = oneshot::channel();

        // 1) send_msg is queued to the (parked) writer and registered with its cancel handle.
        super::apply_connection_command(
            ConnectionCommand::call("tp-1".to_owned(), "wire".to_owned(), reply_tx).0,
            &sink,
            &mut pending,
        );
        assert_eq!(pending.len(), 1);

        // 2) Caller times out → Cancel arrives before the writer drained the frame.
        super::apply_connection_command(
            ConnectionCommand::Cancel {
                echo: "tp-1".to_owned(),
            },
            &sink,
            &mut pending,
        );
        assert_eq!(pending.len(), 0);

        // 3) The frame is still in the queue, but now marked cancelled, so the writer loop skips it.
        let frame = outgoing
            .try_recv()
            .expect("the frame is still queued when the writer was parked");
        assert!(
            frame.is_cancelled(),
            "a timed-out frame must be marked so the writer skips it instead of late-sending"
        );
    }

    #[tokio::test]
    async fn caller_cancel_flag_skips_queued_frame_without_a_cancel_command() {
        // Regression: the caller holds the cancel flag, so a timed-out call cancels
        // its still-queued frame even if the command mailbox is saturated and `try_send(Cancel)` is
        // dropped — no Cancel command is sent here; the caller sets the shared flag directly.
        let (sink, mut outgoing) = OneBotTextFrameSink::channel();
        let mut pending = PendingCalls::new();
        let (reply_tx, _reply_rx) = oneshot::channel();
        let (command, cancelled) =
            ConnectionCommand::call("tp-1".to_owned(), "wire".to_owned(), reply_tx);

        super::apply_connection_command(command, &sink, &mut pending);
        assert_eq!(pending.len(), 1);

        // Caller times out and sets the shared flag directly — no Cancel command travels the mailbox.
        cancelled.store(true, std::sync::atomic::Ordering::Release);

        let frame = outgoing
            .try_recv()
            .expect("the frame is still queued when the writer was parked");
        assert!(
            frame.is_cancelled(),
            "the caller-held flag must cancel the queued frame without a Cancel command",
        );
    }

    #[tokio::test]
    async fn apply_command_fails_call_with_closed_when_writer_is_gone() {
        let (sink, outgoing) = OneBotTextFrameSink::channel();
        drop(outgoing); // writer task gone → sink.send fails
        let mut pending = PendingCalls::new();
        let (reply_tx, reply_rx) = oneshot::channel();

        super::apply_connection_command(
            ConnectionCommand::call("tp-1".to_owned(), "wire".to_owned(), reply_tx).0,
            &sink,
            &mut pending,
        );

        // Write-before-register (E.1): a dead writer fails the call with Closed and leaves NO
        // phantom pending entry.
        assert_eq!(pending.len(), 0);
        assert!(matches!(
            reply_rx.await.unwrap(),
            Err(EndpointClosed { .. })
        ));
    }

    #[tokio::test]
    async fn apply_command_fails_call_when_writer_queue_is_full() {
        // A peer that stops reading leaves the bounded writer queue full. The §6.2 fast-fail must
        // reject the call (no phantom pending; reply carries the overloaded reason) rather than
        // queue a frame that could be flushed after the call has already timed out — which, with a
        // user retry, would double-deliver a side-effecting action such as `send_msg`.
        let (sink, _outgoing) = OneBotTextFrameSink::channel(); // receiver kept (Full, not Closed)
        while sink.send("filler".to_owned()).is_ok() {} // saturate the bounded queue
        let mut pending = PendingCalls::new();
        let (reply_tx, reply_rx) = oneshot::channel();

        super::apply_connection_command(
            ConnectionCommand::call("tp-1".to_owned(), "wire".to_owned(), reply_tx).0,
            &sink,
            &mut pending,
        );

        assert_eq!(
            pending.len(),
            0,
            "a saturated writer must not leave a phantom pending entry",
        );
        let Err(EndpointClosed {
            reason,
            frame_handed_off,
        }) = reply_rx.await.unwrap()
        else {
            panic!("expected a fast-fail Closed reply for a saturated writer");
        };
        assert!(reason.contains("full"), "got: {reason}");
        // A rejected frame was never written → definite non-delivery, not unconfirmed.
        assert!(!frame_handed_off);
    }

    #[test]
    fn apply_command_cancel_removes_pending_entry() {
        let (sink, _outgoing) = OneBotTextFrameSink::channel();
        let mut pending = PendingCalls::new();
        let (reply_tx, _reply_rx) = oneshot::channel();
        pending.register("tp-1".to_owned(), reply_tx);

        super::apply_connection_command(
            ConnectionCommand::Cancel {
                echo: "tp-1".to_owned(),
            },
            &sink,
            &mut pending,
        );

        assert_eq!(pending.len(), 0);
    }

    #[tokio::test]
    async fn drain_unregistered_fails_buffered_calls_with_closed() {
        let (tx, mut rx) = mpsc::channel::<ConnectionCommand>(8);
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.try_send(ConnectionCommand::call("tp-1".to_owned(), "wire".to_owned(), reply_tx).0)
            .unwrap();
        tx.try_send(ConnectionCommand::Cancel {
            echo: "tp-2".to_owned(),
        })
        .unwrap();

        super::drain_unregistered_commands(&mut rx, "teardown");

        // The buffered Call's waiter is failed with Closed (E.4) instead of waiting out its timeout.
        assert!(matches!(
            reply_rx.await.unwrap(),
            Err(EndpointClosed { reason, frame_handed_off: false }) if reason == "teardown"
        ));
        // The receiver is closed, so any later client send fails fast.
        assert!(
            tx.try_send(ConnectionCommand::Cancel {
                echo: "x".to_owned()
            })
            .is_err()
        );
    }

    /// A controllable mock sink for the writer generation-fence test. Its `poll_ready` parks forever
    /// (after signalling once that the writer reached the send), so `start_send` is reached ONLY if
    /// the writer commits a write — which, after retirement, it must not. Records every committed
    /// frame so the test can assert none was written.
    #[derive(Clone)]
    struct ParkingSink {
        committed: Arc<Mutex<Vec<String>>>,
        entered_send: Arc<tokio::sync::Notify>,
    }

    impl futures_util::Sink<Message> for ParkingSink {
        type Error = std::convert::Infallible;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            // Signal that the writer dequeued a frame and entered the send, then park: only the
            // writer's retire arm can wake it now, so the test controls the exact fence moment.
            self.entered_send.notify_one();
            std::task::Poll::Pending
        }

        fn start_send(self: std::pin::Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            if let Message::Text(text) = item {
                self.committed.lock().unwrap().push(text.to_string());
            }
            Ok(())
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn writer_does_not_begin_a_send_after_retirement() {
        // The writer must race the SEND against retirement, not only the dequeue. This
        // drives the exact dequeued-but-send-not-started window: a frame is enqueued while the
        // connection is still current, the writer dequeues it and enters the send (parked in the
        // mock's `poll_ready`), THEN retirement fires. The writer must break WITHOUT committing the
        // write to the now-superseded old socket.
        use tokio_util::sync::CancellationToken;

        use crate::adapters::onebot::OneBotTextFrameSink;

        let (sink, outgoing) = OneBotTextFrameSink::channel();
        let retire = CancellationToken::new();
        let committed = Arc::new(Mutex::new(Vec::new()));
        let entered_send = Arc::new(tokio::sync::Notify::new());
        let mock = ParkingSink {
            committed: committed.clone(),
            entered_send: entered_send.clone(),
        };

        // Enqueue BEFORE retiring, so the dequeue arm passes and the writer reaches the send.
        sink.send("side-effecting-frame".to_owned()).unwrap();
        let writer = tokio::spawn(run_ws_writer(outgoing, mock, retire.clone()));

        // Wait until the writer has dequeued the frame and entered the (parked) send.
        entered_send.notified().await;

        // Retire AFTER dequeue, BEFORE the send commits: the writer must abandon the write.
        retire.cancel();
        let _ = writer.await;

        assert!(
            committed.lock().unwrap().is_empty(),
            "after retirement the writer must NOT begin a new write to the superseded old socket",
        );
    }

    #[tokio::test]
    async fn prune_pending_if_due_is_time_gated_and_reclaims_when_due() {
        // The actor's cleanup must NOT depend on the starvable `prune_tick` select arm — it
        // runs this time-gated sweep on EVERY continuing demux iteration. Before the interval elapses
        // it is a no-op; once elapsed it reclaims cancelled entries and advances the gate. Driving it
        // per-iteration is what makes the reclaim independent of a sustained command/inbound stream.
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        use tokio::sync::oneshot;

        use crate::adapters::onebot::PendingCalls;

        let mut pending = PendingCalls::new();
        let (tx_live, _rx_live) = oneshot::channel();
        pending.register_cancellable("live".to_owned(), tx_live, Arc::new(AtomicBool::new(false)));
        let (tx_dead, _rx_dead) = oneshot::channel();
        let dead = Arc::new(AtomicBool::new(false));
        pending.register_cancellable("dead".to_owned(), tx_dead, Arc::clone(&dead));
        dead.store(true, Ordering::Release); // caller abandoned it; its `Cancel` was lost (full mailbox)

        let interval = Duration::from_secs(5);
        let base = tokio::time::Instant::now();
        let mut last_prune = base;

        // Not yet due: no-op, nothing reclaimed, gate unchanged.
        assert_eq!(
            super::prune_pending_if_due(&mut pending, &mut last_prune, interval, base),
            0
        );
        assert_eq!(pending.len(), 2);
        assert_eq!(last_prune, base);

        // Due (>= interval elapsed): the cancelled entry is reclaimed, the live one kept, gate advanced.
        let now = base + interval;
        assert_eq!(
            super::prune_pending_if_due(&mut pending, &mut last_prune, interval, now),
            1
        );
        assert_eq!(pending.len(), 1);
        assert_eq!(last_prune, now);

        // Immediately after a sweep it is gated again (no repeated O(n) sweeps under a busy loop).
        assert_eq!(
            super::prune_pending_if_due(&mut pending, &mut last_prune, interval, now),
            0
        );
    }
}
