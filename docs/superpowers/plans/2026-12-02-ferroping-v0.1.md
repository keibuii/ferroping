# ferroping v0.1 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

> **Status (2026-12-03): done.** Every task landed on `main` through PR #1. Later work
> changed parts of what this plan describes; read the code and `CLAUDE.md` for the
> current state, not this file:
> - The listeners were built on `axum::serve`; `axum-server` from the Tech Stack
>   below was never used. The pre-release hardening plan
>   (`2026-12-03-pre-release-hardening.md`, PR #2) then replaced `axum::serve` with a
>   hand-written accept loop and added `/livez` and `/readyz` (`/healthz` stays as
>   an alias of `/readyz`).
> - PR #12 moved the modules at the root of `src/` into `domain/`, `tasks/`,
>   `common/` and `http/`, so the file paths below are the old ones.

**Goal:** Build ferroping v0.1 — a lightweight, high-throughput, self-hosted push-based heartbeat monitor in Rust — as a release-ready open-source repo.

**Architecture:** One process. Ping requests only touch an in-memory registry and enqueue a write event; a writer task batches events into SQLite (WAL) and writes flips + a durable notification outbox in the same transaction; a scheduler task keeps a min-heap of deadlines; a dispatcher task sends outbox rows to Webhook/Telegram/Slack/Discord with retry. REST API + HTMX dashboard on the same axum server, which can listen on TCP, a Unix socket, TLS from files, or automatic ACME TLS.

**Tech Stack:** Rust (edition 2024), tokio, axum 0.8, sqlx (sqlite, migrations, `query!` macros with offline data), dashmap, chrono + chrono-tz + croner, askama + HTMX (vendored), reqwest (rustls), async-trait, axum-extra (private cookies), subtle, ipnet, axum-server + rustls + rustls-acme, figment + clap, tracing, thiserror/anyhow. Dev: tempfile, wiremock.

**Spec:** `docs/superpowers/specs/2026-12-02-ferroping-v0.1-design.md`

## Global Constraints

- Crate/binary name `ferroping`; repo `github.com/KeiBuii/ferroping`; license dual `MIT OR Apache-2.0`.
- Rust edition 2024, `rust-version = "1.85"`. Add dependencies with `cargo add` (latest compatible versions).
- `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test` must pass at the end of every task.
- sqlx `query!`/`query_as!` macros with committed `.sqlx/` offline data; CI builds with `SQLX_OFFLINE=true`. After changing any query run `cargo sqlx prepare -- --all-targets` and commit `.sqlx/`.
- Ping hot path never awaits a database call.
- Ping URL compatibility (Healthchecks): `/ping/{uuid}`, `/start`, `/fail`, `/log`, `/{0-255}`, `?rid=`; GET/HEAD/POST; `200 OK` body `OK`; unknown → `404` body `not found`.
- Body stored truncated to `ping_body_limit` (default 10240 bytes); requests over 1 MiB → 413.
- Defaults: listen `127.0.0.1:8000`; data dir `./data`; writer flush 150 ms or 5000 events; writer queue capacity 100 000; pings kept per check 100; flips kept per check 100; retention every 300 s; outbox max attempts 5, backoff `10s * 3^(attempts-1)`, per-attempt timeout 10 s; new check defaults period 86400 s, grace 3600 s; limits period 1..=31 536 000 s, grace 0..=31 536 000 s.
- Status and runtime columns of `checks` (`status`, `last_ping_at`, `last_start_at`, `last_start_rid`, `last_duration_ms`, `n_pings`) are written **only by the writer task**; API writes only configuration columns.
- Notifications only for transitions to `down`, and `down → up`. `new → up`, `paused → *`, `* → paused` are recorded as flips but not notified.
- Ping UUIDs in ferroping's logs are masked to the first 8 hex chars (`mask_id`).
- All env vars use prefix `FERROPING_`. Module-level `//!` doc comments explain what the module does and which Rust concepts it demonstrates (learning material).
- Do not push to GitHub; the final push happens only after the owner confirms.

## Review Focus

1. A check deleted via the API while its pings are still queued for the writer → that batch must still commit the other checks' pings (no FK failure aborting the batch). Test in Task 5.
2. Restart while a check is overdue and while outbox rows are pending → the check goes `down` exactly once and each pending notification is sent exactly once. Test in Task 11.
3. A ping carrying `X-Forwarded-For` from a peer not in `trusted_proxies` → stored `remote_addr` is the socket peer, not the header value. Test in Task 7.
4. A cron check whose timezone has a DST jump (e.g. `America/New_York`, `30 2 * * *` on 2026-03-08) → next expected time computed without panic and lands on the next valid occurrence. Test in Task 2.
5. Writer queue full → ping returns `503` with `Retry-After: 1` and the in-memory check state is **not** mutated for the rejected ping. Test in Task 7.

---

## File Structure

```
Cargo.toml, rust-toolchain.toml (stable), .gitignore, .env.example (DATABASE_URL=sqlite://dev.db)
migrations/0001_init.sql
src/main.rs            CLI (clap): `ferroping [--config PATH]`, `ferroping check-config`
src/lib.rs             module tree, re-exports
src/config.rs          Config (figment: defaults ← TOML ← env)
src/clock.rs           Clock trait, SystemClock, TokioClock (test-friendly)
src/model.rs           ids, Status, Schedule, PingKind, Check, Flip, mask_id
src/schedule.rs        next_expected / deadline / validation
src/state.rs           pure transitions (on_ping, on_deadline, pause) + Registry (DashMap)
src/db/mod.rs          pool setup (WAL), migrate
src/db/checks.rs, db/channels.rs, db/pings.rs, db/outbox.rs
src/writer.rs          WriteEvent, batching writer task
src/scheduler.rs       deadline heap task
src/notify/mod.rs      Notifier trait, Notification, build_notifier
src/notify/{webhook,telegram,slack,discord}.rs
src/notify/dispatcher.rs  outbox processor
src/app.rs             AppState, build(), run(), graceful shutdown
src/http/mod.rs        router assembly
src/http/client_ip.rs, http/ping.rs, http/api/{mod,checks,channels}.rs, http/error.rs
src/http/dashboard/{mod,auth}.rs, src/http/ops.rs (healthz, metrics)
src/metrics.rs         atomic counters + Prometheus text
src/retention.rs
src/server.rs          listen modes: tcp, unix, tls files, acme, http→https redirect
templates/*.html, static/htmx.min.js, static/app.css
tests/common/mod.rs, tests/ping_api.rs, tests/rest_api.rs, tests/notify.rs, tests/dashboard.rs, tests/recovery.rs, tests/listen.rs
bench/loadgen/ (separate small crate), bench/run.sh, bench/RESULTS.md
examples/ (systemd, docker-compose.yml, Caddyfile, nginx.conf, cron-wrapper.sh)
Dockerfile, Dockerfile.release, .github/workflows/{ci,release}.yml, .github/ISSUE_TEMPLATE/*, .github/pull_request_template.md
README.md, README.vi.md, LICENSE-MIT, LICENSE-APACHE, CONTRIBUTING.md, CHANGELOG.md, SECURITY.md
```

---

### Task 1: Scaffold, config, clock, CI

**Files:**
- Create: `Cargo.toml`, `rust-toolchain.toml`, `.gitignore` (`/target`, `/data`, `*.db*`, `.env`), `.env.example`, `src/main.rs`, `src/lib.rs`, `src/config.rs`, `src/clock.rs`, `.github/workflows/ci.yml`
- Test: unit tests in `src/config.rs`, `src/clock.rs`

**Interfaces:**
- Produces:
  - `pub struct Config { listen: String, data_dir: PathBuf, base_url: String, admin_password: Option<String>, api_key: Option<String>, secret_key: Option<String>, ping_body_limit: usize, writer_batch_max: usize, writer_flush_ms: u64, writer_queue_capacity: usize, pings_kept_per_check: u32, flips_kept_per_check: u32, retention_interval_secs: u64, trusted_proxies: Vec<ipnet::IpNet>, tls_cert: Option<PathBuf>, tls_key: Option<PathBuf>, acme_domains: Vec<String>, acme_email: Option<String>, acme_staging: bool, http_redirect_listen: Option<String>, metrics_enabled: bool, log_format: LogFormat }` (all `pub`, `Deserialize`, `Clone`, `Debug` with secrets redacted)
  - `pub enum LogFormat { Pretty, Json }`
  - `impl Config { pub fn load(path: Option<&Path>) -> Result<Config, ConfigError>; pub fn from_figment(f: Figment) -> Result<Config, ConfigError>; pub fn database_path(&self) -> PathBuf /* data_dir/ferroping.db */; pub fn is_https(&self) -> bool }`
  - `pub trait Clock: Send + Sync + 'static { fn now(&self) -> DateTime<Utc>; }`, `pub struct SystemClock;`, `pub struct TokioClock { /* base_utc + tokio Instant offset */ } impl TokioClock { pub fn new(start: DateTime<Utc>) -> Self }`
  - `pub fn init_tracing(format: LogFormat)` in `lib.rs`

- [x] **Step 1:** `cargo init --name ferroping`, set edition 2024, `rust-version = "1.85"`, `license = "MIT OR Apache-2.0"`, description, repository URL. `cargo add` the full dependency set from Tech Stack (tokio full, axum, sqlx with `runtime-tokio,sqlite,migrate,chrono,uuid,macros`, reqwest with `rustls-tls,json` and `default-features = false`, uuid `v4,serde`, serde derive, etc.) and dev-deps. Add `[profile.release] lto = "thin", codegen-units = 1, strip = true`.
- [x] **Step 2: Write failing tests** in `src/config.rs`:

```rust
#[test]
fn defaults_apply_without_file_or_env() {
    let c = Config::from_figment(Config::figment_defaults()).unwrap();
    assert_eq!(c.listen, "127.0.0.1:8000");
    assert_eq!(c.ping_body_limit, 10_240);
    assert_eq!(c.writer_flush_ms, 150);
    assert_eq!(c.writer_batch_max, 5_000);
    assert_eq!(c.writer_queue_capacity, 100_000);
    assert_eq!(c.pings_kept_per_check, 100);
    assert!(c.trusted_proxies.is_empty());
}
#[test]
fn env_overrides_and_lists_are_comma_separated() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("FERROPING_LISTEN", "unix:/run/f.sock");
        jail.set_env("FERROPING_TRUSTED_PROXIES", "127.0.0.1/32, 10.0.0.0/8");
        jail.set_env("FERROPING_ACME_DOMAINS", "a.example.com,b.example.com");
        let c = Config::load(None).unwrap();
        assert_eq!(c.listen, "unix:/run/f.sock");
        assert_eq!(c.trusted_proxies.len(), 2);
        assert_eq!(c.acme_domains, vec!["a.example.com", "b.example.com"]);
        Ok(())
    });
}
#[test]
fn debug_output_redacts_secrets() {
    let mut c = Config::from_figment(Config::figment_defaults()).unwrap();
    c.admin_password = Some("hunter2".into());
    assert!(!format!("{c:?}").contains("hunter2"));
}
```
  In `src/clock.rs`: `#[tokio::test(start_paused = true)] async fn tokio_clock_follows_paused_time()` — `TokioClock::new(t0)`, `tokio::time::advance(90s)`, assert `now() == t0 + 90s`.
- [x] **Step 3:** Run `cargo test` → FAIL (items missing).
- [x] **Step 4:** Implement. `Config::figment_defaults()` returns a `Figment` with `Serialized::defaults`. Env provider: `Env::prefixed("FERROPING_")`; comma-separated list fields deserialize from either a sequence or a comma string (custom `deserialize_with`). `Config::load` merges defaults ← TOML file (if given) ← env. `main.rs`: clap args `--config <PATH>` and subcommand `check-config` (prints redacted config, exits 0); default runs `ferroping::app::run(config)` (stub returning `Ok(())` for now, real in Task 7).
- [x] **Step 5:** Write `.github/workflows/ci.yml`: on push/PR; jobs on ubuntu-latest with `SQLX_OFFLINE=true`: `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test --all-features`; cache with `Swatinem/rust-cache`.
- [x] **Step 6:** Run `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test` → all PASS.
- [x] **Step 7:** Commit `chore: scaffold crate, config, clock, CI`.

---

### Task 2: Domain model and schedule math

**Files:**
- Create: `src/model.rs`, `src/schedule.rs`
- Test: unit tests in both files

**Interfaces:**
- Produces (`model.rs`):
  - `pub type CheckId = uuid::Uuid; pub type ChannelId = uuid::Uuid;`
  - `pub enum Status { New, Up, Down, Paused }` with `as_str()`/`FromStr` (`"new"|"up"|"down"|"paused"`), serde lowercase.
  - `pub enum Schedule { Period { period: chrono::Duration }, Cron { expr: String, tz: chrono_tz::Tz } }`
  - `pub enum PingKind { Success, Start, Fail, Log, ExitCode(u8) }` with `as_str()` → `"success"|"start"|"fail"|"log"|"exit_code"` and `fn is_completion(&self) -> bool` (Success/Fail/ExitCode) and `fn is_failure(&self) -> bool` (Fail or ExitCode(≠0)).
  - `pub struct Check { pub id, pub name: String, pub description: String, pub tags: Vec<String>, pub schedule: Schedule, pub grace: chrono::Duration, pub status: Status, pub last_ping_at: Option<DateTime<Utc>>, pub last_start_at: Option<DateTime<Utc>>, pub last_start_rid: Option<String>, pub last_duration_ms: Option<i64>, pub n_pings: i64, pub channel_ids: Vec<ChannelId>, pub created_at: DateTime<Utc>, pub updated_at: DateTime<Utc> }` (`Clone, Debug`)
  - `pub struct Flip { pub check_id: CheckId, pub from: Status, pub to: Status, pub at: DateTime<Utc>, pub reason: String }` with `pub fn should_notify(&self) -> bool`
  - `pub fn mask_id(id: &Uuid) -> String` → first 8 hex chars + `"…"`
- Produces (`schedule.rs`):
  - `pub fn next_expected(schedule: &Schedule, after: DateTime<Utc>) -> Result<DateTime<Utc>, ScheduleError>`
  - `pub fn deadline(check: &Check) -> Option<DateTime<Utc>>`
  - `pub fn parse_cron(expr: &str, tz: &str) -> Result<(String, chrono_tz::Tz), ScheduleError>`
  - `pub fn validate_period(secs: i64) -> Result<(), ScheduleError>`, `pub fn validate_grace(secs: i64) -> Result<(), ScheduleError>`
  - `#[derive(thiserror::Error)] pub enum ScheduleError { InvalidCron(String), InvalidTimezone(String), OutOfRange(&'static str) }`

- [x] **Step 1: Write failing tests** in `src/schedule.rs` (helper `check(schedule, status)` builds a `Check` with grace 60 s):

```rust
#[test] fn period_deadline_is_last_ping_plus_period_plus_grace() {
    // period 300s, grace 60s, last_ping 12:00:00, Up → deadline 12:06:00
}
#[test] fn new_paused_and_down_checks_have_no_deadline_unless_running() {
    // New/Paused/Down with no start → None
}
#[test] fn running_job_deadline_is_min_of_start_plus_grace_and_schedule() {
    // Up, last_ping 12:00, period 3600, grace 60, last_start 12:10 → deadline 12:11
}
#[test] fn new_check_with_start_gets_start_plus_grace() { /* New, start 12:00, grace 60 → 12:01 */ }
#[test] fn start_older_than_last_ping_is_not_running() { /* start 11:59, ping 12:00 → schedule deadline only */ }
#[test] fn cron_deadline_uses_timezone() {
    // "0 9 * * *" Asia/Ho_Chi_Minh, last ping 2026-12-02T01:30Z (08:30 local)
    // → expected 2026-12-02T02:00Z, deadline 02:01Z
}
#[test] fn cron_across_dst_gap_does_not_panic() {
    // "30 2 * * *" America/New_York, after 2026-03-08T06:00Z
    // → Ok(t) with t > after and t.with_timezone(&tz).hour() != 2 || it's 2026-03-09 02:30 local
}
#[test] fn invalid_cron_and_tz_are_rejected() {
    assert!(matches!(parse_cron("not a cron", "UTC"), Err(ScheduleError::InvalidCron(_))));
    assert!(matches!(parse_cron("* * * * *", "Mars/Base"), Err(ScheduleError::InvalidTimezone(_))));
}
#[test] fn period_and_grace_limits() {
    assert!(validate_period(0).is_err()); assert!(validate_period(1).is_ok());
    assert!(validate_period(31_536_001).is_err()); assert!(validate_grace(0).is_ok());
}
```
  In `model.rs`: `should_notify` table test — `(Up→Down)=true, (New→Down)=true, (Down→Up)=true, (New→Up)=false, (Paused→Up)=false, (Up→Paused)=false, (Paused→New)=false`; `mask_id` returns 8 chars + `…`; `ExitCode(0).is_failure()==false`, `ExitCode(3).is_failure()==true`.
- [x] **Step 2:** `cargo test` → FAIL.
- [x] **Step 3:** Implement. Cron uses `croner` 5-field syntax; evaluate in `tz` via `chrono_tz` then convert to UTC; "next strictly after `after`". `deadline()` rule: running = `last_start_at` is `Some` and (`last_ping_at` is `None` or `last_start_at > last_ping_at`); `Down`/`Paused` → `None`; `New` → `start + grace` if running else `None`; `Up` → `next_expected(last_ping_at) + grace`, min'd with `start + grace` if running.
- [x] **Step 4:** `cargo test` → PASS. Clippy/fmt clean.
- [x] **Step 5:** Commit `feat: domain model and schedule math`.

---

### Task 3: State transitions and in-memory registry

**Files:**
- Create: `src/state.rs`
- Test: unit tests in `src/state.rs`

**Interfaces:**
- Consumes: Task 2 types, `schedule::deadline`.
- Produces:
  - `pub struct PingInput { pub kind: PingKind, pub rid: Option<String>, pub at: DateTime<Utc>, pub method: String, pub remote_addr: Option<IpAddr>, pub user_agent: Option<String>, pub body: String }`
  - `pub struct PingRecord { pub check_id: CheckId, pub kind: PingKind, pub rid: Option<String>, pub at: DateTime<Utc>, pub method: String, pub remote_addr: Option<String>, pub user_agent: Option<String>, pub body: String, pub duration_ms: Option<i64> }`
  - `pub struct RuntimeSnapshot { pub check_id, pub status: Status, pub last_ping_at, pub last_start_at, pub last_start_rid, pub last_duration_ms, pub n_pings: i64 }` + `impl From<&Check> for RuntimeSnapshot`
  - `pub struct PingOutcome { pub record: PingRecord, pub snapshot: RuntimeSnapshot, pub flip: Option<Flip>, pub reschedule: Option<DateTime<Utc>> }` — `reschedule` is `Some(deadline)` when the deadline may have moved **earlier** or was newly created (transition into Up/New-running, or any Start ping).
  - Pure fns: `pub fn on_ping(check: &mut Check, input: PingInput) -> PingOutcome`, `pub fn on_deadline(check: &mut Check, now: DateTime<Utc>) -> Option<Flip>`, `pub fn pause(check: &mut Check, now) -> Option<Flip>`
  - `pub struct Registry` with: `new()`, `insert(Check)`, `remove(&CheckId) -> Option<Check>`, `get(&CheckId) -> Option<Check>` (clone), `list() -> Vec<Check>`, `contains(&CheckId) -> bool`, `apply_ping(&CheckId, PingInput) -> Option<PingOutcome>`, `expire(&CheckId, now) -> Option<(Flip, RuntimeSnapshot)>`, `pause(&CheckId, now) -> Option<(Flip, RuntimeSnapshot)>`, `update_config(&CheckId, f: impl FnOnce(&mut Check)) -> Option<Check>`, `deadline_of(&CheckId) -> Option<DateTime<Utc>>`, `count_by_status() -> [(Status, usize); 4]`. Backed by `DashMap<CheckId, Check>`; module doc explains why DashMap (sharded locks, no global mutex on hot path).

- [x] **Step 1: Write failing tests** (one test each):
  - `first_success_moves_new_to_up_without_notify` → status Up, flip `Some(New→Up)`, `should_notify()==false`, `reschedule.is_some()`, `n_pings==1`, `last_ping_at==at`.
  - `success_on_up_has_no_flip_and_no_reschedule`.
  - `fail_ping_moves_up_to_down` → flip Up→Down reason `"ping: fail"`; `exit_code_3_moves_up_to_down` reason `"ping: exit code 3"`; `exit_code_0_is_success`.
  - `success_on_down_moves_to_up_and_notifies` → flip Down→Up, `should_notify()`.
  - `fail_on_down_has_no_flip`.
  - `log_ping_counts_but_changes_nothing` → `n_pings` +1, `last_ping_at` unchanged, no flip.
  - `start_sets_running_and_reschedules` → `last_start_at==at`, `reschedule==Some(at+grace)` (when that is earlier).
  - `completion_with_matching_rid_records_duration` → start rid "a" at t, success rid "a" at t+1500ms → `duration_ms==Some(1500)`, `last_duration_ms==Some(1500)`, start cleared; `completion_with_other_rid_has_no_duration`.
  - `ping_on_paused_resumes` → success: Paused→Up (no notify); start: Paused→New.
  - `on_deadline_before_deadline_is_noop`, `on_deadline_after_deadline_marks_down` (reason `"deadline missed"`; if running, `"run did not complete"`), `on_deadline_twice_flips_once`.
  - `pause_from_up_has_flip_and_clears_deadline` → `deadline(check)==None`.
  - `registry_apply_ping_unknown_id_returns_none`.
- [x] **Step 2:** `cargo test state::` → FAIL.
- [x] **Step 3:** Implement pure functions first, then `Registry` delegating to them under `get_mut`.
- [x] **Step 4:** `cargo test` → PASS.
- [x] **Step 5:** Commit `feat: state transitions and in-memory registry`.

---

### Task 4: Database layer

**Files:**
- Create: `migrations/0001_init.sql`, `src/db/mod.rs`, `src/db/checks.rs`, `src/db/channels.rs`, `src/db/pings.rs`, `src/db/outbox.rs`, `.sqlx/` (generated)
- Test: `#[sqlx::test]` or tempdir-based tests inside each `db/*.rs`

**Interfaces:**
- Produces:
  - `pub async fn connect(path: &Path) -> Result<SqlitePool, sqlx::Error>` — create file if missing, `journal_mode=WAL`, `synchronous=NORMAL`, `busy_timeout=5s`, `foreign_keys=ON`; runs `sqlx::migrate!()`.
  - `db::checks`: `insert(&pool, &Check)`, `update_config(&pool, &Check)` (name, description, tags, schedule, grace, channel links, updated_at only), `delete(&pool, id) -> bool`, `load_all(&pool) -> Vec<Check>` (with channel_ids), `get(&pool, id) -> Option<Check>`
  - `db::channels`: `pub struct ChannelRow { pub id, pub name: String, pub kind: ChannelKind, pub config: serde_json::Value, pub created_at }`, `pub enum ChannelKind { Webhook, Telegram, Slack, Discord }`; `insert`, `update`, `delete -> bool`, `list`, `get`
  - `db::pings`: `list_for_check(&pool, id, limit: u32) -> Vec<PingRecord>` (newest first), `list_flips(&pool, id, limit) -> Vec<Flip>`
  - `db::outbox`: `pub struct OutboxItem { pub id: i64, pub attempts: i64, pub flip: Flip, pub check_name: String, pub last_ping_at: Option<DateTime<Utc>>, pub channel: ChannelRow }`; `due(&pool, now, limit) -> Vec<OutboxItem>`, `mark_sent(&pool, id, now)`, `mark_retry(&pool, id, attempts, next_at, err: &str)`, `mark_failed(&pool, id, attempts, err)`, `next_due_at(&pool) -> Option<DateTime<Utc>>`, `pending_count(&pool) -> i64`
  - Writer-only fns live in Task 5.

- [x] **Step 1:** Write `migrations/0001_init.sql`:

```sql
CREATE TABLE checks (
  id TEXT PRIMARY KEY, name TEXT NOT NULL, description TEXT NOT NULL DEFAULT '',
  tags TEXT NOT NULL DEFAULT '',                -- space-separated
  schedule_kind TEXT NOT NULL CHECK (schedule_kind IN ('period','cron')),
  period_secs INTEGER, cron_expr TEXT, timezone TEXT NOT NULL DEFAULT 'UTC',
  grace_secs INTEGER NOT NULL,
  status TEXT NOT NULL DEFAULT 'new',
  last_ping_at TEXT, last_start_at TEXT, last_start_rid TEXT, last_duration_ms INTEGER,
  n_pings INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL
);
CREATE TABLE pings (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  check_id TEXT NOT NULL REFERENCES checks(id) ON DELETE CASCADE,
  kind TEXT NOT NULL, exit_code INTEGER, rid TEXT, received_at TEXT NOT NULL,
  method TEXT NOT NULL, remote_addr TEXT, user_agent TEXT, body TEXT NOT NULL DEFAULT '',
  duration_ms INTEGER
);
CREATE INDEX pings_check_id ON pings(check_id, id);
CREATE TABLE flips (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  check_id TEXT NOT NULL REFERENCES checks(id) ON DELETE CASCADE,
  from_status TEXT NOT NULL, to_status TEXT NOT NULL, at TEXT NOT NULL, reason TEXT NOT NULL
);
CREATE INDEX flips_check_id ON flips(check_id, id);
CREATE TABLE channels (
  id TEXT PRIMARY KEY, name TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('webhook','telegram','slack','discord')),
  config TEXT NOT NULL, created_at TEXT NOT NULL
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
  state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','sent','failed')),
  attempts INTEGER NOT NULL DEFAULT 0, next_attempt_at TEXT NOT NULL,
  last_error TEXT, updated_at TEXT NOT NULL
);
CREATE INDEX outbox_due ON outbox(state, next_attempt_at);
```
  Timestamps stored as RFC 3339 UTC text.
- [x] **Step 2:** Install `sqlx-cli` (`cargo install sqlx-cli --no-default-features --features sqlite,rustls`), create `dev.db` with `sqlx database setup`.
- [x] **Step 3: Write failing tests:** `checks_roundtrip_period_and_cron` (insert both kinds incl. tags and channel links → `load_all` returns equal configs); `update_config_does_not_touch_runtime_columns` (set status column to `down` via raw SQL, call `update_config`, status still `down`); `delete_cascades_pings_flips_links`; `channels_crud`; `outbox_due_respects_state_and_time` (pending past-due returned, pending future not, sent not); `mark_retry_then_failed`.
- [x] **Step 4:** `cargo test db::` → FAIL. Implement with `query!`/`query_as!`. Run `cargo sqlx prepare -- --all-targets`.
- [x] **Step 5:** `SQLX_OFFLINE=true cargo test` → PASS.
- [x] **Step 6:** Commit `feat: sqlite schema and repositories` (include `.sqlx/`).

---

### Task 5: Batching writer with flips and outbox

**Files:**
- Create: `src/writer.rs`
- Test: unit/integration tests in `src/writer.rs`

**Interfaces:**
- Consumes: `PingRecord`, `RuntimeSnapshot`, `Flip`, `db::connect`.
- Produces:
  - `pub enum WriteEvent { Ping { record: PingRecord, snapshot: RuntimeSnapshot, flip: Option<Flip> }, Flip { flip: Flip, snapshot: RuntimeSnapshot } }`
  - `pub struct WriterConfig { pub batch_max: usize, pub flush_interval: Duration }`
  - `pub struct BatchStats { pub events: usize, pub pings: usize, pub flips: usize, pub outbox_rows: usize, pub elapsed: Duration }`
  - `pub async fn write_batch(pool: &SqlitePool, events: Vec<WriteEvent>) -> Result<BatchStats, sqlx::Error>`
  - `pub fn spawn_writer(pool: SqlitePool, rx: mpsc::Receiver<WriteEvent>, cfg: WriterConfig, outbox_wake: Arc<Notify>, metrics: Arc<Metrics>) -> JoinHandle<()>` — flushes when `batch_max` reached, `flush_interval` elapsed, **immediately** when an event carries a flip, and drains + flushes everything when the channel closes (graceful shutdown). After a commit that wrote outbox rows, calls `outbox_wake.notify_one()`.
  - (`Metrics` is introduced here as a minimal struct in `src/metrics.rs` with the writer counters; Task 11 extends it.)

- [x] **Step 1: Write failing tests:**
  - `batch_writes_pings_and_coalesces_snapshots` — 3 ping events for check A (n_pings 1,2,3) + 1 for B → 4 ping rows; A's row `n_pings == 3`.
  - `flip_writes_flip_row_and_outbox_per_linked_channel` — check linked to 2 channels, Up→Down flip → 1 flip row, 2 outbox rows `pending`, `next_attempt_at <= now`.
  - `non_notifying_flip_writes_no_outbox` — New→Up.
  - `deleted_check_does_not_abort_batch` (Review Focus 1) — events for A (deleted from DB before write) and B → `write_batch` Ok; B's pings present; no rows for A.
  - `writer_flushes_on_channel_close` — send 10 events, drop sender, await handle → 10 rows.
  - `writer_flushes_flip_without_waiting_interval` — `flush_interval = 10s`, send a flip event, assert row present within 200 ms.
- [x] **Step 2:** `cargo test writer::` → FAIL.
- [x] **Step 3:** Implement. One transaction per batch. Ping insert: `INSERT INTO pings (...) SELECT ... WHERE EXISTS (SELECT 1 FROM checks WHERE id = ?)`. Snapshot coalescing: keep last snapshot per check in a `HashMap`, then one `UPDATE checks SET status=?, last_ping_at=?, ... WHERE id=?` each. Flip: insert row, then `INSERT INTO outbox (flip_id, channel_id, next_attempt_at, updated_at) SELECT ?, channel_id, ?, ? FROM check_channels WHERE check_id = ?` only when `should_notify()`. Loop uses `tokio::select!` on `rx.recv()` and a `sleep_until(next_flush)`. On DB error: log, increment error metric, drop the batch (never panic).
- [x] **Step 4:** `cargo sqlx prepare -- --all-targets`; `cargo test` → PASS.
- [x] **Step 5:** Commit `feat: batching writer with durable outbox`.

---

### Task 6: Deadline scheduler

**Files:**
- Create: `src/scheduler.rs`
- Test: tests in `src/scheduler.rs` using `#[tokio::test(start_paused = true)]` + `TokioClock`

**Interfaces:**
- Consumes: `Registry::{deadline_of, expire}`, `WriteEvent::Flip`, `Clock`.
- Produces:
  - `#[derive(Clone)] pub struct SchedulerHandle { /* mpsc::UnboundedSender<(CheckId, DateTime<Utc>)> */ } impl SchedulerHandle { pub fn schedule(&self, id: CheckId, at: DateTime<Utc>) }`
  - `pub fn spawn_scheduler(registry: Arc<Registry>, writer_tx: mpsc::Sender<WriteEvent>, clock: Arc<dyn Clock>) -> (SchedulerHandle, JoinHandle<()>)`
- Algorithm (lazy rescheduling; module doc explains it): heap of `Reverse((deadline, CheckId))`. Pop due entry → `registry.deadline_of(id)`: `None` → drop; `Some(d) if d > now` → push `(d, id)`; else `registry.expire(id, now)` → if flip, `writer_tx.send(WriteEvent::Flip{..}).await`. Callers must call `schedule()` whenever a deadline is created or may move earlier (PingOutcome.reschedule, check create/update, startup). Later deadlines need no message — lazy re-push handles them. Wait with `tokio::select!` on rx and `sleep(earliest - clock.now())`.

- [x] **Step 1: Write failing tests:**
  - `missed_deadline_emits_down_flip` — Up check, period 60 s, grace 10 s, scheduled; advance 71 s → writer rx receives `Flip { to: Down }`.
  - `ping_before_deadline_postpones_lazily` — at 50 s update registry via `apply_ping` (no schedule call); advance to 71 s → nothing; advance to 121 s → Down.
  - `earlier_deadline_from_start_ping_is_honoured` — period 3600 s, at 10 s Start ping + `schedule(reschedule)`, grace 10 s → Down at ~20 s with reason `"run did not complete"`.
  - `deleted_check_is_dropped` — remove from registry → no flip.
  - `duplicate_entries_flip_once`.
- [x] **Step 2:** FAIL → implement → PASS.
- [x] **Step 3:** Commit `feat: deadline scheduler`.

---

### Task 7: App wiring, ping endpoint, client IP, backpressure

**Files:**
- Create: `src/app.rs`, `src/http/mod.rs`, `src/http/ping.rs`, `src/http/client_ip.rs`, `tests/common/mod.rs`, `tests/ping_api.rs`
- Modify: `src/main.rs` (call `app::run`)

**Interfaces:**
- Consumes: everything above.
- Produces:
  - `#[derive(Clone)] pub struct AppState { pub cfg: Arc<Config>, pub registry: Arc<Registry>, pub pool: SqlitePool, pub writer_tx: mpsc::Sender<WriteEvent>, pub scheduler: SchedulerHandle, pub outbox_wake: Arc<Notify>, pub metrics: Arc<Metrics>, pub clock: Arc<dyn Clock>, pub http: reqwest::Client, pub cookie_key: axum_extra::extract::cookie::Key }`
  - `pub struct Background { handles: Vec<JoinHandle<()>> } impl Background { pub async fn shutdown(self, state: AppState) }` — drops senders, awaits writer drain (timeout 10 s).
  - `pub enum WriterMode { Normal, Paused }` (`Paused` = test hook: receiver held but never drained) and `pub async fn build_with(cfg: Config, clock: Arc<dyn Clock>, writer: WriterMode) -> anyhow::Result<(Router, AppState, Background)>`; `build(cfg, clock)` = `build_with(cfg, clock, WriterMode::Normal)`.
  - `pub async fn build(cfg: Config, clock: Arc<dyn Clock>) -> anyhow::Result<(Router, AppState, Background)>` — connect DB, load checks into registry, spawn writer/scheduler (dispatcher & retention added in Tasks 8/11), `schedule()` every check that has a deadline, build router.
  - `pub async fn run(cfg: Config) -> anyhow::Result<()>` — init tracing, `build`, `server::serve` (Task 12; for now plain TCP), wait for Ctrl-C/SIGTERM, graceful shutdown.
  - `pub fn router(state: AppState) -> Router` in `http/mod.rs` (API/dashboard/ops merged in later tasks).
  - `pub fn client_ip(peer: Option<SocketAddr>, headers: &HeaderMap, trusted: &[IpNet]) -> Option<IpAddr>` — `peer == None` (unix socket) counts as trusted; if trusted, take right-most `X-Forwarded-For` entry not in `trusted` (fallback `Forwarded: for=`), else peer IP.
  - tests/common: `pub struct TestApp { pub addr: SocketAddr, pub base: String, pub client: reqwest::Client, pub state: AppState, _dir: TempDir }` with `pub async fn spawn(f: impl FnOnce(&mut Config)) -> TestApp` and `pub async fn create_check(&self, period_secs: i64, grace_secs: i64) -> Uuid` (inserts via `db::checks::insert` + registry + schedule until the API exists; switch to API in Task 9).

- [x] **Step 1: Write failing tests** in `tests/ping_api.rs`:
  - `success_ping_returns_ok_and_marks_up` — GET `/ping/{id}` → 200 body `OK`; registry status Up; after 300 ms one row in `pings`.
  - `all_variants_route_correctly` — `/start`, `/fail`, `/log`, `/0`, `/7`, `?rid=x` record kinds `start, fail, log, exit_code(0), exit_code(7)` and rid.
  - `head_and_post_are_accepted`; `post_body_is_stored_truncated` — `ping_body_limit=16`, body 100 bytes → stored length 16.
  - `unknown_uuid_is_404_not_found` and `garbage_uuid_is_404`; `exit_code_256_is_400`.
  - `body_over_1mib_is_413`.
  - `xff_from_untrusted_peer_is_ignored` (Review Focus 3) — header `X-Forwarded-For: 1.2.3.4`, no trusted proxies → stored `remote_addr == "127.0.0.1"`; `xff_from_trusted_peer_is_used` — `trusted_proxies=["127.0.0.1/32"]` → `"1.2.3.4"`.
  - `full_queue_returns_503_and_does_not_mutate_state` (Review Focus 5) — build with `writer_queue_capacity=1` and a writer that is paused (test hook: `AppState` built via `app::build_with(cfg, clock, WriterMode::Paused)` that holds the receiver without draining); first ping 200, second → 503 with `Retry-After: 1`, registry `n_pings == 1`.
  - Unit tests for `client_ip` in `src/http/client_ip.rs` (multiple XFF hops, IPv6, malformed header → peer).
- [x] **Step 2:** `cargo test --test ping_api` → FAIL.
- [x] **Step 3:** Implement handler: parse path → `try_reserve()` on `writer_tx` (Full → 503 + metric) → `registry.apply_ping` (None → 404 + metric) → `permit.send(WriteEvent::Ping{..})` → `if let Some(d) = outcome.reschedule { scheduler.schedule(id, d) }` → `"OK"`. Body: route-level `DefaultBodyLimit::max(1 << 20)`, truncate on a UTF-8 char boundary with lossy decode. Routes for GET/HEAD/POST. Static segments (`start|fail|log`) take precedence over `{code}`. Log with `mask_id`.
- [x] **Step 4:** `cargo test` → PASS. Manual smoke: `cargo run`, then `curl -i localhost:8000/ping/<random-uuid>` → 404.
- [x] **Step 5:** Commit `feat: ping endpoint with batching and backpressure`.

---

### Task 8: Notifiers and outbox dispatcher

**Files:**
- Create: `src/notify/mod.rs`, `src/notify/webhook.rs`, `src/notify/telegram.rs`, `src/notify/slack.rs`, `src/notify/discord.rs`, `src/notify/dispatcher.rs`, `tests/notify.rs`
- Modify: `src/app.rs` (spawn dispatcher)

**Interfaces:**
- Produces:
  - `pub struct Notification { pub check_id: CheckId, pub check_name: String, pub status: Status, pub previous: Status, pub at: DateTime<Utc>, pub last_ping_at: Option<DateTime<Utc>>, pub reason: String, pub url: Option<String> /* {base_url}/checks/{id} */ }` with `pub fn text(&self) -> String` → e.g. `"🔴 backup-db is DOWN (deadline missed). Last ping: 2026-12-02 08:00:00 UTC. https://…"` / `"🟢 backup-db is UP again …"`; `pub fn test(channel_name) -> Notification`.
  - `#[async_trait] pub trait Notifier: Send + Sync { async fn send(&self, http: &reqwest::Client, n: &Notification) -> Result<(), NotifyError>; }`
  - Configs (serde, stored in `channels.config`): `WebhookConfig { url: String }` → POST JSON `{event:"flip", check_id, check_name, status, previous_status, at, last_ping_at, reason, url}`; `TelegramConfig { bot_token: String, chat_id: String, api_base: Option<String> /* default https://api.telegram.org */ }` → POST `{api_base}/bot{token}/sendMessage` `{chat_id, text}`; `SlackConfig { webhook_url }` → `{text}`; `DiscordConfig { webhook_url }` → `{content}`.
  - `pub fn build_notifier(kind: ChannelKind, config: &serde_json::Value) -> Result<Box<dyn Notifier>, NotifyError>` (also used by API to validate configs).
  - `pub fn spawn_dispatcher(pool, http, wake: Arc<Notify>, clock: Arc<dyn Clock>, base_url: String, metrics: Arc<Metrics>) -> JoinHandle<()>` — loop: `outbox::due(now, 100)`, send each with 10 s timeout; success → `mark_sent`; error → attempts+1, if `>= 5` `mark_failed` else `mark_retry(next = now + 10s * 3^(attempts-1))`; then wait on `wake.notified()` or `sleep_until(next_due_at)` (cap 60 s).
  - `pub async fn send_test(http, kind, config, name) -> Result<(), NotifyError>`

- [x] **Step 1: Write failing tests** (wiremock servers):
  - per channel kind: `webhook_posts_expected_json`, `telegram_posts_send_message`, `slack_posts_text`, `discord_posts_content` — assert path, method, and JSON fields.
  - `non_2xx_is_error`.
  - `dispatcher_sends_pending_and_marks_sent` — insert check+channel+flip+outbox row, spawn dispatcher, wake → mock received 1 request, row `sent`.
  - `dispatcher_retries_with_backoff_then_fails` — mock returns 500; with `TokioClock` paused time advance through 10s, 30s, 90s, 270s → 5 attempts total, row `failed`, `last_error` set.
  - `end_to_end_fail_ping_triggers_webhook` in `tests/notify.rs` — TestApp, webhook channel linked, ping `/fail` → mock receives `status: "down"` within 1 s.
- [x] **Step 2:** FAIL → implement → `cargo sqlx prepare -- --all-targets` → PASS.
- [x] **Step 3:** Commit `feat: notifiers and outbox dispatcher`.

---

### Task 9: REST API

**Files:**
- Create: `src/http/error.rs`, `src/http/api/mod.rs`, `src/http/api/checks.rs`, `src/http/api/channels.rs`, `tests/rest_api.rs`
- Modify: `src/http/mod.rs`, `tests/common/mod.rs` (`create_check` via API)

**Interfaces:**
- Produces:
  - `pub enum ApiError { NotFound, InvalidInput(String), Unauthorized, ApiDisabled, Conflict(String), Internal(anyhow::Error) }` → JSON `{"error": msg, "code": "not_found"|"invalid_input"|"unauthorized"|"api_disabled"|"conflict"|"internal"}` with 404/400/401/401/409/500.
  - Auth middleware: `Authorization: Bearer <key>` or `X-Api-Key: <key>`, constant-time compare (`subtle`); `api_key` unset → every `/api` request `401 api_disabled`.
  - JSON shapes:
    - `CheckView { id, name, description, tags: Vec<String>, schedule: ScheduleView, grace_secs, status, last_ping_at, last_start_at, last_duration_ms, n_pings, ping_url /* {base_url}/ping/{id} */, channels: Vec<Uuid>, next_deadline: Option<DateTime>, created_at, updated_at }`
    - `#[serde(tag = "kind", rename_all = "lowercase")] enum ScheduleView { Period { period_secs: i64 }, Cron { cron: String, tz: String } }`
    - `CreateCheck { id: Option<Uuid>, name: String, description: Option<String>, tags: Option<Vec<String>>, schedule: Option<ScheduleView> /* default period 86400 */, grace_secs: Option<i64> /* default 3600 */, channels: Option<Vec<Uuid>> }`; `UpdateCheck` = same fields all optional except no `id`.
    - `ChannelView { id, name, kind, config }`, `CreateChannel { name, kind, config }`, `UpdateChannel { name: Option, config: Option }`.
  - Endpoints (all under `/api/v1`): `GET/POST /checks`, `GET/PATCH/DELETE /checks/{id}`, `POST /checks/{id}/pause`, `GET /checks/{id}/pings?limit=` (default 50, max 100), `GET /checks/{id}/flips?limit=`, `GET/POST /channels`, `GET/PATCH/DELETE /channels/{id}`, `POST /channels/{id}/test`.
  - Shared service fns used by both API and dashboard (in `src/http/api/checks.rs`, `pub`): `create_check(state, CreateCheck) -> Result<Check, ApiError>`, `update_check(state, id, UpdateCheck)`, `delete_check(state, id)`, `pause_check(state, id)`; same for channels.
- Rules: create writes DB then `registry.insert` (status New, no schedule needed); update writes config columns, then `registry.update_config`, then `schedule(id, d)` if a deadline exists; delete removes from DB then registry; pause → `registry.pause` → `writer_tx.send(WriteEvent::Flip)`. Duplicate `id` → 409. Unknown channel ids → 400. Channel config validated with `build_notifier`.

- [x] **Step 1: Write failing tests:** `api_requires_key` (no key → 401 `unauthorized`; key unset → 401 `api_disabled`), `create_with_defaults` (period 86400, grace 3600, status new, ping_url uses base_url), `create_with_existing_uuid_keeps_it` and `duplicate_uuid_is_409`, `create_cron_check_validates_tz`, `invalid_period_is_400`, `patch_updates_config_and_preserves_runtime`, `pause_then_ping_resumes`, `delete_then_ping_is_404`, `pings_and_flips_endpoints_list_newest_first`, `channel_crud_and_invalid_config_400`, `channel_test_hits_webhook` (wiremock).
- [x] **Step 2:** FAIL → implement → PASS. Switch `TestApp::create_check` to the API.
- [x] **Step 3:** Commit `feat: REST API`.

---

### Task 10: Dashboard

**Files:**
- Create: `src/http/dashboard/mod.rs`, `src/http/dashboard/auth.rs`, `templates/{base,login,checks,checks_table,check_detail,check_form,channels,channel_form}.html`, `static/htmx.min.js` (vendored HTMX 2.x, pinned version noted in file header), `static/app.css`, `tests/dashboard.rs`
- Modify: `src/http/mod.rs`, `src/app.rs` (cookie key)

**Interfaces:**
- Consumes: Task 9 service fns.
- Produces:
  - Cookie key: from `secret_key` (base64, ≥64 bytes) else read/create `data_dir/secret.key` (random 64 bytes, file mode 0600).
  - Session: `PrivateCookieJar` cookie `ferroping_session` = expiry timestamp (7 days); `HttpOnly`, `SameSite=Lax`, `Secure` iff `cfg.is_https()`, `Path=/`.
  - Routes: `GET/POST /login`, `POST /logout`, `GET /` (checks list), `GET /partials/checks` (table, polled every 5 s with `hx-get`/`hx-trigger="every 5s"`), `GET /checks/new`, `POST /checks`, `GET /checks/{id}`, `GET /checks/{id}/edit`, `POST /checks/{id}` (update), `POST /checks/{id}/pause`, `POST /checks/{id}/delete`, `GET /channels`, `GET /channels/new`, `POST /channels`, `POST /channels/{id}/delete`, `POST /channels/{id}/test`, `GET /static/*` (rust-embed or `include_bytes!`).
  - Unauthenticated dashboard request → 303 to `/login`. `admin_password` unset → login page shows "Dashboard disabled: set FERROPING_ADMIN_PASSWORD" and login always fails. Password compare constant-time.
  - Check detail shows ping URL, copy button, example `curl -fsS -m 10 --retry 5 {ping_url}`, last 50 pings, last 20 flips.
- [x] **Step 1: Write failing tests:** `dashboard_redirects_to_login`, `wrong_password_rejected`, `login_sets_secure_cookie_only_on_https` (base_url `https://…` → `Secure` present; http → absent), `logged_in_user_sees_check_list` (body contains check name), `create_check_via_form`, `templates_escape_html` (check named `<script>` rendered escaped), `static_htmx_served`.
- [x] **Step 2:** FAIL → implement → PASS.
- [x] **Step 3:** Manual check: `cargo run` with admin password, open the UI, create a check, ping it with curl, watch status refresh.
- [x] **Step 4:** Commit `feat: HTMX dashboard`.

---

### Task 11: Recovery, retention, metrics, healthz

**Files:**
- Create: `src/retention.rs`, `src/http/ops.rs`, `tests/recovery.rs`
- Modify: `src/metrics.rs`, `src/app.rs`, `src/http/mod.rs`

**Interfaces:**
- Produces:
  - `pub fn spawn_retention(pool, cfg: RetentionConfig { pings_kept: u32, flips_kept: u32, interval: Duration }, clock) -> JoinHandle<()>` and `pub async fn run_once(pool, &RetentionConfig, now) -> Result<RetentionStats>` — keep newest N pings and flips per check (window function), delete `outbox` rows in `sent`/`failed` older than 7 days.
  - `Metrics` counters: `pings_total{kind}`, `pings_unknown_total`, `pings_rejected_total`, `writer_batches_total`, `writer_events_total`, `writer_errors_total`, `writer_batch_seconds_sum`, `notifications_sent_total`, `notifications_failed_total`. `pub async fn render(state: &AppState) -> String` adds gauges `ferroping_checks{status}`, `ferroping_writer_queue_depth`, `ferroping_outbox_pending`. Names prefixed `ferroping_`.
  - `GET /healthz` → 200 `ok` if a `SELECT 1` succeeds within 1 s else 503. `GET /metrics` when `metrics_enabled`.
- [x] **Step 1: Write failing tests:**
  - `restart_marks_overdue_check_down_once` (Review Focus 2) — TestApp A: create check period 1 s grace 0 s, ping, shut down gracefully; wait 2 s; TestApp B on same data dir with webhook channel linked → exactly one `down` webhook within 2 s; flips table has exactly one Up→Down.
  - `restart_resends_pending_outbox_once` — insert pending outbox row directly, start app → webhook receives exactly 1 request, row `sent`; after another restart, 0 requests.
  - `graceful_shutdown_flushes_queued_pings` — 1000 pings, immediate shutdown → 1000 rows.
  - `retention_keeps_newest_n` — 150 pings, N=100 → 100 newest remain.
  - `metrics_exposes_counters` — after 3 pings, `/metrics` contains `ferroping_pings_total{kind="success"} 3`.
  - `healthz_ok`.
- [x] **Step 2:** FAIL → implement → PASS.
- [x] **Step 3:** Commit `feat: recovery, retention, metrics, healthz`.

---

### Task 12: Listen modes (TCP, Unix socket, TLS files, ACME)

**Files:**
- Create: `src/server.rs`, `tests/listen.rs`
- Modify: `src/app.rs`, `Cargo.toml` (feature `tls` default-on gating `axum-server`, `rustls`, `rustls-acme`)

**Interfaces:**
- Produces:
  - `pub enum ListenMode { Tcp(SocketAddr), Unix(PathBuf), TlsFiles { addr: SocketAddr, cert: PathBuf, key: PathBuf }, Acme { addr: SocketAddr, domains: Vec<String>, email: Option<String>, cache_dir: PathBuf, staging: bool } }`
  - `pub fn listen_mode(cfg: &Config) -> Result<ListenMode, ConfigError>` — `unix:` prefix → Unix; `tls_cert`+`tls_key` → TlsFiles; non-empty `acme_domains` → Acme (cache `data_dir/acme`); otherwise Tcp. Both TLS files and ACME set → error. TLS modes without feature `tls` → error naming the feature.
  - `pub async fn serve(router: Router, mode: ListenMode, redirect: Option<SocketAddr>, shutdown: impl Future<Output=()> + Send + 'static) -> anyhow::Result<()>` — TCP/TLS use `ConnectInfo<SocketAddr>`; Unix: remove stale socket file, set mode 0660, peer treated as trusted (no `ConnectInfo`, handlers receive `None`). Optional `http_redirect_listen` serves 308 to `https://{host}{path}`.
- [x] **Step 1: Write failing tests:** `listen_mode_selection` (table of configs → modes, conflict error), `unix_socket_serves_ping` (hyper client over `UnixStream`; `#[cfg(unix)]`), `tls_files_serve_ping` (generate self-signed cert with `rcgen` dev-dep, reqwest with `danger_accept_invalid_certs`), `redirect_listener_returns_308`. ACME is not exercised in tests (needs public DNS); covered by `listen_mode_selection` and manual docs.
- [x] **Step 2:** FAIL → implement → PASS. `cargo build --no-default-features` also compiles.
- [x] **Step 3:** Commit `feat: unix socket, TLS and ACME listen modes`.

---

### Task 13: Packaging and release pipeline

**Files:**
- Create: `Dockerfile`, `Dockerfile.release`, `.dockerignore`, `.github/workflows/release.yml`, `examples/docker-compose.yml`, `examples/docker-compose.caddy.yml`, `examples/Caddyfile`, `examples/nginx.conf`, `examples/ferroping.service`, `examples/ferroping.toml`, `examples/cron-wrapper.sh`
- Modify: `.github/workflows/ci.yml` (add `cargo build --no-default-features`, docker build check)

**Decisions:**
- `Dockerfile` (build from source): stage 1 `rust:1-alpine` + `musl-dev`, `SQLX_OFFLINE=true cargo build --release`; stage 2 `scratch` with the binary, `USER 65532:65532`, `ENV FERROPING_LISTEN=0.0.0.0:8000 FERROPING_DATA_DIR=/data`, `VOLUME /data`, `EXPOSE 8000`, `ENTRYPOINT ["/ferroping"]`. No CA bundle needed (reqwest uses webpki roots — verify feature `rustls-tls-webpki-roots`).
- `release.yml` on tag `v*`: matrix builds `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` (cargo-zigbuild), `x86_64-apple-darwin`, `aarch64-apple-darwin`; tarballs + `sha256` uploaded to the GitHub Release; then `Dockerfile.release` (copies prebuilt binary per `TARGETARCH`) built with buildx for `linux/amd64,linux/arm64` and pushed to `ghcr.io/keibuii/ferroping:{version}` and `:latest`.
- Caddy/nginx examples disable access logs for `/ping/*`; systemd unit uses `AmbientCapabilities=CAP_NET_BIND_SERVICE`, `DynamicUser=yes`, `StateDirectory=ferroping`.
- `cron-wrapper.sh`: runs a command, sends `/start`, then `/{exit_code}` with the last 10 KB of output as POST body.
- [x] **Step 1:** Write files. **Step 2:** Verify: `docker build -t ferroping:dev .` succeeds; `docker run --rm -p 8000:8000 ferroping:dev` → `curl localhost:8000/healthz` → `ok`; `docker image ls ferroping:dev` size < 30 MB; `docker stats` idle RSS noted. **Step 3:** `actionlint` on workflows (if available). **Step 4:** Commit `build: docker images, release workflow, deployment examples`.

---

### Task 14: Benchmark

**Files:**
- Create: `bench/loadgen/Cargo.toml`, `bench/loadgen/src/main.rs`, `bench/run.sh`, `bench/RESULTS.md`
- Modify: root `Cargo.toml` (`[workspace] members = [".", "bench/loadgen"]` or exclude + separate build — keep loadgen out of the release binary)

**Decisions:**
- `ferroping-loadgen --base URL --ids FILE --concurrency 64 --duration 30s [--insecure]` — hyper/reqwest client with keep-alive, round-robin over UUIDs, prints requests/s, p50/p99 latency, error counts.
- `bench/run.sh` scenarios, ferroping in Docker with `--cpus=1 --memory=4g`: (1) plain HTTP, (2) TLS from self-signed files, (3) behind Caddy with both containers pinned to the same single CPU (`cpuset: "0"`). Each: create 100 000 checks via API, run loadgen 30 s, record RSS idle and under load from `docker stats`.
- `bench/RESULTS.md`: machine description, Docker limits, table of results, honest note that this is a CPU-limited container, not a real 1 vCPU VPS.
- [x] **Step 1:** Write loadgen and script. **Step 2:** Run `bench/run.sh`; fill `RESULTS.md` with the real numbers. **Step 3:** If plain-HTTP throughput < 20k req/s or idle RSS > 30 MB, profile (`cargo flamegraph` or `perf`), fix the top hotspot, re-run, and record both before/after. **Step 4:** Commit `bench: load generator and results`.

---

### Task 15: Documentation and OSS hygiene

**Files:**
- Create: `README.md`, `README.vi.md`, `LICENSE-MIT`, `LICENSE-APACHE`, `CONTRIBUTING.md`, `CHANGELOG.md` (`## [0.1.0] - unreleased`), `SECURITY.md`, `.github/ISSUE_TEMPLATE/bug_report.yml`, `.github/ISSUE_TEMPLATE/feature_request.yml`, `.github/pull_request_template.md`, `docs/architecture.md`

**Decisions:**
- README sections: one-line pitch ("Lightweight, high-throughput heartbeat monitor written in Rust 🦀"), features, quick start (`docker run` and binary), ping API (Healthchecks-compatible table + migrating from Healthchecks), configuration table (every `FERROPING_*` var with default), deployment (standalone HTTP / TLS / ACME, behind Caddy/nginx with access-log warning), REST API summary, notifications setup, durability trade-offs (≤150 ms ping logs on crash; `fail` ping window), benchmark table (from `bench/RESULTS.md`), roadmap (spec non-goals), license.
- `README.vi.md`: full Vietnamese translation, linked from the top of README.
- `docs/architecture.md`: the data-flow diagram and a "Rust concepts by module" reading guide for the owner (which file shows ownership, `Arc`, channels, traits, async, error handling — in suggested reading order).
- CONTRIBUTING: dev setup (`sqlx-cli`, `.env`, `cargo sqlx prepare`), checks to run, commit style.
- [x] **Step 1:** Write docs. **Step 2:** Verify every config var in README matches `Config` fields (grep). **Step 3:** Full gate: `cargo fmt --check && cargo clippy --all-targets --all-features -- -D warnings && SQLX_OFFLINE=true cargo test --all-features && cargo build --release`. **Step 4:** Commit `docs: README (en/vi), architecture guide, community files`.
- [x] **Step 5:** Ask the owner to confirm, then `git push -u origin main`; verify CI is green on GitHub (`gh run watch`).
