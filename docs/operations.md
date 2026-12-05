# Operations guide

Backup and restore, a runbook for the failures you can meet, capacity planning, and
upgrades. For the endpoints and metrics themselves see the README ("Health
endpoints") and `/metrics`.

## What to back up

Everything lives in `data_dir` (`./data`, or `/data` in Docker):

| Path | Needed? | Why |
|---|---|---|
| `ferroping.db` | yes | Checks, ping keys, channels, history, settings. Back it up with `ferroping backup`, never with a plain `cp` while the server runs (see below). |
| `secret.key` | yes, unless you set `FERROPING_SECRET_KEY` | Encrypts session cookies. Without it, everyone is logged out. |
| `acme/` | recommended | Let's Encrypt account key and certificates. Without it ferroping asks for new certificates, which counts against Let's Encrypt rate limits. |
| `ferroping.lock` | no | Lock file, recreated at start. |
| `ferroping.db-wal`, `ferroping.db-shm` | no | Part of the live database. The backup command folds them in. |

Your config file and environment (`FERROPING_*`) are not in `data_dir`. Keep them in
your own configuration management.

The backup contains **secret ping keys**, webhook URLs and bot tokens. Treat it like
a password store.

## Taking a backup

```sh
ferroping backup /backups/ferroping-$(date +%F).db
```

In Docker, the binary is `/ferroping` (it is not on `PATH`). Write the backup inside
the data volume, then copy it out:

```sh
docker exec <container> /ferroping backup /data/backup-$(date +%F).db
docker cp <container>:/data/backup-$(date +%F).db .
```

The image has no shell and no `rm`: remove old copies from the volume through any
other container that mounts it (for example `docker run --rm -v ferroping-data:/data
alpine rm /data/backup-2026-01-01.db`).

With systemd and `DynamicUser=yes` (as in `examples/ferroping.service`) there is no
fixed service user to run it as. Run it as root **while the service is running**, so
the `-wal` and `-shm` files already exist and stay owned by the service:

```sh
sudo ferroping --config /etc/ferroping/ferroping.toml backup /var/backups/ferroping-$(date +%F).db
```

- It writes a consistent, compacted copy with SQLite's `VACUUM INTO`. This is safe
  while the server runs: the database is in WAL mode, so the backup reads a snapshot
  and does not block pings.
- It reads the same configuration as the server to find `ferroping.db`.
- DEST must not exist (an existing file is refused, never overwritten). It is
  created with mode 0600.
- It never runs migrations, never creates `data_dir`, and does not take the
  `data_dir` lock. A missing database is an error. This is on purpose: a newer binary
  must not change the schema of a database that an older server is still using.
- The copy includes rows that the writer already staged in `pings_new`. Events still
  queued in the writer and not yet committed are not in it.
- Run it as the service user. `docker exec` uses the image user by default; pass
  `--user` if your container runs as another one. Run as root against a stopped
  server, it can leave root-owned `-wal` and `-shm` files that the service then
  cannot open.
- If a backup is killed, a partial DEST may remain. Delete it by hand before you
  retry; it is never overwritten.
- Exit code 0 on success; 1 with a message on stderr otherwise.

Copy `secret.key` and `acme/` next to it:

```sh
cp -a /var/lib/ferroping/secret.key /var/lib/ferroping/acme /backups/
```

Do not `cp` `ferroping.db` itself while the server runs: without its `-wal` file the
copy can be stale or inconsistent.

### Continuous backups with Litestream

For a smaller loss window than a nightly job, [Litestream](https://litestream.io)
can stream the WAL to S3-compatible storage. Point it at `ferroping.db`. It works
alongside ferroping because ferroping already uses WAL. Test a restore before you
rely on it. Keep `secret.key` and `acme/` in the nightly copy, since Litestream
covers only the database.

## Restoring

1. Stop ferroping (`systemctl stop ferroping`, `docker compose stop`).
2. Replace `data_dir/ferroping.db` with the backup.
3. Handle the `-wal` and `-shm` files according to where the `.db` came from:
   - A `ferroping backup` file or a Litestream restore has no WAL of its own. Delete
     any old `data_dir/ferroping.db-wal` and `data_dir/ferroping.db-shm`: a stale WAL
     from the old database must not be replayed over the restored one.
   - A raw filesystem or volume snapshot of a live server: restore the `.db` together
     with its `-wal` and `-shm` from the same snapshot, because the snapshot's WAL
     holds committed transactions. Deleting it would lose them. Never mix files from
     different points in time.
   Prefer `ferroping backup` over raw copies.
4. Restore `secret.key` and `acme/` if they are lost. Check that the files belong to
   the user ferroping runs as. The directory is set to 0700 at startup.
5. Start ferroping. It loads all checks from the database and finds deadlines missed
   while it was down (see "Durability trade-offs" in the README).

Pings accepted after the backup was taken are not in it. Statuses and history
rewind to the backup time.

## Runbook

Prometheus rules for the alerts below are in
[`examples/prometheus-alerts.yml`](../examples/prometheus-alerts.yml). Load them with
`rule_files:` and tune the thresholds.

### `/readyz` returns 503 `writer failing: pings are not being saved`

SQLite cannot write. Pings get `503 Retry-After: 1` once the queue is full;
meanwhile the writer keeps the failed batch and retries it with backoff.

- Check the disk (`df -h`, inodes), the permissions of `data_dir`, and whether
  something else holds the database file.
- Look at `ferroping_writer_errors_total` (growing means it keeps failing) and
  `ferroping_writer_failing` (1 while failing), and at the error lines in the log.
- **Do not restart** because of this, in particular when the disk is full: pings
  waiting in memory would be lost. `/livez`, which the Docker `HEALTHCHECK` uses,
  stays green on purpose. Free space or fix permissions and ferroping recovers by
  itself.

### `/readyz` returns 503 `database unavailable`

`SELECT 1` did not answer within a second. The file may be on a failing or hung
disk, or a network file system. Check the disk and the log. If it does not clear,
treat the database as corrupt (below). `/readyz` returns `writer stopped` when the
writer task has exited; then the process is shutting down.

### Alerts stopped arriving

1. `ferroping_outbox_oldest_pending_age_seconds`: how long the oldest notification
   has waited (retries included). Large and growing means delivery is stuck.
2. `ferroping_notifications_failed_total`: deliveries that gave up.
3. The log, for delivery errors. Typical causes are a revoked bot token, a webhook
   that returns 4xx, or a target refused because it is a private address (see
   "Webhook targets" in the README).
4. Check that the check really flipped: its status and flips in the dashboard.

Alerts are in the database and are retried after a restart.

### The process exited: `background task stopped unexpectedly; shutting down`

The writer, scheduler, dispatcher or retention task ended (or panicked; the log says
`background task panicked`). The `task` field names it. ferroping shuts down and
exits non-zero on purpose, so a supervisor (systemd `Restart=on-failure`, Docker
`restart: unless-stopped`) starts a clean process. If it repeats, keep the log
lines before it and open an issue.

### Start fails: `another ferroping is already using <data_dir>; run only one instance per data_dir`

A second process holds the lock on `data_dir/ferroping.lock`. Find it (`ps`,
`docker ps`). Two instances on one directory would corrupt each other's state.
A crashed process releases the lock by itself; there is nothing to delete.

### `ferroping_checks_unreadable` is above 0

At startup some `checks` rows could not be decoded and were skipped (log: `check
could not be loaded; skipping it`, with the check id). Those checks receive no pings
(a ping to them returns 404) and raise no alerts. `/readyz` stays green on purpose,
so this is visible only in the metric, the log and a warning banner above the
check list on the dashboard. Take a backup, inspect the rows
named in the log with the `sqlite3` shell, fix or delete them, and restart. The metric
is set once at startup, so it clears only after a restart.

### The database is corrupt

Signs: `database disk image is malformed` in the log, or `database unavailable`.

1. Stop ferroping and copy `data_dir` aside.
2. `sqlite3 data_dir/ferroping.db "PRAGMA integrity_check"`. `ok` means the file is
   fine and the problem is elsewhere.
3. If it reports errors, restore the newest good backup (see "Restoring").

## Capacity

**Disk**, worst case for history:

```
pings_kept_per_check x ping_body_limit x checks   (plus indexes)
```

With the defaults (100 pings of up to 10 240 bytes) that is about 1 MB per check
if every ping carries a full body. Most pings carry none, so real use is a small
fraction of that. Add the indexes (roughly the same order as the row data) and the
write-ahead log, which a burst can grow and which is cut back to 64 MiB after
a checkpoint. `ferroping_db_size_bytes` and `ferroping_db_wal_size_bytes` show the
current size. The writer trims each check's pings to `pings_kept_per_check` at every
merge, and retention trims status changes every `retention_interval_secs`, so the
database does not grow without bound. Deleted ping bodies stay in the database's free
pages until new rows reuse them, so the file does not shrink; `secure_delete` is not
enabled, so the old bytes are not overwritten. Keep free space for `ferroping backup` too,
since it writes a copy about the size of the database.

**RAM**, roughly:

```
600 B x checks  +  writer_cache_mb  +  sqlite_cache_mb x 8 connections  +  writer_queue_bytes
```

- 600 B per check: every check lives in memory, at about 500-600 bytes each
  (measured, see [`bench/RESULTS.md`](../bench/RESULTS.md)).
- The pool has 9 connections: 8 shared by HTTP handlers, the dispatcher and
  retention, and 1 that the writer keeps (`SHARED_CONNECTIONS + 1` in
  `src/db/mod.rs`). Each shared one can fill a page cache of `sqlite_cache_mb`
  (default 16 MiB); the writer's can fill `writer_cache_mb` (default 64 MiB). The
  worst case is 192 MiB. In practice the caches fill only as pages are used, and
  only the writer's fills up under load: it is the one that touches pages all over
  the file (the ping merge).
- `writer_queue_bytes` (default 64 MiB) is the most body data that may wait for the
  writer.

With the defaults, 100 000 checks measured 113-155 MB RSS under load in
`bench/RESULTS.md` (with a 16 MiB writer cache). On a 1 CPU / 4 GB host, memory is
rarely the limit: a bigger `writer_cache_mb` buys write throughput once the
database is full (with 100 000 checks, 256 MiB saved 50% more pings/s than 16 MiB).
To save RAM, lower `writer_cache_mb` first, then `sqlite_cache_mb`.

## Upgrading and rolling back

Migrations run automatically at start, so a new version may change the schema.

1. Read the release notes in [`CHANGELOG.md`](../CHANGELOG.md).
2. **Take a backup first** (`ferroping backup`, plus `secret.key` and `acme/`).
3. Stop the old version and start the new one (or pull the new image and recreate
   the container).
4. Check `/readyz` and the log. The log lines `loaded checks` and the absence of
   errors show a clean start.

**Rollback.** A binary does not know a schema newer than its own, and migrations are
not reversible. If the new version already applied a migration, rolling back to the
old binary on the same database is not supported. Stop it, restore the pre-upgrade
backup and start the old binary. Anything saved after that backup is lost.
The `0001` migration is frozen from v0.1.0: later schema changes are new migration
files, never edits to it.

## Meta-monitoring

ferroping cannot tell you when ferroping itself is down. Have its host ping an
external monitor on a schedule: a cron job or timer that calls a check on a second
ferroping, or a Healthchecks account, and succeeds only while
`curl -f http://127.0.0.1:7464/readyz` does. If the pings stop, the external monitor
alerts you. Also scrape `/metrics` and load the rules from
[`examples/prometheus-alerts.yml`](../examples/prometheus-alerts.yml).
