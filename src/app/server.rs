use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use tokio::net::TcpListener;

use crate::adapters::onebot::{
    OneBotEndpointClient, OneBotEndpointRegistry, OneBotMediaDownloader, OneBotMessageEnricher,
};
use crate::adapters::telegram::TelegramControlSendClient;
use crate::app::config::{EndpointRefreshConfig, ValidatedBridgeRuntimeConfig};
use crate::app::control::{PendingRenameCache, TelegramControlParser};
use crate::app::effects::{
    DiagnosticSink, EndpointProfileRefreshConnectHook, NotifyCommandSink, OneBotLifecycleNotifySink,
};
use crate::app::http::{BridgeHttpConfig, bridge_http_router_with_hooks, serve_bridge_http};
use crate::app::rule_policy::{
    SenderRuleSnapshot, StoreBackedSenderRulePolicy, load_sender_rule_set, sender_rule_snapshot,
};
use crate::app::runtime::{BridgeApp, BridgeAppComponents};
use crate::background::{BackgroundTasks, run_isolated_pass};
use crate::delivery::{DeliveryLaneManager, TelegramSender};
use crate::domain::TelegramDeliveryTarget;
use crate::pipelines::ArchiveTopicCreator;
use crate::services::{
    AvatarRefreshOptions, ChainedResolvedMessageEnricher, CustomEmojiPublisher, CustomEmojiPurger,
    CustomEmojiSetDeleter, CustomEmojiSetReader, CustomEmojiSetVerifier,
    EndpointProfileRefreshRunner, EndpointRefreshTarget, HttpAvatarFetcher,
    OneBotEndpointProfileRefreshRunner, OneBotProfileLookupEnricher, ResolvedMessageEnricher,
    ResolvedMessagePolicy, SpawnRemotePeerRefreshTrigger, StoreCustomEmojiPurger,
    StoreCustomEmojiSetVerifier, UnavailableCustomEmojiPurger, UnavailableCustomEmojiSetVerifier,
};
use crate::store::{SqliteStore, StoreError};
use tokio_util::sync::CancellationToken;

pub type BridgeOneBotClient = OneBotEndpointClient;
pub type BridgeOneBotRegistry = OneBotEndpointRegistry<BridgeOneBotClient>;
pub type BridgeServerApp<A, TG, TC> = BridgeApp<
    A,
    TG,
    BridgeOneBotRegistry,
    TC,
    SqliteStore,
    Arc<dyn ResolvedMessageEnricher>,
    Arc<dyn ResolvedMessageEnricher>,
>;

pub struct BridgeServerComponents<A, TG, TC, N, D> {
    pub store: SqliteStore,
    pub http: BridgeHttpConfig,
    pub endpoint_refresh: EndpointRefreshConfig,
    pub management_target: TelegramDeliveryTarget,
    pub remote_message_policy: Arc<dyn ResolvedMessagePolicy>,
    /// Live sender-rule snapshot the message hot path reads (via `remote_message_policy`) and the
    /// `/rule` control command rebuilds on each mutation. In `from_runtime_config` this is the very
    /// snapshot wrapped by the `remote_message_policy`; tests can pass an empty standalone one.
    pub sender_rule_snapshot: SenderRuleSnapshot,
    /// Pending-rename capture shared between the grammers ingress (which consumes it) and the `/rule`
    /// control service (which arms/cancels it). Must be the SAME cache the update mapper holds.
    pub pending_rename_cache: PendingRenameCache,
    pub archive_topic_creator: A,
    pub telegram_sender: TG,
    pub telegram_control_client: TC,
    pub notify_sink: N,
    pub diagnostic_sink: D,
    /// Cloned into each of the three refresh consumers (periodic runner, connect hook, lazy badge
    /// trigger). `None` keeps operator alerts log-only.
    pub custom_emoji_alert_sink: Option<Arc<dyn crate::services::CustomEmojiAlertSink>>,
    pub custom_emoji_publisher: Option<Arc<dyn CustomEmojiPublisher>>,
    /// Set deleter shared with the publisher (same gateway → same `publish_lock`); used to build the
    /// store-backed [`CustomEmojiPurger`] for the `/emoji` cleanup command. `None` when custom emoji
    /// is not configured (the control service then gets `UnavailableCustomEmojiPurger`).
    pub custom_emoji_deleter: Option<Arc<dyn CustomEmojiSetDeleter>>,
    /// Read-only sticker-set layout reader, shared with the publisher/deleter (same gateway); used
    /// to build the store-backed [`CustomEmojiSetVerifier`] for `/emoji verify`. `None` when custom
    /// emoji is not configured (the control service then gets `UnavailableCustomEmojiSetVerifier`).
    ///
    /// A separate seam from the deleter because it is the ONE read path out of the gateway; keeping
    /// it off the destroy-capable trait is what makes "verify cannot mutate" checkable by type.
    pub custom_emoji_set_reader: Option<Arc<dyn CustomEmojiSetReader>>,
    pub telegram_control_parser: TelegramControlParser,
    pub telegram_media_enricher: Arc<dyn ResolvedMessageEnricher>,
    /// Supervision-tree handle for the §8 background refresh jobs (endpoint connect-hook + remote
    /// peer enrich trigger), so shutdown drains them. Defaults to a standalone handle in tests.
    pub background_tasks: BackgroundTasks,
    /// Opt-in age-based retention for the `message_mapping` table; `None` (the default) skips
    /// spawning the periodic prune job entirely, preserving the INSERT-only behavior.
    pub message_mapping_retention_days: Option<u32>,
}

