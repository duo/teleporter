use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures_util::FutureExt;

use crate::adapters::onebot::OneBotPipelineInput;
use crate::adapters::telegram::{
    TelegramControlActionSender, TelegramControlInput, TelegramControlSendClient,
    TelegramPipelineInput,
};
use crate::app::bridge::{BridgeDispatchError, BridgeDispatchOutcome, BridgePipelineHub};
use crate::app::control::TelegramControlParser;
use crate::app::control::{PendingRenameCache, TelegramControlCallbackCache};
use crate::app::control_dispatcher::{
    TelegramControlDispatchError, TelegramControlDispatchOutcome, TelegramControlDispatcher,
};
use crate::app::control_runner::TelegramControlRunner;
use crate::app::control_service::TelegramControlService;
use crate::app::effects::{DiagnosticSink, NotifyCommandSink, PostPipelineEffectsHandler};
use crate::app::rule_policy::SenderRuleSnapshot;
use crate::delivery::{DeliveryLaneManager, OneBotSender, TelegramSender};
use crate::domain::TelegramDeliveryTarget;
use crate::pipelines::{
    ArchiveTopicCreator, PipelineEffectsExecutor, RemoteToTelegramEventPipeline,
    RemoteToTelegramPipeline, StoreCommandApplier, TelegramToRemotePipeline,
};
use crate::services::{
    CustomEmojiPurger, CustomEmojiSetVerifier, EndpointProfileRefreshRunner,
    NoopResolvedMessageEnricher, PendingSelfSend, ResolvedMessageEnricher, ResolvedMessagePolicy,
};
use crate::store::SqliteStore;

#[derive(Clone)]
pub struct BridgeApp<
    A,
    TG,
    OB,
    TC,
    SA = SqliteStore,
    RE = NoopResolvedMessageEnricher,
    TE = NoopResolvedMessageEnricher,
> {
    hub: BridgePipelineHub<A, TG, OB, SA, RE, TE>,
    telegram_control: TelegramControlDispatcher<TC>,
    /// Serialized control lane, lazily spawned on the first live-pump control input (see
    /// [`Self::dispatch_telegram_input`]). Shared by every clone so all controls funnel through
    /// ONE FIFO consumer.
    control_lane: Arc<std::sync::OnceLock<ControlLane>>,
}

