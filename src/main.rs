use std::env;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use grammers_client::{Client, InvocationError};
use grammers_session::storages::SqliteSession;
use teleporter::adapters::telegram::{
    GrammersCustomEmojiGateway, GrammersCustomEmojiGatewayConfigError, GrammersTelegramClientError,
    GrammersTelegramRuntimeParts, GrammersTelegramSendClient, GrammersTelegramUpdateMapper,
    GrammersTelegramUpdatePump, TelegramActionSender, TelegramCustomEmojiAssetPublisher,
    TelegramCustomEmojiAssetPublisherConfigError, TelegramPipelineIngress, connect_telegram_client,
};
use teleporter::app::TelegramControlParser;
use teleporter::app::{
    BridgeConfigDocument, BridgeConfigDocumentError, BridgeServerDependencies, BridgeServerParts,
    EndpointRefreshConfig, LoggingInitError, PendingRenameCache, RuntimeSupervisor,
    TelegramUpdateTransport, init_logging, telegram_effect_sinks_from_config,
};
use teleporter::services::{
    AvatarCustomEmojiPublisher, CustomEmojiPublisher, CustomEmojiRefreshOptions,
    CustomEmojiSetDeleter, CustomEmojiSetReader, CustomEmojiSlotClaims, HttpAvatarFetcher,
    SerializedCustomEmojiAssetPublisher, TelegramMediaEnricher,
};
use teleporter::store::{SqliteStore, StoreError};

const DEFAULT_CONFIG_PATH: &str = "config.toml";

/// Grace window for draining in-flight delivery-lane jobs at shutdown before abandoning them.
///
/// Deliberately shorter than `services::transcode::FFMPEG_TIMEOUT` (30s): a lane job wedged in an
/// ffmpeg transcode is abandoned here at the drain bound rather than blocking shutdown for the full
/// transcode timeout. The orphaned worker is still reliably killed shortly after — by the tokio
/// runtime drop at process exit (`kill_on_drop` on the ffmpeg child), or, in the non-shutdown case,
/// by FFMPEG_TIMEOUT itself. See src/services/transcode.rs.
const LANE_DRAIN_GRACE: Duration = Duration::from_secs(10);

/// Grace window for the HTTP server's graceful shutdown (connection close) before aborting it.
const HTTP_SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// Grace window for draining the Telegram control lane at shutdown (queued admin commands run to
/// completion; an in-flight minutes-long one — `/emoji purge-all` — is aborted past the bound and
/// simply re-run after restart).
const CONTROL_LANE_DRAIN_GRACE: Duration = Duration::from_secs(10);