pub struct BridgeServerDependencies<A, TG, TC, N, D> {
    pub archive_topic_creator: A,
    pub telegram_sender: TG,
    pub telegram_control_client: TC,
    pub notify_sink: N,
    pub diagnostic_sink: D,
    /// Where custom-emoji operator alerts go IN ADDITION to the log; `None` keeps them log-only.
    /// Built in `telegram_effect_sinks_from_config`, the only place that sees both
    /// `diagnostics.telegram_notify` and the management target.
    pub custom_emoji_alert_sink: Option<Arc<dyn crate::services::CustomEmojiAlertSink>>,
    pub custom_emoji_publisher: Option<Arc<dyn CustomEmojiPublisher>>,
    /// Set deleter shared with the publisher; the store-backed purger is built from it inside
    /// `from_components` (where the store exists). See [`BridgeServerComponents::custom_emoji_deleter`].
    pub custom_emoji_deleter: Option<Arc<dyn CustomEmojiSetDeleter>>,
    /// Read-only sticker-set layout reader; the store-backed verifier behind `/emoji verify` is
    /// built from it inside `from_components`. See
    /// [`BridgeServerComponents::custom_emoji_set_reader`].
    pub custom_emoji_set_reader: Option<Arc<dyn CustomEmojiSetReader>>,
    pub telegram_control_parser: TelegramControlParser,
    pub telegram_media_enricher: Arc<dyn ResolvedMessageEnricher>,
    /// Supervision-tree handle for the §8 background refresh jobs; wire
    /// `RuntimeSupervisor::background_tasks()` here so shutdown drains them.
    pub background_tasks: BackgroundTasks,
    /// The pending-rename cache the update mapper also holds; threaded to the control service so the
    /// `/rule` rename arm/cancel and the ingress capture share one cache. See [`PendingRenameCache`].
    pub pending_rename_cache: PendingRenameCache,
}

pub struct BridgeServerParts<A, TG, TC> {
    /// The store this server was assembled around — the SAME handle every store-backed component
    /// inside it holds. Exposed so a caller (and the bootstrap test) can verify that, rather than
    /// take it on faith: a custom-emoji gateway wired to a different database would read its
    /// slot-claims port against a world the server never writes to.
    pub store: SqliteStore,
    pub http: BridgeHttpConfig,
    pub app: BridgeServerApp<A, TG, TC>,
    pub onebot_registry: BridgeOneBotRegistry,
    pub router: Router,
    /// The shared delivery-lane manager, exposed so the runtime can stop + drain the per-session
    /// lane workers on shutdown; see [`DeliveryLaneManager::drain`].
    pub lanes: DeliveryLaneManager,
    /// Cancel on shutdown so live OneBot WebSocket read loops break and close, letting axum's
    /// graceful shutdown finish instead of blocking until every client disconnects (§4.6).
    pub connection_shutdown: CancellationToken,
}

