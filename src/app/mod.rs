//! Application orchestration layer: configuration loading, runtime assembly, startup
//! sequencing, and the bridge dispatch hub that connects adapters to pipelines.

pub mod bridge;
pub mod config;
pub mod config_services;
pub mod config_telegram;
pub mod control;
pub mod control_dispatcher;
pub mod control_runner;
pub mod control_service;
pub mod effects;
pub mod endpoint_lifecycle_coordinator;
pub mod http;
pub mod logging;
pub mod rule_policy;
pub mod runtime;
pub mod server;
pub mod startup;
pub mod supervisor;
#[cfg(test)]
pub(crate) mod test_support;
pub mod transport;

// --- bootstrap & assembly ---
pub use config::{
    BridgeConfigDocument, BridgeConfigDocumentError, BridgeRuntimeConfig, BridgeRuntimeConfigError,
    DEFAULT_TELEGRAM_SESSION_PATH, DEFAULT_TELEGRAM_UPDATE_QUEUE_LIMIT, EndpointRefreshConfig,
    LoadedBridgeConfig, TelegramClientConfig, ValidatedBridgeRuntimeConfig,
};
pub use config_services::TelemetryConfig;
pub use server::{
    BridgeOneBotClient, BridgeOneBotRegistry, BridgeServerApp, BridgeServerComponents,
    BridgeServerDependencies, BridgeServerParts,
};
pub use startup::{
    BridgeBootstrapDependencies, BridgeBootstrapError, BridgeBootstrapParts, BridgeEffectSinks,
    FlexiLoggerInitializer, LoggerInitializer, TelegramBridgeEffectSinks, bootstrap_bridge_server,
    telegram_effect_sinks_from_config,
};

// --- runtime ---
pub use bridge::{
    BridgeDispatchError, BridgeDispatchOutcome, BridgeIgnoredInput, BridgePipelineHub,
};
pub use runtime::{BridgeApp, BridgeAppComponents, BridgeAppError, BridgeAppOutcome};
pub use supervisor::RuntimeSupervisor;
pub use transport::{
    BridgeTransportApp, OneBotEndpointAcceptError, OneBotEndpointAcceptor, OneBotEndpointSession,
    OneBotIngressError, OneBotIngressOutcome, OneBotPayloadIngress, OneBotSocketError,
    OneBotSocketIgnored, OneBotSocketIngress, OneBotSocketMessage, OneBotSocketOutcome,
    TelegramTransportError, TelegramTransportOutcome, TelegramUpdateTransport, TransportFuture,
};

// --- HTTP ---
pub use http::{
    BridgeHttpConfig, DEFAULT_ONEBOT_CALL_TIMEOUT, HEALTH_PATH, OneBotHttpConfig, bind_bridge_http,
    bridge_http_router, bridge_http_router_with_hooks, health, serve_bridge_http,
};

// --- effects & diagnostics ---
pub use effects::{
    ConfiguredDiagnosticSink, DiagnosticSink, DiagnosticSinkPair, DiagnosticsConfig, EffectFailure,
    EffectFailureKind, EffectSinkError, EndpointProfileRefreshConnectHook, IgnoreDiagnosticSink,
    IgnoreNotifySink, IgnoreOneBotConnectHook, IgnoreOneBotLifecycleSink, LogDiagnosticSink,
    NotifyCommandSink, OneBotConnectHook, OneBotLifecycleNotifySink, OneBotLifecycleSink,
    PipelineDiagnosticRecord, PostPipelineEffectsHandler, PostPipelineEffectsReport,
    TelegramCustomEmojiAlertSink, TelegramDiagnosticNotifySink, TelegramNotifySink,
};

// --- Telegram control ---
pub use control::{
    PendingRenameCache, RenamePending, TelegramControlAction, TelegramControlButton,
    TelegramControlCallback, TelegramControlCallbackCache, TelegramControlIgnored,
    TelegramControlOutcome, TelegramControlParser, TelegramControlPlan, TelegramControlPlanner,
    TelegramControlRequest, TelegramControlResponse, TelegramControlResponseMode,
    TelegramControlServiceRequest, TelegramControlTarget,
};
pub use control_dispatcher::{
    TelegramControlDispatchError, TelegramControlDispatchOutcome, TelegramControlDispatcher,
};
pub use control_runner::{
    TelegramControlRunError, TelegramControlRunOutcome, TelegramControlRunner,
};
pub use control_service::{TelegramControlService, TelegramControlServiceError};

// --- logging ---
pub use logging::{LogRotation, LoggingConfig, LoggingFileConfig, LoggingInitError, init_logging};