#[tokio::main(flavor = "multi_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("teleporter failed: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), TeleporterMainError> {
    let config_path = env::args()
        .nth(1)
        .unwrap_or_else(|| DEFAULT_CONFIG_PATH.to_owned());
    let mut config = BridgeConfigDocument::from_toml_file(config_path)?.into_loaded_config()?;
    let _logger_handle = init_logging(&config.logging)?;
    teleporter::services::StageTimingPolicy::install(
        config.telemetry.trace_timing,
        config.telemetry.trace_timing_slow_ms,
    );

    let telegram_config = config.telegram_client.clone();
    let telegram_client_parts = connect_telegram_client(&telegram_config).await?;
    let GrammersTelegramRuntimeParts {
        client,
        updates,
        runner,
        session,
    } = telegram_client_parts
        .into_runtime_parts(&telegram_config)
        .await?;
    // Fill the custom-emoji sticker-set bot username from the connected bot (Telegram requires the
    // set short name to end with `_by_<this bot>`), so operators do not have to hand-copy it.
    resolve_custom_emoji_bot_username(&client, &mut config.runtime.endpoint_refresh).await?;
    // Open + migrate the store HERE, before the custom-emoji gateway is built, because the gateway
    // takes a read-only slot-claims port over this same store at construction time: its truncation
    // guard has to read the database inside the publish lock, and by the time server assembly runs
    // the gateway is already type-erased behind `Arc<dyn CustomEmojiPublisher>`.
    //
    // Logging is already initialized above, so a store failure still surfaces through the
    // configured logger. The SAME handle is threaded into server assembly — `from_runtime_config`
    // deliberately does not open or migrate a second one.
    let store = SqliteStore::connect_with_config(config.runtime.store.clone()).await?;
    store.migrate().await?;
    let custom_emoji_wiring = custom_emoji_wiring_from_config(
        &config.runtime.endpoint_refresh,
        client.clone(),
        session.clone(),
        telegram_config.admin_id,
        Arc::new(store.clone()),
    )?;
    let custom_emoji_publisher = custom_emoji_wiring.publisher;
    // The cleanup/purge deleter is ALWAYS wired (independent of whether publishing is enabled), so
    // `/emoji` can list and tear sets down even with `[refresh.custom_emoji] enabled = false` — you
    // must be able to clean up sets after turning the feature off.
    let custom_emoji_deleter = Some(custom_emoji_wiring.deleter);
    let custom_emoji_set_reader = Some(custom_emoji_wiring.reader);
    let telegram_client = GrammersTelegramSendClient::new(client, session)
        .with_max_download_bytes(config.telegram_media.max_download_bytes())
        .with_download_timeout(config.telegram_media.download_timeout());
    let telegram_media_enricher = Arc::new(
        TelegramMediaEnricher::new(telegram_client.clone()).with_options(config.telegram_media),
    );
    let effects = telegram_effect_sinks_from_config(&config, telegram_client.clone());

    // Built before the server so the §8 background refresh jobs (endpoint connect-hook + remote
    // peer enrich trigger) are wired into the supervision tree and drained by `supervisor.shutdown`.
    let supervisor = RuntimeSupervisor::new();

    // Install the process-global sticker transcode cache and its in-process eviction sweep (no host
    // cron — the sweep ships in the binary and is drained on shutdown, mirroring the message_mapping
    // retention job). Absent => transcodes run uncached.
    if config.transcode_cache.enabled {
        let cache = Arc::new(teleporter::services::transcode_cache::TranscodeCache::new(
            config.transcode_cache.dir.clone(),
            config.transcode_cache.single_entry_max_bytes,
        ));
        teleporter::services::transcode_cache::install(cache.clone());
        log::info!(
            "transcode cache enabled at {} (single-entry cap {} bytes, budget {} bytes)",
            config.transcode_cache.dir.display(),
            config.transcode_cache.single_entry_max_bytes,
            config.transcode_cache.max_bytes,
        );
        if config.transcode_cache.max_bytes > 0 {
            supervisor.background_tasks().spawn(
                teleporter::services::transcode_cache::run_sweep_loop(
                    cache,
                    config.transcode_cache.max_bytes,
                    config.transcode_cache.sweep_interval,
                ),
            );
        } else {
            // No eviction: the cache grows without bound. External users mint unbounded distinct keys
            // (every new sticker is a new file), so on the default layout — where the cache shares the
            // /data volume with teleporter.db — that growth can ENOSPC the DB and down the bridge.
            log::warn!(
                "transcode cache eviction is DISABLED (max_bytes = 0): {} will grow without bound; \
                 put it on a dedicated, monitored volume separate from the SQLite database",
                config.transcode_cache.dir.display(),
            );
        }
    }

    // One pending-rename cache shared by the `/rule` control service (arms/cancels a rename) and the
    // update mapper below (consumes it at ingress so a captured name never relays to the remote).
    let pending_rename_cache = PendingRenameCache::default();

    let dependencies = BridgeServerDependencies {
        archive_topic_creator: telegram_client.clone(),
        telegram_sender: TelegramActionSender::new(telegram_client.clone()),
        telegram_control_client: telegram_client,
        notify_sink: effects.notify_sink,
        diagnostic_sink: effects.diagnostic_sink,
        custom_emoji_alert_sink: effects.custom_emoji_alert_sink,
        custom_emoji_publisher,
        custom_emoji_deleter,
        custom_emoji_set_reader,
        telegram_control_parser: TelegramControlParser::new(telegram_config.bot_username.clone()),
        telegram_media_enricher,
        background_tasks: supervisor.background_tasks(),
        pending_rename_cache: pending_rename_cache.clone(),
    };
    let server =
        match BridgeServerParts::from_runtime_config(store, config.runtime, dependencies).await {
            Ok(server) => server,
            Err(error) => {
                runner.shutdown().await;
                return Err(error.into());
            }
        };
    let transport = TelegramUpdateTransport::new(TelegramPipelineIngress, server.app.clone());
    let pump = GrammersTelegramUpdatePump::new(
        GrammersTelegramUpdateMapper::new(telegram_config.admin_id)
            .with_pending_rename_cache(pending_rename_cache),
        transport,
    )
    // Callback-query acks spawn on the supervisor's handle so shutdown cancels/drains them.
    .with_background_tasks(supervisor.background_tasks());

    // OS signal → trigger shutdown. NOT supervised/tracked: it blocks on a signal that may never
    // arrive (e.g. the Telegram pump dies first and triggers shutdown), so it must not gate the
    // drain; it is aborted once draining is done.
    let signal_supervisor = supervisor.clone();
    let signal_task = tokio::spawn(async move {
        match shutdown_signal().await {
            Ok(()) => log::info!("received shutdown signal"),
            Err(error) => log::error!("failed to listen for shutdown signal: {error}"),
        }
        signal_supervisor.trigger_shutdown();
    });

    // Clone the handles the shutdown sequence needs out before `server` is moved into the HTTP task.
    let lanes = server.lanes.clone();
    let connection_shutdown = server.connection_shutdown.clone();
    let app_for_shutdown = server.app.clone();

    // HTTP server: supervised + tracked, observing the shared token. If it ends first (error) its
    // supervise wrapper triggers shutdown so the pump stops too.
    let http = supervisor.supervise({
        let shutdown = supervisor.shutdown_signal();
        async move { server.serve_http(shutdown).await }
    });

    // The Telegram pump runs on THIS task (not spawned): its future borrows app/Client state
    // across awaits in a way the auto-`Send` check rejects for `tokio::spawn`, and it is the
    // runtime's primary loop anyway. It retries transient stream errors with bounded backoff
    // and ends on the shutdown signal (token) or a permanent/exhausted stream error. Update
    // state persists via the pump's time-gated post-dispatch sync (not on the shutdown path,
    // which deliberately trades a bounded deduped replay for never persisting past a
    // cancelled batch — see run_until_shutdown).
    let telegram_result = pump
        .run_until_shutdown(updates, supervisor.shutdown_signal())
        .await;

    // The pump has returned (signal, stream error, or because the HTTP task died and cancelled the
    // token). Make shutdown official BEFORE the control drain: on a permanent pump stream error
    // nothing has cancelled the supervisor token yet, and without this the bridge would keep
    // accepting OneBot traffic and running background jobs for the whole drain window
    // (idempotent on the signal/HTTP-death paths, which already triggered it).
    supervisor.trigger_shutdown();

    // Drain the control lane FIRST, while both sides a control may need are still alive —
    // /refresh issues OneBot API calls against the live endpoint sessions (torn down by
    // connection_shutdown just below) and every control replies over the still-connected Telegram
    // client. Bounded by the grace window, so a stuck control delays teardown by at most
    // CONTROL_LANE_DRAIN_GRACE.
    app_for_shutdown
        .shutdown_control_lane(CONTROL_LANE_DRAIN_GRACE)
        .await;

    // Now tell live OneBot WebSocket read loops to break and close: axum's graceful shutdown only
    // WAITS for upgraded ws connections, it cannot drive them closed, so without this the HTTP
    // drain (and the supervisor awaiting it) would block until every client disconnects. See §4.6.
    connection_shutdown.cancel();

    // Drain the HTTP server gracefully (await the supervisor so axum's in-flight drain completes
    // rather than being cut mid-flight). Bounded: a half-open connection whose close cannot flush
    // must not hold shutdown hostage — if the bound fires, abort the remaining connections.
    if tokio::time::timeout(HTTP_SHUTDOWN_GRACE, supervisor.shutdown())
        .await
        .is_err()
    {
        log::warn!(
            "HTTP server did not drain within {HTTP_SHUTDOWN_GRACE:?}; aborting remaining connections"
        );
        http.abort();
    }
    signal_task.abort();

    // The HTTP server and pump have now stopped enqueueing. Stop the lanes and drain in-flight
    // bridging jobs, bounded by a grace window so a job stuck on a hung downstream cannot hold
    // shutdown hostage (no-recovery: it is abandoned).
    lanes.shutdown().await;
    if tokio::time::timeout(LANE_DRAIN_GRACE, lanes.drain())
        .await
        .is_err()
    {
        log::warn!(
            "delivery lanes did not drain within {LANE_DRAIN_GRACE:?}; abandoning in-flight jobs"
        );
    }

    runner.shutdown().await;

    match http.await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return Err(TeleporterMainError::Http(error)),
        Err(join_error) => log::error!("HTTP server task did not complete cleanly: {join_error}"),
    }
    telegram_result
        .map(|_| ())
        .map_err(TeleporterMainError::TelegramUpdates)
}

