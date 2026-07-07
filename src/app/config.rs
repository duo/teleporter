use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use serde::Deserialize;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};

use crate::adapters::onebot::OneBotWsLimits;
use crate::app::config_services::{
    DiagnosticsConfigDocument, EndpointRefreshConfigDocument, LoggingConfigDocument,
    TelemetryConfig, TelemetryConfigDocument,
};
use crate::app::config_telegram::TelegramConfigDocument;
pub use crate::app::config_telegram::{
    TelegramClientConfig, TelegramClientConfigDocument, TelegramManagementConfigDocument,
};
use crate::app::{BridgeHttpConfig, DiagnosticsConfig, LoggingConfig, LoggingInitError};
use crate::domain::TelegramDeliveryTarget;
use crate::services::{
    CustomEmojiRefreshOptions, CustomEmojiRefreshOptionsError, DEFAULT_AVATAR_REFRESH_CONCURRENCY,
    DEFAULT_AVATAR_REFRESH_REQUEST_INTERVAL, DEFAULT_CHAT_PROFILE_LOOKUP_THROTTLE,
    DEFAULT_ENDPOINT_AVATAR_REFRESH_LIMIT, DEFAULT_MAX_AVATAR_BYTES, SsrfPolicy,
    TelegramMediaEnricherOptions, TelegramMediaEnricherOptionsError,
};
use crate::store::SqliteStoreConfig;

pub const DEFAULT_TELEGRAM_SESSION_PATH: &str = "bot.session";
pub const DEFAULT_TELEGRAM_UPDATE_QUEUE_LIMIT: usize = 100;

/// Default cadence for the periodic full endpoint refresh (friends + groups, names + avatars). The
/// per-connect refresh still runs on every (re)connection; this is the steady-state safety net that
/// picks up renames / newly-set names and avatars without waiting for a reconnect. Configure via
/// `refresh_interval_minutes`; set it to `0` to disable.
pub const DEFAULT_ENDPOINT_REFRESH_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// Default grace period before the per-(re)connect endpoint refresh starts, so a freshly connected
/// endpoint lets its catch-up message backlog drain on full resources first instead of contending
/// with a bulk roster+avatar refresh (the post-restart latency burst). Configure via
/// `startup_refresh_delay_seconds`; set it to `0` to refresh immediately on connect (legacy behavior).
pub const DEFAULT_ENDPOINT_STARTUP_REFRESH_DELAY: Duration = Duration::from_secs(15);

/// Sanity ceiling for `media_not_ready_max_wait_secs` (1 hour). The budget bounds a per-chat
/// delivery-lane stall, and the downloader pre-expands it into a retry-delay table at startup —
/// an absurd value would turn that expansion itself into the hang, so it is rejected at load.
pub const MAX_ONEBOT_MEDIA_NOT_READY_WAIT_SECS: u64 = 3600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeRuntimeConfig {
    pub store: SqliteStoreConfig,
    pub http: BridgeHttpConfig,
    pub endpoint_refresh: EndpointRefreshConfig,
    pub management_target: Option<TelegramDeliveryTarget>,
    /// Opt-in age-based retention for the `message_mapping` table. `None` (the default)
    /// preserves the historical behavior: the table is never pruned.
    pub message_mapping_retention_days: Option<u32>,
}

impl BridgeRuntimeConfig {
    pub fn new(store: SqliteStoreConfig, http: BridgeHttpConfig) -> Self {
        Self {
            store,
            http,
            endpoint_refresh: EndpointRefreshConfig::default(),
            management_target: None,
            message_mapping_retention_days: None,
        }
    }

    pub fn with_management_target(mut self, target: TelegramDeliveryTarget) -> Self {
        self.management_target = Some(target);
        self
    }

    pub fn with_endpoint_refresh(mut self, endpoint_refresh: EndpointRefreshConfig) -> Self {
        self.endpoint_refresh = endpoint_refresh;
        self
    }

    pub fn with_message_mapping_retention_days(mut self, retention_days: Option<u32>) -> Self {
        self.message_mapping_retention_days = retention_days;
        self
    }

