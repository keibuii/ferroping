# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Fixed

- The example Compose files (`examples/docker-compose*.yml`) still pinned the image tag
  `0.4`; they now use `0.6`.

## [0.6.0] - 2026-12-16

### Added

- Dashboard: a dark/light switch in the header. The choice is kept in the browser. Dark is
  the default; the dashboard no longer follows the system's setting.

### Changed

- TLS now uses the `aws-lc-rs` crypto library instead of `ring`, whose support is
  deprecated in rustls. Built-in HTTPS and outgoing alerts negotiate a post-quantum
  key exchange (`X25519MLKEM768`) when the other side supports it. With built-in
  HTTPS, each new connection costs about 40% more CPU (measured with an RSA certificate on
  arm64); pings on kept-alive connections or through a proxy cost about the same.

### Fixed

- Dashboard: after an upgrade, browsers could use the old CSS and scripts for up to a day.
- Dashboard: forms no longer shift sideways between pages with and without a scrollbar.
- Dashboard: links and red text are easier to read in the dark theme.

## [0.5.2] - 2026-12-16

### Fixed

- Dashboard: the check form hid its **Notify** section until a channel existed, so
  it looked as if checks could not have alerts. The section is now always shown;
  with no channel yet it links to the new-channel form.
- Dashboard: the login, check and channel forms are now centered on wide screens.

## [0.5.1] - 2026-12-15

### Fixed

- Deploy kit: on a second run, `setup.sh` offered to create the `ferroping-net`
  network that the first run had already made. It now offers the existing one.

## [0.5.0] - 2026-12-15

### Added

- **Deploy kit.** Each release attaches `ferroping-deploy-vX.Y.Z.tar.gz`. Its
  `setup.sh` installs ferroping with Docker Compose, either standalone (Let's Encrypt)
  or behind Caddy, nginx or another proxy running in Docker or on the host. It picks
  the Docker network to share with the proxy, sets `trusted_proxies` to match, and
  prints the config to paste into the proxy. You choose the install folder; the kit
  copies itself there, and `./update.sh` in that folder later updates ferroping: a new
  image for a patch release, or, for a new minor version, the new kit (checksum
  checked, and its build attestation when `gh` is logged in; after asking) and an in-place upgrade with a backup, the new image tag, a
  restart and a health check. The README's quick start now uses the kit instead of
  `docker run`. In standalone mode `/metrics` faces the internet, so the kit sets a
  random `FERROPING_METRICS_TOKEN`. See `deploy/README.md`.

### Fixed

- **The example Compose files pull the current image.** `examples/docker-compose*.yml`
  still pinned `ghcr.io/keibuii/ferroping:0.1`; they now use `:0.4`.

## [0.4.1] - 2026-12-06

### Fixed

- **The dashboard shows times in `notify_timezone`.** The check page's ping and
  status-change times were always UTC, while alerts used `notify_timezone`; now both
  use it, and the column headers name the zone. With the default (`UTC`) nothing
  changes.

## [0.4.0] - 2026-12-06

### Added

- **Alerts show what the failing job sent.** When a `fail` or non-zero exit-code
  ping takes a check down, its alert includes the end of that ping's body (at most
  500 characters): a `<pre>` block on Telegram, an "Output:" section on Slack and
  Discord, and a new `detail` field in webhook JSON (`null` otherwise; adding a field
  keeps webhook version 1). It is stored with the status change (migration `0003`,
  instant: it only adds a column), so it survives the ping being trimmed.
- **`notify_timezone`** (`FERROPING_NOTIFY_TIMEZONE`, default `UTC`): the IANA time
  zone for the times in alert messages, e.g. `Asia/Ho_Chi_Minh` shows
  `2026-12-06 01:04:30 +07`. Webhook JSON keeps its UTC fields.

## [0.3.0] - 2026-12-06

### Added

- **Telegram topics.** A Telegram channel takes an optional `message_thread_id` to
  post in one topic of a forum group (dashboard: "Topic id"). Without it, messages go
  to the chat (in a forum, its General topic) as before.
- **Edit a channel in the dashboard** (Channels → Edit): name and settings; the kind
  cannot change, an empty secret field keeps the stored one, and settings the form
  does not show (a Telegram `api_base` set through the API) are kept. The New channel
  form now shows only the fields of the selected kind.

### Changed

- **Telegram messages use HTML formatting**: the check name in bold, the reason
  and last ping on their own lines, and a link to the dashboard (no link preview).
  Recoveries (Up) are sent with `disable_notification`, so they arrive without a
  sound; Down and test messages ring as before. Slack, Discord and webhooks are
  unchanged.
