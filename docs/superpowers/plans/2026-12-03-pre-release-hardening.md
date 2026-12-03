# Pre-release Hardening (v0.1.0) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

> **Status (2026-12-03): done.** Every task landed on `main` through PR #2 and was
> released as `v0.1.0-rc.2`. Two outcomes differ from the plan, both accepted by the
> owner and listed under "Known limitations" in `CHANGELOG.md`:
> - Task 34 Step 1: saved/s is about 84% of the pre-hardening build, below the 95%
>   acceptance bar. The cost is in the new accept loop; optimising it is v0.2 work.
> - Task 34 Step 3: the `checks` rewrite cost in the WAL is modelled, not measured
>   (see "WAL per batch" in `bench/RESULTS.md`).

**Goal:** Fix every open finding of the 2026-12-02 four-agent review (security, architecture, code, operations) so v0.1.0 can be tagged with a frozen schema and stable v1 contracts.

**Architecture:** Contract and schema changes come first (public check id separate from the secret ping key), because they must land before `migrations/0001_init.sql` is frozen. Then silent-failure fixes, the dispatcher, security, smaller correctness fixes, operations, the refactors the owner asked for, and finally the release gate (freeze, docs, benchmark). Each task is one reviewable commit (or a few) with its own tests.

**Tech Stack:** Rust 1.94+, axum 0.8, hyper/hyper-util 1.x, tokio, sqlx 0.9 (SQLite), reqwest 0.13, askama + HTMX, GitHub Actions.

**Spec:** No separate spec document. The requirements are the review findings, listed in the *Findings map* below, plus four decisions the owner made on 2026-12-03:

1. **Ping key:** each check gets a server-generated public `id` (used by the API, the dashboard, flips and notifications) and a separate secret `ping_key` (used only in `/ping/…`). Like Healthchecks.
2. **SSRF:** `allow_private_targets` defaults to **false**. The cloud metadata ranges are always blocked. Every hop is checked: a DNS resolver filters resolved IPs, and a redirect policy checks each hop (at most 3 redirects). Upstream response bodies are never echoed to the user.
3. **Refactors before release:** service layer, dashboard split, visibility cleanup, `//!` docs.
4. **Brute force:** a built-in per-IP failure limiter for `/login` and the API key.

Branch: continue on `fix/review-findings` (11 commits already there: scheduler reschedule, empty secrets, task supervision, data_dir lock, MSRV 1.94, listener hardening, config lock, dispatcher clock, `/api/v1` nest, webhook `version`).

## Global Constraints

- Follow `CLAUDE.md` exactly. In particular:
  - Every module starts with `//!` that says what it does and lists "Rust concepts shown here". Comments explain *why*.
  - Secret ping keys are logged only through `model::mask_id`. After Task 1 the public `id` is not a secret.
  - Commits follow Conventional Commits. End each message with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Never add a `Claude-Session:` trailer.
  - After changing any `query!` SQL, run `cargo sqlx prepare -- --all-targets` and commit `.sqlx/`.
  - Until Task 32, schema changes go directly into `migrations/0001_init.sql`. Recreate the dev DB with `rm -f dev.db dev.db-wal dev.db-shm && sqlx database create && sqlx migrate run`.
  - Dynamic SQL is wrapped in `sqlx::AssertSqlSafe(...)`.
  - Every new config field is added to the config tables of **both** `README.md` and `README.vi.md`, and to `examples/ferroping.toml`.
  - Hot-path, writer or schema changes are benchmarked and recorded in `bench/RESULTS.md` (Task 34 does the final run; a task that changes the hot path notes it there).
- The gate after every task:
  - `cargo fmt --all --check`
  - `cargo clippy --all-targets --all-features -- -D warnings`
  - `cargo clippy --no-default-features --all-targets -- -D warnings`
  - `cargo test --all-features`
- `rust-version = "1.94"`. No API newer than 1.94: clippy's `incompatible_msrv` enforces it.
- New dependencies: only `form_urlencoded` (Task 19) and `sha2` (Task 12, if not already in the tree). Anything else must be justified in the commit message.
- REST stays under `/api/v1`, and webhook JSON stays `"version": 1`. v1 is unreleased, so v1 shapes may still change in this plan. After Task 32 they are frozen.
- The user-facing language of the docs is English (`README.md`) plus Vietnamese (`README.vi.md`). Code and comments are English.

## Review Focus

These are the inputs or conditions most likely to hurt a user that no other task's tests cover. Each one has a test in the owning task, marked **RF-n** there.

1. **RF-1 (Task 1):** Migrating from Healthchecks: `POST /api/v1/checks` with an existing `ping_key` keeps the old ping URL working; the same `ping_key` used twice gives `409`, not `500`.
2. **RF-2 (Task 7):** A check that was already **Down** before a restart stays Down after it, without a duplicate alert. The startup hold only postpones *new* DOWN flips.
3. **RF-3 (Task 10):** A webhook hostname whose DNS gives both a public and a blocked IP never connects to the blocked one.
4. **RF-4 (Task 12):** Repeated login failures from one IP never block pings (`/ping/…`) or another IP's login.
5. **RF-5 (Task 8):** `Retry-After` given as an HTTP date (not as seconds) is understood; a missing or garbage value falls back to the normal backoff.

## Findings map

Each finding comes from the review on 2026-12-02 and is handled by the task shown.

| Finding | Task |
|---|---|
| Ping UUID leaked in notifications and dashboard URLs (sec M4); delete and recreate with the same id while events are queued (arch L2) | 1 |
| Missing indexes `check_channels(channel_id)`, `outbox(channel_id)`, `outbox(state, updated_at)`; `CHECK` on `channels.kind` (arch Info) | 2 |
| One bad outbox row stops every alert (code L5) | 3 |
| Cron error swallowed, so a check never goes DOWN; cron re-parsed on every call (code L1, arch M4) | 4 |
| One undecodable check row blocks startup; `parse_cron` uses `Utc::now()` when loading (arch L7) | 5 |
| Merge failure silently disables retention (arch L3) | 6 |
| False DOWN storm after restart, writer outage or clock jump (arch M1, L8) | 7 |
| Dispatcher has no 429 handling or per-channel limit, Down and Up can arrive out of order (arch M2) | 8 |
| Alerts given up after about 6.7 minutes (ops runbook) | 9 |
| SSRF, redirects, echoed upstream body, unbounded body read (sec L3, L4) | 10 |
| Writer queue limited by event count, not bytes (sec L5, arch M3) | 11 |
| No brute-force limit; `ct_eq` leaks key length; failed login logged without IP (sec M2, I3) | 12 |
| Session not revocable; CSRF relies on `SameSite=Lax` only (sec L1, L2) | 13 |
| No security headers; `/metrics` open; no warning when the cookie lacks `Secure` (sec I1, I2, I5) | 14 |
| DB and ACME files readable by other local users (sec L6) | 15 |
| `clock.now()` taken before the check lock (arch L6) | 16 |
| `grace = 0` and `period < 60` differ from Healthchecks (code L2) | 17 |
| `?rid=a&rid=b` gives 400 (code L3) | 18 |
| `Utc::now()` bypasses `Clock` (code L6) | 19 |
| O(n) clones every 5 s on the dashboard and in retention; no pagination (arch M4) | 20 |
| Missing tests: retention keeps flips with pending outbox, DST fall-back, multi-channel form (code §5) | 21 |
| `/healthz` mixes liveness and readiness; no `HEALTHCHECK`; logs `pretty` in containers (ops) | 22 |
| Missing metrics; `outbox_pending = -1`; `batch_seconds` has no `_count` (ops) | 23 |
| Pool not closed on shutdown; no `journal_size_limit`; writer shares pool connections (ops, arch L5) | 24 |
| Silent misconfigurations; no version logged at startup (ops) | 25 |
| Example and deploy files: compose, proxies, systemd, Dockerfiles, dependabot (ops) | 26 |
| Release workflow supply chain and ordering (sec L7, ops) | 27 |
| Service logic lives in the HTTP layer; dashboard shows JSON errors (code §3) | 28 |
| `dashboard/mod.rs` is 765 lines (code §3) | 29 |
| Test-only `pub` APIs; `merge_staged` in the writer; dead code; `lib.rs` layout (code §3) | 30 |
| 13 modules missing "Rust concepts"; 12 doc/code mismatches (code §4, arch §3) | 31 |
| Shutdown message misleading in TLS mode (arch L4) | 24 |
| Freeze migration `0001` (ops High) | 32 |
| Backup/restore, runbook, capacity, upgrade policy (ops High/Medium) | 33 |
| Benchmark without retention; `checks` rewrite cost unmeasured (arch M5, M6) | 34 |

---

## Phase A: Contracts and schema (before the freeze)

### Task 1: Separate public check id from the secret ping key

