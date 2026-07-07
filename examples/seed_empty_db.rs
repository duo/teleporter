//! Throwaway helper: produce a canonical EMPTY teleporter.db (schema + a correct `_sqlx_migrations`
//! row) using the app's OWN sqlx migrate path — no Telegram connection, no live boot. The resulting
//! file is the target that the data migration (tools/migrate_legacy.sql) loads into: because sqlx
//! validates the migration checksum, the `_sqlx_migrations` row must be byte-exact, and letting sqlx
//! write it here is bulletproof vs. hand-seeding.
//!
//!     cargo run --example seed_empty_db -- /tmp/teleporter.empty.db
use std::env;

#[tokio::main]
async fn main() {
    let path = env::args()
        .nth(1)
        .unwrap_or_else(|| "teleporter.empty.db".to_owned());
    let url = format!("sqlite://{path}");
    let store = teleporter::store::sqlite::SqliteStore::connect(&url)
        .await
        .expect("connect");
    store.migrate().await.expect("migrate");
    println!("seeded empty schema + _sqlx_migrations into {path}");
}
