use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

use crate::adapters::telegram::{TelegramSendClient, TelegramSendRequest};
use crate::background::BackgroundTasks;
use crate::delivery::TelegramDeliveryError;
use crate::domain::{
    BridgeDirection, Endpoint, NotifyCommand, PipelineDiagnostic, PipelineDiagnosticKind,
    PipelineEffects, SourceMessageRef, TelegramDeliveryTarget, TelegramMessageRef,
    TelegramNotification,
};
use crate::services::{
    AvatarFetcher, AvatarRefreshOptions, CustomEmojiPublisher, CustomEmojiRefreshOptions,
    DEFAULT_ENDPOINT_AVATAR_REFRESH_LIMIT, EndpointProfileRefreshJob, OneBotProfileClient,
};
use crate::store::SqliteStore;

#[derive(Clone)]
pub struct PostPipelineEffectsHandler<N, D> {
    notifier: N,
    diagnostics: D,
}

impl<N, D> PostPipelineEffectsHandler<N, D>
where
    N: NotifyCommandSink,
    D: DiagnosticSink,
{
    pub fn new(notifier: N, diagnostics: D) -> Self {
        Self {
            notifier,
            diagnostics,
        }
    }

    pub async fn handle(&self, effects: &PipelineEffects) -> PostPipelineEffectsReport {
        let mut report = PostPipelineEffectsReport {
            ignored_store_commands: effects.store_commands.len(),
            ..PostPipelineEffectsReport::default()
        };

        for command in &effects.notify_commands {
            match self.notifier.notify(command).await {
                Ok(()) => report.notify_sent += 1,
                Err(error) => report.notify_failures.push(EffectFailure {
                    kind: EffectFailureKind::Notify,
                    message: error.message,
                }),
            }
        }

        if effects.notify_commands.is_empty()
            && let Some(command) = telegram_user_visible_failure_notification(effects)
        {
            match self.notifier.notify(&command).await {
                Ok(()) => report.notify_sent += 1,
                Err(error) => report.notify_failures.push(EffectFailure {
                    kind: EffectFailureKind::Notify,
                    message: error.message,
                }),
            }
        }

        for diagnostic in &effects.diagnostics {
            let record = PipelineDiagnosticRecord {
                direction: effects.direction,
                source: effects.source.clone(),
                diagnostic: diagnostic.clone(),
            };
            match self.diagnostics.record_diagnostic(record).await {
                Ok(()) => report.diagnostics_recorded += 1,
                Err(error) => report.diagnostic_failures.push(EffectFailure {
                    kind: EffectFailureKind::Diagnostic,
                    message: error.message,
                }),
            }
        }

        report
    }
}

impl<N, D> crate::pipelines::PipelineEffectsExecutor for PostPipelineEffectsHandler<N, D>
where
    N: NotifyCommandSink,
    D: DiagnosticSink,
{
    fn execute<'a>(
        &'a self,
        effects: &'a PipelineEffects,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            // Post-pipeline effects are fire-and-forget on the lane (no outbox): a notify/diagnostic
            // sink failure cannot roll back the already-bridged message, so we never return it
            // upstream. But it must not silently vanish either (quality-guidelines.md rule #6) — the
            // Telegram sinks return their send errors WITHOUT logging them, so the report is the only
            // place they surface. Log them here at warn so a failed management notification or
            // user-visible failure reply stays observable.
            let report = self.handle(effects).await;
            for failure in report
                .notify_failures
                .iter()
                .chain(report.diagnostic_failures.iter())
            {
                log::warn!(
                    "post-pipeline effect sink failure: kind={:?} message={}",
                    failure.kind,
                    failure.message
                );
            }
        })
    }
}

fn telegram_user_visible_failure_notification(effects: &PipelineEffects) -> Option<NotifyCommand> {
    if effects.direction != BridgeDirection::TelegramToRemote {
        return None;
    }

    let SourceMessageRef::Telegram { chat, msg_id } = &effects.source else {
        return None;
    };
    let diagnostic = effects
        .diagnostics
        .iter()
        .find(|diagnostic| telegram_user_visible_failure_kind(diagnostic.kind))?;

    let text = telegram_user_visible_failure_text(diagnostic);
    Some(NotifyCommand::Telegram(TelegramNotification {
        target: TelegramDeliveryTarget {
            chat_id: chat.chat_id,
            topic_id: None,
        },
        reply_to: Some(TelegramMessageRef {
            chat: chat.clone(),
            msg_id: *msg_id,
        }),
        text,
        entities: Vec::new(),
    }))
}

fn telegram_user_visible_failure_kind(kind: PipelineDiagnosticKind) -> bool {
    matches!(
        kind,
        PipelineDiagnosticKind::RouteMissing
            | PipelineDiagnosticKind::DeliveryFailed
            | PipelineDiagnosticKind::DeliveryUnknown
            | PipelineDiagnosticKind::MediaFailed
    )
}

fn telegram_user_visible_failure_text(diagnostic: &PipelineDiagnostic) -> String {
    match diagnostic.kind {
        PipelineDiagnosticKind::RouteMissing => {
            "TelePorter has no remote route for this Telegram chat/topic.\nUse /link or reply to a bridged message first.".to_owned()
        }
        PipelineDiagnosticKind::DeliveryUnknown => format!(
            "TelePorter could not confirm whether this message reached remote.\nReason: {}",
            diagnostic.message
        ),
        PipelineDiagnosticKind::DeliveryFailed => format!(
            "TelePorter failed to send this message to remote.\nReason: {}",
            diagnostic.message
        ),
        // A Telegram media/sticker could not be downloaded for relay (e.g. the download deadline was
        // hit). We deliberately do NOT relay a "[表情下载失败]" placeholder into the remote chat;
        // instead the source-message author is told here, on Telegram. Chinese, with a short reason,
        // and without echoing the raw diagnostic (it embeds the internal file-location id).
        PipelineDiagnosticKind::MediaFailed => {
            let reason = if diagnostic.message.contains("deadline") {
                "从 Telegram 下载超时"
            } else {
                "无法从 Telegram 下载"
            };
            format!("TelePorter 未能将这条媒体消息发送到对端:{reason},已跳过。")
        }
        _ => String::new(),
    }
}

pub trait NotifyCommandSink: Send + Sync {
    fn notify<'a>(
        &'a self,
        command: &'a NotifyCommand,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>>;
}

