use crate::adapters::telegram::{
    TelegramControlActionSender, TelegramControlDeliveryError, TelegramControlInput,
    TelegramControlSendClient,
};
use crate::app::control::{TelegramControlIgnored, TelegramControlResponse};
use crate::app::control_runner::{
    TelegramControlRunError, TelegramControlRunOutcome, TelegramControlRunner,
};

#[derive(Clone)]
pub struct TelegramControlDispatcher<C> {
    runner: TelegramControlRunner,
    sender: TelegramControlActionSender<C>,
}

impl<C> TelegramControlDispatcher<C> {
    pub fn new(runner: TelegramControlRunner, sender: TelegramControlActionSender<C>) -> Self {
        Self { runner, sender }
    }
}

impl<C> TelegramControlDispatcher<C>
where
    C: TelegramControlSendClient + Clone + Send + Sync,
{
    pub async fn handle(
        &self,
        input: TelegramControlInput,
    ) -> Result<TelegramControlDispatchOutcome, TelegramControlDispatchError> {
        match self.runner.handle(input).await? {
            TelegramControlRunOutcome::Response(response) => {
                self.sender.send_response(&response).await?;
                Ok(TelegramControlDispatchOutcome::Sent(response))
            }
            TelegramControlRunOutcome::Ignored(ignored) => {
                Ok(TelegramControlDispatchOutcome::Ignored(ignored))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelegramControlDispatchOutcome {
    Sent(TelegramControlResponse),
    Ignored(TelegramControlIgnored),
}

#[derive(Debug, thiserror::Error)]
pub enum TelegramControlDispatchError {
    #[error("Telegram control runner failed: {0}")]
    Run(#[from] TelegramControlRunError),

    #[error("Telegram control send failed: {0}")]
    Send(#[from] TelegramControlDeliveryError),
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    use super::{TelegramControlDispatchOutcome, TelegramControlDispatcher};
    use crate::adapters::telegram::{
        TelegramCallbackInput, TelegramCommandInput, TelegramControlActionSender,
        TelegramControlDeliveryError, TelegramControlInput, TelegramControlSendClient,
        TelegramControlSendRequest,
    };
    use crate::app::control::{TelegramControlCallback, TelegramControlCallbackCache};
    use crate::app::control_runner::TelegramControlRunner;
    use crate::app::control_service::TelegramControlService;
    use crate::domain::{Endpoint, ImType, PeerType, RemoteChatKey};
    use crate::store::SqliteStore;

    #[derive(Clone, Default)]
    struct FakeTelegramControlClient {
        requests: Arc<Mutex<Vec<TelegramControlSendRequest>>>,
    }

    impl FakeTelegramControlClient {
        fn requests(&self) -> Vec<TelegramControlSendRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl TelegramControlSendClient for FakeTelegramControlClient {
        fn send_control_request<'a>(
            &'a self,
            request: TelegramControlSendRequest,
        ) -> Pin<Box<dyn Future<Output = Result<(), TelegramControlDeliveryError>> + Send + 'a>>
        {
            Box::pin(async move {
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

    fn command(text: &str) -> TelegramControlInput {
        TelegramControlInput::Command(TelegramCommandInput {
            chat_id: -100,
            packed_type: 2,
            message_id: Some(42),
            topic_id: None,
            reply_to_message_id: None,
            command: text.to_owned(),
        })
    }

    fn callback(data: String) -> TelegramControlInput {
        TelegramControlInput::Callback(TelegramCallbackInput {
            chat_id: -100,
            packed_type: 2,
            message_id: Some(42),
            topic_id: None,
            data,
        })
    }

    fn qq_group(remote_id: &str) -> RemoteChatKey {
        RemoteChatKey::new(
            Endpoint::new(ImType::Qq, "10001"),
            PeerType::Group,
            remote_id,
        )
    }

    fn dispatcher(
        store: SqliteStore,
        cache: TelegramControlCallbackCache,
        client: FakeTelegramControlClient,
    ) -> TelegramControlDispatcher<FakeTelegramControlClient> {
        let runner = TelegramControlRunner::new(TelegramControlService::new(store), cache.clone());
        let sender = TelegramControlActionSender::new(client, cache);
        TelegramControlDispatcher::new(runner, sender)
    }

    #[tokio::test]
    async fn dispatches_command_response_to_control_sender() {
        let client = FakeTelegramControlClient::default();
        let dispatcher = dispatcher(
            migrated_store().await,
            TelegramControlCallbackCache::default(),
            client.clone(),
        );

        let outcome = dispatcher.handle(command("/help")).await.unwrap();

        assert!(matches!(outcome, TelegramControlDispatchOutcome::Sent(_)));
        assert_eq!(client.requests().len(), 1);
        let TelegramControlSendRequest::Reply { html, .. } = &client.requests()[0] else {
            unreachable!();
        };
        assert!(html.contains("archive - Archive remote chat."));
    }

    #[tokio::test]
    async fn dispatches_callback_response_to_control_sender() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&qq_group("42"), Some("Alpha"))
            .await
            .unwrap();
        let cache = TelegramControlCallbackCache::default();
        let token = cache.put(TelegramControlCallback::LinkCreate {
            remote_chat_id,
            page: 0,
            keyword: None,
        });
        let client = FakeTelegramControlClient::default();
        let dispatcher = dispatcher(store.clone(), cache, client.clone());

        dispatcher.handle(callback(token)).await.unwrap();

        assert_eq!(client.requests().len(), 1);
        assert!(
            store
                .direct_link_by_remote_chat(remote_chat_id)
                .await
                .unwrap()
                .is_some()
        );
    }
}
