-- Secondary-index reshape, verified against every WHERE/ORDER BY in src/ (EXPLAIN QUERY PLAN,
-- 2026-07 audit):
--
-- * remote_peer_idx_updated_at has no consumer: the only updated_at read is search_remote_peers'
--   `ORDER BY updated_at DESC, id`, whose mixed-direction tiebreak a single-column b-tree cannot
--   serve (the planner full-scans + temp-sorts regardless), while every message-ingest
--   upsert_remote_peer rewrites the entry (updated_at changes on each call) — pure write
--   amplification in the hot path.
-- * remote_chat_idx_display_name is structurally dead: display_name is only ever matched with a
--   leading-wildcard `LIKE '%kw%'`, which a b-tree index can never serve.
-- * remote_chat_idx_remote_peer serves remote_peer_has_management_routed_chat (the group-badge
--   surface query, store/link.rs), which enters by peer id — without it the lookup falls back to
--   scanning via the (endpoint, remote_peer_id) index.
--
-- Every statement is idempotent (IF EXISTS / IF NOT EXISTS) so the migration can safely RE-run
-- against a DB already carrying the 0002 schema. That is a real recovery path, not tampering
-- paranoia — see the rollback note below.
--
-- ROLLBACK NOTE (first post-baseline migration): a binary embedding only 0001 refuses to start
-- against a DB that applied 0002 (sqlx VersionMissing). To roll the BINARY back past this
-- migration, run:  DELETE FROM _sqlx_migrations WHERE version = 2;
-- and roll back the binary. The DB then keeps the 0002-shaped indexes while its migration record
-- says 0001 — harmless to the old binary (it never used the dropped indexes; the added index is
-- inert), and the next upgrade re-runs 0002, which the idempotent statements absorb.
DROP INDEX IF EXISTS remote_peer_idx_updated_at;

DROP INDEX IF EXISTS remote_chat_idx_display_name;

CREATE INDEX IF NOT EXISTS remote_chat_idx_remote_peer
    ON remote_chat (remote_peer_id);
