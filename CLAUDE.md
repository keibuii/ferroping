# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

ferroping is a Healthchecks-compatible heartbeat monitor: one Rust binary (axum + tokio)
with an embedded SQLite database. Its design goal is high ping throughput on 1 CPU.
The spec is `docs/superpowers/specs/2026-12-02-ferroping-v0.1-design.md`. Its data flow
is in `docs/architecture.md`.

## Commands

```sh
cargo run                                   # needs DATABASE_URL (from .env) or SQLX_OFFLINE=true
cargo test --all-features                   # whole suite
cargo test --lib writer                     # unit tests whose path contains "writer"
cargo test --test ping_api                  # one integration test file (tests/ping_api.rs)
cargo test --lib writer::tests::name -- --exact
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo clippy --no-default-features --all-targets -- -D warnings   # build without TLS; CI checks both
```

Through the `rtk` hook, `cargo test` output is compressed. Use `rtk proxy cargo test …`
when you need the full output (panics, assertion messages).

### SQL / sqlx workflow

- **Compile-time checks.** `sqlx::query!` is checked against `dev.db` (`.env` has
  `DATABASE_URL=sqlite://dev.db`). Without it, the build uses `.sqlx/`.
- **After changing any `query!` SQL:** run `cargo sqlx prepare -- --all-targets` and
  commit `.sqlx/`. CI and Docker build with `SQLX_OFFLINE=true`.
- **Schema changes.** `migrations/0001_init.sql` is **frozen** from v0.1.0 on: never
  edit it. Add `migrations/0002_<name>.sql` (then 0003, ...) instead.
  `db::tests::migration_0001_is_frozen` checks the file's SHA-256. Before the v0.1.0
  tag only, an edit to 0001 is allowed together with the new hash in that test.
  To test a migration locally, recreate the dev DB before preparing:
  `rm -f dev.db dev.db-wal dev.db-shm && sqlx database create && sqlx migrate run`
  (in zsh, use explicit file names: a glob that matches nothing aborts the command).
- **Dynamic SQL** (`sqlx::query(String)`) must be wrapped in `sqlx::AssertSqlSafe(...)`.

### Benchmarks

`bench/run.sh [plain|tls|caddy]` runs in Docker with ferroping pinned to one CPU.
Variables: `RATE=20000`, `CHECKS=10000`, `DURATION`, … The headline number is
**saved/s**, read from `/metrics`, not 2xx/s. The script fails if
`ferroping_writer_errors_total` is not 0. Every performance experiment, including the
reverted ones, is recorded in `bench/RESULTS.md`. Add to it when you change the hot
path, the writer or the schema.

### CI and releases

- **CI** (`.github/workflows/ci.yml`) runs only for `main`: pushes to it and pull requests
  into it. Its `changes` job runs `.github/scripts/ci-changes.sh`, which picks the jobs
  from the changed files: no Rust checks for docs, `bench/` or `deploy/` alone; the
  Docker image only for a Dockerfile, `.dockerignore` or dependency change (not for a
  version bump); the deploy kit checks only for `deploy/`. A change to `ci.yml` or the
  script runs everything, and so does a release. If a test starts reading a file from
  a skipped folder, add that folder to the script's code rule.
- **Release** (`release.yml`) runs on a `vX.Y.Z` tag:
  - it first runs CI (`workflow_call`) and checks that the tag matches the
    `Cargo.toml` version and that `CHANGELOG.md` has a section for it;
  - then it builds the binaries, the GitHub Release and the ghcr.io image (built from
    those binaries with `Dockerfile.release`).
  - Only Linux binaries (static musl, x86_64 and arm64) are built; there are no macOS builds.
  - The Release's notes are that version's `CHANGELOG.md` section
    (`.github/scripts/release-notes.sh`; a pre-release falls back to `[Unreleased]`).
    So before tagging `vX.Y.Z`, rename `[Unreleased]` to `[X.Y.Z] - <date>`.
- **Dependabot** sends weekly update PRs.

## Architecture (the parts that span files)

**Layout of `src/`.**
- `domain/`: types, schedule math, status transitions and the `Registry`. No DB, no HTTP.
- `tasks/`: the background tasks `writer`, `scheduler` and `retention`.
- `http/`: the listeners (`server.rs`), every route, and the `ferroping healthcheck`
  client (`ops_client.rs`).
- `service/`: the operations shared by the REST API and the dashboard.
- `db/`, `notify/`: SQLite access, and alerts with their dispatcher.
- `common/`: `config`, `clock` and `metrics`, which every layer uses.
- At the root only `main.rs`, `lib.rs` and `app.rs` (the wiring; start reading there).

Put a new module in the folder of its layer; keep the root to those three files.