**Files:**
- Modify: `migrations/0001_init.sql` (`checks`: add `ping_key TEXT NOT NULL UNIQUE`)
- Modify: `src/model.rs` (`Check`, new `PingKey` alias, `mask_id`)
- Modify: `src/db/checks.rs` (insert, select, `Row`)
- Modify: `src/state.rs` (`Registry` ping index)
- Modify: `src/http/ping.rs` (look up by ping key)
- Modify: `src/http/api/v1/checks.rs` (`CreateCheck`, `CheckView`, `create_check`)
- Modify: `src/http/dashboard/mod.rs`, `templates/check_detail.html`, `templates/check_form.html`
- Modify: `src/notify/dispatcher.rs` (link uses the public id; unchanged code path, verify)
- Modify: `README.md`, `README.vi.md` (migration-from-Healthchecks section; REST fields)
- Test: `tests/rest_api.rs`, `tests/ping_api.rs`, `tests/notify.rs`, `src/state.rs` tests

**Interfaces:**
- Produces:
  - `pub type PingKey = Uuid;` in `model.rs`
  - `Check { …, pub ping_key: PingKey, … }`
  - `Check::new(id: CheckId, ping_key: PingKey, name, schedule, grace, now) -> Check`
  - `Registry::id_for_ping_key(&self, key: &PingKey) -> Option<CheckId>`. `Registry::insert` and `remove` keep the index in step.
  - `CreateCheck { ping_key: Option<Uuid>, … }`; the field `id` is removed (unknown fields are denied, so sending `id` gives 400).
  - `CheckView { id, ping_key, ping_url, … }`. `ping_url` is `{base}/ping/{ping_key}`.
- Rule: `id` is always `Uuid::new_v4()` generated by the server and never reused. `ping_key` defaults to `Uuid::new_v4()`.

- [x] **Step 1: Write failing tests** in `tests/rest_api.rs`:
  - `create_returns_distinct_public_id_and_ping_key`: create a check; assert `v["id"] != v["ping_key"]`; assert `v["ping_url"]` ends with `/ping/{ping_key}`; assert `GET /ping/{id}` → 404 and `GET /ping/{ping_key}` → 200.
  - **RF-1** `create_with_existing_ping_key_keeps_it_and_duplicate_is_409`. This replaces `create_with_existing_uuid_keeps_it_and_duplicate_is_409`: POST with `"ping_key": K` → 201 and the ping URL uses K; a second POST with the same K → 409 with `code == "conflict"`; two concurrent POSTs with the same K → one 201 and one 409, never 500.
  - `create_rejects_client_supplied_id`: POST with `"id": …` → 400.
- [x] **Step 2: Write a failing test** in `tests/notify.rs`: `notification_never_contains_the_ping_key`. Make a check go down with a webhook channel (wiremock), then assert the request body contains neither the ping key nor `/ping/`, and that `body["check_id"] == public id` and `body["url"]` ends with `/checks/{public id}`.
- [x] **Step 3: Run the tests.** Run: `cargo test --test rest_api --test notify`. Expected: the new tests FAIL.
- [x] **Step 4: Implement.**
  - Schema column; `PingKey`; `Check.ping_key`.
  - `Registry` gets `ping_index: DashMap<PingKey, CheckId>`, maintained in `insert`/`remove`.
  - `ping.rs`: parse the path segment as `PingKey`, `registry.id_for_ping_key`, and keep the rest keyed by `CheckId`. Log with `mask_id(&ping_key)` only.
  - `create_check`: check the `ping_key` is unique against the registry index under `config_lock`, and map a SQLite UNIQUE violation to `ApiError::Conflict` as a backstop.
  - The dashboard shows `ping_url`; its routes `/checks/{id}` use the public id.
  - Update `CLAUDE.md` ("Ping UUIDs are secrets" becomes "Ping keys are secrets").
- [x] **Step 5: Fix the remaining tests.** `TestApp::create_check` returns the public id; add `TestApp::ping_key(id) -> Uuid`. Integration tests that ping must use the ping key.
- [x] **Step 6: Regenerate.** Recreate `dev.db` and run `cargo sqlx prepare -- --all-targets`.
- [x] **Step 7: Run the gate.** Expected: all green.
- [x] **Step 8: Commit.** `feat!: give each check a public id separate from its secret ping key`

### Task 2: Schema indexes and an open channel kind

**Files:**
- Modify: `migrations/0001_init.sql`
- Test: `src/db/tests.rs`

**Interfaces:**
- Produces: indexes `check_channels_channel ON check_channels(channel_id)`, `outbox_channel ON outbox(channel_id)` and `outbox_done ON outbox(state, updated_at)`. `channels.kind` loses its `CHECK`; `ChannelKind::from_str` stays the only validation.

- [x] **Step 1: Write failing query-plan tests** using the `EXPLAIN QUERY PLAN` pattern of `db/tests.rs:395`:
  - `deleting_a_channel_uses_indexes`: the plan for `SELECT 1 FROM check_channels WHERE channel_id = ?` and for `SELECT 1 FROM outbox WHERE channel_id = ?` contains `USING COVERING INDEX` or `USING INDEX`, never `SCAN`.
  - `outbox_cleanup_uses_index`: the plan of the retention `DELETE FROM outbox WHERE state IN ('sent','failed') AND updated_at < ?` uses `outbox_done`.
- [x] **Step 2: Run them to see them fail.** Run: `cargo test --lib db::tests`.
- [x] **Step 3: Add the indexes and drop the `CHECK`.** Add a schema comment explaining that the kind is validated in code so new kinds need no table rebuild.
- [x] **Step 4: Recreate `dev.db`, run `cargo sqlx prepare -- --all-targets`, and run the gate.**
- [x] **Step 5: Commit.** `perf: index channel lookups and outbox cleanup`

---

## Phase B: Silent failures

### Task 3: One bad outbox row must not stop every alert

**Files:**
- Modify: `src/db/outbox.rs`, `src/notify/dispatcher.rs`
- Test: `src/notify/tests.rs`

**Interfaces:**
- Produces: `outbox::due(pool, now, limit) -> DbResult<Vec<Result<OutboxItem, BadRow>>>` with `pub struct BadRow { pub id: i64, pub error: DbError }`. The dispatcher calls `outbox::mark_failed(pool, id, attempts = MAX_ATTEMPTS, &format!("unreadable row: {error}"), now)` for each `BadRow`, logs it at `error`, and adds 1 to `notifications_failed_total`.

- [x] **Step 1: Write a failing test** `bad_row_is_failed_and_others_are_sent`: two outbox rows; corrupt one (for example `UPDATE channels SET config = 'not json'` on its channel, or set a flip `to_status` to `'bogus'`); `run_once` → returns `Ok(2)`, the good row is `sent`, the bad row is `failed` with `last_error` starting with `unreadable row`.
- [x] **Step 2: Run it.** Expected: FAIL (today `run_once` returns `Err` and sends nothing).
- [x] **Step 3: Implement.** Map each row separately instead of using `collect::<Result<Vec,_>>`.
- [x] **Step 4: Run the gate, run `sqlx prepare` if a query changed, and commit.** `fix: a corrupt outbox row no longer blocks every notification`

### Task 4: Cron schedules: parse once, never fail silently

**Files:**
- Modify: `src/model.rs` (`Schedule::Cron`), `src/schedule.rs`, `src/db/checks.rs`, `src/http/api/v1/checks.rs`, `src/metrics.rs`, `src/http/ops.rs`
- Test: `src/schedule.rs` tests

**Interfaces:**
- Produces:
  - `Schedule::Cron { expr: String, tz: chrono_tz::Tz, cron: std::sync::Arc<croner::Cron> }`. `Schedule` implements `PartialEq` by hand, comparing `expr` and `tz` only.
  - `schedule::compile_cron(expr: &str, tz: &str) -> Result<Schedule, ScheduleError>`: syntax and timezone only, used when loading from the DB.
  - `schedule::parse_cron(expr, tz, now: DateTime<Utc>) -> Result<Schedule, ScheduleError>`: also rejects "never runs" (search from `now`); used by the API and dashboard.
  - `next_expected` uses the stored `cron`, with no re-parse.
  - `deadline(check)`: if `next_expected` fails, log `error!` with `check = %check.id`, add 1 to `metrics::schedule_errors_total` (a process-wide `static AtomicU64` in `metrics.rs`, because `deadline` has no `Metrics` handle), and **fall back to `last_ping_at + grace`** so the check goes DOWN instead of being silently unmonitored.
  - New metric line `ferroping_schedule_errors_total`.

- [x] **Step 1: Write failing tests:**
  - `cron_failure_falls_back_to_going_down`: build an Up check whose `Schedule::Cron` was compiled from an expression that `find_next_occurrence` rejects at runtime (for example `0 0 30 2 *` via `compile_cron`); assert `deadline(&c) == Some(last_ping + grace)` and that `schedule_errors_total` increased by 1.
  - `cron_is_parsed_once`: the existing cron tests still pass and `next_expected` makes no parser call (construct with `compile_cron`, then call `next_expected` 1000 times; this is a smoke test, timing is not asserted).
