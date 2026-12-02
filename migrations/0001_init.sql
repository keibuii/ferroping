-- ferroping initial schema.
-- Timestamps: RFC 3339 UTC text with millisecond precision ("2026-12-02T12:00:00.000Z"),
-- fixed width so text comparison equals time comparison.
-- Ids: hyphenated UUID text. Checks also have a small integer `seq` that the
-- high-volume pings table uses as its key (a much smaller, faster index).

CREATE TABLE checks (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,   -- never reused after a delete
  id TEXT NOT NULL UNIQUE,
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

CREATE TABLE pings (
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
CREATE INDEX pings_check ON pings(check_seq, id);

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
  kind TEXT NOT NULL CHECK (kind IN ('webhook', 'telegram', 'slack', 'discord')),
  config TEXT NOT NULL,
  created_at TEXT NOT NULL
);

CREATE TABLE check_channels (
  check_id TEXT NOT NULL REFERENCES checks(id) ON DELETE CASCADE,
  channel_id TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
  PRIMARY KEY (check_id, channel_id)
);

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