- **The API no longer shows channel secrets.** Channel answers show the Telegram
  bot token as `123456:***`, the key of a Slack or Discord webhook URL as `***`, and a
  generic webhook URL's query values and password as `***`. An update that sends the
  hidden form back, or leaves the field out or empty, keeps the stored secret; a
  config that still holds `***` is refused.
- **An invalid channel URL is no longer repeated in the error message**, since it
  may hold a secret.

### Fixed

- **Times no longer change after a restart.** The running process kept times
  (`last_ping_at`, `next_deadline`, `created_at`, ...) to the microsecond, but the
  database stores milliseconds, so the API showed `...26.717477Z` before a restart and
  `...26.717Z` after it. Every time is now cut to whole milliseconds when it is read
  from the clock, so the API shows the same value before and after.

## [0.2.0] - 2026-12-05

### Changed

- **Breaking: the default port is now 7464** ("PING" on a phone keypad) instead of
  8000, which many development servers also use. The defaults are `listen =
  "127.0.0.1:7464"` and `base_url = "http://127.0.0.1:7464"`; the Docker images listen
  on `0.0.0.0:7464` and `EXPOSE 7464`. To keep 8000, set `FERROPING_LISTEN` (and
  `FERROPING_BASE_URL` if it was left at its default), or map the port
  (`-p 8000:7464`) and point the proxy at 7464.
- **Ping storage (migration `0002`).** Every ping now has a per-check number, and the
  staged merge (every 10 writer batches and at shutdown) trims each check to its newest
  `pings_kept_per_check` pings. Retention no longer touches pings, and a pass visits
  only checks with a new flip since the previous pass. `kind`, `method` and
  `received_at` are stored as integers and new `remote_addr` values as raw bytes. A duplicate `(check_seq, n)`
  replaces the stored ping instead of failing the merge.
- **Breaking config change:** `pings_kept_per_check` and `flips_kept_per_check` must
  be between 1 and 10000, and `retention_interval_secs` between 1 and 604800 (7 days);
  any other value is now a startup error (0 used to count as 1 for the last two). Lowering it trims a check at its next merge, so a
  check that gets no more pings keeps its old rows.
- **Upgrade cost.** The migration rewrites the ping tables: it needs free disk about
  twice the size of the database and about 0.5 GB of RAM (measured on a 1.2 GB database
  with 2 million pings), and can take minutes on a large one. Afterwards the file stays
  that much larger (SQLite reuses free pages but never shrinks the file);
  `ferroping backup` writes a compacted copy (`VACUUM INTO`) to restore from. The log
  shows when pending migrations start and end. Kubernetes users should give the first
  start enough time.