/// The serialized Telegram control lane: ONE FIFO consumer plus its intake handle, with an
/// explicit shutdown seam ([`BridgeApp::shutdown_control_lane`]). Deliberately NOT spawned via
/// `BackgroundTasks`: those are cancel-on-shutdown (the token races the task and abandons it at
/// its next await), which would hard-kill an in-flight minutes-long control (`/emoji purge-all`,
/// `/refresh`) mid-mutation — exactly the crash-shaped exit this seam exists to avoid. This lane
/// instead closes intake and drains within a bounded grace window.
struct ControlLane {
    /// Intake handle; `None` once shutdown begins. Dropping the only sender is what lets the
    /// consumer's `recv` loop end after the already-queued controls drain.
    sender: std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<TelegramControlInput>>>,
    /// The consumer task, awaited (with a grace bound) at shutdown.
    worker: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl ControlLane {
    fn dispatch(&self, control: TelegramControlInput) {
        match self.sender.lock().unwrap().as_ref() {
            Some(sender) => {
                if sender.send(control).is_err() {
                    // Unreachable in practice: the consumer only exits when every sender is
                    // dropped, and shutdown takes the sender before aborting it.
                    log::warn!("Telegram control lane is closed; dropping control input");
                }
            }
            None => log::warn!(
                "Telegram control lane is shut down; dropping control input (restart in progress)"
            ),
        }
    }
}

impl<A, TG, OB, TC, SA, RE, TE> BridgeApp<A, TG, OB, TC, SA, RE, TE>
where
    A: ArchiveTopicCreator + Clone + 'static,
    TG: TelegramSender + Clone + 'static,
    OB: OneBotSender + Clone + 'static,
    TC: TelegramControlSendClient + Clone + Send + Sync + 'static,
    SA: StoreCommandApplier + Clone + 'static,
    RE: ResolvedMessageEnricher + Clone + 'static,
    TE: ResolvedMessageEnricher + Clone + 'static,
{
    pub fn new(
        hub: BridgePipelineHub<A, TG, OB, SA, RE, TE>,
        telegram_control: TelegramControlDispatcher<TC>,
    ) -> Self {
        Self {
            hub,
            telegram_control,
            control_lane: Arc::new(std::sync::OnceLock::new()),
        }
    }

    pub async fn handle_onebot_input(
        &self,
        input: OneBotPipelineInput,
    ) -> Result<BridgeAppOutcome, BridgeAppError> {
        let dispatch = self.hub.handle_onebot_input(input).await?;
        Ok(BridgeAppOutcome::Bridge { dispatch })
    }

    /// Non-blocking OneBot dispatch used by the live transport read loop.
    ///
    /// The ordered, fast part — source-lane resolution + enqueue — is awaited here so
    /// per-source ordering is preserved. The slow part — the pipeline job (incl. API
    /// round-trips) plus the post-pipeline effects, which now run *inside* the lane job
    /// (see `docs/actor-runtime.md` §4.3) — runs on the session's lane worker, so the
    /// caller (the connection read loop) returns immediately and stays free to demux API
    /// responses. This is the structural fix for the OneBot media deadlock. Different
    /// source lanes therefore complete concurrently. The detached task here only drives
    /// the lane ticket so a failed pipeline is logged; it no longer runs effects.
    pub async fn dispatch_onebot_input(
        &self,
        input: OneBotPipelineInput,
    ) -> Result<(), BridgeAppError> {
        let pending = self.hub.enqueue_onebot_input(input).await?;
        tokio::spawn(async move {
            if let Err(error) = pending.resolve().await {
                log::warn!("OneBot pipeline dispatch failed: {error}");
            }
        });
        Ok(())
    }

    pub async fn handle_telegram_input(
        &self,
        input: TelegramPipelineInput,
    ) -> Result<BridgeAppOutcome, BridgeAppError> {
        match input {
            TelegramPipelineInput::Control(control) => self.handle_telegram_control(control).await,
            other => {
                let dispatch = self.hub.handle_telegram_input(other).await?;
                Ok(BridgeAppOutcome::Bridge { dispatch })
            }
        }
    }

    pub async fn handle_telegram_control(
        &self,
        input: TelegramControlInput,
    ) -> Result<BridgeAppOutcome, BridgeAppError> {
        let control = self.telegram_control.handle(input).await?;
        Ok(BridgeAppOutcome::TelegramControl(control))
    }

    /// Non-blocking Telegram dispatch used by the live update pump.
    ///
    /// A control input is enqueued onto a single serialized control lane (below) and executed off
    /// the pump. A message is enqueued onto its per-chat lane and resolved on a detached task, so
    /// the pump returns immediately and different chats bridge concurrently
    /// (docs/actor-runtime.md §4.5). The enqueue itself — source-lane resolution (a synchronous
    /// key for Telegram) + push — is awaited here, so per-chat order is preserved; only the slow
    /// pipeline runs detached.
    ///
    /// Why a lane and not inline: controls used to run inline here on the assumption they are
    /// interactive + fast, but `/emoji purge-all` / `/refresh` are minutes-long RPC loops — inline
    /// they froze the ENTIRE Telegram ingress (the pump awaits this call). Why one FIFO lane and
    /// not a spawn per control: controls are a state machine (arm-then-capture renames, panel
    /// edits after mutations); concurrent execution could reorder them. The lane keeps their
    /// relative order exactly as the inline path did while a slow control only delays LATER
    /// CONTROLS, never message flow. A control's user-visible prompt and its state arm run in the
    /// same lane job, so a queued-behind-purge rename cannot invite input it isn't ready for.
    pub async fn dispatch_telegram_input(
        &self,
        input: TelegramPipelineInput,
    ) -> Result<(), BridgeAppError> {
        if let TelegramPipelineInput::Control(control) = input {
            let lane = self.control_lane.get_or_init(|| {
                let (control_tx, mut control_rx) =
                    tokio::sync::mpsc::unbounded_channel::<TelegramControlInput>();
                let dispatcher = self.telegram_control.clone();
                let worker = tokio::spawn(async move {
                    while let Some(control) = control_rx.recv().await {
                        // Panic isolation, not just error logging: this consumer is a
                        // process-lifetime singleton (the OnceLock is never rebuilt), so an
                        // unwinding handler would kill the lane for good and every later control
                        // would be silently dropped. Same catch_unwind stance as the delivery
                        // lane workers (docs/actor-runtime.md §7).
                        match AssertUnwindSafe(dispatcher.handle(control))
                            .catch_unwind()
                            .await
                        {
                            Ok(Ok(_)) => {}
                            Ok(Err(error)) => {
                                log::warn!("Telegram control dispatch failed: {error}");
                            }
                            Err(_) => log::error!(
                                "Telegram control handler panicked; the control is dropped and the lane is kept alive"
                            ),
                        }
                    }
                });
                ControlLane {
                    sender: std::sync::Mutex::new(Some(control_tx)),
                    worker: std::sync::Mutex::new(Some(worker)),
                }
            });
            lane.dispatch(control);
            return Ok(());
        }
        let pending = self.hub.enqueue_telegram_input(input).await?;
        tokio::spawn(async move {
            if let Err(error) = pending.resolve().await {
                log::warn!("Telegram pipeline dispatch failed: {error}");
            }
        });
        Ok(())
    }

    /// Close the control lane's intake and drain it within `grace`: already-queued admin commands
    /// still execute, then the consumer exits on the closed channel; past the deadline the lane is
    /// aborted mid-control (the same no-recovery stance as the delivery-lane drain — an admin
    /// re-runs the command after restart). Idempotent, and a no-op when no control ever ran.
    /// Controls dispatched afterwards are dropped with a WARN. Must run while the Telegram client
    /// is still connected: draining controls issue Telegram RPCs.
    pub async fn shutdown_control_lane(&self, grace: std::time::Duration) {
        let Some(lane) = self.control_lane.get() else {
            return;
        };
        // Take (and drop) the sender first so the consumer sees a closed channel once the queue
        // empties. Guards are dropped before the await below.
        lane.sender.lock().unwrap().take();
        let worker = lane.worker.lock().unwrap().take();
        let Some(mut worker) = worker else {
            return; // Another clone is already draining (or drained) the lane.
        };
        if tokio::time::timeout(grace, &mut worker).await.is_err() {
            log::warn!(
                "Telegram control lane did not drain within {grace:?}; aborting the in-flight control"
            );
            worker.abort();
        }
    }
}

pub struct BridgeAppComponents<A, TG, OB, TC, N, D> {
    pub store: SqliteStore,
    pub management_target: TelegramDeliveryTarget,
    pub remote_message_policy: Arc<dyn ResolvedMessagePolicy>,
    /// Live, swappable sender-rule snapshot shared with `remote_message_policy` (the message hot
    /// path reads it) and the `/rule` control service (which rebuilds it on each mutation).
    pub sender_rule_snapshot: SenderRuleSnapshot,
    /// Pending-rename capture shared with the grammers ingress; the control service arms/cancels it
    /// for `/rule` renames and the ingress consumes it. Must be the SAME cache the mapper holds.
    pub pending_rename_cache: PendingRenameCache,
    pub endpoint_refresh_runner: Arc<dyn EndpointProfileRefreshRunner>,
    pub custom_emoji_purger: Arc<dyn CustomEmojiPurger>,
    /// Read-only per-set reconciliation behind `/emoji verify`; separate from the purger so the
    /// diagnostic never reaches a destroy-capable seam.
    pub custom_emoji_verifier: Arc<dyn CustomEmojiSetVerifier>,
    pub archive_topic_creator: A,
    pub telegram_sender: TG,
    pub onebot_sender: OB,
    pub telegram_control_client: TC,
    pub notify_sink: N,
    pub diagnostic_sink: D,
    pub telegram_control_parser: TelegramControlParser,
}

impl<A, TG, OB, TC> BridgeApp<A, TG, OB, TC>
where
    A: ArchiveTopicCreator + Clone + 'static,
    TG: TelegramSender + Clone + 'static,
    OB: OneBotSender + Clone + 'static,
    TC: TelegramControlSendClient + Clone + Send + Sync + 'static,
{
    pub fn from_components<N, D>(components: BridgeAppComponents<A, TG, OB, TC, N, D>) -> Self
    where
        N: NotifyCommandSink + 'static,
        D: DiagnosticSink + 'static,
    {
        Self::from_components_with_lane_manager(components, DeliveryLaneManager::new())
    }

    pub fn from_components_with_lane_manager<N, D>(
        components: BridgeAppComponents<A, TG, OB, TC, N, D>,
        lanes: DeliveryLaneManager,
    ) -> Self
    where
        N: NotifyCommandSink + 'static,
        D: DiagnosticSink + 'static,
    {
        Self::from_components_with_lane_manager_and_media_enricher(
            components,
            lanes,
            NoopResolvedMessageEnricher,
        )
    }

    pub fn from_components_with_media_enricher<N, D, E>(
        components: BridgeAppComponents<A, TG, OB, TC, N, D>,
        remote_media_enricher: E,
    ) -> BridgeApp<A, TG, OB, TC, SqliteStore, E, NoopResolvedMessageEnricher>
    where
        N: NotifyCommandSink + 'static,
        D: DiagnosticSink + 'static,
        E: ResolvedMessageEnricher + Clone + 'static,
    {
        BridgeApp::<A, TG, OB, TC>::from_components_with_media_enrichers(
            components,
            remote_media_enricher,
            NoopResolvedMessageEnricher,
        )
    }

    pub fn from_components_with_lane_manager_and_media_enricher<N, D, E>(
        components: BridgeAppComponents<A, TG, OB, TC, N, D>,
        lanes: DeliveryLaneManager,
        remote_media_enricher: E,
    ) -> BridgeApp<A, TG, OB, TC, SqliteStore, E, NoopResolvedMessageEnricher>
    where
        N: NotifyCommandSink + 'static,
        D: DiagnosticSink + 'static,
        E: ResolvedMessageEnricher + Clone + 'static,
    {
        BridgeApp::<A, TG, OB, TC>::from_components_with_lane_manager_and_media_enrichers(
            components,
            lanes,
            remote_media_enricher,
            NoopResolvedMessageEnricher,
        )
    }

    pub fn from_components_with_media_enrichers<N, D, RE, TE>(
        components: BridgeAppComponents<A, TG, OB, TC, N, D>,
        remote_media_enricher: RE,
        telegram_media_enricher: TE,
    ) -> BridgeApp<A, TG, OB, TC, SqliteStore, RE, TE>
    where
        N: NotifyCommandSink + 'static,
        D: DiagnosticSink + 'static,
        RE: ResolvedMessageEnricher + Clone + 'static,
        TE: ResolvedMessageEnricher + Clone + 'static,
    {
        BridgeApp::<A, TG, OB, TC>::from_components_with_lane_manager_and_media_enrichers(
            components,
            DeliveryLaneManager::new(),
            remote_media_enricher,
            telegram_media_enricher,
        )
    }

    pub fn from_components_with_lane_manager_and_media_enrichers<N, D, RE, TE>(
        components: BridgeAppComponents<A, TG, OB, TC, N, D>,
        lanes: DeliveryLaneManager,
        remote_media_enricher: RE,
        telegram_media_enricher: TE,
    ) -> BridgeApp<A, TG, OB, TC, SqliteStore, RE, TE>
    where
        N: NotifyCommandSink + 'static,
        D: DiagnosticSink + 'static,
        RE: ResolvedMessageEnricher + Clone + 'static,
        TE: ResolvedMessageEnricher + Clone + 'static,
    {
        let BridgeAppComponents {
            store,
            management_target,
            remote_message_policy,
            sender_rule_snapshot,
            pending_rename_cache,
            endpoint_refresh_runner,
            custom_emoji_purger,
            custom_emoji_verifier,
            archive_topic_creator,
            telegram_sender,
            onebot_sender,
            telegram_control_client,
            notify_sink,
            diagnostic_sink,
            telegram_control_parser,
        } = components;
        let callback_cache = TelegramControlCallbackCache::default();
        // The post-pipeline effects handler is type-erased and injected into all three
        // pipelines so notify/diagnostic effects run inside the lane job, on the session's
        // serial worker — restoring per-session side-effect ordering (docs/actor-runtime.md
        // §4.3 / §9). The app facade no longer runs effects itself.
        let effects_executor: Arc<dyn PipelineEffectsExecutor> = Arc::new(
            PostPipelineEffectsHandler::new(notify_sink, diagnostic_sink),
        );
        // One self-send guard shared by BOTH directions: the telegram->remote deliverer records every
        // relay into it, and the remote->telegram dedup consumes from it to suppress that relay's
        // platform echo before its mapping write commits. See services::pending_self_send.
        let pending_self_send = Arc::new(PendingSelfSend::new());
        // One first-contact admission budget shared by the remote message AND event pipelines, so
        // a key-minting flood cannot double its rate by splitting across the two ingest paths.
        let new_chat_admission = Arc::new(crate::pipelines::NewChatAdmission::new());
        let remote_to_telegram =
            RemoteToTelegramPipeline::with_store_applier_lane_manager_and_enricher(
                store.clone(),
                management_target,
                archive_topic_creator,
                telegram_sender,
                store.clone(),
                lanes.clone(),
                remote_media_enricher,
            )
            .with_resolved_message_policy(remote_message_policy)
            .with_pending_self_send(pending_self_send.clone())
            .with_new_chat_admission(new_chat_admission.clone())
            .with_effects_executor(effects_executor.clone());
        let hub = BridgePipelineHub::new(
            remote_to_telegram,
            TelegramToRemotePipeline::with_store_applier_lane_manager_and_enricher(
                store.clone(),
                onebot_sender,
                store.clone(),
                lanes.clone(),
                telegram_media_enricher,
            )
            .with_pending_self_send(pending_self_send)
            .with_effects_executor(effects_executor.clone()),
            RemoteToTelegramEventPipeline::with_store_applier_and_lane_manager(
                store.clone(),
                store.clone(),
                lanes,
            )
            .with_new_chat_admission(new_chat_admission)
            .with_effects_executor(effects_executor),
        )
        .with_telegram_control_parser(telegram_control_parser.clone());
        let telegram_control = TelegramControlDispatcher::new(
            TelegramControlRunner::new(
                TelegramControlService::new(store)
                    .with_endpoint_refresh_runner(endpoint_refresh_runner)
                    .with_custom_emoji_purger(custom_emoji_purger)
                    .with_custom_emoji_verifier(custom_emoji_verifier)
                    .with_rule_snapshot(sender_rule_snapshot)
                    .with_pending_rename_cache(pending_rename_cache),
                callback_cache.clone(),
            )
            .with_parser(telegram_control_parser),
            TelegramControlActionSender::new(telegram_control_client, callback_cache),
        );

        BridgeApp::<A, TG, OB, TC, SqliteStore, RE, TE>::new(hub, telegram_control)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum BridgeAppOutcome {
    /// A bridged message/event dispatch. Post-pipeline effects (store commands, Telegram
    /// notifications, diagnostics) run *inside the lane job*, not here, so the outcome no
    /// longer carries an effects report — see docs/actor-runtime.md §4.3.
    Bridge {
        dispatch: BridgeDispatchOutcome,
    },
    TelegramControl(TelegramControlDispatchOutcome),
}

#[derive(Debug, thiserror::Error)]
pub enum BridgeAppError {
    #[error("bridge dispatch failed: {0}")]
    Bridge(#[from] BridgeDispatchError),

    #[error("Telegram control dispatch failed: {0}")]
    TelegramControl(#[from] TelegramControlDispatchError),
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    use super::{BridgeApp, BridgeAppComponents, BridgeAppOutcome};
    use crate::adapters::onebot::{
        OneBotEndpointClient, OneBotEndpointRegistry, OneBotPipelineIngress, classify_text,
    };
    use crate::adapters::telegram::{
        TelegramCommandInput, TelegramControlDeliveryError, TelegramControlInput,
        TelegramControlSendClient, TelegramControlSendRequest, TelegramIncomingChat,
        TelegramIncomingMessage, TelegramIncomingPart, TelegramIncomingSender,
        TelegramIncomingUpdate, TelegramPipelineIngress,
    };
    use crate::app::bridge::BridgeDispatchOutcome;
    use crate::app::control::{
        PendingRenameCache, TelegramControlParser, TelegramControlResponseMode,
    };
    use crate::app::control_dispatcher::TelegramControlDispatchOutcome;
    use crate::app::effects::{
        EffectSinkError, IgnoreDiagnosticSink, IgnoreNotifySink, NotifyCommandSink,
    };
    use crate::app::http::{BridgeHttpConfig, bridge_http_router};
    use crate::app::rule_policy::empty_sender_rule_snapshot;
    use crate::delivery::{
        DeliveryLaneManager, OneBotDeliveryError, OneBotSender, TelegramDeliveryError,
        TelegramSender,
    };
    use crate::domain::{
        Endpoint, ImType, MessageMappingDraft, MessageStatus, NotifyCommand, PeerType,
        RemoteChatId, RemoteChatKey, RemoteDeliveryTarget, RemotePartId, RemoteResolvedMessageRef,
        RenderItem, ResolvedMessage, TelegramChatRef, TelegramDeliveryTarget, TelegramMessageRef,
    };
    use crate::services::{
        NoopResolvedMessageEnricher, NoopResolvedMessagePolicy, ResolvedMessageEnricher,
        UnavailableCustomEmojiPurger, UnavailableCustomEmojiSetVerifier,
        UnavailableEndpointProfileRefreshRunner,
    };
    use crate::store::SqliteStore;

    use crate::app::test_support::{FakeArchiveTopicCreator, FakeOneBotSender, FakeTelegramSender};

    #[derive(Clone)]
    struct AppendTelegramEnricher;

    impl ResolvedMessageEnricher for AppendTelegramEnricher {
        fn enrich_resolved_message<'a>(
            &'a self,
            mut resolved: ResolvedMessage,
        ) -> Pin<Box<dyn Future<Output = ResolvedMessage> + Send + 'a>> {
            Box::pin(async move {
                resolved
                    .message
                    .parts
                    .push(crate::domain::MessagePart::text(" enriched"));
                resolved
            })
        }
    }

    #[derive(Clone, Default)]
    struct FakeTelegramControlClient {
        requests: Arc<Mutex<Vec<TelegramControlSendRequest>>>,
        /// When set, each send parks on the gate first — stands in for a slow control operation
        /// so tests can assert controls run off the pump.
        gate: Option<Arc<tokio::sync::Semaphore>>,
        /// When set, the FIRST send panics instead of recording — stands in for a control
        /// handler blowing up so tests can assert the control lane survives it.
        panic_once: Arc<std::sync::atomic::AtomicBool>,
    }

    impl FakeTelegramControlClient {
        fn requests(&self) -> Vec<TelegramControlSendRequest> {
            self.requests.lock().unwrap().clone()
        }

        fn gated(gate: Arc<tokio::sync::Semaphore>) -> Self {
            Self {
                gate: Some(gate),
                ..Self::default()
            }
        }

        fn panicking_once() -> Self {
            Self {
                panic_once: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                ..Self::default()
            }
        }
    }

    impl TelegramControlSendClient for FakeTelegramControlClient {
        fn send_control_request<'a>(
            &'a self,
            request: TelegramControlSendRequest,
        ) -> Pin<Box<dyn Future<Output = Result<(), TelegramControlDeliveryError>> + Send + 'a>>
        {
            Box::pin(async move {
                if let Some(gate) = &self.gate {
                    gate.acquire().await.unwrap().forget();
                }
                if self
                    .panic_once
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    panic!("control handler blew up");
                }
                self.requests.lock().unwrap().push(request);
                Ok(())
            })
        }
    }

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    fn endpoint() -> Endpoint {
        Endpoint::new(ImType::Qq, "10001")
    }

    fn remote_chat_key() -> RemoteChatKey {
        RemoteChatKey::new(endpoint(), PeerType::Group, "42")
    }

    async fn linked_store() -> (SqliteStore, RemoteChatId) {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&remote_chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        (store, remote_chat_id)
    }

    fn app(
        store: SqliteStore,
        telegram: FakeTelegramSender,
        onebot: FakeOneBotSender,
        control_client: FakeTelegramControlClient,
    ) -> BridgeApp<
        FakeArchiveTopicCreator,
        FakeTelegramSender,
        FakeOneBotSender,
        FakeTelegramControlClient,
    > {
        app_with_lanes(
            store,
            telegram,
            onebot,
            control_client,
            DeliveryLaneManager::new(),
        )
    }

    fn app_with_lanes(
        store: SqliteStore,
        telegram: FakeTelegramSender,
        onebot: FakeOneBotSender,
        control_client: FakeTelegramControlClient,
        lanes: DeliveryLaneManager,
    ) -> BridgeApp<
        FakeArchiveTopicCreator,
        FakeTelegramSender,
        FakeOneBotSender,
        FakeTelegramControlClient,
    > {
        BridgeApp::from_components_with_lane_manager(
            BridgeAppComponents {
                store,
                management_target: TelegramDeliveryTarget {
                    chat_id: -999,
                    topic_id: None,
                },
                remote_message_policy: Arc::new(NoopResolvedMessagePolicy),
                sender_rule_snapshot: empty_sender_rule_snapshot(),
                pending_rename_cache: PendingRenameCache::default(),
                endpoint_refresh_runner: Arc::new(UnavailableEndpointProfileRefreshRunner),
                custom_emoji_purger: Arc::new(UnavailableCustomEmojiPurger),
                custom_emoji_verifier: Arc::new(UnavailableCustomEmojiSetVerifier),
                archive_topic_creator: FakeArchiveTopicCreator,
                telegram_sender: telegram,
                onebot_sender: onebot,
                telegram_control_client: control_client,
                notify_sink: IgnoreNotifySink,
                diagnostic_sink: IgnoreDiagnosticSink,
                telegram_control_parser: TelegramControlParser::default(),
            },
            lanes,
        )
    }

    /// A Telegram sender that blocks inside the lane job until the test releases a gate,
    /// standing in for an in-flight OneBot API call (e.g. `get_image`) whose response the
    /// connection read loop must stay free to demux. `entered` counts jobs that reached
    /// delivery; `gate` releases them.
    #[derive(Clone)]
    struct BarrierTelegramSender {
        entered: Arc<std::sync::atomic::AtomicUsize>,
        completed: Arc<std::sync::atomic::AtomicUsize>,
        gate: Arc<tokio::sync::Semaphore>,
    }

    impl TelegramSender for BarrierTelegramSender {
        fn send<'a>(
            &'a self,
            target: &'a TelegramDeliveryTarget,
            _item: &'a RenderItem<crate::domain::TelegramRenderMessage>,
        ) -> Pin<
            Box<dyn Future<Output = Result<TelegramMessageRef, TelegramDeliveryError>> + Send + 'a>,
        > {
            let this = self.clone();
            let chat_id = target.chat_id;
            Box::pin(async move {
                this.entered
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _permit = this.gate.acquire().await.unwrap();
                this.completed
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(TelegramMessageRef {
                    chat: TelegramChatRef { chat_id },
                    msg_id: 900,
                })
            })
        }
    }