/// Resolve the custom-emoji sticker-set bot username from the CONNECTED bot via `get_me`, replacing
/// the config placeholder. Telegram requires every sticker set short name to end with
/// `_by_<creating-bot-username>`, so the connected bot's own username is authoritative; a configured
/// `bot_username` that disagrees would only ever yield `PACK_SHORT_NAME_INVALID`, so the real value
/// is preferred and a mismatch is warned about. No-op when custom emoji refresh is disabled.
async fn resolve_custom_emoji_bot_username(
    client: &Client,
    refresh: &mut EndpointRefreshConfig,
) -> Result<(), TeleporterMainError> {
    let Some(custom_emoji) = refresh.custom_emoji.as_mut() else {
        return Ok(());
    };

    let real_username = match client.get_me().await {
        Ok(me) => me.username().map(str::to_owned),
        Err(error) => {
            return match &custom_emoji.bot_username_override {
                Some(configured) => {
                    log::warn!(
                        "could not read the connected bot's username ({error}); using configured custom emoji bot_username {configured:?} unverified"
                    );
                    Ok(())
                }
                None => Err(TeleporterMainError::CustomEmojiBotUsername(format!(
                    "could not resolve the bot username via get_me ({error}); set [refresh.custom_emoji].bot_username or [telegram.client].bot_username"
                ))),
            };
        }
    };

    let effective = match (custom_emoji.bot_username_override.clone(), real_username) {
        (configured, Some(real)) => {
            match &configured {
                Some(configured) if configured != &real => log::warn!(
                    "configured custom emoji bot_username {configured:?} does not match the connected bot @{real}; Telegram requires the sticker set name to match the creating bot, using @{real}"
                ),
                Some(_) => {}
                None => {
                    log::info!("using connected bot username @{real} for custom emoji sticker sets")
                }
            }
            real
        }
        (Some(configured), None) => {
            log::warn!(
                "the connected bot reports no username; falling back to configured custom emoji bot_username {configured:?}"
            );
            configured
        }
        (None, None) => {
            return Err(TeleporterMainError::CustomEmojiBotUsername(
                "the connected Telegram account has no username; set [refresh.custom_emoji].bot_username explicitly"
                    .to_owned(),
            ));
        }
    };

    let options = CustomEmojiRefreshOptions::new(effective, custom_emoji.options.total_slots)
        .and_then(|options| options.with_limit(custom_emoji.options.limit))
        .map_err(|error| TeleporterMainError::CustomEmojiBotUsername(error.to_string()))?
        .with_request_interval(custom_emoji.options.request_interval);
    custom_emoji.options = options;

    // total_slots is a DENSITY ceiling (max badged senders), not safety headroom: peers fill sets
    // densely at 200/set, so a huge value just implies a huge number of Telegram sticker sets —
    // which set-creation rate limits make slow/impossible to bootstrap. Warn loudly on the classic
    // "set it to a giant number" footgun (e.g. 200000 -> up to 1000 sets) now that logging is up.
    // total_slots is a CEILING on badged senders, not a pre-allocation: with dense sequential + lazy
    // badging, sets are created only as active senders accrue (200/set), so a generous ceiling is
    // harmless. Only warn on a clearly-excessive value (> 200 sets) that would imply an unreasonable
    // account-wide set count — this still catches the 200000 (=1000 sets) footgun while leaving room
    // for a large-but-sane ceiling (e.g. 20000 = 100 sets).
    let max_sets =
        custom_emoji.options.total_slots / teleporter::services::TELEGRAM_CUSTOM_EMOJI_SET_CAPACITY;
    if max_sets > 200 {
        log::warn!(
            "[refresh.custom_emoji] total_slots={} implies up to {max_sets} Telegram sticker sets \
             (200 slots/set); Telegram heavily rate-limits set creation — a value this large is \
             almost certainly a misconfiguration (sets are created lazily as active senders accrue, \
             so size total_slots to your expected badged-sender count)",
            custom_emoji.options.total_slots,
        );
    }
    Ok(())
}