    pub fn validate(self) -> Result<ValidatedBridgeRuntimeConfig, BridgeRuntimeConfigError> {
        validate_store_config(&self.store)?;
        validate_http_config(&self.http)?;
        validate_endpoint_refresh_config(&self.endpoint_refresh)?;

        // Zero would make the retention job prune mappings the moment they are written;
        // "no pruning" is expressed by omitting the knob, not by a zero value.
        if self.message_mapping_retention_days == Some(0) {
            return Err(BridgeRuntimeConfigError::ZeroMessageMappingRetentionDays);
        }

        let management_target = self
            .management_target
            .ok_or(BridgeRuntimeConfigError::MissingManagementTarget)?;
        validate_management_target(&management_target)?;

        Ok(ValidatedBridgeRuntimeConfig {
            store: self.store,
            http: self.http,
            endpoint_refresh: self.endpoint_refresh,
            management_target,
            message_mapping_retention_days: self.message_mapping_retention_days,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointRefreshConfig {
    pub avatar_limit: u64,
    pub avatar_max_concurrent_downloads: usize,
    pub avatar_request_interval: Duration,
    pub avatar_max_bytes: usize,
    /// SSRF screening policy for avatar + OneBot media downloads: the master block switch plus an
    /// additive CIDR allowlist. Built from `avatar_block_private_hosts` + `ssrf_allowed_cidrs`.
    pub ssrf_policy: SsrfPolicy,
    pub custom_emoji: Option<EndpointCustomEmojiRefreshConfig>,
    /// Cadence for the periodic full refresh, or `None` to disable it (the per-connect refresh
    /// still runs regardless). See [`DEFAULT_ENDPOINT_REFRESH_INTERVAL`].
    pub refresh_interval: Option<Duration>,
    /// Minimum interval between message-triggered group profile lookups for the same group.
    /// `Duration::ZERO` disables the throttle. See [`DEFAULT_CHAT_PROFILE_LOOKUP_THROTTLE`].
    pub chat_lookup_throttle: Duration,
    /// Grace period before the per-(re)connect refresh starts, protecting first-message latency by
    /// letting the catch-up backlog drain first. `Duration::ZERO` refreshes immediately on connect.
    /// See [`DEFAULT_ENDPOINT_STARTUP_REFRESH_DELAY`]. Does not affect the periodic full refresh.
    pub startup_refresh_delay: Duration,
}

impl Default for EndpointRefreshConfig {
    fn default() -> Self {
        Self {
            avatar_limit: DEFAULT_ENDPOINT_AVATAR_REFRESH_LIMIT,
            avatar_max_concurrent_downloads: DEFAULT_AVATAR_REFRESH_CONCURRENCY,
            avatar_request_interval: DEFAULT_AVATAR_REFRESH_REQUEST_INTERVAL,
            avatar_max_bytes: DEFAULT_MAX_AVATAR_BYTES,
            ssrf_policy: SsrfPolicy::blocking_all(),
            custom_emoji: None,
            refresh_interval: Some(DEFAULT_ENDPOINT_REFRESH_INTERVAL),
            chat_lookup_throttle: DEFAULT_CHAT_PROFILE_LOOKUP_THROTTLE,
            startup_refresh_delay: DEFAULT_ENDPOINT_STARTUP_REFRESH_DELAY,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointCustomEmojiRefreshConfig {
    pub options: CustomEmojiRefreshOptions,
    pub sticker_emoji: String,
    pub set_title_prefix: Option<String>,
    /// Explicit `bot_username` from config (or the Telegram client default), if any. `None` means
    /// "derive from the connected bot". Telegram requires every sticker set's short name to end with
    /// `_by_<creating-bot-username>`, so the authoritative value is the connected bot's own username
    /// resolved via `get_me` at startup; this override is only honored as a fallback and is warned
    /// about when it disagrees with the real bot. Until that resolution runs, `options.bot_username`
    /// holds this override (or a placeholder when absent).
    pub bot_username_override: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedBridgeRuntimeConfig {
    pub store: SqliteStoreConfig,
    pub http: BridgeHttpConfig,
    pub endpoint_refresh: EndpointRefreshConfig,
    pub management_target: TelegramDeliveryTarget,
    /// Opt-in age-based retention for the `message_mapping` table; `None` = never prune.
    pub message_mapping_retention_days: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedBridgeConfig {
    pub runtime: ValidatedBridgeRuntimeConfig,
    pub telegram_client: TelegramClientConfig,
    pub telegram_media: TelegramMediaEnricherOptions,
    pub logging: LoggingConfig,
    pub diagnostics: DiagnosticsConfig,
    pub telemetry: TelemetryConfig,
    pub transcode_cache: TranscodeCacheConfig,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BridgeConfigDocument {
    pub store: StoreConfigDocument,
    pub http: HttpConfigDocument,
    pub telegram: TelegramConfigDocument,
    #[serde(default)]
    pub runtime: RuntimeConfigDocument,
    #[serde(default)]
    pub refresh: EndpointRefreshConfigDocument,
    #[serde(default)]
    pub logging: LoggingConfigDocument,
    #[serde(default)]
    pub diagnostics: DiagnosticsConfigDocument,
    #[serde(default)]
    pub telemetry: TelemetryConfigDocument,
    #[serde(default)]
    pub transcode_cache: TranscodeCacheConfigDocument,
}

impl BridgeConfigDocument {
    pub fn from_toml_str(input: &str) -> Result<Self, BridgeConfigDocumentError> {
        Ok(toml::from_str(input)?)
    }

    pub fn from_toml_file(path: impl AsRef<Path>) -> Result<Self, BridgeConfigDocumentError> {
        let input = fs::read_to_string(path)?;
        Self::from_toml_str(&input)
    }

    pub fn into_loaded_config(self) -> Result<LoadedBridgeConfig, BridgeConfigDocumentError> {
        let telegram_client = self.telegram.client.into_client_config()?;
        let http = self.http.into_http_config()?;
        let telegram_media = self
            .telegram
            .media
            .into_media_config_with_download_default(
                http.onebot.outbound_wire_budget.max_inline_raw_bytes(),
            )?;
        let runtime = BridgeRuntimeConfig::new(self.store.into_store_config()?, http)
            .with_endpoint_refresh(
                self.refresh
                    .into_endpoint_refresh_config(telegram_client.bot_username.as_deref())?,
            )
            .with_management_target(self.telegram.management.into_delivery_target())
            .with_message_mapping_retention_days(self.runtime.message_mapping_retention_days)
            .validate()?;

        // Telegram→OneBot outbound sizes are derived from the configured wire frame: the download
        // cap must not exceed the inline raw cap (base64 of that many bytes plus JSON slack still
        // fits the frame), or we would download files that cannot be sent. The resident-budget
        // check below remains as a second guard (size-unknown photos reserve cap+base64(cap)
        // before download; a cap above ~budget×3/7 would reject every photo).
        let download_cap = telegram_media.max_download_bytes();
        let wire_budget = runtime.http.onebot.outbound_wire_budget;
        let inline_raw = wire_budget.max_inline_raw_bytes();
        if download_cap > inline_raw {
            return Err(
                BridgeConfigDocumentError::MediaDownloadCapExceedsInlineRaw {
                    max_download_bytes: download_cap,
                    max_inline_raw: inline_raw,
                    wire_frame: wire_budget.max_wire_frame_bytes(),
                },
            );
        }
        let media_baseline =
            crate::delivery::onebot::size_unknown_media_baseline_reservation(download_cap);
        let resident_budget = wire_budget.endpoint_byte_budget();
        if media_baseline > resident_budget {
            return Err(
                BridgeConfigDocumentError::MediaDownloadCapExceedsResidentBudget {
                    max_download_bytes: telegram_media.max_download_bytes(),
                    baseline: media_baseline,
                    budget: resident_budget,
                    max_allowed: resident_budget.saturating_mul(3) / 7,
                },
            );
        }

        let logging = self.logging.into_logging_config()?;
        logging.validate()?;
        let diagnostics = self.diagnostics.into_diagnostics_config();
        let telemetry = self.telemetry.into_telemetry_config();

        let transcode_cache = self.transcode_cache.into_config();
        validate_transcode_cache_config(&transcode_cache)?;

        Ok(LoadedBridgeConfig {
            runtime,
            telegram_client,
            telegram_media,
            logging,
            diagnostics,
            telemetry,
            transcode_cache,
        })
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StoreConfigDocument {
    pub database_url: String,
    pub max_connections: Option<u32>,
    pub busy_timeout_secs: Option<u64>,
    pub create_if_missing: Option<bool>,
    pub journal_mode: Option<String>,
}

impl StoreConfigDocument {
    fn into_store_config(self) -> Result<SqliteStoreConfig, BridgeConfigDocumentError> {
        let mut config = SqliteStoreConfig::new(self.database_url);

        if let Some(max_connections) = self.max_connections {
            config = config.with_max_connections(max_connections);
        }
        if let Some(busy_timeout_secs) = self.busy_timeout_secs {
            config = config.with_busy_timeout(Duration::from_secs(busy_timeout_secs));
        }
        if let Some(create_if_missing) = self.create_if_missing {
            config.create_if_missing = create_if_missing;
        }
        if let Some(journal_mode) = self.journal_mode {
            config = config.with_journal_mode(parse_journal_mode(&journal_mode)?);
        }

        Ok(config)
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HttpConfigDocument {
    pub bind_addr: String,
    pub onebot: Option<OneBotHttpConfigDocument>,
}

impl HttpConfigDocument {
    fn into_http_config(self) -> Result<BridgeHttpConfig, BridgeConfigDocumentError> {
        let bind_addr = self
            .bind_addr
            .parse::<SocketAddr>()
            .map_err(|_| BridgeConfigDocumentError::InvalidHttpBindAddr(self.bind_addr.clone()))?;
        let mut config = BridgeHttpConfig::new(bind_addr);

        if let Some(onebot) = self.onebot {
            if let Some(token) = onebot.bearer_token {
                config = config.with_onebot_bearer_token(token);
            }
            if let Some(call_timeout_secs) = onebot.call_timeout_secs {
                config = config.with_onebot_call_timeout(Duration::from_secs(call_timeout_secs));
            }
            if let Some(bytes) = onebot.outbound_max_wire_frame_bytes {
                let Some(budget) = crate::adapters::onebot::OneBotOutboundWireBudget::new(bytes)
                else {
                    return Err(BridgeConfigDocumentError::InvalidOneBotOutboundWireFrame);
                };
                config = config.with_onebot_outbound_wire_budget(budget);
            }
            // Inbound WS size limits: keep the defaults unless overridden, then validate. A frame
            // larger than the message cap could never assemble, and 0 disables reception entirely.
            let mut ws_limits = OneBotWsLimits::default();
            if let Some(bytes) = onebot.ws_max_message_bytes {
                if bytes == 0 {
                    return Err(BridgeConfigDocumentError::InvalidOneBotWsLimit(
                        "ws_max_message_bytes must be greater than 0",
                    ));
                }
                ws_limits.max_message_bytes = bytes;
            }
            if let Some(bytes) = onebot.ws_max_frame_bytes {
                if bytes == 0 {
                    return Err(BridgeConfigDocumentError::InvalidOneBotWsLimit(
                        "ws_max_frame_bytes must be greater than 0",
                    ));
                }
                ws_limits.max_frame_bytes = bytes;
            }
            if ws_limits.max_frame_bytes > ws_limits.max_message_bytes {
                return Err(BridgeConfigDocumentError::InvalidOneBotWsLimit(
                    "ws_max_frame_bytes must not exceed ws_max_message_bytes",
                ));
            }
            config = config.with_onebot_ws_limits(ws_limits);

            if let Some(bytes) = onebot.media_max_download_bytes {
                if bytes == 0 {
                    return Err(BridgeConfigDocumentError::InvalidOneBotMediaDownloadCap);
                }
                config = config.with_onebot_media_max_download_bytes(bytes);
            }

            if let Some(secs) = onebot.media_not_ready_max_wait_secs {
                // The upper bound is a sanity cap, not tuning guidance: the budget bounds a
                // per-chat delivery-lane stall (an hour-long stall is never a sane intent), and
                // the downloader pre-expands the budget into a retry-delay table at startup — an
                // absurd value would make that expansion itself the hang.
                if secs == 0 || secs > MAX_ONEBOT_MEDIA_NOT_READY_WAIT_SECS {
                    return Err(BridgeConfigDocumentError::InvalidOneBotMediaNotReadyMaxWait);
                }
                config = config.with_onebot_media_not_ready_max_wait(Duration::from_secs(secs));
            }
        }

        Ok(config)
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OneBotHttpConfigDocument {
    pub bearer_token: Option<String>,
    pub call_timeout_secs: Option<u64>,
    /// Max serialized outbound OneBot JSON frame (Telegram→OneBot), including inline `base64://`
    /// media. Default 64 MiB. The Telegram download default and the inline raw cap are derived
    /// from this (`(frame − 64 KiB) × 3/4`). Must be greater than 64 KiB.
    pub outbound_max_wire_frame_bytes: Option<usize>,
    /// Max size (bytes) of a single inbound OneBot WS message / frame. Caps a buffered frame —
    /// including a `base64://` inline-media payload — so an oversized inbound message is rejected at
    /// the protocol layer. Raising them lets a larger inbound frame be RECEIVED (degrading to a
    /// placeholder rather than tearing down the connection) at the cost of higher per-connection
    /// inbound memory; to also DELIVER larger media, raise `media_max_download_bytes` too. Default
    /// 64 MiB message / 16 MiB frame; each must be > 0 and the frame size must not exceed the message
    /// size. NOTE: the frame cap bites per-frame — to receive a large media that the peer sends as a
    /// single frame, raise `ws_max_frame_bytes` to match `ws_max_message_bytes`.
    pub ws_max_message_bytes: Option<usize>,
    pub ws_max_frame_bytes: Option<usize>,
    /// Max DECODED bytes for an inbound (remote -> Telegram) OneBot media download (get_image /
    /// get_file / get_record / CDN url). Bounds the buffer a single download accumulates and gates
    /// both the http Content-Length pre-check and the base64 inline pre-check. Default 64 MiB; must
    /// be > 0. To actually deliver larger media you must ALSO raise `ws_max_message_bytes` /
    /// `ws_max_frame_bytes` (a base64 payload is ~4/3 of the decoded size) and stay within Telegram's
    /// own upload limit. For media resolved through the get_* APIs (whose base64 response arrives as
    /// a single inbound WS frame) the declared-size preflight automatically clamps this cap to
    /// `ws_max_frame_bytes * 3/4`. The remote->Telegram counterpart of
    /// `[telegram.media].max_download_bytes`.
    pub media_max_download_bytes: Option<usize>,
    /// Total wait budget (seconds) for the media-not-ready retry loop: when a get_* response is a
    /// video thumbnail or a File/Video short of its declared size (NapCat still caching the media
    /// from Tencent), the downloader re-polls with a ramping backoff (1.5/3/5/8/12s, then 12s
    /// flat) until the cumulative sleep would exceed this budget. Default 60; must be > 0 and at
    /// most 3600. Read it
    /// as the worst-case stall bound for the chat's serial delivery lane: a transfer whose byte
    /// count freezes for two consecutive polls is abandoned EARLY — only one that keeps growing
    /// waits out the full budget — so raising it only lingers on media actually making progress.
    pub media_not_ready_max_wait_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfigDocument {
    /// Opt-in age-based retention for the `message_mapping` table, in days. Absent = never
    /// prune (the historical behavior); when present it must be greater than 0.
    pub message_mapping_retention_days: Option<u32>,
}

/// Default directory (relative to the working dir, i.e. `/data` in the container alongside the DB)
/// for the content-addressed sticker transcode cache. Must be on a persistent volume to survive
/// restarts/redeploys — that cross-restart reuse is the whole point.
pub const DEFAULT_TRANSCODE_CACHE_DIR: &str = "transcode-cache";
/// Outputs larger than this are transcoded and delivered but NOT cached (a one-off giant GIF
/// shouldn't dominate the cache budget and is unlikely to recur).
pub const DEFAULT_TRANSCODE_CACHE_SINGLE_ENTRY_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Total on-disk budget for the cache directory; the in-process sweep trims back to this. `0` =
/// unbounded (no sweep). Default 2 GiB.
pub const DEFAULT_TRANSCODE_CACHE_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Cadence of the in-process eviction sweep.
pub const DEFAULT_TRANSCODE_CACHE_SWEEP_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Resolved `[transcode_cache]` settings consumed at startup to install
/// [`crate::services::transcode_cache`] and spawn its eviction sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscodeCacheConfig {
    pub enabled: bool,
    pub dir: PathBuf,
    pub single_entry_max_bytes: usize,
    /// Total directory budget the in-process sweep trims to; `0` = unbounded (sweep disabled).
    pub max_bytes: u64,
    pub sweep_interval: Duration,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TranscodeCacheConfigDocument {
    /// Whether to cache sticker transcodes. Default `true` — the same 表情 recurs heavily, so the
    /// cache turns repeat conversions into a file read. Set `false` to disable entirely.
    pub enabled: Option<bool>,
    /// Cache directory. Default [`DEFAULT_TRANSCODE_CACHE_DIR`] relative to the working dir; place it
    /// on a persistent volume so cached entries survive redeploys.
    pub dir: Option<String>,
    /// Per-entry byte ceiling above which an output is delivered but not cached. Default
    /// [`DEFAULT_TRANSCODE_CACHE_SINGLE_ENTRY_MAX_BYTES`].
    pub single_entry_max_bytes: Option<usize>,
    /// Total on-disk budget the in-process eviction sweep trims back to (oldest-mtime first). `0` =
    /// unbounded (sweep disabled). Default [`DEFAULT_TRANSCODE_CACHE_MAX_BYTES`].
    pub max_bytes: Option<u64>,
    /// Seconds between eviction sweeps. Default [`DEFAULT_TRANSCODE_CACHE_SWEEP_INTERVAL`].
    pub sweep_interval_secs: Option<u64>,
}

impl TranscodeCacheConfigDocument {
    fn into_config(self) -> TranscodeCacheConfig {
        TranscodeCacheConfig {
            enabled: self.enabled.unwrap_or(true),
            dir: PathBuf::from(
                self.dir
                    .unwrap_or_else(|| DEFAULT_TRANSCODE_CACHE_DIR.to_string()),
            ),
            single_entry_max_bytes: self
                .single_entry_max_bytes
                .unwrap_or(DEFAULT_TRANSCODE_CACHE_SINGLE_ENTRY_MAX_BYTES),
            max_bytes: self.max_bytes.unwrap_or(DEFAULT_TRANSCODE_CACHE_MAX_BYTES),
            sweep_interval: self
                .sweep_interval_secs
                .map(Duration::from_secs)
                .unwrap_or(DEFAULT_TRANSCODE_CACHE_SWEEP_INTERVAL),
        }
    }
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum BridgeRuntimeConfigError {
    #[error("SQLite database URL is required")]
    EmptyStoreDatabaseUrl,

    #[error("invalid SQLite database URL: {0}")]
    InvalidStoreDatabaseUrl(String),

    #[error("SQLite max connections must be greater than 0")]
    ZeroSqliteMaxConnections,

    #[error("SQLite busy timeout must be greater than 0")]
    ZeroSqliteBusyTimeout,

    #[error("HTTP bind port must be configured explicitly")]
    ZeroHttpBindPort,

    #[error("OneBot bearer token cannot be blank")]
    BlankOneBotBearerToken,

    #[error("OneBot call timeout must be greater than 0")]
    ZeroOneBotCallTimeout,

    #[error("endpoint avatar refresh limit must be greater than 0")]
    ZeroEndpointAvatarRefreshLimit,

    #[error("avatar refresh concurrency must be greater than 0")]
    ZeroAvatarRefreshConcurrency,

    #[error("avatar max bytes must be greater than 0")]
    ZeroAvatarMaxBytes,

    #[error("message mapping retention days must be greater than 0")]
    ZeroMessageMappingRetentionDays,

    #[error("Telegram management chat is required")]
    MissingManagementTarget,

    #[error("Telegram management chat id cannot be 0")]
    InvalidManagementChatId,

    #[error("Telegram management topic id must be greater than 0")]
    InvalidManagementTopicId,
}

#[derive(Debug, thiserror::Error)]
pub enum BridgeConfigDocumentError {
    #[error("failed to read config file: {0}")]
    Io(#[from] std::io::Error),

    #[error("failed to parse TOML config: {0}")]
    Toml(#[from] toml::de::Error),

    #[error("invalid HTTP bind address: {0}")]
    InvalidHttpBindAddr(String),

    #[error("invalid OneBot WS size limit: {0}")]
    InvalidOneBotWsLimit(&'static str),

    #[error(
        "http.onebot.outbound_max_wire_frame_bytes is out of range: must be ≥ 65540 and small enough that one max-size media's raw+base64 fits in u32"
    )]
    InvalidOneBotOutboundWireFrame,

    #[error("OneBot media_max_download_bytes must be greater than 0")]
    InvalidOneBotMediaDownloadCap,

    #[error("OneBot media_not_ready_max_wait_secs must be within 1..=3600")]
    InvalidOneBotMediaNotReadyMaxWait,

    #[error("invalid SQLite journal_mode: {0}")]
    InvalidSqliteJournalMode(String),

    #[error("invalid log rotation: {0}")]
    InvalidLogRotation(String),

    #[error(
        "invalid ssrf_allowed_cidrs entry {value:?}: {message} (entries must be CIDRs with a prefix, e.g. 198.18.0.0/15)"
    )]
    InvalidSsrfAllowedCidr { value: String, message: String },

    #[error("Telegram admin id cannot be 0")]
    InvalidTelegramAdminId,

    #[error("Telegram api_id must be greater than 0")]
    InvalidTelegramApiId,

    #[error("Telegram api_hash cannot be blank")]
    BlankTelegramApiHash,

    #[error("Telegram bot_token cannot be blank")]
    BlankTelegramBotToken,

    #[error("Telegram bot_username is invalid: {0}")]
    InvalidTelegramBotUsername(String),

    #[error("Telegram session_path cannot be blank")]
    BlankTelegramSessionPath,

    #[error("Telegram update_queue_limit must be greater than 0")]
    ZeroTelegramUpdateQueueLimit,

    #[error("invalid Telegram media config: {0}")]
    TelegramMedia(#[from] TelegramMediaEnricherOptionsError),

    #[error(
        "[telegram.media].sticker_gif_max_side {value} exceeds the maximum {max} (the animated-sticker render allocates side²·4 bytes of RGBA, so a larger value risks OOM)"
    )]
    StickerGifMaxSideTooLarge { value: u32, max: u32 },

    #[error("custom emoji refresh requires total_slots when enabled")]
    MissingCustomEmojiTotalSlots,

    #[error("custom emoji sticker emoji cannot be blank")]
    BlankCustomEmojiStickerEmoji,

    #[error("custom emoji sticker_emoji must be an emoji (e.g. 🙂), got {0:?}")]
    CustomEmojiStickerEmojiNotEmoji(String),

    #[error("custom emoji set title prefix cannot be blank")]
    BlankCustomEmojiSetTitlePrefix,

    #[error("invalid custom emoji refresh config: {0}")]
    CustomEmojiRefresh(#[from] CustomEmojiRefreshOptionsError),

    #[error("size_bytes is required when log rotation is size")]
    MissingLogRotationSize,

    #[error("size_bytes can only be set when log rotation is size")]
    UnexpectedLogRotationSize,

    #[error("invalid runtime config: {0}")]
    Runtime(#[from] BridgeRuntimeConfigError),

    #[error("invalid logging config: {0}")]
    Logging(#[from] LoggingInitError),

    #[error(
        "telegram.media.max_download_bytes ({max_download_bytes}) exceeds the OneBot outbound \
         inline raw cap ({max_inline_raw}), derived from the {wire_frame}-byte wire frame \
         (base64 + JSON); files that large cannot be inlined to OneBot"
    )]
    MediaDownloadCapExceedsInlineRaw {
        max_download_bytes: usize,
        max_inline_raw: usize,
        wire_frame: usize,
    },

    #[error(
        "telegram.media.max_download_bytes ({max_download_bytes}) is too large: one size-unknown \
         media (e.g. any Telegram photo, which reports no size) reserves {baseline} resident bytes \
         before download, exceeding the OneBot endpoint resident-byte budget ({budget}); lower \
         max_download_bytes to at most ~{max_allowed}"
    )]
    MediaDownloadCapExceedsResidentBudget {
        max_download_bytes: usize,
        baseline: usize,
        budget: usize,
        max_allowed: usize,
    },

    #[error("[transcode_cache].dir cannot be empty")]
    EmptyTranscodeCacheDir,

    #[error(
        "[transcode_cache].dir cannot be the filesystem root ({0:?}); the eviction sweep walks its subdirectories"
    )]
    TranscodeCacheDirIsRoot(String),

    #[error(
        "[transcode_cache].sweep_interval_secs must be greater than 0 when max_bytes > 0 (0 makes the eviction sweep busy-loop)"
    )]
    ZeroTranscodeCacheSweepInterval,

    #[error("[transcode_cache].single_entry_max_bytes must be greater than 0")]
    ZeroTranscodeCacheSingleEntryMaxBytes,

    #[error(
        "[transcode_cache].single_entry_max_bytes ({single_entry}) cannot exceed max_bytes ({max_bytes}); a single fresh entry would keep the cache over budget and the sweep would thrash"
    )]
    TranscodeCacheSingleEntryExceedsBudget { single_entry: usize, max_bytes: u64 },
}

/// Validate `[transcode_cache]`. The sweep is already structurally incapable of deleting files
/// outside its own filename grammar, but these checks fail fast on configs that would footgun the
/// operator: an empty/root cache dir, a zero sweep interval (busy-loop), or a per-entry cap that
/// exceeds the total budget (every fresh entry keeps the cache over budget → sweep thrash). A
/// disabled cache is never installed, so nothing to validate.
fn validate_transcode_cache_config(
    cache: &TranscodeCacheConfig,
) -> Result<(), BridgeConfigDocumentError> {
    if !cache.enabled {
        return Ok(());
    }
    let dir = cache.dir.as_os_str().to_string_lossy();
    if dir.trim().is_empty() {
        return Err(BridgeConfigDocumentError::EmptyTranscodeCacheDir);
    }
    // `Path::parent()` is `None` only for a filesystem root (`/`, `C:\`); a relative single-segment
    // dir like the default keeps a `Some("")` parent, so this rejects only genuine roots.
    if cache.dir.parent().is_none() {
        return Err(BridgeConfigDocumentError::TranscodeCacheDirIsRoot(
            dir.into_owned(),
        ));
    }
    if cache.single_entry_max_bytes == 0 {
        return Err(BridgeConfigDocumentError::ZeroTranscodeCacheSingleEntryMaxBytes);
    }
    // `max_bytes == 0` means "no eviction" (the sweep loop is never spawned), so a zero interval there
    // is moot and the per-entry/budget relation does not apply.
    if cache.max_bytes > 0 {
        if cache.sweep_interval.is_zero() {
            return Err(BridgeConfigDocumentError::ZeroTranscodeCacheSweepInterval);
        }
        if cache.single_entry_max_bytes as u64 > cache.max_bytes {
            return Err(
                BridgeConfigDocumentError::TranscodeCacheSingleEntryExceedsBudget {
                    single_entry: cache.single_entry_max_bytes,
                    max_bytes: cache.max_bytes,
                },
            );
        }
    }
    Ok(())
}

fn validate_store_config(store: &SqliteStoreConfig) -> Result<(), BridgeRuntimeConfigError> {
    if store.database_url.trim().is_empty() {
        return Err(BridgeRuntimeConfigError::EmptyStoreDatabaseUrl);
    }
    if store.max_connections == 0 {
        return Err(BridgeRuntimeConfigError::ZeroSqliteMaxConnections);
    }
    if store.busy_timeout.is_zero() {
        return Err(BridgeRuntimeConfigError::ZeroSqliteBusyTimeout);
    }

    SqliteConnectOptions::from_str(&store.database_url)
        .map_err(|error| BridgeRuntimeConfigError::InvalidStoreDatabaseUrl(error.to_string()))?;

    Ok(())
}

fn validate_http_config(http: &BridgeHttpConfig) -> Result<(), BridgeRuntimeConfigError> {
    if http.bind_addr.port() == 0 {
        return Err(BridgeRuntimeConfigError::ZeroHttpBindPort);
    }
    if matches!(&http.onebot.bearer_token, Some(token) if token.trim().is_empty()) {
        return Err(BridgeRuntimeConfigError::BlankOneBotBearerToken);
    }
    if http.onebot.call_timeout.is_zero() {
        return Err(BridgeRuntimeConfigError::ZeroOneBotCallTimeout);
    }

    Ok(())
}

fn validate_endpoint_refresh_config(
    refresh: &EndpointRefreshConfig,
) -> Result<(), BridgeRuntimeConfigError> {
    if refresh.avatar_limit == 0 {
        return Err(BridgeRuntimeConfigError::ZeroEndpointAvatarRefreshLimit);
    }
    if refresh.avatar_max_concurrent_downloads == 0 {
        return Err(BridgeRuntimeConfigError::ZeroAvatarRefreshConcurrency);
    }
    if refresh.avatar_max_bytes == 0 {
        return Err(BridgeRuntimeConfigError::ZeroAvatarMaxBytes);
    }

    Ok(())
}

fn validate_management_target(
    target: &TelegramDeliveryTarget,
) -> Result<(), BridgeRuntimeConfigError> {
    if target.chat_id == 0 {
        return Err(BridgeRuntimeConfigError::InvalidManagementChatId);
    }
    if matches!(target.topic_id, Some(topic_id) if topic_id <= 0) {
        return Err(BridgeRuntimeConfigError::InvalidManagementTopicId);
    }

    Ok(())
}

fn parse_journal_mode(value: &str) -> Result<Option<SqliteJournalMode>, BridgeConfigDocumentError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "default" | "none" => Ok(None),
        _ => value
            .parse::<SqliteJournalMode>()
            .map(Some)
            .map_err(|_| BridgeConfigDocumentError::InvalidSqliteJournalMode(value.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        BridgeConfigDocument, BridgeConfigDocumentError, BridgeRuntimeConfig,
        BridgeRuntimeConfigError, DEFAULT_TELEGRAM_SESSION_PATH,
        DEFAULT_TELEGRAM_UPDATE_QUEUE_LIMIT, EndpointRefreshConfig,
    };
    use crate::app::{BridgeHttpConfig, DiagnosticsConfig, LogRotation};
    use crate::domain::TelegramDeliveryTarget;
    use crate::services::{SsrfPolicy, TelegramMediaEnricherOptions};
    use crate::store::SqliteStoreConfig;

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

    #[test]
    fn runtime_config_requires_management_target() {
        let config = BridgeRuntimeConfig::new(
            SqliteStoreConfig::in_memory(),
            BridgeHttpConfig::localhost(8080),
        );

        assert_eq!(
            config.validate(),
            Err(BridgeRuntimeConfigError::MissingManagementTarget)
        );
    }

    #[test]
    fn runtime_config_validation_keeps_startup_values() {
        let config = BridgeRuntimeConfig::new(
            SqliteStoreConfig::in_memory(),
            BridgeHttpConfig::localhost(8080),
        )
        .with_management_target(TelegramDeliveryTarget {
            chat_id: -100,
            topic_id: Some(7),
        });

        let validated = config.validate().unwrap();

        assert_eq!(validated.store.database_url, "sqlite::memory:");
        assert_eq!(
            validated.http.bind_addr,
            BridgeHttpConfig::localhost(8080).bind_addr
        );
        assert_eq!(validated.endpoint_refresh, EndpointRefreshConfig::default());
        assert_eq!(
            validated.management_target,
            TelegramDeliveryTarget {
                chat_id: -100,
                topic_id: Some(7),
            }
        );
    }

    #[test]
    fn http_config_rejects_too_small_outbound_wire_frame() {
        let toml = format!("{MINIMAL_TOML}\n[http.onebot]\noutbound_max_wire_frame_bytes = 1\n");
        let rejected = BridgeConfigDocument::from_toml_str(&toml)
            .unwrap()
            .into_loaded_config();
        assert!(matches!(
            rejected,
            Err(BridgeConfigDocumentError::InvalidOneBotOutboundWireFrame)
        ));
    }

    #[test]
    fn http_config_rejects_too_large_outbound_wire_frame() {
        let toml =
            format!("{MINIMAL_TOML}\n[http.onebot]\noutbound_max_wire_frame_bytes = 4294967296\n");
        let rejected = BridgeConfigDocument::from_toml_str(&toml)
            .unwrap()
            .into_loaded_config();
        assert!(matches!(
            rejected,
            Err(BridgeConfigDocumentError::InvalidOneBotOutboundWireFrame)
        ));
    }

    #[test]
    fn http_config_applies_ws_limit_overrides_and_rejects_invalid() {
        let with_onebot = |body: &str| format!("{MINIMAL_TOML}\n[http.onebot]\n{body}");

        // Defaults when the section/keys are absent.
        let default_loaded = BridgeConfigDocument::from_toml_str(MINIMAL_TOML)
            .unwrap()
            .into_loaded_config()
            .unwrap();
        assert_eq!(
            default_loaded.runtime.http.onebot.ws_limits,
            crate::adapters::onebot::OneBotWsLimits::default()
        );

        // Overrides applied.
        let loaded = BridgeConfigDocument::from_toml_str(&with_onebot(
            "ws_max_message_bytes = 134217728\nws_max_frame_bytes = 33554432",
        ))
        .unwrap()
        .into_loaded_config()
        .unwrap();
        assert_eq!(
            loaded.runtime.http.onebot.ws_limits.max_message_bytes,
            134217728
        );
        assert_eq!(
            loaded.runtime.http.onebot.ws_limits.max_frame_bytes,
            33554432
        );

        // media_max_download_bytes: default when absent, overridable, rejected at 0.
        assert_eq!(
            default_loaded.runtime.http.onebot.media_max_download_bytes,
            crate::adapters::onebot::DEFAULT_ONEBOT_MEDIA_MAX_DOWNLOAD_BYTES
        );
        let media = BridgeConfigDocument::from_toml_str(&with_onebot(
            "media_max_download_bytes = 200000000",
        ))
        .unwrap()
        .into_loaded_config()
        .unwrap();
        assert_eq!(
            media.runtime.http.onebot.media_max_download_bytes,
            200000000
        );
        assert!(matches!(
            BridgeConfigDocument::from_toml_str(&with_onebot("media_max_download_bytes = 0"))
                .unwrap()
                .into_loaded_config(),
            Err(BridgeConfigDocumentError::InvalidOneBotMediaDownloadCap)
        ));

        // Zero is rejected.
        assert!(matches!(
            BridgeConfigDocument::from_toml_str(&with_onebot("ws_max_message_bytes = 0"))
                .unwrap()
                .into_loaded_config(),
            Err(BridgeConfigDocumentError::InvalidOneBotWsLimit(_))
        ));

        // A frame cap larger than the message cap is rejected (a frame could never assemble).
        assert!(matches!(
            BridgeConfigDocument::from_toml_str(&with_onebot(
                "ws_max_message_bytes = 1000\nws_max_frame_bytes = 2000"
            ))
            .unwrap()
            .into_loaded_config(),
            Err(BridgeConfigDocumentError::InvalidOneBotWsLimit(_))
        ));
    }

    #[test]
    fn http_config_applies_media_not_ready_wait_override_and_rejects_zero() {
        let with_onebot = |body: &str| format!("{MINIMAL_TOML}\n[http.onebot]\n{body}");

        // Default when absent: the adapter-level 60s budget.
        let default_loaded = BridgeConfigDocument::from_toml_str(MINIMAL_TOML)
            .unwrap()
            .into_loaded_config()
            .unwrap();
        assert_eq!(
            default_loaded.runtime.http.onebot.media_not_ready_max_wait,
            crate::adapters::onebot::DEFAULT_ONEBOT_MEDIA_NOT_READY_MAX_WAIT
        );
        assert_eq!(
            default_loaded.runtime.http.onebot.media_not_ready_max_wait,
            std::time::Duration::from_secs(60)
        );

        // Override applied.
        let loaded = BridgeConfigDocument::from_toml_str(&with_onebot(
            "media_not_ready_max_wait_secs = 120",
        ))
        .unwrap()
        .into_loaded_config()
        .unwrap();
        assert_eq!(
            loaded.runtime.http.onebot.media_not_ready_max_wait,
            std::time::Duration::from_secs(120)
        );

        // Zero is rejected: a zero budget would fail every still-caching file on first sight.
        assert!(matches!(
            BridgeConfigDocument::from_toml_str(&with_onebot("media_not_ready_max_wait_secs = 0"))
                .unwrap()
                .into_loaded_config(),
            Err(BridgeConfigDocumentError::InvalidOneBotMediaNotReadyMaxWait)
        ));

        // The sanity ceiling holds at exactly one hour and rejects past it: the downloader
        // pre-expands the budget into a delay table at startup, so an absurd value would turn
        // config loading itself into the hang.
        let ceiling = BridgeConfigDocument::from_toml_str(&with_onebot(
            "media_not_ready_max_wait_secs = 3600",
        ))
        .unwrap()
        .into_loaded_config()
        .unwrap();
        assert_eq!(
            ceiling.runtime.http.onebot.media_not_ready_max_wait,
            std::time::Duration::from_secs(3600)
        );
        assert!(matches!(
            BridgeConfigDocument::from_toml_str(&with_onebot(
                "media_not_ready_max_wait_secs = 3601"
            ))
            .unwrap()
            .into_loaded_config(),
            Err(BridgeConfigDocumentError::InvalidOneBotMediaNotReadyMaxWait)
        ));
    }

    #[test]
    fn runtime_config_rejects_invalid_endpoint_refresh_settings() {
        let cases = [
            (
                EndpointRefreshConfig {
                    avatar_limit: 0,
                    ..EndpointRefreshConfig::default()
                },
                BridgeRuntimeConfigError::ZeroEndpointAvatarRefreshLimit,
            ),
            (
                EndpointRefreshConfig {
                    avatar_max_concurrent_downloads: 0,
                    ..EndpointRefreshConfig::default()
                },
                BridgeRuntimeConfigError::ZeroAvatarRefreshConcurrency,
            ),
            (
                EndpointRefreshConfig {
                    avatar_max_bytes: 0,
                    ..EndpointRefreshConfig::default()
                },
                BridgeRuntimeConfigError::ZeroAvatarMaxBytes,
            ),
        ];

        for (refresh, expected) in cases {
            let result = BridgeRuntimeConfig::new(
                SqliteStoreConfig::in_memory(),
                BridgeHttpConfig::localhost(8080),
            )
            .with_endpoint_refresh(refresh)
            .with_management_target(TelegramDeliveryTarget {
                chat_id: -100,
                topic_id: None,
            })
            .validate();

            assert_eq!(result, Err(expected));
        }
    }

    #[test]
    fn runtime_config_rejects_invalid_store_settings() {
        let cases = [
            (
                SqliteStoreConfig::new("   "),
                BridgeRuntimeConfigError::EmptyStoreDatabaseUrl,
            ),
            (
                SqliteStoreConfig::in_memory().with_max_connections(0),
                BridgeRuntimeConfigError::ZeroSqliteMaxConnections,
            ),
            (
                SqliteStoreConfig::in_memory().with_busy_timeout(Duration::ZERO),
                BridgeRuntimeConfigError::ZeroSqliteBusyTimeout,
            ),
        ];

        for (store, expected) in cases {
            let result = BridgeRuntimeConfig::new(store, BridgeHttpConfig::localhost(8080))
                .with_management_target(TelegramDeliveryTarget {
                    chat_id: -100,
                    topic_id: None,
                })
                .validate();

            assert_eq!(result, Err(expected));
        }
    }

    #[test]
    fn runtime_config_rejects_invalid_http_settings() {
        let cases = [
            (
                BridgeHttpConfig::localhost(0),
                BridgeRuntimeConfigError::ZeroHttpBindPort,
            ),
            (
                BridgeHttpConfig::localhost(8080).with_onebot_bearer_token("  "),
                BridgeRuntimeConfigError::BlankOneBotBearerToken,
            ),
            (
                BridgeHttpConfig::localhost(8080).with_onebot_call_timeout(Duration::ZERO),
                BridgeRuntimeConfigError::ZeroOneBotCallTimeout,
            ),
        ];

        for (http, expected) in cases {
            let result = BridgeRuntimeConfig::new(SqliteStoreConfig::in_memory(), http)
                .with_management_target(TelegramDeliveryTarget {
                    chat_id: -100,
                    topic_id: None,
                })
                .validate();

            assert_eq!(result, Err(expected));
        }
    }

    #[test]
    fn runtime_config_rejects_invalid_management_target_values() {
        let cases = [
            (
                TelegramDeliveryTarget {
                    chat_id: 0,
                    topic_id: None,
                },
                BridgeRuntimeConfigError::InvalidManagementChatId,
            ),
            (
                TelegramDeliveryTarget {
                    chat_id: -100,
                    topic_id: Some(0),
                },
                BridgeRuntimeConfigError::InvalidManagementTopicId,
            ),
        ];

        for (target, expected) in cases {
            let result = BridgeRuntimeConfig::new(
                SqliteStoreConfig::in_memory(),
                BridgeHttpConfig::localhost(8080),
            )
            .with_management_target(target)
            .validate();

            assert_eq!(result, Err(expected));
        }
    }

    #[test]
    fn config_document_loads_minimal_toml_with_defaults() {
        let loaded = BridgeConfigDocument::from_toml_str(MINIMAL_TOML)
            .unwrap()
            .into_loaded_config()
            .unwrap();

        assert_eq!(loaded.runtime.store.database_url, "sqlite::memory:");
        assert_eq!(
            loaded.runtime.http.bind_addr,
            BridgeHttpConfig::localhost(8080).bind_addr
        );
        assert_eq!(loaded.runtime.management_target.chat_id, -100);
        assert_eq!(loaded.runtime.management_target.topic_id, None);
        assert_eq!(loaded.telegram_client.admin_id, 42);
        assert_eq!(loaded.telegram_client.api_id, 12345);
        assert_eq!(loaded.telegram_client.api_hash, "api-hash");
        assert_eq!(loaded.telegram_client.bot_token, "123:token");
        assert_eq!(loaded.telegram_client.bot_username, None);
        assert_eq!(
            loaded.telegram_client.session_path,
            std::path::PathBuf::from(DEFAULT_TELEGRAM_SESSION_PATH)
        );
        assert!(loaded.telegram_client.catch_up);
        assert_eq!(
            loaded.telegram_client.update_queue_limit,
            Some(DEFAULT_TELEGRAM_UPDATE_QUEUE_LIMIT)
        );
        assert_eq!(
            loaded.telegram_media,
            TelegramMediaEnricherOptions::default()
        );
        assert_eq!(
            loaded.runtime.endpoint_refresh,
            EndpointRefreshConfig::default()
        );
        assert_eq!(loaded.runtime.message_mapping_retention_days, None);
        assert_eq!(loaded.logging.level, "info");
        assert!(loaded.logging.stdout);
        assert!(!loaded.logging.file.enabled);
        assert_eq!(
            loaded.diagnostics,
            DiagnosticsConfig {
                log: true,
                telegram_notify: false,
            }
        );
    }

    #[test]
    fn config_document_maps_optional_store_http_and_logging_values() {
        let loaded = BridgeConfigDocument::from_toml_str(
            r#"
            [store]
            database_url = "sqlite://teleporter.db"
            max_connections = 3
            busy_timeout_secs = 12
            create_if_missing = false
            journal_mode = "default"

            [http]
            bind_addr = "127.0.0.1:9090"

            [http.onebot]
            bearer_token = "secret"
            call_timeout_secs = 7

            [runtime]
            message_mapping_retention_days = 30

            [telegram.client]
            admin_id = 123456
            api_id = 54321
            api_hash = "custom-hash"
            bot_token = "456:custom-token"
            bot_username = "@teleporter_bot"
            session_path = "custom.session"
            catch_up = true
            update_queue_limit = 512

            [telegram.management]
            chat_id = -100123
            topic_id = 9

            [telegram.media]
            max_concurrent_downloads = 2
            request_interval_millis = 75
            max_download_bytes = 5242880

            [refresh]
            avatar_limit = 24
            avatar_max_concurrent_downloads = 2
            avatar_request_interval_millis = 250
            avatar_max_bytes = 1024
            refresh_interval_minutes = 120
            chat_lookup_throttle_minutes = 30
            startup_refresh_delay_seconds = 45

            [refresh.custom_emoji]
            enabled = true
            total_slots = 1000
            limit = 12
            sticker_emoji = "🙂"
            set_title_prefix = "TelePorter CE"

            [logging]
            level = "debug"
            stdout = false

            [logging.file]
            enabled = true
            directory = "teleporter-logs"
            rotation = "size"
            size_bytes = 4096
            keep_files = 4

            [diagnostics]
            log = false
            telegram_notify = true

            [telemetry]
            trace_timing = true
            trace_timing_slow_ms = 250
            "#,
        )
        .unwrap()
        .into_loaded_config()
        .unwrap();

        assert_eq!(loaded.runtime.store.database_url, "sqlite://teleporter.db");
        assert_eq!(loaded.runtime.store.max_connections, 3);
        assert_eq!(loaded.runtime.store.busy_timeout, Duration::from_secs(12));
        assert!(!loaded.runtime.store.create_if_missing);
        assert_eq!(loaded.runtime.store.journal_mode, None);
        assert_eq!(loaded.runtime.http.bind_addr.to_string(), "127.0.0.1:9090");
        assert_eq!(
            loaded.runtime.http.onebot.bearer_token.as_deref(),
            Some("secret")
        );
        assert_eq!(
            loaded.runtime.http.onebot.call_timeout,
            Duration::from_secs(7)
        );
        assert_eq!(loaded.telegram_client.admin_id, 123456);
        assert_eq!(loaded.telegram_client.api_id, 54321);
        assert_eq!(loaded.telegram_client.api_hash, "custom-hash");
        assert_eq!(loaded.telegram_client.bot_token, "456:custom-token");
        assert_eq!(
            loaded.telegram_client.bot_username.as_deref(),
            Some("teleporter_bot")
        );
        assert_eq!(
            loaded.telegram_client.session_path,
            std::path::PathBuf::from("custom.session")
        );
        assert!(loaded.telegram_client.catch_up);
        assert_eq!(loaded.telegram_client.update_queue_limit, Some(512));
        assert_eq!(
            loaded.telegram_media,
            TelegramMediaEnricherOptions::new(2, Duration::from_millis(75), 5_242_880).unwrap()
        );
        assert_eq!(loaded.runtime.management_target.topic_id, Some(9));
        assert_eq!(loaded.runtime.message_mapping_retention_days, Some(30));
        assert_eq!(
            loaded.runtime.endpoint_refresh,
            EndpointRefreshConfig {
                avatar_limit: 24,
                avatar_max_concurrent_downloads: 2,
                avatar_request_interval: Duration::from_millis(250),
                avatar_max_bytes: 1024,
                ssrf_policy: SsrfPolicy::blocking_all(),
                custom_emoji: loaded.runtime.endpoint_refresh.custom_emoji.clone(),
                refresh_interval: Some(Duration::from_secs(120 * 60)),
                chat_lookup_throttle: Duration::from_secs(30 * 60),
                startup_refresh_delay: Duration::from_secs(45),
            }
        );
        let custom_emoji = loaded
            .runtime
            .endpoint_refresh
            .custom_emoji
            .as_ref()
            .unwrap();
        assert_eq!(custom_emoji.options.bot_username, "teleporter_bot");
        assert_eq!(custom_emoji.options.total_slots, 1000);
        assert_eq!(custom_emoji.options.limit, 12);
        assert_eq!(custom_emoji.sticker_emoji, "🙂");
        assert_eq!(
            custom_emoji.set_title_prefix.as_deref(),
            Some("TelePorter CE")
        );
        assert_eq!(loaded.logging.level, "debug");
        assert!(!loaded.logging.stdout);
        assert!(loaded.logging.file.enabled);
        assert_eq!(
            loaded.logging.file.directory,
            std::path::PathBuf::from("teleporter-logs")
        );
        assert_eq!(loaded.logging.file.rotation, LogRotation::SizeBytes(4096));
        assert_eq!(loaded.logging.file.keep_files, 4);
        assert_eq!(
            loaded.diagnostics,
            DiagnosticsConfig {
                log: false,
                telegram_notify: true,
            }
        );
        assert_eq!(
            loaded.telemetry,
            crate::app::config_services::TelemetryConfig {
                trace_timing: true,
                trace_timing_slow_ms: Some(250),
            }
        );
    }

    #[test]
    fn telemetry_defaults_to_off_when_table_absent() {
        // No `[telemetry]` table -> trace timing disabled (a no-op), preserving byte-identical logs.
        let loaded = BridgeConfigDocument::from_toml_str(MINIMAL_TOML)
            .unwrap()
            .into_loaded_config()
            .unwrap();
        assert_eq!(
            loaded.telemetry,
            crate::app::config_services::TelemetryConfig::default()
        );
        assert!(!loaded.telemetry.trace_timing);
        assert_eq!(loaded.telemetry.trace_timing_slow_ms, None);
    }

    #[test]
    fn config_document_surfaces_parse_and_validation_errors() {
        let invalid_bind = BridgeConfigDocument::from_toml_str(
            r#"
            [store]
            database_url = "sqlite::memory:"

            [http]
            bind_addr = "localhost"

            [telegram.client]
            admin_id = 42
            api_id = 12345
            api_hash = "api-hash"
            bot_token = "123:token"

            [telegram.management]
            chat_id = -100
            "#,
        )
        .unwrap()
        .into_loaded_config();

        assert!(matches!(
            invalid_bind,
            Err(BridgeConfigDocumentError::InvalidHttpBindAddr(_))
        ));

        let zero_port = BridgeConfigDocument::from_toml_str(
            r#"
            [store]
            database_url = "sqlite::memory:"

            [http]
            bind_addr = "127.0.0.1:0"

            [telegram.client]
            admin_id = 42
            api_id = 12345
            api_hash = "api-hash"
            bot_token = "123:token"

            [telegram.management]
            chat_id = -100
            "#,
        )
        .unwrap()
        .into_loaded_config();

        assert!(matches!(
            zero_port,
            Err(BridgeConfigDocumentError::Runtime(
                BridgeRuntimeConfigError::ZeroHttpBindPort
            ))
        ));
    }

    #[test]
    fn config_document_rejects_zero_message_mapping_retention_days() {
        let rejected = BridgeConfigDocument::from_toml_str(
            r#"
            [store]
            database_url = "sqlite::memory:"

            [http]
            bind_addr = "127.0.0.1:8080"

            [runtime]
            message_mapping_retention_days = 0

            [telegram.client]
            admin_id = 42
            api_id = 12345
            api_hash = "api-hash"
            bot_token = "123:token"

            [telegram.management]
            chat_id = -100
            "#,
        )
        .unwrap()
        .into_loaded_config();

        assert!(matches!(
            rejected,
            Err(BridgeConfigDocumentError::Runtime(
                BridgeRuntimeConfigError::ZeroMessageMappingRetentionDays
            ))
        ));
    }

    #[test]
    fn telegram_download_default_matches_onebot_inline_raw_cap() {
        assert_eq!(
            crate::services::DEFAULT_TELEGRAM_MEDIA_MAX_DOWNLOAD_BYTES,
            crate::adapters::onebot::endpoint::ONEBOT_MAX_INLINE_RAW_BYTES,
        );
        assert_eq!(
            crate::delivery::onebot::size_unknown_media_baseline_reservation(
                crate::adapters::onebot::endpoint::ONEBOT_MAX_INLINE_RAW_BYTES,
            ),
            crate::adapters::onebot::endpoint::onebot_inline_resident_bytes(
                crate::adapters::onebot::endpoint::ONEBOT_MAX_INLINE_RAW_BYTES,
            ),
        );
    }

    #[test]
    fn outbound_wire_frame_override_derives_download_default() {
        let loaded = BridgeConfigDocument::from_toml_str(
            r#"
            [store]
            database_url = "sqlite::memory:"

            [http]
            bind_addr = "127.0.0.1:8080"

            [http.onebot]
            outbound_max_wire_frame_bytes = 134217728

            [telegram.client]
            admin_id = 42
            api_id = 12345
            api_hash = "api-hash"
            bot_token = "123:token"

            [telegram.management]
            chat_id = -100
            "#,
        )
        .unwrap()
        .into_loaded_config()
        .unwrap();
        let budget = crate::adapters::onebot::OneBotOutboundWireBudget::new(134217728).unwrap();
        assert_eq!(loaded.runtime.http.onebot.outbound_wire_budget, budget);
        assert_eq!(
            loaded.telegram_media.max_download_bytes(),
            budget.max_inline_raw_bytes()
        );
    }

    #[test]
    fn raised_wire_frame_grows_resident_pool_so_startup_succeeds() {
        // A 256 MiB frame implies ~192 MiB raw / ~448 MiB item resident — larger than the 256 MiB
        // floor. The pool must grow to 2× item resident or default download would fail startup.
        let loaded = BridgeConfigDocument::from_toml_str(
            r#"
            [store]
            database_url = "sqlite::memory:"

            [http]
            bind_addr = "127.0.0.1:8080"

            [http.onebot]
            outbound_max_wire_frame_bytes = 268435456

            [telegram.client]
            admin_id = 42
            api_id = 12345
            api_hash = "api-hash"
            bot_token = "123:token"

            [telegram.management]
            chat_id = -100
            "#,
        )
        .unwrap()
        .into_loaded_config()
        .unwrap();
        let budget = crate::adapters::onebot::OneBotOutboundWireBudget::new(268435456).unwrap();
        assert_eq!(
            loaded.telegram_media.max_download_bytes(),
            budget.max_inline_raw_bytes()
        );
        assert_eq!(
            budget.endpoint_byte_budget(),
            budget.item_resident_bytes().saturating_mul(2)
        );
        assert!(
            budget.endpoint_byte_budget()
                > crate::adapters::onebot::endpoint::ONEBOT_ENDPOINT_BYTE_BUDGET
        );
    }

    #[test]
    fn config_document_rejects_media_cap_above_inline_raw() {
        // The default 64 MiB *download* cap used to exceed what the 64 MiB *wire frame* can hold
        // after base64 (~48 MiB raw). Raising max_download_bytes above the derived inline raw
        // cap cannot send larger files to OneBot.
        let rejected = BridgeConfigDocument::from_toml_str(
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

            [telegram.media]
            max_download_bytes = 67108864

            [telegram.management]
            chat_id = -100
            "#,
        )
        .unwrap()
        .into_loaded_config();

        assert!(matches!(
            rejected,
            Err(BridgeConfigDocumentError::MediaDownloadCapExceedsInlineRaw { .. })
        ));

        // Under the inline raw cap (~48 MiB) is accepted; the resident-budget guard still
        // applies but cannot fire for a cap this small against the 256 MiB pool.
        let accepted = BridgeConfigDocument::from_toml_str(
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

            [telegram.media]
            max_download_bytes = 41943040

            [telegram.management]
            chat_id = -100
            "#,
        )
        .unwrap()
        .into_loaded_config();

        assert!(accepted.is_ok());
    }

    fn load_with_transcode_cache(body: &str) -> Result<(), BridgeConfigDocumentError> {
        let toml = format!("{MINIMAL_TOML}\n[transcode_cache]\n{body}");
        BridgeConfigDocument::from_toml_str(&toml)
            .unwrap()
            .into_loaded_config()
            .map(|_| ())
    }

    #[test]
    fn transcode_cache_defaults_load() {
        assert!(load_with_transcode_cache("").is_ok());
    }

    #[test]
    fn transcode_cache_rejects_zero_sweep_interval_when_bounded() {
        assert!(matches!(
            load_with_transcode_cache("max_bytes = 1048576\nsweep_interval_secs = 0"),
            Err(BridgeConfigDocumentError::ZeroTranscodeCacheSweepInterval)
        ));
    }

    #[test]
    fn transcode_cache_allows_zero_sweep_interval_when_unbounded() {
        // max_bytes = 0 never spawns the sweep loop, so a zero interval is moot, not a busy-loop.
        assert!(load_with_transcode_cache("max_bytes = 0\nsweep_interval_secs = 0").is_ok());
    }

    #[test]
    fn transcode_cache_rejects_single_entry_exceeding_budget() {
        assert!(matches!(
            load_with_transcode_cache("max_bytes = 1024\nsingle_entry_max_bytes = 2048"),
            Err(
                BridgeConfigDocumentError::TranscodeCacheSingleEntryExceedsBudget {
                    single_entry: 2048,
                    max_bytes: 1024
                }
            )
        ));
    }

    #[test]
    fn transcode_cache_rejects_zero_single_entry_cap() {
        assert!(matches!(
            load_with_transcode_cache("single_entry_max_bytes = 0"),
            Err(BridgeConfigDocumentError::ZeroTranscodeCacheSingleEntryMaxBytes)
        ));
    }

    #[test]
    fn transcode_cache_rejects_empty_and_root_dir() {
        assert!(matches!(
            load_with_transcode_cache("dir = \"\""),
            Err(BridgeConfigDocumentError::EmptyTranscodeCacheDir)
        ));
        assert!(matches!(
            load_with_transcode_cache("dir = \"/\""),
            Err(BridgeConfigDocumentError::TranscodeCacheDirIsRoot(_))
        ));
    }

    #[test]
    fn transcode_cache_disabled_skips_all_validation() {
        // Disabled => never installed, so otherwise-bogus values must still load.
        assert!(
            load_with_transcode_cache(
                "enabled = false\ndir = \"/\"\nmax_bytes = 1\nsingle_entry_max_bytes = 999"
            )
            .is_ok()
        );
    }
}