- **Performance** (1 CPU, same host, against the v0.1 storage; details in
  `bench/RESULTS.md` and the README's Performance section): with a full database and
  retention running, 2.5× the saved pings/s (31 200 against 12 200), no more writer
  stalls during retention passes, at most 3.8 s instead of 28 s from a status change
  to its commit, and a 3.4× smaller file (65 MB against 224 MB). On an empty database
  the most pings/s it sustains under overload is about 1.2% lower (each ping is written
  twice: staged, then merged).
- **Examples.** `ferroping.service` now uses `UMask=0077` and `StateDirectoryMode=0700`
  (only the socket is opened to the proxy's group, through `unix_socket_mode`), and
  shows how to listen on a unix socket. `nginx.conf` sends `X-Forwarded-For
  $remote_addr`. New `docker-compose.caddy-unix.yml` with `Caddyfile.unix`: Caddy
  over a unix socket. The README has a unix socket security checklist.
- The Docker images' `HEALTHCHECK` has `--start-period=10m` so a long migration is not
  marked unhealthy.

### Added

- `ferroping init-config` writes `ferroping.toml` (every key set to its default and
  explained, no secrets) and `ferroping.env` (a generated dashboard password and API
  key, for `docker --env-file`, Compose `env_file` or systemd `EnvironmentFile`), both
  mode 0600 and never over an existing file. `[PATH]` and `--env-file PATH` choose
  other names; `--stdout` prints the config file and writes nothing. The values come
  from the binary's own defaults.
- `examples/ferroping.env.example`: the secrets as an env file to fill in by hand.
- `writer_cache_mb` (`FERROPING_WRITER_CACHE_MB`, default 64): the SQLite page cache of
  the writer's own connection, apart from `sqlite_cache_mb` (still 16 MiB for each
  shared connection). The writer's merge touches pages all over a full database, so
  this cache sets the write throughput with many checks: with 100 000 checks and a
  full 583 MB database (1 CPU, overload), 64 MiB saved about 30% more pings/s than
  16 MiB and 256 MiB about 50% more. The default uses about 50 MiB more memory (RSS)
  at full load, once the writer's cache has filled; set it to 16 for the old behaviour.
- `unix_socket_mode` (`FERROPING_UNIX_SOCKET_MODE`): permission bits, in octal, set
  on the unix socket right after it is created, so a proxy running as another user
  (in a shared group) can connect. Unset keeps the old behaviour (the umask decides).
- Metrics `ferroping_ping_number_conflicts_total` and
  `ferroping_flip_commit_delay_max_seconds` (longest time from a status change to its
  commit, since start).

### Fixed

- The writer no longer fails with "database is locked" while a retention pass runs
  (seen right after a restart with many checks on a loaded CPU, when the first pass
  visits every check). The pass ran its transactions back to back and held the write
  lock 99.6% of the time; SQLite's busy handler polls instead of waiting its turn, so
  the writer was locked out until the pass ended, and gave up after 5 s. Retention now
  trims 200 checks with one statement (no transaction held across awaits) and pauses
  150 ms between statements, so a waiting writer gets in after at most one short
  statement. A first pass over 100 000 checks now takes about 75 s instead of 3 to 8 s.
  When the writer keeps the database busy for longer than `busy_timeout` instead, the
  pass is logged as a warning ("retention pass postponed") and retried at the next
  interval, not as an error.
- The release binaries start on a host without CA certificates. They used to
  exit with "No CA certificates were loaded from the system"; they now fall back
  to Mozilla's CA certificates compiled into the binary and log a warning. The
  system's certificates still come first when there are any.

### Known limitations

Of the v0.1.0 limitations:

- **Fixed or gone:** a heavy retention pass no longer slows the writer (retention no
  longer deletes pings, and it pauses between statements); retention no longer locks
  the writer out; the release binaries start without system CA certificates.
- **Still open:** throughput 10–15% below the pre-hardening build (the accept loop;
  its optimisation, planned for this version, is not done); a crash loses pings still
  in the write queue; alerts are delivered at least once; the cron hour skipped by a
  spring-forward jump; about 600 bytes of memory per check; a merge holds the write
  lock for up to about 0.5 s; Teredo and ISATAP addresses are not unwrapped by the
  SSRF guard; the `down` hold after a backwards clock step. Details in the 0.1.0
  section below.

## [0.1.0] - 2026-12-03

### Added

- **Ping API** compatible with Healthchecks: success, `start`, `fail`, `log`,
  exit codes, `rid`, stored request bodies.
- **Schedules**: period and cron (with time zones) schedules, grace periods, run
  durations.
- **Notifications** via Telegram, Slack, Discord and webhooks, through a durable
  outbox with retries.
- **Web dashboard** (askama + HTMX) and REST API `/api/v1` with API-key auth.
  The dashboard shows the ferroping icon in its header, and serves it as an SVG
  favicon, a `favicon.ico` and an `apple-touch-icon.png`.
- **Listen modes**: plain HTTP, Unix socket, TLS from files, and automatic TLS
  with Let's Encrypt (TLS-ALPN-01). An optional HTTP → HTTPS redirect.
  Proxy-aware client IPs through `trusted_proxies`.
- **Operations**: `/livez` (the process is up) and `/readyz` (the database
  answers and the writer is saving pings; `/healthz` is an alias), and
  `/metrics` (Prometheus), optionally behind a bearer token (`metrics_token`).
  `ferroping healthcheck` probes a running server for container health checks
  (the images have no `curl`). Example Prometheus alert rules:
  [`examples/prometheus-alerts.yml`](examples/prometheus-alerts.yml).
- **Backup**: `ferroping backup <DEST>` writes a consistent copy of the database
  (`VACUUM INTO`) while the server runs, without migrating or locking, with mode 0600.
- **Operations guide** [`docs/operations.md`](docs/operations.md): what to back up,
  restore steps, Litestream, a runbook for readiness/alert/startup failures, capacity
  formulas, and upgrade and rollback.
- **Retention**: keeps the last N pings and status changes per check.
- **API versioning**: the REST API is mounted once under `/api/v1`, and webhook
  JSON carries `"version": 1`. The compatibility policy is in the README.
- **Security**: each check has a public `id` and a separate secret ping key;
  webhook targets are checked against SSRF rules (private addresses only with
  `allow_private_targets`; cloud metadata, unspecified, multicast and broadcast
  addresses never); 10 wrong dashboard passwords or API keys in 15 minutes lock
  an IP out for 15 minutes; dashboard forms are refused from another origin;
  security headers (CSP, `nosniff`, `X-Frame-Options`, `Referrer-Policy`) on
  every response.
- **Hardening**: a 10 s header read timeout and a cap on open connections
  (`max_connections`) on every listener, the HTTP → HTTPS redirect listener
  included; a 10 s deadline on the request bodies read before authentication
  (pings and the login form; `408` past it); a bounded shutdown drain; empty
  `api_key`, `admin_password` and `secret_key` are refused at startup; a lock
  file stops two instances from sharing one `data_dir`; if a background task
  (writer, scheduler, dispatcher, retention) stops, the process exits non-zero
  so its service manager restarts it.
- **Packaging**: a static container image (scratch, 18.6 MB), release binaries
  for Linux (static musl, x86_64 and arm64), and examples for Docker Compose, Caddy, nginx and
  systemd.
- **Benchmarks**: `bench/` with a load generator and a 1-CPU Docker harness.

### Changed

- **Breaking for API callers:** `period_secs` and `grace_secs` must be at least
  60, as in Healthchecks. Smaller values get `400` from the API and the dashboard.
- **Breaking for API callers:** `GET /api/v1/checks` is paged. It returns
  `{"checks": [...], "next": "<cursor>" | null}` in name order, takes `limit`
  (default 100, at most 500), `after` (the `next` of the previous page),
  `status` and `tag`. The dashboard list shows 100 checks per page, with search
  and a status filter.
- Periodic work (retention, `/metrics`) reads checks in place instead of
  copying every check on each pass.

### Known limitations and possible follow-ups

- The release binaries need the system's CA certificates and do not start
  without them (the Docker images include them). On a minimal host, install
  `ca-certificates` or set `SSL_CERT_FILE`.
- A crash loses pings still waiting in the write queue: normally one batch
  (150 ms), under heavy load up to `writer_queue_capacity` events. A `fail` ping
  among them is the one alert that can be lost. On power loss, the last
  ping-only batches can also roll back; status changes and their alerts are
  flushed to disk.
- A cron time in the hour skipped by a spring-forward jump (for example
  `30 2 * * *` in `Europe/Berlin`) is expected at 03:00 local, right after the
  jump; a repeated fall-back time counts once. A host scheduler that skips the
  missing hour instead of running the job after the jump sends no ping that day,
  which gives one false DOWN a year: use a larger grace or avoid scheduling
  between 02:00 and 03:00 local time.
- Every check is kept in memory: about 500–600 bytes each.
- While merging staged pings (about every 1.5 s at full load), ferroping holds
  SQLite's write lock for up to about 0.5 s. Other writes wait for it.
- **Throughput is 10–15% below the pre-hardening build.** Against `main`
  on the same host, v0.1.0 saves 84% of its pings per second with the same
  compiler (91% in an earlier run where `main` used a newer compiler), and
  answers ~81–83% of its requests per second. The cost is in
  the new accept loop (`server::serve_listener`), about a third of it in the
  security headers. Accepted for v0.1; optimising the accept loop is planned for
  v0.2. See "Regression status" in [`bench/RESULTS.md`](bench/RESULTS.md).
- **A heavy retention pass cuts saved pings/s by about 85% for 60–120 s** under
  overload (measured with a 60 s interval and 1.5–2 M deletes per pass; the
  default interval is 300 s). Pacing retention is a v0.2 candidate. See
  "Retention under load" in [`bench/RESULTS.md`](bench/RESULTS.md).
- Each retention transaction trims 200 checks. On a slow disk one can hold the
  write lock for longer than the 5 s `busy_timeout` of other writers.
- The cost of rewriting `checks` rows in the WAL on every batch is only
  modelled, not measured. See "WAL per batch" in
  [`bench/RESULTS.md`](bench/RESULTS.md).
- Notifications are delivered **at least once**: an alert whose delivery
  succeeded but was not recorded (crash, timeout) is sent again. Webhook JSON v1
  carries no event id to de-duplicate on.
- SSRF guard: IPv4 addresses embedded in IPv6 are unwrapped for IPv4-mapped,
  IPv4-compatible, 6to4 and NAT64 (`64:ff9b::/96`, and `64:ff9b:1::/48` read
  from its low 32 bits only). Teredo and ISATAP addresses are not unwrapped.
- After the wall clock steps backwards, the hold on `down` alerts can last
  longer than one grace period, by up to the size of the step. On the very first
  start with ACME, the time spent obtaining the first certificate is not covered
  by the restart hold, so overdue checks may go `down` before pings can reach
  ferroping.
- Ideas measured and set aside for now (see `bench/RESULTS.md`):
  - a writer on rusqlite;
  - an LSM store (fjall) for pings;
  - merging staged pings in slices (would need staged rows clustered by check).
