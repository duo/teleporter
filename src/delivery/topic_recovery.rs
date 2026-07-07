//! Recovery for archive forum topics deleted on Telegram. When a send proves the target topic is
//! gone (see the attribution rules in `delivery/telegram.rs`), the deliverer asks this service to
//! recreate the topic and re-point the `archive_topic` row, so the chat's bridge self-heals instead
//! of failing every subsequent message with a 400.

use std::future::Future;
use std::pin::Pin;

use crate::pipelines::remote_to_telegram::archive_topic_title;
use crate::pipelines::{ArchiveTopicCreator, CreateArchiveTopicRequest};
use crate::store::SqliteStore;

/// Outcome of a deleted-archive-topic recovery attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveTopicRecoveryOutcome {
    /// The dead topic id belonged to an `archive_topic` row: a fresh forum topic was created and
    /// the row re-pointed at it (the upsert's `ON CONFLICT(remote_chat_id) DO UPDATE` overwrites
    /// the dead id — no delete needed).
    Recreated { new_topic_id: i32 },
    /// The topic is not an archive topic (e.g. an operator-created topic in the management chat):
    /// nothing to recreate, the failure stays a plain delivery failure.
    NotArchiveTopic,
    /// The topic IS a dead archive topic, but recreating it failed. The row is kept pointing at
    /// the dead topic so the next bridged message retries the recovery.
    Failed { message: String },
}

pub trait ArchiveTopicRecovery: Send + Sync {
    /// Recreate the archive forum topic behind `(tg_chat_id, tg_topic_id)` after a send proved the
    /// topic was deleted on Telegram.
    fn recover_deleted_topic<'a>(
        &'a self,
        tg_chat_id: i64,
        tg_topic_id: i32,
    ) -> Pin<Box<dyn Future<Output = ArchiveTopicRecoveryOutcome> + Send + 'a>>;
}

/// The store-backed recovery: guard on `archive_topic` (only rows we created are recreated — a
/// deleted management-chat topic must never trigger a create), then mirror the resolve-stage
/// creation path (`RemoteToTelegramResolver::resolve_target`): same title source, same creator —
/// so the recreated topic is indistinguishable from a first-contact one.
#[derive(Clone)]
pub struct ArchiveTopicRecoveryService<C> {
    store: SqliteStore,
    topics: C,
}

impl<C> ArchiveTopicRecoveryService<C> {
    pub fn new(store: SqliteStore, topics: C) -> Self {
        Self { store, topics }
    }
}

