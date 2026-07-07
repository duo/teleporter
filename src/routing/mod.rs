//! Route resolution: looks up direct links and archive topics to determine where
//! an incoming message should be delivered on the opposite platform.

use crate::domain::{Endpoint, RemoteChatId, TelegramDeliveryTarget};
use crate::store::{SqliteStore, StoreError};

#[derive(Debug, Clone)]
pub struct RoutingService {
    store: SqliteStore,
    management_target: TelegramDeliveryTarget,
}

impl RoutingService {
    pub fn new(store: SqliteStore, management_target: TelegramDeliveryTarget) -> Self {
        Self {
            store,
            management_target,
        }
    }

    pub async fn remote_to_telegram(
        &self,
        endpoint: &Endpoint,
        remote_chat_id: RemoteChatId,
    ) -> Result<RemoteToTelegramRoute, RoutingError> {
        if let Some(link) = self
            .store
            .direct_link_by_remote_chat(remote_chat_id)
            .await?
        {
            return Ok(RemoteToTelegramRoute::Ready(TelegramRoute {
                source: TelegramRouteSource::DirectLink,
                target: TelegramDeliveryTarget {
                    chat_id: link.tg_chat_id,
                    topic_id: None,
                },
                archive_topic_stored_title: None,
            }));
        }

        if let Some(archive) = self.store.endpoint_archive_by_endpoint(endpoint).await? {
            let endpoint_key = endpoint.to_string();
            if let Some(topic) = self
                .store
                .archive_topic_by_remote_chat(remote_chat_id)
                .await?
                .filter(|topic| topic.endpoint == endpoint_key)
            {
                return Ok(RemoteToTelegramRoute::Ready(TelegramRoute {
                    source: TelegramRouteSource::ArchiveTopic,
                    target: TelegramDeliveryTarget {
                        chat_id: topic.tg_chat_id,
                        topic_id: Some(topic.tg_topic_id),
                    },
                    archive_topic_stored_title: Some(topic.title),
                }));
            }

            return Ok(RemoteToTelegramRoute::CreateArchiveTopic {
                archive_chat_id: archive.tg_chat_id,
                remote_chat_id,
            });
        }

        Ok(RemoteToTelegramRoute::Ready(TelegramRoute {
            source: TelegramRouteSource::ManagementChat,
            target: self.management_target.clone(),
            archive_topic_stored_title: None,
        }))
    }

