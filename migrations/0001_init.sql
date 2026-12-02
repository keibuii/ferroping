-- ferroping initial schema.
-- Timestamps: RFC 3339 UTC text with millisecond precision ("2026-12-02T12:00:00.000Z"),
-- fixed width so text comparison equals time comparison.
-- Ids: hyphenated UUID text. A check's public `id` and its secret `ping_key`
-- are separate, so sharing a dashboard link or an alert never leaks the key.
-- Checks also have a small integer `seq` that the high-volume pings table uses
-- as its key (a much smaller, faster index).

CREATE TABLE checks (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,   -- never reused after a delete
  id TEXT NOT NULL UNIQUE,                 -- public id: API, dashboard URLs, alerts
  ping_key TEXT NOT NULL UNIQUE,           -- secret: the only way to ping a check
  name TEXT NOT NULL,
  description TEXT NOT NULL DEFAULT '',
  tags TEXT NOT NULL DEFAULT '',                -- space-separated
  schedule_kind TEXT NOT NULL CHECK (schedule_kind IN ('period', 'cron')),
  period_secs INTEGER,
  cron_expr TEXT,
  timezone TEXT NOT NULL DEFAULT 'UTC',
  grace_secs INTEGER NOT NULL,
  status TEXT NOT NULL DEFAULT 'new',
  last_ping_at TEXT,
  last_start_at TEXT,
  last_start_rid TEXT,
  last_duration_ms INTEGER,
  n_pings INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

-- Pings live in two tables, read together through the `pings` view:
--   pings_new:  where the writer appends. Its only index is (check_seq, id), the same
--               key as pings_main; it stays small, so its pages stay in cache.
--   pings_main: everything older, indexed by (check_seq, id). Rows move here in
--               bulk, sorted by check, so each index page is written about once
--               per merge instead of once per ping. (100k checks pinged in turn
--               otherwise touch a different index page with every ping.)
-- Ids come from pings_new's AUTOINCREMENT and are copied on merge, so they are
-- unique and increasing across both tables.
CREATE TABLE pings_main (
  id INTEGER PRIMARY KEY,
  check_seq INTEGER NOT NULL REFERENCES checks(seq) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  exit_code INTEGER,
  rid TEXT,
  received_at TEXT NOT NULL,
  method TEXT NOT NULL,
  remote_addr TEXT,
  user_agent TEXT,
  body TEXT NOT NULL DEFAULT '',
  duration_ms INTEGER
);
CREATE INDEX pings_check ON pings_main(check_seq, id);

CREATE TABLE pings_new (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  check_seq INTEGER NOT NULL REFERENCES checks(seq) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  exit_code INTEGER,
  rid TEXT,
  received_at TEXT NOT NULL,
  method TEXT NOT NULL,
  remote_addr TEXT,
  user_agent TEXT,
  body TEXT NOT NULL DEFAULT '',
  duration_ms INTEGER
);
CREATE INDEX pings_new_check ON pings_new(check_seq, id);

CREATE VIEW pings AS
  SELECT id, check_seq, kind, exit_code, rid, received_at, method, remote_addr, user_agent, body, duration_ms FROM pings_main
  UNION ALL
  SELECT id, check_seq, kind, exit_code, rid, received_at, method, remote_addr, user_agent, body, duration_ms FROM pings_new;

-- Inserting into the view stages the row, like the writer does.
CREATE TRIGGER pings_insert INSTEAD OF INSERT ON pings BEGIN
  INSERT INTO pings_new (check_seq, kind, exit_code, rid, received_at, method, remote_addr, user_agent, body, duration_ms)
  VALUES (NEW.check_seq, NEW.kind, NEW.exit_code, NEW.rid, NEW.received_at, NEW.method, NEW.remote_addr, NEW.user_agent, COALESCE(NEW.body, ''), NEW.duration_ms);
END;

CREATE TABLE flips (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  check_id TEXT NOT NULL REFERENCES checks(id) ON DELETE CASCADE,
  from_status TEXT NOT NULL,
  to_status TEXT NOT NULL,
  at TEXT NOT NULL,
  reason TEXT NOT NULL
);
CREATE INDEX flips_check_id ON flips(check_id, id);

CREATE TABLE channels (
  id TEXT PRIMARY KEY NOT NULL,
  name TEXT NOT NULL,
  -- No CHECK on purpose: `ChannelKind::from_str` validates the kind in code, so a
  -- new kind needs no table rebuild (SQLite cannot alter a CHECK in place).
  kind TEXT NOT NULL,
  config TEXT NOT NULL,
  created_at TEXT NOT NULL
);

CREATE TABLE check_channels (
  check_id TEXT NOT NULL REFERENCES checks(id) ON DELETE CASCADE,
  channel_id TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
  PRIMARY KEY (check_id, channel_id)
);
-- For the foreign key: deleting a channel looks up its links by channel_id, which
-- the primary key (check_id first) cannot serve.
CREATE INDEX check_channels_channel ON check_channels(channel_id);

CREATE TABLE outbox (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  flip_id INTEGER NOT NULL REFERENCES flips(id) ON DELETE CASCADE,
  channel_id TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
  state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'sent', 'failed')),
  attempts INTEGER NOT NULL DEFAULT 0,
  next_attempt_at TEXT NOT NULL,
  last_error TEXT,
  updated_at TEXT NOT NULL
);
CREATE INDEX outbox_due ON outbox(state, next_attempt_at);
-- For the foreign key: deleting a flip looks up its outbox rows.
CREATE INDEX outbox_flip ON outbox(flip_id);
-- For the dispatcher: one channel's due rows, oldest first, in one index seek
-- (`outbox::due_in_channel`). Its leading column also serves the foreign key:
-- deleting a channel looks up its outbox rows by channel_id.
CREATE INDEX outbox_channel_due ON outbox(channel_id, state, next_attempt_at);
-- For retention: finished rows are deleted by (state, updated_at).
CREATE INDEX outbox_done ON outbox(state, updated_at);

-- Small server-wide values that are not per-check config (e.g. the session
-- epoch: bumping it at logout revokes every dashboard session).
CREATE TABLE settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
