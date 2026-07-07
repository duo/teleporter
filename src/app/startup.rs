use std::sync::Arc;

use flexi_logger::LoggerHandle;

use crate::adapters::telegram::TelegramSendClient;
use crate::app::{
    BridgeServerDependencies, BridgeServerParts, ConfiguredDiagnosticSink, LoadedBridgeConfig,
    LoggingConfig, LoggingInitError, TelegramCustomEmojiAlertSink, TelegramNotifySink,
    init_logging,
};
use crate::delivery::TelegramSender;
use crate::pipelines::ArchiveTopicCreator;
use crate::store::{SqliteStore, StoreError};

pub trait LoggerInitializer: Send + Sync {
    type Handle;

    fn init(&self, config: &LoggingConfig) -> Result<Self::Handle, LoggingInitError>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FlexiLoggerInitializer;

impl LoggerInitializer for FlexiLoggerInitializer {
    type Handle = LoggerHandle;

    fn init(&self, config: &LoggingConfig) -> Result<Self::Handle, LoggingInitError> {
        init_logging(config)
    }
}

pub struct BridgeBootstrapDependencies<F, L = FlexiLoggerInitializer> {
    /// Builds the server dependencies OVER THE STORE this bootstrap opened.
    ///
    /// A factory rather than a ready-made `BridgeServerDependencies`, because some of those
    /// dependencies are store-backed and MUST use the very handle the server is assembled around:
    /// the custom-emoji gateway takes a read-only slot-claims port at construction time, and its
    /// truncation guard compares the remote sticker-set layout against that database inside the
    /// publish lock. Handed a pre-built value, a caller could wire the gateway to store A while
    /// bootstrap opened store B, and the guard would then be judging a different world — the failure
    /// this campaign exists to make unrepresentable. Taking the store as an argument means there is
    /// no second store to pass.
    pub server: F,
    pub logger: L,
}

impl<F> BridgeBootstrapDependencies<F, FlexiLoggerInitializer> {
    pub fn new(server: F) -> Self {
        Self {
            server,
            logger: FlexiLoggerInitializer,
        }
    }
}

impl<F, L> BridgeBootstrapDependencies<F, L> {
    pub fn with_logger<L2>(self, logger: L2) -> BridgeBootstrapDependencies<F, L2> {
        BridgeBootstrapDependencies {
            server: self.server,
            logger,
        }
    }
}

pub struct BridgeBootstrapParts<A, TG, TC, LH> {
    pub server: BridgeServerParts<A, TG, TC>,
    pub logger_handle: LH,
}

#[derive(Clone)]
pub struct BridgeEffectSinks<N, D> {
    pub notify_sink: N,
    pub diagnostic_sink: D,
    /// Where custom-emoji operator alerts go IN ADDITION to the log, or `None` to keep them
    /// log-only.
    ///
    /// Built here because this is the only place that sees both `diagnostics.telegram_notify` and
    /// `runtime.management_target` — `ValidatedBridgeRuntimeConfig`, which is what server assembly
    /// receives, carries no diagnostics at all. Erased to a trait object so the three consumers
    /// (periodic refresh, connect hook, lazy badge trigger) can each hold a clone without three more
    /// generic parameters spreading through server assembly.
    pub custom_emoji_alert_sink: Option<Arc<dyn crate::services::CustomEmojiAlertSink>>,
}

pub type TelegramBridgeEffectSinks<C> =
    BridgeEffectSinks<TelegramNotifySink<C>, ConfiguredDiagnosticSink<C>>;

pub fn telegram_effect_sinks_from_config<C>(
    config: &LoadedBridgeConfig,
    telegram_client: C,
) -> TelegramBridgeEffectSinks<C>
where
    C: TelegramSendClient + Clone + Send + Sync + 'static,
{
    // `None` when telegram_notify is off, which is what keeps AC6 true by construction: with no sink
    // to escalate to, `dispatch_operator_alerts` degrades to exactly the logging it did before this
    // feature existed. Note only the TELEGRAM hop is gated — the log arm is never configurable.
    let custom_emoji_alert_sink: Option<Arc<dyn crate::services::CustomEmojiAlertSink>> =
        config.diagnostics.telegram_notify.then(|| {
            Arc::new(TelegramCustomEmojiAlertSink::new(
                telegram_client.clone(),
                config.runtime.management_target.clone(),
            )) as Arc<dyn crate::services::CustomEmojiAlertSink>
        });

    BridgeEffectSinks {
        notify_sink: TelegramNotifySink::new(telegram_client.clone()),
        diagnostic_sink: ConfiguredDiagnosticSink::from_config(
            config.diagnostics,
            telegram_client,
            config.runtime.management_target.clone(),
        ),
        custom_emoji_alert_sink,
    }
}

pub async fn bootstrap_bridge_server<A, TG, TC, N, D, F, L>(
    config: LoadedBridgeConfig,
    dependencies: BridgeBootstrapDependencies<F, L>,
) -> Result<BridgeBootstrapParts<A, TG, TC, L::Handle>, BridgeBootstrapError>
where
    A: ArchiveTopicCreator + Clone + Send + Sync + 'static,
    TG: TelegramSender + Clone + Send + Sync + 'static,
    TC: crate::adapters::telegram::TelegramControlSendClient + Clone + Send + Sync + 'static,
    N: crate::app::NotifyCommandSink + Clone + Send + Sync + 'static,
    D: crate::app::DiagnosticSink + Clone + Send + Sync + 'static,
    F: FnOnce(SqliteStore) -> BridgeServerDependencies<A, TG, TC, N, D>,
    L: LoggerInitializer,
{
    let logger_handle = dependencies.logger.init(&config.logging)?;
    crate::services::StageTimingPolicy::install(
        config.telemetry.trace_timing,
        config.telemetry.trace_timing_slow_ms,
    );
    // Open + migrate AFTER logging/timing are up, so a store failure is reported through the
    // configured logger rather than to a bare stderr. `from_runtime_config` no longer does this
    // itself: the custom-emoji gateway needs a slot-claims port over the same store at construction
    // time, so store ownership has to sit above server assembly.
    //
    // The dependency factory then runs against THIS handle (a clone shares the pool), which is what
    // makes "the gateway's claims port and the server read the same database" a property of the
    // signature rather than of a comment asking callers to be careful.
    let store = SqliteStore::connect_with_config(config.runtime.store.clone()).await?;
    store.migrate().await?;
    let server_dependencies = (dependencies.server)(store.clone());
    let server =
        BridgeServerParts::from_runtime_config(store, config.runtime, server_dependencies).await?;

    Ok(BridgeBootstrapParts {
        server,
        logger_handle,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum BridgeBootstrapError {
    #[error("failed to initialize logging: {0}")]
    Logging(#[from] LoggingInitError),

    #[error("failed to initialize store: {0}")]
    Store(#[from] StoreError),
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use super::{
        BridgeBootstrapDependencies, BridgeBootstrapError, FlexiLoggerInitializer,
        LoggerInitializer, bootstrap_bridge_server, telegram_effect_sinks_from_config,
    };
    use crate::adapters::telegram::{
        TelegramControlDeliveryError, TelegramControlSendClient, TelegramControlSendRequest,
        TelegramSendClient, TelegramSendRequest,
    };
    use crate::app::effects::{
        DiagnosticSink, IgnoreDiagnosticSink, IgnoreNotifySink, NotifyCommandSink,
    };
    use crate::app::http::{BridgeHttpConfig, HEALTH_PATH};
    use crate::app::{
        BridgeConfigDocument, BridgeServerDependencies, LoadedBridgeConfig, LoggingConfig,
        LoggingInitError,
    };
    use crate::delivery::{TelegramDeliveryError, TelegramSender};
    use crate::domain::{
        BridgeDirection, NotifyCommand, PipelineDiagnostic, PipelineDiagnosticKind, RenderItem,
        SourceMessageRef, TelegramChatRef, TelegramDeliveryTarget, TelegramEventNotification,
        TelegramMessageRef,
    };
    use crate::pipelines::{
        ArchiveTopicCreator, CreateArchiveTopicRequest, RemoteToTelegramResolveError,
    };
    use crate::store::SqliteStore;

    const MINIMAL_TOML: &str = r#"
        [store]
        database_url = "sqlite::memory:"

        [http]
        bind_addr = "127.0.0.1:8080"

        [telegram.client]
        admin_id = 42
        api_id = 12345
        api_hash = "api-hash"
        bot_token = "123:token"

        [telegram.management]
        chat_id = -100
    "#;

    #[derive(Clone)]
    struct FakeArchiveTopicCreator;

    impl ArchiveTopicCreator for FakeArchiveTopicCreator {
        fn create_archive_topic(
            &self,
            _request: CreateArchiveTopicRequest,
        ) -> Pin<Box<dyn Future<Output = Result<i32, RemoteToTelegramResolveError>> + Send + '_>>
        {
            Box::pin(async { Ok(88) })
        }

        fn edit_archive_topic_title(
            &self,
            _archive_chat_id: i64,
            _topic_id: i32,
            _title: String,
        ) -> Pin<Box<dyn Future<Output = Result<(), RemoteToTelegramResolveError>> + Send + '_>>
        {
            Box::pin(async { Ok(()) })
        }
    }

    #[derive(Clone, Default)]
    struct FakeTelegramSender;

    impl TelegramSender for FakeTelegramSender {
        fn send<'a>(
            &'a self,
            target: &'a TelegramDeliveryTarget,
            _item: &'a RenderItem<crate::domain::TelegramRenderMessage>,
        ) -> Pin<
            Box<dyn Future<Output = Result<TelegramMessageRef, TelegramDeliveryError>> + Send + 'a>,
        > {
            let chat_id = target.chat_id;
            Box::pin(async move {
                Ok(TelegramMessageRef {
                    chat: crate::domain::TelegramChatRef { chat_id },
                    msg_id: 900,
                })
            })
        }
    }

    #[derive(Clone, Default)]
    struct FakeTelegramSendClient {
        sent: Arc<Mutex<Vec<TelegramSendRequest>>>,
    }

    impl FakeTelegramSendClient {
        fn sent(&self) -> Vec<TelegramSendRequest> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl TelegramSendClient for FakeTelegramSendClient {
        fn send_request<'a>(
            &'a self,
            request: TelegramSendRequest,
        ) -> Pin<
            Box<dyn Future<Output = Result<TelegramMessageRef, TelegramDeliveryError>> + Send + 'a>,
        > {
            Box::pin(async move {
                let target = match &request {
                    TelegramSendRequest::Text { target, .. }
                    | TelegramSendRequest::Html { target, .. }
                    | TelegramSendRequest::Photo { target, .. }
                    | TelegramSendRequest::Document { target, .. }
                    | TelegramSendRequest::Voice { target, .. }
                    | TelegramSendRequest::Video { target, .. }
                    | TelegramSendRequest::Sticker { target, .. }
                    | TelegramSendRequest::Location { target, .. } => target.clone(),
                };
                self.sent.lock().unwrap().push(request);
                Ok(TelegramMessageRef {
                    chat: TelegramChatRef {
                        chat_id: target.chat_id,
                    },
                    msg_id: 901,
                })
            })
        }
    }

    #[derive(Clone, Default)]
    struct FakeControlClient;

    impl TelegramControlSendClient for FakeControlClient {
        fn send_control_request<'a>(
            &'a self,
            _request: TelegramControlSendRequest,
        ) -> Pin<Box<dyn Future<Output = Result<(), TelegramControlDeliveryError>> + Send + 'a>>
        {
            Box::pin(async { Ok(()) })
        }
    }

    #[derive(Clone, Default)]
    struct FakeLogger {
        initialized: Arc<Mutex<usize>>,
        fail: bool,
    }

    impl FakeLogger {
        fn failing() -> Self {
            Self {
                initialized: Arc::new(Mutex::new(0)),
                fail: true,
            }
        }

        fn initialized_count(&self) -> usize {
            *self.initialized.lock().unwrap()
        }
    }

    impl LoggerInitializer for FakeLogger {
        type Handle = FakeLoggerHandle;

        fn init(&self, config: &LoggingConfig) -> Result<Self::Handle, LoggingInitError> {
            *self.initialized.lock().unwrap() += 1;
            if self.fail {
                return Err(LoggingInitError::NoOutput);
            }
            Ok(FakeLoggerHandle {
                level: config.level.clone(),
            })
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct FakeLoggerHandle {
        level: String,
    }

    fn loaded_config() -> LoadedBridgeConfig {
        BridgeConfigDocument::from_toml_str(MINIMAL_TOML)
            .unwrap()
            .into_loaded_config()
            .unwrap()
    }

    fn loaded_config_with_telegram_diagnostics() -> LoadedBridgeConfig {
        BridgeConfigDocument::from_toml_str(
            r#"
            [store]
            database_url = "sqlite::memory:"

            [http]
            bind_addr = "127.0.0.1:8080"

            [telegram.client]
            admin_id = 42
            api_id = 12345
            api_hash = "api-hash"
            bot_token = "123:token"

            [telegram.management]
            chat_id = -100
            topic_id = 9

            [diagnostics]
            telegram_notify = true
            "#,
        )
        .unwrap()
        .into_loaded_config()
        .unwrap()
    }

    fn diagnostic_record() -> crate::app::PipelineDiagnosticRecord {
        crate::app::PipelineDiagnosticRecord {
            direction: BridgeDirection::RemoteToTelegram,
            source: SourceMessageRef::Telegram {
                chat: TelegramChatRef { chat_id: -200 },
                msg_id: 44,
            },
            diagnostic: PipelineDiagnostic {
                kind: PipelineDiagnosticKind::DeliveryFailed,
                message: "send failed".to_owned(),
            },
        }
    }

    fn notify_command() -> NotifyCommand {
        NotifyCommand::Telegram(TelegramEventNotification {
            target: TelegramDeliveryTarget {
                chat_id: -300,
                topic_id: Some(5),
            },
            reply_to: Some(TelegramMessageRef {
                chat: TelegramChatRef { chat_id: -300 },
                msg_id: 7,
            }),
            text: "remote message recalled".to_owned(),
            entities: Vec::new(),
        })
    }

    fn server_dependencies(
        _store: SqliteStore,
    ) -> BridgeServerDependencies<
        FakeArchiveTopicCreator,
        FakeTelegramSender,
        FakeControlClient,
        IgnoreNotifySink,
        IgnoreDiagnosticSink,
    > {
        BridgeServerDependencies {
            archive_topic_creator: FakeArchiveTopicCreator,
            telegram_sender: FakeTelegramSender,
            telegram_control_client: FakeControlClient,
            notify_sink: IgnoreNotifySink,
            diagnostic_sink: IgnoreDiagnosticSink,
            custom_emoji_alert_sink: None,
            custom_emoji_publisher: None,
            custom_emoji_deleter: None,
            custom_emoji_set_reader: None,
            telegram_control_parser: crate::app::control::TelegramControlParser::default(),
            telegram_media_enricher: Arc::new(crate::services::NoopResolvedMessageEnricher),
            background_tasks: crate::background::BackgroundTasks::new(),
            pending_rename_cache: crate::app::control::PendingRenameCache::default(),
        }
    }

    /// The dependency factory receives THE store the server is assembled around, not a second
    /// connection to the same URL.
    ///
    /// Asserted by writing through the handle the factory was handed and reading it back through
    /// `parts.server.store`. The config is `sqlite::memory:`, where every pool is its own private
    /// database — so if bootstrap ever went back to opening a store of its own, the read would come
    /// back empty rather than merely "eventually consistent". That is the mis-wiring the factory
    /// signature exists to prevent: a custom-emoji gateway built over one database while the server
    /// writes to another would make every slot-claim guard judge a world nobody updates.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn bootstrap_hands_the_dependency_factory_the_store_the_server_uses() {
        let _timing_gate = crate::services::StageTimingPolicy::test_gate_guard();
        let captured: Arc<Mutex<Option<SqliteStore>>> = Arc::new(Mutex::new(None));
        let sink = captured.clone();
        let bootstrap_dependencies = BridgeBootstrapDependencies::new(move |store: SqliteStore| {
            *sink.lock().unwrap() = Some(store.clone());
            server_dependencies(store)
        })
        .with_logger(FakeLogger::default());

        let parts = bootstrap_bridge_server(loaded_config(), bootstrap_dependencies)
            .await
            .unwrap();

        let factory_store = captured
            .lock()
            .unwrap()
            .clone()
            .expect("the dependency factory must run");
        factory_store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();

        let sets = parts.server.store.list_custom_emoji_sets().await.unwrap();
        assert_eq!(
            sets.len(),
            1,
            "the server must read the very database the factory was given",
        );
        assert_eq!(sets[0].set_name, "teleporter_ce_0_by_bot");
    }

    // `bootstrap_bridge_server` installs the process-global stage-timing gate, so it must hold the
    // shared gate lock or it races the timing tests' install()/reset() expectations. The guard is a
    // std `MutexGuard` held across `.await`, hence the explicit single-threaded flavor — safe
    // because nothing else can be scheduled on this runtime while the guard is held.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn bootstrap_initializes_logging_and_builds_server_parts() {
        let _timing_gate = crate::services::StageTimingPolicy::test_gate_guard();
        let logger = FakeLogger::default();
        let bootstrap_dependencies =
            BridgeBootstrapDependencies::new(server_dependencies).with_logger(logger.clone());

        let parts = bootstrap_bridge_server(loaded_config(), bootstrap_dependencies)
            .await
            .unwrap();

        assert_eq!(logger.initialized_count(), 1);
        assert_eq!(parts.logger_handle.level, "info");
        assert_eq!(
            parts.server.http.bind_addr,
            BridgeHttpConfig::localhost(8080).bind_addr
        );
        assert!(parts.server.onebot_registry.is_empty().await);

        let response = parts
            .server
            .router
            .oneshot(
                Request::builder()
                    .uri(HEALTH_PATH)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    // The failing-logger path returns before the stage-timing install today, but take the gate
    // lock anyway: it is free and keeps the test safe under future reordering in bootstrap.
    // Same held-across-await stance as above, safe under the single-threaded flavor.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn bootstrap_stops_when_logging_initialization_fails() {
        let _timing_gate = crate::services::StageTimingPolicy::test_gate_guard();
        let logger = FakeLogger::failing();
        let bootstrap_dependencies =
            BridgeBootstrapDependencies::new(server_dependencies).with_logger(logger.clone());

        let result = bootstrap_bridge_server(loaded_config(), bootstrap_dependencies).await;

        assert!(matches!(result, Err(BridgeBootstrapError::Logging(_))));
        assert_eq!(logger.initialized_count(), 1);
    }

    #[test]
    fn default_bootstrap_dependencies_use_flexi_logger_initializer() {
        let dependencies = BridgeBootstrapDependencies::new(server_dependencies);
        let _: FlexiLoggerInitializer = dependencies.logger;
    }

    #[tokio::test]
    async fn telegram_effect_sinks_use_loaded_diagnostics_defaults() {
        let client = FakeTelegramSendClient::default();
        let sinks = telegram_effect_sinks_from_config(&loaded_config(), client.clone());

        sinks
            .diagnostic_sink
            .record_diagnostic(diagnostic_record())
            .await
            .unwrap();
        assert!(client.sent().is_empty());

        sinks.notify_sink.notify(&notify_command()).await.unwrap();

        let sent = client.sent();
        assert_eq!(sent.len(), 1);
        let TelegramSendRequest::Text {
            target,
            reply_to,
            text,
            entities,
        } = &sent[0]
        else {
            unreachable!();
        };
        assert_eq!(target.chat_id, -300);
        assert_eq!(target.topic_id, Some(5));
        assert_eq!(reply_to.as_ref().unwrap().msg_id, 7);
        assert_eq!(text, "remote message recalled");
        assert!(entities.is_empty());
    }

    /// AC6: with `telegram_notify` off there is no escalation sink at all, so operator alerts
    /// degrade to exactly the logging they did before this feature existed.
    #[tokio::test]
    async fn no_custom_emoji_alert_sink_is_built_when_telegram_notify_is_off() {
        let sinks =
            telegram_effect_sinks_from_config(&loaded_config(), FakeTelegramSendClient::default());

        assert!(
            sinks.custom_emoji_alert_sink.is_none(),
            "log-only is the default; nothing may be escalated without opting in",
        );
    }

    /// With `telegram_notify` on, the sink exists AND sends to the configured management target.
    ///
    /// Asserting only that it is `Some` would not catch a sink wired to the wrong chat, which is
    /// indistinguishable from a working one until an incident happens.
    #[tokio::test]
    async fn the_custom_emoji_alert_sink_sends_to_the_management_target_when_enabled() {
        let client = FakeTelegramSendClient::default();
        let sinks = telegram_effect_sinks_from_config(
            &loaded_config_with_telegram_diagnostics(),
            client.clone(),
        );

        let sink = sinks
            .custom_emoji_alert_sink
            .expect("telegram_notify = true must build an escalation sink");
        sink.deliver(
            "qq:user:10001",
            &crate::services::OperatorAlert {
                kind: crate::services::OperatorAlertKind::SetSealed { set_index: 7 },
                text: "custom emoji set 7 was SEALED".to_owned(),
            },
        )
        .await
        .unwrap();

        let sent = client.sent();
        assert_eq!(sent.len(), 1);
        let TelegramSendRequest::Text { target, text, .. } = &sent[0] else {
            unreachable!();
        };
        assert_eq!(
            target.chat_id, -100,
            "the MANAGEMENT chat, not the notify target"
        );
        assert_eq!(target.topic_id, Some(9));
        assert!(text.contains("qq:user:10001"), "{text}");
        assert!(text.contains("was SEALED"), "{text}");
    }

    #[tokio::test]
    async fn telegram_effect_sinks_send_diagnostics_to_management_when_enabled() {
        let client = FakeTelegramSendClient::default();
        let sinks = telegram_effect_sinks_from_config(
            &loaded_config_with_telegram_diagnostics(),
            client.clone(),
        );

        sinks
            .diagnostic_sink
            .record_diagnostic(diagnostic_record())
            .await
            .unwrap();

        let sent = client.sent();
        assert_eq!(sent.len(), 1);
        let TelegramSendRequest::Text {
            target,
            reply_to,
            text,
            entities,
        } = &sent[0]
        else {
            unreachable!();
        };
        assert_eq!(target.chat_id, -100);
        assert_eq!(target.topic_id, Some(9));
        assert!(reply_to.is_none());
        assert!(text.contains("TelePorter diagnostic"));
        assert!(text.contains("send failed"));
        assert!(entities.is_empty());
    }
}