impl<A, TG, TC> BridgeServerParts<A, TG, TC>
where
    A: ArchiveTopicCreator + Clone + Send + Sync + 'static,
    TG: TelegramSender + Clone + Send + Sync + 'static,
    TC: TelegramControlSendClient + Clone + Send + Sync + 'static,
{
    /// Assemble the server around an ALREADY-OPENED, ALREADY-MIGRATED store.
    ///
    /// The store is passed in rather than opened here because the custom-emoji gateway needs a
    /// read-only slot-claims port at CONSTRUCTION time (its truncation guard reads the database
    /// inside the publish lock), and the gateway is built by the caller before this function runs.
    /// Opening a second connection here would give the two halves different handles to the same
    /// file; late-binding the port after the fact would leave a window in which it is unset.
    ///
    /// The caller therefore owns `connect` + `migrate`; this function must do NEITHER.
    pub async fn from_runtime_config<N, D>(
        store: SqliteStore,
        config: ValidatedBridgeRuntimeConfig,
        dependencies: BridgeServerDependencies<A, TG, TC, N, D>,
    ) -> Result<Self, StoreError>
    where
        N: NotifyCommandSink + Clone + Send + Sync + 'static,
        D: DiagnosticSink + Clone + Send + Sync + 'static,
    {
        // Build the runtime sender-rule snapshot from the DB (its only source — config rules were
        // removed), then back the message-hot-path policy with it AND hand the same handle to the
        // control service (via the components below) so `/rule` mutations rebuild it in place.
        let snapshot = sender_rule_snapshot(load_sender_rule_set(&store).await?);

        Ok(Self::from_components(BridgeServerComponents {
            store,
            http: config.http,
            endpoint_refresh: config.endpoint_refresh,
            management_target: config.management_target,
            remote_message_policy: Arc::new(StoreBackedSenderRulePolicy::new(snapshot.clone())),
            sender_rule_snapshot: snapshot,
            archive_topic_creator: dependencies.archive_topic_creator,
            telegram_sender: dependencies.telegram_sender,
            telegram_control_client: dependencies.telegram_control_client,
            notify_sink: dependencies.notify_sink,
            diagnostic_sink: dependencies.diagnostic_sink,
            custom_emoji_alert_sink: dependencies.custom_emoji_alert_sink,
            custom_emoji_publisher: dependencies.custom_emoji_publisher,
            custom_emoji_deleter: dependencies.custom_emoji_deleter,
            custom_emoji_set_reader: dependencies.custom_emoji_set_reader,
            telegram_control_parser: dependencies.telegram_control_parser,
            telegram_media_enricher: dependencies.telegram_media_enricher,
            background_tasks: dependencies.background_tasks,
            message_mapping_retention_days: config.message_mapping_retention_days,
            pending_rename_cache: dependencies.pending_rename_cache,
        }))
    }

    pub fn from_components<N, D>(components: BridgeServerComponents<A, TG, TC, N, D>) -> Self
    where
        N: NotifyCommandSink + Clone + Send + Sync + 'static,
        D: DiagnosticSink + Clone + Send + Sync + 'static,
    {
        let BridgeServerComponents {
            store,
            http,
            endpoint_refresh,
            management_target,
            remote_message_policy,
            sender_rule_snapshot,
            archive_topic_creator,
            telegram_sender,
            telegram_control_client,
            notify_sink,
            diagnostic_sink,
            custom_emoji_alert_sink,
            custom_emoji_publisher,
            custom_emoji_deleter,
            custom_emoji_set_reader,
            telegram_control_parser,
            telegram_media_enricher,
            background_tasks,
            message_mapping_retention_days,
            pending_rename_cache,
        } = components;
        // The store-backed purger drives the `/emoji` cleanup command: it enumerates the
        // `custom_emoji_set` ledger and asks the (publisher-shared) gateway to delete each set, then
        // clears the DB row. When custom emoji is not configured the control service gets the
        // unavailable purger, which self-reports "not configured".
        let custom_emoji_purger: Arc<dyn CustomEmojiPurger> = match custom_emoji_deleter {
            Some(deleter) => Arc::new(StoreCustomEmojiPurger::new(store.clone(), deleter)),
            None => Arc::new(UnavailableCustomEmojiPurger),
        };
        // The read-only counterpart driving `/emoji verify`: same store, and the gateway's one read
        // seam. It can neither write nor send a mutating RPC — that is the whole point of it being a
        // separate trait from the purger.
        let custom_emoji_verifier: Arc<dyn CustomEmojiSetVerifier> = match custom_emoji_set_reader {
            Some(reader) => Arc::new(StoreCustomEmojiSetVerifier::new(store.clone(), reader)),
            None => Arc::new(UnavailableCustomEmojiSetVerifier),
        };
        let onebot_registry =
            BridgeOneBotRegistry::with_outbound_wire_budget(http.onebot.outbound_wire_budget);
        let lifecycle =
            OneBotLifecycleNotifySink::new(management_target.clone(), notify_sink.clone());
        let avatar_options = AvatarRefreshOptions::new(
            endpoint_refresh.avatar_max_concurrent_downloads,
            endpoint_refresh.avatar_request_interval,
        )
        .expect("endpoint refresh config should be validated before server assembly");
        let avatar_fetcher = HttpAvatarFetcher::restricted(endpoint_refresh.ssrf_policy.clone())
            .with_max_bytes(endpoint_refresh.avatar_max_bytes);
        let mut endpoint_refresh_runner = OneBotEndpointProfileRefreshRunner::new(
            store.clone(),
            onebot_registry.clone(),
            avatar_fetcher.clone(),
        )
        .with_avatar_options(avatar_options)
        .with_avatar_limit(endpoint_refresh.avatar_limit);
        // All THREE refresh consumers must get the same escalation sink; wiring only some of them
        // would be silent. That is why none of them takes it as a standalone optional setter: the
        // two builders below receive it as a parameter of the call that wires custom emoji at all,
        // and the periodic job takes it as a required argument. Losing alerts for a path now
        // requires losing badging for that same path, which is not silent.
        let mut connect_hook =
            EndpointProfileRefreshConnectHook::new(store.clone(), avatar_fetcher.clone())
                .with_avatar_options(avatar_options)
                .with_avatar_limit(endpoint_refresh.avatar_limit)
                .with_startup_delay(endpoint_refresh.startup_refresh_delay)
                .with_background_tasks(background_tasks.clone());
        let mut peer_refresh_trigger =
            SpawnRemotePeerRefreshTrigger::new(store.clone(), avatar_fetcher)
                .with_avatar_refresh_options(avatar_options)
                .with_background_tasks(background_tasks.clone());
        let custom_emoji_config = endpoint_refresh.custom_emoji.clone();
        if let (Some(custom_emoji_config), Some(publisher)) =
            (custom_emoji_config.clone(), custom_emoji_publisher.clone())
        {
            let custom_emoji_options = custom_emoji_config.options.clone();
            endpoint_refresh_runner = endpoint_refresh_runner
                .with_custom_emoji_publisher(publisher.clone(), custom_emoji_options.clone());
            connect_hook = connect_hook.with_custom_emoji_publisher(
                publisher.clone(),
                custom_emoji_options.clone(),
                custom_emoji_alert_sink.clone(),
            );
            peer_refresh_trigger = peer_refresh_trigger.with_custom_emoji_publisher(
                publisher,
                custom_emoji_options,
                custom_emoji_alert_sink.clone(),
            );
        } else if custom_emoji_config.is_some() {
            log::warn!("custom emoji refresh is enabled but no custom emoji publisher is wired");
        }
        // Lazy per-sender badging (in the profile-lookup enricher) is worthwhile only when a custom
        // emoji publisher is actually wired — same condition as above. Otherwise it would trigger
        // pointless per-message peer refreshes (a real QQ cost: identity-addressed avatar URL → each
        // refresh re-downloads) for senders that can never be badged.
        let custom_emoji_badging_enabled =
            custom_emoji_config.is_some() && custom_emoji_publisher.is_some();
        // Share the runner between the BridgeApp (manual refresh) and the periodic full-refresh job.
        // The per-connect refresh (connect_hook) still primes names + avatars on every
        // (re)connection; this loop is the steady-state safety net that picks up renamed groups /
        // newly-set names and avatars (friends and groups alike) without waiting for a reconnect.
        let endpoint_refresh_runner: Arc<dyn EndpointProfileRefreshRunner> =
            Arc::new(endpoint_refresh_runner);
        if let Some(interval) = endpoint_refresh.refresh_interval {
            spawn_periodic_endpoint_refresh_job(
                &background_tasks,
                endpoint_refresh_runner.clone(),
                interval,
                custom_emoji_alert_sink.clone(),
            );
        }
        let remote_message_enricher: Arc<dyn ResolvedMessageEnricher> =
            Arc::new(ChainedResolvedMessageEnricher::new(
                OneBotProfileLookupEnricher::new(store.clone(), onebot_registry.clone())
                    .with_chat_lookup_throttle(endpoint_refresh.chat_lookup_throttle)
                    .with_refresh_trigger(peer_refresh_trigger)
                    .with_custom_emoji_badging(custom_emoji_badging_enabled),
                OneBotMessageEnricher::new(
                    onebot_registry.clone(),
                    OneBotMediaDownloader::new(
                        onebot_registry.clone(),
                        http.onebot.media_max_download_bytes,
                        http.onebot.ws_limits,
                        endpoint_refresh.ssrf_policy.clone(),
                        http.onebot.media_not_ready_max_wait,
                    ),
                ),
            ));
        // Opt-in retention for message_mapping (audit finding: the table is INSERT-only and
        // otherwise grows unboundedly). Spawned through BackgroundTasks so shutdown abandons the
        // loop at its next await point (§8 pattern) instead of waiting out the sleep; a lost
        // prune pass is harmless — the next pass (or restart) re-covers it.
        if let Some(retention_days) = message_mapping_retention_days {
            spawn_message_mapping_prune_job(&background_tasks, store.clone(), retention_days);
        }
        // Create the lane manager here (rather than letting `BridgeApp` make one internally) so it
        // can be exposed for shutdown draining.
        let lanes = DeliveryLaneManager::new();
        // Keep a handle for `Self::store` before the rest moves into the app; a clone shares the
        // pool, so this is the same database every component below reads and writes.
        let exposed_store = store.clone();
        let app = BridgeApp::from_components_with_lane_manager_and_media_enrichers(
            BridgeAppComponents {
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
                onebot_sender: onebot_registry.clone(),
                telegram_control_client,
                notify_sink,
                diagnostic_sink,
                telegram_control_parser,
            },
            lanes.clone(),
            remote_message_enricher,
            telegram_media_enricher,
        );
        let connection_shutdown = CancellationToken::new();
        let router = bridge_http_router_with_hooks(
            http.onebot_state_with_hooks(
                onebot_registry.clone(),
                app.clone(),
                lifecycle,
                connect_hook,
            )
            .with_shutdown_token(connection_shutdown.clone())
            // Wire the runtime's BackgroundTasks so each connection's teardown disconnect
            // notification is spawned off the demux task (§6.1) yet drained by shutdown.
            .with_background_tasks(background_tasks),
        );

        Self {
            store: exposed_store,
            http,
            app,
            onebot_registry,
            router,
            lanes,
            connection_shutdown,
        }
    }

    pub async fn bind_listener(&self) -> std::io::Result<TcpListener> {
        self.http.bind_listener().await
    }

    pub async fn serve_http<S>(&self, shutdown: S) -> std::io::Result<()>
    where
        S: Future<Output = ()> + Send + 'static,
    {
        let listener = self.bind_listener().await?;
        serve_bridge_http(listener, self.router.clone(), shutdown).await
    }
}