/// The custom-emoji wiring, built from ONE shared [`GrammersCustomEmojiGateway`]: an OPTIONAL
/// publisher (used by the refresh triggers; `None` when `[refresh.custom_emoji]` is disabled) and a
/// set deleter that is ALWAYS present (used by the `/emoji` cleanup/purge control command). The
/// deleter is decoupled from the enable flag on purpose — you must be able to purge sets after
/// turning publishing off. When both exist they share the same gateway instance so they share its
/// `publish_lock` — a purge delete must serialize against a concurrent publish read-back (see the
/// cleanup design §4).
struct CustomEmojiWiring {
    publisher: Option<Arc<dyn CustomEmojiPublisher>>,
    deleter: Arc<dyn CustomEmojiSetDeleter>,
    /// Read-only sticker-set layout reader behind `/emoji verify`. Tracks the DELETER, not the
    /// publisher: it belongs to the same operator toolkit and must stay usable with
    /// `[refresh.custom_emoji] enabled = false` — diagnosing a pool you have just stopped writing to
    /// is exactly when you need it.
    reader: Arc<dyn CustomEmojiSetReader>,
}

fn custom_emoji_wiring_from_config(
    refresh: &EndpointRefreshConfig,
    client: Client,
    session: Arc<SqliteSession>,
    owner_user_id: i64,
    slot_claims: Arc<dyn CustomEmojiSlotClaims>,
) -> Result<CustomEmojiWiring, TeleporterMainError> {
    // Always build the gateway: the cleanup/purge command must work regardless of the enable flag,
    // and deletion only needs the bot client + the set short-names recorded in the DB.
    //
    // `slot_claims` is required, not optional: without it the truncation guard cannot run, and a
    // gateway that silently cannot self-heal would be indistinguishable from one that never needed
    // to. Passing it at construction is why the store is opened before this call.
    let mut gateway = GrammersCustomEmojiGateway::new(client, session, owner_user_id, slot_claims);
    if let Some(set_title_prefix) = refresh
        .custom_emoji
        .as_ref()
        .and_then(|config| config.set_title_prefix.as_ref())
    {
        gateway = gateway.with_set_title_prefix(set_title_prefix.clone())?;
    }
    // The purger shares THIS gateway instance (clone is a cheap Arc-handle clone), so the delete and
    // any publish read-back take the same `publish_lock`.
    let deleter: Arc<dyn CustomEmojiSetDeleter> = Arc::new(gateway.clone());
    // Same instance again for the read seam, so `/emoji verify` reads through the one snapshot
    // decoder that already owns the missing-set-vs-retryable split.
    let reader: Arc<dyn CustomEmojiSetReader> = Arc::new(gateway.clone());

    // The publisher (refresh/publish path) is gated on `[refresh.custom_emoji]` being enabled.
    let publisher = match &refresh.custom_emoji {
        Some(config) => {
            // Serialize the upload + create/add/replace of every publish through a single
            // account-wide permit (sticker-set RPCs share one per-account flood budget). This one
            // decorator instance is shared across all three refresh triggers because the
            // `Arc<dyn CustomEmojiPublisher>` is cloned (not rebuilt) into each. The avatar
            // fetch/render stays outside the gate.
            let asset_publisher = SerializedCustomEmojiAssetPublisher::new(
                TelegramCustomEmojiAssetPublisher::new(gateway, config.sticker_emoji.clone())?,
            );
            let publisher = AvatarCustomEmojiPublisher::new(
                HttpAvatarFetcher::restricted(refresh.ssrf_policy.clone())
                    .with_max_bytes(refresh.avatar_max_bytes),
                asset_publisher,
            );
            Some(Arc::new(publisher) as Arc<dyn CustomEmojiPublisher>)
        }
        None => None,
    };

    Ok(CustomEmojiWiring {
        publisher,
        deleter,
        reader,
    })
}

