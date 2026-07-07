use sqlx::Row;

use crate::domain::{
    Endpoint, ImType, PeerType, RemoteChatId, RemoteChatKey, RemoteDeliveryTarget, RemotePeerId,
    RemotePeerKey,
};

use super::sqlite::{SqliteStore, StoreError, now_unix_seconds};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRemotePeer {
    pub id: RemotePeerId,
    pub key: RemotePeerKey,
    pub profile_name: Option<String>,
    pub avatar_url: Option<String>,
    pub avatar_hash: Option<String>,
}

/// One peer's profile fields for a batched [`SqliteStore::upsert_remote_peers_batch`] write. Owns its
/// strings (unlike the borrow-based [`SqliteStore::upsert_remote_peer`]) so a whole roster page can be
/// collected from the network FIRST, then written in a single transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePeerProfileUpsert {
    pub key: RemotePeerKey,
    pub profile_name: Option<String>,
    pub avatar_url: Option<String>,
    pub avatar_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRemoteChatLinkPage {
    pub total: u64,
    pub items: Vec<StoredRemoteChatLinkRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRemoteChatLinkRow {
    pub remote_chat_id: RemoteChatId,
    pub endpoint: String,
    pub peer_type: PeerType,
    pub remote_id: String,
    pub display_name: Option<String>,
    pub direct_link_id: Option<i64>,
    pub direct_link_tg_packed_type: Option<i32>,
    pub direct_link_tg_chat_id: Option<i64>,
}

/// A page of candidate senders for the `/rule` command's roster picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRemotePeerPage {
    pub total: u64,
    pub items: Vec<StoredRemotePeerRow>,
}

/// A single candidate sender row (always a user peer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRemotePeerRow {
    pub im_type: ImType,
    pub remote_id: String,
    pub profile_name: Option<String>,
}

