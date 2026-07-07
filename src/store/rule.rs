use sqlx::Row;

use crate::domain::ImType;

use super::sqlite::{SqliteStore, StoreError, now_unix_seconds};

/// A stored global per-sender rule. The sender is always a user, keyed by `(im_type, remote_id)`.
/// The three effects are independent; `filter` wins at apply time. A row exists only while the
/// sender has at least one effect set — clearing the last one deletes the row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSenderRule {
    pub im_type: ImType,
    pub remote_id: String,
    pub filter: bool,
    pub collapse: bool,
    pub rename_name: Option<String>,
}

impl StoredSenderRule {
    /// Whether this row carries no effect at all (so it should be deleted rather than persisted).
    pub fn is_empty(&self) -> bool {
        !self.filter && !self.collapse && self.rename_name.is_none()
    }
}

impl SqliteStore {
    /// Insert or replace the rule for `(im_type, remote_id)`. Persists all three effect fields
    /// verbatim (caller decides the desired end state); use [`Self::clear_remote_sender_rule`] to
    /// drop a sender's rule entirely.
    pub async fn upsert_remote_sender_rule(
        &self,
        im_type: ImType,
        remote_id: &str,
        filter: bool,
        collapse: bool,
        rename_name: Option<&str>,
    ) -> Result<(), StoreError> {
        let now = now_unix_seconds();
        sqlx::query(
            r#"
            INSERT INTO remote_sender_rule (
                im_type, remote_id, filter, collapse, rename_name, created_at, updated_at
            )
            VALUES (?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(im_type, remote_id) DO UPDATE SET
                filter = excluded.filter,
                collapse = excluded.collapse,
                rename_name = excluded.rename_name,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(im_type.as_str())
        .bind(remote_id)
        .bind(filter as i64)
        .bind(collapse as i64)
        .bind(rename_name)
        .bind(now)
        .bind(now)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Read the rule for `(im_type, remote_id)`, or `None` when the sender has no rule.
    pub async fn remote_sender_rule(
        &self,
        im_type: ImType,
        remote_id: &str,
    ) -> Result<Option<StoredSenderRule>, StoreError> {
        let row = sqlx::query(
            r#"
            SELECT im_type, remote_id, filter, collapse, rename_name
            FROM remote_sender_rule
            WHERE im_type = ? AND remote_id = ?
            "#,
        )
        .bind(im_type.as_str())
        .bind(remote_id)
        .fetch_optional(self.pool())
        .await?;

        row.map(row_to_sender_rule).transpose()
    }

    /// Delete the rule row for `(im_type, remote_id)`. A no-op when none exists.
    pub async fn clear_remote_sender_rule(
        &self,
        im_type: ImType,
        remote_id: &str,
    ) -> Result<(), StoreError> {
        sqlx::query(
            r#"
            DELETE FROM remote_sender_rule
            WHERE im_type = ? AND remote_id = ?
            "#,
        )
        .bind(im_type.as_str())
        .bind(remote_id)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// All stored rules, used to (re)build the in-memory policy snapshot.
    pub async fn list_remote_sender_rules(&self) -> Result<Vec<StoredSenderRule>, StoreError> {
        let rows = sqlx::query(
            r#"
            SELECT im_type, remote_id, filter, collapse, rename_name
            FROM remote_sender_rule
            ORDER BY id
            "#,
        )
        .fetch_all(self.pool())
        .await?;

        rows.into_iter().map(row_to_sender_rule).collect()
    }
}

fn row_to_sender_rule(row: sqlx::sqlite::SqliteRow) -> Result<StoredSenderRule, StoreError> {
    let im_type_value: String = row.try_get("im_type")?;
    let im_type = im_type_value
        .parse()
        .map_err(|_| StoreError::InvalidImType(im_type_value))?;
    Ok(StoredSenderRule {
        im_type,
        remote_id: row.try_get("remote_id")?,
        filter: row.try_get::<i64, _>("filter")? != 0,
        collapse: row.try_get::<i64, _>("collapse")? != 0,
        rename_name: row.try_get("rename_name")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::SqliteStore;

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    #[tokio::test]
    async fn upsert_then_read_roundtrips_all_fields() {
        let store = migrated_store().await;
        store
            .upsert_remote_sender_rule(ImType::Qq, "10086", true, false, Some("客服小张"))
            .await
            .unwrap();

        let rule = store
            .remote_sender_rule(ImType::Qq, "10086")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            rule,
            StoredSenderRule {
                im_type: ImType::Qq,
                remote_id: "10086".to_owned(),
                filter: true,
                collapse: false,
                rename_name: Some("客服小张".to_owned()),
            }
        );
        // A different sender / im_type is unaffected.
        assert!(
            store
                .remote_sender_rule(ImType::WeChat, "10086")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn upsert_replaces_in_place() {
        let store = migrated_store().await;
        store
            .upsert_remote_sender_rule(ImType::Qq, "u1", true, false, None)
            .await
            .unwrap();
        store
            .upsert_remote_sender_rule(ImType::Qq, "u1", false, true, Some("X"))
            .await
            .unwrap();

        let rule = store
            .remote_sender_rule(ImType::Qq, "u1")
            .await
            .unwrap()
            .unwrap();
        assert!(!rule.filter);
        assert!(rule.collapse);
        assert_eq!(rule.rename_name.as_deref(), Some("X"));
        assert_eq!(store.list_remote_sender_rules().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn clear_removes_the_row() {
        let store = migrated_store().await;
        store
            .upsert_remote_sender_rule(ImType::Qq, "u1", true, true, None)
            .await
            .unwrap();
        store
            .clear_remote_sender_rule(ImType::Qq, "u1")
            .await
            .unwrap();
        assert!(
            store
                .remote_sender_rule(ImType::Qq, "u1")
                .await
                .unwrap()
                .is_none()
        );
        // Clearing a non-existent sender is a no-op.
        store
            .clear_remote_sender_rule(ImType::Qq, "ghost")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn list_returns_all_in_insertion_order() {
        let store = migrated_store().await;
        store
            .upsert_remote_sender_rule(ImType::Qq, "a", true, false, None)
            .await
            .unwrap();
        store
            .upsert_remote_sender_rule(ImType::WeChat, "b", false, true, None)
            .await
            .unwrap();
        let all = store.list_remote_sender_rules().await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].remote_id, "a");
        assert_eq!(all[1].remote_id, "b");
    }
}
