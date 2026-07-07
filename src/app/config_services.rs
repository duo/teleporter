use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ipnet::IpNet;
use serde::Deserialize;

use crate::app::config::{
    BridgeConfigDocumentError, EndpointCustomEmojiRefreshConfig, EndpointRefreshConfig,
};
use crate::app::{DiagnosticsConfig, LogRotation, LoggingConfig, LoggingFileConfig};
use crate::services::{CustomEmojiRefreshOptions, DEFAULT_CUSTOM_EMOJI_REFRESH_LIMIT, SsrfPolicy};

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EndpointRefreshConfigDocument {
    pub avatar_limit: Option<u64>,
    pub avatar_max_concurrent_downloads: Option<usize>,
    pub avatar_request_interval_millis: Option<u64>,
    pub avatar_max_bytes: Option<usize>,
    pub avatar_block_private_hosts: Option<bool>,
    /// Additive CIDR allowlist for the SSRF guard: addresses inside these ranges are permitted even
    /// when they fall in an otherwise-blocked range (e.g. a router fake-ip range `198.18.0.0/15`).
    /// Governs BOTH avatar and OneBot media downloads. Ignored when
    /// `avatar_block_private_hosts = false`. Each entry must be a CIDR with a prefix; a malformed or
    /// bare-IP entry aborts startup.
    pub ssrf_allowed_cidrs: Option<Vec<String>>,
    /// Cadence (in minutes) for the periodic full refresh; `0` disables it. Omit to keep the
    /// default ([`crate::app::config::DEFAULT_ENDPOINT_REFRESH_INTERVAL`]).
    pub refresh_interval_minutes: Option<u64>,
    /// Minimum interval (in minutes) between message-triggered group profile lookups for the same
    /// group; `0` disables the throttle. Omit to keep the default
    /// ([`crate::services::DEFAULT_CHAT_PROFILE_LOOKUP_THROTTLE`]).
    pub chat_lookup_throttle_minutes: Option<u64>,
    /// Grace period (in seconds) before the per-(re)connect refresh starts, so catch-up message
    /// backlog drains first instead of contending with the bulk roster+avatar refresh. `0` refreshes
    /// immediately on connect. Omit to keep the default
    /// ([`crate::app::config::DEFAULT_ENDPOINT_STARTUP_REFRESH_DELAY`]).
    pub startup_refresh_delay_seconds: Option<u64>,
    pub custom_emoji: Option<EndpointCustomEmojiRefreshConfigDocument>,
}

