use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;

use crate::app::config::{
    BridgeConfigDocumentError, DEFAULT_TELEGRAM_SESSION_PATH, DEFAULT_TELEGRAM_UPDATE_QUEUE_LIMIT,
};
use crate::domain::TelegramDeliveryTarget;
#[cfg(test)]
use crate::services::DEFAULT_TELEGRAM_MEDIA_MAX_DOWNLOAD_BYTES;
use crate::services::{
    DEFAULT_STICKER_GIF_FPS, DEFAULT_STICKER_GIF_MAX_SIDE, DEFAULT_TELEGRAM_MEDIA_CONCURRENCY,
    DEFAULT_TELEGRAM_MEDIA_DOWNLOAD_TIMEOUT, DEFAULT_TELEGRAM_MEDIA_REQUEST_INTERVAL,
    MAX_STICKER_GIF_SIDE, TelegramMediaEnricherOptions,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramClientConfig {
    pub admin_id: i64,
    pub api_id: i32,
    pub api_hash: String,
    pub bot_token: String,
    pub bot_username: Option<String>,
    pub session_path: PathBuf,
    pub catch_up: bool,
    pub update_queue_limit: Option<usize>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TelegramConfigDocument {
    pub client: TelegramClientConfigDocument,
    pub management: TelegramManagementConfigDocument,
    #[serde(default)]
    pub media: TelegramMediaConfigDocument,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TelegramClientConfigDocument {
    pub admin_id: i64,
    pub api_id: i32,
    pub api_hash: String,
    pub bot_token: String,
    pub bot_username: Option<String>,
    pub session_path: Option<PathBuf>,
    pub catch_up: Option<bool>,
    pub update_queue_limit: Option<usize>,
}

impl TelegramClientConfigDocument {
    pub(crate) fn into_client_config(
        self,
    ) -> Result<TelegramClientConfig, BridgeConfigDocumentError> {
        let config = TelegramClientConfig {
            admin_id: self.admin_id,
            api_id: self.api_id,
            api_hash: self.api_hash,
            bot_token: self.bot_token,
            bot_username: parse_optional_bot_username(self.bot_username)?,
            session_path: self
                .session_path
                .unwrap_or_else(|| PathBuf::from(DEFAULT_TELEGRAM_SESSION_PATH)),
            catch_up: self.catch_up.unwrap_or(true),
            update_queue_limit: Some(
                self.update_queue_limit
                    .unwrap_or(DEFAULT_TELEGRAM_UPDATE_QUEUE_LIMIT),
            ),
        };
        validate_telegram_client_config(&config)?;
        Ok(config)
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TelegramManagementConfigDocument {
    pub chat_id: i64,
    pub topic_id: Option<i32>,
}

impl TelegramManagementConfigDocument {
    pub(crate) fn into_delivery_target(self) -> TelegramDeliveryTarget {
        TelegramDeliveryTarget {
            chat_id: self.chat_id,
            topic_id: self.topic_id,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TelegramMediaConfigDocument {
    pub max_concurrent_downloads: Option<usize>,
    pub request_interval_millis: Option<u64>,
    pub max_download_bytes: Option<usize>,
    /// Wall-clock deadline (seconds) for a single Telegram media download. A hung download blocks
    /// every later message from the same chat until it elapses, so this bounds head-of-line stall.
    /// Default 45s; clamped to ≥ 1s.
    pub download_timeout_secs: Option<u64>,
    /// Max side (px) of the GIF an animated sticker (webm/tgs) is rendered to. Default 256.
    pub sticker_gif_max_side: Option<u32>,
    /// Frame rate of that GIF. Default 15.
    pub sticker_gif_fps: Option<u32>,
}

impl TelegramMediaConfigDocument {
    #[cfg(test)]
    pub(crate) fn into_media_config(
        self,
    ) -> Result<TelegramMediaEnricherOptions, BridgeConfigDocumentError> {
        self.into_media_config_with_download_default(DEFAULT_TELEGRAM_MEDIA_MAX_DOWNLOAD_BYTES)
    }

    pub(crate) fn into_media_config_with_download_default(
        self,
        default_download_bytes: usize,
    ) -> Result<TelegramMediaEnricherOptions, BridgeConfigDocumentError> {
        let request_interval = self
            .request_interval_millis
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_TELEGRAM_MEDIA_REQUEST_INTERVAL);
        // Fail fast on an oversized sticker GIF side: the animated-sticker render allocates
        // side²·4 bytes of RGBA, so a typo'd large value would OOM. `with_sticker_gif` also clamps,
        // but rejecting here makes the misconfiguration visible rather than silently shrinking it.
        let sticker_gif_max_side = self
            .sticker_gif_max_side
            .unwrap_or(DEFAULT_STICKER_GIF_MAX_SIDE);
        if sticker_gif_max_side > MAX_STICKER_GIF_SIDE {
            return Err(BridgeConfigDocumentError::StickerGifMaxSideTooLarge {
                value: sticker_gif_max_side,
                max: MAX_STICKER_GIF_SIDE,
            });
        }
        Ok(TelegramMediaEnricherOptions::new(
            self.max_concurrent_downloads
                .unwrap_or(DEFAULT_TELEGRAM_MEDIA_CONCURRENCY),
            request_interval,
            self.max_download_bytes.unwrap_or(default_download_bytes),
        )
        .map_err(BridgeConfigDocumentError::TelegramMedia)?
        .with_sticker_gif(
            sticker_gif_max_side,
            self.sticker_gif_fps.unwrap_or(DEFAULT_STICKER_GIF_FPS),
        )
        .with_download_timeout(
            self.download_timeout_secs
                .map(Duration::from_secs)
                .unwrap_or(DEFAULT_TELEGRAM_MEDIA_DOWNLOAD_TIMEOUT),
        ))
    }
}

fn validate_telegram_client_config(
    config: &TelegramClientConfig,
) -> Result<(), BridgeConfigDocumentError> {
    if config.admin_id == 0 {
        return Err(BridgeConfigDocumentError::InvalidTelegramAdminId);
    }
    if config.api_id <= 0 {
        return Err(BridgeConfigDocumentError::InvalidTelegramApiId);
    }
    if config.api_hash.trim().is_empty() {
        return Err(BridgeConfigDocumentError::BlankTelegramApiHash);
    }
    if config.bot_token.trim().is_empty() {
        return Err(BridgeConfigDocumentError::BlankTelegramBotToken);
    }
    if config
        .session_path
        .as_os_str()
        .to_string_lossy()
        .trim()
        .is_empty()
    {
        return Err(BridgeConfigDocumentError::BlankTelegramSessionPath);
    }
    if matches!(config.update_queue_limit, Some(0)) {
        return Err(BridgeConfigDocumentError::ZeroTelegramUpdateQueueLimit);
    }

    Ok(())
}

fn parse_optional_bot_username(
    username: Option<String>,
) -> Result<Option<String>, BridgeConfigDocumentError> {
    let Some(username) = username else {
        return Ok(None);
    };
    let username = username.trim().trim_start_matches('@').to_owned();
    if username.is_empty()
        || !username
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(BridgeConfigDocumentError::InvalidTelegramBotUsername(
            username,
        ));
    }

    Ok(Some(username))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::config::BridgeConfigDocument;

    #[test]
    fn config_document_rejects_invalid_telegram_client_settings() {
        let cases = [
            (
                r#"
                [telegram.client]
                admin_id = 0
                api_id = 12345
                api_hash = "api-hash"
                bot_token = "123:token"
                "#,
                BridgeConfigDocumentError::InvalidTelegramAdminId,
            ),
            (
                r#"
                [telegram.client]
                admin_id = 42
                api_id = 0
                api_hash = "api-hash"
                bot_token = "123:token"
                "#,
                BridgeConfigDocumentError::InvalidTelegramApiId,
            ),
            (
                r#"
                [telegram.client]
                admin_id = 42
                api_id = 12345
                api_hash = "  "
                bot_token = "123:token"
                "#,
                BridgeConfigDocumentError::BlankTelegramApiHash,
            ),
            (
                r#"
                [telegram.client]
                admin_id = 42
                api_id = 12345
                api_hash = "api-hash"
                bot_token = "  "
                "#,
                BridgeConfigDocumentError::BlankTelegramBotToken,
            ),
            (
                r#"
                [telegram.client]
                admin_id = 42
                api_id = 12345
                api_hash = "api-hash"
                bot_token = "123:token"
                bot_username = "teleporter-bot"
                "#,
                BridgeConfigDocumentError::InvalidTelegramBotUsername("teleporter-bot".to_owned()),
            ),
            (
                r#"
                [telegram.client]
                admin_id = 42
                api_id = 12345
                api_hash = "api-hash"
                bot_token = "123:token"
                session_path = "  "
                "#,
                BridgeConfigDocumentError::BlankTelegramSessionPath,
            ),
            (
                r#"
                [telegram.client]
                admin_id = 42
                api_id = 12345
                api_hash = "api-hash"
                bot_token = "123:token"
                update_queue_limit = 0
                "#,
                BridgeConfigDocumentError::ZeroTelegramUpdateQueueLimit,
            ),
        ];

        for (telegram_client, expected) in cases {
            let result = BridgeConfigDocument::from_toml_str(&format!(
                r#"
                [store]
                database_url = "sqlite::memory:"

                [http]
                bind_addr = "127.0.0.1:8080"

                {telegram_client}

                [telegram.management]
                chat_id = -100
                "#
            ))
            .unwrap()
            .into_loaded_config();

            match result {
                Err(error) => assert_eq!(error.to_string(), expected.to_string()),
                Ok(_) => panic!("invalid Telegram client config should fail"),
            }
        }
    }

    #[test]
    fn media_download_timeout_defaults_and_clamps() {
        // Unset -> the 45s default.
        let default = TelegramMediaConfigDocument::default()
            .into_media_config()
            .unwrap();
        assert_eq!(
            default.download_timeout(),
            DEFAULT_TELEGRAM_MEDIA_DOWNLOAD_TIMEOUT
        );

        // Explicit value honored.
        let explicit = TelegramMediaConfigDocument {
            download_timeout_secs: Some(20),
            ..Default::default()
        }
        .into_media_config()
        .unwrap();
        assert_eq!(explicit.download_timeout(), Duration::from_secs(20));

        // A misconfigured 0 clamps to >= 1s so it can't make every download fail instantly.
        let zero = TelegramMediaConfigDocument {
            download_timeout_secs: Some(0),
            ..Default::default()
        }
        .into_media_config()
        .unwrap();
        assert_eq!(zero.download_timeout(), Duration::from_secs(1));
    }

    #[test]
    fn config_document_rejects_invalid_telegram_media_settings() {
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

            [telegram.media]
            max_concurrent_downloads = 0
            "#,
        )
        .unwrap()
        .into_loaded_config();

        assert!(matches!(
            result,
            Err(BridgeConfigDocumentError::TelegramMedia(_))
        ));
    }

    #[test]
    fn config_document_rejects_zero_media_download_cap() {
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

            [telegram.media]
            max_download_bytes = 0
            "#,
        )
        .unwrap()
        .into_loaded_config();

        assert!(matches!(
            result,
            Err(BridgeConfigDocumentError::TelegramMedia(_))
        ));
    }

    #[test]
    fn config_document_rejects_oversized_sticker_gif_max_side() {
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

            [telegram.media]
            sticker_gif_max_side = 100000
            "#,
        )
        .unwrap()
        .into_loaded_config();

        assert!(matches!(
            result,
            Err(BridgeConfigDocumentError::StickerGifMaxSideTooLarge { value: 100_000, max })
                if max == MAX_STICKER_GIF_SIDE
        ));
    }
}