    fn app_with_blocking_telegram(
        store: SqliteStore,
        telegram: BarrierTelegramSender,
    ) -> BridgeApp<
        FakeArchiveTopicCreator,
        BarrierTelegramSender,
        FakeOneBotSender,
        FakeTelegramControlClient,
    > {
        BridgeApp::from_components_with_lane_manager(
            BridgeAppComponents {
                store,
                management_target: TelegramDeliveryTarget {
                    chat_id: -999,
                    topic_id: None,
                },
                remote_message_policy: Arc::new(NoopResolvedMessagePolicy),
                sender_rule_snapshot: empty_sender_rule_snapshot(),
                pending_rename_cache: PendingRenameCache::default(),
                endpoint_refresh_runner: Arc::new(UnavailableEndpointProfileRefreshRunner),
                custom_emoji_purger: Arc::new(UnavailableCustomEmojiPurger),
                custom_emoji_verifier: Arc::new(UnavailableCustomEmojiSetVerifier),
                archive_topic_creator: FakeArchiveTopicCreator,
                telegram_sender: telegram,
                onebot_sender: FakeOneBotSender::default(),
                telegram_control_client: FakeTelegramControlClient::default(),
                notify_sink: IgnoreNotifySink,
                diagnostic_sink: IgnoreDiagnosticSink,
                telegram_control_parser: TelegramControlParser::default(),
            },
            DeliveryLaneManager::new(),
        )
    }