impl<C> ArchiveTopicRecovery for ArchiveTopicRecoveryService<C>
where
    C: ArchiveTopicCreator,
{
    fn recover_deleted_topic<'a>(
        &'a self,
        tg_chat_id: i64,
        tg_topic_id: i32,
    ) -> Pin<Box<dyn Future<Output = ArchiveTopicRecoveryOutcome> + Send + 'a>> {
        Box::pin(async move {
            let failed = |message: String| ArchiveTopicRecoveryOutcome::Failed { message };
            // Guard G: only a topic recorded in `archive_topic` is recreated.
            let row = match self
                .store
                .archive_topic_by_telegram(tg_chat_id, tg_topic_id)
                .await
            {
                Ok(Some(row)) => row,
                Ok(None) => return ArchiveTopicRecoveryOutcome::NotArchiveTopic,
                Err(error) => return failed(format!("archive_topic lookup failed: {error}")),
            };
            // Same title source as the resolve-stage creation path: the chat key (peer-kind icon)
            // plus the stored display name.
            let chat_key = match self.store.remote_chat_by_id(row.remote_chat_id).await {
                Ok(Some(key)) => key,
                Ok(None) => {
                    return failed(format!(
                        "remote chat {} behind archive topic {tg_topic_id} no longer exists",
                        row.remote_chat_id.0
                    ));
                }
                Err(error) => return failed(format!("remote chat lookup failed: {error}")),
            };
            let display_name = match self
                .store
                .remote_chat_display_name(row.remote_chat_id)
                .await
            {
                Ok(name) => name,
                Err(error) => return failed(format!("display name lookup failed: {error}")),
            };
            let title = archive_topic_title(&chat_key, display_name.as_deref());
            let request = CreateArchiveTopicRequest {
                archive_chat_id: tg_chat_id,
                remote_chat_id: row.remote_chat_id,
                title_hint: title.clone(),
            };
            let new_topic_id = match self.topics.create_archive_topic(request).await {
                Ok(id) => id,
                Err(error) => return failed(error.to_string()),
            };
            // The fresh topic exists but the row would still point at the dead one: surface the
            // failure so the operator sees it; the next message recreates again (one orphan topic
            // per failed upsert, never a lost row).
            if let Err(error) = self
                .store
                .upsert_archive_topic(&chat_key.endpoint, new_topic_id, row.remote_chat_id, &title)
                .await
            {
                return failed(format!(
                    "created replacement topic {new_topic_id} but failed to re-point the archive \
                     row: {error}"
                ));
            }
            ArchiveTopicRecoveryOutcome::Recreated { new_topic_id }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::{ArchiveTopicRecovery, ArchiveTopicRecoveryOutcome, ArchiveTopicRecoveryService};
    use crate::domain::{Endpoint, ImType, PeerType, RemoteChatKey};
    use crate::pipelines::{
        ArchiveTopicCreator, CreateArchiveTopicRequest, RemoteToTelegramResolveError,
    };
    use crate::store::SqliteStore;

    #[derive(Clone)]
    struct FakeCreator {
        result: Result<i32, String>,
        requests: Arc<Mutex<Vec<CreateArchiveTopicRequest>>>,
    }

    impl FakeCreator {
        fn new(result: Result<i32, String>) -> Self {
            Self {
                result,
                requests: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn requests(&self) -> Vec<CreateArchiveTopicRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl ArchiveTopicCreator for FakeCreator {
        fn create_archive_topic(
            &self,
            request: CreateArchiveTopicRequest,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<i32, RemoteToTelegramResolveError>>
                    + Send
                    + '_,
            >,
        > {
            self.requests.lock().unwrap().push(request);
            let result = self
                .result
                .clone()
                .map_err(RemoteToTelegramResolveError::ArchiveTopicCreate);
            Box::pin(async move { result })
        }

        fn edit_archive_topic_title(
            &self,
            _archive_chat_id: i64,
            _topic_id: i32,
            _title: String,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<(), RemoteToTelegramResolveError>>
                    + Send
                    + '_,
            >,
        > {
            Box::pin(async { Ok(()) })
        }
    }

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    fn chat_key() -> RemoteChatKey {
        RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "42")
    }

    #[tokio::test]
    async fn guard_rejects_topics_without_an_archive_row() {
        // Guard G: an unknown (chat, topic) pair — e.g. an operator's own management-chat topic
        // that was deleted — must not trigger a create.
        let store = migrated_store().await;
        let creator = FakeCreator::new(Ok(99));
        let service = ArchiveTopicRecoveryService::new(store, creator.clone());

        let outcome = service.recover_deleted_topic(-1000, 88).await;

        assert_eq!(outcome, ArchiveTopicRecoveryOutcome::NotArchiveTopic);
        assert!(creator.requests().is_empty(), "no create without a row");
    }

    #[tokio::test]
    async fn recreates_the_topic_and_repoints_the_archive_row() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("我的群"))
            .await
            .unwrap();
        store
            .upsert_endpoint_archive(&chat_key().endpoint, -1000)
            .await
            .unwrap();
        store
            .upsert_archive_topic(&chat_key().endpoint, 88, remote_chat_id, "👥 我的群")
            .await
            .unwrap();
        let creator = FakeCreator::new(Ok(99));
        let service = ArchiveTopicRecoveryService::new(store.clone(), creator.clone());

        let outcome = service.recover_deleted_topic(-1000, 88).await;

        assert_eq!(
            outcome,
            ArchiveTopicRecoveryOutcome::Recreated { new_topic_id: 99 }
        );
        // Same title semantics as the resolve-stage creation path (icon + display name).
        let requests = creator.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].archive_chat_id, -1000);
        assert_eq!(requests[0].remote_chat_id, remote_chat_id);
        assert_eq!(requests[0].title_hint, "👥 我的群");
        // The row now points at the fresh topic, so the next resolve routes there directly, and
        // records the recreated topic's title for the lazy title sync.
        let row = store
            .archive_topic_by_remote_chat(remote_chat_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.tg_topic_id, 99);
        assert_eq!(row.title.as_deref(), Some("👥 我的群"));
    }

    #[tokio::test]
    async fn keeps_the_dead_row_when_creation_fails() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("我的群"))
            .await
            .unwrap();
        store
            .upsert_endpoint_archive(&chat_key().endpoint, -1000)
            .await
            .unwrap();
        store
            .upsert_archive_topic(&chat_key().endpoint, 88, remote_chat_id, "👥 我的群")
            .await
            .unwrap();
        let creator = FakeCreator::new(Err("rpc error 420: FLOOD_WAIT".to_owned()));
        let service = ArchiveTopicRecoveryService::new(store.clone(), creator.clone());

        let outcome = service.recover_deleted_topic(-1000, 88).await;

        assert!(matches!(
            outcome,
            ArchiveTopicRecoveryOutcome::Failed { .. }
        ));
        // The row stays on the dead topic id, so the NEXT message retries the recovery.
        let row = store
            .archive_topic_by_remote_chat(remote_chat_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.tg_topic_id, 88);
    }
}
