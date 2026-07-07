use sqlx::Row;

use crate::domain::{
    MessageMappingDraft, MessageMappingId, MessageStatus, RemoteChatId, RemotePartId, StoreCommand,
};

use super::sqlite::{SqliteStore, StoreError, now_unix_seconds};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMessageMapping {
    pub id: MessageMappingId,
    pub remote_chat_id: RemoteChatId,
    pub remote_msg_id: String,
    pub remote_part_id: RemotePartId,
    /// The remote sender id captured on the remote -> Telegram write, used to resolve a `/rule` reply
    /// back to its sender. `None` for Telegram -> remote rows and rows with no recorded sender.
    pub remote_sender_id: Option<String>,
    pub tg_chat_id: i64,
    pub tg_msg_id: i32,
    pub content: String,
    pub status: MessageStatus,
}

impl SqliteStore {
    pub async fn save_message_mapping(
        &self,
        draft: &MessageMappingDraft,
    ) -> Result<MessageMappingId, StoreError> {
        let now = now_unix_seconds();

        // Pre-read the existing row so a DESTRUCTIVE overwrite is observable: a DIFFERENT Telegram
        // message taking over an existing (remote_chat_id, remote_msg_id, remote_part_id) key is the
        // signature of the self-echo race clobbering a relay's mapping (which silently breaks reply
        // resolution to the original message). Surfaced at WARN below.
        let prior = self
            .message_mapping_by_remote_part(
                draft.remote_chat_id,
                &draft.remote_msg_id,
                &draft.remote_part_id,
            )
            .await?;

        sqlx::query(
            r#"
            INSERT INTO message_mapping (
                remote_chat_id, remote_msg_id, remote_part_id, remote_sender_id, tg_chat_id,
                tg_msg_id, content, status, created_at, updated_at
            )
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(remote_chat_id, remote_msg_id, remote_part_id) DO UPDATE SET
                remote_sender_id = excluded.remote_sender_id,
                tg_chat_id = excluded.tg_chat_id,
                tg_msg_id = excluded.tg_msg_id,
                content = excluded.content,
                status = excluded.status,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(draft.remote_chat_id.0)
        .bind(&draft.remote_msg_id)
        .bind(draft.remote_part_id.as_str())
        .bind(draft.remote_sender_id.as_deref())
        .bind(draft.tg_chat_id)
        .bind(draft.tg_msg_id)
        .bind(&draft.content)
        .bind(draft.status.as_i32())
        .bind(now)
        .bind(now)
        .execute(self.pool())
        .await?;

        if let Some(prior) = &prior
            && prior.tg_msg_id != draft.tg_msg_id
        {
            log::warn!(
                "message_mapping overwrite on key (remote_chat_id={}, remote_msg_id={}, part={}): \
                 tg_msg_id {} -> {} — a different Telegram message now owns this remote message \
                 (self-echo race clobbering a relay mapping?)",
                draft.remote_chat_id.0,
                draft.remote_msg_id,
                draft.remote_part_id.as_str(),
                prior.tg_msg_id,
                draft.tg_msg_id,
            );
        }

        let mapping = self
            .message_mapping_by_remote_part(
                draft.remote_chat_id,
                &draft.remote_msg_id,
                &draft.remote_part_id,
            )
            .await?
            .ok_or(StoreError::MissingAfterWrite)?;

        Ok(mapping.id)
    }

    /// Persist a mapping row only if its key is free (`ON CONFLICT DO NOTHING`), returning the id of
    /// the existing-or-inserted row. Used by the remote->telegram echo render so a self-echo that
    /// slipped past the dedup can NEVER overwrite the telegram->remote relay's authoritative mapping
    /// — at worst it is a harmless visible duplicate, never silent reply-loss on the original.
    pub async fn save_message_mapping_if_absent(
        &self,
        draft: &MessageMappingDraft,
    ) -> Result<MessageMappingId, StoreError> {
        let now = now_unix_seconds();

        sqlx::query(
            r#"
            INSERT INTO message_mapping (
                remote_chat_id, remote_msg_id, remote_part_id, remote_sender_id, tg_chat_id,
                tg_msg_id, content, status, created_at, updated_at
            )
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(remote_chat_id, remote_msg_id, remote_part_id) DO NOTHING
            "#,
        )
        .bind(draft.remote_chat_id.0)
        .bind(&draft.remote_msg_id)
        .bind(draft.remote_part_id.as_str())
        .bind(draft.remote_sender_id.as_deref())
        .bind(draft.tg_chat_id)
        .bind(draft.tg_msg_id)
        .bind(&draft.content)
        .bind(draft.status.as_i32())
        .bind(now)
        .bind(now)
        .execute(self.pool())
        .await?;

        let mapping = self
            .message_mapping_by_remote_part(
                draft.remote_chat_id,
                &draft.remote_msg_id,
                &draft.remote_part_id,
            )
            .await?
            .ok_or(StoreError::MissingAfterWrite)?;

        Ok(mapping.id)
    }

    pub async fn message_mapping_by_remote_part(
        &self,
        remote_chat_id: RemoteChatId,
        remote_msg_id: &str,
        remote_part_id: &RemotePartId,
    ) -> Result<Option<StoredMessageMapping>, StoreError> {
        let row = sqlx::query(
            r#"
            SELECT id, remote_chat_id, remote_msg_id, remote_part_id, remote_sender_id, tg_chat_id,
                   tg_msg_id, content, status
            FROM message_mapping
            WHERE remote_chat_id = ? AND remote_msg_id = ? AND remote_part_id = ?
            "#,
        )
        .bind(remote_chat_id.0)
        .bind(remote_msg_id)
        .bind(remote_part_id.as_str())
        .fetch_optional(self.pool())
        .await?;

        row.map(row_to_message_mapping).transpose()
    }

    pub async fn message_mapping_by_telegram(
        &self,
        tg_chat_id: i64,
        tg_msg_id: i32,
    ) -> Result<Option<StoredMessageMapping>, StoreError> {
        let row = sqlx::query(
            r#"
            SELECT id, remote_chat_id, remote_msg_id, remote_part_id, remote_sender_id, tg_chat_id,
                   tg_msg_id, content, status
            FROM message_mapping
            WHERE tg_chat_id = ? AND tg_msg_id = ?
            "#,
        )
        .bind(tg_chat_id)
        .bind(tg_msg_id)
        .fetch_optional(self.pool())
        .await?;

        row.map(row_to_message_mapping).transpose()
    }

    pub async fn message_mappings_by_remote_message(
        &self,
        remote_chat_id: RemoteChatId,
        remote_msg_id: &str,
    ) -> Result<Vec<StoredMessageMapping>, StoreError> {
        let rows = sqlx::query(
            r#"
            SELECT id, remote_chat_id, remote_msg_id, remote_part_id, remote_sender_id, tg_chat_id,
                   tg_msg_id, content, status
            FROM message_mapping
            WHERE remote_chat_id = ? AND remote_msg_id = ?
            "#,
        )
        .bind(remote_chat_id.0)
        .bind(remote_msg_id)
        .fetch_all(self.pool())
        .await?;

        let mut mappings = rows
            .into_iter()
            .map(row_to_message_mapping)
            .collect::<Result<Vec<_>, _>>()?;
        mappings.sort_by(|left, right| left.remote_part_id.cmp(&right.remote_part_id));
        Ok(mappings)
    }

    pub async fn mark_remote_message_recalled(
        &self,
        target: &crate::domain::RemoteResolvedMessageRef,
    ) -> Result<u64, StoreError> {
        let result = sqlx::query(
            r#"
            UPDATE message_mapping
            SET status = ?, updated_at = ?
            WHERE remote_chat_id = ? AND remote_msg_id = ?
            "#,
        )
        .bind(MessageStatus::Recalled.as_i32())
        .bind(now_unix_seconds())
        .bind(target.remote_chat_id.0)
        .bind(&target.msg_id)
        .execute(self.pool())
        .await?;

        Ok(result.rows_affected())
    }

    /// Delete every mapping whose `created_at` is strictly before `cutoff_unix_seconds`,
    /// returning the number of rows removed. Backs the opt-in retention job: a pruned
    /// mapping can no longer resolve replies referencing the affected message, so such
    /// replies degrade to plain messages without a reply link.
    ///
    /// Deleted in bounded batches, NOT one statement: the first pass after enabling retention
    /// can face millions of expired rows (the legacy import alone is ~3.1M), and a single
    /// DELETE of that size holds SQLite's one write lock for the whole statement — long enough
    /// to exhaust `busy_timeout` and fail the pipelines' concurrent mapping/peer writes. Each
    /// batch is its own short write transaction and the loop yields between batches.
    pub async fn prune_message_mappings_older_than(
        &self,
        cutoff_unix_seconds: i64,
    ) -> Result<u64, StoreError> {
        const PRUNE_BATCH_ROWS: u32 = 5_000;
        self.prune_message_mappings_older_than_batched(cutoff_unix_seconds, PRUNE_BATCH_ROWS)
            .await
    }

    async fn prune_message_mappings_older_than_batched(
        &self,
        cutoff_unix_seconds: i64,
        batch_rows: u32,
    ) -> Result<u64, StoreError> {
        let mut total = 0u64;
        loop {
            // The subquery walks message_mapping_idx_created_at, so each batch finds its rows
            // without rescanning the live (non-expired) portion of the table.
            let result = sqlx::query(
                r#"
                DELETE FROM message_mapping
                WHERE id IN (
                    SELECT id FROM message_mapping
                    WHERE created_at < ?
                    ORDER BY created_at
                    LIMIT ?
                )
                "#,
            )
            .bind(cutoff_unix_seconds)
            .bind(batch_rows)
            .execute(self.pool())
            .await?;

            let deleted = result.rows_affected();
            total += deleted;
            if deleted < u64::from(batch_rows) {
                return Ok(total);
            }
            // Release the write lock between batches so concurrent pipeline writes interleave.
            tokio::task::yield_now().await;
        }
    }

    pub async fn apply_store_command(&self, command: &StoreCommand) -> Result<(), StoreError> {
        match command {
            StoreCommand::SaveMessageMapping(draft) => {
                self.save_message_mapping(draft).await?;
            }
            StoreCommand::SaveMessageMappingIfAbsent(draft) => {
                self.save_message_mapping_if_absent(draft).await?;
            }
            StoreCommand::MarkRemoteMessageRecalled(target) => {
                self.mark_remote_message_recalled(target).await?;
            }
        }

        Ok(())
    }
}

fn row_to_message_mapping(
    row: sqlx::sqlite::SqliteRow,
) -> Result<StoredMessageMapping, StoreError> {
    let status_value: i32 = row.try_get("status")?;
    let status = MessageStatus::from_i32(status_value)
        .ok_or(StoreError::InvalidMessageStatus(status_value))?;

    Ok(StoredMessageMapping {
        id: MessageMappingId(row.try_get("id")?),
        remote_chat_id: RemoteChatId(row.try_get("remote_chat_id")?),
        remote_msg_id: row.try_get("remote_msg_id")?,
        remote_part_id: RemotePartId::new(row.try_get::<String, _>("remote_part_id")?),
        remote_sender_id: row.try_get("remote_sender_id")?,
        tg_chat_id: row.try_get("tg_chat_id")?,
        tg_msg_id: row.try_get("tg_msg_id")?,
        content: row.try_get("content")?,
        status,
    })
}

#[cfg(test)]
mod tests {
    use crate::domain::{
        Endpoint, ImType, MessageMappingDraft, MessageStatus, PeerType, RemoteChatId,
        RemoteChatKey, RemotePartId, RemoteResolvedMessageRef, StoreCommand,
    };
    use crate::store::SqliteStore;

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    fn remote_chat_key() -> RemoteChatKey {
        RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "42")
    }