impl EndpointRefreshConfigDocument {
    pub(crate) fn into_endpoint_refresh_config(
        self,
        default_bot_username: Option<&str>,
    ) -> Result<EndpointRefreshConfig, BridgeConfigDocumentError> {
        let mut config = EndpointRefreshConfig::default();

        if let Some(avatar_limit) = self.avatar_limit {
            config.avatar_limit = avatar_limit;
        }
        if let Some(max_concurrent_downloads) = self.avatar_max_concurrent_downloads {
            config.avatar_max_concurrent_downloads = max_concurrent_downloads;
        }
        if let Some(request_interval_millis) = self.avatar_request_interval_millis {
            config.avatar_request_interval = Duration::from_millis(request_interval_millis);
        }
        if let Some(max_bytes) = self.avatar_max_bytes {
            config.avatar_max_bytes = max_bytes;
        }
        // Build the SSRF policy from the master switch + the additive CIDR allowlist. Defaults
        // (block on, empty allowlist) reproduce `SsrfPolicy::blocking_all()` exactly. Each CIDR is
        // parsed fail-fast: a malformed or bare-IP entry aborts startup rather than silently
        // dropping a rule.
        let block_private_hosts = self.avatar_block_private_hosts.unwrap_or(true);
        let allow: Vec<IpNet> = match self.ssrf_allowed_cidrs {
            Some(cidrs) => cidrs
                .iter()
                .map(|raw| {
                    raw.trim().parse::<IpNet>().map_err(|error| {
                        BridgeConfigDocumentError::InvalidSsrfAllowedCidr {
                            value: raw.clone(),
                            message: error.to_string(),
                        }
                    })
                })
                .collect::<Result<_, _>>()?,
            None => Vec::new(),
        };
        config.ssrf_policy = SsrfPolicy::new(block_private_hosts, Arc::from(allow));
        if let Some(refresh_interval_minutes) = self.refresh_interval_minutes {
            // `0` disables the periodic refresh; the per-connect refresh still runs.
            config.refresh_interval = (refresh_interval_minutes > 0)
                .then(|| Duration::from_secs(refresh_interval_minutes * 60));
        }
        if let Some(chat_lookup_throttle_minutes) = self.chat_lookup_throttle_minutes {
            // `0` -> `Duration::ZERO`, which disables the throttle (every message may re-fetch).
            config.chat_lookup_throttle = Duration::from_secs(chat_lookup_throttle_minutes * 60);
        }
        if let Some(startup_refresh_delay_seconds) = self.startup_refresh_delay_seconds {
            // `0` -> `Duration::ZERO`, which refreshes immediately on connect (legacy behavior).
            config.startup_refresh_delay = Duration::from_secs(startup_refresh_delay_seconds);
        }
        if let Some(custom_emoji) = self.custom_emoji {
            config.custom_emoji =
                custom_emoji.into_custom_emoji_refresh_config(default_bot_username)?;
        }

        Ok(config)
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EndpointCustomEmojiRefreshConfigDocument {
    pub enabled: Option<bool>,
    pub bot_username: Option<String>,
    pub total_slots: Option<i64>,
    pub limit: Option<u64>,
    pub sticker_emoji: Option<String>,
    pub set_title_prefix: Option<String>,
}

/// Placeholder `bot_username` used to build the refresh options at config-parse time when no
/// explicit username is configured. It is always replaced at startup once the connected bot's real
/// username is resolved via `get_me` (see `resolve_custom_emoji_bot_username` in `main`); it only
/// has to be a syntactically valid set-name component so option construction can succeed early.
const AUTO_BOT_USERNAME_PLACEHOLDER: &str = "pending_autoresolve";

/// Default per-sticker emoji for the avatar-badge stickers when `sticker_emoji` is omitted. Must be
/// a real emoji — Telegram rejects a non-emoji (e.g. a Latin letter) with `STICKER_EMOJI_INVALID` —
/// and it matches the in-message fallback placeholder so a client that cannot render the custom
/// emoji shows the same glyph.
const DEFAULT_CUSTOM_EMOJI_STICKER_EMOJI: &str = "🙂";

impl EndpointCustomEmojiRefreshConfigDocument {
    fn into_custom_emoji_refresh_config(
        self,
        default_bot_username: Option<&str>,
    ) -> Result<Option<EndpointCustomEmojiRefreshConfig>, BridgeConfigDocumentError> {
        if !self.enabled.unwrap_or(false) {
            return Ok(None);
        }

        // `bot_username` is now optional: when omitted (and no Telegram client default), the real
        // value is resolved from the connected bot at startup. Telegram requires the sticker set
        // short name to end with `_by_<creating-bot-username>`, so a configured value that disagrees
        // with the connected bot is rejected (PACK_SHORT_NAME_INVALID); we therefore treat it as a
        // best-effort override rather than the source of truth. Strip a leading `@` for parity with
        // the Telegram client's `bot_username` parsing.
        let bot_username_override = self
            .bot_username
            .map(|value| value.trim().trim_start_matches('@').to_owned())
            .filter(|value| !value.is_empty())
            .or_else(|| default_bot_username.map(str::to_owned));
        let total_slots = self
            .total_slots
            .ok_or(BridgeConfigDocumentError::MissingCustomEmojiTotalSlots)?;
        let sticker_emoji = match self.sticker_emoji {
            Some(value) => {
                let value = value.trim().to_owned();
                if value.is_empty() {
                    return Err(BridgeConfigDocumentError::BlankCustomEmojiStickerEmoji);
                }
                // A pure-ASCII string (e.g. "T") is never an emoji and Telegram rejects it with
                // STICKER_EMOJI_INVALID; every emoji is non-ASCII, so catch the obvious mistake at
                // config load rather than failing live.
                if value.is_ascii() {
                    return Err(BridgeConfigDocumentError::CustomEmojiStickerEmojiNotEmoji(
                        value,
                    ));
                }
                value
            }
            None => DEFAULT_CUSTOM_EMOJI_STICKER_EMOJI.to_owned(),
        };
        let set_title_prefix = match self.set_title_prefix {
            Some(value) => {
                let value = value.trim().to_owned();
                if value.is_empty() {
                    return Err(BridgeConfigDocumentError::BlankCustomEmojiSetTitlePrefix);
                }
                Some(value)
            }
            None => None,
        };
        let options_bot_username = bot_username_override
            .clone()
            .unwrap_or_else(|| AUTO_BOT_USERNAME_PLACEHOLDER.to_owned());
        let mut options = CustomEmojiRefreshOptions::new(options_bot_username, total_slots)?;
        options = options.with_limit(self.limit.unwrap_or(DEFAULT_CUSTOM_EMOJI_REFRESH_LIMIT))?;

        Ok(Some(EndpointCustomEmojiRefreshConfig {
            options,
            sticker_emoji,
            set_title_prefix,
            bot_username_override,
        }))
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LoggingConfigDocument {
    pub level: Option<String>,
    pub stdout: Option<bool>,
    pub file: Option<LoggingFileConfigDocument>,
}

impl LoggingConfigDocument {
    pub(crate) fn into_logging_config(self) -> Result<LoggingConfig, BridgeConfigDocumentError> {
        let mut config = LoggingConfig::default();

        if let Some(level) = self.level {
            config.level = level;
        }
        if let Some(stdout) = self.stdout {
            config.stdout = stdout;
        }
        if let Some(file) = self.file {
            config.file = file.into_logging_file_config(config.file)?;
        }

        Ok(config)
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LoggingFileConfigDocument {
    pub enabled: Option<bool>,
    pub directory: Option<PathBuf>,
    pub rotation: Option<String>,
    pub size_bytes: Option<u64>,
    pub keep_files: Option<usize>,
}

impl LoggingFileConfigDocument {
    fn into_logging_file_config(
        self,
        mut config: LoggingFileConfig,
    ) -> Result<LoggingFileConfig, BridgeConfigDocumentError> {
        if let Some(enabled) = self.enabled {
            config.enabled = enabled;
        }
        if let Some(directory) = self.directory {
            config.directory = directory;
        }
        if let Some(keep_files) = self.keep_files {
            config.keep_files = keep_files;
        }
        config.rotation = parse_log_rotation(self.rotation.as_deref(), self.size_bytes)?;

        Ok(config)
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticsConfigDocument {
    pub log: Option<bool>,
    pub telegram_notify: Option<bool>,
}

impl DiagnosticsConfigDocument {
    pub(crate) fn into_diagnostics_config(self) -> DiagnosticsConfig {
        let mut config = DiagnosticsConfig::default();

        if let Some(log) = self.log {
            config.log = log;
        }
        if let Some(telegram_notify) = self.telegram_notify {
            config.telegram_notify = telegram_notify;
        }

        config
    }
}

/// Validated runtime form of the `[telemetry]` table, surfaced on `LoadedBridgeConfig` so startup
/// can call [`crate::services::StageTimingPolicy::install`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TelemetryConfig {
    /// Emit a per-message stage-timing line for both bridge directions. Default off (no-op).
    pub trace_timing: bool,
    /// When set, only messages whose total wall-clock is at least this many ms emit a line
    /// (slow-only mode). `None` emits every message when `trace_timing` is on.
    pub trace_timing_slow_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TelemetryConfigDocument {
    pub trace_timing: Option<bool>,
    pub trace_timing_slow_ms: Option<u64>,
}

impl TelemetryConfigDocument {
    pub(crate) fn into_telemetry_config(self) -> TelemetryConfig {
        TelemetryConfig {
            trace_timing: self.trace_timing.unwrap_or(false),
            trace_timing_slow_ms: self.trace_timing_slow_ms,
        }
    }
}

fn parse_log_rotation(
    rotation: Option<&str>,
    size_bytes: Option<u64>,
) -> Result<LogRotation, BridgeConfigDocumentError> {
    match rotation.map(|value| value.trim().to_ascii_lowercase()) {
        None => Ok(size_bytes.map_or(LogRotation::Daily, LogRotation::SizeBytes)),
        Some(rotation) if rotation == "daily" => {
            if size_bytes.is_some() {
                return Err(BridgeConfigDocumentError::UnexpectedLogRotationSize);
            }
            Ok(LogRotation::Daily)
        }
        Some(rotation) if rotation == "size" || rotation == "size_bytes" => {
            let size_bytes = size_bytes.ok_or(BridgeConfigDocumentError::MissingLogRotationSize)?;
            Ok(LogRotation::SizeBytes(size_bytes))
        }
        Some(rotation) => Err(BridgeConfigDocumentError::InvalidLogRotation(rotation)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::config::BridgeConfigDocument;

    #[test]
    fn endpoint_refresh_interval_and_throttle_parse_minutes_with_zero_handling() {
        use crate::app::config::DEFAULT_ENDPOINT_REFRESH_INTERVAL;
        use crate::services::DEFAULT_CHAT_PROFILE_LOOKUP_THROTTLE;

        // Omitted -> keep the default cadence + throttle.
        let default = EndpointRefreshConfigDocument::default()
            .into_endpoint_refresh_config(None)
            .unwrap();
        assert_eq!(
            default.refresh_interval,
            Some(DEFAULT_ENDPOINT_REFRESH_INTERVAL)
        );
        assert_eq!(
            default.chat_lookup_throttle,
            DEFAULT_CHAT_PROFILE_LOOKUP_THROTTLE
        );

        // Explicit minutes -> that cadence / throttle.
        let explicit = EndpointRefreshConfigDocument {
            refresh_interval_minutes: Some(90),
            chat_lookup_throttle_minutes: Some(15),
            ..EndpointRefreshConfigDocument::default()
        }
        .into_endpoint_refresh_config(None)
        .unwrap();
        assert_eq!(
            explicit.refresh_interval,
            Some(Duration::from_secs(90 * 60))
        );
        assert_eq!(explicit.chat_lookup_throttle, Duration::from_secs(15 * 60));

        // Zero -> periodic refresh disabled; throttle disabled (Duration::ZERO).
        let disabled = EndpointRefreshConfigDocument {
            refresh_interval_minutes: Some(0),
            chat_lookup_throttle_minutes: Some(0),
            ..EndpointRefreshConfigDocument::default()
        }
        .into_endpoint_refresh_config(None)
        .unwrap();
        assert_eq!(disabled.refresh_interval, None);
        assert_eq!(disabled.chat_lookup_throttle, Duration::ZERO);
    }

    #[test]
    fn ssrf_allowed_cidrs_parse_into_policy_or_fail_fast() {
        // Omitted -> blocking_all, identical to the legacy all-or-nothing default (zero regression).
        let default = EndpointRefreshConfigDocument::default()
            .into_endpoint_refresh_config(None)
            .unwrap();
        assert_eq!(default.ssrf_policy, SsrfPolicy::blocking_all());

        // A valid CIDR + block on -> the policy permits that range while still blocking others.
        let allow = EndpointRefreshConfigDocument {
            ssrf_allowed_cidrs: Some(vec!["198.18.0.0/15".to_owned()]),
            ..EndpointRefreshConfigDocument::default()
        }
        .into_endpoint_refresh_config(None)
        .unwrap();
        assert!(
            allow
                .ssrf_policy
                .is_ip_allowed(&"198.18.13.46".parse().unwrap())
        );
        assert!(
            !allow
                .ssrf_policy
                .is_ip_allowed(&"169.254.169.254".parse().unwrap())
        );

        // block_private_hosts = false -> screening disabled; the allowlist is irrelevant.
        let disabled = EndpointRefreshConfigDocument {
            avatar_block_private_hosts: Some(false),
            ..EndpointRefreshConfigDocument::default()
        }
        .into_endpoint_refresh_config(None)
        .unwrap();
        assert_eq!(disabled.ssrf_policy, SsrfPolicy::disabled());

        // Malformed / bare-IP (no prefix) entries fail fast, naming the offending entry.
        for bad in ["198.18.0.0", "garbage/15", "not-an-ip"] {
            let err = EndpointRefreshConfigDocument {
                ssrf_allowed_cidrs: Some(vec![bad.to_owned()]),
                ..EndpointRefreshConfigDocument::default()
            }
            .into_endpoint_refresh_config(None)
            .unwrap_err();
            assert!(
                err.to_string().contains(bad),
                "error should name the offending entry {bad}, got: {err}"
            );
        }
    }

    #[test]
    fn config_document_rejects_invalid_custom_emoji_refresh_settings() {
        let cases = [
            (
                r#"
                [refresh.custom_emoji]
                enabled = true
                bot_username = "teleporter_bot"
                sticker_emoji = "T"
                "#,
                "custom emoji refresh requires total_slots when enabled",
            ),
            (
                r#"
                [refresh.custom_emoji]
                enabled = true
                bot_username = "teleporter_bot"
                total_slots = 1000
                sticker_emoji = "   "
                "#,
                "custom emoji sticker emoji cannot be blank",
            ),
            (
                r#"
                [refresh.custom_emoji]
                enabled = true
                bot_username = "teleporter_bot"
                total_slots = 1000
                sticker_emoji = "T"
                "#,
                "must be an emoji",
            ),
            (
                r#"
                [refresh.custom_emoji]
                enabled = true
                bot_username = "teleporter-bot"
                total_slots = 1000
                sticker_emoji = "🙂"
                "#,
                "invalid custom emoji refresh config",
            ),
            (
                r#"
                [refresh.custom_emoji]
                enabled = true
                bot_username = "teleporter_bot"
                total_slots = 1000
                limit = 0
                sticker_emoji = "🙂"
                "#,
                "invalid custom emoji refresh config",
            ),
            (
                r#"
                [refresh.custom_emoji]
                enabled = true
                bot_username = "teleporter_bot"
                total_slots = 1000
                sticker_emoji = "🙂"
                set_title_prefix = "   "
                "#,
                "custom emoji set title prefix cannot be blank",
            ),
        ];

        for (custom_emoji_config, expected) in cases {
            let result = BridgeConfigDocument::from_toml_str(&format!(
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

                {custom_emoji_config}
                "#
            ))
            .unwrap()
            .into_loaded_config();

            let error = result.unwrap_err();
            assert!(
                error.to_string().contains(expected),
                "expected {expected:?}, got {error}"
            );
        }
    }

    #[test]
    fn custom_emoji_without_bot_username_defers_to_startup_resolution() {
        // No custom_emoji.bot_username AND no [telegram.client].bot_username: this is now valid —
        // the real username is resolved from the connected bot at startup. Parsing records no
        // override and builds the options with the placeholder so construction succeeds early.
        let loaded = BridgeConfigDocument::from_toml_str(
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

            [refresh.custom_emoji]
            enabled = true
            total_slots = 1000
            sticker_emoji = "🙂"
            "#,
        )
        .unwrap()
        .into_loaded_config()
        .unwrap();

        let custom_emoji = loaded
            .runtime
            .endpoint_refresh
            .custom_emoji
            .as_ref()
            .unwrap();
        assert_eq!(custom_emoji.bot_username_override, None);
        assert_eq!(
            custom_emoji.options.bot_username,
            super::AUTO_BOT_USERNAME_PLACEHOLDER
        );
    }

    #[test]
    fn config_document_rejects_incomplete_size_log_rotation() {
        let result = BridgeConfigDocument::from_toml_str(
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

            [logging.file]
            enabled = true
            rotation = "size"
            "#,
        )
        .unwrap()
        .into_loaded_config();

        assert!(matches!(
            result,
            Err(BridgeConfigDocumentError::MissingLogRotationSize)
        ));
    }
}