    async fn onebot_group_message(
        group_id: i64,
        message_id: i64,
        text: &str,
    ) -> crate::adapters::onebot::OneBotPipelineInput {
        let incoming = classify_text(
            &serde_json::json!({
                "post_type": "message",
                "time": 1710000000,
                "self_id": 10001,
                "message_type": "group",
                "sub_type": "normal",
                "message_id": message_id,
                "group_id": group_id,
                "user_id": 12345,
                "message": [ { "type": "text", "data": { "text": text } } ],
                "sender": {
                    "user_id": 12345,
                    "nickname": "Alice",
                    "card": "",
                    "role": "member"
                }
            })
            .to_string(),
        )
        .unwrap();
        OneBotPipelineIngress::new(endpoint())
            .accept(incoming)
            .unwrap()
    }

    async fn wait_until<F: Fn() -> bool>(limit: std::time::Duration, cond: F) -> bool {
        tokio::time::timeout(limit, async {
            while !cond() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .is_ok()
    }

    /// Regression guard for the OneBot media deadlock (C1).
    ///
    /// The Telegram sender blocks inside each lane job (modelling an in-flight `get_image`
    /// whose response the connection read loop must demux). `dispatch_onebot_input` must
    /// return *before* the job completes — otherwise the live read loop (which awaits it)
    /// would be parked on the very pipeline whose API response it owes, i.e. the deadlock.
    /// Two distinct groups also exercise cross-chat concurrency: both source lanes must
    /// reach delivery at the same time.
    #[tokio::test]
    async fn dispatch_onebot_input_is_non_blocking_and_runs_lanes_concurrently() {
        let store = migrated_store().await; // unlinked groups fall back to the management chat
        let entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let telegram = BarrierTelegramSender {
            entered: entered.clone(),
            completed: completed.clone(),
            gate: gate.clone(),
        };
        let app = app_with_blocking_telegram(store, telegram);

        // Each dispatch must return promptly even though the sender blocks in the job.
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            app.dispatch_onebot_input(onebot_group_message(100, 9001, "a").await),
        )
        .await
        .expect("dispatch_onebot_input must not block on the pipeline job")
        .expect("dispatch should enqueue successfully");
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            app.dispatch_onebot_input(onebot_group_message(200, 9002, "b").await),
        )
        .await
        .expect("dispatch_onebot_input must not block on the pipeline job")
        .expect("dispatch should enqueue successfully");

        // Both source lanes reach the blocked delivery concurrently.
        assert!(
            wait_until(std::time::Duration::from_secs(30), || entered
                .load(std::sync::atomic::Ordering::SeqCst)
                >= 2)
            .await,
            "both source lanes should reach delivery concurrently while one is blocked",
        );
        assert_eq!(
            completed.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no job should complete while the gate is closed",
        );

        // Release the gate; both jobs finish.
        gate.add_permits(2);
        assert!(
            wait_until(std::time::Duration::from_secs(30), || completed
                .load(std::sync::atomic::Ordering::SeqCst)
                >= 2)
            .await,
            "both jobs should complete after the gate opens",
        );
    }

