use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use tokio::sync::mpsc;

use crate::adapters::onebot::protocol::AccountOnlineObservation;
use crate::adapters::onebot::{
    ConnectionCommand, EndpointHandleError, OneBotEndpointClient, OneBotEndpointCore,
    OneBotEndpointParts, OneBotEndpointRegistration, OneBotEndpointRegistry, OneBotHandshakeConfig,
    OneBotHandshakeError, OneBotHandshakeHeaders, OneBotPipelineIgnored, OneBotPipelineIngress,
    OneBotPipelineIngressError, OneBotPipelineInput, PendingCalls, RouterDropReason,
};
use crate::adapters::telegram::{
    TelegramIncomingUpdate, TelegramPipelineIgnored, TelegramPipelineIngress, TelegramPipelineInput,
};
use crate::app::effects::{
    IgnoreOneBotConnectHook, IgnoreOneBotLifecycleSink, OneBotConnectHook, OneBotLifecycleSink,
};
use crate::app::endpoint_lifecycle_coordinator::{
    EndpointLifecycleCoordinator, EndpointLifecycleNotification,
};
use crate::app::runtime::{BridgeApp, BridgeAppError, BridgeAppOutcome};
use crate::background::BackgroundTasks;
use crate::delivery::{OneBotSender, TelegramSender};
use crate::domain::Endpoint;
use crate::pipelines::{ArchiveTopicCreator, StoreCommandApplier};
use crate::services::ResolvedMessageEnricher;

pub type TransportFuture<'a, O, E> = Pin<Box<dyn Future<Output = Result<O, E>> + Send + 'a>>;

pub trait BridgeTransportApp {
    type Outcome;
    /// Bounded `Display` so the transport read loop / Router can log a dropped dispatch's cause.
    /// Every impl uses `BridgeAppError` or `Infallible`, both `Display`.
    type Error: std::fmt::Display;

    fn handle_onebot_input<'a>(
        &'a self,
        input: OneBotPipelineInput,
    ) -> TransportFuture<'a, Self::Outcome, Self::Error>;

    fn handle_telegram_input<'a>(
        &'a self,
        input: TelegramPipelineInput,
    ) -> TransportFuture<'a, Self::Outcome, Self::Error>;

    /// Dispatch an OneBot input without blocking on the pipeline outcome.
    ///
    /// The live connection read loop uses this so it never parks on a pipeline whose API
    /// response it is itself responsible for demuxing (the OneBot media deadlock).
    /// `BridgeApp` enqueues and resolves the outcome on a detached task; test doubles whose
    /// pipelines never call back over the same connection may simply delegate to the
    /// blocking `handle_onebot_input`.
    fn dispatch_onebot_input<'a>(
        &'a self,
        input: OneBotPipelineInput,
    ) -> TransportFuture<'a, (), Self::Error>;

    /// Dispatch a Telegram input without blocking on the pipeline outcome.
    ///
    /// The live Telegram update pump uses this so a slow per-chat pipeline (e.g. a media
    /// download) does not serialise the whole update stream — different chats then bridge
    /// concurrently (see `docs/actor-runtime.md` §4.5). The default delegates to the blocking
    /// `handle_telegram_input`, which is fine for test doubles and any caller that wants the
    /// outcome; `BridgeApp` overrides it to enqueue the message and resolve on a detached task
    /// (control inputs are still handled inline).
    fn dispatch_telegram_input<'a>(
        &'a self,
        input: TelegramPipelineInput,
    ) -> TransportFuture<'a, (), Self::Error> {
        // Take the (already-`Send`, `'a`-bound) future first and move *it* into the block, rather
        // than capturing `&self` across the await — the latter would require `Self: Sync`, which
        // the trait does not bound.
        let handled = self.handle_telegram_input(input);
        Box::pin(async move { handled.await.map(|_| ()) })
    }

    /// Classify a failed [`dispatch_onebot_input`](Self::dispatch_onebot_input) for the per-connection
    /// Router's overload accounting: distinguish source-lane saturation (back-pressure the runtime
    /// is shedding) from a store/resolve/other pipeline error, so the two are counted and logged
    /// apart rather than conflated. The default treats every error as
    /// [`RouterDropReason::Other`]; `BridgeApp` overrides it to detect a full lane mailbox.
    fn classify_onebot_dispatch_drop(_error: &Self::Error) -> RouterDropReason {
        RouterDropReason::Other
    }
}

impl<A, TG, OB, TC, SA, RE, TE> BridgeTransportApp for BridgeApp<A, TG, OB, TC, SA, RE, TE>
where
    A: ArchiveTopicCreator + Clone + 'static,
    TG: TelegramSender + Clone + 'static,
    OB: OneBotSender + Clone + 'static,
    TC: crate::adapters::telegram::TelegramControlSendClient + Clone + Send + Sync + 'static,
    SA: StoreCommandApplier + Clone + 'static,
    RE: ResolvedMessageEnricher + Clone + 'static,
    TE: ResolvedMessageEnricher + Clone + 'static,
{
    type Outcome = BridgeAppOutcome;
    type Error = BridgeAppError;

    fn handle_onebot_input<'a>(
        &'a self,
        input: OneBotPipelineInput,
    ) -> TransportFuture<'a, Self::Outcome, Self::Error> {
        Box::pin(async move { BridgeApp::handle_onebot_input(self, input).await })
    }

    fn dispatch_onebot_input<'a>(
        &'a self,
        input: OneBotPipelineInput,
    ) -> TransportFuture<'a, (), Self::Error> {
        Box::pin(async move { BridgeApp::dispatch_onebot_input(self, input).await })
    }

    fn handle_telegram_input<'a>(
        &'a self,
        input: TelegramPipelineInput,
    ) -> TransportFuture<'a, Self::Outcome, Self::Error> {
        Box::pin(async move { BridgeApp::handle_telegram_input(self, input).await })
    }

    fn dispatch_telegram_input<'a>(
        &'a self,
        input: TelegramPipelineInput,
    ) -> TransportFuture<'a, (), Self::Error> {
        Box::pin(async move { BridgeApp::dispatch_telegram_input(self, input).await })
    }

    fn classify_onebot_dispatch_drop(error: &Self::Error) -> RouterDropReason {
        classify_bridge_app_dispatch_drop(error)
    }
}

/// Classify a [`BridgeAppError`] from a failed OneBot dispatch into a [`RouterDropReason`] for the
/// Router's overload accounting: a *full* lane mailbox or the global lane ceiling is capacity
/// back-pressure; a first-contact admission denial is an intentional policy drop (logged
/// rate-limited — a hostile flood makes one per item); resolve/render/deliver errors and lane
/// teardown (ShuttingDown / WorkerStopped / ResultDropped) are genuine failures counted separately.
fn classify_bridge_app_dispatch_drop(error: &BridgeAppError) -> RouterDropReason {
    use crate::app::bridge::BridgeDispatchError;
    use crate::delivery::DeliveryLaneError;
    use crate::pipelines::remote_to_telegram::RemoteToTelegramResolveError;
    use crate::pipelines::remote_to_telegram_event::RemoteToTelegramEventResolveError;
    use crate::pipelines::{RemoteToTelegramEventPipelineError, RemoteToTelegramPipelineError};

    match error {
        BridgeAppError::Bridge(BridgeDispatchError::RemoteToTelegram(
            RemoteToTelegramPipelineError::Lane(
                DeliveryLaneError::LaneFull | DeliveryLaneError::AtCapacity,
            ),
        ))
        | BridgeAppError::Bridge(BridgeDispatchError::RemoteToTelegramEvent(
            RemoteToTelegramEventPipelineError::Lane(
                DeliveryLaneError::LaneFull | DeliveryLaneError::AtCapacity,
            ),
        )) => RouterDropReason::LaneSaturated,
        BridgeAppError::Bridge(BridgeDispatchError::RemoteToTelegram(
            RemoteToTelegramPipelineError::Resolve(
                RemoteToTelegramResolveError::NewChatRateLimited
                | RemoteToTelegramResolveError::OversizedChatKey,
            ),
        ))
        | BridgeAppError::Bridge(BridgeDispatchError::RemoteToTelegramEvent(
            RemoteToTelegramEventPipelineError::Resolve(
                RemoteToTelegramEventResolveError::NewChatRateLimited
                | RemoteToTelegramEventResolveError::OversizedChatKey,
            ),
        )) => RouterDropReason::AdmissionDenied,
        _ => RouterDropReason::Other,
    }
}

#[derive(Clone)]
pub struct OneBotPayloadIngress<A> {
    endpoint: OneBotEndpointCore,
    ingress: OneBotPipelineIngress,
    app: A,
}

impl<A> OneBotPayloadIngress<A>
where
    A: BridgeTransportApp,
{
    pub fn new(endpoint: OneBotEndpointCore, ingress: OneBotPipelineIngress, app: A) -> Self {
        Self {
            endpoint,
            ingress,
            app,
        }
    }

    pub fn from_endpoint_parts(parts: &OneBotEndpointParts, app: A) -> Self {
        Self::new(parts.endpoint(), parts.ingress(), app)
    }

    pub fn ingress(&self) -> &OneBotPipelineIngress {
        &self.ingress
    }

    pub async fn handle_text(
        &self,
        text: &str,
        pending: &mut PendingCalls,
    ) -> Result<OneBotIngressOutcome<A::Outcome>, OneBotIngressError<A::Error>> {
        let incoming = self
            .endpoint
            .handle_text(text, pending)
            .map_err(OneBotIngressError::Endpoint)?;
        let input = self
            .ingress
            .accept(incoming)
            .map_err(OneBotIngressError::Pipeline)?;

        match input {
            OneBotPipelineInput::Ignored(reason) => Ok(OneBotIngressOutcome::Ignored(reason)),
            OneBotPipelineInput::AccountOnline(observation) => {
                Ok(OneBotIngressOutcome::AccountOnline(observation))
            }
            other => self
                .app
                .handle_onebot_input(other)
                .await
                .map(OneBotIngressOutcome::Handled)
                .map_err(OneBotIngressError::App),
        }
    }

    /// Like [`Self::handle_text`] but dispatches non-ignored inputs without blocking on
    /// the pipeline outcome. Response/late/unknown payloads are still demuxed inline against the
    /// actor-owned `pending` table (resolving pending API calls); only events are dispatched.
    pub async fn dispatch_text(
        &self,
        text: &str,
        pending: &mut PendingCalls,
    ) -> Result<OneBotIngressOutcome<()>, OneBotIngressError<A::Error>> {
        // Capture before classify/normalize so the timing line's `recv` reflects parse+normalize CPU.
        let wire_recv_at = std::time::Instant::now();
        let incoming = self
            .endpoint
            .handle_text(text, pending)
            .map_err(OneBotIngressError::Endpoint)?;
        let input = self
            .ingress
            .accept(incoming)
            .map_err(OneBotIngressError::Pipeline)?;
        input.stamp_wire_recv(wire_recv_at);

        match input {
            OneBotPipelineInput::Ignored(reason) => Ok(OneBotIngressOutcome::Ignored(reason)),
            OneBotPipelineInput::AccountOnline(observation) => {
                Ok(OneBotIngressOutcome::AccountOnline(observation))
            }
            other => self
                .app
                .dispatch_onebot_input(other)
                .await
                .map(OneBotIngressOutcome::Handled)
                .map_err(OneBotIngressError::App),
        }
    }

    pub fn handle_close(&self, reason: impl Into<String>, pending: &mut PendingCalls) {
        pending.close(reason);
    }
}