- [x] **Step 2: Run them.** Expected: FAIL.
- [x] **Step 3: Implement.** Update every `Schedule::Cron { expr, tz }` match: there are three sites (`checks.rs`, `db/checks.rs`, `dashboard`), and `cargo build` lists them.
- [x] **Step 4: Run the gate and commit.** `fix: a cron schedule that cannot be evaluated now takes its check down`

### Task 5: Load every loadable check at startup

**Files:**
- Modify: `src/db/checks.rs` (`load_all`), `src/app.rs`, `src/metrics.rs`, `src/http/ops.rs`
- Test: `src/db/tests.rs`, `src/app.rs` tests

**Interfaces:**
- Produces:
  - `db::checks::load_all(pool) -> DbResult<LoadedChecks>` with `pub struct LoadedChecks { pub checks: Vec<Check>, pub unreadable: Vec<(String /*id*/, DbError)> }`. Loading uses `compile_cron` (Task 4), never `parse_cron`.
  - `app::build_with` logs each unreadable row at `error`, and sets gauge `Metrics::checks_unreadable: AtomicU64`, exported as `ferroping_checks_unreadable`.
  - `/readyz` (Task 22) answers 503 `"some checks could not be loaded"` while it is > 0.

- [x] **Step 1: Write failing tests:**
  - `load_all_skips_unreadable_rows`: insert two checks, set one's `schedule_kind = 'bogus'` by SQL; `load_all` returns 1 check and 1 unreadable entry.
  - `app_starts_with_an_unreadable_check`: `build` succeeds and `metrics.checks_unreadable == 1`.
- [x] **Step 2: Run them.** Expected: FAIL.
- [x] **Step 3: Implement, run the gate, and commit.** `fix: one unreadable check no longer prevents startup`

### Task 6: Make merge failures visible, and keep retention running

**Files:**
- Modify: `src/writer.rs` (`merge_or_warn`), `src/retention.rs`, `src/metrics.rs`, `src/http/ops.rs`
- Test: `src/retention.rs` tests, `src/writer.rs` tests

**Interfaces:**
- Produces:
  - `Metrics::merge_errors_total: AtomicU64` and gauge `Metrics::merge_failing: AtomicBool`.
  - `retention::run_once`: if `merge_staged` fails, add 1 to `merge_errors_total`, log `warn`, and **continue** trimming `pings_main` (the newest staged pings are simply not counted this pass).
  - New lines `ferroping_merge_errors_total` and `ferroping_pings_staged` (the row count of `pings_new`, read at scrape time with a 1 s timeout).

- [x] **Step 1: Write a failing test** `retention_trims_even_if_merge_fails`: make merge fail (for example create `TRIGGER` on `pings_main` `BEFORE INSERT … SELECT RAISE(ABORT,'x')` in the test DB); `run_once` returns `Ok`, trims old `pings_main` rows, and `merge_errors_total == 1`.
- [x] **Step 2: Run it.** Expected: FAIL (today it returns `Err`).
- [x] **Step 3: Implement, run the gate, and commit.** `fix: a failing merge is counted and no longer stops retention`

### Task 7: No false DOWN storm after ferroping itself was impaired

**Files:**
- Modify: `src/metrics.rs`, `src/state.rs` (`on_deadline`, `Registry::expire_then`), `src/scheduler.rs`, `src/writer.rs`, `src/http/ping.rs`, `src/app.rs`
- Modify: `README.md`, `README.vi.md` (a "Differences from Healthchecks" line)
- Test: `src/scheduler.rs` tests, `src/state.rs` tests

**Interfaces:**
- Produces:
  - `Metrics::impaired_at_ms: AtomicI64` and `Metrics::note_impaired(&self, at: DateTime<Utc>)`, which stores `max(current, at)`.
  - It is set by:
    - `app::build_with`, to the startup time;
    - the writer on every failed batch, and on the first success after a failure;
    - `ping.rs` when it answers 503 because the queue is full;
    - the scheduler when it detects a wall-clock jump (see below).
  - `state::on_deadline(check, now, impaired_at: DateTime<Utc>) -> Option<Flip>`: returns `None` when `now < impaired_at + check.grace`.
  - `Registry::resume_at(&self, id, impaired_at) -> Option<DateTime<Utc>>` returns `impaired_at + grace`.
  - The scheduler, when `expire_then` declined because of the hold, pushes the check again at `resume_at`.
  - **Clock jump:** each loop compares the wall-clock delta with the `tokio::time::Instant` delta; if the wall clock moved ahead by more than 30 s more than the monotonic clock, it calls `note_impaired(now)`.

- [x] **Step 1: Write failing tests** (paused Tokio time, `TokioClock`):
  - `restart_holds_overdue_checks_for_one_grace`: an Up check whose deadline passed before startup; with `impaired_at = t0`, no flip before `t0 + grace`, and a DOWN flip after it if no ping arrives.
  - `ping_during_hold_cancels_the_flip`: the same, but a ping arrives during the hold, so there is no flip.
  - **RF-2** `already_down_check_stays_down_without_new_alert`: a Down check at startup produces no flip at all.
  - `queue_full_rejection_marks_impaired`: with a paused writer and a full queue, a ping gets 503 and `impaired_at_ms` is now.
  - `wall_clock_jump_marks_impaired`: build the scheduler with a test clock that jumps 5 minutes while Tokio time advances 1 s; assert `impaired_at_ms` updated and no flip before `jump + grace`.
- [x] **Step 2: Run them.** Expected: FAIL.
- [x] **Step 3: Implement.** In the README, state the trade-off: after any impairment, detection of a real outage is delayed by up to one grace period.
- [x] **Step 4: Run the gate, add a note to `bench/RESULTS.md` (the ping 503 path changed), and commit.** `fix: hold new DOWN flips for one grace period after ferroping was impaired`

---

## Phase C: Notifications

### Task 8: Rate limits, per-channel pacing and Down/Up order

**Files:**
- Modify: `src/notify/mod.rs` (`NotifyError`, `post_json`), `src/notify/dispatcher.rs`, `src/db/outbox.rs`
- Test: `src/notify/tests.rs`

**Interfaces:**
- Produces:
  - `NotifyError::RateLimited { retry_after: Option<std::time::Duration> }`, returned for HTTP 429.
  - `retry_after` is parsed from `Retry-After` as seconds **or** an HTTP date (`httpdate` via the `http`/`hyper` crates; if no parser is in the tree, use `chrono::DateTime::parse_from_rfc2822`). Telegram's JSON `parameters.retry_after` is also read.
  - A rate-limited attempt **does not** increase `attempts`; `next_attempt_at = now + retry_after.unwrap_or(backoff(attempts.max(1))).min(1 h)`.
  - Order and pacing: `outbox::due` returns, for each `(flips.check_id, outbox.channel_id)`, only the pending row with the smallest `outbox.id`. Within one `run_once`, rows for the same channel are sent one at a time (one `Semaphore(1)` per channel id, created in a `HashMap`); different channels run in parallel up to `CONCURRENCY`.

- [x] **Step 1: Write failing tests:**
  - `rate_limited_send_waits_and_keeps_attempts`: wiremock returns `429` with `Retry-After: 120`; after `run_once(t0)` the row is `pending`, `attempts == 0` and `next_attempt_at == t0 + 120 s`.
  - **RF-5** `retry_after_http_date_and_garbage`: `Retry-After: <HTTP date t0+300 s>` gives `t0 + 300 s`; `Retry-After: soon` gives `t0 + 10 s` (`backoff(1)`).
  - `down_is_delivered_before_up`: a Down row whose first send fails, then an Up row for the same check and channel; `run_once` sends nothing for Up until Down is `sent` or `failed`.
  - `same_channel_is_sent_one_at_a_time`: six rows to one slow channel (1 s delay) take at least 6 s; six rows to six channels take under 3 s (this replaces the timing assumption of `dispatcher_sends_due_rows_concurrently`).
- [x] **Step 2: Run them.** Expected: FAIL.
- [x] **Step 3: Implement, run `sqlx prepare`, run the gate, and commit.** `fix: respect 429s, pace each channel, and keep Down before Up`

### Task 9: Keep retrying for about a day

**Files:**
- Modify: `src/notify/dispatcher.rs`, `src/metrics.rs`, `src/http/ops.rs`, `README.md`, `README.vi.md`, module doc
- Test: `src/notify/tests.rs`

**Interfaces:**
- Produces:
  - `backoff(n) = min(10 s × 3^(n−1), 1 h)` and `MAX_ATTEMPTS = 30`, which gives about 25.5 h in total.
  - `Metrics::notifications_retried_total`, exported as `ferroping_notifications_retried_total`.