/// Cadence of the opt-in message-mapping retention prune. Frequent enough that each pass deletes
/// only a small slice past the cutoff (~6h of traffic), infrequent enough to stay noise-level.
const MESSAGE_MAPPING_PRUNE_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// Delay before the first prune pass, so startup work (migrations, Telegram catch-up replay) is
/// not competing with a potentially large first DELETE right at boot.
const MESSAGE_MAPPING_PRUNE_STARTUP_DELAY: Duration = Duration::from_secs(60);

const SECONDS_PER_DAY: i64 = 86_400;

fn spawn_message_mapping_prune_job(
    background_tasks: &BackgroundTasks,
    store: SqliteStore,
    retention_days: u32,
) {
    background_tasks.spawn(async move {
        tokio::time::sleep(MESSAGE_MAPPING_PRUNE_STARTUP_DELAY).await;
        loop {
            // Panic-isolated so one bad pass cannot silently kill retention forever (the table
            // would then grow unboundedly until a restart); see `run_isolated_pass`.
            run_isolated_pass(
                "message mapping retention prune",
                prune_expired_message_mappings(&store, retention_days),
            )
            .await;
            tokio::time::sleep(MESSAGE_MAPPING_PRUNE_INTERVAL).await;
        }
    });
}

/// Periodic full refresh of every connected endpoint's friends + groups (names + avatars + custom
/// emoji). Complements the per-connect refresh: a name set or avatar changed on the remote platform
/// while the bridge stays connected is otherwise not picked up until the next reconnect. Spawned on
/// `BackgroundTasks` so shutdown abandons the loop at its next await point (§8); a skipped pass is
/// harmless — the next pass re-covers it. Sleeps first because the connect hook already primed
/// everything at startup/connect.
fn spawn_periodic_endpoint_refresh_job(
    background_tasks: &BackgroundTasks,
    runner: Arc<dyn EndpointProfileRefreshRunner>,
    interval: Duration,
    alert_sink: Option<Arc<dyn crate::services::CustomEmojiAlertSink>>,
) {
    background_tasks.spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            // Panic-isolated so one bad pass cannot silently kill the steady-state safety net
            // forever (renames/avatar changes would then never sync again until a restart).
            run_isolated_pass(
                "periodic endpoint refresh",
                run_endpoint_refresh_pass(&runner, alert_sink.as_deref()),
            )
            .await;
        }
    });
}