#[derive(Clone)]
pub struct OneBotSocketIngress<A> {
    payload: OneBotPayloadIngress<A>,
}

impl<A> OneBotSocketIngress<A>
where
    A: BridgeTransportApp,
{
    pub fn new(payload: OneBotPayloadIngress<A>) -> Self {
        Self { payload }
    }

    pub fn from_endpoint_parts(parts: &OneBotEndpointParts, app: A) -> Self {
        Self::new(OneBotPayloadIngress::from_endpoint_parts(parts, app))
    }

    pub fn payload(&self) -> &OneBotPayloadIngress<A> {
        &self.payload
    }

    pub async fn handle_message(
        &self,
        message: OneBotSocketMessage,
        pending: &mut PendingCalls,
    ) -> Result<OneBotSocketOutcome<A::Outcome>, OneBotSocketError<A::Error>> {
        match message {
            OneBotSocketMessage::Text(text) => self
                .payload
                .handle_text(&text, pending)
                .await
                .map(OneBotSocketOutcome::Payload)
                .map_err(OneBotSocketError::Payload),
            OneBotSocketMessage::Binary { len } => {
                Ok(OneBotSocketOutcome::Ignored(OneBotSocketIgnored::Binary {
                    len,
                }))
            }
            OneBotSocketMessage::Ping { len } => {
                Ok(OneBotSocketOutcome::Ignored(OneBotSocketIgnored::Ping {
                    len,
                }))
            }
            OneBotSocketMessage::Pong { len } => {
                Ok(OneBotSocketOutcome::Ignored(OneBotSocketIgnored::Pong {
                    len,
                }))
            }
            OneBotSocketMessage::Close { reason } => {
                self.payload
                    .handle_close(close_reason(reason.as_deref()), pending);
                Ok(OneBotSocketOutcome::Closed)
            }
            OneBotSocketMessage::Ended => {
                self.payload.handle_close("websocket stream ended", pending);
                Ok(OneBotSocketOutcome::Closed)
            }
        }
    }

    /// Like [`Self::handle_message`] but routes text payloads through
    /// [`OneBotPayloadIngress::dispatch_text`] (non-blocking pipeline dispatch).
    pub async fn dispatch_message(
        &self,
        message: OneBotSocketMessage,
        pending: &mut PendingCalls,
    ) -> Result<OneBotSocketOutcome<()>, OneBotSocketError<A::Error>> {
        match message {
            OneBotSocketMessage::Text(text) => self
                .payload
                .dispatch_text(&text, pending)
                .await
                .map(OneBotSocketOutcome::Payload)
                .map_err(OneBotSocketError::Payload),
            OneBotSocketMessage::Binary { len } => {
                Ok(OneBotSocketOutcome::Ignored(OneBotSocketIgnored::Binary {
                    len,
                }))
            }
            OneBotSocketMessage::Ping { len } => {
                Ok(OneBotSocketOutcome::Ignored(OneBotSocketIgnored::Ping {
                    len,
                }))
            }
            OneBotSocketMessage::Pong { len } => {
                Ok(OneBotSocketOutcome::Ignored(OneBotSocketIgnored::Pong {
                    len,
                }))
            }
            OneBotSocketMessage::Close { reason } => {
                self.payload
                    .handle_close(close_reason(reason.as_deref()), pending);
                Ok(OneBotSocketOutcome::Closed)
            }
            OneBotSocketMessage::Ended => {
                self.payload.handle_close("websocket stream ended", pending);
                Ok(OneBotSocketOutcome::Closed)
            }
        }
    }
}

pub struct OneBotEndpointSession<A, L = IgnoreOneBotLifecycleSink, H = IgnoreOneBotConnectHook>
where
    A: BridgeTransportApp,
    L: OneBotLifecycleSink,
    H: OneBotConnectHook<OneBotEndpointClient>,
{
    endpoint: Endpoint,
    socket: OneBotSocketIngress<A>,
    registration: Option<OneBotEndpointRegistration<OneBotEndpointClient>>,
    lifecycle: L,
    connect_hook: H,
    /// Live Axum sessions submit all lifecycle events to one server-scoped ordered worker. Public
    /// direct-session constructors leave this `None` and retain their legacy background-spawn
    /// behaviour for API compatibility.
    lifecycle_coordinator: Option<EndpointLifecycleCoordinator>,
    /// Last KNOWN account online state observed from this connection's heartbeats (`None` until the
    /// first known boolean). Per-session by design: the demux owns one `&mut` session and processes
    /// frames serially, so a plain field suffices (no atomic/lock). A reconnect builds a fresh
    /// session and re-baselines. Drives the transition decision in [`Self::observe_account_online`].
    last_known_online: Option<bool>,
    /// Test-only record of the most recent `(previous, online, observed_at)` the transition predicate
    /// accepted, so a production-path test can prove `observe_account_online` actually invokes the
    /// transition decision AND threads the observation time through (deleting the predicate block
    /// leaves this `None` and fails the test). Not compiled into production.
    #[cfg(test)]
    last_transition: Option<(Option<bool>, bool, Option<i64>)>,
    /// Supervision-tree handle the teardown disconnect notification is spawned onto, so the
    /// Telegram round-trip never runs on the demux/read task (docs/actor-runtime.md §6.1) while
    /// staying tracked + cancellable by shutdown. Defaults to a standalone handle for tests and
    /// any caller that does not wire one; the server threads the runtime's handle in.
    background: BackgroundTasks,
}

#[derive(Debug, Clone)]
pub struct OneBotEndpointAcceptor {
    handshake: OneBotHandshakeConfig,
    call_timeout: Duration,
    outbound_wire_budget: crate::adapters::onebot::OneBotOutboundWireBudget,
}

impl OneBotEndpointAcceptor {
    pub fn new(handshake: OneBotHandshakeConfig, call_timeout: Duration) -> Self {
        Self {
            handshake,
            call_timeout,
            outbound_wire_budget: crate::adapters::onebot::OneBotOutboundWireBudget::default(),
        }
    }

    pub fn with_outbound_wire_budget(
        mut self,
        budget: crate::adapters::onebot::OneBotOutboundWireBudget,
    ) -> Self {
        self.outbound_wire_budget = budget;
        self
    }

    pub fn handshake(&self) -> &OneBotHandshakeConfig {
        &self.handshake
    }

    pub fn call_timeout(&self) -> Duration {
        self.call_timeout
    }

    pub async fn accept<A>(
        &self,
        headers: &OneBotHandshakeHeaders,
        command_tx: mpsc::Sender<ConnectionCommand>,
        next_echo: Arc<AtomicU64>,
        registry: &OneBotEndpointRegistry<OneBotEndpointClient>,
        app: A,
    ) -> Result<OneBotEndpointSession<A>, OneBotEndpointAcceptError>
    where
        A: BridgeTransportApp,
    {
        self.accept_with_lifecycle(
            headers,
            command_tx,
            next_echo,
            registry,
            app,
            IgnoreOneBotLifecycleSink,
        )
        .await
    }