pub trait DiagnosticSink: Send + Sync {
    fn record_diagnostic<'a>(
        &'a self,
        record: PipelineDiagnosticRecord,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineDiagnosticRecord {
    pub direction: BridgeDirection,
    pub source: SourceMessageRef,
    pub diagnostic: PipelineDiagnostic,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PostPipelineEffectsReport {
    pub ignored_store_commands: usize,
    pub notify_sent: usize,
    pub diagnostics_recorded: usize,
    pub notify_failures: Vec<EffectFailure>,
    pub diagnostic_failures: Vec<EffectFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectFailure {
    pub kind: EffectFailureKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectFailureKind {
    Notify,
    Diagnostic,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectSinkError {
    pub message: String,
}

impl EffectSinkError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl From<TelegramDeliveryError> for EffectSinkError {
    fn from(error: TelegramDeliveryError) -> Self {
        Self {
            message: error.message,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiagnosticsConfig {
    pub log: bool,
    pub telegram_notify: bool,
}

impl Default for DiagnosticsConfig {
    fn default() -> Self {
        Self {
            log: true,
            telegram_notify: false,
        }
    }
}

#[derive(Clone)]
pub struct DiagnosticSinkPair<A, B> {
    first: A,
    second: B,
}

impl<A, B> DiagnosticSinkPair<A, B> {
    pub fn new(first: A, second: B) -> Self {
        Self { first, second }
    }
}

impl<A, B> DiagnosticSink for DiagnosticSinkPair<A, B>
where
    A: DiagnosticSink,
    B: DiagnosticSink,
{
    fn record_diagnostic<'a>(
        &'a self,
        record: PipelineDiagnosticRecord,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>> {
        Box::pin(async move {
            let first_result = self.first.record_diagnostic(record.clone()).await;
            let second_result = self.second.record_diagnostic(record).await;

            match (first_result, second_result) {
                (Ok(()), Ok(())) => Ok(()),
                (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
                (Err(first), Err(second)) => Err(EffectSinkError::new(format!(
                    "{}; {}",
                    first.message, second.message
                ))),
            }
        })
    }
}

#[derive(Clone)]
pub enum ConfiguredDiagnosticSink<C> {
    Ignore,
    Log(LogDiagnosticSink),
    Telegram(TelegramDiagnosticNotifySink<C>),
    LogAndTelegram(DiagnosticSinkPair<LogDiagnosticSink, TelegramDiagnosticNotifySink<C>>),
}

impl<C> ConfiguredDiagnosticSink<C> {
    pub fn from_config(
        config: DiagnosticsConfig,
        telegram_client: C,
        management_target: TelegramDeliveryTarget,
    ) -> Self {
        match (config.log, config.telegram_notify) {
            (false, false) => Self::Ignore,
            (true, false) => Self::Log(LogDiagnosticSink),
            (false, true) => Self::Telegram(TelegramDiagnosticNotifySink::new(
                telegram_client,
                management_target,
            )),
            (true, true) => Self::LogAndTelegram(DiagnosticSinkPair::new(
                LogDiagnosticSink,
                TelegramDiagnosticNotifySink::new(telegram_client, management_target),
            )),
        }
    }
}

impl<C> DiagnosticSink for ConfiguredDiagnosticSink<C>
where
    C: TelegramSendClient + Clone + Send + Sync,
{
    fn record_diagnostic<'a>(
        &'a self,
        record: PipelineDiagnosticRecord,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>> {
        match self {
            Self::Ignore => Box::pin(async { Ok(()) }),
            Self::Log(sink) => sink.record_diagnostic(record),
            Self::Telegram(sink) => sink.record_diagnostic(record),
            Self::LogAndTelegram(sink) => sink.record_diagnostic(record),
        }
    }
}

#[derive(Clone)]
pub struct TelegramNotifySink<C> {
    client: C,
}

impl<C> TelegramNotifySink<C> {
    pub fn new(client: C) -> Self {
        Self { client }
    }
}

impl<C> NotifyCommandSink for TelegramNotifySink<C>
where
    C: TelegramSendClient + Clone + Send + Sync,
{
    fn notify<'a>(
        &'a self,
        command: &'a NotifyCommand,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>> {
        Box::pin(async move {
            match command {
                NotifyCommand::Telegram(notification) => self
                    .client
                    .send_request(TelegramSendRequest::Text {
                        target: notification.target.clone(),
                        reply_to: notification.reply_to.clone(),
                        text: notification.text.clone(),
                        entities: notification.entities.clone(),
                    })
                    .await
                    .map(|_| ())
                    .map_err(EffectSinkError::from),
            }
        })
    }
}

/// How many UTF-16 units of a refresh SCOPE are echoed into the management chat.
///
/// The scope is `im_type:peer_type:remote_id` on the lazy path, and `remote_id` is a remote-supplied
/// string. Bounded for the same reason every other echo in the control surface is
/// (`MAX_ECHOED_SET_NAME_UTF16` and friends): nothing that crosses the bridge gets to size a message
/// we send. The alert TEXT itself needs no bound — every variant is built from fixed strings plus
/// integers.
const MAX_ECHOED_ALERT_SCOPE_UTF16: usize = 64;

/// Delivers custom-emoji operator alerts to the management chat.
///
/// Reuses [`TelegramNotifySink`] rather than talking to the client directly, so alerts share the one
/// audited Telegram send path. Deliberately NOT built on [`ConfiguredDiagnosticSink`]: that type's
/// `(log, telegram_notify)` matrix can resolve to `Ignore` or to Telegram-only, and an operator alert
/// must always be logged locally regardless of configuration. The log arm lives in
/// `services::dispatch_operator_alerts`, which runs before this sink is ever consulted; this type is
/// the ADDITIONAL hop, which is why it is only constructed when `telegram_notify` is on.
#[derive(Clone)]
pub struct TelegramCustomEmojiAlertSink<C> {
    notifier: TelegramNotifySink<C>,
    target: TelegramDeliveryTarget,
}

impl<C> TelegramCustomEmojiAlertSink<C> {
    pub fn new(client: C, target: TelegramDeliveryTarget) -> Self {
        Self {
            notifier: TelegramNotifySink::new(client),
            target,
        }
    }
}

impl<C> crate::services::CustomEmojiAlertSink for TelegramCustomEmojiAlertSink<C>
where
    C: TelegramSendClient + Clone + Send + Sync,
{
    fn deliver<'a>(
        &'a self,
        scope: &'a str,
        alert: &'a crate::services::OperatorAlert,
    ) -> Pin<Box<dyn Future<Output = Result<(), crate::services::CustomEmojiAlertError>> + Send + 'a>>
    {
        Box::pin(async move {
            let command = NotifyCommand::Telegram(TelegramNotification {
                target: self.target.clone(),
                reply_to: None,
                text: format!(
                    "⚠️ custom emoji [{}]\n{}",
                    crate::render::telegram::truncate_utf16(scope, MAX_ECHOED_ALERT_SCOPE_UTF16),
                    alert.text,
                ),
                entities: Vec::new(),
            });
            self.notifier
                .notify(&command)
                .await
                .map_err(|error| crate::services::CustomEmojiAlertError::new(error.message))
        })
    }
}

pub trait OneBotLifecycleSink: Send + Sync {
    fn endpoint_connected<'a>(
        &'a self,
        endpoint: &'a Endpoint,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>>;

    fn endpoint_disconnected<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        reason: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>>;

    /// Notify that a heartbeat observed a KNOWN account online-state TRANSITION for `endpoint`.
    /// `online` is the new state; `observed_at` is the heartbeat's wire `time` (Unix seconds), or
    /// `None` when it was absent/malformed. Unlike connect/disconnect — which track the WS transport
    /// to the bridge — this reflects the account's connectivity to the upstream platform (QQ/WeChat).
    ///
    /// DEFAULT NO-OP so existing implementors (and [`IgnoreOneBotLifecycleSink`]) compile unchanged
    /// (PRD R8); only the production [`OneBotLifecycleNotifySink`] acts on it. The async signature is
    /// deliberate — do NOT treat it as "known non-blocking": live sessions admit it to an off-task
    /// ordered coordinator, while legacy direct sessions spawn it onto tracked `BackgroundTasks`.
    /// §6.1 forbids awaiting a downstream network op on the demux/read task.
    fn endpoint_account_status<'a>(
        &'a self,
        _endpoint: &'a Endpoint,
        _online: bool,
        _observed_at: Option<i64>,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

/// Invoked once an endpoint has connected and been registered, with a client for that endpoint.
///
/// CONTRACT: `endpoint_ready` MUST return promptly — it is awaited at `transport.rs`'s
/// `with_hooks` AFTER the endpoint is registered (and therefore already routable by the
/// Telegram→OneBot send path) but BEFORE the demux loop / writer task that service its mailbox are
/// spawned. An implementation that awaits a network/DB round-trip inline would reopen the "online
/// but undrained" readiness window (§6.1) that the connect-notify path deliberately avoids by
/// spawning. Offload any long-running work to a tracked `BackgroundTasks` and return immediately —
/// see [`EndpointProfileRefreshConnectHook`], which spawns the profile refresh and returns at once.
pub trait OneBotConnectHook<C>: Send + Sync {
    fn endpoint_ready<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        client: C,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct IgnoreOneBotConnectHook;

impl<C> OneBotConnectHook<C> for IgnoreOneBotConnectHook {
    fn endpoint_ready<'a>(
        &'a self,
        _endpoint: &'a Endpoint,
        _client: C,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Clone)]
pub struct EndpointProfileRefreshConnectHook<F> {
    store: SqliteStore,
    avatar_fetcher: F,
    avatar_options: AvatarRefreshOptions,
    avatar_limit: u64,
    custom_emoji: Option<EndpointCustomEmojiRefreshHook>,
    /// Where this hook's custom-emoji operator alerts go IN ADDITION to the log; `None` keeps them
    /// log-only.
    custom_emoji_alert_sink: Option<Arc<dyn crate::services::CustomEmojiAlertSink>>,
    background: BackgroundTasks,
    /// Grace period before the spawned refresh actually starts, so a freshly connected endpoint lets
    /// its catch-up message backlog drain first. `Duration::ZERO` (the `new` default) starts
    /// immediately; production wires the configured value via [`Self::with_startup_delay`].
    startup_delay: Duration,
}

#[derive(Clone)]
struct EndpointCustomEmojiRefreshHook {
    publisher: Arc<dyn CustomEmojiPublisher>,
    options: CustomEmojiRefreshOptions,
}

impl<F> EndpointProfileRefreshConnectHook<F> {
    pub fn new(store: SqliteStore, avatar_fetcher: F) -> Self {
        Self {
            store,
            avatar_fetcher,
            avatar_options: AvatarRefreshOptions::default(),
            avatar_limit: DEFAULT_ENDPOINT_AVATAR_REFRESH_LIMIT,
            custom_emoji: None,
            custom_emoji_alert_sink: None,
            background: BackgroundTasks::new(),
            startup_delay: Duration::ZERO,
        }
    }

    /// Grace period before the spawned per-(re)connect refresh starts (default `Duration::ZERO`, i.e.
    /// immediate). Production sets this from `startup_refresh_delay_seconds` so the catch-up backlog
    /// drains before the bulk roster+avatar refresh competes for the SQLite writer and runtime.
    pub fn with_startup_delay(mut self, startup_delay: Duration) -> Self {
        self.startup_delay = startup_delay;
        self
    }

    /// Track the spawned endpoint refreshes in the runtime's supervision tree (§8): pass
    /// `RuntimeSupervisor::background_tasks()` so shutdown drains them. Defaults to a standalone
    /// handle (untracked by any supervisor) when not set.
    pub fn with_background_tasks(mut self, background: BackgroundTasks) -> Self {
        self.background = background;
        self
    }

    pub fn with_avatar_options(mut self, avatar_options: AvatarRefreshOptions) -> Self {
        self.avatar_options = avatar_options;
        self
    }

    pub fn with_avatar_limit(mut self, avatar_limit: u64) -> Self {
        self.avatar_limit = avatar_limit;
        self
    }

    /// Wire custom-emoji badging for this hook, together with where its operator alerts go.
    ///
    /// The alert sink rides along here rather than having its own builder method for the reason
    /// spelled out on `SpawnRemotePeerRefreshTrigger::with_custom_emoji_publisher`: three refresh
    /// consumers each hold their own clone, and handing one the publisher without its sink loses
    /// escalation for that path with no symptom at all. Pass `None` to keep alerts log-only.
    pub fn with_custom_emoji_publisher(
        mut self,
        publisher: Arc<dyn CustomEmojiPublisher>,
        options: CustomEmojiRefreshOptions,
        alert_sink: Option<Arc<dyn crate::services::CustomEmojiAlertSink>>,
    ) -> Self {
        self.custom_emoji = Some(EndpointCustomEmojiRefreshHook { publisher, options });
        self.custom_emoji_alert_sink = alert_sink;
        self
    }
}

impl<C, F> OneBotConnectHook<C> for EndpointProfileRefreshConnectHook<F>
where
    C: OneBotProfileClient + Send + Sync + 'static,
    F: AvatarFetcher + Clone + Send + Sync + 'static,
{
    fn endpoint_ready<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        client: C,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>> {
        Box::pin(async move {
            let endpoint = endpoint.clone();
            let store = self.store.clone();
            let avatar_fetcher = self.avatar_fetcher.clone();
            let avatar_options = self.avatar_options;
            let avatar_limit = self.avatar_limit;
            let custom_emoji = self.custom_emoji.clone();
            let alert_sink = self.custom_emoji_alert_sink.clone();
            let startup_delay = self.startup_delay;

            self.background.spawn(async move {
                // Defer the bulk refresh so the freshly connected endpoint's catch-up message backlog
                // drains on full resources first (it otherwise contends for the single SQLite writer
                // and runtime, inflating first-message latency). Shutdown can still abandon the task at
                // this await point. `Duration::ZERO` skips the wait entirely.
                if !startup_delay.is_zero() {
                    tokio::time::sleep(startup_delay).await;
                }
                let report = match custom_emoji {
                    Some(custom_emoji) => {
                        EndpointProfileRefreshJob::new(store, client, avatar_fetcher)
                            .with_avatar_refresh_options(avatar_options)
                            .with_avatar_limit(avatar_limit)
                            .with_custom_emoji_publisher(
                                custom_emoji.publisher,
                                custom_emoji.options,
                            )
                            .refresh_endpoint(&endpoint)
                            .await
                    }
                    None => {
                        EndpointProfileRefreshJob::new(store, client, avatar_fetcher)
                            .with_avatar_refresh_options(avatar_options)
                            .with_avatar_limit(avatar_limit)
                            .refresh_endpoint(&endpoint)
                            .await
                    }
                };

                match report {
                    Ok(report) => {
                        if report.is_complete_success() {
                            log::info!(
                                "refreshed OneBot endpoint profile cache for {}: friends={}, groups={}, group_members={}, avatars_changed={}, custom_emoji_refreshed={}",
                                endpoint,
                                report.profile.friends_seen,
                                report.profile.groups_seen,
                                report.profile.group_members_seen,
                                report.avatar.changed,
                                report
                                    .custom_emoji
                                    .as_ref()
                                    .map_or(0, |report| report.refreshed)
                            );
                        } else {
                            log::warn!(
                                "refreshed OneBot endpoint profile cache for {} with partial failures: profile_failures={}, avatar_failures={} [{}], custom_emoji_failures={} [{}]",
                                endpoint,
                                report.profile.failures.len(),
                                report.avatar.failures.len(),
                                report.avatar.failure_detail(),
                                report
                                    .custom_emoji
                                    .as_ref()
                                    .map_or(0, |report| report.failures.len()),
                                report
                                    .custom_emoji
                                    .as_ref()
                                    .map(crate::services::CustomEmojiRefreshReport::failure_detail)
                                    .unwrap_or_default()
                            );
                        }
                        if let Some(custom_emoji) = report.custom_emoji.as_ref() {
                            crate::services::dispatch_operator_alerts(
                                &endpoint.to_string(),
                                custom_emoji,
                                alert_sink.as_deref(),
                            )
                            .await;
                        }
                    }
                    Err(error) => {
                        log::warn!(
                            "failed to refresh OneBot endpoint profile cache for {}: {}",
                            endpoint,
                            error
                        );
                    }
                }
            });

            Ok(())
        })
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct IgnoreOneBotLifecycleSink;

impl OneBotLifecycleSink for IgnoreOneBotLifecycleSink {
    fn endpoint_connected<'a>(
        &'a self,
        _endpoint: &'a Endpoint,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }

    fn endpoint_disconnected<'a>(
        &'a self,
        _endpoint: &'a Endpoint,
        _reason: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Clone)]
pub struct OneBotLifecycleNotifySink<N> {
    notifier: N,
    target: TelegramDeliveryTarget,
}

impl<N> OneBotLifecycleNotifySink<N> {
    pub fn new(target: TelegramDeliveryTarget, notifier: N) -> Self {
        Self { notifier, target }
    }
}

impl<N> OneBotLifecycleSink for OneBotLifecycleNotifySink<N>
where
    N: NotifyCommandSink,
{
    fn endpoint_connected<'a>(
        &'a self,
        endpoint: &'a Endpoint,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>> {
        Box::pin(async move {
            self.notifier
                .notify(&NotifyCommand::Telegram(TelegramNotification {
                    target: self.target.clone(),
                    reply_to: None,
                    text: format!("TelePorter endpoint connected\nEndpoint: {endpoint}"),
                    entities: Vec::new(),
                }))
                .await
        })
    }

    fn endpoint_disconnected<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        reason: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>> {
        Box::pin(async move {
            self.notifier
                .notify(&NotifyCommand::Telegram(TelegramNotification {
                    target: self.target.clone(),
                    reply_to: None,
                    text: format!(
                        "TelePorter endpoint disconnected\nEndpoint: {endpoint}\nReason: {reason}"
                    ),
                    entities: Vec::new(),
                }))
                .await
        })
    }

    fn endpoint_account_status<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        online: bool,
        observed_at: Option<i64>,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>> {
        Box::pin(async move {
            self.notifier
                .notify(&NotifyCommand::Telegram(TelegramNotification {
                    target: self.target.clone(),
                    reply_to: None,
                    text: account_status_notification_text(endpoint, online, observed_at),
                    entities: Vec::new(),
                }))
                .await
        })
    }
}

/// Operator-facing copy for an account online-state transition (see
/// [`OneBotLifecycleSink::endpoint_account_status`]). A current-state alert: the new ONLINE/OFFLINE
/// state, the endpoint, and the heartbeat's observation time when known. `observed_at` is the wire
/// `time` in Unix seconds; the codebase carries no date-formatting dependency, so it is rendered as
/// the raw epoch (labelled) and the line is omitted entirely when the heartbeat gave no usable time.
fn account_status_notification_text(
    endpoint: &Endpoint,
    online: bool,
    observed_at: Option<i64>,
) -> String {
    let state = if online { "ONLINE" } else { "OFFLINE" };
    match observed_at {
        Some(observed_at) => format!(
            "TelePorter account status: {state}\nEndpoint: {endpoint}\nObserved at (unix): {observed_at}"
        ),
        None => format!("TelePorter account status: {state}\nEndpoint: {endpoint}"),
    }
}

/// Minimum interval between `PipelineFailed` management-chat notifications for the same source
/// chat. A resolve-stage outage (SQLite failure, missing archive-topic permission, ...) synthesizes
/// one `PipelineFailed` per inbound message, which would otherwise storm the management chat with
/// one notification per message; one notice per chat per window is enough to alert the operator.
/// `LogDiagnosticSink` is not throttled, so the log still records every occurrence.
const PIPELINE_FAILED_NOTIFY_COOLDOWN: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct TelegramDiagnosticNotifySink<C> {
    client: C,
    target: TelegramDeliveryTarget,
    /// Last `PipelineFailed` notification instant per (kind, source chat) — only that kind enters
    /// the map, so the key reduces to the source chat. In-process only (shared across clones via
    /// the `Arc`); a restart resets the throttle, which is fine for a spam guard.
    pipeline_failed_last_notify: Arc<Mutex<HashMap<String, Instant>>>,
}

impl<C> TelegramDiagnosticNotifySink<C> {
    pub fn new(client: C, target: TelegramDeliveryTarget) -> Self {
        Self {
            client,
            target,
            pipeline_failed_last_notify: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Whether a `PipelineFailed` notification for this source may be sent now; `true` stamps the
    /// cooldown window. Keyed by the source CHAT (msg id deliberately excluded) so a per-message
    /// failure storm in one chat collapses into one notification per
    /// [`PIPELINE_FAILED_NOTIFY_COOLDOWN`] window.
    fn pipeline_failed_notify_allowed(&self, source: &SourceMessageRef) -> bool {
        let key = match source {
            SourceMessageRef::Telegram { chat, .. } => format!("tg:{}", chat.chat_id),
            SourceMessageRef::Remote { chat, .. } => format!(
                "remote:{}:{}:{}",
                chat.endpoint,
                chat.peer_type.as_str(),
                chat.remote_id
            ),
        };
        let now = Instant::now();
        let mut last_notify = self.pipeline_failed_last_notify.lock().unwrap();
        match last_notify.get(&key) {
            Some(last) if now.duration_since(*last) < PIPELINE_FAILED_NOTIFY_COOLDOWN => false,
            _ => {
                last_notify.insert(key, now);
                true
            }
        }
    }
}

impl<C> DiagnosticSink for TelegramDiagnosticNotifySink<C>
where
    C: TelegramSendClient + Clone + Send + Sync,
{
    fn record_diagnostic<'a>(
        &'a self,
        record: PipelineDiagnosticRecord,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>> {
        Box::pin(async move {
            // Only push operator-actionable diagnostics to the management chat. Benign degradation
            // (RenderLoss) is still debug-logged by LogDiagnosticSink but must not spam the chat.
            if !record.diagnostic.kind.is_operator_actionable() {
                return Ok(());
            }
            // Rate-limit PipelineFailed per source chat: pipeline hard errors surface per message,
            // so an outage would otherwise notify once per inbound message (see
            // PIPELINE_FAILED_NOTIFY_COOLDOWN). Other actionable kinds stay unthrottled.
            if record.diagnostic.kind == PipelineDiagnosticKind::PipelineFailed
                && !self.pipeline_failed_notify_allowed(&record.source)
            {
                return Ok(());
            }
            self.client
                .send_request(TelegramSendRequest::Text {
                    target: self.target.clone(),
                    reply_to: None,
                    text: diagnostic_notification_text(&record),
                    entities: Vec::new(),
                })
                .await
                .map(|_| ())
                .map_err(EffectSinkError::from)
        })
    }
}

fn diagnostic_notification_text(record: &PipelineDiagnosticRecord) -> String {
    format!(
        "TelePorter diagnostic\nDirection: {:?}\nSource: {:?}\nKind: {:?}\nMessage: {}",
        record.direction, record.source, record.diagnostic.kind, record.diagnostic.message
    )
}

#[derive(Debug, Clone, Copy, Default)]
pub struct IgnoreNotifySink;

impl NotifyCommandSink for IgnoreNotifySink {
    fn notify<'a>(
        &'a self,
        _command: &'a NotifyCommand,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct IgnoreDiagnosticSink;

impl DiagnosticSink for IgnoreDiagnosticSink {
    fn record_diagnostic<'a>(
        &'a self,
        _record: PipelineDiagnosticRecord,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct LogDiagnosticSink;

impl DiagnosticSink for LogDiagnosticSink {
    fn record_diagnostic<'a>(
        &'a self,
        record: PipelineDiagnosticRecord,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>> {
        Box::pin(async move {
            // Benign degradation (RenderLoss — e.g. an oversized image sent as a document) is
            // informational, not a problem: log it at debug. Surface operator-actionable failures
            // at warn. The same predicate gates management-chat notification (see
            // TelegramDiagnosticNotifySink), so the two stay consistent.
            let level = if record.diagnostic.kind.is_operator_actionable() {
                log::Level::Warn
            } else {
                log::Level::Debug
            };
            log::log!(
                level,
                "pipeline diagnostic: direction={:?} source={:?} kind={:?} message={}",
                record.direction,
                record.source,
                record.diagnostic.kind,
                record.diagnostic.message
            );
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::{
        ConfiguredDiagnosticSink, DiagnosticSink, DiagnosticSinkPair, DiagnosticsConfig,
        EffectFailure, EffectFailureKind, EffectSinkError, LogDiagnosticSink, NotifyCommandSink,
        OneBotLifecycleNotifySink, OneBotLifecycleSink, PipelineDiagnosticRecord,
        PostPipelineEffectsHandler, TelegramDiagnosticNotifySink, TelegramNotifySink,
    };
    use crate::adapters::telegram::{TelegramSendClient, TelegramSendRequest};
    use crate::delivery::TelegramDeliveryError;
    use crate::domain::{
        BridgeDirection, CommonContext, MessageMappingDraft, MessageStatus, NotifyCommand,
        PipelineDiagnostic, PipelineDiagnosticKind, PipelineEffects, RemotePartId,
        SourceMessageRef, StoreCommand, TelegramChatRef, TelegramDeliveryTarget,
        TelegramEventNotification, TelegramMessageRef,
    };

    #[derive(Clone, Default)]
    struct FakeTelegramClient {
        sent: Arc<Mutex<Vec<TelegramSendRequest>>>,
        fail: bool,
    }

    impl FakeTelegramClient {
        fn failing() -> Self {
            Self {
                sent: Arc::new(Mutex::new(Vec::new())),
                fail: true,
            }
        }

        fn sent(&self) -> Vec<TelegramSendRequest> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl TelegramSendClient for FakeTelegramClient {
        fn send_request<'a>(
            &'a self,
            request: TelegramSendRequest,
        ) -> Pin<
            Box<dyn Future<Output = Result<TelegramMessageRef, TelegramDeliveryError>> + Send + 'a>,
        > {
            Box::pin(async move {
                if self.fail {
                    return Err(TelegramDeliveryError::failed("telegram notify failed"));
                }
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
                    msg_id: 999,
                })
            })
        }
    }

    #[derive(Clone, Default)]
    struct RecordingDiagnostics {
        records: Arc<Mutex<Vec<PipelineDiagnosticRecord>>>,
        fail: bool,
    }

    impl RecordingDiagnostics {
        fn failing() -> Self {
            Self {
                records: Arc::new(Mutex::new(Vec::new())),
                fail: true,
            }
        }

        fn records(&self) -> Vec<PipelineDiagnosticRecord> {
            self.records.lock().unwrap().clone()
        }
    }

    impl DiagnosticSink for RecordingDiagnostics {
        fn record_diagnostic<'a>(
            &'a self,
            record: PipelineDiagnosticRecord,
        ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>> {
            Box::pin(async move {
                if self.fail {
                    return Err(EffectSinkError::new("diagnostic sink failed"));
                }
                self.records.lock().unwrap().push(record);
                Ok(())
            })
        }
    }

    fn source() -> SourceMessageRef {
        SourceMessageRef::Telegram {
            chat: TelegramChatRef { chat_id: -100 },
            msg_id: 42,
        }
    }

    fn effects() -> PipelineEffects {
        let mut effects = PipelineEffects::new(CommonContext::new(
            BridgeDirection::TelegramToRemote,
            source(),
        ));
        effects
            .store_commands
            .push(StoreCommand::SaveMessageMapping(MessageMappingDraft {
                remote_chat_id: crate::domain::RemoteChatId(7),
                remote_sender_id: None,
                remote_msg_id: "r1".to_owned(),
                remote_part_id: RemotePartId::primary(),
                tg_chat_id: -100,
                tg_msg_id: 42,
                content: "hello".to_owned(),
                status: MessageStatus::Sent,
            }));
        effects
            .notify_commands
            .push(NotifyCommand::Telegram(TelegramEventNotification {
                target: TelegramDeliveryTarget {
                    chat_id: -100,
                    topic_id: Some(88),
                },
                reply_to: Some(TelegramMessageRef {
                    chat: TelegramChatRef { chat_id: -100 },
                    msg_id: 42,
                }),
                text: "recalled".to_owned(),
                entities: Vec::new(),
            }));
        effects.diagnostics.push(PipelineDiagnostic {
            kind: PipelineDiagnosticKind::DeliveryFailed,
            message: "send failed".to_owned(),
        });
        effects
    }

    #[tokio::test]
    async fn sends_telegram_event_notifications_and_records_diagnostics() {
        let client = FakeTelegramClient::default();
        let diagnostics = RecordingDiagnostics::default();
        let handler = PostPipelineEffectsHandler::new(
            TelegramNotifySink::new(client.clone()),
            diagnostics.clone(),
        );

        let report = handler.handle(&effects()).await;

        assert_eq!(report.ignored_store_commands, 1);
        assert_eq!(report.notify_sent, 1);
        assert_eq!(report.diagnostics_recorded, 1);
        assert!(report.notify_failures.is_empty());
        assert!(report.diagnostic_failures.is_empty());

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
        assert_eq!(target.topic_id, Some(88));
        assert_eq!(reply_to.as_ref().unwrap().msg_id, 42);
        assert_eq!(text, "recalled");
        assert!(entities.is_empty());

        let records = diagnostics.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].direction, BridgeDirection::TelegramToRemote);
        assert_eq!(records[0].source, source());
        assert_eq!(
            records[0].diagnostic.kind,
            PipelineDiagnosticKind::DeliveryFailed
        );
    }

    #[tokio::test]
    async fn telegram_diagnostic_sink_skips_benign_renderloss_but_sends_actionable() {
        let client = FakeTelegramClient::default();
        let sink = TelegramDiagnosticNotifySink::new(
            client.clone(),
            TelegramDeliveryTarget {
                chat_id: -100,
                topic_id: None,
            },
        );

        // Benign RenderLoss is debug-logged elsewhere but must NOT spam the management chat.
        sink.record_diagnostic(PipelineDiagnosticRecord {
            direction: BridgeDirection::RemoteToTelegram,
            source: source(),
            diagnostic: PipelineDiagnostic {
                kind: PipelineDiagnosticKind::RenderLoss,
                message: "forward rendered as fallback text".to_owned(),
            },
        })
        .await
        .unwrap();
        assert!(
            client.sent().is_empty(),
            "RenderLoss must not notify the management chat"
        );

        // An operator-actionable failure IS pushed.
        sink.record_diagnostic(PipelineDiagnosticRecord {
            direction: BridgeDirection::RemoteToTelegram,
            source: source(),
            diagnostic: PipelineDiagnostic {
                kind: PipelineDiagnosticKind::DeliveryFailed,
                message: "boom".to_owned(),
            },
        })
        .await
        .unwrap();
        assert_eq!(client.sent().len(), 1, "DeliveryFailed must notify");
    }

    #[tokio::test]
    async fn telegram_to_remote_failure_replies_to_source_message() {
        let client = FakeTelegramClient::default();
        let diagnostics = RecordingDiagnostics::default();
        let handler = PostPipelineEffectsHandler::new(
            TelegramNotifySink::new(client.clone()),
            diagnostics.clone(),
        );
        let mut effects = PipelineEffects::new(CommonContext::new(
            BridgeDirection::TelegramToRemote,
            source(),
        ));
        effects.diagnostics.push(PipelineDiagnostic {
            kind: PipelineDiagnosticKind::RouteMissing,
            message: "telegram message has no route".to_owned(),
        });

        let report = handler.handle(&effects).await;

        assert_eq!(report.notify_sent, 1);
        assert_eq!(report.diagnostics_recorded, 1);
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
        assert!(target.topic_id.is_none());
        assert_eq!(reply_to.as_ref().unwrap().msg_id, 42);
        assert!(text.contains("no remote route"));
        assert!(entities.is_empty());
        assert_eq!(diagnostics.records().len(), 1);
    }

    #[tokio::test]
    async fn telegram_to_remote_media_failure_replies_to_source_without_remote_placeholder() {
        // A tg->remote media download failure surfaces as a Telegram-side reply to the source
        // message — the "[xx下载失败]" placeholder is NOT relayed to remote (the pipeline short-
        // circuits before delivery, so no receipt/mapping reaches here; this asserts the notice).
        let client = FakeTelegramClient::default();
        let diagnostics = RecordingDiagnostics::default();
        let handler = PostPipelineEffectsHandler::new(
            TelegramNotifySink::new(client.clone()),
            diagnostics.clone(),
        );
        let mut effects = PipelineEffects::new(CommonContext::new(
            BridgeDirection::TelegramToRemote,
            source(),
        ));
        effects.diagnostics.push(PipelineDiagnostic {
            kind: PipelineDiagnosticKind::MediaFailed,
            message: "failed to download Telegram sticker \"...\": Telegram media download exceeded the 45s deadline".to_owned(),
        });

        let report = handler.handle(&effects).await;

        assert_eq!(report.notify_sent, 1, "MediaFailed must notify the source");
        let sent = client.sent();
        assert_eq!(sent.len(), 1);
        let TelegramSendRequest::Text {
            target,
            reply_to,
            text,
            ..
        } = &sent[0]
        else {
            unreachable!();
        };
        assert_eq!(target.chat_id, -100);
        assert_eq!(reply_to.as_ref().unwrap().msg_id, 42);
        // Chinese notice, classified as a timeout because the diagnostic mentions a "deadline".
        assert!(text.contains("未能将这条媒体消息发送到对端"));
        assert!(text.contains("下载超时"));
    }

    #[test]
    fn media_failure_text_distinguishes_timeout_from_other_download_error() {
        let timeout = super::telegram_user_visible_failure_text(&PipelineDiagnostic {
            kind: PipelineDiagnosticKind::MediaFailed,
            message: "… exceeded the 45s deadline".to_owned(),
        });
        assert!(timeout.contains("下载超时"));
        let other = super::telegram_user_visible_failure_text(&PipelineDiagnostic {
            kind: PipelineDiagnosticKind::MediaFailed,
            message: "failed to download Telegram media: connection reset".to_owned(),
        });
        assert!(other.contains("无法从 Telegram 下载"));
    }

    #[tokio::test]
    async fn non_failure_diagnostic_does_not_reply_to_telegram_source() {
        let client = FakeTelegramClient::default();
        let diagnostics = RecordingDiagnostics::default();
        let handler = PostPipelineEffectsHandler::new(
            TelegramNotifySink::new(client.clone()),
            diagnostics.clone(),
        );
        let mut effects = PipelineEffects::new(CommonContext::new(
            BridgeDirection::TelegramToRemote,
            source(),
        ));
        effects.diagnostics.push(PipelineDiagnostic {
            kind: PipelineDiagnosticKind::ReplyMappingMissing,
            message: "reply target missing".to_owned(),
        });

        let report = handler.handle(&effects).await;

        assert_eq!(report.notify_sent, 0);
        assert_eq!(report.diagnostics_recorded, 1);
        assert!(client.sent().is_empty());
        assert_eq!(diagnostics.records().len(), 1);
    }

    #[tokio::test]
    async fn reports_notify_and_diagnostic_sink_failures() {
        #[derive(Clone)]
        struct NoopNotify;

        impl NotifyCommandSink for NoopNotify {
            fn notify<'a>(
                &'a self,
                _command: &'a NotifyCommand,
            ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>>
            {
                Box::pin(async { Ok(()) })
            }
        }

        let handler = PostPipelineEffectsHandler::new(
            TelegramNotifySink::new(FakeTelegramClient::failing()),
            RecordingDiagnostics::failing(),
        );

        let report = handler.handle(&effects()).await;

        assert_eq!(
            report.notify_failures,
            vec![EffectFailure {
                kind: EffectFailureKind::Notify,
                message: "telegram notify failed".to_owned()
            }]
        );
        assert_eq!(
            report.diagnostic_failures,
            vec![EffectFailure {
                kind: EffectFailureKind::Diagnostic,
                message: "diagnostic sink failed".to_owned()
            }]
        );

        let noop_handler =
            PostPipelineEffectsHandler::new(NoopNotify, RecordingDiagnostics::default());
        let noop_report = noop_handler.handle(&effects()).await;
        assert_eq!(noop_report.notify_sent, 1);
        assert_eq!(noop_report.diagnostics_recorded, 1);
    }

    #[tokio::test]
    async fn log_diagnostic_sink_accepts_structured_records_without_logger_setup() {
        let record = diagnostic_record();

        LogDiagnosticSink
            .record_diagnostic(record)
            .await
            .expect("log sink should not fail when no logger is installed");
    }

    fn diagnostic_record() -> PipelineDiagnosticRecord {
        PipelineDiagnosticRecord {
            direction: BridgeDirection::RemoteToTelegram,
            source: SourceMessageRef::Remote {
                chat: crate::domain::RemoteChatKey::new(
                    crate::domain::Endpoint::new(crate::domain::ImType::Qq, "10001"),
                    crate::domain::PeerType::Group,
                    "42",
                ),
                msg_id: "900".to_owned(),
            },
            diagnostic: PipelineDiagnostic {
                kind: PipelineDiagnosticKind::DeliveryFailed,
                message: "endpoint disconnected".to_owned(),
            },
        }
    }

    #[tokio::test]
    async fn telegram_diagnostic_notify_sink_sends_management_message_without_payload_content() {
        let client = FakeTelegramClient::default();
        let sink = TelegramDiagnosticNotifySink::new(
            client.clone(),
            TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: Some(3),
            },
        );

        sink.record_diagnostic(diagnostic_record()).await.unwrap();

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
        assert_eq!(target.chat_id, -999);
        assert_eq!(target.topic_id, Some(3));
        assert!(reply_to.is_none());
        assert!(entities.is_empty());
        assert!(text.contains("TelePorter diagnostic"));
        assert!(text.contains("RemoteToTelegram"));
        assert!(text.contains("DeliveryFailed"));
        assert!(text.contains("endpoint disconnected"));
    }

    #[tokio::test(start_paused = true)]
    async fn telegram_diagnostic_sink_rate_limits_pipeline_failed_per_source_chat() {
        let client = FakeTelegramClient::default();
        let sink = TelegramDiagnosticNotifySink::new(
            client.clone(),
            TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: None,
            },
        );
        let pipeline_failed = |chat_id: i64, msg_id: i32| PipelineDiagnosticRecord {
            direction: BridgeDirection::RemoteToTelegram,
            source: SourceMessageRef::Telegram {
                chat: TelegramChatRef { chat_id },
                msg_id,
            },
            diagnostic: PipelineDiagnostic {
                kind: PipelineDiagnosticKind::PipelineFailed,
                message: "resolve error: store error: database is locked".to_owned(),
            },
        };

        // First PipelineFailed for a chat notifies and stamps the cooldown window.
        sink.record_diagnostic(pipeline_failed(-100, 1))
            .await
            .unwrap();
        assert_eq!(client.sent().len(), 1);

        // A storm in the same chat (different messages) within the window is collapsed.
        sink.record_diagnostic(pipeline_failed(-100, 2))
            .await
            .unwrap();
        sink.record_diagnostic(pipeline_failed(-100, 3))
            .await
            .unwrap();
        assert_eq!(
            client.sent().len(),
            1,
            "PipelineFailed must be rate-limited per source chat"
        );

        // Another chat's failure is not throttled by the first chat's window.
        sink.record_diagnostic(pipeline_failed(-200, 1))
            .await
            .unwrap();
        assert_eq!(client.sent().len(), 2);

        // Other actionable kinds stay unthrottled, even for the throttled chat.
        sink.record_diagnostic(PipelineDiagnosticRecord {
            direction: BridgeDirection::RemoteToTelegram,
            source: SourceMessageRef::Telegram {
                chat: TelegramChatRef { chat_id: -100 },
                msg_id: 4,
            },
            diagnostic: PipelineDiagnostic {
                kind: PipelineDiagnosticKind::DeliveryFailed,
                message: "boom".to_owned(),
            },
        })
        .await
        .unwrap();
        assert_eq!(client.sent().len(), 3);

        // Once the cooldown elapses, the next PipelineFailed notifies again.
        tokio::time::advance(super::PIPELINE_FAILED_NOTIFY_COOLDOWN + Duration::from_secs(1)).await;
        sink.record_diagnostic(pipeline_failed(-100, 5))
            .await
            .unwrap();
        assert_eq!(client.sent().len(), 4);
    }

    #[tokio::test]
    async fn diagnostic_sink_pair_records_to_both_sinks_and_reports_failures() {
        let first = RecordingDiagnostics::default();
        let second = RecordingDiagnostics::default();
        let sink = DiagnosticSinkPair::new(first.clone(), second.clone());

        sink.record_diagnostic(diagnostic_record()).await.unwrap();

        assert_eq!(first.records().len(), 1);
        assert_eq!(second.records().len(), 1);

        let sink = DiagnosticSinkPair::new(RecordingDiagnostics::failing(), second.clone());
        let error = sink
            .record_diagnostic(diagnostic_record())
            .await
            .unwrap_err();

        assert_eq!(error.message, "diagnostic sink failed");
        assert_eq!(second.records().len(), 2);

        let sink = DiagnosticSinkPair::new(
            RecordingDiagnostics::failing(),
            RecordingDiagnostics::failing(),
        );
        let error = sink
            .record_diagnostic(diagnostic_record())
            .await
            .unwrap_err();

        assert_eq!(
            error.message,
            "diagnostic sink failed; diagnostic sink failed"
        );
    }

    #[tokio::test]
    async fn configured_diagnostic_sink_respects_log_and_telegram_flags() {
        let target = TelegramDeliveryTarget {
            chat_id: -999,
            topic_id: None,
        };

        let client = FakeTelegramClient::default();
        let sink = ConfiguredDiagnosticSink::from_config(
            DiagnosticsConfig {
                log: false,
                telegram_notify: false,
            },
            client.clone(),
            target.clone(),
        );
        sink.record_diagnostic(diagnostic_record()).await.unwrap();
        assert!(client.sent().is_empty());

        let sink = ConfiguredDiagnosticSink::from_config(
            DiagnosticsConfig {
                log: false,
                telegram_notify: true,
            },
            client.clone(),
            target.clone(),
        );
        sink.record_diagnostic(diagnostic_record()).await.unwrap();
        assert_eq!(client.sent().len(), 1);

        let sink = ConfiguredDiagnosticSink::from_config(
            DiagnosticsConfig {
                log: true,
                telegram_notify: true,
            },
            client.clone(),
            target,
        );
        sink.record_diagnostic(diagnostic_record()).await.unwrap();
        assert_eq!(client.sent().len(), 2);
    }

    #[tokio::test]
    async fn onebot_lifecycle_notify_sink_sends_management_messages() {
        let client = FakeTelegramClient::default();
        let sink = OneBotLifecycleNotifySink::new(
            TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: Some(3),
            },
            TelegramNotifySink::new(client.clone()),
        );
        let endpoint = crate::domain::Endpoint::new(crate::domain::ImType::Qq, "10001");

        sink.endpoint_connected(&endpoint).await.unwrap();
        sink.endpoint_disconnected(&endpoint, "websocket stream ended")
            .await
            .unwrap();

        let sent = client.sent();
        assert_eq!(sent.len(), 2);
        let TelegramSendRequest::Text {
            target,
            reply_to,
            text,
            entities,
        } = &sent[0]
        else {
            unreachable!();
        };
        assert_eq!(target.chat_id, -999);
        assert_eq!(target.topic_id, Some(3));
        assert!(reply_to.is_none());
        assert!(entities.is_empty());
        assert!(text.contains("connected"));
        assert!(text.contains("qq:10001"));

        let TelegramSendRequest::Text { text, .. } = &sent[1] else {
            unreachable!();
        };
        assert!(text.contains("disconnected"));
        assert!(text.contains("websocket stream ended"));
    }

    #[tokio::test]
    async fn onebot_lifecycle_notify_sink_sends_account_status() {
        let client = FakeTelegramClient::default();
        let sink = OneBotLifecycleNotifySink::new(
            TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: Some(3),
            },
            TelegramNotifySink::new(client.clone()),
        );
        let endpoint = crate::domain::Endpoint::new(crate::domain::ImType::Qq, "10001");

        // An OFFLINE transition WITH an observation time renders a current-state alert to the
        // management target, carrying the endpoint and the (unix) observation time.
        sink.endpoint_account_status(&endpoint, false, Some(1710000000))
            .await
            .unwrap();
        // An ONLINE transition WITHOUT a usable time omits the observed-at line.
        sink.endpoint_account_status(&endpoint, true, None)
            .await
            .unwrap();

        let sent = client.sent();
        assert_eq!(sent.len(), 2);
        let TelegramSendRequest::Text {
            target,
            reply_to,
            text,
            entities,
        } = &sent[0]
        else {
            unreachable!();
        };
        assert_eq!(target.chat_id, -999);
        assert_eq!(target.topic_id, Some(3));
        assert!(reply_to.is_none());
        assert!(entities.is_empty());
        assert!(text.contains("OFFLINE"));
        assert!(text.contains("qq:10001"));
        assert!(text.contains("1710000000"));

        let TelegramSendRequest::Text { text, .. } = &sent[1] else {
            unreachable!();
        };
        assert!(text.contains("ONLINE"));
        assert!(text.contains("qq:10001"));
        assert!(
            !text.contains("Observed"),
            "a heartbeat with no usable time must omit the observed-at line, got: {text}"
        );
    }

    #[test]
    fn account_status_notification_text_reflects_state_and_time() {
        use super::account_status_notification_text;
        let endpoint = crate::domain::Endpoint::new(crate::domain::ImType::Qq, "10001");

        let offline = account_status_notification_text(&endpoint, false, Some(1710000000));
        assert!(offline.contains("OFFLINE"), "{offline}");
        assert!(offline.contains("qq:10001"), "{offline}");
        assert!(offline.contains("1710000000"), "{offline}");

        let online = account_status_notification_text(&endpoint, true, Some(1710000000));
        assert!(online.contains("ONLINE"), "{online}");

        let no_time = account_status_notification_text(&endpoint, false, None);
        assert!(no_time.contains("OFFLINE"), "{no_time}");
        assert!(
            !no_time.contains("Observed"),
            "no usable time -> no observed-at line, got: {no_time}"
        );
    }

    #[tokio::test]
    async fn ignore_lifecycle_sink_account_status_defaults_to_a_no_op() {
        // R8: an existing implementor that does NOT override the new method compiles unchanged and
        // gets the default no-op — no panic, no send.
        use super::IgnoreOneBotLifecycleSink;
        let endpoint = crate::domain::Endpoint::new(crate::domain::ImType::Qq, "10001");
        IgnoreOneBotLifecycleSink
            .endpoint_account_status(&endpoint, false, Some(1))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn connect_hook_runs_endpoint_refresh_inside_injected_background_tasks() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use super::{EndpointProfileRefreshConnectHook, OneBotConnectHook};
        use crate::background::BackgroundTasks;
        use crate::domain::{
            Endpoint, ImType, RemoteGroupMemberProfile, RemoteGroupProfile, RemoteUserProfile,
        };
        use crate::services::{
            AvatarFetchError, AvatarFetcher, OneBotProfileClient, OneBotProfileClientError,
        };
        use crate::store::SqliteStore;

        #[derive(Clone, Default)]
        struct CountingProfileClient {
            friend_list_calls: Arc<AtomicUsize>,
        }

        impl OneBotProfileClient for CountingProfileClient {
            fn get_login_info<'a>(
                &'a self,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<RemoteUserProfile, OneBotProfileClientError>>
                        + Send
                        + 'a,
                >,
            > {
                Box::pin(async { unimplemented!() })
            }

            fn get_friend_list<'a>(
                &'a self,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<Vec<RemoteUserProfile>, OneBotProfileClientError>>
                        + Send
                        + 'a,
                >,
            > {
                let calls = self.friend_list_calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(Vec::new())
                })
            }

            fn get_group_list<'a>(
                &'a self,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<Vec<RemoteGroupProfile>, OneBotProfileClientError>>
                        + Send
                        + 'a,
                >,
            > {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn get_group_member_list<'a>(
                &'a self,
                _group_id: &'a str,
            ) -> Pin<
                Box<
                    dyn Future<
                            Output = Result<
                                Vec<RemoteGroupMemberProfile>,
                                OneBotProfileClientError,
                            >,
                        > + Send
                        + 'a,
                >,
            > {
                Box::pin(async { Ok(Vec::new()) })
            }
        }

        #[derive(Clone, Default)]
        struct NoopAvatarFetcher;

        impl AvatarFetcher for NoopAvatarFetcher {
            fn fetch_avatar<'a>(
                &'a self,
                _url: &'a str,
            ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, AvatarFetchError>> + Send + 'a>>
            {
                Box::pin(async { Err(AvatarFetchError::new("no avatar in test")) })
            }
        }

        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let client = CountingProfileClient {
            friend_list_calls: calls.clone(),
        };
        let background = BackgroundTasks::new();
        let hook = EndpointProfileRefreshConnectHook::new(store, NoopAvatarFetcher)
            .with_background_tasks(background.clone());

        // The hook returns immediately (fire-and-forget); the refresh runs on the injected tracker.
        hook.endpoint_ready(&Endpoint::new(ImType::Qq, "10001"), client)
            .await
            .unwrap();

        // Drain (no cancel) awaits the tracked refresh — proving it ran inside the injected handle
        // and that shutdown would drain it (§8).
        background.drain().await;

        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the endpoint refresh must run on the injected BackgroundTasks",
        );
    }

    /// A remote-supplied scope cannot size the message we send to the management chat.
    ///
    /// The lazy path's scope is `im_type:peer_type:remote_id`, and `remote_id` comes off the wire
    /// with no length constraint anywhere between there and here. Unbounded, one hostile peer id
    /// pushes the alert past Telegram's 4096 UTF-16 cap and the send is REJECTED — the alert about a
    /// sealed set is exactly the message that must not be the one lost that way.
    ///
    /// Asserted as truncation rather than omission: the scope still has to identify the peer, so a
    /// "fix" that drops it entirely is not one either.
    #[tokio::test]
    async fn an_oversized_scope_is_truncated_before_it_reaches_the_management_chat() {
        use crate::render::telegram::utf16_len;
        use crate::services::{CustomEmojiAlertSink, OperatorAlert, OperatorAlertKind};

        let client = FakeTelegramClient::default();
        let sink = super::TelegramCustomEmojiAlertSink::new(
            client.clone(),
            TelegramDeliveryTarget {
                chat_id: -100,
                topic_id: Some(9),
            },
        );
        // Shaped like a real scope, with a remote id that a peer chose. Astral-plane characters so
        // a byte- or char-based cut would land off the UTF-16 budget the limit is denominated in.
        let scope = format!("qq:user:{}", "🙂".repeat(600));

        sink.deliver(
            &scope,
            &OperatorAlert {
                kind: OperatorAlertKind::SetSealed { set_index: 7 },
                text: "custom emoji set 7 was SEALED".to_owned(),
            },
        )
        .await
        .unwrap();

        let sent = client.sent();
        let TelegramSendRequest::Text { text, .. } = &sent[0] else {
            unreachable!();
        };
        assert!(
            utf16_len(text) <= super::MAX_ECHOED_ALERT_SCOPE_UTF16 + 128,
            "the echoed scope must be bounded, got {} UTF-16 units",
            utf16_len(text),
        );
        assert!(
            text.contains("qq:user:🙂"),
            "the surviving prefix must still identify the peer: {text}",
        );
        assert!(
            !text.contains(&scope),
            "the full remote-supplied scope must not be echoed",
        );
        assert!(
            text.contains("was SEALED"),
            "the alert itself must survive the truncation: {text}",
        );
    }

    /// The CONNECT HOOK escalates a set closure to the injected sink.
    ///
    /// The third of the three refresh consumers. Each holds its own clone of the sink, so each needs
    /// its own proof: an unwired one logs the alert and stops there, which looks identical to a
    /// healthy bridge from the outside.
    #[tokio::test]
    async fn the_connect_hook_escalates_a_set_closure_to_its_alert_sink() {
        use super::{BackgroundTasks, EndpointProfileRefreshConnectHook, OneBotConnectHook};
        use crate::domain::{
            Endpoint, ImType, RemoteGroupMemberProfile, RemoteGroupProfile, RemoteUserProfile,
        };
        use crate::services::{
            AvatarFetchError, AvatarFetcher, CustomEmojiPublisher, CustomEmojiRefreshOptions,
            OneBotProfileClient, OneBotProfileClientError,
        };
        use crate::store::SqliteStore;

        #[derive(Clone, Default)]
        struct SilentProfileClient;

        impl OneBotProfileClient for SilentProfileClient {
            fn get_login_info<'a>(
                &'a self,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<RemoteUserProfile, OneBotProfileClientError>>
                        + Send
                        + 'a,
                >,
            > {
                Box::pin(async { unimplemented!() })
            }

            fn get_friend_list<'a>(
                &'a self,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<Vec<RemoteUserProfile>, OneBotProfileClientError>>
                        + Send
                        + 'a,
                >,
            > {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn get_group_list<'a>(
                &'a self,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<Vec<RemoteGroupProfile>, OneBotProfileClientError>>
                        + Send
                        + 'a,
                >,
            > {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn get_group_member_list<'a>(
                &'a self,
                _group_id: &'a str,
            ) -> Pin<
                Box<
                    dyn Future<
                            Output = Result<
                                Vec<RemoteGroupMemberProfile>,
                                OneBotProfileClientError,
                            >,
                        > + Send
                        + 'a,
                >,
            > {
                Box::pin(async { Ok(Vec::new()) })
            }
        }

        #[derive(Clone, Default)]
        struct NoAvatarFetcher;

        impl AvatarFetcher for NoAvatarFetcher {
            fn fetch_avatar<'a>(
                &'a self,
                _url: &'a str,
            ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, AvatarFetchError>> + Send + 'a>>
            {
                Box::pin(async { Err(AvatarFetchError::new("no avatar in test")) })
            }
        }

        #[derive(Clone, Default)]
        struct DriftRefusingPublisher;

        impl CustomEmojiPublisher for DriftRefusingPublisher {
            fn publish_custom_emoji<'a>(
                &'a self,
                _request: crate::services::CustomEmojiPublishRequest,
            ) -> Pin<
                Box<
                    dyn Future<
                            Output = Result<
                                crate::services::CustomEmojiPublishReceipt,
                                crate::services::CustomEmojiPublishError,
                            >,
                        > + Send
                        + 'a,
                >,
            > {
                Box::pin(async {
                    Err(crate::services::CustomEmojiPublishError::layout_drift(
                        "remote layout contradicts the database",
                    ))
                })
            }
        }

        #[derive(Default)]
        struct RecordingAlertSink {
            delivered: Arc<Mutex<Vec<String>>>,
        }

        impl crate::services::CustomEmojiAlertSink for RecordingAlertSink {
            fn deliver<'a>(
                &'a self,
                _scope: &'a str,
                alert: &'a crate::services::OperatorAlert,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<(), crate::services::CustomEmojiAlertError>>
                        + Send
                        + 'a,
                >,
            > {
                Box::pin(async move {
                    self.delivered.lock().unwrap().push(alert.text.clone());
                    Ok(())
                })
            }
        }

        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        // An ALREADY-BADGED peer whose avatar has since changed. This path
        // (`refresh_im_type_candidates`) deliberately loads only badged peers and never allocates,
        // so an unbadged one would simply not be visited — the peer has to own a slot and the
        // stored hash has to differ, which puts it on the replace path and into the publisher.
        let peer_key =
            crate::domain::RemotePeerKey::new(ImType::Qq, crate::domain::PeerType::User, "10001");
        let peer_id = store
            .upsert_remote_peer(&peer_key, Some("Alice"), None, Some("hash-new"))
            .await
            .unwrap();
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&crate::store::CustomEmojiSlotAssignment {
                slot_number: 0,
                remote_peer_id: peer_id,
                set_id: set.id,
                set_slot_index: 0,
                avatar_hash: "hash-old".to_owned(),
                custom_emoji_id: "emoji-old".to_owned(),
            })
            .await
            .unwrap();

        let delivered = Arc::new(Mutex::new(Vec::new()));
        let sink: Arc<dyn crate::services::CustomEmojiAlertSink> = Arc::new(RecordingAlertSink {
            delivered: Arc::clone(&delivered),
        });
        let background = BackgroundTasks::new();
        let hook = EndpointProfileRefreshConnectHook::new(store, NoAvatarFetcher)
            .with_custom_emoji_publisher(
                Arc::new(DriftRefusingPublisher) as Arc<dyn CustomEmojiPublisher>,
                CustomEmojiRefreshOptions::new("teleporter_bot", 400).unwrap(),
                Some(sink),
            )
            .with_background_tasks(background.clone());

        hook.endpoint_ready(&Endpoint::new(ImType::Qq, "10001"), SilentProfileClient)
            .await
            .unwrap();
        background.drain().await;

        let delivered = delivered.lock().unwrap().clone();
        assert_eq!(
            delivered.len(),
            1,
            "the closure must reach the sink, not stop at the log: {delivered:?}",
        );
        assert!(delivered[0].contains("SEALED"), "{delivered:?}");
    }
}