/// One full refresh pass over every connected endpoint. Each endpoint's refresh is additionally
/// panic-isolated on its own, so an endpoint whose refresh panics deterministically (e.g. a
/// hostile avatar that trips an image-decoder assertion every pass) cannot starve the remaining
/// endpoints of the same pass.
async fn run_endpoint_refresh_pass(
    runner: &Arc<dyn EndpointProfileRefreshRunner>,
    alert_sink: Option<&dyn crate::services::CustomEmojiAlertSink>,
) {
    for target in runner.list_targets().await {
        run_isolated_pass(
            &format!("periodic endpoint refresh {}", target.endpoint),
            refresh_endpoint_and_log(runner, &target, alert_sink),
        )
        .await;
    }
}

async fn refresh_endpoint_and_log(
    runner: &Arc<dyn EndpointProfileRefreshRunner>,
    target: &EndpointRefreshTarget,
    alert_sink: Option<&dyn crate::services::CustomEmojiAlertSink>,
) {
    match runner.refresh_endpoint(target.endpoint.clone()).await {
        Ok(report) => {
            if report.is_complete_success() {
                log::info!(
                    "periodic endpoint refresh {}: friends={}, groups={}, avatars_changed={}, custom_emoji_refreshed={}",
                    target.endpoint,
                    report.profile.friends_seen,
                    report.profile.groups_seen,
                    report.avatar.changed,
                    report
                        .custom_emoji
                        .as_ref()
                        .map_or(0, |report| report.refreshed),
                );
            } else {
                // A pass that ran but had partial failures was previously logged as a plain
                // success (info) with no custom-emoji info at all — surface the actual reasons.
                log::warn!(
                    "periodic endpoint refresh {} with partial failures: avatars_changed={}, avatar_failures={} [{}], custom_emoji_refreshed={}, custom_emoji_failures={} [{}]",
                    target.endpoint,
                    report.avatar.changed,
                    report.avatar.failures.len(),
                    report.avatar.failure_detail(),
                    report
                        .custom_emoji
                        .as_ref()
                        .map_or(0, |report| report.refreshed),
                    report
                        .custom_emoji
                        .as_ref()
                        .map_or(0, |report| report.failures.len()),
                    report
                        .custom_emoji
                        .as_ref()
                        .map(crate::services::CustomEmojiRefreshReport::failure_detail)
                        .unwrap_or_default(),
                );
            }
            // OUTSIDE the success/partial split on purpose. Alerts used to hang off the partial
            // branch, which only worked because every condition that raises one happens to also
            // record a failure. That coupling is exactly the kind of unstated invariant this
            // campaign exists to remove: a report is free to carry an operator alert without a
            // failure, and if one ever does, it must not be swallowed for looking successful.
            if let Some(custom_emoji) = report.custom_emoji.as_ref() {
                crate::services::dispatch_operator_alerts(
                    &target.endpoint.to_string(),
                    custom_emoji,
                    alert_sink,
                )
                .await;
            }
        }
        Err(error) => log::warn!(
            "periodic endpoint refresh {} failed: {error}",
            target.endpoint,
        ),
    }
}