    fn mapping_draft(
        remote_chat_id: RemoteChatId,
        remote_msg_id: &str,
        remote_part_id: &str,
        tg_msg_id: i32,
    ) -> MessageMappingDraft {
        MessageMappingDraft {
            remote_chat_id,
            remote_msg_id: remote_msg_id.to_owned(),
            remote_part_id: RemotePartId::new(remote_part_id),
            remote_sender_id: None,
            tg_chat_id: -100,
            tg_msg_id,
            content: format!("preview {remote_part_id}"),
            status: MessageStatus::Sent,
        }
    }

    #[tokio::test]
    async fn saves_and_finds_message_mapping_by_telegram_message() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&remote_chat_key(), Some("group name"))
            .await
            .unwrap();
        let draft = mapping_draft(remote_chat_id, "m1", "0", 900);

        let id = store.save_message_mapping(&draft).await.unwrap();
        let mapping = store
            .message_mapping_by_telegram(-100, 900)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(mapping.id, id);
        assert_eq!(mapping.remote_chat_id, remote_chat_id);
        assert_eq!(mapping.remote_msg_id, "m1");
        assert_eq!(mapping.remote_part_id, RemotePartId::primary());
        assert_eq!(mapping.status, MessageStatus::Sent);
        // A draft with no sender (the default helper) round-trips as NULL.
        assert_eq!(mapping.remote_sender_id, None);
    }

    #[tokio::test]
    async fn round_trips_remote_sender_id_for_reply_routing() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&remote_chat_key(), Some("group name"))
            .await
            .unwrap();
        // A group member's id (distinct from the group chat) is what reply-routing must recover.
        let draft = MessageMappingDraft {
            remote_sender_id: Some("member_99".to_owned()),
            ..mapping_draft(remote_chat_id, "m1", "0", 900)
        };

        store.save_message_mapping(&draft).await.unwrap();
        let mapping = store
            .message_mapping_by_telegram(-100, 900)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mapping.remote_sender_id.as_deref(), Some("member_99"));

        // The upsert refreshes the sender on a re-save of the same remote key.
        let updated = MessageMappingDraft {
            remote_sender_id: Some("member_changed".to_owned()),
            ..mapping_draft(remote_chat_id, "m1", "0", 901)
        };
        store.save_message_mapping(&updated).await.unwrap();
        let mapping = store
            .message_mapping_by_telegram(-100, 901)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mapping.remote_sender_id.as_deref(), Some("member_changed"));
    }

    #[tokio::test]
    async fn lists_remote_message_parts_in_numeric_order_and_marks_recalled() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&remote_chat_key(), Some("group name"))
            .await
            .unwrap();

        for (part_id, tg_msg_id) in [("10", 910), ("2", 902), ("0", 900)] {
            store
                .save_message_mapping(&mapping_draft(remote_chat_id, "album1", part_id, tg_msg_id))
                .await
                .unwrap();
        }

        let before = store
            .message_mappings_by_remote_message(remote_chat_id, "album1")
            .await
            .unwrap();
        assert_eq!(
            before
                .iter()
                .map(|mapping| mapping.remote_part_id.as_str())
                .collect::<Vec<_>>(),
            vec!["0", "2", "10"]
        );

        let affected = store
            .mark_remote_message_recalled(&RemoteResolvedMessageRef {
                remote_chat_id,
                msg_id: "album1".to_owned(),
            })
            .await
            .unwrap();
        assert_eq!(affected, 3);

        let after = store
            .message_mappings_by_remote_message(remote_chat_id, "album1")
            .await
            .unwrap();
        assert!(
            after
                .iter()
                .all(|mapping| mapping.status == MessageStatus::Recalled)
        );
    }

    #[tokio::test]
    async fn prunes_only_message_mappings_created_before_the_cutoff() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&remote_chat_key(), Some("group name"))
            .await
            .unwrap();

        for (remote_msg_id, tg_msg_id) in [("expired", 900), ("at-cutoff", 901), ("fresh", 902)] {
            store
                .save_message_mapping(&mapping_draft(
                    remote_chat_id,
                    remote_msg_id,
                    "0",
                    tg_msg_id,
                ))
                .await
                .unwrap();
        }

        // save_message_mapping always stamps "now", so backdate via raw SQL to simulate age.
        let cutoff = 1_000_i64;
        for (remote_msg_id, created_at) in [("expired", cutoff - 1), ("at-cutoff", cutoff)] {
            sqlx::query("UPDATE message_mapping SET created_at = ? WHERE remote_msg_id = ?")
                .bind(created_at)
                .bind(remote_msg_id)
                .execute(store.pool())
                .await
                .unwrap();
        }

        let deleted = store
            .prune_message_mappings_older_than(cutoff)
            .await
            .unwrap();

        assert_eq!(deleted, 1);
        assert!(
            store
                .message_mapping_by_telegram(-100, 900)
                .await
                .unwrap()
                .is_none()
        );
        // The cutoff is exclusive (strictly older than); rows at or after it survive.
        assert!(
            store
                .message_mapping_by_telegram(-100, 901)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .message_mapping_by_telegram(-100, 902)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn save_if_absent_never_clobbers_an_existing_mapping() {
        // Layer B of the self-echo duplication fix (14807af): a WeChat echo of a message WE
        // relayed shares the mapping key with the relay's own row. The echo persists IF-ABSENT,
        // so it must never overwrite the relay row (which would break the original Telegram
        // message's reply/recall resolution) — unlike save_message_mapping's upsert.
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&remote_chat_key(), Some("group name"))
            .await
            .unwrap();

        let relay = mapping_draft(remote_chat_id, "m1", "0", 900);
        let relay_id = store.save_message_mapping(&relay).await.unwrap();

        // The echo arrives with the SAME (chat, msg, part) key but different Telegram coords.
        let mut echo = mapping_draft(remote_chat_id, "m1", "0", 999);
        echo.content = "echo preview".to_owned();
        let echo_id = store.save_message_mapping_if_absent(&echo).await.unwrap();

        assert_eq!(echo_id, relay_id, "if-absent resolves to the EXISTING row");
        let kept = store
            .message_mapping_by_remote_part(remote_chat_id, "m1", &RemotePartId::primary())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kept.tg_msg_id, 900, "the relay row must not be clobbered");
        assert_eq!(kept.content, "preview 0", "the relay's content survives");

        // Control: with no existing row, if-absent inserts normally.
        let fresh = mapping_draft(remote_chat_id, "m2", "0", 901);
        store.save_message_mapping_if_absent(&fresh).await.unwrap();
        assert!(
            store
                .message_mapping_by_telegram(-100, 901)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn prune_deletes_in_bounded_batches_until_drained() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&remote_chat_key(), Some("group name"))
            .await
            .unwrap();

        // 5 expired rows with a batch of 2 forces three DELETE rounds (2 + 2 + 1); the last,
        // short round is what terminates the loop.
        for tg_msg_id in 900..905 {
            store
                .save_message_mapping(&mapping_draft(
                    remote_chat_id,
                    &format!("old-{tg_msg_id}"),
                    "0",
                    tg_msg_id,
                ))
                .await
                .unwrap();
        }
        let cutoff = 1_000_i64;
        sqlx::query("UPDATE message_mapping SET created_at = ?")
            .bind(cutoff - 1)
            .execute(store.pool())
            .await
            .unwrap();

        let deleted = store
            .prune_message_mappings_older_than_batched(cutoff, 2)
            .await
            .unwrap();

        assert_eq!(deleted, 5, "every expired row is drained across batches");
        for tg_msg_id in 900..905 {
            assert!(
                store
                    .message_mapping_by_telegram(-100, tg_msg_id)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn applies_store_commands_from_pipeline_effects() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&remote_chat_key(), Some("group name"))
            .await
            .unwrap();
        let draft = mapping_draft(remote_chat_id, "m1", "0", 900);

        store
            .apply_store_command(&StoreCommand::SaveMessageMapping(draft))
            .await
            .unwrap();
        store
            .apply_store_command(&StoreCommand::MarkRemoteMessageRecalled(
                RemoteResolvedMessageRef {
                    remote_chat_id,
                    msg_id: "m1".to_owned(),
                },
            ))
            .await
            .unwrap();

        let mapping = store
            .message_mapping_by_telegram(-100, 900)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mapping.status, MessageStatus::Recalled);
    }
}
