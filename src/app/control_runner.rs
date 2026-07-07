use crate::adapters::telegram::TelegramControlInput;
use crate::app::control::{
    TelegramControlCallbackCache, TelegramControlIgnored, TelegramControlParser,
    TelegramControlPlan, TelegramControlPlanner, TelegramControlResponse,
    TelegramControlResponseMode, TelegramControlTarget,
};
use crate::app::control_service::{TelegramControlService, TelegramControlServiceError};

#[derive(Clone)]
pub struct TelegramControlRunner {
    parser: TelegramControlParser,
    planner: TelegramControlPlanner,
    service: TelegramControlService,
    callback_cache: TelegramControlCallbackCache,
}

impl TelegramControlRunner {
    pub fn new(
        service: TelegramControlService,
        callback_cache: TelegramControlCallbackCache,
    ) -> Self {
        Self {
            parser: TelegramControlParser::default(),
            planner: TelegramControlPlanner,
            service,
            callback_cache,
        }
    }

    pub fn with_parser(mut self, parser: TelegramControlParser) -> Self {
        self.parser = parser;
        self
    }

    pub async fn handle(
        &self,
        input: TelegramControlInput,
    ) -> Result<TelegramControlRunOutcome, TelegramControlRunError> {
        match input {
            TelegramControlInput::Command(command) => {
                let plan = self.planner.plan(self.parser.parse(command));
                self.execute_plan(plan).await
            }
            TelegramControlInput::Callback(callback) => {
                let target = TelegramControlTarget::from_callback(&callback);
                match self.callback_cache.take(&callback.data) {
                    Some(callback) => {
                        let response = self.service.execute_callback(target, callback).await?;
                        Ok(TelegramControlRunOutcome::Response(response))
                    }
                    None => Ok(TelegramControlRunOutcome::Response(
                        expired_callback_response(target),
                    )),
                }
            }
            TelegramControlInput::RenameSubmit(submit) => {
                let response = self.service.submit_rename(submit).await?;
                Ok(TelegramControlRunOutcome::Response(response))
            }
        }
    }

    async fn execute_plan(
        &self,
        plan: TelegramControlPlan,
    ) -> Result<TelegramControlRunOutcome, TelegramControlRunError> {
        match plan {
            TelegramControlPlan::Respond(response) => {
                Ok(TelegramControlRunOutcome::Response(response))
            }
            TelegramControlPlan::Service(request) => {
                let response = self.service.execute(request).await?;
                Ok(TelegramControlRunOutcome::Response(response))
            }
            TelegramControlPlan::Ignored(ignored) => {
                Ok(TelegramControlRunOutcome::Ignored(ignored))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelegramControlRunOutcome {
    Response(TelegramControlResponse),
    Ignored(TelegramControlIgnored),
}

#[derive(Debug, thiserror::Error)]
pub enum TelegramControlRunError {
    #[error("Telegram control service failed: {0}")]
    Service(#[from] TelegramControlServiceError),
}

fn expired_callback_response(target: TelegramControlTarget) -> TelegramControlResponse {
    TelegramControlResponse::html(
        target,
        TelegramControlResponseMode::Edit,
        "<b>Control action expired</b>",
    )
}

#[cfg(test)]
mod tests {
    use super::{TelegramControlRunOutcome, TelegramControlRunner};
    use crate::adapters::telegram::{
        TelegramCallbackInput, TelegramCommandInput, TelegramControlInput,
    };
    use crate::app::control::{
        TelegramControlCallback, TelegramControlCallbackCache, TelegramControlResponseMode,
        TelegramControlTarget,
    };
    use crate::app::control_service::TelegramControlService;
    use crate::domain::{Endpoint, ImType, PeerType, RemoteChatKey};
    use crate::store::SqliteStore;

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    fn target() -> TelegramControlTarget {
        TelegramControlTarget {
            chat_id: -100,
            packed_type: 2,
            message_id: Some(42),
            topic_id: None,
        }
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

    #[tokio::test]
    async fn command_runs_static_response_without_service_data() {
        let runner = TelegramControlRunner::new(
            TelegramControlService::new(migrated_store().await),
            TelegramControlCallbackCache::default(),
        );

        let outcome = runner.handle(command("/help")).await.unwrap();

        let TelegramControlRunOutcome::Response(response) = outcome else {
            unreachable!();
        };
        assert_eq!(response.target, target());
        assert_eq!(response.mode, TelegramControlResponseMode::Reply);
        assert!(response.html.contains("link - Manage remote chat link."));
    }

    #[tokio::test]
    async fn command_runs_dynamic_service_request() {
        let store = migrated_store().await;
        store
            .upsert_remote_chat(&qq_group("42"), Some("Alpha"))
            .await
            .unwrap();
        let runner = TelegramControlRunner::new(
            TelegramControlService::new(store),
            TelegramControlCallbackCache::default(),
        );

        let outcome = runner.handle(command("/link Alpha")).await.unwrap();

        let TelegramControlRunOutcome::Response(response) = outcome else {
            unreachable!();
        };
        assert_eq!(response.html, "Link:");
        assert_eq!(response.buttons[0][0].text, "👥 Alpha(42) from (qq:10001)");
    }

    #[tokio::test]
    async fn callback_token_executes_typed_callback_once() {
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
        let runner =
            TelegramControlRunner::new(TelegramControlService::new(store.clone()), cache.clone());

        let outcome = runner.handle(callback(token.clone())).await.unwrap();

        assert!(matches!(outcome, TelegramControlRunOutcome::Response(_)));
        assert!(cache.take(&token).is_none());
        assert!(
            store
                .direct_link_by_remote_chat(remote_chat_id)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn stale_callback_token_returns_edit_response() {
        let runner = TelegramControlRunner::new(
            TelegramControlService::new(migrated_store().await),
            TelegramControlCallbackCache::default(),
        );

        let outcome = runner.handle(callback("missing".to_owned())).await.unwrap();

        assert_eq!(
            outcome,
            TelegramControlRunOutcome::Response(
                crate::app::control::TelegramControlResponse::html(
                    target(),
                    TelegramControlResponseMode::Edit,
                    "<b>Control action expired</b>",
                )
            )
        );
    }
}