async fn prune_expired_message_mappings(store: &SqliteStore, retention_days: u32) {
    let cutoff = crate::store::sqlite::now_unix_seconds()
        .saturating_sub(i64::from(retention_days) * SECONDS_PER_DAY);
    match store.prune_message_mappings_older_than(cutoff).await {
        Ok(0) => {}
        Ok(deleted) => log::info!(
            "message mapping retention: pruned {deleted} mappings older than {retention_days} days"
        ),
        // A failed pass is logged, not fatal: the next pass retries with a fresh cutoff.
        Err(error) => log::warn!("message mapping retention prune failed: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use super::{BridgeServerComponents, BridgeServerDependencies, BridgeServerParts};
    use crate::adapters::telegram::{
        TelegramControlDeliveryError, TelegramControlSendClient, TelegramControlSendRequest,
    };
    use crate::app::control::TelegramControlParser;
    use crate::app::effects::{IgnoreDiagnosticSink, IgnoreNotifySink};
    use crate::app::http::{BridgeHttpConfig, HEALTH_PATH};
    use crate::app::{BridgeRuntimeConfig, EndpointRefreshConfig, ValidatedBridgeRuntimeConfig};
    use crate::domain::{Endpoint, ImType, TelegramDeliveryTarget};
    use crate::services::{
        EndpointProfileRefreshReport, EndpointProfileRefreshRunner, EndpointRefreshRunError,
        EndpointRefreshTarget, NoopResolvedMessageEnricher, NoopResolvedMessagePolicy,
    };
    use crate::store::{SqliteStore, SqliteStoreConfig};

    use crate::app::test_support::{FakeArchiveTopicCreator, FakeTelegramSender};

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

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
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

    fn components(
        store: SqliteStore,
    ) -> BridgeServerComponents<
        FakeArchiveTopicCreator,
        FakeTelegramSender,
        FakeControlClient,
        IgnoreNotifySink,
        IgnoreDiagnosticSink,
    > {
        BridgeServerComponents {
            store,
            http: BridgeHttpConfig::localhost(0),
            endpoint_refresh: EndpointRefreshConfig::default(),
            management_target: TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: None,
            },
            remote_message_policy: Arc::new(NoopResolvedMessagePolicy),
            sender_rule_snapshot: crate::app::rule_policy::empty_sender_rule_snapshot(),
            pending_rename_cache: crate::app::control::PendingRenameCache::default(),
            archive_topic_creator: FakeArchiveTopicCreator,
            telegram_sender: FakeTelegramSender::default(),
            telegram_control_client: FakeControlClient,
            notify_sink: IgnoreNotifySink,
            diagnostic_sink: IgnoreDiagnosticSink,
            custom_emoji_alert_sink: None,
            custom_emoji_publisher: None,
            custom_emoji_deleter: None,
            custom_emoji_set_reader: None,
            telegram_control_parser: TelegramControlParser::default(),
            telegram_media_enricher: Arc::new(NoopResolvedMessageEnricher),
            background_tasks: crate::background::BackgroundTasks::new(),
            message_mapping_retention_days: None,
        }
    }

    fn dependencies() -> BridgeServerDependencies<
        FakeArchiveTopicCreator,
        FakeTelegramSender,
        FakeControlClient,
        IgnoreNotifySink,
        IgnoreDiagnosticSink,
    > {
        BridgeServerDependencies {
            archive_topic_creator: FakeArchiveTopicCreator,
            telegram_sender: FakeTelegramSender::default(),
            telegram_control_client: FakeControlClient,
            notify_sink: IgnoreNotifySink,
            diagnostic_sink: IgnoreDiagnosticSink,
            custom_emoji_alert_sink: None,
            custom_emoji_publisher: None,
            custom_emoji_deleter: None,
            custom_emoji_set_reader: None,
            telegram_control_parser: TelegramControlParser::default(),
            telegram_media_enricher: Arc::new(NoopResolvedMessageEnricher),
            background_tasks: crate::background::BackgroundTasks::new(),
            pending_rename_cache: crate::app::control::PendingRenameCache::default(),
        }
    }

    fn validated_config() -> ValidatedBridgeRuntimeConfig {
        BridgeRuntimeConfig::new(
            SqliteStoreConfig::in_memory(),
            BridgeHttpConfig::localhost(8080),
        )
        .with_endpoint_refresh(EndpointRefreshConfig::default())
        .with_management_target(TelegramDeliveryTarget {
            chat_id: -999,
            topic_id: None,
        })
        .validate()
        .unwrap()
    }

    #[tokio::test]
    async fn server_parts_build_router_and_shared_onebot_registry() {
        let parts = BridgeServerParts::from_components(components(migrated_store().await));

        assert_eq!(
            parts.http.bind_addr,
            BridgeHttpConfig::localhost(0).bind_addr
        );
        assert!(parts.onebot_registry.is_empty().await);

        let response = parts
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

    /// A refresh runner whose FIRST `list_targets` call panics inside the pass; later calls
    /// return no targets. Counting the calls proves the loop outlives a panicking pass.
    struct PanicOnFirstListRunner {
        list_calls: Arc<AtomicUsize>,
    }

    impl EndpointProfileRefreshRunner for PanicOnFirstListRunner {
        fn list_targets<'a>(
            &'a self,
        ) -> Pin<Box<dyn Future<Output = Vec<EndpointRefreshTarget>> + Send + 'a>> {
            let call = self.list_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if call == 0 {
                    panic!("refresh pass blew up");
                }
                Vec::new()
            })
        }

        fn refresh_endpoint<'a>(
            &'a self,
            _endpoint: Endpoint,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<EndpointProfileRefreshReport, EndpointRefreshRunError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Err(EndpointRefreshRunError::new("unused")) })
        }
    }

    /// The PERIODIC pass escalates a set closure through the whole spawn chain.
    ///
    /// Covers `spawn_periodic_endpoint_refresh_job` -> `run_endpoint_refresh_pass` ->
    /// `refresh_endpoint_and_log`, because the sink is threaded by hand through all three and an
    /// argument dropped anywhere along the way would still compile.
    #[tokio::test]
    async fn the_periodic_pass_escalates_a_set_closure_to_its_alert_sink() {
        struct SealingRunner;

        impl EndpointProfileRefreshRunner for SealingRunner {
            fn list_targets<'a>(
                &'a self,
            ) -> Pin<
                Box<dyn Future<Output = Vec<crate::services::EndpointRefreshTarget>> + Send + 'a>,
            > {
                Box::pin(async {
                    vec![crate::services::EndpointRefreshTarget::endpoint_only(
                        Endpoint::new(ImType::Qq, "10001"),
                    )]
                })
            }

            fn refresh_endpoint<'a>(
                &'a self,
                _endpoint: Endpoint,
            ) -> Pin<
                Box<
                    dyn Future<
                            Output = Result<
                                crate::services::EndpointProfileRefreshReport,
                                crate::services::EndpointRefreshRunError,
                            >,
                        > + Send
                        + 'a,
                >,
            > {
                Box::pin(async {
                    Ok(crate::services::EndpointProfileRefreshReport {
                        profile: Default::default(),
                        avatar: Default::default(),
                        custom_emoji: Some(crate::services::CustomEmojiRefreshReport {
                            newly_sealed_set_indexes: vec![7],
                            ..Default::default()
                        }),
                    })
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

        let delivered = Arc::new(Mutex::new(Vec::new()));
        let sink: Arc<dyn crate::services::CustomEmojiAlertSink> = Arc::new(RecordingAlertSink {
            delivered: Arc::clone(&delivered),
        });
        let background_tasks = crate::background::BackgroundTasks::new();

        super::spawn_periodic_endpoint_refresh_job(
            &background_tasks,
            Arc::new(SealingRunner),
            std::time::Duration::from_millis(5),
            Some(sink),
        );

        assert!(
            wait_until(std::time::Duration::from_secs(30), || !delivered
                .lock()
                .unwrap()
                .is_empty())
            .await,
            "the periodic pass must escalate the closure, not stop at the log",
        );
        assert!(
            delivered.lock().unwrap()[0].contains("SEALED"),
            "{:?}",
            delivered.lock().unwrap(),
        );
    }

    #[tokio::test]
    async fn periodic_endpoint_refresh_survives_a_panicking_pass() {
        let list_calls = Arc::new(AtomicUsize::new(0));
        let runner: Arc<dyn EndpointProfileRefreshRunner> = Arc::new(PanicOnFirstListRunner {
            list_calls: list_calls.clone(),
        });
        let background_tasks = crate::background::BackgroundTasks::new();

        super::spawn_periodic_endpoint_refresh_job(
            &background_tasks,
            runner,
            std::time::Duration::from_millis(5),
            None,
        );

        assert!(
            wait_until(std::time::Duration::from_secs(30), || list_calls
                .load(Ordering::SeqCst)
                >= 2)
            .await,
            "the refresh loop must keep running passes after one pass panicked",
        );
    }

    /// A runner with two endpoints whose first endpoint's refresh ALWAYS panics; the second
    /// records that it was reached. Since the first endpoint precedes the second in every pass,
    /// the second being refreshed at all proves per-endpoint panic isolation within a pass.
    struct PanicOnFirstEndpointRunner {
        refreshed: Arc<Mutex<Vec<Endpoint>>>,
    }

    impl PanicOnFirstEndpointRunner {
        fn panicking_endpoint() -> Endpoint {
            Endpoint::new(ImType::Qq, "1")
        }

        fn surviving_endpoint() -> Endpoint {
            Endpoint::new(ImType::Qq, "2")
        }
    }

    impl EndpointProfileRefreshRunner for PanicOnFirstEndpointRunner {
        fn list_targets<'a>(
            &'a self,
        ) -> Pin<Box<dyn Future<Output = Vec<EndpointRefreshTarget>> + Send + 'a>> {
            Box::pin(async {
                vec![
                    EndpointRefreshTarget::endpoint_only(Self::panicking_endpoint()),
                    EndpointRefreshTarget::endpoint_only(Self::surviving_endpoint()),
                ]
            })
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
                if endpoint == Self::panicking_endpoint() {
                    panic!("endpoint refresh blew up");
                }
                self.refreshed.lock().unwrap().push(endpoint);
                Err(EndpointRefreshRunError::new("recorded"))
            })
        }
    }

    #[tokio::test]
    async fn periodic_endpoint_refresh_isolates_a_panicking_endpoint() {
        let refreshed = Arc::new(Mutex::new(Vec::new()));
        let runner: Arc<dyn EndpointProfileRefreshRunner> = Arc::new(PanicOnFirstEndpointRunner {
            refreshed: refreshed.clone(),
        });
        let background_tasks = crate::background::BackgroundTasks::new();

        super::spawn_periodic_endpoint_refresh_job(
            &background_tasks,
            runner,
            std::time::Duration::from_millis(5),
            None,
        );

        assert!(
            wait_until(std::time::Duration::from_secs(30), || refreshed
                .lock()
                .unwrap()
                .contains(&PanicOnFirstEndpointRunner::surviving_endpoint()))
            .await,
            "an endpoint after a deterministically panicking one must still be refreshed",
        );
    }

    #[tokio::test]
    async fn prune_job_pass_deletes_only_mappings_past_the_retention_cutoff() {
        use crate::domain::{
            Endpoint, ImType, MessageMappingDraft, MessageStatus, PeerType, RemoteChatKey,
            RemotePartId,
        };

        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(
                &RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "42"),
                Some("group name"),
            )
            .await
            .unwrap();
        for (remote_msg_id, tg_msg_id) in [("stale", 900), ("fresh", 901)] {
            store
                .save_message_mapping(&MessageMappingDraft {
                    remote_chat_id,
                    remote_sender_id: None,
                    remote_msg_id: remote_msg_id.to_owned(),
                    remote_part_id: RemotePartId::primary(),
                    tg_chat_id: -100,
                    tg_msg_id,
                    content: "preview".to_owned(),
                    status: MessageStatus::Sent,
                })
                .await
                .unwrap();
        }
        // Backdate one row far beyond any retention window (created_at = 0, i.e. 1970); the
        // other keeps its "now" stamp and must survive a 30-day retention pass.
        sqlx::query("UPDATE message_mapping SET created_at = 0 WHERE remote_msg_id = 'stale'")
            .execute(store.pool())
            .await
            .unwrap();

        super::prune_expired_message_mappings(&store, 30).await;

        assert!(
            store
                .message_mapping_by_telegram(-100, 900)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .message_mapping_by_telegram(-100, 901)
                .await
                .unwrap()
                .is_some()
        );
    }

    /// `from_runtime_config` assembles around a store the CALLER opened and migrated.
    ///
    /// Store ownership moved out of this function so the custom-emoji gateway can be handed a
    /// slot-claims port over the same store at construction time; opening a second connection here
    /// would give the two halves different handles to the same database. Opening + migrating is
    /// covered where it now happens: `bootstrap_bridge_server` (see `app::startup` tests) and
    /// `main`.
    #[tokio::test]
    async fn server_parts_build_from_runtime_config_over_a_caller_supplied_store() {
        let config = validated_config();
        let store = SqliteStore::connect_with_config(config.store.clone())
            .await
            .unwrap();
        store.migrate().await.unwrap();

        let parts = BridgeServerParts::from_runtime_config(store, config, dependencies())
            .await
            .unwrap();

        assert_eq!(
            parts.http.bind_addr,
            BridgeHttpConfig::localhost(8080).bind_addr
        );
        assert!(parts.onebot_registry.is_empty().await);

        let response = parts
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
}