    #[derive(Clone, Default)]
    struct RecordingNotifySink {
        commands: Arc<Mutex<Vec<NotifyCommand>>>,
    }

    impl RecordingNotifySink {
        fn commands(&self) -> Vec<NotifyCommand> {
            self.commands.lock().unwrap().clone()
        }
    }

    impl NotifyCommandSink for RecordingNotifySink {
        fn notify<'a>(
            &'a self,
            command: &'a NotifyCommand,
        ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>> {
            let commands = self.commands.clone();
            let command = command.clone();
            Box::pin(async move {
                commands.lock().unwrap().push(command);
                Ok(())
            })
        }
    }

    /// Post-pipeline effects (here, a recall's Telegram notification) must run *inside the
    /// lane job*, not on the read loop nor on a separate detached effects task. We drive the
    /// non-blocking `dispatch_onebot_input` — which no longer runs effects itself — and assert
    /// the recording notify sink eventually observes the notification, proving the lane job
    /// executed the effect. See docs/actor-runtime.md §4.3.
    #[tokio::test]
    async fn dispatch_runs_post_pipeline_effects_inside_the_lane_job() {
        let (store, remote_chat_id) = linked_store().await;
        store
            .save_message_mapping(&MessageMappingDraft {
                remote_chat_id,
                remote_sender_id: None,
                remote_msg_id: "901".to_owned(),
                remote_part_id: RemotePartId::primary(),
                tg_chat_id: -100,
                tg_msg_id: 900,
                content: "old".to_owned(),
                status: MessageStatus::Sent,
            })
            .await
            .unwrap();
        let notify = RecordingNotifySink::default();
        let app = BridgeApp::from_components(BridgeAppComponents {
            store: store.clone(),
            management_target: TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: None,
            },
            remote_message_policy: Arc::new(NoopResolvedMessagePolicy),
            sender_rule_snapshot: empty_sender_rule_snapshot(),
            pending_rename_cache: PendingRenameCache::default(),
            endpoint_refresh_runner: Arc::new(UnavailableEndpointProfileRefreshRunner),
            custom_emoji_purger: Arc::new(UnavailableCustomEmojiPurger),
            custom_emoji_verifier: Arc::new(UnavailableCustomEmojiSetVerifier),
            archive_topic_creator: FakeArchiveTopicCreator,
            telegram_sender: FakeTelegramSender::default(),
            onebot_sender: FakeOneBotSender::default(),
            telegram_control_client: FakeTelegramControlClient::default(),
            notify_sink: notify.clone(),
            diagnostic_sink: IgnoreDiagnosticSink,
            telegram_control_parser: TelegramControlParser::default(),
        });

        app.dispatch_onebot_input(onebot_recall("901").await)
            .await
            .unwrap();