    pub async fn telegram_to_remote(
        &self,
        tg_packed_type: i32,
        tg_chat_id: i64,
        tg_topic_id: Option<i32>,
    ) -> Result<Option<RemoteRoute>, RoutingError> {
        if let Some(link) = self
            .store
            .direct_link_by_telegram(tg_packed_type, tg_chat_id)
            .await?
        {
            return Ok(Some(RemoteRoute {
                source: TelegramRouteSource::DirectLink,
                remote_chat_id: link.remote_chat_id,
            }));
        }

        if let Some(topic_id) = tg_topic_id
            && let Some(topic) = self
                .store
                .archive_topic_by_telegram(tg_chat_id, topic_id)
                .await?
        {
            return Ok(Some(RemoteRoute {
                source: TelegramRouteSource::ArchiveTopic,
                remote_chat_id: topic.remote_chat_id,
            }));
        }

        Ok(None)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteToTelegramRoute {
    Ready(TelegramRoute),
    CreateArchiveTopic {
        archive_chat_id: i64,
        remote_chat_id: RemoteChatId,
    },
}

impl RemoteToTelegramRoute {
    pub fn ready_target(&self) -> Option<&TelegramDeliveryTarget> {
        match self {
            Self::Ready(route) => Some(&route.target),
            Self::CreateArchiveTopic { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramRoute {
    pub source: TelegramRouteSource,
    pub target: TelegramDeliveryTarget,
    /// For an [`TelegramRouteSource::ArchiveTopic`] route: the `archive_topic.title` column as
    /// the routing lookup loaded it, carried on the route so the resolver's lazy title sync
    /// (compare + rename) costs no second `archive_topic` read on the hot path. The inner `None`
    /// is a NULL title (the row predates migration 0003 — live title unknown), which the sync
    /// treats as differing. `None` for direct-link and management routes.
    pub archive_topic_stored_title: Option<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRoute {
    pub source: TelegramRouteSource,
    pub remote_chat_id: RemoteChatId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TelegramRouteSource {
    DirectLink,
    ArchiveTopic,
    ManagementChat,
}

#[derive(Debug, thiserror::Error)]
pub enum RoutingError {
    #[error("store error: {0}")]
    Store(#[from] StoreError),
}

#[cfg(test)]
mod tests {
    use super::{RemoteToTelegramRoute, RoutingService, TelegramRouteSource};
    use crate::domain::{Endpoint, ImType, PeerType, RemoteChatKey, TelegramDeliveryTarget};
    use crate::store::SqliteStore;

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    fn remote_chat_key(remote_id: &str) -> RemoteChatKey {
        RemoteChatKey::new(
            Endpoint::new(ImType::Qq, "10001"),
            PeerType::Group,
            remote_id,
        )
    }

    fn management_target() -> TelegramDeliveryTarget {
        TelegramDeliveryTarget {
            chat_id: -999,
            topic_id: None,
        }
    }

    #[tokio::test]
    async fn remote_to_telegram_prefers_direct_link() {
        let store = migrated_store().await;
        let key = remote_chat_key("42");
        let remote_chat_id = store
            .upsert_remote_chat(&key, Some("group name"))
            .await
            .unwrap();

        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        store
            .upsert_endpoint_archive(&key.endpoint, -1000)
            .await
            .unwrap();
        store
            .upsert_archive_topic(&key.endpoint, 88, remote_chat_id, "👥 group name")
            .await
            .unwrap();

        let service = RoutingService::new(store, management_target());
        let route = service
            .remote_to_telegram(&key.endpoint, remote_chat_id)
            .await
            .unwrap();

        let RemoteToTelegramRoute::Ready(route) = route else {
            unreachable!();
        };
        assert_eq!(route.source, TelegramRouteSource::DirectLink);
        assert_eq!(route.target.chat_id, -100);
        assert_eq!(route.target.topic_id, None);
        assert_eq!(route.archive_topic_stored_title, None);
    }

    #[tokio::test]
    async fn remote_to_telegram_uses_existing_archive_topic_after_direct_link() {
        let store = migrated_store().await;
        let key = remote_chat_key("42");
        let remote_chat_id = store
            .upsert_remote_chat(&key, Some("group name"))
            .await
            .unwrap();

        store
            .upsert_endpoint_archive(&key.endpoint, -1000)
            .await
            .unwrap();
        store
            .upsert_archive_topic(&key.endpoint, 88, remote_chat_id, "👥 group name")
            .await
            .unwrap();

        let service = RoutingService::new(store, management_target());
        let route = service
            .remote_to_telegram(&key.endpoint, remote_chat_id)
            .await
            .unwrap();

        let RemoteToTelegramRoute::Ready(route) = route else {
            unreachable!();
        };
        assert_eq!(route.source, TelegramRouteSource::ArchiveTopic);
        assert_eq!(route.target.chat_id, -1000);
        assert_eq!(route.target.topic_id, Some(88));
        // The stored title rides the route so the resolver's lazy title sync needs no second
        // `archive_topic` read on the hot path.
        assert_eq!(
            route.archive_topic_stored_title,
            Some(Some("👥 group name".to_owned()))
        );
    }

    #[tokio::test]
    async fn remote_to_telegram_checks_endpoint_archive_before_using_topic() {
        let store = migrated_store().await;
        let key = remote_chat_key("42");
        let remote_chat_id = store
            .upsert_remote_chat(&key, Some("group name"))
            .await
            .unwrap();
        store
            .upsert_endpoint_archive(&key.endpoint, -1000)
            .await
            .unwrap();
        store
            .upsert_archive_topic(&key.endpoint, 88, remote_chat_id, "👥 group name")
            .await
            .unwrap();

        let wrong_endpoint = Endpoint::new(ImType::WeChat, "wx_self");
        let service = RoutingService::new(store, management_target());
        let route = service
            .remote_to_telegram(&wrong_endpoint, remote_chat_id)
            .await
            .unwrap();

        let RemoteToTelegramRoute::Ready(route) = route else {
            unreachable!();
        };
        assert_eq!(route.source, TelegramRouteSource::ManagementChat);
        assert_eq!(route.target.chat_id, -999);
    }

    #[tokio::test]
    async fn remote_to_telegram_requests_archive_topic_creation_before_management_fallback() {
        let store = migrated_store().await;
        let key = remote_chat_key("42");
        let remote_chat_id = store
            .upsert_remote_chat(&key, Some("group name"))
            .await
            .unwrap();

        store
            .upsert_endpoint_archive(&key.endpoint, -1000)
            .await
            .unwrap();

        let service = RoutingService::new(store, management_target());
        let route = service
            .remote_to_telegram(&key.endpoint, remote_chat_id)
            .await
            .unwrap();

        assert_eq!(
            route,
            RemoteToTelegramRoute::CreateArchiveTopic {
                archive_chat_id: -1000,
                remote_chat_id,
            }
        );
        assert!(route.ready_target().is_none());
    }

    #[tokio::test]
    async fn remote_to_telegram_falls_back_to_management_chat_without_archive() {
        let store = migrated_store().await;
        let key = remote_chat_key("42");
        let remote_chat_id = store
            .upsert_remote_chat(&key, Some("group name"))
            .await
            .unwrap();

        let service = RoutingService::new(store, management_target());
        let route = service
            .remote_to_telegram(&key.endpoint, remote_chat_id)
            .await
            .unwrap();

        let RemoteToTelegramRoute::Ready(route) = route else {
            unreachable!();
        };
        assert_eq!(route.source, TelegramRouteSource::ManagementChat);
        assert_eq!(route.target.chat_id, -999);
        assert_eq!(route.target.topic_id, None);
    }

    #[tokio::test]
    async fn telegram_to_remote_uses_direct_link_for_bound_chat_when_archive_exists() {
        let store = migrated_store().await;
        let direct_key = remote_chat_key("42");
        let archive_key = remote_chat_key("43");
        let direct_chat_id = store
            .upsert_remote_chat(&direct_key, Some("direct group"))
            .await
            .unwrap();
        let archive_chat_id = store
            .upsert_remote_chat(&archive_key, Some("archive group"))
            .await
            .unwrap();

        store
            .upsert_direct_link(2, -100, direct_chat_id)
            .await
            .unwrap();
        store
            .upsert_endpoint_archive(&archive_key.endpoint, -1000)
            .await
            .unwrap();
        store
            .upsert_archive_topic(
                &archive_key.endpoint,
                88,
                archive_chat_id,
                "👥 archive group",
            )
            .await
            .unwrap();

        let service = RoutingService::new(store, management_target());
        let route = service
            .telegram_to_remote(2, -100, Some(88))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(route.source, TelegramRouteSource::DirectLink);
        assert_eq!(route.remote_chat_id, direct_chat_id);
    }

    #[tokio::test]
    async fn telegram_to_remote_uses_archive_topic_without_direct_link() {
        let store = migrated_store().await;
        let key = remote_chat_key("43");
        let remote_chat_id = store
            .upsert_remote_chat(&key, Some("group name"))
            .await
            .unwrap();
        store
            .upsert_endpoint_archive(&key.endpoint, -1000)
            .await
            .unwrap();
        store
            .upsert_archive_topic(&key.endpoint, 88, remote_chat_id, "👥 group name")
            .await
            .unwrap();

        let service = RoutingService::new(store, management_target());
        let route = service
            .telegram_to_remote(2, -1000, Some(88))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(route.source, TelegramRouteSource::ArchiveTopic);
        assert_eq!(route.remote_chat_id, remote_chat_id);
    }
}
