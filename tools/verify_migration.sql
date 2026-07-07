-- ============================================================================
-- Post-migration verification for migrate_legacy.sql.
-- Run AFTER the migration, from the same staging dir (legacy snapshot named porter.db):
--     sqlite3 teleporter.db < verify_migration.sql ; echo "exit=$?"
-- Prints per-table counts, lists any failed invariant, and EXITS NON-ZERO if any
-- assertion failed (so it can gate an automated cutover).
-- ============================================================================

.bail on
.mode column
.headers on

ATTACH DATABASE 'porter.db' AS old;
PRAGMA foreign_keys = ON;

-- ---- Informational: migrated vs legacy row counts ----
SELECT 'remote_peer'      AS table_, count(*) AS migrated, NULL          AS legacy FROM remote_peer
UNION ALL SELECT 'remote_chat',      count(*), (SELECT count(*) FROM old.remote_chat) FROM remote_chat
UNION ALL SELECT 'direct_link',      count(*), (SELECT count(*) FROM old.link)        FROM direct_link
UNION ALL SELECT 'endpoint_archive', count(*), (SELECT count(*) FROM old.archive)     FROM endpoint_archive
UNION ALL SELECT 'archive_topic',    count(*), (SELECT count(*) FROM old.topic)       FROM archive_topic
UNION ALL SELECT 'message_mapping',  count(*), (SELECT count(*) FROM old.message)     FROM message_mapping;

-- ---- status distribution (expect 0=Sent matches legacy 2, 1=Recalled matches legacy 3) ----
SELECT status, count(*) AS n FROM message_mapping GROUP BY status ORDER BY status;

-- ---- Collect assertion failures (no hard-stop yet, so all are listed) ----
CREATE TEMP TABLE _fail (why TEXT);

INSERT INTO _fail SELECT 'message conservation: message_mapping <> old.message'
  WHERE (SELECT count(*) FROM message_mapping) <> (SELECT count(*) FROM old.message);
INSERT INTO _fail SELECT 'remote_chat conservation'
  WHERE (SELECT count(*) FROM remote_chat) <> (SELECT count(*) FROM old.remote_chat);
INSERT INTO _fail SELECT 'direct_link conservation'
  WHERE (SELECT count(*) FROM direct_link) <> (SELECT count(*) FROM old.link);
INSERT INTO _fail SELECT 'endpoint_archive conservation'
  WHERE (SELECT count(*) FROM endpoint_archive) <> (SELECT count(*) FROM old.archive);
INSERT INTO _fail SELECT 'archive_topic conservation'
  WHERE (SELECT count(*) FROM archive_topic) <> (SELECT count(*) FROM old.topic);

INSERT INTO _fail SELECT 'orphan remote_chat -> remote_peer'
  WHERE EXISTS (SELECT 1 FROM remote_chat c LEFT JOIN remote_peer p ON p.id=c.remote_peer_id WHERE p.id IS NULL);
INSERT INTO _fail SELECT 'orphan direct_link -> remote_chat'
  WHERE EXISTS (SELECT 1 FROM direct_link d LEFT JOIN remote_chat r ON r.id=d.remote_chat_id WHERE r.id IS NULL);
INSERT INTO _fail SELECT 'orphan archive_topic -> remote_chat'
  WHERE EXISTS (SELECT 1 FROM archive_topic t LEFT JOIN remote_chat r ON r.id=t.remote_chat_id WHERE r.id IS NULL);
INSERT INTO _fail SELECT 'orphan archive_topic -> endpoint_archive'
  WHERE EXISTS (SELECT 1 FROM archive_topic t LEFT JOIN endpoint_archive a ON a.id=t.archive_id WHERE a.id IS NULL);
INSERT INTO _fail SELECT 'orphan message_mapping -> remote_chat'
  WHERE EXISTS (SELECT 1 FROM message_mapping m LEFT JOIN remote_chat r ON r.id=m.remote_chat_id WHERE r.id IS NULL);

INSERT INTO _fail SELECT 'duplicate remote_peer key'
  WHERE EXISTS (SELECT 1 FROM remote_peer GROUP BY im_type,peer_type,remote_id HAVING count(*)>1);
INSERT INTO _fail SELECT 'duplicate remote_chat key'
  WHERE EXISTS (SELECT 1 FROM remote_chat GROUP BY endpoint,remote_peer_id HAVING count(*)>1);
INSERT INTO _fail SELECT 'duplicate direct_link tg key'
  WHERE EXISTS (SELECT 1 FROM direct_link GROUP BY tg_packed_type,tg_chat_id HAVING count(*)>1);
INSERT INTO _fail SELECT 'duplicate direct_link remote_chat'
  WHERE EXISTS (SELECT 1 FROM direct_link GROUP BY remote_chat_id HAVING count(*)>1);
INSERT INTO _fail SELECT 'duplicate message_mapping (tg_chat_id,tg_msg_id)'
  WHERE EXISTS (SELECT 1 FROM message_mapping GROUP BY tg_chat_id,tg_msg_id HAVING count(*)>1);
INSERT INTO _fail SELECT 'duplicate message_mapping part key'
  WHERE EXISTS (SELECT 1 FROM message_mapping GROUP BY remote_chat_id,remote_msg_id,remote_part_id HAVING count(*)>1);

INSERT INTO _fail SELECT 'bad im_type'   WHERE EXISTS (SELECT 1 FROM remote_peer WHERE im_type   NOT IN ('qq','wechat'));
INSERT INTO _fail SELECT 'bad peer_type' WHERE EXISTS (SELECT 1 FROM remote_peer WHERE peer_type NOT IN ('user','group'));
INSERT INTO _fail SELECT 'bad status'    WHERE EXISTS (SELECT 1 FROM message_mapping WHERE status NOT IN (0,1));
INSERT INTO _fail SELECT 'recalled-count mismatch (status=1 vs legacy delivery_status=3)'
  WHERE (SELECT count(*) FROM message_mapping WHERE status=1) <> (SELECT count(*) FROM old.message WHERE delivery_status=3);
INSERT INTO _fail SELECT 'direct_link.tg_chat_id collides with endpoint_archive.tg_chat_id'
  WHERE EXISTS (SELECT 1 FROM direct_link d JOIN endpoint_archive a ON a.tg_chat_id=d.tg_chat_id);

-- ---- Report + hard gate ----
SELECT why AS failed_assertion FROM _fail;

PRAGMA foreign_key_check;   -- prints offending rows on failure

-- Force a non-zero exit iff anything failed (NULL into NOT NULL aborts under .bail on).
CREATE TEMP TABLE _gate (ok INTEGER NOT NULL);
INSERT INTO _gate(ok) SELECT NULL WHERE (SELECT count(*) FROM _fail) > 0;

SELECT CASE WHEN (SELECT count(*) FROM _fail)=0 THEN 'ALL CHECKS PASSED' END AS result;

DETACH DATABASE old;