        assert!(
            wait_until(std::time::Duration::from_secs(30), || !notify
                .commands()
                .is_empty())
            .await,
            "the recall notify effect must run inside the lane job after non-blocking dispatch",
        );
        let commands = notify.commands();
        assert_eq!(commands.len(), 1);
        let NotifyCommand::Telegram(notification) = &commands[0];
        assert!(notification.text.to_lowercase().contains("recall"));
        // The store command (recall mark) ran in the same job; the mapping is now recalled.
        let mappings = store
            .message_mappings_by_remote_message(remote_chat_id, "901")
            .await
            .unwrap();
        assert_eq!(mappings[0].status, MessageStatus::Recalled);
    }

    /// An OneBot sender that blocks inside the lane job until the test releases a gate, standing
    /// in for a slow remote delivery (e.g. a media upload). Mirrors `BarrierTelegramSender` for
    /// the Telegram→remote direction.
    #[derive(Clone)]
    struct BarrierOneBotSender {
        entered: Arc<std::sync::atomic::AtomicUsize>,
        completed: Arc<std::sync::atomic::AtomicUsize>,
        gate: Arc<tokio::sync::Semaphore>,
    }

    impl OneBotSender for BarrierOneBotSender {
        fn send<'a>(
            &'a self,
            target: &'a RemoteDeliveryTarget,
            _item: &'a RenderItem<crate::domain::OneBotRenderMessage>,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<RemoteResolvedMessageRef, OneBotDeliveryError>>
                    + Send
                    + 'a,
            >,
        > {
            let this = self.clone();
            let remote_chat_id = target.remote_chat_id;
            Box::pin(async move {
                this.entered
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _permit = this.gate.acquire().await.unwrap();
                this.completed
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(RemoteResolvedMessageRef {
                    remote_chat_id,
                    msg_id: "r900".to_owned(),
                })
            })
        }
    }

    fn app_with_blocking_onebot(
        store: SqliteStore,
        onebot: BarrierOneBotSender,
    ) -> BridgeApp<
        FakeArchiveTopicCreator,
        FakeTelegramSender,
        BarrierOneBotSender,
        FakeTelegramControlClient,
    > {
        BridgeApp::from_components_with_lane_manager(
            BridgeAppComponents {
                store,
                management_target: TelegramDeliveryTarget {
                    chat_id: -999,
                    topic_id: None,
                },
                remote_message_policy: Arc::new(NoopResolvedMessagePolicy),
                sender_rule_snapshot: empty_sender_rule_snapshot(),
                pending_rename_cache: PendingRenameCache::default(),
                endpoint_refresh_runner: Arc::new(UnavailableEndpointProfileRefreshRunner),
                custom_emoji_purger: Arc::new(UnavailableCustomEmojiPurger),
                custom_emoji_verifier: Arc::new(UnavailableCustomEmojiSetVerifier),
                archive_topic_creator: FakeArchiveTopicCreator,
                telegram_sender: FakeTelegramSender::default(),
                onebot_sender: onebot,
                telegram_control_client: FakeTelegramControlClient::default(),
                notify_sink: IgnoreNotifySink,
                diagnostic_sink: IgnoreDiagnosticSink,
                telegram_control_parser: TelegramControlParser::default(),
            },
            DeliveryLaneManager::new(),
        )
    }

    async fn linked_store_two_chats() -> SqliteStore {
        let store = migrated_store().await;
        let remote_a = store
            .upsert_remote_chat(
                &RemoteChatKey::new(endpoint(), PeerType::Group, "42"),
                Some("a"),
            )
            .await
            .unwrap();
        store.upsert_direct_link(2, -100, remote_a).await.unwrap();
        let remote_b = store
            .upsert_remote_chat(
                &RemoteChatKey::new(endpoint(), PeerType::Group, "43"),
                Some("b"),
            )
            .await
            .unwrap();
        store.upsert_direct_link(2, -200, remote_b).await.unwrap();
        store
    }

    fn telegram_message_in(
        chat_id: i64,
        msg_id: i32,
        text: &str,
    ) -> crate::adapters::telegram::TelegramPipelineInput {
        TelegramPipelineIngress.accept(TelegramIncomingUpdate::Message(TelegramIncomingMessage {
            chat: TelegramIncomingChat {
                chat_id,
                packed_type: 2,
            },
            message_id: msg_id,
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
        }))
    }

    /// Telegram-side analogue of `dispatch_onebot_input_is_non_blocking_and_runs_lanes_concurrently`:
    /// the OneBot delivery blocks inside each lane job, yet `dispatch_telegram_input` must return
    /// before the job completes (non-blocking pump) and two distinct chats must reach delivery
    /// concurrently (per-chat lanes, §4.5).
    #[tokio::test]
    async fn dispatch_telegram_input_is_non_blocking_and_runs_lanes_concurrently() {
        let store = linked_store_two_chats().await;
        let entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let onebot = BarrierOneBotSender {
            entered: entered.clone(),
            completed: completed.clone(),
            gate: gate.clone(),
        };
        let app = app_with_blocking_onebot(store, onebot);

        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            app.dispatch_telegram_input(telegram_message_in(-100, 1, "a")),
        )
        .await
        .expect("dispatch_telegram_input must not block on the pipeline job")
        .expect("dispatch should enqueue successfully");
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            app.dispatch_telegram_input(telegram_message_in(-200, 2, "b")),
        )
        .await
        .expect("dispatch_telegram_input must not block on the pipeline job")
        .expect("dispatch should enqueue successfully");

        assert!(
            wait_until(std::time::Duration::from_secs(30), || entered
                .load(std::sync::atomic::Ordering::SeqCst)
                >= 2)
            .await,
            "both chat lanes should reach delivery concurrently while one is blocked",
        );
        assert_eq!(
            completed.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no job should complete while the gate is closed",
        );

        gate.add_permits(2);
        assert!(
            wait_until(std::time::Duration::from_secs(30), || completed
                .load(std::sync::atomic::Ordering::SeqCst)
                >= 2)
            .await,
            "both jobs should complete after the gate opens",
        );
    }

    /// Controls must not execute inline on the pump: a slow control (here: a gated control-client
    /// send, standing in for `/emoji purge-all`'s minutes of sticker-set RPCs) would freeze ALL
    /// Telegram ingress. `dispatch_telegram_input` enqueues onto the serialized control lane and
    /// returns immediately; the lane executes every queued control once unblocked.
    #[tokio::test]
    async fn dispatch_telegram_input_runs_controls_off_the_pump() {
        let (store, _) = linked_store().await;
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let control_client = FakeTelegramControlClient::gated(gate.clone());
        let app = app(
            store,
            FakeTelegramSender::default(),
            FakeOneBotSender::default(),
            control_client.clone(),
        );

        for _ in 0..2 {
            tokio::time::timeout(
                std::time::Duration::from_secs(30),
                app.dispatch_telegram_input(telegram_control("/rule")),
            )
            .await
            .expect("dispatch must not block on the control execution")
            .expect("dispatch should enqueue successfully");
        }
        assert!(
            control_client.requests().is_empty(),
            "no control completes while the gate is closed",
        );

        gate.add_permits(2);
        assert!(
            wait_until(std::time::Duration::from_secs(30), || control_client
                .requests()
                .len()
                >= 2)
            .await,
            "both queued controls execute once the lane unblocks",
        );
    }

    /// The control lane consumer is a process-lifetime singleton: a control handler panicking
    /// must not kill it (later controls would be silently dropped forever). The first control's
    /// send panics inside the lane; the second must still execute on the SAME lane.
    #[tokio::test]
    async fn control_lane_survives_a_panicking_handler() {
        let (store, _) = linked_store().await;
        let control_client = FakeTelegramControlClient::panicking_once();
        let app = app(
            store,
            FakeTelegramSender::default(),
            FakeOneBotSender::default(),
            control_client.clone(),
        );

        app.dispatch_telegram_input(telegram_control("/rule"))
            .await
            .expect("the panicking control should still enqueue");
        app.dispatch_telegram_input(telegram_control("/rule"))
            .await
            .expect("a control after the panicking one should still enqueue");

        assert!(
            wait_until(std::time::Duration::from_secs(30), || !control_client
                .requests()
                .is_empty())
            .await,
            "a control queued after a panicking one must still execute",
        );
    }

    /// Shutdown closes intake, flushes the already-queued controls, and drops anything dispatched
    /// afterwards — a restart must not silently eat an admin command that had already been
    /// accepted, and must not accept new ones into a dead lane.
    #[tokio::test]
    async fn shutdown_control_lane_drains_queued_controls_then_drops_new_ones() {
        let (store, _) = linked_store().await;
        let control_client = FakeTelegramControlClient::default();
        let app = app(
            store,
            FakeTelegramSender::default(),
            FakeOneBotSender::default(),
            control_client.clone(),
        );

        app.dispatch_telegram_input(telegram_control("/rule"))
            .await
            .unwrap();
        app.dispatch_telegram_input(telegram_control("/rule"))
            .await
            .unwrap();
        app.shutdown_control_lane(std::time::Duration::from_secs(30))
            .await;
        assert_eq!(
            control_client.requests().len(),
            2,
            "queued controls flush before the lane exits"
        );

        app.dispatch_telegram_input(telegram_control("/rule"))
            .await
            .expect("post-shutdown dispatch is dropped, not an error");
        app.shutdown_control_lane(std::time::Duration::from_secs(30))
            .await; // idempotent
        assert_eq!(
            control_client.requests().len(),
            2,
            "controls dispatched after shutdown are dropped"
        );
    }

    /// A control stuck past the grace window is aborted (no-recovery, same stance as the delivery
    /// lane drain) instead of holding process shutdown hostage.
    #[tokio::test]
    async fn shutdown_control_lane_aborts_a_stuck_control_after_grace() {
        let (store, _) = linked_store().await;
        let gate = Arc::new(tokio::sync::Semaphore::new(0)); // never released
        let control_client = FakeTelegramControlClient::gated(gate);
        let app = app(
            store,
            FakeTelegramSender::default(),
            FakeOneBotSender::default(),
            control_client.clone(),
        );
        // Pause AFTER the sqlx setup: the pool's acquire timeout runs on tokio time, and paused
        // time auto-advances it past the real SQLite work. Nothing below touches the store, so
        // the grace timeout is the only timer left and the test completes on virtual time.
        tokio::time::pause();

        app.dispatch_telegram_input(telegram_control("/rule"))
            .await
            .unwrap();
        app.shutdown_control_lane(std::time::Duration::from_secs(1))
            .await;
        assert!(
            control_client.requests().is_empty(),
            "the stuck control never completed and was abandoned"
        );
    }

    fn telegram_message(text: &str) -> crate::adapters::telegram::TelegramPipelineInput {
        TelegramPipelineIngress.accept(TelegramIncomingUpdate::Message(TelegramIncomingMessage {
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
        }))
    }

    async fn onebot_message(text: &str) -> crate::adapters::onebot::OneBotPipelineInput {
        let incoming = classify_text(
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
                    { "type": "text", "data": { "text": text } }
                ],
                "sender": {
                    "user_id": 12345,
                    "nickname": "Alice",
                    "card": "",
                    "role": "member"
                }
            })
            .to_string(),
        )
        .unwrap();
        OneBotPipelineIngress::new(endpoint())
            .accept(incoming)
            .unwrap()
    }

    async fn onebot_recall(message_id: &str) -> crate::adapters::onebot::OneBotPipelineInput {
        let incoming = classify_text(
            &serde_json::json!({
                "post_type": "notice",
                "notice_type": "group_recall",
                "time": 1710000001,
                "self_id": 10001,
                "message_id": message_id,
                "group_id": 42,
                "user_id": 12345,
                "operator_id": 12345
            })
            .to_string(),
        )
        .unwrap();
        OneBotPipelineIngress::new(endpoint())
            .accept(incoming)
            .unwrap()
    }

    fn telegram_control(command: &str) -> crate::adapters::telegram::TelegramPipelineInput {
        crate::adapters::telegram::TelegramPipelineInput::Control(TelegramControlInput::Command(
            TelegramCommandInput {
                chat_id: -100,
                packed_type: 2,
                message_id: Some(42),
                topic_id: None,
                reply_to_message_id: None,
                command: command.to_owned(),
            },
        ))
    }

    #[tokio::test]
    async fn app_runs_onebot_pipeline_and_post_effects() {
        let (store, remote_chat_id) = linked_store().await;
        let telegram = FakeTelegramSender::default();
        let app = app(
            store.clone(),
            telegram,
            FakeOneBotSender::default(),
            FakeTelegramControlClient::default(),
        );

        let outcome = app
            .handle_onebot_input(onebot_message("hello").await)
            .await
            .unwrap();

        let BridgeAppOutcome::Bridge { dispatch } = outcome else {
            unreachable!();
        };
        assert!(matches!(
            dispatch,
            BridgeDispatchOutcome::RemoteToTelegram(_)
        ));
        // Post-pipeline effects now run inside the lane job; the persisted mapping
        // (a StoreCommand applied in the job) proves the job ran to completion.
        let mapping = store
            .message_mapping_by_remote_part(
                remote_chat_id,
                "901",
                &crate::domain::RemotePartId::primary(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mapping.tg_msg_id, 900);
    }

    #[tokio::test]
    async fn app_runs_telegram_message_pipeline_and_post_effects() {
        let (store, remote_chat_id) = linked_store().await;
        let onebot = FakeOneBotSender::default();
        let app = app(
            store.clone(),
            FakeTelegramSender::default(),
            onebot.clone(),
            FakeTelegramControlClient::default(),
        );

        let outcome = app
            .handle_telegram_input(telegram_message("hello remote"))
            .await
            .unwrap();

        let BridgeAppOutcome::Bridge { dispatch } = outcome else {
            unreachable!();
        };
        assert!(matches!(
            dispatch,
            BridgeDispatchOutcome::TelegramToRemote(_)
        ));
        assert_eq!(onebot.sent.lock().unwrap().as_slice(), &["hello remote"]);
        let mapping = store
            .message_mapping_by_telegram(-100, 42)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mapping.remote_chat_id, remote_chat_id);
    }

    #[tokio::test]
    async fn app_can_inject_telegram_media_enricher() {
        let (store, _) = linked_store().await;
        let onebot = FakeOneBotSender::default();
        let app = BridgeApp::from_components_with_media_enrichers(
            BridgeAppComponents {
                store,
                management_target: TelegramDeliveryTarget {
                    chat_id: -999,
                    topic_id: None,
                },
                remote_message_policy: Arc::new(NoopResolvedMessagePolicy),
                sender_rule_snapshot: empty_sender_rule_snapshot(),
                pending_rename_cache: PendingRenameCache::default(),
                endpoint_refresh_runner: Arc::new(UnavailableEndpointProfileRefreshRunner),
                custom_emoji_purger: Arc::new(UnavailableCustomEmojiPurger),
                custom_emoji_verifier: Arc::new(UnavailableCustomEmojiSetVerifier),
                archive_topic_creator: FakeArchiveTopicCreator,
                telegram_sender: FakeTelegramSender::default(),
                onebot_sender: onebot.clone(),
                telegram_control_client: FakeTelegramControlClient::default(),
                notify_sink: IgnoreNotifySink,
                diagnostic_sink: IgnoreDiagnosticSink,
                telegram_control_parser: TelegramControlParser::default(),
            },
            NoopResolvedMessageEnricher,
            AppendTelegramEnricher,
        );

        app.handle_telegram_input(telegram_message("hello"))
            .await
            .unwrap();

        assert_eq!(onebot.sent.lock().unwrap().as_slice(), &["hello enriched"]);
    }

    #[tokio::test]
    async fn app_components_share_lanes_between_remote_messages_and_events() {
        let (store, remote_chat_id) = linked_store().await;
        let lanes = DeliveryLaneManager::new();
        let app = app_with_lanes(
            store.clone(),
            FakeTelegramSender::default(),
            FakeOneBotSender::default(),
            FakeTelegramControlClient::default(),
            lanes.clone(),
        );

        app.handle_onebot_input(onebot_message("hello").await)
            .await
            .unwrap();
        assert_eq!(lanes.lane_count().await, 1);

        app.handle_onebot_input(onebot_recall("901").await)
            .await
            .unwrap();
        assert_eq!(lanes.lane_count().await, 1);

        let mapping = store
            .message_mapping_by_remote_part(remote_chat_id, "901", &RemotePartId::primary())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mapping.status, MessageStatus::Recalled);
    }

    #[tokio::test]
    async fn app_dispatches_telegram_control_to_control_sender() {
        let (store, _) = linked_store().await;
        let control_client = FakeTelegramControlClient::default();
        let app = app(
            store,
            FakeTelegramSender::default(),
            FakeOneBotSender::default(),
            control_client.clone(),
        );

        let outcome = app
            .handle_telegram_input(telegram_control("/help"))
            .await
            .unwrap();

        assert!(matches!(
            outcome,
            BridgeAppOutcome::TelegramControl(TelegramControlDispatchOutcome::Sent(_))
        ));
        let TelegramControlSendRequest::Reply { html, .. } = &control_client.requests()[0] else {
            unreachable!();
        };
        assert!(html.contains("help - Show command list."));
    }

    #[tokio::test]
    async fn app_ignores_commands_for_other_bots_when_parser_is_configured() {
        let (store, _) = linked_store().await;
        let control_client = FakeTelegramControlClient::default();
        let app = BridgeApp::from_components(BridgeAppComponents {
            store,
            management_target: TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: None,
            },
            remote_message_policy: Arc::new(NoopResolvedMessagePolicy),
            sender_rule_snapshot: empty_sender_rule_snapshot(),
            pending_rename_cache: PendingRenameCache::default(),
            endpoint_refresh_runner: Arc::new(UnavailableEndpointProfileRefreshRunner),
            custom_emoji_purger: Arc::new(UnavailableCustomEmojiPurger),
            custom_emoji_verifier: Arc::new(UnavailableCustomEmojiSetVerifier),
            archive_topic_creator: FakeArchiveTopicCreator,
            telegram_sender: FakeTelegramSender::default(),
            onebot_sender: FakeOneBotSender::default(),
            telegram_control_client: control_client.clone(),
            notify_sink: IgnoreNotifySink,
            diagnostic_sink: IgnoreDiagnosticSink,
            telegram_control_parser: TelegramControlParser::new(Some("TelePorterBot".to_owned())),
        });

        let outcome = app
            .handle_telegram_input(telegram_control("/help@OtherBot"))
            .await
            .unwrap();

        assert!(matches!(
            outcome,
            BridgeAppOutcome::TelegramControl(TelegramControlDispatchOutcome::Ignored(_))
        ));
        assert!(control_client.requests().is_empty());
    }

    #[tokio::test]
    async fn app_can_handle_control_input_directly() {
        let (store, _) = linked_store().await;
        let control_client = FakeTelegramControlClient::default();
        let app = app(
            store,
            FakeTelegramSender::default(),
            FakeOneBotSender::default(),
            control_client.clone(),
        );

        let outcome = app
            .handle_telegram_control(TelegramControlInput::Command(TelegramCommandInput {
                chat_id: -100,
                packed_type: 2,
                message_id: Some(42),
                topic_id: None,
                reply_to_message_id: None,
                command: "/status".to_owned(),
            }))
            .await
            .unwrap();

        let BridgeAppOutcome::TelegramControl(TelegramControlDispatchOutcome::Sent(response)) =
            outcome
        else {
            unreachable!();
        };
        assert_eq!(response.mode, TelegramControlResponseMode::Reply);
        assert_eq!(control_client.requests().len(), 1);
    }

    #[tokio::test]
    async fn components_can_share_onebot_registry_with_http_state() {
        let (store, _) = linked_store().await;
        let registry = OneBotEndpointRegistry::<OneBotEndpointClient>::new();
        let app = BridgeApp::from_components(BridgeAppComponents {
            store,
            management_target: TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: None,
            },
            remote_message_policy: Arc::new(NoopResolvedMessagePolicy),
            sender_rule_snapshot: empty_sender_rule_snapshot(),
            pending_rename_cache: PendingRenameCache::default(),
            endpoint_refresh_runner: Arc::new(UnavailableEndpointProfileRefreshRunner),
            custom_emoji_purger: Arc::new(UnavailableCustomEmojiPurger),
            custom_emoji_verifier: Arc::new(UnavailableCustomEmojiSetVerifier),
            archive_topic_creator: FakeArchiveTopicCreator,
            telegram_sender: FakeTelegramSender::default(),
            onebot_sender: registry.clone(),
            telegram_control_client: FakeTelegramControlClient::default(),
            notify_sink: IgnoreNotifySink,
            diagnostic_sink: IgnoreDiagnosticSink,
            telegram_control_parser: TelegramControlParser::default(),
        });
        let state = BridgeHttpConfig::localhost(0).onebot_state(registry.clone(), app);

        let _router = bridge_http_router(state);
        assert!(registry.is_empty().await);
    }
}