impl SqliteStore {
    pub async fn upsert_remote_peer(
        &self,
        key: &RemotePeerKey,
        profile_name: Option<&str>,
        avatar_url: Option<&str>,
        avatar_hash: Option<&str>,
    ) -> Result<RemotePeerId, StoreError> {
        // Write-side size chokepoint: every writer (message/event resolvers AND profile refresh)
        // funnels through here, so a fabricated multi-MiB id can never be persisted regardless of
        // which path created the row. Reads never re-validate, so a legacy row still resolves.
        if !key.within_persistable_size() {
            return Err(StoreError::OversizedKey);
        }
        let now = now_unix_seconds();

        sqlx::query(
            r#"
            INSERT INTO remote_peer (
                im_type, peer_type, remote_id, profile_name, avatar_url,
                avatar_hash, created_at, updated_at
            )
            VALUES (?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(im_type, peer_type, remote_id) DO UPDATE SET
                profile_name = COALESCE(excluded.profile_name, remote_peer.profile_name),
                avatar_url = COALESCE(excluded.avatar_url, remote_peer.avatar_url),
                avatar_hash = COALESCE(excluded.avatar_hash, remote_peer.avatar_hash),
                updated_at = excluded.updated_at
            "#,
        )
        .bind(key.im_type.as_str())
        .bind(key.peer_type.as_str())
        .bind(&key.remote_id)
        .bind(profile_name)
        .bind(avatar_url)
        .bind(avatar_hash)
        .bind(now)
        .bind(now)
        .execute(self.pool())
        .await?;

        self.remote_peer_id(key).await
    }

    /// Batch-upsert many peers' profiles in a SINGLE transaction. The per-row [`Self::upsert_remote_peer`]
    /// autocommits — one commit (and, under `synchronous=FULL`, one fsync) each — so a 9k-member roster
    /// page issued thousands of separate commits. Under SQLite's single writer that serialized message
    /// `store` writes behind the roster storm and stalled the post-restart message burst (writes were
    /// taking 1-3s under contention). One transaction collapses those into a single commit while holding
    /// the write lock only briefly: the caller fetches the roster over the network FIRST, then hands a
    /// ready slice here — there is NO network round-trip inside the lock. A no-op for an empty slice.
    ///
    /// Semantics per row are identical to [`Self::upsert_remote_peer`] (same `ON CONFLICT` COALESCE), so
    /// a `None` field preserves the stored value. All rows share one `now` timestamp.
    pub async fn upsert_remote_peers_batch(
        &self,
        peers: &[RemotePeerProfileUpsert],
    ) -> Result<(), StoreError> {
        if peers.is_empty() {
            return Ok(());
        }
        let now = now_unix_seconds();
        let mut tx = self.pool().begin().await?;
        let mut skipped_oversized = 0usize;
        for peer in peers {
            // Skip (don't abort) an oversized entry: one fabricated member id in a roster page
            // must not drop the whole page's legitimate members. Same write-side cap as
            // `upsert_remote_peer`.
            if !peer.key.within_persistable_size() {
                skipped_oversized += 1;
                continue;
            }
            sqlx::query(
                r#"
                INSERT INTO remote_peer (
                    im_type, peer_type, remote_id, profile_name, avatar_url,
                    avatar_hash, created_at, updated_at
                )
                VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(im_type, peer_type, remote_id) DO UPDATE SET
                    profile_name = COALESCE(excluded.profile_name, remote_peer.profile_name),
                    avatar_url = COALESCE(excluded.avatar_url, remote_peer.avatar_url),
                    avatar_hash = COALESCE(excluded.avatar_hash, remote_peer.avatar_hash),
                    updated_at = excluded.updated_at
                "#,
            )
            .bind(peer.key.im_type.as_str())
            .bind(peer.key.peer_type.as_str())
            .bind(&peer.key.remote_id)
            .bind(peer.profile_name.as_deref())
            .bind(peer.avatar_url.as_deref())
            .bind(peer.avatar_hash.as_deref())
            .bind(now)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        if skipped_oversized > 0 {
            log::warn!(
                "skipped {skipped_oversized} roster peer(s) with an oversized platform id (cap \
                 {} bytes) — fabricated or corrupted ids from the OneBot peer",
                crate::domain::MAX_PERSISTABLE_KEY_COMPONENT_BYTES,
            );
        }
        Ok(())
    }

    pub async fn remote_peer_id(&self, key: &RemotePeerKey) -> Result<RemotePeerId, StoreError> {
        let id = sqlx::query_scalar(
            r#"
            SELECT id
            FROM remote_peer
            WHERE im_type = ? AND peer_type = ? AND remote_id = ?
            "#,
        )
        .bind(key.im_type.as_str())
        .bind(key.peer_type.as_str())
        .bind(&key.remote_id)
        .fetch_one(self.pool())
        .await?;

        Ok(RemotePeerId(id))
    }

    pub async fn remote_peer_by_key(
        &self,
        key: &RemotePeerKey,
    ) -> Result<Option<StoredRemotePeer>, StoreError> {
        let row = sqlx::query(
            r#"
            SELECT id, im_type, peer_type, remote_id, profile_name, avatar_url, avatar_hash
            FROM remote_peer
            WHERE im_type = ? AND peer_type = ? AND remote_id = ?
            "#,
        )
        .bind(key.im_type.as_str())
        .bind(key.peer_type.as_str())
        .bind(&key.remote_id)
        .fetch_optional(self.pool())
        .await?;

        row.map(row_to_remote_peer).transpose()
    }

    /// Avatar-refresh candidates, stalest first: `avatar_checked_at` is the rotation cursor
    /// (NULL = never checked, sorts first) and is advanced on each refresh outcome that runs a
    /// compare — changed, unchanged, or failed fetch — so successive limited pages sweep the whole
    /// table instead of re-reading the same first page. Peers with no `avatar_url` are excluded by
    /// the `WHERE` below (never candidates), and the rare `StaleUrl` race (URL changed between read
    /// and write) leaves the cursor for the next pass to pick up. The `_for_endpoint`/`_for_im_type`
    /// variants share the contract.
    pub async fn list_remote_peers_with_avatar_url(
        &self,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<StoredRemotePeer>, StoreError> {
        let rows = sqlx::query(
            r#"
            SELECT id, im_type, peer_type, remote_id, profile_name, avatar_url, avatar_hash
            FROM remote_peer
            WHERE avatar_url IS NOT NULL AND trim(avatar_url) <> ''
            ORDER BY COALESCE(avatar_checked_at, 0), id
            LIMIT ? OFFSET ?
            "#,
        )
        .bind(limit as i64)
        .bind(offset as i64)
        .fetch_all(self.pool())
        .await?;

        rows.into_iter().map(row_to_remote_peer).collect()
    }

    pub async fn list_remote_peers_with_avatar_url_for_endpoint(
        &self,
        endpoint: &Endpoint,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<StoredRemotePeer>, StoreError> {
        let rows = sqlx::query(
            r#"
            SELECT DISTINCT
                rp.id, rp.im_type, rp.peer_type, rp.remote_id,
                rp.profile_name, rp.avatar_url, rp.avatar_hash
            FROM remote_peer rp
            JOIN remote_chat rc ON rc.remote_peer_id = rp.id
            WHERE rc.endpoint = ?
              AND rp.avatar_url IS NOT NULL
              AND trim(rp.avatar_url) <> ''
            ORDER BY COALESCE(rp.avatar_checked_at, 0), rp.id
            LIMIT ? OFFSET ?
            "#,
        )
        .bind(endpoint.to_string())
        .bind(limit as i64)
        .bind(offset as i64)
        .fetch_all(self.pool())
        .await?;

        rows.into_iter().map(row_to_remote_peer).collect()
    }

    pub async fn list_remote_peers_with_avatar_url_for_im_type(
        &self,
        im_type: ImType,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<StoredRemotePeer>, StoreError> {
        let rows = sqlx::query(
            r#"
            SELECT id, im_type, peer_type, remote_id, profile_name, avatar_url, avatar_hash
            FROM remote_peer
            WHERE im_type = ?
              AND avatar_url IS NOT NULL
              AND trim(avatar_url) <> ''
            ORDER BY COALESCE(avatar_checked_at, 0), id
            LIMIT ? OFFSET ?
            "#,
        )
        .bind(im_type.as_str())
        .bind(limit as i64)
        .bind(offset as i64)
        .fetch_all(self.pool())
        .await?;

        rows.into_iter().map(row_to_remote_peer).collect()
    }

    /// Custom-emoji-refresh candidates, freshest `avatar_checked_at` FIRST: the emoji pass runs
    /// after the avatar pass and keys off `avatar_hash` changes, which can only happen on a peer
    /// the avatar pass just touched — so following the freshest page keeps the two passes paired
    /// while never-rechecked legacy peers surface as the avatar rotation reaches them. The
    /// `_for_endpoint`/`_for_im_type` variants share the contract.
    pub async fn list_remote_peers_with_avatar_hash(
        &self,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<StoredRemotePeer>, StoreError> {
        let rows = sqlx::query(
            r#"
            SELECT id, im_type, peer_type, remote_id, profile_name, avatar_url, avatar_hash
            FROM remote_peer
            WHERE avatar_hash IS NOT NULL AND trim(avatar_hash) <> ''
            ORDER BY COALESCE(avatar_checked_at, 0) DESC, id
            LIMIT ? OFFSET ?
            "#,
        )
        .bind(limit as i64)
        .bind(offset as i64)
        .fetch_all(self.pool())
        .await?;

        rows.into_iter().map(row_to_remote_peer).collect()
    }

    pub async fn list_remote_peers_with_avatar_hash_for_endpoint(
        &self,
        endpoint: &Endpoint,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<StoredRemotePeer>, StoreError> {
        let rows = sqlx::query(
            r#"
            SELECT DISTINCT
                rp.id, rp.im_type, rp.peer_type, rp.remote_id,
                rp.profile_name, rp.avatar_url, rp.avatar_hash
            FROM remote_peer rp
            JOIN remote_chat rc ON rc.remote_peer_id = rp.id
            WHERE rc.endpoint = ?
              AND rp.avatar_hash IS NOT NULL
              AND trim(rp.avatar_hash) <> ''
            ORDER BY COALESCE(rp.avatar_checked_at, 0) DESC, rp.id
            LIMIT ? OFFSET ?
            "#,
        )
        .bind(endpoint.to_string())
        .bind(limit as i64)
        .bind(offset as i64)
        .fetch_all(self.pool())
        .await?;

        rows.into_iter().map(row_to_remote_peer).collect()
    }

    pub async fn list_remote_peers_with_avatar_hash_for_im_type(
        &self,
        im_type: ImType,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<StoredRemotePeer>, StoreError> {
        let rows = sqlx::query(
            r#"
            SELECT id, im_type, peer_type, remote_id, profile_name, avatar_url, avatar_hash
            FROM remote_peer
            WHERE im_type = ?
              AND avatar_hash IS NOT NULL
              AND trim(avatar_hash) <> ''
            ORDER BY COALESCE(avatar_checked_at, 0) DESC, id
            LIMIT ? OFFSET ?
            "#,
        )
        .bind(im_type.as_str())
        .bind(limit as i64)
        .bind(offset as i64)
        .fetch_all(self.pool())
        .await?;

        rows.into_iter().map(row_to_remote_peer).collect()
    }

    /// Remote peers that ALREADY hold a custom-emoji slot (i.e. are already badged), for the given
    /// im_type. The BULK refresh uses this so it only keeps EXISTING badges' avatars current — new
    /// badges are created lazily by the message-triggered per-peer path (only senders who actually
    /// appear get badged), instead of bulk-badging the entire address book.
    pub async fn list_badged_remote_peers_for_im_type(
        &self,
        im_type: ImType,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<StoredRemotePeer>, StoreError> {
        let rows = sqlx::query(
            r#"
            SELECT rp.id, rp.im_type, rp.peer_type, rp.remote_id,
                   rp.profile_name, rp.avatar_url, rp.avatar_hash
            FROM remote_peer rp
            JOIN custom_emoji_slot slot ON slot.remote_peer_id = rp.id
            WHERE rp.im_type = ?
              AND rp.avatar_hash IS NOT NULL
              AND trim(rp.avatar_hash) <> ''
            ORDER BY COALESCE(rp.avatar_checked_at, 0) DESC, rp.id
            LIMIT ? OFFSET ?
            "#,
        )
        .bind(im_type.as_str())
        .bind(limit as i64)
        .bind(offset as i64)
        .fetch_all(self.pool())
        .await?;

        rows.into_iter().map(row_to_remote_peer).collect()
    }

    pub async fn update_remote_peer_avatar_hash_if_url(
        &self,
        remote_peer_id: RemotePeerId,
        avatar_url: &str,
        avatar_hash: &str,
    ) -> Result<bool, StoreError> {
        let now = now_unix_seconds();
        let result = sqlx::query(
            r#"
            UPDATE remote_peer
            SET avatar_hash = ?, avatar_checked_at = ?, updated_at = ?
            WHERE id = ? AND avatar_url = ?
            "#,
        )
        .bind(avatar_hash)
        .bind(now)
        .bind(now)
        .bind(remote_peer_id.0)
        .bind(avatar_url)
        .execute(self.pool())
        .await?;

        Ok(result.rows_affected() != 0)
    }

    pub async fn touch_remote_peer_avatar_checked_at(
        &self,
        remote_peer_id: RemotePeerId,
    ) -> Result<(), StoreError> {
        let now = now_unix_seconds();
        sqlx::query("UPDATE remote_peer SET avatar_checked_at = ? WHERE id = ?")
            .bind(now)
            .bind(remote_peer_id.0)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    pub async fn upsert_remote_chat(
        &self,
        key: &RemoteChatKey,
        display_name: Option<&str>,
    ) -> Result<RemoteChatId, StoreError> {
        // Write-side size chokepoint (covers the endpoint id too, which lands in
        // remote_chat.endpoint + its unique index). See `upsert_remote_peer`.
        if !key.within_persistable_size() {
            return Err(StoreError::OversizedKey);
        }
        let peer_key = key.peer_key();
        let peer_id = self.upsert_remote_peer(&peer_key, None, None, None).await?;
        let now = now_unix_seconds();

        sqlx::query(
            r#"
            INSERT INTO remote_chat (
                endpoint, remote_peer_id, display_name, created_at, updated_at
            )
            VALUES (?, ?, ?, ?, ?)
            ON CONFLICT(endpoint, remote_peer_id) DO UPDATE SET
                display_name = COALESCE(excluded.display_name, remote_chat.display_name),
                updated_at = excluded.updated_at
            "#,
        )
        .bind(key.endpoint.to_string())
        .bind(peer_id.0)
        .bind(display_name)
        .bind(now)
        .bind(now)
        .execute(self.pool())
        .await?;

        self.remote_chat_id(key).await
    }

    /// Look up a chat id WITHOUT creating it — the existence probe behind first-contact
    /// admission (`pipelines::NewChatAdmission`): known chats resolve here and are never charged;
    /// only a miss proceeds to the (admission-gated) upsert.
    pub async fn remote_chat_id_if_exists(
        &self,
        key: &RemoteChatKey,
    ) -> Result<Option<RemoteChatId>, StoreError> {
        let peer_key = key.peer_key();
        let id: Option<i64> = sqlx::query_scalar(
            r#"
            SELECT rc.id
            FROM remote_chat rc
            JOIN remote_peer rp ON rp.id = rc.remote_peer_id
            WHERE rc.endpoint = ?
              AND rp.im_type = ?
              AND rp.peer_type = ?
              AND rp.remote_id = ?
            "#,
        )
        .bind(key.endpoint.to_string())
        .bind(peer_key.im_type.as_str())
        .bind(peer_key.peer_type.as_str())
        .bind(&peer_key.remote_id)
        .fetch_optional(self.pool())
        .await?;
        Ok(id.map(RemoteChatId))
    }

    pub async fn remote_chat_id(&self, key: &RemoteChatKey) -> Result<RemoteChatId, StoreError> {
        let peer_key = key.peer_key();
        let id = sqlx::query_scalar(
            r#"
            SELECT rc.id
            FROM remote_chat rc
            JOIN remote_peer rp ON rp.id = rc.remote_peer_id
            WHERE rc.endpoint = ?
              AND rp.im_type = ?
              AND rp.peer_type = ?
              AND rp.remote_id = ?
            "#,
        )
        .bind(key.endpoint.to_string())
        .bind(peer_key.im_type.as_str())
        .bind(peer_key.peer_type.as_str())
        .bind(&peer_key.remote_id)
        .fetch_one(self.pool())
        .await?;

        Ok(RemoteChatId(id))
    }

    /// The display name (group name / contact name) for a remote chat, falling back to the peer's
    /// profile name. Used to label messages routed to the management chat. Returns `None` when the
    /// name has not been resolved yet (e.g. before the first profile refresh).
    pub async fn remote_chat_display_name(
        &self,
        remote_chat_id: RemoteChatId,
    ) -> Result<Option<String>, StoreError> {
        let name = sqlx::query_scalar::<_, Option<String>>(
            r#"
            SELECT COALESCE(rc.display_name, rp.profile_name)
            FROM remote_chat rc
            JOIN remote_peer rp ON rp.id = rc.remote_peer_id
            WHERE rc.id = ?
            "#,
        )
        .bind(remote_chat_id.0)
        .fetch_optional(self.pool())
        .await?
        .flatten();

        Ok(name)
    }

    pub async fn remote_delivery_target(
        &self,
        remote_chat_id: RemoteChatId,
    ) -> Result<RemoteDeliveryTarget, StoreError> {
        let row = sqlx::query(
            r#"
            SELECT rc.endpoint, rp.peer_type, rp.remote_id
            FROM remote_chat rc
            JOIN remote_peer rp ON rp.id = rc.remote_peer_id
            WHERE rc.id = ?
            "#,
        )
        .bind(remote_chat_id.0)
        .fetch_one(self.pool())
        .await?;

        let peer_type_value: String = row.try_get("peer_type")?;
        let peer_type = peer_type_value
            .parse::<PeerType>()
            .map_err(|_| StoreError::InvalidPeerType(peer_type_value))?;
        let endpoint_value: String = row.try_get("endpoint")?;
        let endpoint = endpoint_value
            .parse::<Endpoint>()
            .map_err(|_| StoreError::InvalidEndpoint(endpoint_value))?;
        Ok(RemoteDeliveryTarget::new(
            endpoint,
            remote_chat_id,
            peer_type,
            row.try_get::<String, _>("remote_id")?,
        ))
    }

    pub async fn list_remote_chats_for_link(
        &self,
        keyword: Option<&str>,
        limit: u64,
        offset: u64,
    ) -> Result<StoredRemoteChatLinkPage, StoreError> {
        // Escape the user keyword's LIKE metacharacters (`%`, `_`, and the `\` escape char itself)
        // before wrapping in `%...%`, and declare `ESCAPE '\'` on every clause — otherwise a search
        // for e.g. `100%` or `a_b` would match far more rows than the literal substring.
        let pattern = keyword.map(|value| {
            let escaped = value
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            format!("%{escaped}%")
        });
        let total: i64 = sqlx::query_scalar(
            r#"
            SELECT COUNT(*)
            FROM remote_chat rc
            JOIN remote_peer rp ON rp.id = rc.remote_peer_id
            WHERE ? IS NULL
               OR rc.endpoint LIKE ? ESCAPE '\'
               OR rc.display_name LIKE ? ESCAPE '\'
               OR rp.profile_name LIKE ? ESCAPE '\'
               OR rp.remote_id LIKE ? ESCAPE '\'
            "#,
        )
        .bind(&pattern)
        .bind(&pattern)
        .bind(&pattern)
        .bind(&pattern)
        .bind(&pattern)
        .fetch_one(self.pool())
        .await?;

        let rows = sqlx::query(
            r#"
            SELECT
                rc.id AS remote_chat_id,
                rc.endpoint,
                rp.peer_type,
                rp.remote_id,
                COALESCE(rc.display_name, rp.profile_name) AS display_name,
                dl.id AS direct_link_id,
                dl.tg_packed_type AS direct_link_tg_packed_type,
                dl.tg_chat_id AS direct_link_tg_chat_id
            FROM remote_chat rc
            JOIN remote_peer rp ON rp.id = rc.remote_peer_id
            LEFT JOIN direct_link dl ON dl.remote_chat_id = rc.id
            WHERE ? IS NULL
               OR rc.endpoint LIKE ? ESCAPE '\'
               OR rc.display_name LIKE ? ESCAPE '\'
               OR rp.profile_name LIKE ? ESCAPE '\'
               OR rp.remote_id LIKE ? ESCAPE '\'
            ORDER BY rc.id
            LIMIT ? OFFSET ?
            "#,
        )
        .bind(&pattern)
        .bind(&pattern)
        .bind(&pattern)
        .bind(&pattern)
        .bind(&pattern)
        .bind(limit as i64)
        .bind(offset as i64)
        .fetch_all(self.pool())
        .await?;

        let items = rows
            .into_iter()
            .map(row_to_remote_chat_link_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(StoredRemoteChatLinkPage {
            total: total as u64,
            items,
        })
    }

    /// Search the cached sender roster (USER peers only) by display name or remote id, paged like
    /// [`Self::list_remote_chats_for_link`]. `keyword=None` lists all user peers. Backs the `/rule`
    /// roster picker. Same LIKE-metacharacter escaping as the link picker.
    pub async fn search_remote_peers(
        &self,
        keyword: Option<&str>,
        limit: u64,
        offset: u64,
    ) -> Result<StoredRemotePeerPage, StoreError> {
        let pattern = keyword.map(|value| {
            let escaped = value
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            format!("%{escaped}%")
        });
        let total: i64 = sqlx::query_scalar(
            r#"
            SELECT COUNT(*)
            FROM remote_peer
            WHERE peer_type = 'user'
              AND (? IS NULL
                   OR profile_name LIKE ? ESCAPE '\'
                   OR remote_id LIKE ? ESCAPE '\')
            "#,
        )
        .bind(&pattern)
        .bind(&pattern)
        .bind(&pattern)
        .fetch_one(self.pool())
        .await?;

        let rows = sqlx::query(
            r#"
            SELECT im_type, remote_id, profile_name
            FROM remote_peer
            WHERE peer_type = 'user'
              AND (? IS NULL
                   OR profile_name LIKE ? ESCAPE '\'
                   OR remote_id LIKE ? ESCAPE '\')
            ORDER BY updated_at DESC, id
            LIMIT ? OFFSET ?
            "#,
        )
        .bind(&pattern)
        .bind(&pattern)
        .bind(&pattern)
        .bind(limit as i64)
        .bind(offset as i64)
        .fetch_all(self.pool())
        .await?;

        let items = rows
            .into_iter()
            .map(row_to_remote_peer_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(StoredRemotePeerPage {
            total: total as u64,
            items,
        })
    }

    /// Resolve a `RemoteChatId` back to its `RemoteChatKey` (endpoint + peer kind + remote id). Used
    /// when a `/rule` reply targets a PRIVATE chat: the chat IS the sender, so this yields the sender
    /// directly. Returns `None` for an unknown id.
    pub async fn remote_chat_by_id(
        &self,
        remote_chat_id: RemoteChatId,
    ) -> Result<Option<RemoteChatKey>, StoreError> {
        let row = sqlx::query(
            r#"
            SELECT rc.endpoint, rp.peer_type, rp.remote_id
            FROM remote_chat rc
            JOIN remote_peer rp ON rp.id = rc.remote_peer_id
            WHERE rc.id = ?
            "#,
        )
        .bind(remote_chat_id.0)
        .fetch_optional(self.pool())
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };
        let endpoint_value: String = row.try_get("endpoint")?;
        let endpoint = endpoint_value
            .parse::<Endpoint>()
            .map_err(|_| StoreError::InvalidEndpoint(endpoint_value))?;
        let peer_type_value: String = row.try_get("peer_type")?;
        let peer_type = peer_type_value
            .parse::<PeerType>()
            .map_err(|_| StoreError::InvalidPeerType(peer_type_value))?;
        Ok(Some(RemoteChatKey::new(
            endpoint,
            peer_type,
            row.try_get::<String, _>("remote_id")?,
        )))
    }
}

fn row_to_remote_peer_row(row: sqlx::sqlite::SqliteRow) -> Result<StoredRemotePeerRow, StoreError> {
    let im_type_value: String = row.try_get("im_type")?;
    let im_type = im_type_value
        .parse()
        .map_err(|_| StoreError::InvalidImType(im_type_value))?;
    Ok(StoredRemotePeerRow {
        im_type,
        remote_id: row.try_get("remote_id")?,
        profile_name: row.try_get("profile_name")?,
    })
}

pub(crate) fn row_to_remote_peer(
    row: sqlx::sqlite::SqliteRow,
) -> Result<StoredRemotePeer, StoreError> {
    let im_type_value: String = row.try_get("im_type")?;
    let im_type = im_type_value
        .parse()
        .map_err(|_| StoreError::InvalidImType(im_type_value))?;
    let peer_type_value: String = row.try_get("peer_type")?;
    let peer_type = peer_type_value
        .parse()
        .map_err(|_| StoreError::InvalidPeerType(peer_type_value))?;

    Ok(StoredRemotePeer {
        id: RemotePeerId(row.try_get("id")?),
        key: RemotePeerKey::new(im_type, peer_type, row.try_get::<String, _>("remote_id")?),
        profile_name: row.try_get("profile_name")?,
        avatar_url: row.try_get("avatar_url")?,
        avatar_hash: row.try_get("avatar_hash")?,
    })
}

fn row_to_remote_chat_link_row(
    row: sqlx::sqlite::SqliteRow,
) -> Result<StoredRemoteChatLinkRow, StoreError> {
    let peer_type_value: String = row.try_get("peer_type")?;
    let peer_type = peer_type_value
        .parse::<PeerType>()
        .map_err(|_| StoreError::InvalidPeerType(peer_type_value))?;

    Ok(StoredRemoteChatLinkRow {
        remote_chat_id: RemoteChatId(row.try_get("remote_chat_id")?),
        endpoint: row.try_get("endpoint")?,
        peer_type,
        remote_id: row.try_get("remote_id")?,
        display_name: row.try_get("display_name")?,
        direct_link_id: row.try_get("direct_link_id")?,
        direct_link_tg_packed_type: row.try_get("direct_link_tg_packed_type")?,
        direct_link_tg_chat_id: row.try_get("direct_link_tg_chat_id")?,
    })
}

#[cfg(test)]
mod tests {
    use crate::domain::{Endpoint, ImType, PeerType, RemoteChatKey, RemotePeerKey};
    use crate::store::{RemotePeerProfileUpsert, SqliteStore};

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    fn remote_chat_key() -> RemoteChatKey {
        RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "42")
    }

    #[tokio::test]
    async fn migration_creates_schema_and_upserts_remote_chat() {
        let store = migrated_store().await;
        let key = remote_chat_key();

        let first = store
            .upsert_remote_chat(&key, Some("group name"))
            .await
            .unwrap();
        let second = store
            .upsert_remote_chat(&key, Some("renamed group"))
            .await
            .unwrap();

        assert_eq!(first, second);
        assert_eq!(store.remote_chat_id(&key).await.unwrap(), first);
    }

    #[tokio::test]
    async fn remote_chat_display_name_reads_name_and_falls_back_to_profile() {
        let store = migrated_store().await;
        let key = remote_chat_key();

        // No name yet → None.
        let remote_chat_id = store.upsert_remote_chat(&key, None).await.unwrap();
        assert_eq!(
            store
                .remote_chat_display_name(remote_chat_id)
                .await
                .unwrap(),
            None
        );

        // Chat display name takes precedence.
        store
            .upsert_remote_chat(&key, Some("我的群"))
            .await
            .unwrap();
        assert_eq!(
            store
                .remote_chat_display_name(remote_chat_id)
                .await
                .unwrap(),
            Some("我的群".to_owned())
        );
    }

    #[tokio::test]
    async fn remote_chat_display_name_falls_back_to_peer_profile_name() {
        let store = migrated_store().await;
        let key = remote_chat_key();
        // Peer has a profile name but the chat row has no display name of its own.
        store
            .upsert_remote_peer(&key.peer_key(), Some("Peer Group"), None, None)
            .await
            .unwrap();
        let remote_chat_id = store.upsert_remote_chat(&key, None).await.unwrap();

        assert_eq!(
            store
                .remote_chat_display_name(remote_chat_id)
                .await
                .unwrap(),
            Some("Peer Group".to_owned())
        );
    }

    #[tokio::test]
    async fn remote_delivery_target_reads_peer_kind_and_remote_id() {
        let store = migrated_store().await;
        let key = remote_chat_key();
        let remote_chat_id = store
            .upsert_remote_chat(&key, Some("group name"))
            .await
            .unwrap();

        let target = store.remote_delivery_target(remote_chat_id).await.unwrap();

        assert_eq!(target.endpoint, key.endpoint);
        assert_eq!(target.remote_chat_id, remote_chat_id);
        assert_eq!(target.peer_type, PeerType::Group);
        assert_eq!(target.remote_id, "42");
    }

    #[tokio::test]
    async fn remote_chat_upsert_does_not_clear_existing_peer_profile() {
        let store = migrated_store().await;
        let key = remote_chat_key();
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::Group, "42");

        store
            .upsert_remote_peer(
                &peer_key,
                Some("profile name"),
                Some("https://example.com/avatar.png"),
                Some("hash1"),
            )
            .await
            .unwrap();
        store
            .upsert_remote_chat(&key, Some("group name"))
            .await
            .unwrap();

        let row: (String, String, String) = sqlx::query_as(
            r#"
            SELECT profile_name, avatar_url, avatar_hash
            FROM remote_peer
            WHERE im_type = 'qq' AND peer_type = 'group' AND remote_id = '42'
            "#,
        )
        .fetch_one(store.pool())
        .await
        .unwrap();

        assert_eq!(row.0, "profile name");
        assert_eq!(row.1, "https://example.com/avatar.png");
        assert_eq!(row.2, "hash1");
    }

    #[tokio::test]
    async fn avatar_url_candidates_rotate_stalest_checked_first() {
        let store = migrated_store().await;
        for remote_id in ["1", "2", "3"] {
            store
                .upsert_remote_peer(
                    &RemotePeerKey::new(ImType::Qq, PeerType::User, remote_id),
                    None,
                    Some("https://example.com/a.png"),
                    None,
                )
                .await
                .unwrap();
        }

        let page = store.list_remote_peers_with_avatar_url(3, 0).await.unwrap();
        let order: Vec<_> = page.iter().map(|p| p.key.remote_id.as_str()).collect();
        assert_eq!(order, ["1", "2", "3"]);

        // Checking a peer advances the rotation cursor: it moves to the back of the page.
        store
            .touch_remote_peer_avatar_checked_at(page[0].id)
            .await
            .unwrap();
        let page = store.list_remote_peers_with_avatar_url(3, 0).await.unwrap();
        let order: Vec<_> = page.iter().map(|p| p.key.remote_id.as_str()).collect();
        assert_eq!(order, ["2", "3", "1"]);
    }

    #[tokio::test]
    async fn avatar_hash_candidates_order_freshest_checked_first() {
        let store = migrated_store().await;
        for remote_id in ["1", "2"] {
            store
                .upsert_remote_peer(
                    &RemotePeerKey::new(ImType::Qq, PeerType::User, remote_id),
                    None,
                    Some("https://example.com/a.png"),
                    Some("hash"),
                )
                .await
                .unwrap();
        }

        let page = store
            .list_remote_peers_with_avatar_hash(2, 0)
            .await
            .unwrap();
        store
            .touch_remote_peer_avatar_checked_at(page[1].id)
            .await
            .unwrap();

        // The custom-emoji pass follows the page the avatar pass just touched.
        let page = store
            .list_remote_peers_with_avatar_hash(2, 0)
            .await
            .unwrap();
        let order: Vec<_> = page.iter().map(|p| p.key.remote_id.as_str()).collect();
        assert_eq!(order, ["2", "1"]);
    }

    #[tokio::test]
    async fn lists_remote_peers_with_avatar_url() {
        let store = migrated_store().await;
        let with_avatar = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        let without_avatar = RemotePeerKey::new(ImType::Qq, PeerType::User, "10002");
        let blank_avatar = RemotePeerKey::new(ImType::Qq, PeerType::User, "10003");

        store
            .upsert_remote_peer(
                &with_avatar,
                Some("Alice"),
                Some("https://example.com/alice.png"),
                Some("hash1"),
            )
            .await
            .unwrap();
        store
            .upsert_remote_peer(&without_avatar, Some("Bob"), None, None)
            .await
            .unwrap();
        store
            .upsert_remote_peer(&blank_avatar, Some("Carol"), Some("  "), None)
            .await
            .unwrap();

        let peers = store
            .list_remote_peers_with_avatar_url(10, 0)
            .await
            .unwrap();

        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].key, with_avatar);
        assert_eq!(peers[0].profile_name.as_deref(), Some("Alice"));
        assert_eq!(
            peers[0].avatar_url.as_deref(),
            Some("https://example.com/alice.png")
        );
        assert_eq!(peers[0].avatar_hash.as_deref(), Some("hash1"));
    }

    #[tokio::test]
    async fn lists_remote_peers_with_avatar_url_for_endpoint() {
        let store = migrated_store().await;
        let first_endpoint = Endpoint::new(ImType::Qq, "10001");
        let second_endpoint = Endpoint::new(ImType::Qq, "20001");
        let shared_peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "42");
        let first_only = RemoteChatKey::new(first_endpoint.clone(), PeerType::Group, "100");
        let second_only = RemoteChatKey::new(second_endpoint.clone(), PeerType::Group, "200");

        store
            .upsert_remote_peer(
                &shared_peer_key,
                Some("Shared"),
                Some("https://example.com/shared.png"),
                None,
            )
            .await
            .unwrap();
        store
            .upsert_remote_chat(
                &RemoteChatKey::new(first_endpoint.clone(), PeerType::User, "42"),
                Some("Shared"),
            )
            .await
            .unwrap();
        store
            .upsert_remote_chat(
                &RemoteChatKey::new(second_endpoint, PeerType::User, "42"),
                Some("Shared"),
            )
            .await
            .unwrap();
        store
            .upsert_remote_peer(
                &first_only.peer_key(),
                Some("First Group"),
                Some("https://example.com/first.png"),
                None,
            )
            .await
            .unwrap();
        store
            .upsert_remote_chat(&first_only, Some("First Group"))
            .await
            .unwrap();
        store
            .upsert_remote_peer(
                &second_only.peer_key(),
                Some("Second Group"),
                Some("https://example.com/second.png"),
                None,
            )
            .await
            .unwrap();
        store
            .upsert_remote_chat(&second_only, Some("Second Group"))
            .await
            .unwrap();

        let peers = store
            .list_remote_peers_with_avatar_url_for_endpoint(&first_endpoint, 10, 0)
            .await
            .unwrap();

        assert_eq!(
            peers
                .iter()
                .map(|peer| peer.key.remote_id.as_str())
                .collect::<Vec<_>>(),
            vec!["42", "100"]
        );
    }

    #[tokio::test]
    async fn lists_remote_peers_with_avatar_url_for_im_type_without_chat_membership() {
        let store = migrated_store().await;
        let qq_member = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        let wechat_member = RemotePeerKey::new(ImType::WeChat, PeerType::User, "wxid_alice");

        store
            .upsert_remote_peer(
                &qq_member,
                Some("QQ Alice"),
                Some("https://example.com/qq-alice.png"),
                None,
            )
            .await
            .unwrap();
        store
            .upsert_remote_peer(
                &wechat_member,
                Some("WeChat Alice"),
                Some("https://example.com/wechat-alice.png"),
                None,
            )
            .await
            .unwrap();

        let peers = store
            .list_remote_peers_with_avatar_url_for_im_type(ImType::Qq, 10, 0)
            .await
            .unwrap();

        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].key, qq_member);
    }

    #[tokio::test]
    async fn avatar_hash_update_is_guarded_by_avatar_url() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        let remote_peer_id = store
            .upsert_remote_peer(
                &peer_key,
                Some("Alice"),
                Some("https://example.com/old.png"),
                Some("old-hash"),
            )
            .await
            .unwrap();

        let stale = store
            .update_remote_peer_avatar_hash_if_url(
                remote_peer_id,
                "https://example.com/new.png",
                "new-hash",
            )
            .await
            .unwrap();
        let current = store
            .update_remote_peer_avatar_hash_if_url(
                remote_peer_id,
                "https://example.com/old.png",
                "new-hash",
            )
            .await
            .unwrap();
        let peer = store.remote_peer_by_key(&peer_key).await.unwrap().unwrap();

        assert!(!stale);
        assert!(current);
        assert_eq!(peer.avatar_hash.as_deref(), Some("new-hash"));
    }

    #[tokio::test]
    async fn upsert_remote_peers_batch_inserts_all_and_coalesces_like_single_row() {
        let store = migrated_store().await;
        // An empty batch is a no-op (and must not open an empty transaction error).
        store.upsert_remote_peers_batch(&[]).await.unwrap();

        let alice = RemotePeerKey::new(ImType::WeChat, PeerType::User, "alice");
        let bob = RemotePeerKey::new(ImType::WeChat, PeerType::User, "bob");

        // Seed alice (with a hash) via the single-row path so we can prove the batch's `ON CONFLICT`
        // COALESCE preserves a stored value when the batch row carries `None`.
        store
            .upsert_remote_peer(&alice, Some("Alice"), Some("url:a"), Some("hash:a"))
            .await
            .unwrap();

        store
            .upsert_remote_peers_batch(&[
                RemotePeerProfileUpsert {
                    key: alice.clone(),
                    profile_name: Some("Alice 2".to_owned()),
                    avatar_url: Some("url:a2".to_owned()),
                    avatar_hash: None, // preserves the existing hash:a, exactly like upsert_remote_peer
                },
                RemotePeerProfileUpsert {
                    key: bob.clone(),
                    profile_name: Some("Bob".to_owned()),
                    avatar_url: Some("url:b".to_owned()),
                    avatar_hash: None,
                },
            ])
            .await
            .unwrap();

        let alice_row = store.remote_peer_by_key(&alice).await.unwrap().unwrap();
        assert_eq!(alice_row.profile_name.as_deref(), Some("Alice 2"));
        assert_eq!(alice_row.avatar_url.as_deref(), Some("url:a2"));
        assert_eq!(alice_row.avatar_hash.as_deref(), Some("hash:a"));

        let bob_row = store.remote_peer_by_key(&bob).await.unwrap().unwrap();
        assert_eq!(bob_row.profile_name.as_deref(), Some("Bob"));
        assert_eq!(bob_row.avatar_url.as_deref(), Some("url:b"));
        assert_eq!(bob_row.avatar_hash, None);
    }

    #[tokio::test]
    async fn lists_remote_chats_for_link_with_keyword_and_link_state() {
        let store = migrated_store().await;
        let alpha_id = store
            .upsert_remote_chat(&remote_chat_key(), Some("Alpha group"))
            .await
            .unwrap();
        let beta_key = RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::User, "43");
        let beta_id = store
            .upsert_remote_chat(&beta_key, Some("Beta user"))
            .await
            .unwrap();
        store.upsert_direct_link(2, -100, alpha_id).await.unwrap();

        let all = store.list_remote_chats_for_link(None, 10, 0).await.unwrap();
        assert_eq!(all.total, 2);
        assert_eq!(all.items[0].remote_chat_id, alpha_id);
        assert_eq!(all.items[0].display_name.as_deref(), Some("Alpha group"));
        assert!(all.items[0].direct_link_id.is_some());
        assert_eq!(all.items[0].direct_link_tg_chat_id, Some(-100));

        let filtered = store
            .list_remote_chats_for_link(Some("Beta"), 10, 0)
            .await
            .unwrap();
        assert_eq!(filtered.total, 1);
        assert_eq!(filtered.items[0].remote_chat_id, beta_id);
        assert_eq!(filtered.items[0].peer_type, PeerType::User);
        assert_eq!(filtered.items[0].direct_link_id, None);
    }

    #[tokio::test]
    async fn list_remote_chats_for_link_treats_like_wildcards_literally() {
        let store = migrated_store().await;
        let endpoint = Endpoint::new(ImType::Qq, "10001");
        let percent_id = store
            .upsert_remote_chat(
                &RemoteChatKey::new(endpoint.clone(), PeerType::Group, "42"),
                Some("100% off"),
            )
            .await
            .unwrap();
        let underscore_id = store
            .upsert_remote_chat(
                &RemoteChatKey::new(endpoint.clone(), PeerType::User, "43"),
                Some("a_b group"),
            )
            .await
            .unwrap();
        store
            .upsert_remote_chat(
                &RemoteChatKey::new(endpoint, PeerType::User, "44"),
                Some("plain group"),
            )
            .await
            .unwrap();

        // A bare "%" must match the LITERAL percent (only the "100% off" row), not act as a
        // match-everything wildcard — the unescaped query returned all three rows here.
        let percent = store
            .list_remote_chats_for_link(Some("%"), 10, 0)
            .await
            .unwrap();
        assert_eq!(percent.total, 1);
        assert_eq!(percent.items[0].remote_chat_id, percent_id);

        // Likewise "_" matches only the literal underscore row, not every name of length >= 1.
        let underscore = store
            .list_remote_chats_for_link(Some("_"), 10, 0)
            .await
            .unwrap();
        assert_eq!(underscore.total, 1);
        assert_eq!(underscore.items[0].remote_chat_id, underscore_id);
    }
}