- [x] **Step 1: Update `dispatcher_retries_with_backoff_then_fails`** to the new schedule (10, 30, 90, 270, 810, 2430, then 3600 …) and to failure after 30 attempts. Add `backoff_is_capped_at_one_hour`.
- [x] **Step 2: Run them.** Expected: FAIL.
- [x] **Step 3: Implement, update the docs ("up to 5 attempts" becomes "for about a day"), run the gate, and commit.** `fix: retry failed notifications for about a day`

---

## Phase D: Security

### Task 10: Webhook targets: SSRF guard on every hop

**Files:**
- Create: `src/notify/target.rs`
- Modify: `src/notify/mod.rs` (`check_url`, `post_json`, `NotifyError::Status`), `src/app.rs` (HTTP client build), `src/config.rs`, `src/http/error.rs`
- Modify: `README.md`, `README.vi.md`, `examples/ferroping.toml`
- Test: `src/notify/target.rs` tests, `src/notify/tests.rs`

**Interfaces:**
- Produces:
  - `pub struct TargetPolicy { pub allow_private: bool }`
  - `pub fn check_ip(ip: IpAddr, p: TargetPolicy) -> Result<(), BlockedTarget>`.
    - **Always blocked:**
      - `169.254.0.0/16`;
      - `fd00:ec2::254/128`;
      - `0.0.0.0/8` and `::`;
      - multicast;
      - broadcast `255.255.255.255`;
      - IPv4-mapped forms of all of these.
    - **Blocked when `!allow_private`:**
      - `127.0.0.0/8` and `::1`;
      - `10.0.0.0/8`, `172.16.0.0/12` and `192.168.0.0/16`;
      - `100.64.0.0/10`;
      - `fc00::/7` and `fe80::/10`.
  - `pub struct GuardedResolver { policy: TargetPolicy }` implements `reqwest::dns::Resolve`. It resolves with `tokio::net::lookup_host`, drops blocked addresses, and errors with `BlockedTarget` if none remain.
  - `pub fn redirect_policy(p: TargetPolicy) -> reqwest::redirect::Policy`, which uses `Policy::custom`: at most 3 hops, scheme `http`/`https` only, and `check_ip` for IP-literal hosts.
  - `pub fn check_url(url: &str, p: TargetPolicy) -> Result<(), NotifyError>`: scheme, then `check_ip` when the host is an IP literal. Called by `build_notifier`, both at channel creation and before each send.
  - `build_notifier(kind, config, policy)`: the signature gains `policy`.
  - `NotifyError::Status(u16)`: the body is **not** read or returned. `post_json` drops the response without reading the body.
  - `NotifyError::Blocked(String)`, shown as `"webhook target {ip} is not allowed; set allow_private_targets = true (FERROPING_ALLOW_PRIVATE_TARGETS) to allow private addresses"`. For an always-blocked address the message says it is never allowed.
  - Config `allow_private_targets: bool`, **default `false`**. `AppState.http` is built with `.dns_resolver(Arc::new(GuardedResolver{..}))` and `.redirect(redirect_policy(..))`.

- [x] **Step 1: Write unit tests in `target.rs`:**
  - `metadata_is_always_blocked`: both policies block `169.254.169.254`, `[fd00:ec2::254]` and `::ffff:169.254.169.254`.
  - `private_ranges_follow_the_policy`: each private range is blocked when `allow_private = false` and allowed when it is `true`.
  - `public_addresses_pass`: `1.1.1.1` and `2606:4700::1111`.
- [x] **Step 2: Write integration tests in `notify/tests.rs`** (wiremock listens on 127.0.0.1, so build clients with `allow_private: true` unless the test is about blocking):
  - `create_channel_rejects_blocked_ip_literal`: `POST /api/v1/channels` with `http://169.254.169.254/x` gives 400 with `code == "invalid_input"`.
  - `private_target_blocked_by_default`: with the default config, `POST /channels` with `http://127.0.0.1:{port}/hook` gives 400 and a message mentioning `allow_private_targets`.
  - `redirect_to_blocked_target_is_not_followed`: server A (allowed) returns `302 Location: http://169.254.169.254/` and the send fails with `Blocked`.
  - `more_than_three_redirects_fail`.
  - **RF-3** `hostname_with_mixed_records_connects_only_to_allowed`: unit-test `GuardedResolver::filter(addrs)` (factor the filtering out of `resolve`) with `[blocked, allowed]`; it returns only `allowed`. With `[blocked]` it is an error.
  - `upstream_error_body_is_not_echoed`: wiremock returns `500` with body `SECRET`; the channel test endpoint's error text does not contain `SECRET`.
- [x] **Step 3: Run them.** Expected: FAIL.
- [x] **Step 4: Implement.** Telegram `api_base` goes through the same `check_url`. Add the README rows and a short "Webhook targets" paragraph in both READMEs.
- [x] **Step 5: Run the gate and commit.** `feat: guard webhook targets against SSRF on every hop`

### Task 11: Bound the writer queue by bytes

**Files:**
- Modify: `src/config.rs`, `src/http/ping.rs`, `src/writer.rs`, `src/metrics.rs`, `src/http/ops.rs`, READMEs, `examples/ferroping.toml`, `docs/architecture.md`
- Test: `tests/ping_api.rs`

**Interfaces:**
- Produces:
  - Config `writer_queue_bytes: usize`, default `67_108_864` (64 MiB), must be > 0.
  - `Metrics::queued_bytes: AtomicUsize`, exported as gauge `ferroping_writer_queued_bytes`.
  - `ping.rs`: after the slot reservation and before sending, if `queued_bytes + body.len() > writer_queue_bytes`, release the permit and answer 503 `Retry-After: 1` (which counts as impaired, Task 7). Otherwise `fetch_add(body.len())`.
  - The writer does `fetch_sub(body.len())` for each `WriteEvent::Ping` it takes off the channel.

- [x] **Step 1: Write a failing test** `byte_budget_sheds_large_bodies`: `WriterMode::Paused`, `writer_queue_bytes = 4096`, `ping_body_limit = 4096`; POST a 3000-byte body → 200; a second 3000-byte body → 503; an empty-body ping → 200.
- [x] **Step 2: Run it.** Expected: FAIL.
- [x] **Step 3: Implement.** Fix the "Load is shed instead of using unbounded memory" text in `docs/architecture.md` and in the READMEs.
- [x] **Step 4: Run the gate, note the change in `bench/RESULTS.md`, and commit.** `fix: bound the writer queue by bytes as well as events`

### Task 12: Per-IP failure limiter for login and API key

**Files:**
- Create: `src/http/rate_limit.rs`
- Modify: `src/app.rs` (`AppState.auth_failures`), `src/http/api/mod.rs`, `src/http/dashboard/mod.rs` (login), `src/http/dashboard/auth.rs` (`password_ok`), `src/http/error.rs`
- Test: `src/http/rate_limit.rs` tests, `tests/rest_api.rs`, `tests/dashboard.rs`

**Interfaces:**
- Produces:
  - `pub struct FailureLimiter` (`DashMap<IpAddr, Entry>`), with `FailureLimiter::new(max_failures: u32, window: Duration, lockout: Duration)`.
    - `fn check(&self, ip: IpAddr, now: Instant) -> Result<(), Duration /*retry after*/>`
    - `fn fail(&self, ip: IpAddr, now: Instant)`
    - `fn succeed(&self, ip: IpAddr)`
    - `fn prune(&self, now: Instant)`
  - Constants: 10 failures per 15 min gives a 15 min lockout. A `None` client IP (unix socket without a proxy header) uses `IpAddr::V4(UNSPECIFIED)` as its key.
  - `ApiError::TooManyAttempts(Duration)` → 429 with `Retry-After`. The login page shows "Too many attempts, try again in N minutes" with status 429.
  - Secrets are compared as `Sha256(given).ct_eq(Sha256(expected))` (fixed length; this fixes I3) in both `password_ok` and `require_api_key`.
  - Failed attempts are logged as `warn!(ip = %ip, "failed dashboard login")` and `warn!(ip = %ip, "invalid API key")`.
  - The retention task calls `prune` every pass (the call is cheap).

- [x] **Step 1: Write unit tests:**
  - `locks_after_max_failures`;
  - `success_resets`;
  - `lock_expires`;
  - `prune_drops_idle_entries`.
- [x] **Step 2: Write integration tests:**
  - `api_key_lockout`: 10 bad keys → 401, the 11th (even with the right key) → 429 with `Retry-After`.
  - **RF-4** `lockout_is_per_ip_and_spares_pings`:
    - Send the failures with `X-Forwarded-For: 203.0.113.7` and `trusted_proxies = ["127.0.0.1/32"]`.
    - A request from `X-Forwarded-For: 203.0.113.8` with the right key → 200.
    - `GET /ping/{key}` from `203.0.113.7` → 200.
  - `login_lockout_renders_page_with_429`.