    pub async fn accept_with_lifecycle<A, L>(
        &self,
        headers: &OneBotHandshakeHeaders,
        command_tx: mpsc::Sender<ConnectionCommand>,
        next_echo: Arc<AtomicU64>,
        registry: &OneBotEndpointRegistry<OneBotEndpointClient>,
        app: A,
        lifecycle: L,
    ) -> Result<OneBotEndpointSession<A, L>, OneBotEndpointAcceptError>
    where
        A: BridgeTransportApp,
        L: OneBotLifecycleSink + Clone + Send + Sync + 'static,
    {
        self.accept_with_hooks(
            headers,
            command_tx,
            next_echo,
            registry,
            app,
            lifecycle,
            IgnoreOneBotConnectHook,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn accept_with_hooks<A, L, H>(
        &self,
        headers: &OneBotHandshakeHeaders,
        command_tx: mpsc::Sender<ConnectionCommand>,
        next_echo: Arc<AtomicU64>,
        registry: &OneBotEndpointRegistry<OneBotEndpointClient>,
        app: A,
        lifecycle: L,
        connect_hook: H,
    ) -> Result<OneBotEndpointSession<A, L, H>, OneBotEndpointAcceptError>
    where
        A: BridgeTransportApp,
        L: OneBotLifecycleSink + Clone + Send + Sync + 'static,
        H: OneBotConnectHook<OneBotEndpointClient>,
    {
        self.accept_with_hooks_inner(
            headers,
            command_tx,
            next_echo,
            registry,
            app,
            lifecycle,
            connect_hook,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn accept_with_hooks_and_coordinator<A, L, H>(
        &self,
        headers: &OneBotHandshakeHeaders,
        command_tx: mpsc::Sender<ConnectionCommand>,
        next_echo: Arc<AtomicU64>,
        registry: &OneBotEndpointRegistry<OneBotEndpointClient>,
        app: A,
        lifecycle: L,
        connect_hook: H,
        lifecycle_coordinator: EndpointLifecycleCoordinator,
    ) -> Result<OneBotEndpointSession<A, L, H>, OneBotEndpointAcceptError>
    where
        A: BridgeTransportApp,
        L: OneBotLifecycleSink + Clone + Send + Sync + 'static,
        H: OneBotConnectHook<OneBotEndpointClient>,
    {
        self.accept_with_hooks_inner(
            headers,
            command_tx,
            next_echo,
            registry,
            app,
            lifecycle,
            connect_hook,
            Some(lifecycle_coordinator),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn accept_with_hooks_inner<A, L, H>(
        &self,
        headers: &OneBotHandshakeHeaders,
        command_tx: mpsc::Sender<ConnectionCommand>,
        next_echo: Arc<AtomicU64>,
        registry: &OneBotEndpointRegistry<OneBotEndpointClient>,
        app: A,
        lifecycle: L,
        connect_hook: H,
        lifecycle_coordinator: Option<EndpointLifecycleCoordinator>,
    ) -> Result<OneBotEndpointSession<A, L, H>, OneBotEndpointAcceptError>
    where
        A: BridgeTransportApp,
        L: OneBotLifecycleSink + Clone + Send + Sync + 'static,
        H: OneBotConnectHook<OneBotEndpointClient>,
    {
        let identity = self
            .handshake
            .identify_endpoint(headers)
            .map_err(OneBotEndpointAcceptError::Handshake)?;
        Ok(OneBotEndpointSession::with_hooks_inner(
            identity.endpoint,
            command_tx,
            next_echo,
            self.call_timeout,
            self.outbound_wire_budget,
            registry,
            app,
            lifecycle,
            connect_hook,
            lifecycle_coordinator,
        )
        .await)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OneBotEndpointAcceptError {
    #[error("failed to accept OneBot endpoint: {0}")]
    Handshake(OneBotHandshakeError),
}

impl<A> OneBotEndpointSession<A>
where
    A: BridgeTransportApp,
{
    pub async fn new(
        endpoint: Endpoint,
        command_tx: mpsc::Sender<ConnectionCommand>,
        next_echo: Arc<AtomicU64>,
        timeout: Duration,
        registry: &OneBotEndpointRegistry<OneBotEndpointClient>,
        app: A,
    ) -> Self {
        Self::with_lifecycle(
            endpoint,
            command_tx,
            next_echo,
            timeout,
            registry,
            app,
            IgnoreOneBotLifecycleSink,
        )
        .await
    }
}

impl<A, L> OneBotEndpointSession<A, L, IgnoreOneBotConnectHook>
where
    A: BridgeTransportApp,
    // Matches the tighter bound on the main impl block (so the teardown notify can spawn); see the
    // comment there. `with_lifecycle` delegates straight to `with_hooks`.
    L: OneBotLifecycleSink + Clone + Send + Sync + 'static,
{
    pub async fn with_lifecycle(
        endpoint: Endpoint,
        command_tx: mpsc::Sender<ConnectionCommand>,
        next_echo: Arc<AtomicU64>,
        timeout: Duration,
        registry: &OneBotEndpointRegistry<OneBotEndpointClient>,
        app: A,
        lifecycle: L,
    ) -> OneBotEndpointSession<A, L> {
        OneBotEndpointSession::with_hooks(
            endpoint,
            command_tx,
            next_echo,
            timeout,
            registry,
            app,
            lifecycle,
            IgnoreOneBotConnectHook,
        )
        .await
    }
}

impl<A, L, H> OneBotEndpointSession<A, L, H>
where
    A: BridgeTransportApp,
    // `Clone + Send + Sync + 'static` (beyond the bare `OneBotLifecycleSink`) is what lets the
    // teardown path spawn the disconnect notification onto `BackgroundTasks` instead of awaiting
    // it on the demux task (§6.1). Every real sink already meets this: `IgnoreOneBotLifecycleSink`
    // (unit, `Clone + Copy`) and the production `OneBotLifecycleNotifySink<N>` (`#[derive(Clone)]`),
    // and the demux loop in `run_onebot_websocket_impl` already requires it of `L`.
    L: OneBotLifecycleSink + Clone + Send + Sync + 'static,
    H: OneBotConnectHook<OneBotEndpointClient>,
{
    #[allow(clippy::too_many_arguments)]
    pub async fn with_hooks(
        endpoint: Endpoint,
        command_tx: mpsc::Sender<ConnectionCommand>,
        next_echo: Arc<AtomicU64>,
        timeout: Duration,
        registry: &OneBotEndpointRegistry<OneBotEndpointClient>,
        app: A,
        lifecycle: L,
        connect_hook: H,
    ) -> Self {
        Self::with_hooks_inner(
            endpoint,
            command_tx,
            next_echo,
            timeout,
            crate::adapters::onebot::OneBotOutboundWireBudget::default(),
            registry,
            app,
            lifecycle,
            connect_hook,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn with_hooks_inner(
        endpoint: Endpoint,
        command_tx: mpsc::Sender<ConnectionCommand>,
        next_echo: Arc<AtomicU64>,
        timeout: Duration,
        outbound_wire_budget: crate::adapters::onebot::OneBotOutboundWireBudget,
        registry: &OneBotEndpointRegistry<OneBotEndpointClient>,
        app: A,
        lifecycle: L,
        connect_hook: H,
        lifecycle_coordinator: Option<EndpointLifecycleCoordinator>,
    ) -> Self {
        // Fetch the endpoint's registry-owned budgets (shared across reconnect generations)
        // BEFORE building the client, so this generation and any retained old-generation
        // clone draw from the SAME byte + slot pools.
        let budgets = registry.budgets_for(&endpoint).await;
        let parts =
            OneBotEndpointParts::new(endpoint.clone(), command_tx, next_echo, timeout, budgets)
                .with_outbound_wire_budget(outbound_wire_budget);
        let registration = match lifecycle_coordinator.as_ref() {
            Some(coordinator) => {
                let coordinator = coordinator.clone();
                registry
                    .register_parts_with_commit(&parts, move |endpoint, generation| {
                        coordinator.try_submit(
                            endpoint.clone(),
                            generation,
                            EndpointLifecycleNotification::Connected,
                        );
                    })
                    .await
            }
            None => registry.register_parts(&parts).await,
        };
        let socket = OneBotSocketIngress::from_endpoint_parts(&parts, app);
        let session = Self {
            endpoint,
            socket,
            registration: Some(registration),
            lifecycle,
            connect_hook,
            lifecycle_coordinator,
            last_known_online: None,
            #[cfg(test)]
            last_transition: None,
            background: BackgroundTasks::new(),
        };
        // For the live path, Connected was admitted inside the registry commit above, before the
        // write lock was released. A delayed hook therefore cannot admit a stale Connected after a
        // newer generation. Legacy direct sessions still let their caller invoke
        // `notify_connected_in_background`.
        session.run_connect_hook(parts.client()).await;
        session
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub fn socket(&self) -> &OneBotSocketIngress<A> {
        &self.socket
    }

    /// The retirement token of this connection's registration — fires when a reconnect supersedes
    /// it in the registry, so the demux loop can retire promptly even if a client clone keeps the
    /// `command_tx` alive. A connection without a registration yields a never-fired
    /// token.
    pub fn retire_token(&self) -> tokio_util::sync::CancellationToken {
        self.registration
            .as_ref()
            .map(OneBotEndpointRegistration::retire_token)
            .unwrap_or_default()
    }

    /// Wire the supervision-tree [`BackgroundTasks`] the teardown disconnect notification is
    /// spawned onto, so the Telegram round-trip stays off the demux task (§6.1) yet tracked +
    /// cancellable by shutdown. Without this a session uses a standalone handle (no behaviour
    /// change for tests / callers that do not wire one).
    pub fn with_background_tasks(mut self, background: BackgroundTasks) -> Self {
        self.background = background;
        self
    }

    pub async fn handle_message(
        &mut self,
        message: OneBotSocketMessage,
        pending: &mut PendingCalls,
    ) -> Result<OneBotSocketOutcome<A::Outcome>, OneBotSocketError<A::Error>> {
        if !self.is_current_registration().await {
            return self.handle_stale_message(message, pending).await;
        }

        let close_reason = socket_message_close_reason(&message);
        let outcome = self.socket.handle_message(message, pending).await?;
        self.note_account_online(&outcome);
        if matches!(outcome, OneBotSocketOutcome::Closed) {
            self.unregister_current(close_reason.as_deref().unwrap_or("websocket closed"))
                .await;
        }
        Ok(outcome)
    }

    /// Like [`Self::handle_message`] but uses the non-blocking dispatch path so the
    /// live read loop never parks on a pipeline whose API response it must demux.
    pub async fn dispatch_message(
        &mut self,
        message: OneBotSocketMessage,
        pending: &mut PendingCalls,
    ) -> Result<OneBotSocketOutcome<()>, OneBotSocketError<A::Error>> {
        if !self.is_current_registration().await {
            return self.dispatch_stale_message(message, pending).await;
        }

        let close_reason = socket_message_close_reason(&message);
        let outcome = self.socket.dispatch_message(message, pending).await?;
        self.note_account_online(&outcome);
        if matches!(outcome, OneBotSocketOutcome::Closed) {
            self.unregister_current(close_reason.as_deref().unwrap_or("websocket closed"))
                .await;
        }
        Ok(outcome)
    }

    /// Feed a heartbeat account-online observation (carried up in the socket outcome) into the
    /// per-session transition tracker. Shared by both message entry points so they stay consistent.
    ///
    /// The frame was accepted only after a current-registration precheck (`*_stale_message` handles
    /// an already-stale frame and never yields a `Payload`), but that precheck releases the registry
    /// lock before parsing — so a concurrent reconnect could supersede this generation between the
    /// check and this observation. A concurrent reconnect can therefore let the superseded session
    /// update its own local latch and emit a stale WARN, but any coordinator notification carries
    /// this session's older registration generation and is fenced at admission.
    fn note_account_online<O>(&mut self, outcome: &OneBotSocketOutcome<O>) {
        if let OneBotSocketOutcome::Payload(OneBotIngressOutcome::AccountOnline(observation)) =
            outcome
        {
            self.observe_account_online(*observation);
        }
    }

    /// Test-only view of the per-session last-known account online latch, so tests can prove a
    /// heartbeat dispatched through the production path actually updates (and preserves) the state.
    #[cfg(test)]
    fn last_known_online(&self) -> Option<bool> {
        self.last_known_online
    }

    /// Test-only view of the last transition the production path accepted; see [`Self::last_transition`].
    #[cfg(test)]
    fn last_transition(&self) -> Option<(Option<bool>, bool, Option<i64>)> {
        self.last_transition
    }

    /// Compare a freshly observed KNOWN account online state against the per-session last-known one
    /// and log a transition. A first-known `false` is treated as a transition (baseline offline,
    /// PRD R5): a superseded reconnect does not emit the old generation's disconnect, so an account
    /// already offline when the socket connects would otherwise stay silently offline. A first-known
    /// `true` is the healthy baseline and is silent. The observation's `observed_at` (the heartbeat's
    /// wire time) is carried through so it can timestamp the operator-facing output. Live sessions
    /// synchronously admit transitions to the ordered lifecycle coordinator; direct sessions retain
    /// the legacy background-spawn fallback.
    fn observe_account_online(&mut self, observation: AccountOnlineObservation) {
        let AccountOnlineObservation {
            online,
            observed_at,
        } = observation;
        let previous = self.last_known_online;
        self.last_known_online = Some(online);
        if account_online_is_transition(previous, online) {
            #[cfg(test)]
            {
                self.last_transition = Some((previous, online, observed_at));
            }
            log::warn!(
                "OneBot endpoint {} account online {} -> {} (observed_at={})",
                self.endpoint,
                previous.map_or("unknown", online_word),
                online_word(online),
                observed_at.map_or_else(|| "unknown".to_owned(), |time| time.to_string()),
            );
            self.submit_account_status_notification(online, observed_at);
        }
    }

    /// Submit an account online-state transition to the live ordered coordinator, or retain the
    /// legacy direct-session background spawn. Neither path awaits downstream network I/O on the
    /// demux/read task (§6.1).
    fn submit_account_status_notification(&self, online: bool, observed_at: Option<i64>) {
        if let Some(coordinator) = &self.lifecycle_coordinator {
            let Some(registration) = &self.registration else {
                log::warn!(
                    "dropping OneBot account status notification for {}: session has no active registration",
                    self.endpoint
                );
                return;
            };
            coordinator.try_submit(
                self.endpoint.clone(),
                registration.registration_id(),
                EndpointLifecycleNotification::AccountStatus {
                    online,
                    observed_at,
                },
            );
            return;
        }

        let lifecycle = self.lifecycle.clone();
        let endpoint = self.endpoint.clone();
        self.background.spawn(async move {
            if let Err(error) = lifecycle
                .endpoint_account_status(&endpoint, online, observed_at)
                .await
            {
                log::warn!(
                    "failed to send OneBot account status notification for {endpoint}: {}",
                    error.message
                );
            }
        });
    }

    async fn dispatch_stale_message(
        &mut self,
        message: OneBotSocketMessage,
        pending: &mut PendingCalls,
    ) -> Result<OneBotSocketOutcome<()>, OneBotSocketError<A::Error>> {
        self.socket
            .payload()
            .handle_close("endpoint registration replaced", pending);
        self.unregister().await;
        match message {
            OneBotSocketMessage::Close { .. } | OneBotSocketMessage::Ended => {
                Ok(OneBotSocketOutcome::Closed)
            }
            _ => Ok(OneBotSocketOutcome::Ignored(
                OneBotSocketIgnored::StaleEndpointRegistration {
                    endpoint: self.endpoint.clone(),
                },
            )),
        }
    }

    pub async fn close(mut self, reason: impl Into<String>, pending: &mut PendingCalls) {
        let reason = reason.into();
        self.socket.payload().handle_close(reason.clone(), pending);
        self.unregister_current(&reason).await;
    }

    pub async fn unregister(
        &mut self,
    ) -> Option<crate::adapters::onebot::OneBotActionSender<OneBotEndpointClient>> {
        let registration = self.registration.take()?;
        registration.unregister().await
    }

    async fn unregister_current(&mut self, reason: &str) {
        let generation = self
            .registration
            .as_ref()
            .map(OneBotEndpointRegistration::registration_id);
        if self.unregister().await.is_some() {
            match (&self.lifecycle_coordinator, generation) {
                (Some(coordinator), Some(generation)) => coordinator.try_submit(
                    self.endpoint.clone(),
                    generation,
                    EndpointLifecycleNotification::Disconnected {
                        reason: reason.to_owned(),
                    },
                ),
                (Some(_), None) => log::warn!(
                    "dropping OneBot disconnected notification for {}: registration epoch missing",
                    self.endpoint
                ),
                (None, _) => self.notify_disconnected(reason),
            }
        }
    }

    async fn is_current_registration(&self) -> bool {
        let Some(registration) = &self.registration else {
            return false;
        };
        registration.is_current().await
    }

    async fn handle_stale_message(
        &mut self,
        message: OneBotSocketMessage,
        pending: &mut PendingCalls,
    ) -> Result<OneBotSocketOutcome<A::Outcome>, OneBotSocketError<A::Error>> {
        self.socket
            .payload()
            .handle_close("endpoint registration replaced", pending);
        self.unregister().await;
        match message {
            OneBotSocketMessage::Close { .. } | OneBotSocketMessage::Ended => {
                Ok(OneBotSocketOutcome::Closed)
            }
            _ => Ok(OneBotSocketOutcome::Ignored(
                OneBotSocketIgnored::StaleEndpointRegistration {
                    endpoint: self.endpoint.clone(),
                },
            )),
        }
    }

    /// Hand the endpoint-connected admin notification (a Telegram HTTP round-trip) to the tracked
    /// [`BackgroundTasks`] for a legacy direct session. A coordinator-backed live session admitted
    /// `Connected` inside registry commit and this method is therefore a no-op for it.
    ///
    /// Awaiting it inline (the previous behaviour) left the endpoint *registered* — and therefore
    /// already routable by the Telegram→OneBot send path — while its command mailbox and socket
    /// reader were not yet being serviced by the demux loop. A slow/stuck connected notify thus
    /// opened an "online but undrained" window for the full round-trip; on a reconnect that window
    /// also shadows the previous, still-live connection (registry insert replaces by endpoint).
    /// Spawning keeps the notify off the pre-demux path while staying tracked + cancellable by
    /// shutdown (§6.1 readiness). Must be called after [`Self::with_background_tasks`] so it lands on
    /// the supervised handle, not the standalone default.
    pub fn notify_connected_in_background(&self) {
        if self.lifecycle_coordinator.is_some() {
            return;
        }

        let lifecycle = self.lifecycle.clone();
        let endpoint = self.endpoint.clone();
        self.background.spawn(async move {
            if let Err(error) = lifecycle.endpoint_connected(&endpoint).await {
                log::warn!(
                    "failed to send OneBot endpoint connected notification for {endpoint}: {}",
                    error.message
                );
            }
        });
    }

    /// Legacy direct-session disconnect delivery. Live sessions submit the disconnect to the
    /// ordered coordinator from [`Self::unregister_current`] instead.
    fn notify_disconnected(&self, reason: &str) {
        let lifecycle = self.lifecycle.clone();
        let endpoint = self.endpoint.clone();
        let reason = reason.to_owned();
        self.background.spawn(async move {
            if let Err(error) = lifecycle.endpoint_disconnected(&endpoint, &reason).await {
                log::warn!(
                    "failed to send OneBot endpoint disconnected notification for {endpoint}: {}",
                    error.message
                );
            }
        });
    }

    async fn run_connect_hook(&self, client: OneBotEndpointClient) {
        if let Err(error) = self
            .connect_hook
            .endpoint_ready(&self.endpoint, client)
            .await
        {
            log::warn!(
                "failed to run OneBot endpoint connect hook for {}: {}",
                self.endpoint,
                error.message
            );
        }
    }
}

#[derive(Clone)]
pub struct TelegramUpdateTransport<A> {
    ingress: TelegramPipelineIngress,
    app: A,
}

impl<A> TelegramUpdateTransport<A>
where
    A: BridgeTransportApp,
{
    pub fn new(ingress: TelegramPipelineIngress, app: A) -> Self {
        Self { ingress, app }
    }

    pub fn ingress(&self) -> &TelegramPipelineIngress {
        &self.ingress
    }

    pub async fn handle_update(
        &self,
        update: TelegramIncomingUpdate,
    ) -> Result<TelegramTransportOutcome<A::Outcome>, TelegramTransportError<A::Error>> {
        match self.ingress.accept(update) {
            TelegramPipelineInput::Ignored(reason) => Ok(TelegramTransportOutcome::Ignored(reason)),
            other => self
                .app
                .handle_telegram_input(other)
                .await
                .map(TelegramTransportOutcome::Handled)
                .map_err(TelegramTransportError::App),
        }
    }

    /// Like [`Self::handle_update`] but dispatches non-ignored inputs without blocking on the
    /// pipeline outcome (the live pump uses this so per-chat pipelines run concurrently, §4.5).
    /// Returns `Handled(())` once the input has been accepted/enqueued.
    pub async fn dispatch_update(
        &self,
        update: TelegramIncomingUpdate,
    ) -> Result<TelegramTransportOutcome<()>, TelegramTransportError<A::Error>> {
        // Capture before parse/normalize so the timing line's `recv` reflects parse+normalize CPU.
        let wire_recv_at = std::time::Instant::now();
        let input = self.ingress.accept(update);
        input.stamp_wire_recv(wire_recv_at);
        match input {
            TelegramPipelineInput::Ignored(reason) => Ok(TelegramTransportOutcome::Ignored(reason)),
            other => self
                .app
                .dispatch_telegram_input(other)
                .await
                .map(TelegramTransportOutcome::Handled)
                .map_err(TelegramTransportError::App),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum OneBotIngressOutcome<O> {
    Handled(O),
    /// A heartbeat reported a KNOWN account online state (`status.online: true|false`), with the wire
    /// `time` it was observed at. Bubbled up so the connection actor ([`OneBotEndpointSession`]) —
    /// which owns the per-session last-known state and the lifecycle sink — can act on a transition.
    /// Deliberately NOT dispatched into the bridge/event channel (which drops on saturation):
    /// account-liveness stays synchronous and local to the connection.
    AccountOnline(AccountOnlineObservation),
    Ignored(OneBotPipelineIgnored),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OneBotSocketMessage {
    Text(String),
    Binary { len: usize },
    Ping { len: usize },
    Pong { len: usize },
    Close { reason: Option<String> },
    Ended,
}

#[derive(Debug, Clone, PartialEq)]
pub enum OneBotSocketOutcome<O> {
    Payload(OneBotIngressOutcome<O>),
    Ignored(OneBotSocketIgnored),
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OneBotSocketIgnored {
    Binary { len: usize },
    Ping { len: usize },
    Pong { len: usize },
    StaleEndpointRegistration { endpoint: Endpoint },
}

#[derive(Debug, thiserror::Error)]
pub enum OneBotIngressError<E> {
    #[error("failed to classify OneBot text payload: {0}")]
    Endpoint(EndpointHandleError),

    #[error("failed to convert OneBot payload into pipeline input: {0}")]
    Pipeline(OneBotPipelineIngressError),

    #[error("app failed while handling OneBot input: {0}")]
    App(E),
}

#[derive(Debug, thiserror::Error)]
pub enum OneBotSocketError<E> {
    #[error("failed to handle OneBot payload: {0}")]
    Payload(#[from] OneBotIngressError<E>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum TelegramTransportOutcome<O> {
    Handled(O),
    Ignored(TelegramPipelineIgnored),
}

#[derive(Debug, thiserror::Error)]
pub enum TelegramTransportError<E> {
    #[error("app failed while handling Telegram input: {0}")]
    App(E),
}

fn online_word(online: bool) -> &'static str {
    if online { "online" } else { "offline" }
}

/// Whether a freshly observed KNOWN account online state is a transition worth surfacing, given the
/// per-session last-known state. A first-known `false` counts (baseline offline, PRD R5: a
/// superseded reconnect does not emit the old generation's disconnect, so an account already offline
/// at connect would otherwise stay silently offline); a first-known `true` is the silent healthy
/// baseline; otherwise it is a change of an already-known state.
fn account_online_is_transition(previous: Option<bool>, online: bool) -> bool {
    match previous {
        Some(previous) => previous != online,
        None => !online,
    }
}

fn close_reason(reason: Option<&str>) -> String {
    reason
        .filter(|reason| !reason.is_empty())
        .map(|reason| format!("websocket closed: {reason}"))
        .unwrap_or_else(|| "websocket closed".to_owned())
}

fn socket_message_close_reason(message: &OneBotSocketMessage) -> Option<String> {
    match message {
        OneBotSocketMessage::Close { reason } => Some(close_reason(reason.as_deref())),
        OneBotSocketMessage::Ended => Some("websocket stream ended".to_owned()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::sync::{Semaphore, mpsc, oneshot};

    #[test]
    fn classifies_lane_full_as_saturation_and_other_errors_as_other() {
        use crate::adapters::onebot::RouterDropReason;
        use crate::app::bridge::BridgeDispatchError;
        use crate::app::runtime::BridgeAppError;
        use crate::delivery::DeliveryLaneError;
        use crate::pipelines::RemoteToTelegramPipelineError;

        let lane_full = BridgeAppError::Bridge(BridgeDispatchError::RemoteToTelegram(
            RemoteToTelegramPipelineError::Lane(DeliveryLaneError::LaneFull),
        ));
        assert_eq!(
            super::classify_bridge_app_dispatch_drop(&lane_full),
            RouterDropReason::LaneSaturated
        );

        // Lane teardown is NOT capacity pressure — it must count as a dispatch error, not saturation.
        let lane_teardown = BridgeAppError::Bridge(BridgeDispatchError::RemoteToTelegram(
            RemoteToTelegramPipelineError::Lane(DeliveryLaneError::ShuttingDown),
        ));
        assert_eq!(
            super::classify_bridge_app_dispatch_drop(&lane_teardown),
            RouterDropReason::Other
        );
    }

    use super::{
        BackgroundTasks, BridgeTransportApp, OneBotEndpointAcceptError, OneBotEndpointAcceptor,
        OneBotEndpointSession, OneBotIngressError, OneBotIngressOutcome, OneBotPayloadIngress,
        OneBotSocketIgnored, OneBotSocketIngress, OneBotSocketMessage, OneBotSocketOutcome,
        TelegramTransportOutcome, TelegramUpdateTransport, TransportFuture,
    };
    use crate::adapters::onebot::protocol::AccountOnlineObservation;
    use crate::adapters::onebot::{
        ConnectionCommand, EndpointBudgets, EndpointClosed, OneBotEndpointClient,
        OneBotEndpointCore, OneBotEndpointParts, OneBotEndpointRegistry, OneBotHandshakeConfig,
        OneBotHandshakeError, OneBotHandshakeHeaders, OneBotPipelineIgnored, OneBotPipelineIngress,
        OneBotPipelineInput, PendingCalls,
    };
    use crate::adapters::telegram::{
        TelegramCommandInput, TelegramControlInput, TelegramIncomingChat, TelegramIncomingMessage,
        TelegramIncomingPart, TelegramIncomingSender, TelegramIncomingUpdate,
        TelegramPipelineIgnored, TelegramPipelineInput,
    };
    use crate::app::effects::{EffectSinkError, OneBotConnectHook, OneBotLifecycleSink};
    use crate::app::endpoint_lifecycle_coordinator::{
        CoordinatorConfig, EndpointLifecycleCoordinator, LifecycleSinkNotifier,
    };
    use crate::domain::{Endpoint, ImType};

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum FakeOutcome {
        OneBotMessage(String),
        OneBotEvent,
        TelegramMessage(String),
        TelegramControl(String),
    }

    #[derive(Clone, Default)]
    struct FakeApp {
        onebot_inputs: Arc<Mutex<Vec<OneBotPipelineInput>>>,
        telegram_inputs: Arc<Mutex<Vec<TelegramPipelineInput>>>,
    }

    impl FakeApp {
        fn onebot_count(&self) -> usize {
            self.onebot_inputs.lock().unwrap().len()
        }

        fn telegram_count(&self) -> usize {
            self.telegram_inputs.lock().unwrap().len()
        }
    }

    impl BridgeTransportApp for FakeApp {
        type Outcome = FakeOutcome;
        type Error = std::convert::Infallible;

        fn handle_onebot_input<'a>(
            &'a self,
            input: OneBotPipelineInput,
        ) -> TransportFuture<'a, Self::Outcome, Self::Error> {
            Box::pin(async move {
                self.onebot_inputs.lock().unwrap().push(input.clone());
                let outcome = match input {
                    OneBotPipelineInput::Message(message) => {
                        let text = message
                            .message
                            .parts
                            .iter()
                            .filter_map(|part| match part {
                                crate::domain::MessagePart::Text(text) => Some(text.text.as_str()),
                                _ => None,
                            })
                            .collect::<String>();
                        FakeOutcome::OneBotMessage(text)
                    }
                    OneBotPipelineInput::Event(_) => FakeOutcome::OneBotEvent,
                    // Intercepted by the connection actor before reaching the app; never dispatched.
                    OneBotPipelineInput::AccountOnline(_) | OneBotPipelineInput::Ignored(_) => {
                        unreachable!()
                    }
                };
                Ok(outcome)
            })
        }

        fn dispatch_onebot_input<'a>(
            &'a self,
            input: OneBotPipelineInput,
        ) -> TransportFuture<'a, (), Self::Error> {
            Box::pin(async move { self.handle_onebot_input(input).await.map(|_| ()) })
        }

        fn handle_telegram_input<'a>(
            &'a self,
            input: TelegramPipelineInput,
        ) -> TransportFuture<'a, Self::Outcome, Self::Error> {
            Box::pin(async move {
                self.telegram_inputs.lock().unwrap().push(input.clone());
                let outcome = match input {
                    TelegramPipelineInput::Message { message, .. } => {
                        let text = message
                            .message
                            .parts
                            .iter()
                            .filter_map(|part| match part {
                                crate::domain::MessagePart::Text(text) => Some(text.text.as_str()),
                                _ => None,
                            })
                            .collect::<String>();
                        FakeOutcome::TelegramMessage(text)
                    }
                    TelegramPipelineInput::Control(TelegramControlInput::Command(command)) => {
                        FakeOutcome::TelegramControl(command.command)
                    }
                    TelegramPipelineInput::Control(TelegramControlInput::Callback(callback)) => {
                        FakeOutcome::TelegramControl(callback.data)
                    }
                    TelegramPipelineInput::Control(TelegramControlInput::RenameSubmit(submit)) => {
                        FakeOutcome::TelegramControl(submit.text)
                    }
                    TelegramPipelineInput::Ignored(_) => unreachable!(),
                };
                Ok(outcome)
            })
        }
    }

    fn endpoint() -> Endpoint {
        Endpoint::new(ImType::Qq, "10001")
    }

    fn onebot_ingress(app: FakeApp) -> OneBotPayloadIngress<FakeApp> {
        OneBotPayloadIngress::new(
            OneBotEndpointCore::new(),
            OneBotPipelineIngress::new(endpoint()),
            app,
        )
    }

    /// A connection mailbox + echo counter for building sessions/parts in tests. The receiver is
    /// returned so callers keep it alive (dropping it would close the mailbox).
    fn endpoint_channel() -> (
        mpsc::Sender<ConnectionCommand>,
        mpsc::Receiver<ConnectionCommand>,
        Arc<AtomicU64>,
    ) {
        let (tx, rx) = mpsc::channel(8);
        (tx, rx, Arc::new(AtomicU64::new(1)))
    }

    #[derive(Clone, Default)]
    struct RecordingLifecycle {
        events: Arc<Mutex<Vec<String>>>,
    }

    impl RecordingLifecycle {
        fn events(&self) -> Vec<String> {
            self.events.lock().unwrap().clone()
        }
    }

    impl OneBotLifecycleSink for RecordingLifecycle {
        fn endpoint_connected<'a>(
            &'a self,
            endpoint: &'a Endpoint,
        ) -> TransportFuture<'a, (), EffectSinkError> {
            Box::pin(async move {
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("connected:{endpoint}"));
                Ok(())
            })
        }

        fn endpoint_disconnected<'a>(
            &'a self,
            endpoint: &'a Endpoint,
            reason: &'a str,
        ) -> TransportFuture<'a, (), EffectSinkError> {
            Box::pin(async move {
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("disconnected:{endpoint}:{reason}"));
                Ok(())
            })
        }

        fn endpoint_account_status<'a>(
            &'a self,
            endpoint: &'a Endpoint,
            online: bool,
            observed_at: Option<i64>,
        ) -> TransportFuture<'a, (), EffectSinkError> {
            Box::pin(async move {
                self.events.lock().unwrap().push(format!(
                    "account_status:{endpoint}:{online}:{}",
                    observed_at
                        .map_or_else(|| "none".to_owned(), |observed_at| observed_at.to_string())
                ));
                Ok(())
            })
        }
    }

    #[derive(Clone, Default)]
    struct RecordingConnectHook {
        events: Arc<Mutex<Vec<String>>>,
    }

    impl RecordingConnectHook {
        fn events(&self) -> Vec<String> {
            self.events.lock().unwrap().clone()
        }
    }

    impl OneBotConnectHook<OneBotEndpointClient> for RecordingConnectHook {
        fn endpoint_ready<'a>(
            &'a self,
            endpoint: &'a Endpoint,
            _client: OneBotEndpointClient,
        ) -> TransportFuture<'a, (), EffectSinkError> {
            Box::pin(async move {
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("ready:{endpoint}"));
                Ok(())
            })
        }
    }

    #[derive(Clone)]
    struct BlockingConnectHook {
        entered: Arc<Semaphore>,
        release: Arc<Semaphore>,
    }

    impl Default for BlockingConnectHook {
        fn default() -> Self {
            Self {
                entered: Arc::new(Semaphore::new(0)),
                release: Arc::new(Semaphore::new(0)),
            }
        }
    }

    impl BlockingConnectHook {
        async fn wait_until_entered(&self) {
            self.entered
                .acquire()
                .await
                .expect("connect-hook entered semaphore must stay open")
                .forget();
        }

        fn release(&self) {
            self.release.add_permits(1);
        }
    }

    impl OneBotConnectHook<OneBotEndpointClient> for BlockingConnectHook {
        fn endpoint_ready<'a>(
            &'a self,
            _endpoint: &'a Endpoint,
            _client: OneBotEndpointClient,
        ) -> TransportFuture<'a, (), EffectSinkError> {
            Box::pin(async move {
                self.entered.add_permits(1);
                self.release
                    .acquire()
                    .await
                    .expect("connect-hook release semaphore must stay open")
                    .forget();
                Ok(())
            })
        }
    }

    async fn wait_for_lifecycle_events(lifecycle: &RecordingLifecycle, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while lifecycle.events().len() < count {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("lifecycle coordinator did not deliver in time");
    }

    fn telegram_message(text: &str) -> TelegramIncomingUpdate {
        TelegramIncomingUpdate::Message(TelegramIncomingMessage {
            chat: TelegramIncomingChat {
                chat_id: -100,
                packed_type: 2,
            },
            message_id: 42,
            topic_id: None,
            sender: TelegramIncomingSender {
                user_id: 7,
                display_name: "Duo".to_owned(),
            },
            timestamp: 1,
            reply_to_message_id: None,
            forwarded: false,
            parts: vec![TelegramIncomingPart::Text {
                text: text.to_owned(),
            }],
        })
    }

    #[tokio::test]
    async fn onebot_text_payload_reaches_app_after_endpoint_and_ingress() {
        let app = FakeApp::default();
        let ingress = onebot_ingress(app.clone());

        let outcome = ingress
            .handle_text(
                &serde_json::json!({
                    "post_type": "message",
                    "time": 1710000000,
                    "self_id": 10001,
                    "message_type": "group",
                    "sub_type": "normal",
                    "message_id": 901,
                    "group_id": 42,
                    "user_id": 12345,
                    "message": [
                        { "type": "text", "data": { "text": "hello" } }
                    ],
                    "sender": {
                        "user_id": 12345,
                        "nickname": "Alice",
                        "card": "",
                        "role": "member"
                    }
                })
                .to_string(),
                &mut PendingCalls::new(),
            )
            .await
            .unwrap();

        assert_eq!(
            outcome,
            OneBotIngressOutcome::Handled(FakeOutcome::OneBotMessage("hello".to_owned()))
        );
        assert_eq!(app.onebot_count(), 1);
    }

    #[tokio::test]
    async fn onebot_ingress_can_be_built_from_endpoint_parts() {
        let app = FakeApp::default();
        let (tx, _rx, echo) = endpoint_channel();
        let parts = OneBotEndpointParts::new(
            endpoint(),
            tx,
            echo,
            Duration::from_secs(1),
            EndpointBudgets::new(),
        );
        let ingress = OneBotPayloadIngress::from_endpoint_parts(&parts, app.clone());

        // The ingress built from parts classifies + dispatches inbound events like a direct one.
        let outcome = ingress
            .handle_text(
                &serde_json::json!({
                    "post_type": "message",
                    "time": 1710000000,
                    "self_id": 10001,
                    "message_type": "group",
                    "sub_type": "normal",
                    "message_id": 901,
                    "group_id": 42,
                    "user_id": 12345,
                    "message": [ { "type": "text", "data": { "text": "hi" } } ],
                    "sender": { "user_id": 12345, "nickname": "Alice", "card": "", "role": "member" }
                })
                .to_string(),
                &mut PendingCalls::new(),
            )
            .await
            .unwrap();

        assert_eq!(
            outcome,
            OneBotIngressOutcome::Handled(FakeOutcome::OneBotMessage("hi".to_owned()))
        );
        assert_eq!(app.onebot_count(), 1);
    }

    #[tokio::test]
    async fn onebot_response_payload_is_classified_without_reaching_app() {
        let app = FakeApp::default();
        let ingress = onebot_ingress(app.clone());

        let outcome = ingress
            .handle_text(
                r#"{
                    "status": "ok",
                    "retcode": 0,
                    "data": { "message_id": 900 },
                    "echo": "late"
                }"#,
                &mut PendingCalls::new(),
            )
            .await
            .unwrap();

        assert!(matches!(
            outcome,
            OneBotIngressOutcome::Ignored(OneBotPipelineIgnored::LateResponse {
                echo: Some(echo)
            }) if echo == "late"
        ));
        assert_eq!(app.onebot_count(), 0);
    }

    #[tokio::test]
    async fn onebot_malformed_text_payload_returns_endpoint_error() {
        let ingress = onebot_ingress(FakeApp::default());

        let error = ingress
            .handle_text("not-json", &mut PendingCalls::new())
            .await
            .unwrap_err();

        assert!(matches!(error, OneBotIngressError::Endpoint(_)));
    }

    #[tokio::test]
    async fn onebot_socket_text_message_reaches_payload_ingress() {
        let app = FakeApp::default();
        let socket = OneBotSocketIngress::new(onebot_ingress(app.clone()));

        let outcome = socket
            .handle_message(
                OneBotSocketMessage::Text(
                    serde_json::json!({
                        "post_type": "message",
                        "time": 1710000000,
                        "self_id": 10001,
                        "message_type": "group",
                        "sub_type": "normal",
                        "message_id": 901,
                        "group_id": 42,
                        "user_id": 12345,
                        "message": [
                            { "type": "text", "data": { "text": "hello" } }
                        ],
                        "sender": {
                            "user_id": 12345,
                            "nickname": "Alice",
                            "card": "",
                            "role": "member"
                        }
                    })
                    .to_string(),
                ),
                &mut PendingCalls::new(),
            )
            .await
            .unwrap();

        assert_eq!(
            outcome,
            OneBotSocketOutcome::Payload(OneBotIngressOutcome::Handled(
                FakeOutcome::OneBotMessage("hello".to_owned())
            ))
        );
        assert_eq!(app.onebot_count(), 1);
    }

    #[tokio::test]
    async fn onebot_socket_control_frames_do_not_reach_payload_ingress() {
        let app = FakeApp::default();
        let socket = OneBotSocketIngress::new(onebot_ingress(app.clone()));
        let mut pending = PendingCalls::new();

        let binary = socket
            .handle_message(OneBotSocketMessage::Binary { len: 3 }, &mut pending)
            .await
            .unwrap();
        let ping = socket
            .handle_message(OneBotSocketMessage::Ping { len: 4 }, &mut pending)
            .await
            .unwrap();
        let pong = socket
            .handle_message(OneBotSocketMessage::Pong { len: 5 }, &mut pending)
            .await
            .unwrap();

        assert_eq!(
            binary,
            OneBotSocketOutcome::Ignored(OneBotSocketIgnored::Binary { len: 3 })
        );
        assert_eq!(
            ping,
            OneBotSocketOutcome::Ignored(OneBotSocketIgnored::Ping { len: 4 })
        );
        assert_eq!(
            pong,
            OneBotSocketOutcome::Ignored(OneBotSocketIgnored::Pong { len: 5 })
        );
        assert_eq!(app.onebot_count(), 0);
    }

    fn heartbeat_frame(self_id: u64, online: &str) -> String {
        format!(
            r#"{{"post_type":"meta_event","meta_event_type":"heartbeat","time":1710000000,"self_id":{self_id},"status":{{"online":{online}}},"interval":15000}}"#
        )
    }

    #[test]
    fn account_online_transition_rules() {
        use super::account_online_is_transition as is_transition;
        // First observation: a known `true` is the silent healthy baseline; a known `false` is a
        // surfaced baseline-offline (R5) because a superseded reconnect emits no disconnect.
        assert!(!is_transition(None, true));
        assert!(is_transition(None, false));
        // Known-state changes surface; unchanged states do not.
        assert!(is_transition(Some(true), false));
        assert!(is_transition(Some(false), true));
        assert!(!is_transition(Some(true), true));
        assert!(!is_transition(Some(false), false));
    }

    #[tokio::test]
    async fn onebot_heartbeat_surfaces_account_online_and_bypasses_the_app() {
        let app = FakeApp::default();
        let socket = OneBotSocketIngress::new(onebot_ingress(app.clone()));
        let mut pending = PendingCalls::new();

        let outcome = socket
            .handle_message(
                OneBotSocketMessage::Text(heartbeat_frame(10001, "false")),
                &mut pending,
            )
            .await
            .unwrap();

        // The known online state is surfaced as a local signal, NOT dispatched into the bridge, and
        // carries the heartbeat's wire `time` (`1710000000`) for the operator notification.
        assert_eq!(
            outcome,
            OneBotSocketOutcome::Payload(OneBotIngressOutcome::AccountOnline(
                AccountOnlineObservation {
                    online: false,
                    observed_at: Some(1710000000),
                }
            ))
        );
        assert_eq!(app.onebot_count(), 0);
    }

    #[tokio::test]
    async fn onebot_heartbeat_with_mismatched_self_id_is_not_surfaced() {
        let app = FakeApp::default();
        let socket = OneBotSocketIngress::new(onebot_ingress(app.clone()));
        let mut pending = PendingCalls::new();

        // The handshake endpoint is 10001; a heartbeat claiming 99999 must be dropped, not recorded
        // against this endpoint (misattribution). It stays an ignored meta event.
        let outcome = socket
            .handle_message(
                OneBotSocketMessage::Text(heartbeat_frame(99999, "false")),
                &mut pending,
            )
            .await
            .unwrap();

        assert!(matches!(
            outcome,
            OneBotSocketOutcome::Payload(OneBotIngressOutcome::Ignored(_))
        ));
        assert_eq!(app.onebot_count(), 0);
    }

    #[tokio::test]
    async fn onebot_session_dispatch_path_surfaces_account_online() {
        // Exercise the PRODUCTION path (dispatch_message), not just the socket helper.
        let registry = OneBotEndpointRegistry::new();
        let (tx, _rx, echo) = endpoint_channel();
        let app = FakeApp::default();
        let mut session = OneBotEndpointSession::new(
            endpoint(),
            tx,
            echo,
            Duration::from_secs(1),
            &registry,
            app.clone(),
        )
        .await;

        let outcome = session
            .dispatch_message(
                OneBotSocketMessage::Text(heartbeat_frame(10001, "true")),
                &mut PendingCalls::new(),
            )
            .await
            .unwrap();

        assert_eq!(
            outcome,
            OneBotSocketOutcome::Payload(OneBotIngressOutcome::AccountOnline(
                AccountOnlineObservation {
                    online: true,
                    observed_at: Some(1710000000),
                }
            ))
        );
        assert_eq!(app.onebot_count(), 0);
    }

    #[tokio::test]
    async fn onebot_session_ignores_heartbeat_without_a_known_online_state() {
        // `status.online: null` = "could not be queried"; it must not surface an observation.
        let registry = OneBotEndpointRegistry::new();
        let (tx, _rx, echo) = endpoint_channel();
        let app = FakeApp::default();
        let mut session = OneBotEndpointSession::new(
            endpoint(),
            tx,
            echo,
            Duration::from_secs(1),
            &registry,
            app.clone(),
        )
        .await;

        let outcome = session
            .dispatch_message(
                OneBotSocketMessage::Text(heartbeat_frame(10001, "null")),
                &mut PendingCalls::new(),
            )
            .await
            .unwrap();

        assert!(matches!(
            outcome,
            OneBotSocketOutcome::Payload(OneBotIngressOutcome::Ignored(_))
        ));
        assert_eq!(app.onebot_count(), 0);
    }

    async fn session_for_account_online_tests() -> OneBotEndpointSession<FakeApp> {
        let registry = OneBotEndpointRegistry::new();
        let (tx, _rx, echo) = endpoint_channel();
        // The registry is dropped at end of scope, but the session keeps the connection alive via its
        // registration; these tests never rely on the registry after construction.
        OneBotEndpointSession::new(
            endpoint(),
            tx,
            echo,
            Duration::from_secs(1),
            &registry,
            FakeApp::default(),
        )
        .await
    }

    #[tokio::test]
    async fn onebot_session_dispatch_updates_and_preserves_last_known_online() {
        // Drives the PRODUCTION dispatch_message path across a sequence and asserts the session
        // latch after each step — this fails if `note_account_online`/`observe_account_online` stop
        // updating state, unlike a single-frame outcome assertion.
        let mut session = session_for_account_online_tests().await;
        let mut pending = PendingCalls::new();
        let beat = |online: &str| OneBotSocketMessage::Text(heartbeat_frame(10001, online));

        assert_eq!(session.last_known_online(), None);

        // First known `true`: latched, silent healthy baseline.
        session
            .dispatch_message(beat("true"), &mut pending)
            .await
            .unwrap();
        assert_eq!(session.last_known_online(), Some(true));

        // `null` (unqueryable) must PRESERVE the last-known value, not reset it (R2).
        session
            .dispatch_message(beat("null"), &mut pending)
            .await
            .unwrap();
        assert_eq!(session.last_known_online(), Some(true));

        // Missing status likewise preserves.
        session
            .dispatch_message(
                OneBotSocketMessage::Text(
                    r#"{"post_type":"meta_event","meta_event_type":"heartbeat","self_id":10001,"status":{},"interval":15000}"#
                        .to_owned(),
                ),
                &mut pending,
            )
            .await
            .unwrap();
        assert_eq!(session.last_known_online(), Some(true));

        // `true -> false` transition latches false; `false -> true` latches true again.
        session
            .dispatch_message(beat("false"), &mut pending)
            .await
            .unwrap();
        assert_eq!(session.last_known_online(), Some(false));
        session
            .dispatch_message(beat("true"), &mut pending)
            .await
            .unwrap();
        assert_eq!(session.last_known_online(), Some(true));
    }

    #[tokio::test]
    async fn onebot_session_invokes_the_transition_decision_on_the_production_path() {
        // Proves the transition PREDICATE runs on dispatch_message (not just the state latch):
        // deleting the `if account_online_is_transition { .. }` block leaves last_transition None and
        // fails this test.
        let mut session = session_for_account_online_tests().await;
        let mut pending = PendingCalls::new();
        let beat = |online: &str| OneBotSocketMessage::Text(heartbeat_frame(10001, online));

        // First-known `true` is the silent baseline — NOT a transition.
        session
            .dispatch_message(beat("true"), &mut pending)
            .await
            .unwrap();
        assert_eq!(session.last_transition(), None);

        // `true -> false` is a transition, observed with the correct previous value AND the wire time
        // (`heartbeat_frame` stamps `time: 1710000000`) threaded through the observation.
        session
            .dispatch_message(beat("false"), &mut pending)
            .await
            .unwrap();
        assert_eq!(
            session.last_transition(),
            Some((Some(true), false, Some(1710000000)))
        );

        // A repeated `false` is not a transition; the last accepted transition is unchanged.
        session
            .dispatch_message(beat("false"), &mut pending)
            .await
            .unwrap();
        assert_eq!(
            session.last_transition(),
            Some((Some(true), false, Some(1710000000)))
        );
    }

    #[tokio::test]
    async fn onebot_session_first_known_false_is_a_baseline_transition() {
        // R5: a first-known `false` is surfaced as an `unknown -> offline` transition.
        let mut session = session_for_account_online_tests().await;
        session
            .dispatch_message(
                OneBotSocketMessage::Text(heartbeat_frame(10001, "false")),
                &mut PendingCalls::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            session.last_transition(),
            Some((None, false, Some(1710000000)))
        );
    }

    #[tokio::test]
    async fn onebot_session_transition_without_wire_time_has_no_observed_at() {
        // A heartbeat that omits `time` still surfaces the transition; the observation carries
        // `observed_at: None` (never a coerced/fabricated stamp) all the way to the session.
        let mut session = session_for_account_online_tests().await;
        session
            .dispatch_message(
                OneBotSocketMessage::Text(
                    r#"{"post_type":"meta_event","meta_event_type":"heartbeat","self_id":10001,"status":{"online":false},"interval":15000}"#
                        .to_owned(),
                ),
                &mut PendingCalls::new(),
            )
            .await
            .unwrap();
        assert_eq!(session.last_transition(), Some((None, false, None)));
    }

    #[tokio::test]
    async fn onebot_session_first_known_false_latches_offline_baseline() {
        // R5: an account already offline when the socket connects is observed (baseline offline),
        // not silently swallowed.
        let mut session = session_for_account_online_tests().await;
        session
            .dispatch_message(
                OneBotSocketMessage::Text(heartbeat_frame(10001, "false")),
                &mut PendingCalls::new(),
            )
            .await
            .unwrap();
        assert_eq!(session.last_known_online(), Some(false));
    }

    #[tokio::test]
    async fn onebot_session_transition_pushes_account_status_notification() {
        // Phase 3.3: a transition on the PRODUCTION dispatch path pushes an account-status
        // notification to the lifecycle sink, spawned onto the session's tracked BackgroundTasks
        // (off the demux task, §6.1). A first-known `true` (silent healthy baseline) pushes nothing.
        let registry = OneBotEndpointRegistry::new();
        let lifecycle = RecordingLifecycle::default();
        let background = BackgroundTasks::new();
        let (tx, _rx, echo) = endpoint_channel();
        let mut session = OneBotEndpointSession::with_lifecycle(
            endpoint(),
            tx,
            echo,
            Duration::from_secs(1),
            &registry,
            FakeApp::default(),
            lifecycle.clone(),
        )
        .await
        .with_background_tasks(background.clone());
        let mut pending = PendingCalls::new();
        let beat = |online: &str| OneBotSocketMessage::Text(heartbeat_frame(10001, online));

        // First-known `true` is the silent healthy baseline: nothing is pushed.
        session
            .dispatch_message(beat("true"), &mut pending)
            .await
            .unwrap();
        background.drain().await;
        assert!(lifecycle.events().is_empty());

        // `true -> false` is a transition: it pushes an OFFLINE current-state alert carrying the wire
        // observation time (`heartbeat_frame` stamps `time: 1710000000`).
        session
            .dispatch_message(beat("false"), &mut pending)
            .await
            .unwrap();
        background.drain().await;
        assert_eq!(
            lifecycle.events(),
            vec!["account_status:qq:10001:false:1710000000"]
        );
    }

    #[tokio::test]
    async fn onebot_session_first_known_false_pushes_baseline_offline() {
        // R5: a first-known `false` (baseline offline) is a transition, so it too pushes — an account
        // already offline at connect must not be silently swallowed on the notification path either.
        let registry = OneBotEndpointRegistry::new();
        let lifecycle = RecordingLifecycle::default();
        let background = BackgroundTasks::new();
        let (tx, _rx, echo) = endpoint_channel();
        let mut session = OneBotEndpointSession::with_lifecycle(
            endpoint(),
            tx,
            echo,
            Duration::from_secs(1),
            &registry,
            FakeApp::default(),
            lifecycle.clone(),
        )
        .await
        .with_background_tasks(background.clone());

        session
            .dispatch_message(
                OneBotSocketMessage::Text(heartbeat_frame(10001, "false")),
                &mut PendingCalls::new(),
            )
            .await
            .unwrap();
        background.drain().await;
        assert_eq!(
            lifecycle.events(),
            vec!["account_status:qq:10001:false:1710000000"]
        );
    }

    #[tokio::test]
    async fn onebot_session_mismatched_self_id_does_not_touch_last_known() {
        // A heartbeat from a foreign self_id must not update THIS endpoint's state (R6), even after a
        // known baseline has been established.
        let mut session = session_for_account_online_tests().await;
        let mut pending = PendingCalls::new();

        session
            .dispatch_message(
                OneBotSocketMessage::Text(heartbeat_frame(10001, "true")),
                &mut pending,
            )
            .await
            .unwrap();
        assert_eq!(session.last_known_online(), Some(true));

        let outcome = session
            .dispatch_message(
                OneBotSocketMessage::Text(heartbeat_frame(99999, "false")),
                &mut pending,
            )
            .await
            .unwrap();

        assert!(matches!(
            outcome,
            OneBotSocketOutcome::Payload(OneBotIngressOutcome::Ignored(_))
        ));
        assert_eq!(session.last_known_online(), Some(true));
    }

    #[tokio::test]
    async fn onebot_socket_close_drains_pending_calls() {
        let mut pending = PendingCalls::new();
        let (reply_tx, reply_rx) = oneshot::channel();
        pending.register("tp-1".to_owned(), reply_tx);
        let socket = OneBotSocketIngress::new(onebot_ingress(FakeApp::default()));

        let outcome = socket
            .handle_message(
                OneBotSocketMessage::Close {
                    reason: Some("peer closed".to_owned()),
                },
                &mut pending,
            )
            .await
            .unwrap();

        assert_eq!(outcome, OneBotSocketOutcome::Closed);
        assert_eq!(pending.len(), 0);
        let result = reply_rx.await.unwrap();
        assert!(matches!(
            result,
            Err(EndpointClosed { reason, frame_handed_off: true }) if reason == "websocket closed: peer closed"
        ));
    }

    #[tokio::test]
    async fn onebot_endpoint_session_registers_and_unregisters_on_close() {
        let registry = OneBotEndpointRegistry::new();
        let (tx, _rx, echo) = endpoint_channel();
        let mut session = OneBotEndpointSession::new(
            endpoint(),
            tx,
            echo,
            Duration::from_secs(1),
            &registry,
            FakeApp::default(),
        )
        .await;

        assert_eq!(session.endpoint(), &endpoint());
        assert!(registry.contains_endpoint(&endpoint()).await);

        let outcome = session
            .handle_message(OneBotSocketMessage::Ended, &mut PendingCalls::new())
            .await
            .unwrap();

        assert_eq!(outcome, OneBotSocketOutcome::Closed);
        assert!(!registry.contains_endpoint(&endpoint()).await);
        assert!(session.unregister().await.is_none());
    }

    #[tokio::test]
    async fn onebot_endpoint_session_notifies_lifecycle_for_current_connection() {
        let registry = OneBotEndpointRegistry::new();
        let lifecycle = RecordingLifecycle::default();
        let background = BackgroundTasks::new();
        let (tx, _rx, echo) = endpoint_channel();
        let mut session = OneBotEndpointSession::with_lifecycle(
            endpoint(),
            tx,
            echo,
            Duration::from_secs(1),
            &registry,
            FakeApp::default(),
            lifecycle.clone(),
        )
        .await
        .with_background_tasks(background.clone());

        // The connect notification is now spawned onto BackgroundTasks (off the pre-demux path,
        // §6.1 readiness), symmetric with disconnect — nothing is recorded inline. No await happens
        // between the spawn and this assert, so the spawned task has not run yet.
        session.notify_connected_in_background();
        assert!(lifecycle.events().is_empty());

        let outcome = session
            .handle_message(OneBotSocketMessage::Ended, &mut PendingCalls::new())
            .await
            .unwrap();

        assert_eq!(outcome, OneBotSocketOutcome::Closed);
        // Both notifications are spawned onto BackgroundTasks (off the demux task, §6.1), so they
        // land after the background handle drains — not inline. Connect was spawned before the
        // disconnect, so it is recorded first.
        background.drain().await;
        assert_eq!(
            lifecycle.events(),
            vec![
                "connected:qq:10001",
                "disconnected:qq:10001:websocket stream ended"
            ]
        );
    }

    #[tokio::test]
    async fn onebot_endpoint_session_spawns_disconnect_notification_on_background_not_inline() {
        // §6.1: the teardown/disconnect path runs on the demux task, so it must NOT await the
        // (Telegram) endpoint-disconnected notification inline. Instead it hands the round-trip to
        // a tracked BackgroundTasks. This proves both halves: `close` returns without the notify
        // having run, and the notify lands exactly once (with the right reason) after draining the
        // background handle the session was wired with.
        let registry = OneBotEndpointRegistry::new();
        let lifecycle = RecordingLifecycle::default();
        let background = BackgroundTasks::new();
        let (tx, _rx, echo) = endpoint_channel();
        let session = OneBotEndpointSession::with_lifecycle(
            endpoint(),
            tx,
            echo,
            Duration::from_secs(1),
            &registry,
            FakeApp::default(),
            lifecycle.clone(),
        )
        .await
        .with_background_tasks(background.clone());

        // Connect is spawned (not awaited inline) — symmetric with disconnect. Drain once to let
        // it land so the remainder of the test isolates the disconnect-spawn behaviour.
        session.notify_connected_in_background();
        background.drain().await;
        assert_eq!(lifecycle.events(), vec!["connected:qq:10001"]);
        assert!(registry.contains_endpoint(&endpoint()).await);

        // The close path unregisters synchronously but only *spawns* the disconnect notify. It must
        // return promptly without the notify having run inline on this (demux) task.
        session
            .close("server shutting down", &mut PendingCalls::new())
            .await;
        assert!(!registry.contains_endpoint(&endpoint()).await);
        assert_eq!(
            lifecycle.events(),
            vec!["connected:qq:10001"],
            "disconnect notify must be spawned, not awaited inline on the close/demux path",
        );

        // Draining the background handle again (TaskTracker::wait is ABA-resistant, so a spawn after
        // the first drain is still accounted for) runs the spawned disconnect notify to completion:
        // it went through BackgroundTasks, exactly once, with the close reason.
        background.drain().await;
        assert_eq!(
            lifecycle.events(),
            vec![
                "connected:qq:10001",
                "disconnected:qq:10001:server shutting down"
            ],
        );
    }

    #[tokio::test]
    async fn onebot_endpoint_session_runs_connect_hook_after_registration() {
        let registry = OneBotEndpointRegistry::new();
        let hook = RecordingConnectHook::default();
        let (tx, _rx, echo) = endpoint_channel();
        let session = OneBotEndpointSession::with_hooks(
            endpoint(),
            tx,
            echo,
            Duration::from_secs(1),
            &registry,
            FakeApp::default(),
            RecordingLifecycle::default(),
            hook.clone(),
        )
        .await;

        assert_eq!(session.endpoint(), &endpoint());
        assert!(registry.contains_endpoint(&endpoint()).await);
        assert_eq!(hook.events(), vec!["ready:qq:10001"]);
    }

    #[tokio::test]
    async fn coordinator_connect_is_committed_before_hook_and_orders_status_disconnect() {
        let registry = OneBotEndpointRegistry::new();
        let lifecycle = RecordingLifecycle::default();
        let hook = BlockingConnectHook::default();
        let background = BackgroundTasks::new();
        let acceptor = OneBotEndpointAcceptor::new(
            OneBotHandshakeConfig::without_authorization(),
            Duration::from_secs(1),
        );
        let headers =
            OneBotHandshakeHeaders::new(None, Some("10001".to_owned()), Some("test".to_owned()));
        let coordinator = EndpointLifecycleCoordinator::spawn(
            Arc::new(LifecycleSinkNotifier::new(lifecycle.clone())),
            CoordinatorConfig::default(),
            &background,
        );
        let (tx, _rx, echo) = endpoint_channel();
        let registry_in_task = registry.clone();
        let lifecycle_in_task = lifecycle.clone();
        let hook_in_task = hook.clone();
        let coordinator_in_task = coordinator.clone();
        let acceptor_in_task = acceptor.clone();

        let build_session = tokio::spawn(async move {
            acceptor_in_task
                .accept_with_hooks_and_coordinator(
                    &headers,
                    tx,
                    echo,
                    &registry_in_task,
                    FakeApp::default(),
                    lifecycle_in_task,
                    hook_in_task,
                    coordinator_in_task,
                )
                .await
                .unwrap()
        });

        hook.wait_until_entered().await;
        wait_for_lifecycle_events(&lifecycle, 1).await;
        assert_eq!(
            lifecycle.events(),
            vec!["connected:qq:10001"],
            "Connected must be admitted as part of registry commit, before the hook returns",
        );

        hook.release();
        let mut session = build_session.await.unwrap();
        session
            .dispatch_message(
                OneBotSocketMessage::Text(heartbeat_frame(10001, "false")),
                &mut PendingCalls::new(),
            )
            .await
            .unwrap();
        wait_for_lifecycle_events(&lifecycle, 2).await;
        session
            .close("test complete", &mut PendingCalls::new())
            .await;
        wait_for_lifecycle_events(&lifecycle, 3).await;

        assert_eq!(
            lifecycle.events(),
            vec![
                "connected:qq:10001",
                "account_status:qq:10001:false:1710000000",
                "disconnected:qq:10001:test complete",
            ],
        );

        background.cancel();
        background.drain().await;
    }

    #[tokio::test]
    async fn onebot_endpoint_session_keeps_text_path_connected_to_app() {
        let registry = OneBotEndpointRegistry::new();
        let app = FakeApp::default();
        let (tx, _rx, echo) = endpoint_channel();
        let mut session = OneBotEndpointSession::new(
            endpoint(),
            tx,
            echo,
            Duration::from_secs(1),
            &registry,
            app.clone(),
        )
        .await;

        let outcome = session
            .handle_message(
                OneBotSocketMessage::Text(
                    serde_json::json!({
                        "post_type": "message",
                        "time": 1710000000,
                        "self_id": 10001,
                        "message_type": "group",
                        "sub_type": "normal",
                        "message_id": 901,
                        "group_id": 42,
                        "user_id": 12345,
                        "message": [
                            { "type": "text", "data": { "text": "hello" } }
                        ],
                        "sender": {
                            "user_id": 12345,
                            "nickname": "Alice",
                            "card": "",
                            "role": "member"
                        }
                    })
                    .to_string(),
                ),
                &mut PendingCalls::new(),
            )
            .await
            .unwrap();

        assert_eq!(
            outcome,
            OneBotSocketOutcome::Payload(OneBotIngressOutcome::Handled(
                FakeOutcome::OneBotMessage("hello".to_owned())
            ))
        );
        assert_eq!(app.onebot_count(), 1);
        assert!(registry.contains_endpoint(&endpoint()).await);
    }

    #[tokio::test]
    async fn stale_onebot_endpoint_session_ignores_inbound_text_after_reconnect() {
        let registry = OneBotEndpointRegistry::new();
        let app = FakeApp::default();
        let (stale_tx, _stale_rx, stale_echo) = endpoint_channel();
        let mut stale_session = OneBotEndpointSession::new(
            endpoint(),
            stale_tx,
            stale_echo,
            Duration::from_secs(1),
            &registry,
            app.clone(),
        )
        .await;
        // A call in flight on the (about-to-be-stale) connection's pending table.
        let mut stale_pending = PendingCalls::new();
        let (reply_tx, reply_rx) = oneshot::channel();
        stale_pending.register("tp-1".to_owned(), reply_tx);

        // A reconnect replaces the registration for the same endpoint.
        let (cur_tx, _cur_rx, cur_echo) = endpoint_channel();
        let mut current_session = OneBotEndpointSession::new(
            endpoint(),
            cur_tx,
            cur_echo,
            Duration::from_secs(1),
            &registry,
            app.clone(),
        )
        .await;

        let stale_outcome = stale_session
            .handle_message(
                OneBotSocketMessage::Text(
                    serde_json::json!({
                        "post_type": "message",
                        "time": 1710000000,
                        "self_id": 10001,
                        "message_type": "group",
                        "sub_type": "normal",
                        "message_id": 901,
                        "group_id": 42,
                        "user_id": 12345,
                        "message": [
                            { "type": "text", "data": { "text": "stale" } }
                        ],
                        "sender": {
                            "user_id": 12345,
                            "nickname": "Alice",
                            "card": "",
                            "role": "member"
                        }
                    })
                    .to_string(),
                ),
                &mut stale_pending,
            )
            .await
            .unwrap();

        assert_eq!(
            stale_outcome,
            OneBotSocketOutcome::Ignored(OneBotSocketIgnored::StaleEndpointRegistration {
                endpoint: endpoint()
            })
        );
        assert_eq!(app.onebot_count(), 0);
        // The stale session drained its in-flight call with the replacement reason.
        let stale_error = reply_rx.await.unwrap();
        assert!(matches!(
            stale_error,
            Err(EndpointClosed { reason, frame_handed_off: true }) if reason == "endpoint registration replaced"
        ));

        let current_outcome = current_session
            .handle_message(
                OneBotSocketMessage::Text(
                    serde_json::json!({
                        "post_type": "message",
                        "time": 1710000000,
                        "self_id": 10001,
                        "message_type": "group",
                        "sub_type": "normal",
                        "message_id": 902,
                        "group_id": 42,
                        "user_id": 12345,
                        "message": [
                            { "type": "text", "data": { "text": "current" } }
                        ],
                        "sender": {
                            "user_id": 12345,
                            "nickname": "Alice",
                            "card": "",
                            "role": "member"
                        }
                    })
                    .to_string(),
                ),
                &mut PendingCalls::new(),
            )
            .await
            .unwrap();

        assert_eq!(
            current_outcome,
            OneBotSocketOutcome::Payload(OneBotIngressOutcome::Handled(
                FakeOutcome::OneBotMessage("current".to_owned())
            ))
        );
        assert_eq!(app.onebot_count(), 1);
    }

    #[tokio::test]
    async fn onebot_endpoint_acceptor_uses_handshake_identity_for_session() {
        let registry = OneBotEndpointRegistry::new();
        let acceptor = OneBotEndpointAcceptor::new(
            OneBotHandshakeConfig::with_bearer_token("secret"),
            std::time::Duration::from_secs(1),
        );
        let headers = OneBotHandshakeHeaders::new(
            Some("Bearer secret".to_owned()),
            Some("10001".to_owned()),
            Some("LLOneBot/4.0.0".to_owned()),
        );

        let (tx, _rx, echo) = endpoint_channel();
        let session = acceptor
            .accept(&headers, tx, echo, &registry, FakeApp::default())
            .await
            .unwrap();

        assert_eq!(session.endpoint(), &endpoint());
        assert!(registry.contains_endpoint(&endpoint()).await);
    }

    #[tokio::test]
    async fn onebot_endpoint_acceptor_rejects_invalid_handshake_without_registering() {
        let registry = OneBotEndpointRegistry::new();
        let acceptor = OneBotEndpointAcceptor::new(
            OneBotHandshakeConfig::with_bearer_token("secret"),
            std::time::Duration::from_secs(1),
        );
        let headers = OneBotHandshakeHeaders::new(
            Some("Bearer wrong".to_owned()),
            Some("10001".to_owned()),
            Some("LLOneBot/4.0.0".to_owned()),
        );

        let (tx, _rx, echo) = endpoint_channel();
        let result = acceptor
            .accept(&headers, tx, echo, &registry, FakeApp::default())
            .await;
        let Err(error) = result else {
            panic!("invalid OneBot handshake should be rejected");
        };

        assert!(matches!(
            error,
            OneBotEndpointAcceptError::Handshake(OneBotHandshakeError::Unauthorized)
        ));
        assert!(registry.is_empty().await);
    }

    #[tokio::test]
    async fn telegram_update_reaches_app_after_ingress() {
        let app = FakeApp::default();
        let transport = TelegramUpdateTransport::new(
            crate::adapters::telegram::TelegramPipelineIngress,
            app.clone(),
        );

        let outcome = transport
            .handle_update(telegram_message("hello remote"))
            .await
            .unwrap();

        assert_eq!(
            outcome,
            TelegramTransportOutcome::Handled(FakeOutcome::TelegramMessage(
                "hello remote".to_owned()
            ))
        );
        assert_eq!(app.telegram_count(), 1);
    }

    #[tokio::test]
    async fn telegram_control_update_reaches_app_control_path() {
        let app = FakeApp::default();
        let transport = TelegramUpdateTransport::new(
            crate::adapters::telegram::TelegramPipelineIngress,
            app.clone(),
        );

        let outcome = transport
            .handle_update(TelegramIncomingUpdate::Control(
                TelegramControlInput::Command(TelegramCommandInput {
                    chat_id: -100,
                    packed_type: 2,
                    message_id: Some(42),
                    topic_id: None,
                    reply_to_message_id: None,
                    command: "/help".to_owned(),
                }),
            ))
            .await
            .unwrap();

        assert_eq!(
            outcome,
            TelegramTransportOutcome::Handled(FakeOutcome::TelegramControl("/help".to_owned()))
        );
        assert_eq!(app.telegram_count(), 1);
    }

    #[tokio::test]
    async fn telegram_service_update_is_classified_without_reaching_app() {
        let app = FakeApp::default();
        let transport = TelegramUpdateTransport::new(
            crate::adapters::telegram::TelegramPipelineIngress,
            app.clone(),
        );

        let outcome = transport
            .handle_update(TelegramIncomingUpdate::Service {
                label: "chat_member".to_owned(),
            })
            .await
            .unwrap();

        assert_eq!(
            outcome,
            TelegramTransportOutcome::Ignored(TelegramPipelineIgnored::Service {
                label: "chat_member".to_owned()
            })
        );
        assert_eq!(app.telegram_count(), 0);
    }
}