**Hot path.** `http/ping.rs` handles a ping:
1. looks the ping key up in the in-memory `Registry` (`domain/state.rs`: a `DashMap` holding
   every check, plus a `ping_key → id` index; an unknown key gets a 404 without
   touching the DB). Everything after this step uses the check's public `id`;
2. reserves a slot in the writer's bounded channel with `try_reserve` and charges the
   body's bytes against `writer_queue_bytes`, or answers `503 Retry-After: 1` when
   either is full;
3. applies the ping in memory (status, deadline, duration); the ping's time is read
   under the check's lock (`Registry::apply_ping_then`), so `last_ping_at` never
   goes backwards;
4. sends a `WriteEvent`.

Status is authoritative in memory. The DB is the durable copy, reloaded at startup
(`app::build_with`).

**Single writer.** `tasks/writer/` is the only code that writes pings, flips and runtime
state.
- It runs on its own thread: under a multi-thread runtime, `spawn_blocking` starts a
  `current_thread` runtime; under a `current_thread` runtime (tests) it runs inline.
- It keeps one dedicated pool connection for its whole life (the pool has
  `SHARED_CONNECTIONS + 1`), and replaces it after repeated failures or a connection
  error.
- It batches up to `writer_batch_max` events or `writer_flush_ms`.
- A flip forces a commit of the current batch (no waiting for the flush timer). It may
  wait for a merge that is already running (about 0.5 s at full load). A batch with a
  flip commits with `synchronous = FULL`; ping-only batches use `NORMAL`.
- Invariant: a flip row and its `outbox` rows are inserted in the **same transaction**,
  so a committed flip always has its alerts queued.
- A failed batch is kept and retried with backoff, not dropped. Meanwhile
  `metrics.writer_failing` makes `/readyz` (and its alias `/healthz`) return 503, and
  a recovery starts an impairment hold (see the scheduler below). The one exception
  is shutdown: after `SHUTDOWN_RETRY_BUDGET` (8 s) of failures the remaining events
  are dropped and logged.
- Shutdown: setting the `drain` flag stops the loop, then the writer closes the
  channel and calls `recv` until it returns `None`, so a handler that had already
  reserved a slot still gets its event written.
- Events for checks deleted while queued are skipped row by row (`WHERE EXISTS` or a
  NULL `seq`), never failing the batch.

**Ping storage is split.**
- The writer appends to `pings_new`.
- Every 10 batches (and on shutdown) `merge_staged` moves the rows into `pings_main`
  and trims history in the same transaction: each check keeps its newest
  `pings_kept_per_check` pings (1..=10000). It works in groups of `MERGE_GROUP_CHECKS`
  (1000) checks, deleting a group's old rows, then inserting its staged rows in
  `(check_seq, n)` order. Retention does not touch pings or run the merge.