- [x] **Step 3: Run them.** Expected: FAIL.
- [x] **Step 4: Implement.** In `README.md` and `README.vi.md`, document that behind a proxy `trusted_proxies` must be set, or every client shares the proxy's IP.
- [x] **Step 5: Run the gate and commit.** `feat: lock out an IP after repeated login or API-key failures`

### Task 13: Revocable sessions and CSRF origin check

**Files:**
- Modify: `migrations/0001_init.sql` (`CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL)`)
- Create: `src/db/settings.rs`
- Modify: `src/http/dashboard/auth.rs`, `src/http/dashboard/mod.rs` (logout, router layer), `src/app.rs` (load the epoch into `AppState.session_epoch: Arc<AtomicU64>`)
- Test: `tests/dashboard.rs`

**Interfaces:**
- Produces:
  - Cookie value `"{expires}.{epoch}.{fp}"`, where `fp` is the first 16 hex characters of `Sha256(admin_password)`.
  - `Session` is valid only if `expires > now`, `epoch == current epoch` and `fp` matches the current password.
  - `db::settings::get_u64(pool, key) -> DbResult<Option<u64>>` and `set_u64(pool, key, v) -> DbResult<()>`.
  - Logout increments `session_epoch` (in memory and in `settings`), which revokes **all** sessions. There is one admin, so this is intended.
  - Middleware `require_same_origin` on dashboard POST routes: allow when `Origin` equals the origin of `base_url`, or when `Origin` is absent and `Sec-Fetch-Site` is `same-origin`/`none`, or when both are absent (non-browser clients). Otherwise 403 `"cross-site request refused"`.

- [x] **Step 1: Write failing tests:**
  - `logout_revokes_other_sessions`: log in twice (two cookie jars), log out with one; the other gets a redirect to `/login`.
  - `password_change_revokes_sessions`: log in, restart the app with a new `admin_password` in the same data dir; the old cookie is redirected.
  - `cross_origin_post_is_refused`: POST `/checks/{id}/delete` with a valid cookie and `Origin: https://evil.example` → 403, and the check still exists. The same POST with `Origin` equal to `base_url` → 303.
- [x] **Step 2: Run them.** Expected: FAIL.
- [x] **Step 3: Implement, recreate `dev.db`, run `sqlx prepare` and the gate, and commit.** `feat: revocable dashboard sessions and same-origin check for forms`

### Task 14: Security headers, `/metrics` token, no inline scripts

**Files:**
- Create: `static/app.js`
- Modify: `templates/*.html` (move `onclick`/`onsubmit` into `app.js` with `data-confirm` attributes), `src/http/dashboard/mod.rs` (serve `app.js`), `src/http/mod.rs` (headers layer), `src/http/ops.rs`, `src/config.rs`, `src/app.rs` (startup warnings), READMEs, `examples/ferroping.toml`
- Test: `tests/dashboard.rs`, `tests/rest_api.rs` (or a new `tests/ops.rs`)

**Interfaces:**
- Produces:
  - Every response carries:
    - `Content-Security-Policy: default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'`
    - `X-Content-Type-Options: nosniff`
    - `X-Frame-Options: DENY`
    - `Referrer-Policy: same-origin`
  - Config `metrics_token: Option<String>` (empty is refused, as for other secrets). When it is set, `/metrics` requires `Authorization: Bearer <token>` (compared with SHA-256 and `ct_eq`); otherwise it answers 401.
  - A startup `warn!` when `base_url` starts with `http://` and `listen` is not a loopback or unix address ("session cookies will not be marked Secure").

- [x] **Step 1: Write failing tests:**
  - `responses_carry_security_headers`: on `/`, `/login`, `/api/v1/checks` and `/ping/{key}`.
  - `templates_have_no_inline_handlers`: read every file in `templates/` and assert none contains `onclick=`, `onsubmit=` or `<script>` with a body.
  - `metrics_token_required_when_set`.
- [x] **Step 2: Run them.** Expected: FAIL.
- [x] **Step 3: Implement, check the dashboard by hand with `cargo run` (delete confirm still works, HTMX refresh still works), run the gate, and commit.** `feat: security headers, CSP without inline scripts, optional /metrics token`

### Task 15: Private file permissions for data

**Files:**
- Modify: `src/app.rs` (`lock_data_dir`), `src/db/mod.rs` (`connect_tuned`), `src/server.rs` (ACME cache dir)
- Test: `src/app.rs` tests (`#[cfg(unix)]`)

**Interfaces:**
- Produces:
  - On unix, `data_dir` is created or chmod-ed to `0o700`.
  - The DB file is pre-created with `OpenOptions::mode(0o600)` before sqlx opens it. SQLite gives `-wal` and `-shm` the same mode as the DB.
  - `<data_dir>/acme` is created with `0o700` before `DirCache` uses it.

- [x] **Step 1: Write a failing test** `data_files_are_private` (`#[cfg(unix)]`): build the app in a temp dir; assert the modes of `data_dir` (`0o700`), `ferroping.db` (`0o600`) and `ferroping.db-wal` (`0o600`, after one write).
- [x] **Step 2: Run it.** Expected: FAIL.
- [x] **Step 3: Implement, run the gate, and commit.** `fix: keep the database and ACME keys private to the service user`

---

## Phase E: Smaller correctness fixes

### Task 16: Take a ping's time under the check lock

**Files:**
- Modify: `src/state.rs` (`Registry::apply_ping_then`), `src/http/ping.rs`
- Test: `src/state.rs` tests

**Interfaces:**
- Produces: `Registry::apply_ping_then<R>(&self, id, input: PingInput, now: impl FnOnce() -> DateTime<Utc>, then: impl FnOnce(PingOutcome) -> R) -> Option<R>`. It sets `input.at = now()` after taking the entry lock. `ping.rs` passes `|| state.clock.now()`.

- [x] **Step 1: Write a failing test** `last_ping_at_never_goes_backwards`: call `apply_ping_then` with a `now` closure returning t0+2 s, then another call whose input was built earlier (`at = t0+1 s`) but whose closure returns t0+3 s; assert `last_ping_at == t0+3 s` and that the duration is not clamped. Today the stored `at` comes from the input, so the test fails.
- [x] **Step 2: Run, implement, run the gate, and commit.** `fix: stamp a ping with the time it is applied, under the check lock`

### Task 17: Healthchecks-compatible minimums for period and grace

**Files:**
- Modify: `src/schedule.rs` (`validate_period`, `validate_grace`), README tables (API fields), tests that create checks with small values
- Test: `src/schedule.rs` tests, `tests/rest_api.rs`

**Interfaces:**
- Produces: `MIN_PERIOD_SECS = 60` and `MIN_GRACE_SECS = 60`, the same as Healthchecks. API and dashboard inputs below them get 400. Checks built directly in Rust tests are not affected.
- Integration tests that need a fast DOWN: use a `#[doc(hidden)] pub` test hook, or build the check through `state.registry` and the DB directly as `tests/recovery.rs` already does. Choose the smallest change per test; never lower the API minimums for tests.

- [x] **Step 1: Write failing tests:** `period_below_60_is_rejected`, `grace_below_60_is_rejected`, and `start_ping_with_minimum_grace_does_not_go_down_at_once`.
- [x] **Step 2: Run, implement, fix the tests that used small values, run the gate, and commit.** `fix!: require period and grace of at least 60 s, as Healthchecks does`

### Task 18: Accept repeated `rid` like Healthchecks

**Files:**
- Modify: `Cargo.toml` (`form_urlencoded`), `src/http/ping.rs`
- Test: `tests/ping_api.rs`

**Interfaces:**
- Produces: `fn first_rid(raw_query: Option<&str>) -> Option<String>`, which takes the first `rid` value, truncates it to 100 characters and ignores other parameters. The handlers use `RawQuery` instead of `Query<PingQuery>`.

- [x] **Step 1: Write a failing test** `repeated_rid_takes_the_first`: `GET /ping/{key}/start?rid=a&rid=b` → 200, and the stored ping has `rid == "a"`.
- [x] **Step 2: Run, implement, run the gate, and commit.** `fix: accept repeated query parameters on ping URLs`

### Task 19: Use `Clock` everywhere

**Files:**
- Modify: `src/writer.rs:101` (`outbox.updated_at`), `src/notify/mod.rs` (`Notification::test`), `src/schedule.rs` (`parse_cron` already takes `now` from Task 4)
- Test: `src/writer.rs` tests, `src/notify/tests.rs`

