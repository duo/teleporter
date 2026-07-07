use sqlx::Row;

use crate::domain::{Endpoint, RemoteChatId};

use super::sqlite::{SqliteStore, StoreError, now_unix_seconds};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredDirectLink {
    pub id: i64,
    pub tg_packed_type: i32,
    pub tg_chat_id: i64,
    pub remote_chat_id: RemoteChatId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEndpointArchive {
    pub id: i64,
    pub endpoint: String,
    pub tg_chat_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEndpointArchiveStatus {
    pub endpoint: String,
    pub archive_id: Option<i64>,
    pub tg_chat_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredArchiveTopic {
    pub id: i64,
    pub endpoint: String,
    pub tg_chat_id: i64,
    pub tg_topic_id: i32,
    pub remote_chat_id: RemoteChatId,
    /// The title the live Telegram forum topic currently carries, recorded at every create/rename
    /// so the resolver's lazy title sync can compare without an extra RPC. `None` = the row
    /// predates migration 0003 (live title unknown) — the sync treats it as differing and
    /// backfills on the chat's next bridged message.
    pub title: Option<String>,
}

impl SqliteStore {
    pub async fn upsert_direct_link(
        &self,
        tg_packed_type: i32,
        tg_chat_id: i64,
        remote_chat_id: RemoteChatId,
    ) -> Result<(), StoreError> {
        let now = now_unix_seconds();

        // Cross-table mutual exclusion (a TG chat cannot be both a direct link and an archive root,
        // see docs/data-model.md) is enforced HERE, atomically: the existence check and the insert
        // run in ONE transaction so the invariant holds at the store layer regardless of the caller
        // or `[store].max_connections` (prod uses 8). Two un-transacted check-then-inserts on
        // separate pooled connections could otherwise both pass the check and both insert; inside a
        // transaction a racing writer instead fails on a stale snapshot and rolls back, so the
        // invariant can never be silently violated.
        let mut tx = self.pool().begin().await?;

        let archive_exists: i64 = sqlx::query_scalar(
            r#"
            SELECT EXISTS(
                SELECT 1
                FROM endpoint_archive
                WHERE tg_chat_id = ?
            )
            "#,
        )
        .bind(tg_chat_id)
        .fetch_one(&mut *tx)
        .await?;
        if archive_exists != 0 {
            return Err(StoreError::DirectLinkUsesArchiveChat(tg_chat_id));
        }

        // A direct link is 1:1 in BOTH directions. The upsert below only resolves the remote-side
        // conflict (`direct_link_unq_remote_chat`); rebinding THIS Telegram chat to a different
        // remote chat would hit the bare `direct_link_unq_tg_chat` index and bubble up as a raw
        // SQLite error. Clear the TG side first (same transaction) so a rebind is last-write-wins,
        // mirroring how the remote-side DO UPDATE already silently re-points an existing link.
        sqlx::query(
            r#"
            DELETE FROM direct_link
            WHERE tg_packed_type = ? AND tg_chat_id = ? AND remote_chat_id <> ?
            "#,
        )
        .bind(tg_packed_type)
        .bind(tg_chat_id)
        .bind(remote_chat_id.0)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            r#"
            INSERT INTO direct_link (
                tg_packed_type, tg_chat_id, remote_chat_id, created_at, updated_at
            )
            VALUES (?, ?, ?, ?, ?)
            ON CONFLICT(remote_chat_id) DO UPDATE SET
                tg_packed_type = excluded.tg_packed_type,
                tg_chat_id = excluded.tg_chat_id,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(tg_packed_type)
        .bind(tg_chat_id)
        .bind(remote_chat_id.0)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(())
    }

    pub async fn direct_link_by_remote_chat(
        &self,
        remote_chat_id: RemoteChatId,
    ) -> Result<Option<StoredDirectLink>, StoreError> {
        let row = sqlx::query(
            r#"
            SELECT id, tg_packed_type, tg_chat_id, remote_chat_id
            FROM direct_link
            WHERE remote_chat_id = ?
            "#,
        )
        .bind(remote_chat_id.0)
        .fetch_optional(self.pool())
        .await?;

        row.map(row_to_direct_link).transpose()
    }

    pub async fn direct_link_by_telegram(
        &self,
        tg_packed_type: i32,
        tg_chat_id: i64,
    ) -> Result<Option<StoredDirectLink>, StoreError> {
        let row = sqlx::query(
            r#"
            SELECT id, tg_packed_type, tg_chat_id, remote_chat_id
            FROM direct_link
            WHERE tg_packed_type = ? AND tg_chat_id = ?
            "#,
        )
        .bind(tg_packed_type)
        .bind(tg_chat_id)
        .fetch_optional(self.pool())
        .await?;

        row.map(row_to_direct_link).transpose()
    }

    pub async fn delete_direct_link(&self, link_id: i64) -> Result<u64, StoreError> {
        let result = sqlx::query(
            r#"
            DELETE FROM direct_link
            WHERE id = ?
            "#,
        )
        .bind(link_id)
        .execute(self.pool())
        .await?;

        Ok(result.rows_affected())
    }

    pub async fn upsert_endpoint_archive(
        &self,
        endpoint: &Endpoint,
        tg_chat_id: i64,
    ) -> Result<(), StoreError> {
        let now = now_unix_seconds();

        // Mirror of `upsert_direct_link`: the cross-table mutual-exclusion check and the insert run
        // in ONE transaction so the store layer upholds the invariant atomically, independent of the
        // caller or `[store].max_connections`. See the longer note there.
        let mut tx = self.pool().begin().await?;

        let direct_link_exists: i64 = sqlx::query_scalar(
            r#"
            SELECT EXISTS(
                SELECT 1
                FROM direct_link
                WHERE tg_chat_id = ?
            )
            "#,
        )
        .bind(tg_chat_id)
        .fetch_one(&mut *tx)
        .await?;
        if direct_link_exists != 0 {
            return Err(StoreError::ArchiveUsesDirectLinkChat(tg_chat_id));
        }

        // Re-pointing the archive to a DIFFERENT forum orphans every topic created in the old one
        // (a tg_topic_id only means something inside its own forum): keeping the rows would route
        // those chats to (new chat, stale topic) forever — and the rows' existence blocks the
        // CreateArchiveTopic self-heal. Clear them in the same transaction; a same-chat upsert
        // keeps the topics.
        let existing: Option<(i64, i64)> = sqlx::query_as(
            r#"
            SELECT id, tg_chat_id
            FROM endpoint_archive
            WHERE endpoint = ?
            "#,
        )
        .bind(endpoint.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((archive_id, old_tg_chat_id)) = existing
            && old_tg_chat_id != tg_chat_id
        {
            sqlx::query("DELETE FROM archive_topic WHERE archive_id = ?")
                .bind(archive_id)
                .execute(&mut *tx)
                .await?;
        }

        sqlx::query(
            r#"
            INSERT INTO endpoint_archive (
                endpoint, tg_chat_id, created_at, updated_at
            )
            VALUES (?, ?, ?, ?)
            ON CONFLICT(endpoint) DO UPDATE SET
                tg_chat_id = excluded.tg_chat_id,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(endpoint.to_string())
        .bind(tg_chat_id)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(())
    }

    pub async fn endpoint_archive_by_endpoint(
        &self,
        endpoint: &Endpoint,
    ) -> Result<Option<StoredEndpointArchive>, StoreError> {
        let row = sqlx::query(
            r#"
            SELECT id, endpoint, tg_chat_id
            FROM endpoint_archive
            WHERE endpoint = ?
            "#,
        )
        .bind(endpoint.to_string())
        .fetch_optional(self.pool())
        .await?;

        row.map(row_to_endpoint_archive).transpose()
    }

    pub async fn list_endpoint_archive_statuses(
        &self,
    ) -> Result<Vec<StoredEndpointArchiveStatus>, StoreError> {
        let rows = sqlx::query(
            r#"
            SELECT endpoints.endpoint, ea.id AS archive_id, ea.tg_chat_id
            FROM (
                SELECT endpoint
                FROM remote_chat
                UNION
                SELECT endpoint
                FROM endpoint_archive
            ) endpoints
            LEFT JOIN endpoint_archive ea ON ea.endpoint = endpoints.endpoint
            ORDER BY endpoints.endpoint
            "#,
        )
        .fetch_all(self.pool())
        .await?;

        rows.into_iter()
            .map(row_to_endpoint_archive_status)
            .collect()
    }

    pub async fn delete_archive_topics_by_archive(
        &self,
        archive_id: i64,
    ) -> Result<u64, StoreError> {
        let result = sqlx::query(
            r#"
            DELETE FROM archive_topic
            WHERE archive_id = ?
            "#,
        )
        .bind(archive_id)
        .execute(self.pool())
        .await?;

        Ok(result.rows_affected())
    }

    pub async fn delete_endpoint_archive(&self, archive_id: i64) -> Result<u64, StoreError> {
        let result = sqlx::query(
            r#"
            DELETE FROM endpoint_archive
            WHERE id = ?
            "#,
        )
        .bind(archive_id)
        .execute(self.pool())
        .await?;

        Ok(result.rows_affected())
    }

    pub async fn upsert_archive_topic(
        &self,
        endpoint: &Endpoint,
        tg_topic_id: i32,
        remote_chat_id: RemoteChatId,
        title: &str,
    ) -> Result<(), StoreError> {
        let archive_id = self.endpoint_archive_id(endpoint).await?;
        let now = now_unix_seconds();

        sqlx::query(
            r#"
            INSERT INTO archive_topic (
                archive_id, tg_topic_id, remote_chat_id, title, created_at, updated_at
            )
            VALUES (?, ?, ?, ?, ?, ?)
            ON CONFLICT(remote_chat_id) DO UPDATE SET
                archive_id = excluded.archive_id,
                tg_topic_id = excluded.tg_topic_id,
                title = excluded.title,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(archive_id)
        .bind(tg_topic_id)
        .bind(remote_chat_id.0)
        .bind(title)
        .bind(now)
        .bind(now)
        .execute(self.pool())
        .await?;

        Ok(())
    }

    /// Records the title the live forum topic carries after a successful rename (or a
    /// `TOPIC_NOT_MODIFIED` proving it already matched). Only called once the Telegram side is
    /// known to hold `title`, so a failed rename leaves the column stale and the next message
    /// retries the sync.
    pub async fn update_archive_topic_title(
        &self,
        remote_chat_id: RemoteChatId,
        title: &str,
    ) -> Result<(), StoreError> {
        sqlx::query(
            r#"
            UPDATE archive_topic
            SET title = ?, updated_at = ?
            WHERE remote_chat_id = ?
            "#,
        )
        .bind(title)
        .bind(now_unix_seconds())
        .bind(remote_chat_id.0)
        .execute(self.pool())
        .await?;

        Ok(())
    }

    pub async fn archive_topic_by_remote_chat(
        &self,
        remote_chat_id: RemoteChatId,
    ) -> Result<Option<StoredArchiveTopic>, StoreError> {
        let row = sqlx::query(
            r#"
            SELECT at.id, ea.endpoint, ea.tg_chat_id, at.tg_topic_id, at.remote_chat_id, at.title
            FROM archive_topic at
            JOIN endpoint_archive ea ON ea.id = at.archive_id
            WHERE at.remote_chat_id = ?
            "#,
        )
        .bind(remote_chat_id.0)
        .fetch_optional(self.pool())
        .await?;

        row.map(row_to_archive_topic).transpose()
    }

    pub async fn archive_topic_by_telegram(
        &self,
        tg_chat_id: i64,
        tg_topic_id: i32,
    ) -> Result<Option<StoredArchiveTopic>, StoreError> {
        let row = sqlx::query(
            r#"
            SELECT at.id, ea.endpoint, ea.tg_chat_id, at.tg_topic_id, at.remote_chat_id, at.title
            FROM archive_topic at
            JOIN endpoint_archive ea ON ea.id = at.archive_id
            WHERE ea.tg_chat_id = ? AND at.tg_topic_id = ?
            "#,
        )
        .bind(tg_chat_id)
        .bind(tg_topic_id)
        .fetch_optional(self.pool())
        .await?;

        row.map(row_to_archive_topic).transpose()
    }

    /// Whether any of this peer's chats currently falls back to the management chat — i.e. has a
    /// badge surface where the chat's own custom-emoji badge would actually render. Mirrors the
    /// routing precedence exactly (`RoutingService::remote_to_telegram`): a chat is
    /// management-routed iff it has no direct link AND its endpoint has no archive (with an
    /// archive configured, an unlinked chat gets an archive topic instead — no management header,
    /// and Telegram does not support arbitrary custom emoji as topic icons yet). Used to gate
    /// group-badge allocation to groups an operator can actually see.
    pub async fn remote_peer_has_management_routed_chat(
        &self,
        key: &crate::domain::RemotePeerKey,
    ) -> Result<bool, StoreError> {
        let has_surface: i64 = sqlx::query_scalar(
            r#"
            SELECT EXISTS(
                SELECT 1
                FROM remote_chat chat
                JOIN remote_peer peer ON peer.id = chat.remote_peer_id
                WHERE peer.im_type = ?
                  AND peer.peer_type = ?
                  AND peer.remote_id = ?
                  AND NOT EXISTS (
                      SELECT 1 FROM direct_link link WHERE link.remote_chat_id = chat.id
                  )
                  AND NOT EXISTS (
                      SELECT 1 FROM endpoint_archive archive WHERE archive.endpoint = chat.endpoint
                  )
            )
            "#,
        )
        .bind(key.im_type.as_str())
        .bind(key.peer_type.as_str())
        .bind(&key.remote_id)
        .fetch_one(self.pool())
        .await?;

        Ok(has_surface != 0)
    }

    async fn endpoint_archive_id(&self, endpoint: &Endpoint) -> Result<i64, StoreError> {
        let id = sqlx::query_scalar(
            r#"
            SELECT id
            FROM endpoint_archive
            WHERE endpoint = ?
            "#,
        )
        .bind(endpoint.to_string())
        .fetch_one(self.pool())
        .await?;

        Ok(id)
    }
}

fn row_to_direct_link(row: sqlx::sqlite::SqliteRow) -> Result<StoredDirectLink, StoreError> {
    Ok(StoredDirectLink {
        id: row.try_get("id")?,
        tg_packed_type: row.try_get("tg_packed_type")?,
        tg_chat_id: row.try_get("tg_chat_id")?,
        remote_chat_id: RemoteChatId(row.try_get("remote_chat_id")?),
    })
}

fn row_to_endpoint_archive(
    row: sqlx::sqlite::SqliteRow,
) -> Result<StoredEndpointArchive, StoreError> {
    Ok(StoredEndpointArchive {
        id: row.try_get("id")?,
        endpoint: row.try_get("endpoint")?,
        tg_chat_id: row.try_get("tg_chat_id")?,
    })
}

fn row_to_endpoint_archive_status(
    row: sqlx::sqlite::SqliteRow,
) -> Result<StoredEndpointArchiveStatus, StoreError> {
    Ok(StoredEndpointArchiveStatus {
        endpoint: row.try_get("endpoint")?,
        archive_id: row.try_get("archive_id")?,
        tg_chat_id: row.try_get("tg_chat_id")?,
    })
}

fn row_to_archive_topic(row: sqlx::sqlite::SqliteRow) -> Result<StoredArchiveTopic, StoreError> {
    Ok(StoredArchiveTopic {
        id: row.try_get("id")?,
        endpoint: row.try_get("endpoint")?,
        tg_chat_id: row.try_get("tg_chat_id")?,
        tg_topic_id: row.try_get("tg_topic_id")?,
        remote_chat_id: RemoteChatId(row.try_get("remote_chat_id")?),
        title: row.try_get("title")?,
    })
}

#[cfg(test)]
mod tests {
    use crate::domain::{Endpoint, ImType, PeerType, RemoteChatKey};
    use crate::store::{SqliteStore, StoreError};

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    fn remote_chat_key() -> RemoteChatKey {
        RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "42")
    }

    #[tokio::test]
    async fn upserts_and_finds_direct_link_in_both_directions() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&remote_chat_key(), Some("group name"))
            .await
            .unwrap();

        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();

        let by_remote = store
            .direct_link_by_remote_chat(remote_chat_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(by_remote.tg_packed_type, 2);
        assert_eq!(by_remote.tg_chat_id, -100);

        let by_telegram = store
            .direct_link_by_telegram(2, -100)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(by_telegram.remote_chat_id, remote_chat_id);
    }

    #[tokio::test]
    async fn rebinding_telegram_chat_to_another_remote_chat_replaces_the_old_link() {
        let store = migrated_store().await;
        let chat_a = store
            .upsert_remote_chat(&remote_chat_key(), Some("group a"))
            .await
            .unwrap();
        let chat_b = store
            .upsert_remote_chat(
                &RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "43"),
                Some("group b"),
            )
            .await
            .unwrap();
        store.upsert_direct_link(2, -100, chat_a).await.unwrap();

        // Picking another remote chat from the SAME Telegram chat is a rebind, not an error.
        store.upsert_direct_link(2, -100, chat_b).await.unwrap();

        assert!(
            store
                .direct_link_by_remote_chat(chat_a)
                .await
                .unwrap()
                .is_none(),
            "the replaced remote chat must lose its link"
        );
        let by_telegram = store
            .direct_link_by_telegram(2, -100)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(by_telegram.remote_chat_id, chat_b);
    }

    #[tokio::test]
    async fn rebinding_remote_chat_steals_occupied_telegram_chat() {
        let store = migrated_store().await;
        let chat_a = store
            .upsert_remote_chat(&remote_chat_key(), Some("group a"))
            .await
            .unwrap();
        let chat_b = store
            .upsert_remote_chat(
                &RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "43"),
                Some("group b"),
            )
            .await
            .unwrap();
        store.upsert_direct_link(2, -100, chat_a).await.unwrap();
        store.upsert_direct_link(2, -200, chat_b).await.unwrap();

        // Re-point an already-linked remote chat at an already-linked Telegram chat: the remote
        // side DO UPDATE moves chat_b, and the TG-side clear evicts chat_a's row first.
        store.upsert_direct_link(2, -100, chat_b).await.unwrap();

        let by_telegram = store
            .direct_link_by_telegram(2, -100)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(by_telegram.remote_chat_id, chat_b);
        assert!(
            store
                .direct_link_by_remote_chat(chat_a)
                .await
                .unwrap()
                .is_none(),
            "the evicted remote chat must lose its link"
        );
        assert!(
            store
                .direct_link_by_telegram(2, -200)
                .await
                .unwrap()
                .is_none(),
            "the vacated Telegram chat must have no link left"
        );
    }

    #[tokio::test]
    async fn direct_link_cannot_target_archive_root_chat() {
        let store = migrated_store().await;
        let key = remote_chat_key();
        let remote_chat_id = store
            .upsert_remote_chat(&key, Some("group name"))
            .await
            .unwrap();
        store
            .upsert_endpoint_archive(&key.endpoint, -1000)
            .await
            .unwrap();

        let result = store.upsert_direct_link(2, -1000, remote_chat_id).await;

        assert!(matches!(
            result,
            Err(StoreError::DirectLinkUsesArchiveChat(-1000))
        ));
    }

    #[tokio::test]
    async fn endpoint_archive_cannot_reuse_direct_link_chat() {
        let store = migrated_store().await;
        let key = remote_chat_key();
        let remote_chat_id = store
            .upsert_remote_chat(&key, Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -1000, remote_chat_id)
            .await
            .unwrap();

        let result = store.upsert_endpoint_archive(&key.endpoint, -1000).await;

        assert!(matches!(
            result,
            Err(StoreError::ArchiveUsesDirectLinkChat(-1000))
        ));
    }

    #[tokio::test]
    async fn upserts_and_finds_archive_topic_in_both_directions() {
        let store = migrated_store().await;
        let key = remote_chat_key();
        let endpoint = key.endpoint.clone();
        let remote_chat_id = store
            .upsert_remote_chat(&key, Some("group name"))
            .await
            .unwrap();

        store
            .upsert_endpoint_archive(&endpoint, -1000)
            .await
            .unwrap();
        let archive = store
            .endpoint_archive_by_endpoint(&endpoint)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(archive.endpoint, "qq:10001");
        assert_eq!(archive.tg_chat_id, -1000);

        store
            .upsert_archive_topic(&endpoint, 88, remote_chat_id, "👥 group name")
            .await
            .unwrap();

        let by_remote = store
            .archive_topic_by_remote_chat(remote_chat_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(by_remote.endpoint, "qq:10001");
        assert_eq!(by_remote.tg_chat_id, -1000);
        assert_eq!(by_remote.tg_topic_id, 88);

        let by_telegram = store
            .archive_topic_by_telegram(-1000, 88)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(by_telegram.remote_chat_id, remote_chat_id);
    }

    #[tokio::test]
    async fn archive_topic_title_round_trips_and_updates() {
        let store = migrated_store().await;
        let key = remote_chat_key();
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
        let by_remote = store
            .archive_topic_by_remote_chat(remote_chat_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(by_remote.title.as_deref(), Some("👥 group name"));
        let by_telegram = store
            .archive_topic_by_telegram(-1000, 88)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(by_telegram.title.as_deref(), Some("👥 group name"));

        store
            .update_archive_topic_title(remote_chat_id, "👥 renamed")
            .await
            .unwrap();
        let renamed = store
            .archive_topic_by_remote_chat(remote_chat_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(renamed.title.as_deref(), Some("👥 renamed"));

        // The re-pointing upsert (topic recreation) rewrites the title along with the topic id.
        store
            .upsert_archive_topic(&key.endpoint, 99, remote_chat_id, "👥 fresh")
            .await
            .unwrap();
        let repointed = store
            .archive_topic_by_remote_chat(remote_chat_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(repointed.tg_topic_id, 99);
        assert_eq!(repointed.title.as_deref(), Some("👥 fresh"));
    }

    #[tokio::test]
    async fn legacy_archive_topic_rows_read_back_with_null_title() {
        // Rows written before migration 0003 carry a NULL title (live title unknown — pending the
        // lazy sync). The store API always records a title, so legacy shape is simulated raw.
        let store = migrated_store().await;
        let key = remote_chat_key();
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
        sqlx::query("UPDATE archive_topic SET title = NULL")
            .execute(store.pool())
            .await
            .unwrap();

        let row = store
            .archive_topic_by_remote_chat(remote_chat_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.title, None);
    }

    #[tokio::test]
    async fn repointing_the_archive_clears_topics_created_in_the_old_forum() {
        let store = migrated_store().await;
        let key = remote_chat_key();
        let endpoint = key.endpoint.clone();
        let remote_chat_id = store
            .upsert_remote_chat(&key, Some("group name"))
            .await
            .unwrap();

        store
            .upsert_endpoint_archive(&endpoint, -1000)
            .await
            .unwrap();
        store
            .upsert_archive_topic(&endpoint, 88, remote_chat_id, "👥 group name")
            .await
            .unwrap();

        // Re-point to a NEW forum: topic 88 only exists in the old forum, so keeping its row
        // would route this chat's deliveries to (new chat, stale topic) forever.
        store
            .upsert_endpoint_archive(&endpoint, -2000)
            .await
            .unwrap();
        assert!(
            store
                .archive_topic_by_remote_chat(remote_chat_id)
                .await
                .unwrap()
                .is_none(),
            "old-forum topics are cleared so routing self-heals via CreateArchiveTopic"
        );

        // Re-pointing to the SAME chat keeps the topics.
        store
            .upsert_archive_topic(&endpoint, 99, remote_chat_id, "👥 group name")
            .await
            .unwrap();
        store
            .upsert_endpoint_archive(&endpoint, -2000)
            .await
            .unwrap();
        assert!(
            store
                .archive_topic_by_remote_chat(remote_chat_id)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn lists_endpoint_archive_statuses_for_existing_remote_chat_endpoints() {
        let store = migrated_store().await;
        let qq_key = remote_chat_key();
        let wechat_key = RemoteChatKey::new(
            Endpoint::new(ImType::WeChat, "wx-self"),
            PeerType::User,
            "alice",
        );
        store
            .upsert_remote_chat(&qq_key, Some("qq group"))
            .await
            .unwrap();
        store
            .upsert_remote_chat(&wechat_key, Some("wechat alice"))
            .await
            .unwrap();
        store
            .upsert_endpoint_archive(&qq_key.endpoint, -1000)
            .await
            .unwrap();

        let statuses = store.list_endpoint_archive_statuses().await.unwrap();

        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[0].endpoint, "qq:10001");
        assert!(statuses[0].archive_id.is_some());
        assert_eq!(statuses[0].tg_chat_id, Some(-1000));
        assert_eq!(statuses[1].endpoint, "wechat:wx-self");
        assert_eq!(statuses[1].archive_id, None);
    }

    #[tokio::test]
    async fn lists_endpoint_archive_statuses_for_archive_without_remote_chat() {
        let store = migrated_store().await;
        let endpoint = Endpoint::new(ImType::Qq, "10001");
        store
            .upsert_endpoint_archive(&endpoint, -1000)
            .await
            .unwrap();

        let statuses = store.list_endpoint_archive_statuses().await.unwrap();

        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].endpoint, "qq:10001");
        assert!(statuses[0].archive_id.is_some());
        assert_eq!(statuses[0].tg_chat_id, Some(-1000));
    }

    #[tokio::test]
    async fn deletes_direct_link_by_id() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&remote_chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        let link = store
            .direct_link_by_remote_chat(remote_chat_id)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(store.delete_direct_link(link.id).await.unwrap(), 1);
        assert!(
            store
                .direct_link_by_remote_chat(remote_chat_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn deletes_archive_topics_before_endpoint_archive() {
        let store = migrated_store().await;
        let key = remote_chat_key();
        let remote_chat_id = store
            .upsert_remote_chat(&key, Some("group name"))
            .await
            .unwrap();
        store
            .upsert_endpoint_archive(&key.endpoint, -1000)
            .await
            .unwrap();
        let archive = store
            .endpoint_archive_by_endpoint(&key.endpoint)
            .await
            .unwrap()
            .unwrap();
        store
            .upsert_archive_topic(&key.endpoint, 88, remote_chat_id, "👥 group name")
            .await
            .unwrap();

        assert_eq!(
            store
                .delete_archive_topics_by_archive(archive.id)
                .await
                .unwrap(),
            1
        );
        assert_eq!(store.delete_endpoint_archive(archive.id).await.unwrap(), 1);
        assert!(
            store
                .endpoint_archive_by_endpoint(&key.endpoint)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn archive_delete_is_restricted_while_topics_exist() {
        let store = migrated_store().await;
        let key = remote_chat_key();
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

        let result = sqlx::query("DELETE FROM endpoint_archive WHERE endpoint = ?")
            .bind(key.endpoint.to_string())
            .execute(store.pool())
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn migration_0002_reshapes_secondary_indexes() {
        // Locks the 0002 index reshape: the two consumer-less indexes are gone (their write
        // amplification sat in the message-ingest hot path) and the badge-surface query's entry
        // index exists. A failure here means the migration set drifted from what the store
        // relies on.
        let store = migrated_store().await;
        let names: Vec<String> = sqlx::query_scalar(
            r#"
            SELECT name FROM sqlite_master
            WHERE type = 'index'
              AND name IN (
                  'remote_peer_idx_updated_at',
                  'remote_chat_idx_display_name',
                  'remote_chat_idx_remote_peer'
              )
            "#,
        )
        .fetch_all(store.pool())
        .await
        .unwrap();

        assert_eq!(
            names,
            vec!["remote_chat_idx_remote_peer".to_owned()],
            "0002 must drop both dead indexes and add the badge-surface index"
        );
    }

    #[tokio::test]
    async fn management_routed_chat_query_tracks_link_and_archive_state() {
        let store = migrated_store().await;
        let key = remote_chat_key();
        let peer_key = key.peer_key();

        // No remote_chat row at all: the peer has never surfaced anywhere.
        assert!(
            !store
                .remote_peer_has_management_routed_chat(&peer_key)
                .await
                .unwrap()
        );

        // An unlinked chat on an archive-less endpoint IS management-routed.
        let remote_chat_id = store
            .upsert_remote_chat(&key, Some("group name"))
            .await
            .unwrap();
        assert!(
            store
                .remote_peer_has_management_routed_chat(&peer_key)
                .await
                .unwrap()
        );

        // A direct link takes the chat off the management fallback.
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        assert!(
            !store
                .remote_peer_has_management_routed_chat(&peer_key)
                .await
                .unwrap()
        );

        // Unlinked again, but with an endpoint archive configured the chat routes to an archive
        // topic (even before the topic row exists), not the management chat.
        let link = store.direct_link_by_remote_chat(remote_chat_id).await;
        let link_id = link.unwrap().unwrap().id;
        store.delete_direct_link(link_id).await.unwrap();
        store
            .upsert_endpoint_archive(&key.endpoint, -1000)
            .await
            .unwrap();
        assert!(
            !store
                .remote_peer_has_management_routed_chat(&peer_key)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn management_routed_chat_query_finds_surface_on_any_endpoint() {
        let store = migrated_store().await;
        // The same group peer bridged by two logins: one endpoint archived, one not. The
        // archive-less endpoint still management-routes the chat, so the peer has a surface.
        let archived = remote_chat_key();
        let bare = RemoteChatKey::new(
            Endpoint::new(ImType::Qq, "10002"),
            PeerType::Group,
            archived.remote_id.clone(),
        );
        store
            .upsert_remote_chat(&archived, Some("group name"))
            .await
            .unwrap();
        store
            .upsert_endpoint_archive(&archived.endpoint, -1000)
            .await
            .unwrap();
        store
            .upsert_remote_chat(&bare, Some("group name"))
            .await
            .unwrap();

        assert!(
            store
                .remote_peer_has_management_routed_chat(&archived.peer_key())
                .await
                .unwrap()
        );
    }
}
