use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

#[derive(Debug, Clone)]
pub struct SqliteStore {
    pool: SqlitePool,
}

pub const DEFAULT_SQLITE_MAX_CONNECTIONS: u32 = 1;
pub const DEFAULT_SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteStoreConfig {
    pub database_url: String,
    pub max_connections: u32,
    pub busy_timeout: Duration,
    pub journal_mode: Option<SqliteJournalMode>,
    pub create_if_missing: bool,
}

impl SqliteStoreConfig {
    pub fn new(database_url: impl Into<String>) -> Self {
        let database_url = database_url.into();
        let journal_mode = if sqlite_url_is_in_memory(&database_url) {
            None
        } else {
            Some(SqliteJournalMode::Wal)
        };

        Self {
            database_url,
            max_connections: DEFAULT_SQLITE_MAX_CONNECTIONS,
            busy_timeout: DEFAULT_SQLITE_BUSY_TIMEOUT,
            journal_mode,
            create_if_missing: true,
        }
    }

    pub fn in_memory() -> Self {
        Self::new("sqlite::memory:")
    }

    pub fn with_max_connections(mut self, max_connections: u32) -> Self {
        self.max_connections = max_connections;
        self
    }

    pub fn with_busy_timeout(mut self, busy_timeout: Duration) -> Self {
        self.busy_timeout = busy_timeout;
        self
    }

    pub fn with_journal_mode(mut self, journal_mode: Option<SqliteJournalMode>) -> Self {
        self.journal_mode = journal_mode;
        self
    }

    fn connect_options(&self) -> Result<SqliteConnectOptions, StoreError> {
        let mut options = SqliteConnectOptions::from_str(&self.database_url)?
            .foreign_keys(true)
            .busy_timeout(self.busy_timeout)
            .create_if_missing(self.create_if_missing);

        if let Some(journal_mode) = self.journal_mode {
            options = options.journal_mode(journal_mode);
            // WAL + synchronous=NORMAL is the documented safe pairing: the WAL is fsynced only at a
            // checkpoint, not on every commit. This removes the per-commit fsync that made the
            // startup roster-upsert storm serialize behind the single writer (writes were taking
            // 1-3s under contention). The only durability trade is that a hard OS/power crash may
            // lose the last few committed transactions — never corruption — and the bridge re-syncs
            // catch-up on restart anyway, so the trade is safe here. Left at the default (FULL) for
            // non-WAL journal modes, where NORMAL is NOT crash-safe.
            if journal_mode == SqliteJournalMode::Wal {
                options = options.synchronous(SqliteSynchronous::Normal);
            }
        }

        Ok(options)
    }
}

impl SqliteStore {
    pub async fn connect(database_url: &str) -> Result<Self, StoreError> {
        Self::connect_with_config(SqliteStoreConfig::new(database_url)).await
    }

    pub async fn connect_with_config(config: SqliteStoreConfig) -> Result<Self, StoreError> {
        let options = config.connect_options()?;
        let pool = SqlitePoolOptions::new()
            .max_connections(config.max_connections)
            .connect_with(options)
            .await?;
        Ok(Self { pool })
    }

    pub async fn in_memory() -> Result<Self, StoreError> {
        Self::connect_with_config(SqliteStoreConfig::in_memory()).await
    }

    pub async fn migrate(&self) -> Result<(), StoreError> {
        sqlx::migrate!("./migrations").run(&self.pool).await?;
        Ok(())
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("migration error: {0}")]
    Migration(#[from] sqlx::migrate::MigrateError),

    #[error("invalid message_mapping.status value: {0}")]
    InvalidMessageStatus(i32),

    #[error("invalid remote_peer.im_type value: {0}")]
    InvalidImType(String),

    #[error("invalid remote_peer.peer_type value: {0}")]
    InvalidPeerType(String),

    #[error("invalid remote_chat.endpoint value: {0}")]
    InvalidEndpoint(String),

    #[error(
        "refusing to persist an oversized chat/peer key component (a fabricated or corrupted \
         platform id / endpoint id exceeding the size cap)"
    )]
    OversizedKey,

    #[error("direct_link cannot target archive root chat: {0}")]
    DirectLinkUsesArchiveChat(i64),

    #[error("endpoint_archive cannot reuse direct_link chat: {0}")]
    ArchiveUsesDirectLinkChat(i64),

    #[error("record was not readable after write")]
    MissingAfterWrite,
}

pub(crate) fn now_unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time must be after UNIX_EPOCH")
        .as_secs() as i64
}

fn sqlite_url_is_in_memory(database_url: &str) -> bool {
    database_url == "sqlite::memory:" || database_url.contains("mode=memory")
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use sqlx::sqlite::SqliteJournalMode;

    use super::{SqliteStore, SqliteStoreConfig};

    fn temp_db_url(name: &str) -> (std::path::PathBuf, String) {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("teleporter-{name}-{unique}.sqlite"));
        let url = format!("sqlite://{}", path.display());
        (path, url)
    }

    fn remove_sqlite_files(path: &Path) {
        let _ = fs::remove_file(path);
        let _ = fs::remove_file(path.with_extension("sqlite-wal"));
        let _ = fs::remove_file(path.with_extension("sqlite-shm"));
    }

    #[test]
    fn store_config_defaults_to_wal_for_file_and_no_journal_override_for_memory() {
        assert_eq!(
            SqliteStoreConfig::new("sqlite://teleporter.db").journal_mode,
            Some(SqliteJournalMode::Wal)
        );
        assert_eq!(SqliteStoreConfig::in_memory().journal_mode, None);
    }

    #[tokio::test]
    async fn connect_config_enables_foreign_keys_and_busy_timeout() {
        let store = SqliteStore::connect_with_config(
            SqliteStoreConfig::in_memory().with_busy_timeout(Duration::from_millis(2500)),
        )
        .await
        .unwrap();

        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(store.pool())
            .await
            .unwrap();
        let busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(store.pool())
            .await
            .unwrap();

        assert_eq!(foreign_keys, 1);
        assert_eq!(busy_timeout, 2500);
    }

    #[tokio::test]
    async fn file_database_connect_uses_wal_by_default() {
        let (path, url) = temp_db_url("wal");
        let store = SqliteStore::connect_with_config(SqliteStoreConfig::new(url))
            .await
            .unwrap();

        let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(store.pool())
            .await
            .unwrap();

        store.pool().close().await;
        remove_sqlite_files(&path);

        assert_eq!(journal_mode.to_lowercase(), "wal");
    }

    #[tokio::test]
    async fn wal_file_database_uses_synchronous_normal() {
        // WAL pairs with synchronous=NORMAL (1): fsync only at checkpoint, not per commit. This is the
        // safe pairing and the lever that keeps the startup roster-upsert storm off the critical path.
        let (path, url) = temp_db_url("sync");
        let store = SqliteStore::connect_with_config(SqliteStoreConfig::new(url))
            .await
            .unwrap();

        let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .fetch_one(store.pool())
            .await
            .unwrap();

        store.pool().close().await;
        remove_sqlite_files(&path);

        assert_eq!(
            synchronous, 1,
            "WAL file DB should use synchronous=NORMAL (1)"
        );
    }
}