**Interfaces:**
- Produces:
  - Outbox rows use `updated_at = flip.at` (the time of the event, which comes from the clock that produced it).
  - `Notification::test(channel_name: &str, now: DateTime<Utc>)`.
  - A CI-enforced rule: `grep -rn "Utc::now()" src` matches only `clock.rs` (`SystemClock`) and `#[cfg(test)]` code. A test `no_wall_clock_outside_clock_rs` in `src/clock.rs` reads the sources with `include_str!` and asserts this.

- [x] **Step 1: Write the failing test** `no_wall_clock_outside_clock_rs`.
- [x] **Step 2: Run it.** Expected: FAIL (3 sites).
- [x] **Step 3: Implement, run the gate, and commit.** `refactor: read time only through Clock`

### Task 20: No O(n) clones on periodic paths; paginate listings

**Files:**
- Modify: `src/state.rs` (`Registry`), `src/retention.rs`, `src/http/ops.rs`, `src/http/dashboard/*` (list and partial), `src/http/api/v1/checks.rs` (list), `templates/checks.html`, `templates/checks_table.html`, READMEs (REST table)
- Test: `src/state.rs` tests, `tests/rest_api.rs`, `tests/dashboard.rs`

**Interfaces:**
- Produces:
  - `Registry::for_each(&self, f: impl FnMut(&Check))`: no clone. Retention builds `(id, (n_pings, status))` with it, and metrics count with it.
  - `Registry::page(&self, filter: &ListFilter, after: Option<(String /*name lowercase*/, CheckId)>, limit: usize) -> Vec<Check>`. It returns checks sorted by `(lowercase name, id)` after the cursor and clones only the page.
  - `pub struct ListFilter { pub status: Option<Status>, pub tag: Option<String>, pub q: Option<String> }`
  - `GET /api/v1/checks?limit=&after=&status=&tag=`:
    - `limit` defaults to 100 and is capped at 500;
    - the response is `{ "checks": [...], "next": "<cursor>" | null }`;
    - `after` is opaque (base64url of `name\0id`).
  - **This changes the v1 response shape (unreleased, allowed).** Update `tests/rest_api.rs` and the README.
  - The dashboard shows 100 rows per page with "Next" and "Previous" links, and a search box (`q`) and status filter. The HTMX refresh keeps the current page and filter.
  - Every sort uses `sort_by_cached_key`.

- [x] **Step 1: Write failing tests:**
  - `page_returns_sorted_slices_with_cursor`: 250 checks; three pages of 100, 100 and 50; `next` is null on the last.
  - `filter_by_status_and_tag`.
  - `dashboard_partial_respects_page_and_filter`.
- [x] **Step 2: Run, implement, run the gate, and commit.** `perf: page check listings and stop cloning every check on periodic paths`

### Task 21: Fill the missing tests

**Files:**
- Test: `src/retention.rs` tests, `src/schedule.rs` tests, `tests/dashboard.rs`

- [x] **Step 1: Add the tests:**
  - `retention_keeps_flips_with_pending_outbox`: `flips_kept = 1`, three flips with the oldest still having a `pending` outbox row; after `run_once`, that flip exists and the other old one is gone.
  - `cron_deadline_on_dst_fall_back`: `0 1 * * *` in `Europe/Berlin` on 2026-10-25 (01:00 happens once in UTC terms, 02:00–03:00 repeats). Assert the next expected time after `2026-10-24T23:30Z` is `2026-10-24T23:00Z+1d` as croner defines it; write the exact value after checking croner's documented behaviour, and say in a comment which occurrence is chosen.
  - `dashboard_form_saves_multiple_channels`: create two channels, submit the check form with `channels=a&channels=b`, and assert both links are stored.
- [x] **Step 2: Run them.** If one fails, fix the code in the same commit and say so in the message.
- [x] **Step 3: Run the gate and commit.** `test: cover retention with pending alerts, DST fall-back and multi-channel forms`

---

## Phase F: Operations

### Task 22: Liveness, readiness, a `healthcheck` subcommand, container defaults

**Files:**
- Modify: `src/http/ops.rs`, `src/main.rs`, `src/app.rs`, `Dockerfile`, `Dockerfile.release`, `examples/docker-compose*.yml`, READMEs
- Test: `tests/ops.rs` (new), `src/main.rs`-level test through `assert_cmd`-free code: put the check in `ferroping::ops_client::probe(url) -> Result<(), String>` and test that function

**Interfaces:**
- Produces:
  - `GET /livez`: 200 while the process runs. It is cheap and has no DB access.
  - `GET /readyz`: the current `/healthz` logic, plus `checks_unreadable == 0` (Task 5) and `writer_tx` not closed.
  - `/healthz` is kept as an alias of `/readyz` (it is documented).
  - Subcommand `ferroping healthcheck [--url <URL>]`: the default URL is built from `listen` (`http://127.0.0.1:<port>/livez`; for a unix socket it connects to the socket). It exits 0 or 1. It uses `hyper-util`'s client, which is already a dependency.
  - `Dockerfile` and `Dockerfile.release` get `HEALTHCHECK --interval=30s --timeout=5s CMD ["/ferroping","healthcheck"]` and `ENV FERROPING_LOG_FORMAT=json`.
  - The README warns: use `/livez` for restarts and `/readyz` for traffic; **do not restart on a failing `/readyz` caused by a full disk**, because the queued pings would be lost.

- [x] **Step 1: Write failing tests:**
  - `livez_ok_while_writer_failing`;
  - `readyz_503_while_writer_failing`;
  - `probe_succeeds_against_running_app`;
  - `probe_fails_on_connection_refused`.
- [x] **Step 2: Run, implement, build the image locally if Docker is available (`docker build -t ferroping:dev .`, then `docker inspect` shows the HEALTHCHECK), run the gate, and commit.** `feat: /livez, /readyz and a healthcheck subcommand for containers`

### Task 23: Metrics operators can alert on

**Files:**
- Modify: `src/metrics.rs`, `src/http/ops.rs`, `src/writer.rs`
- Create: `examples/prometheus-alerts.yml`
- Modify: READMEs (metrics list)
- Test: `tests/ops.rs`

**Interfaces:**
- Produces these lines in `/metrics`, in addition to those added in Tasks 4–11:
  - `ferroping_build_info{version="…"} 1`
  - `ferroping_writer_failing` (gauge, 0 or 1)
  - `ferroping_writer_last_batch_timestamp_seconds`
  - `ferroping_writer_batch_seconds_count` (alongside the existing `_sum`)
  - `ferroping_outbox_oldest_pending_age_seconds`
  - `ferroping_db_size_bytes` and `ferroping_db_wal_size_bytes` (from file metadata)
  - `ferroping_process_open_fds` (Linux: count the entries of `/proc/self/fd`; elsewhere omitted)
  - `ferroping_metrics_scrape_errors_total`
- A DB query that fails during a scrape **omits** its line and adds 1 to `scrape_errors_total`; it never writes `-1`.
- `examples/prometheus-alerts.yml` has rules for:
  - writer failing for 2 min;
  - `outbox_oldest_pending_age_seconds > 600`;
  - `notifications_failed_total` increasing;
  - `checks_unreadable > 0`;
  - `merge_errors_total` increasing;
  - no `writer_last_batch` for 10 min while pings arrive.

- [x] **Step 1: Write a failing test** `metrics_exposition_has_operator_series`: scrape `/metrics` and assert every name above is present, and that `-1` does not appear anywhere. Add a test that validates the alert file: parse it as YAML and assert each `expr` references only metric names that exist in the exposition.
- [x] **Step 2: Run, implement, run the gate, and commit.** `feat: expose the metrics needed to alert on ferroping itself`

### Task 24: Clean shutdown and a dedicated writer connection

**Files:**
- Modify: `src/app.rs` (`Background::shutdown`), `src/db/mod.rs` (`connect_tuned`), `src/writer.rs`
- Test: `src/app.rs` tests, `src/writer.rs` tests

**Interfaces:**
- Produces:
  - `connect_tuned` sets `PRAGMA journal_size_limit = 67108864`.
  - `Background::shutdown`, after the writer finishes: `PRAGMA wal_checkpoint(TRUNCATE)`, then `pool.close().await`.
  - The writer acquires one `PoolConnection` at start and keeps it for its whole life. `PRAGMA synchronous` toggles on that connection only. The pool's `max_connections` grows by 1 so the other users keep 8.
  - Writer shutdown is signalled by a `tokio_util`-free `tokio::sync::watch<bool>` "drain" flag held in `Background`, set before awaiting the writer, so it no longer waits for every `Sender` to drop. The log "writer did not finish within 10s" now only appears when it really did not finish.

- [x] **Step 1: Write failing tests:**
  - `shutdown_leaves_an_empty_wal`: after `shutdown`, the size of `ferroping.db-wal` is 0 (or the file is gone).
  - `writer_stops_on_drain_even_with_live_senders`: keep a cloned `writer_tx` alive, call shutdown; the writer finishes within 1 s and queued events are written.
