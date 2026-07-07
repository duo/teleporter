use std::path::PathBuf;
use std::sync::Arc;

use grammers_client::client::{UpdateStream, UpdatesConfiguration};
use grammers_client::sender::SenderPoolHandle;
use grammers_client::{Client, InvocationError, SenderPool};
use grammers_session::storages::SqliteSession;
use grammers_session::updates::UpdatesLike;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::JoinHandle;

use crate::app::TelegramClientConfig;

pub async fn connect_telegram_client(
    config: &TelegramClientConfig,
) -> Result<GrammersTelegramClientParts, GrammersTelegramClientError> {
    let session = Arc::new(
        SqliteSession::open(&config.session_path)
            .await
            .map_err(|error| GrammersTelegramClientError::SessionOpen {
                path: config.session_path.clone(),
                message: error.to_string(),
            })?,
    );
    // Retain a handle to the very same `SqliteSession` the sender pool/client cache peers into:
    // grammers `auto_cache_peers` (on by default) writes every full, non-min inbound peer here, so
    // the sender can read a channel's real `access_hash` back via `Session::peer_ref`. Without it,
    // channel sends use the ambient hash 0 and Telegram answers CHANNEL_INVALID. Must clone BEFORE
    // the move below, which consumes `session` into the pool.
    let session_for_lookup = Arc::clone(&session);
    let pool = SenderPool::new(session, config.api_id);
    let runner = GrammersSenderPoolRunnerHandle {
        quit: pool.handle.thin.clone(),
        task: tokio::spawn(pool.runner.run()),
    };
    let client = Client::new(pool.handle);

    if let Err(error) = ensure_bot_authorized(&client, config).await {
        drop(client);
        runner.shutdown().await;
        return Err(error);
    }

    Ok(GrammersTelegramClientParts {
        client,
        updates: pool.updates,
        runner,
        session: session_for_lookup,
    })
}

async fn ensure_bot_authorized(
    client: &Client,
    config: &TelegramClientConfig,
) -> Result<(), GrammersTelegramClientError> {
    if client.is_authorized().await? {
        return Ok(());
    }

    client
        .bot_sign_in(&config.bot_token, &config.api_hash)
        .await?;
    Ok(())
}

pub fn grammers_updates_configuration(config: &TelegramClientConfig) -> UpdatesConfiguration {
    UpdatesConfiguration {
        catch_up: config.catch_up,
        update_queue_limit: config.update_queue_limit,
    }
}

pub struct GrammersTelegramClientParts {
    pub client: Client,
    pub updates: UnboundedReceiver<UpdatesLike>,
    pub runner: GrammersSenderPoolRunnerHandle,
    /// Handle to the same session grammers caches peers into, used by the sender to recover a
    /// channel's real `access_hash` (see [`connect_telegram_client`]).
    pub session: Arc<SqliteSession>,
}

impl GrammersTelegramClientParts {
    pub async fn into_runtime_parts(
        self,
        config: &TelegramClientConfig,
    ) -> Result<GrammersTelegramRuntimeParts, GrammersTelegramClientError> {
        self.into_runtime_parts_with_config(grammers_updates_configuration(config))
            .await
    }

    pub async fn into_runtime_parts_with_config(
        self,
        config: UpdatesConfiguration,
    ) -> Result<GrammersTelegramRuntimeParts, GrammersTelegramClientError> {
        // As of grammers @LAYER 227 `stream_updates` performs session I/O (loads the saved
        // update state and looks up the self peer) and is therefore fallible — surface a
        // failure as a startup error instead of panicking.
        let updates = self
            .client
            .stream_updates(self.updates, config)
            .await
            .map_err(GrammersTelegramClientError::UpdateStreamInit)?;
        Ok(GrammersTelegramRuntimeParts {
            client: self.client,
            updates,
            runner: self.runner,
            session: self.session,
        })
    }
}

pub struct GrammersTelegramRuntimeParts {
    pub client: Client,
    pub updates: UpdateStream,
    pub runner: GrammersSenderPoolRunnerHandle,
    /// Handle to the same session grammers caches peers into, used by the sender to recover a
    /// channel's real `access_hash` (see [`connect_telegram_client`]).
    pub session: Arc<SqliteSession>,
}

pub struct GrammersSenderPoolRunnerHandle {
    quit: SenderPoolHandle,
    task: JoinHandle<()>,
}

impl GrammersSenderPoolRunnerHandle {
    pub fn quit(&self) -> bool {
        self.quit.quit()
    }

    pub async fn shutdown(self) {
        self.quit.quit();
        let _ = self.task.await;
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GrammersTelegramClientError {
    #[error("failed to open Telegram session {path:?}: {message}")]
    SessionOpen { path: PathBuf, message: String },

    #[error("Telegram MTProto invocation failed: {0}")]
    Invocation(#[from] InvocationError),

    #[error("failed to start the Telegram update stream: {0}")]
    UpdateStreamInit(Box<dyn std::error::Error + Send + Sync>),
}

#[cfg(test)]
mod tests {
    use super::grammers_updates_configuration;
    use crate::app::TelegramClientConfig;

    #[test]
    fn updates_configuration_uses_loaded_telegram_client_settings() {
        let config = TelegramClientConfig {
            admin_id: 42,
            api_id: 12345,
            api_hash: "hash".to_owned(),
            bot_token: "123:token".to_owned(),
            bot_username: Some("teleporter_bot".to_owned()),
            session_path: "bot.session".into(),
            catch_up: true,
            update_queue_limit: Some(512),
        };

        let updates = grammers_updates_configuration(&config);

        assert!(updates.catch_up);
        assert_eq!(updates.update_queue_limit, Some(512));
    }
}