async fn shutdown_signal() -> std::io::Result<()> {
    let ctrl_c = async { tokio::signal::ctrl_c().await };

    #[cfg(unix)]
    let terminate = async {
        let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        signal.recv().await;
        Ok(())
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<std::io::Result<()>>();

    tokio::select! {
        result = ctrl_c => result,
        result = terminate => result,
    }
}

#[derive(Debug, thiserror::Error)]
enum TeleporterMainError {
    #[error("configuration error: {0}")]
    Config(#[from] BridgeConfigDocumentError),

    #[error("failed to initialize logging: {0}")]
    Logging(#[from] LoggingInitError),

    #[error("failed to connect Telegram client: {0}")]
    TelegramClient(#[from] GrammersTelegramClientError),

    #[error("invalid Telegram custom emoji gateway config: {0}")]
    CustomEmojiGateway(#[from] GrammersCustomEmojiGatewayConfigError),

    #[error("custom emoji bot username resolution failed: {0}")]
    CustomEmojiBotUsername(String),

    #[error("invalid Telegram custom emoji asset publisher config: {0}")]
    CustomEmojiAssetPublisher(#[from] TelegramCustomEmojiAssetPublisherConfigError),

    #[error("failed to initialize store/server: {0}")]
    Store(#[from] StoreError),

    #[error("HTTP server failed: {0}")]
    Http(std::io::Error),

    #[error("Telegram update stream failed: {0}")]
    TelegramUpdates(InvocationError),
}