- [x] **Step 2: Run, implement, run the gate, note it in `bench/RESULTS.md` (writer change), and commit.** `fix: checkpoint and close the database on shutdown; give the writer its own connection`

### Task 25: Warn about easy misconfigurations at startup

**Files:**
- Modify: `src/config.rs` (`validate`, new `fn warnings(&self) -> Vec<String>`), `src/app.rs` (`run`), `src/main.rs` (`check-config` prints the warnings)
- Test: `src/config.rs` tests

**Interfaces:**
- Produces:
  - `Config::warnings(&self) -> Vec<String>` (each entry is one sentence) covering:
    - `base_url` host is loopback while `listen` is not loopback or unix;
    - neither `admin_password` nor `api_key` is set ("no way to create checks");
    - `ping_body_limit` > 1 MiB (it is cut to 1 MiB anyway);
    - `http://` `base_url` with a non-loopback `listen` (Task 14 moves that warning here).
  - `validate` also errors when `writer_flush_ms == 0` or when `sqlite_cache_mb > 4096`.
  - `run` logs `info!(version = env!("CARGO_PKG_VERSION"), "starting ferroping")`, logs the redacted config at `debug`, and logs each warning at `warn`.

- [x] **Step 1: Write failing tests:**
  - one per warning;
  - `flush_ms_zero_is_rejected`.
- [x] **Step 2: Run, implement, run the gate, and commit.** `feat: warn at startup about settings that are probably wrong`

### Task 26: Deployment files

**Files:**
- Modify:
  - `examples/docker-compose.yml`, `examples/docker-compose.caddy.yml`
  - `examples/Caddyfile`, `examples/nginx.conf`
  - `examples/ferroping.service`
  - `Dockerfile`, `Dockerfile.release`, `.dockerignore`
  - `.github/dependabot.yml`
- Test: CI's Docker build job; `systemd-analyze verify` if available locally (optional)

**Changes (each line is one decision):**
- **Compose (both files):**
  - `stop_grace_period: 30s`;
  - `logging: {driver: json-file, options: {max-size: "10m", max-file: "3"}}`;
  - `mem_limit: 512m` with a comment giving the sizing formula;
  - image `ghcr.io/keibuii/ferroping:0.1`;
  - a `healthcheck` that uses `["CMD", "/ferroping", "healthcheck"]`.
- **Caddy compose:** a fixed network `ipam` subnet `172.28.0.0/24`, and `FERROPING_TRUSTED_PROXIES: "172.28.0.0/24"`.
- **Caddyfile:** `@metrics path /metrics` → `respond 403`. **nginx:** `location = /metrics { allow 127.0.0.1; deny all; proxy_pass …; }`. Both get a comment pointing to `metrics_token`.
- **systemd:**
  - add `UMask=0007`, `RuntimeDirectoryMode=0750`, and `Group=www-data` with a comment (so nginx can reach the unix socket);
  - add `ProtectKernelModules`, `ProtectKernelLogs`, `ProtectClock`, `ProtectHostname`, `RestrictNamespaces`, `LockPersonality`, `MemoryDenyWriteExecute`, `RestrictRealtime` and `RestrictSUIDSGID` (all `yes`);
  - add `SystemCallFilter=@system-service`, `SystemCallArchitectures=native` and `MemoryMax=1G`;
  - keep `CAP_NET_BIND_SERVICE` with a comment "remove when behind a proxy".
- **Dockerfiles:**
  - pin `rust:1.94-alpine3.22@sha256:<digest>` and `alpine:3.22@sha256:<digest>`; get each digest with `docker buildx imagetools inspect` at implementation time;
  - replace `|| true` with `cargo fetch --locked` followed by the stub build without `|| true`.
- **`.dockerignore`:** add `docs/`, `bench/`, `.claude/`, `.github/`, `*.md` except `README.md`.
- **Dependabot:** add a docker entry for `/bench/loadgen`.

- [x] **Step 1: Make the changes.** Run `docker compose -f examples/docker-compose.yml config` and the same for the caddy file (if Docker is available) to validate the YAML.
- [x] **Step 2: Run the gate, push the branch, and confirm the CI Docker job passes.**
- [x] **Step 3: Commit.** `chore: harden example deployments and pin base images`

### Task 27: Release workflow: supply chain and ordering

**Files:**
- Modify: `.github/workflows/release.yml`, `.github/workflows/ci.yml`, `CONTRIBUTING.md` (release steps)

**Changes:**
- **Pin every action to a commit SHA** with a `# vX.Y.Z` comment. Get each SHA with `gh api repos/<owner>/<action>/git/ref/tags/<tag>` at implementation time.
- **Pin tool versions:** `pip install ziglang==<version>` and `cargo install --locked cargo-zigbuild@<version>`; use the latest versions at implementation time, written in the file.
- **Concurrency and timeouts:** `concurrency: release-${{ github.ref }}` (no cancel); `timeout-minutes` of 30 for build jobs and 60 for `ci`.
- **Checksums:** the `binaries` job uploads tarballs only. A new `checksums` job (after `binaries`) writes `SHA256SUMS` and runs `actions/attest-build-provenance` (permissions `id-token: write`, `attestations: write`) over the tarballs.
- **Image tags and provenance:**
  - the `image` job computes its tags: `X.Y.Z` always; `X.Y` and `latest` only when the tag has no `-`;
  - `build-push-action` sets `provenance: mode=max` and `sbom: true`.
- **Ordering:** `release` has `needs: [checksums, image]` and `prerelease: ${{ contains(github.ref_name, '-') }}`, so the GitHub Release is published last.
- **`CONTRIBUTING.md`:** how to cut a release, and that "Re-run failed jobs" is safe.

- [x] **Step 1: Make the changes.** Validate with `actionlint` if it is installed; otherwise push and let GitHub parse the workflow (a parse error shows on the Actions tab).
- [x] **Step 2: Dry run.** Push a tag `v0.1.0-rc.1` **only with the owner's go-ahead**, check that `latest` is not moved and that the release is marked pre-release, then delete the rc tag and release.
- [x] **Step 3: Commit.** `ci: pin release dependencies, add provenance, publish the release last`

---

## Phase G: Refactors (owner chose: before release)

### Task 28: Service layer out of the HTTP layer

**Files:**
- Create: `src/service/mod.rs`, `src/service/checks.rs`, `src/service/channels.rs`
- Modify:
  - `src/http/api/v1/checks.rs` and `src/http/api/v1/channels.rs`, which become DTOs, handlers and conversions only;
  - `src/http/dashboard/*`;
  - `src/http/error.rs`;
  - `src/lib.rs`;
  - `CLAUDE.md` ("Shared logic" paragraph).
- Test: the existing tests must pass unchanged, except imports. Add `tests/dashboard.rs::internal_error_renders_html`.

**Interfaces:**
- Produces:
  - `pub enum ServiceError { NotFound, Invalid(String), Conflict(String), Busy, Upstream(String), Internal(anyhow::Error) }`.
  - Service inputs: `service::checks::{NewCheck, CheckChanges}` and `service::channels::{NewChannel, ChannelChanges}`. These are plain structs with no serde attributes.
  - Service functions take `&AppState` and return `Result<_, ServiceError>`. They are the same functions as today (`create_check`, `update_check`, `delete_check`, `pause_check`, `create_channel`, `update_channel`, `delete_channel`, `test_channel`), with `config_lock` kept inside them.
  - `impl From<ServiceError> for ApiError` (JSON). The dashboard has `impl IntoResponse for DashboardError(ServiceError)`, which renders an HTML error page (`templates/error.html`) with the right status code.
  - v1 DTOs convert into the service inputs (`impl TryFrom<CreateCheck> for NewCheck`, and so on).

- [x] **Step 1: Write the failing test** `internal_error_renders_html`: force an internal error (for example close the pool through a test hook, or delete the DB file and remove permissions) and request a dashboard page; it returns 500 with `content-type: text/html`.
- [x] **Step 2: Move the code.** `git mv` where it applies, so the history follows.
- [x] **Step 3: Run the gate and commit.** `refactor: move check and channel services out of the HTTP layer`

### Task 29: Split the dashboard module

**Files:**
- Create: `src/http/dashboard/{checks.rs, channels.rs, login.rs, views.rs, assets.rs}`
- Modify: `src/http/dashboard/mod.rs`, which keeps only `routes()`, the shared `render`/`render_status`, and the module docs.
- Test: existing `tests/dashboard.rs` unchanged.

**Interfaces:**
- `views.rs` holds the formatting helpers (`human`, `ago`, `until`, `describe_schedule`) and the row structs (`CheckRow`, `PingRow`, `FlipRow`, `ChannelItem`, `ChannelOption`).
- `assets.rs` serves `/static/{file}` (HTMX, CSS, and `app.js` from Task 14).
- No file over 300 lines.