- Each ping has a per-check number `n` (the check's `n_pings` after the ping);
  `pings_main` has `UNIQUE (check_seq, n)`. A staged row that hits an existing
  `(check_seq, n)` replaces it and is counted (`ping_number_conflicts_total`).
- `pings` is a **VIEW** (UNION ALL of both), with an `INSTEAD OF INSERT` trigger that
  routes inserts to `pings_new`. Read through `pings`; write only `pings_new`.
- Ping ids come from `pings_new`'s AUTOINCREMENT and are copied on merge. `kind`, `method`
  and `received_at` (Unix ms) are integers; new `remote_addr` values are 4/16 raw bytes
  (migrated rows keep text; read by `typeof`).
- Pings reference checks by the integer `checks.seq` (AUTOINCREMENT, never reused),
  not the UUID text.
- `page_size` is 16 KiB and must be set before WAL is enabled.
- Why it is built this way: random index-page writes were the throughput limit at
  100k checks (see `bench/RESULTS.md`).

**Other background tasks**, all spawned in `app.rs`:
- **`tasks/scheduler.rs`**: a min-heap of deadlines with lazy invalidation (an entry whose
  time no longer matches the check's current deadline is skipped), fed through an
  unbounded mailbox channel. It emits `down` flips through the same writer channel.
  After an impairment (a failing writer, a 503 burst, a restart, a wall-clock jump it
  detects itself) it holds due checks for up to one grace period before flipping them.
- **`notify/dispatcher.rs`**: delivers due `outbox` rows, per channel (a slow or
  rate-limiting channel is paused without holding up the others). Failures back off
  exponentially, 10 s up to 1 h; a row is marked `failed` after `MAX_ATTEMPTS` (30,
  about 25 h). A 429 waits for `Retry-After` and spends no attempt. For one (check,
  channel) only the oldest pending row is sent. The writer wakes it through a `Notify`
  after commits that created outbox rows. Targets are checked against SSRF rules in
  `notify/target.rs`.
- **`tasks/retention.rs`**: every `retention_interval_secs`, trims flips only for checks
  with a new flip since the last pass (their in-memory `flip_mark`, stamped in
  `transition()`, moved; pings alone do not count). Each 200 checks are trimmed by ONE
  autocommit statement (`json_each` over their ids), with a 150 ms pause between
  statements. Never run its writes back to back or in a multi-statement transaction:
  SQLite's busy handler polls (up to 100 ms apart) and is not woken when the lock is
  freed, so a writer waiting behind back-to-back transactions sleeps through every
  gap and times out ("database is locked"); the pause outlasts the longest poll. It
  also deletes `sent` and `failed` outbox rows older than 7 days, even when the flip
  trim failed, and old login-limiter rows. It does not trim pings (the merge does).

**Shared logic.** `service/checks.rs` and `service/channels.rs` hold the operations
used by both the REST API (`http/api/v1/`, which keeps only JSON shapes, handlers and
`From` conversions into the service inputs) and the dashboard (`http/dashboard/`,
askama templates in `templates/`, HTMX, static files embedded from `static/`). They
take `&AppState`, hold `config_lock`, update both the DB and the `Registry`/scheduler,
and return `service::ServiceError`. `http/error.rs` maps it to `ApiError` (JSON) or
`DashboardError` (HTML page, `templates/error.html`; 500s show a generic message).
The service layer knows nothing about HTTP.

**Settings.** The `settings` table (`db/settings.rs`) holds small server-wide values.
The dashboard's session epoch lives there: logout bumps it, which revokes every
session, and it survives restarts.

**Operational endpoints.** `/livez` says the process is up. `/readyz` (alias `/healthz`)
says the writer runs and saves and the database answers; unreadable check rows
(`checks_unreadable`) are deliberately not part of it.

**Listeners.** `http/server.rs` has `ListenMode` {Tcp, Unix, TlsFiles, Acme}. Every mode,
and the HTTP → HTTPS redirect listener, runs on one hand-written accept loop
(`serve_listener`, hyper-util: header timeout, connection cap, bounded drain); TLS adds
a tokio-rustls handshake, gated by the default `tls` Cargo feature. Config comes from `common/config.rs` (figment): defaults ← TOML ← `FERROPING_*` env.
When you add a config field, also add it to both READMEs' config tables (`README.md`
and `README.vi.md`).

**SQLite pragmas.** They are set in `db::connect_tuned`. `temp_store = MEMORY` is
required: the `scratch` Docker image has no `/tmp`, and without it SQLite fails with
`SQLITE_IOERR_GETTEMPPATH`.

## Testing patterns

- **Unit tests** live in `#[cfg(test)] mod tests` beside the code, or in
  `src/db/tests.rs`, `src/notify/tests.rs` and `src/tasks/writer/tests.rs`.
  `db::tests::test_pool()` gives a migrated pool on a temp file.
- **Integration tests** (`tests/*.rs`) use `tests/common/mod.rs`:
  - `TestApp::spawn(|cfg| …)` starts the full app in-process;
  - `WriterMode::Paused` keeps the queue undrained, to test 503s and backpressure;
  - `eventually(timeout, || …)` polls for asynchronous effects;
  - `app.count(sql)` runs a quick SQL count.
- **Query plans.** For hot queries, tests assert on `EXPLAIN QUERY PLAN` output. Read
  column 4 (`detail`) with `query_as::<_, (i64, i64, i64, String)>`.
- **Time.** The scheduler's tests use `TokioClock` with paused Tokio time.

## Conventions

- **Comments for Rust learners.** The code is written for a reader learning Rust.
  Every module starts with a `//!` doc that says what it does and lists the
  "Rust concepts shown here". Keep that style in new modules. Comments explain *why*.
- **Ping keys are secrets.** A check has a public `id` (API, dashboard URLs,
  alerts; fine to log) and a secret `ping_key` (only in `/ping/{key}`). Log ping
  keys only through `model::mask_id`.
- **Every public contract has a version.** REST routes live in `http/api/v1/`, are
  written without the prefix and mounted once with `Router::nest(v1::PREFIX, …)`.
  A breaking change goes into a new `v2` module beside v1, never into v1. Outbound
  webhook JSON carries `"version"` (`notify::WEBHOOK_VERSION`). `/ping/…` stays
  unversioned for Healthchecks compatibility. See "API versioning" in the README.
- **Commits** follow Conventional Commits (`feat:`, `fix:`, `perf:`, `docs:`, `bench:`, …).
- **Pull requests are squash-merged** (`gh pr merge --squash`); the repository allows
  no other method. The PR title becomes the commit title on `main`, with ` (#N)`
  appended, so write the title as a Conventional Commit. The PR's commit messages
  become the body (their `Co-Authored-By` lines are kept). Put changes that should
  stay separate commits on `main` into separate PRs.
