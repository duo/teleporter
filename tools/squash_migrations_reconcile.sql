-- ============================================================================
-- One-time reconciliation of `_sqlx_migrations` after squashing migrations
-- 0002 (remote_sender_rule) and 0003 (message_mapping.remote_sender_id) into
-- the single baseline `migrations/0001_baseline_schema.sql`.
--
-- WHY
--   `sqlx::migrate!` re-validates, on every boot, that each migration recorded
--   in `_sqlx_migrations` still matches a local migration file by version AND
--   SHA-384 checksum, and errors on any applied version missing from the binary
--   (VersionMissing) or whose checksum differs (VersionMismatch). A DB that
--   already ran 0001/0002/0003 will, against a binary that now ships only the
--   merged 0001, refuse to start. The *schema* on such a DB is already correct
--   (0002/0003's table and column are present) — only this bookkeeping table
--   needs fixing. This script touches ONLY `_sqlx_migrations`, never schema/data.
--
-- WHEN
--   Run ONCE, app STOPPED (no writers), against a DB whose `_sqlx_migrations` is
--   EXACTLY versions {1,2,3} on the known-good baseline (v1 = ad529a55…). The
--   guard below ABORTS before any write otherwise (e.g. the older timestamp
--   migration lineage, a partial/dirty set, or a different v1 checksum) — that
--   case needs separate handling, never force it. A fresh DB needs nothing.
--
-- CHECKSUMS
--   NEW (merged single 0001, what the deploying binary embeds):
--     338eaafbf99cfc9277377109ef113c0318694f6bbeeba4090ab3e67b9aec5bdcf5067f7d2be217c2356e31eb9fd626a6
--   OLD (pre-squash 0001 baseline, the expected current v1 in prod):
--     ad529a55a2b059867d50db29a89ad05a8dbb61483c6a3c0b237342bf0e405a09f0fb34248b4e13cf77c95b585a490d54
--   Regenerate the NEW one if 0001 is ever edited:
--     shasum -a 384 migrations/0001_baseline_schema.sql
-- ============================================================================

.bail on

-- --- Pre-state guard: abort (CHECK fails -> .bail exits) BEFORE any write unless
-- --- _sqlx_migrations is exactly {1,2,3}, all successful, on the ad529a55 baseline.
CREATE TEMP TABLE _precheck (ok INTEGER NOT NULL CHECK (ok = 1));
INSERT INTO _precheck (ok) SELECT
        (SELECT count(*) FROM _sqlx_migrations) = 3
    AND (SELECT count(*) FROM _sqlx_migrations WHERE version NOT IN (1, 2, 3)) = 0
    AND (SELECT count(*) FROM _sqlx_migrations WHERE success <> 1) = 0
    AND (SELECT lower(hex(checksum)) FROM _sqlx_migrations WHERE version = 1)
        = 'ad529a55a2b059867d50db29a89ad05a8dbb61483c6a3c0b237342bf0e405a09f0fb34248b4e13cf77c95b585a490d54';

-- --- Reconcile (only reached if the guard passed): drop 0002/0003 rows, repoint
-- --- 0001 at the merged-baseline checksum. Wrapped so an error rolls back.
BEGIN;
DELETE FROM _sqlx_migrations WHERE version IN (2, 3);
UPDATE _sqlx_migrations
   SET checksum = X'338eaafbf99cfc9277377109ef113c0318694f6bbeeba4090ab3e67b9aec5bdcf5067f7d2be217c2356e31eb9fd626a6'
 WHERE version = 1;
COMMIT;

-- --- Verification: must print EXACTLY one row -> 1 | baseline schema | 1
SELECT version,
       description,
       lower(hex(checksum)) =
         '338eaafbf99cfc9277377109ef113c0318694f6bbeeba4090ab3e67b9aec5bdcf5067f7d2be217c2356e31eb9fd626a6'
         AS checksum_ok
  FROM _sqlx_migrations
 ORDER BY version;
