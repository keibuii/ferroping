-- A v0.1 (0001-schema) database of about 1.2 GB: 10k checks with valid UUID ids and
-- ping keys, 2M pings with 500-character bodies, the newest 10k of them still staged
-- in pings_new. bench/migrate.sh writes bench/out/migration/sqlx.sql: the
-- _sqlx_migrations row that marks 0001 as applied (its checksum is the SHA-384 of
-- the file), so ferroping applies only the migrations after it.
-- Run from the repository root: sqlite3 old.db < bench/migration/build_v01.sql
PRAGMA page_size=16384;
PRAGMA journal_mode=WAL;
.read migrations/0001_init.sql
.read bench/out/migration/sqlx.sql
WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<10000)
INSERT INTO checks(id,ping_key,name,schedule_kind,period_secs,grace_secs,status,last_ping_at,n_pings,created_at,updated_at)
SELECT printf('%08x-0000-4000-8000-%012x', i, i), printf('%08x-1111-4000-9000-%012x', i, i),
       'mig-'||i,'period',3600,600,'up','2026-01-01T00:00:00.000Z',200,'2026-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z' FROM c;
-- 1.99M rows in pings_main, the newest 10k (one per check) staged in pings_new.
WITH RECURSIVE p(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM p WHERE i<1989999)
INSERT INTO pings_main(id,check_seq,kind,received_at,method,remote_addr,user_agent,body)
SELECT i+1, (i % 10000)+1, CASE WHEN i % 97 = 0 THEN 'fail' ELSE 'success' END,
       strftime('%Y-%m-%dT%H:%M:%S', 1700000000 + i, 'unixepoch')||'.'||printf('%03d', i%1000)||'Z',
       'POST','10.0.0.1','curl/8.0', hex(randomblob(250)) FROM p;
WITH RECURSIVE p(i) AS (SELECT 1990000 UNION ALL SELECT i+1 FROM p WHERE i<1999999)
INSERT INTO pings_new(id,check_seq,kind,received_at,method,remote_addr,user_agent,body)
SELECT i+1, (i % 10000)+1, 'success',
       strftime('%Y-%m-%dT%H:%M:%S', 1700000000 + i, 'unixepoch')||'.'||printf('%03d', i%1000)||'Z',
       'POST','10.0.0.1','curl/8.0', hex(randomblob(250)) FROM p;
PRAGMA wal_checkpoint(TRUNCATE);
