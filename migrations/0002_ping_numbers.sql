-- ferroping 0002: ping numbers and compact integer columns.
--
-- Every ping gets `n`, its check's ping number (the value of checks.n_pings right
-- after that ping), so history can be trimmed to the newest K by number during the
-- merge. Kind, method and time become integers, and new rows store remote_addr as
-- 4 or 16 raw bytes. Migrated rows keep their address text: SQL cannot parse an
-- IP, and SQLite lets one column hold both (reads decide by typeof()).
--
-- sqlx runs this file in one transaction: on any error nothing changes. The copy
-- rewrites both ping tables, so on a big install it takes time and free disk about
-- twice the size of the database (the new tables plus the WAL), and the file keeps
-- that size afterwards (SQLite reuses its free pages but never shrinks it). Rows are not trimmed here (SQL cannot read K); the
-- first merge of each check does it.

-- 1. The new tables (same columns in both; ids still come from pings_new's
--    AUTOINCREMENT and are copied on merge).
CREATE TABLE pings_main_v2 (
  id INTEGER PRIMARY KEY,
  check_seq INTEGER NOT NULL REFERENCES checks(seq) ON DELETE CASCADE,
  n INTEGER NOT NULL,              -- the check's ping number
  kind INTEGER NOT NULL,           -- 0 success, 1 start, 2 fail, 3 log, 4 exit_code
  exit_code INTEGER,
  rid TEXT,
  received_at INTEGER NOT NULL,    -- Unix time in milliseconds, UTC
  method INTEGER NOT NULL,         -- 0 GET, 1 HEAD, 2 POST
  remote_addr BLOB,                -- new rows: 4 or 16 raw bytes; migrated rows: the old text
  user_agent TEXT,
  body TEXT NOT NULL DEFAULT '',
  duration_ms INTEGER
);

CREATE TABLE pings_new_v2 (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  check_seq INTEGER NOT NULL REFERENCES checks(seq) ON DELETE CASCADE,
  n INTEGER NOT NULL,
  kind INTEGER NOT NULL,
  exit_code INTEGER,
  rid TEXT,
  received_at INTEGER NOT NULL,
  method INTEGER NOT NULL,
  remote_addr BLOB,
  user_agent TEXT,
  body TEXT NOT NULL DEFAULT '',
  duration_ms INTEGER
);

-- 2. Number every ping first, in a narrow temp table of (id, n) only. The window
--    function sorts its input; sorting just two integers per row keeps that sort
--    small (migrations run with temp_store = MEMORY, so a sort of whole rows,
--    bodies included, would need RAM about the size of the ping tables).
--    The newest row of a check gets its n_pings, then counting down by id.
--    The JOIN drops a ping whose check is missing. None exists: pings reference
--    checks(seq) with ON DELETE CASCADE and ferroping always runs with
--    foreign_keys = ON, so deleting a check deletes its pings.
CREATE TEMP TABLE num (id INTEGER PRIMARY KEY, n INTEGER NOT NULL);
INSERT INTO num (id, n)
SELECT u.id, c.n_pings - ROW_NUMBER() OVER (PARTITION BY u.check_seq ORDER BY u.id DESC) + 1
FROM (SELECT id, check_seq FROM pings_main UNION ALL SELECT id, check_seq FROM pings_new) AS u
JOIN checks AS c ON c.seq = u.check_seq;

-- 3. Copy every ping (both old tables, through the old view) into pings_main_v2,
--    in id order, which is the new table's key order. An unknown kind or method,
--    or an unreadable time, becomes NULL and the NOT NULL constraint aborts the
--    whole migration instead of guessing.
--    received_at: whole seconds from strftime('%s') (an integer, no floating
--    point) times 1000, plus the three digits after the dot of the fixed-width
--    "YYYY-MM-DDTHH:MM:SS.mmmZ" text that 0001 stored.
INSERT INTO pings_main_v2 (id, check_seq, n, kind, exit_code, rid, received_at, method, remote_addr, user_agent, body, duration_ms)
SELECT
  p.id,
  p.check_seq,
  num.n,
  CASE p.kind
    WHEN 'success' THEN 0
    WHEN 'start' THEN 1
    WHEN 'fail' THEN 2
    WHEN 'log' THEN 3
    WHEN 'exit_code' THEN 4
  END,
  p.exit_code,
  p.rid,
  CAST(strftime('%s', substr(p.received_at, 1, 19)) AS INTEGER) * 1000
    + CAST(substr(p.received_at, 21, 3) AS INTEGER),
  CASE p.method
    WHEN 'GET' THEN 0
    WHEN 'HEAD' THEN 1
    WHEN 'POST' THEN 2
  END,
  p.remote_addr,
  p.user_agent,
  p.body,
  p.duration_ms
FROM pings AS p
JOIN num ON num.id = p.id
ORDER BY p.id;

DROP TABLE num;

-- 4. Keep ids increasing: the new staging table continues above both the largest
--    copied id and the old counter (ids of trimmed rows are never handed out again).
--    The row is renamed with its table below.
INSERT INTO sqlite_sequence (name, seq)
SELECT 'pings_new_v2', MAX(
  COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'pings_new'), 0),
  COALESCE((SELECT MAX(id) FROM pings_main_v2), 0)
);

-- 5. Swap the tables. Dropping a table drops its indexes; the view and trigger go first.
DROP TRIGGER pings_insert;
DROP VIEW pings;
DROP TABLE pings_main;
DROP TABLE pings_new;
ALTER TABLE pings_main_v2 RENAME TO pings_main;
ALTER TABLE pings_new_v2 RENAME TO pings_new;

-- (check_seq, n) serves the per-check reads and the merge's trim; UNIQUE on the big
-- table makes the merge's ON CONFLICT rule possible.
CREATE UNIQUE INDEX pings_main_check_n ON pings_main(check_seq, n);
CREATE INDEX pings_new_check_n ON pings_new(check_seq, n);

CREATE VIEW pings AS
  SELECT id, check_seq, n, kind, exit_code, rid, received_at, method, remote_addr, user_agent, body, duration_ms FROM pings_main
  UNION ALL
  SELECT id, check_seq, n, kind, exit_code, rid, received_at, method, remote_addr, user_agent, body, duration_ms FROM pings_new;

-- Inserting into the view stages the row, like the writer does. `n` has no default:
-- a row without a number is refused.
CREATE TRIGGER pings_insert INSTEAD OF INSERT ON pings BEGIN
  INSERT INTO pings_new (check_seq, n, kind, exit_code, rid, received_at, method, remote_addr, user_agent, body, duration_ms)
  VALUES (NEW.check_seq, NEW.n, NEW.kind, NEW.exit_code, NEW.rid, NEW.received_at, NEW.method, NEW.remote_addr, NEW.user_agent, COALESCE(NEW.body, ''), NEW.duration_ms);
END;