- [x] **Step 1: Move the code. No behaviour change.**
- [x] **Step 2: Run the gate and check `wc -l src/http/dashboard/*.rs`.**
- [x] **Step 3: Commit.** `refactor: split the dashboard into one module per page group`

### Task 30: Visibility and placement cleanup

**Files:**
- Modify: `src/state.rs`, `src/model.rs`, `src/writer.rs`, `src/db/pings.rs`, `src/retention.rs`, `src/lib.rs`, tests that used the removed APIs

**Changes:**
- Remove `Registry::apply_ping`, `expire` and `pause` (the non-`_then` forms). Tests call `apply_ping_then(id, input, now, |o| o)` and so on.
- `Check::new_for_test` becomes `#[cfg(test)]`. If integration tests need it, move a builder to `tests/common/mod.rs`.
- Move `writer::merge_staged` to `db::pings::merge_staged`. The writer and retention import it from there.
- Delete `PingKind::is_completion` if it is still unused outside tests (check with `cargo clippy` after making it private).
- `lib.rs`: all `pub mod` declarations together at the top, then the functions.

- [x] **Step 1: Make the changes, run the gate, and commit.** `refactor: hide test-only APIs and move merge_staged to the pings module`

### Task 31: Module docs and doc/code mismatches

**Files:**
- Modify the `//!` docs of:
  - `src/retention.rs`, `src/notify/dispatcher.rs`, `src/metrics.rs`, `src/main.rs`;
  - `src/http/client_ip.rs`, `src/http/ops.rs`, `src/http/mod.rs`;
  - `src/db/{checks,outbox,pings,channels,settings}.rs`;
  - every new module from this plan.
- Modify: `docs/architecture.md`, `docs/superpowers/specs/2026-12-02-ferroping-v0.1-design.md`, `src/db/outbox.rs:1-3`, `src/db/mod.rs:50-51`, the `migrations/0001_init.sql` comment on `pings_new`, `bench/RESULTS.md` (the targets section)

**Changes:**
- Every module gets a "Rust concepts shown here" list (at least 2 items, taken from what the module actually uses).
- Fix each mismatch from the architecture report §3:
  1. Spec §7.6: heap without generation; mailbox channel.
  2. Spec §7.7: the outbox with the retry policy of Task 9.
  3. Spec §7.2: the current data model (`seq`, `ping_key`, `outbox`, `pings_new`/`pings_main`, `settings`).
  4. Spec §7.12: Linux-only release.
  5. Spec §7.1: the writer runs on its own thread with a current-thread runtime.
  6. `docs/architecture.md` and `CLAUDE.md`: "a flip commits at once" becomes "a flip forces a commit of the current batch; it may wait for an in-progress merge (~0.5 s)".
  7. `docs/architecture.md`: load shedding now covers bytes as well (Task 11).
  8. `db/mod.rs`: the stale comment about the pings index.
  9. The migration comment: `pings_new` is indexed on `(check_seq, id)`.
  10. `outbox.rs`: "can never be lost" becomes the precise guarantee (lost only if the check or channel is deleted, or after the retry budget).
  11. `docs/architecture.md`: retention also drops sent and failed outbox rows after 7 days.
  12. `RESULTS.md`: say what the measurements exclude (retention), until Task 34 measures it.
- Add a test `every_module_lists_rust_concepts`: walk `src/` with `std::fs` (`CARGO_MANIFEST_DIR`) and assert each `.rs` file that starts with `//!` contains `Rust concepts shown here`. Exclude `tests.rs` files.

- [x] **Step 1: Write the failing test.**
- [x] **Step 2: Run it.** Expected: FAIL with a list of files.
- [x] **Step 3: Write the docs, run the gate, and commit.** `docs: module docs for every module; fix where docs disagreed with the code`

---

## Phase H: Release gate

### Task 32: Freeze migration 0001

**Files:**
- Modify: `CLAUDE.md` (SQL workflow: "Schema changes"), `CONTRIBUTING.md`
- Create: `src/db/tests.rs::migration_0001_is_frozen`

**Interfaces:**
- Produces: a test that computes the SHA-256 of `include_bytes!("../../migrations/0001_init.sql")` and compares it with a constant `MIGRATION_0001_SHA256`. Its failure message says: "0001 is released and frozen; add migrations/0002_<name>.sql instead".
- The new rule in `CLAUDE.md`: from v0.1.0 on, schema changes go into a new numbered migration; never edit a released one. Recreating `dev.db` is still how to test locally.

- [x] **Step 1: Write the test with the current hash.** Run it; it passes. Change one byte locally to confirm it fails, then revert.
- [x] **Step 2: Update the docs and commit.** `chore: freeze migration 0001 for v0.1.0`


### Task 33: Backup, restore, runbook, capacity, upgrades

**Files:**
- Modify: `src/main.rs` (subcommand), `src/db/mod.rs` (`backup_to`)
- Create: `docs/operations.md`
- Modify: `README.md`, `README.vi.md` (new "Backup & restore", "Capacity" and "Upgrading" sections linking to `docs/operations.md`), `CHANGELOG.md`
- Test: `src/db/tests.rs`

**Interfaces:**
- Produces:
  - `db::backup_to(pool, dest: &Path) -> DbResult<()>`, which runs `VACUUM INTO ?`. It refuses an existing `dest`.
  - The subcommand `ferroping backup <DEST>` opens the configured database read-write (WAL permits it while the server runs; it does **not** take the data_dir lock) and calls `backup_to`.
  - The docs say to also copy `secret.key` and `acme/`.

**`docs/operations.md` contents:**
- **Files to back up**, and **restore steps**: stop the service, replace `ferroping.db`, delete `-wal`/`-shm`, start.
- **Litestream** suggestion for continuous backups.
- **Runbook entries:**
  - `/readyz` 503 "writer failing": check the disk and permissions, check `writer_errors_total`; do not restart.
  - "database unavailable".
  - Alerts stopped: check `outbox_oldest_pending_age_seconds`, `notifications_failed_total` and logs.
  - "background task stopped" exits.
  - "another ferroping is already using".
  - `checks_unreadable > 0`.
  - Corrupt DB: `PRAGMA integrity_check`, then restore.
- **Capacity:**
  - disk worst case = `pings_kept_per_check × ping_body_limit × checks` plus indexes;
  - RAM ≈ 600 B/check + `sqlite_cache_mb × 9 connections` + `writer_queue_bytes`.
- **Upgrade and rollback:** migrations run at start; take a backup before upgrading; rolling back after a new migration is not supported (restore the backup instead).
- **Meta-monitoring:** have ferroping's own host ping an external monitor.

- [x] **Step 1: Write the failing test** `backup_creates_a_consistent_copy`: insert data, call `backup_to`, open the copy, and assert the row counts match and `PRAGMA integrity_check` returns `ok`. Also `backup_refuses_existing_destination`.
- [x] **Step 2: Run, implement, write the docs, run the gate, and commit.** `feat: backup subcommand; document backup, restore, capacity and upgrades`

### Task 34: Benchmark, including retention

**Files:**
- Modify: `bench/run.sh` (new `RETENTION_INTERVAL` variable; remove the reused volume, or document it; record image digests and the commit SHA in `bench/out`), `bench/RESULTS.md`

**Steps:**
- [x] **Step 1: Baseline runs.** Run `bench/run.sh plain` with the defaults on `main` (before this branch) and on the branch head. Record saved/s, p99 and RSS for both. **Acceptance:** branch saved/s is ≥ 95% of main's. If not, profile (`cargo build --profile profiling`) and fix before continuing.
- [x] **Step 2: Retention run.** Run `DURATION=600 RETENTION_INTERVAL=60 CHECKS=10000 bench/run.sh plain` on a DB pre-filled to more than 100 pings per check (add a `PREFILL=1` mode to the script that runs a short warm-up first). Record saved/s over the whole run and during retention passes.
- [x] **Step 3: Measure the `checks` rewrite hypothesis (arch M6).** Record the WAL growth per batch (WAL size before and after a batch, from `ferroping_db_wal_size_bytes`) at 100k checks. Write down the number and whether it is the next bottleneck; any fix is v0.2 work.
- [x] **Step 4: Write everything into `bench/RESULTS.md`, including the regressions found and fixed, and commit.** `bench: measure the hardened build, retention under load, and WAL per batch`

### Task 35: Final review and release readiness

- [x] **Step 1: Run the gate on a clean checkout:** `SQLX_OFFLINE=true cargo test --all-features`, both clippy runs, and `cargo +1.94 check --locked --all-features --all-targets`.
- [x] **Step 2: Rerun the four review agents** (`.claude/agents/*.md`) on the branch and confirm that each original finding is fixed or explicitly deferred in `CHANGELOG.md` under "Known limitations".
- [x] **Step 3: Open a PR into `main` with the findings map as its checklist.** Merging and tagging `v0.1.0` are the owner's decisions.
