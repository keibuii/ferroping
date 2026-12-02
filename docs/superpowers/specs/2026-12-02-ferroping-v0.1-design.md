# ferroping v0.1 — Design

Date: 2026-12-02
Status: approved 2026-12-02. Sections marked *(Updated pre-release)* were revised on 2026-12-03 to match the code after the pre-release hardening work; where this text and the code differ, the code and `docs/architecture.md` win.

## 1. Intent and why

ferroping is an open-source, self-hosted **push-based heartbeat monitor** (dead man's switch), in the spirit of healthchecks.io. Servers, cron jobs and scripts call a secret URL ("ping") when they run; if a ping does not arrive on schedule, ferroping marks the check down and sends a notification.

Why it exists:

- The owner wants a **lightweight** monitor that runs comfortably on a **1 vCPU / 4 GB RAM** server and **handles high load** (many checks, many pings per second).
- Healthchecks (the reference project) is Python/Django + Postgres and noticeably heavier.
- The owner is using the project to **learn Rust**. Immediate priority is a clean, "standard" open-source project published on GitHub; the owner will read the code afterwards. So the code must be idiomatic, well-structured, and commented so it is readable as learning material.

Success for v0.1: a public GitHub repo `ferroping` that someone can `docker run`, point their cron jobs at, and get alerts — with CI green, a release binary, and published benchmark numbers.

## 2. Goals

1. Healthchecks-compatible ping API so existing scripts/integrations work by changing only the host.
2. Period+grace and cron-expression (with timezone) schedules.
3. High-throughput ping path: ping handling never waits on a database write.
4. Notifications on down / up transitions via Webhook, Telegram, Slack, Discord.
5. REST API to manage checks and channels.
6. Minimal web dashboard to view and manage checks.
7. Single static binary, SQLite storage, small Docker image (amd64 + arm64).
8. Standard OSS repo hygiene: README (English + Vietnamese), license, CI, release pipeline, contributing guide, changelog, benchmark script and results.

## 3. Non-goals (v0.1)

- Multi-user accounts, teams, projects, permissions (single admin).
- Email, Zalo, PagerDuty, SMS channels.
- Metric payloads in heartbeats, threshold rules, anomaly detection on duration.
- Fleet/group aggregation, active probing when a heartbeat is missed.
- Postgres or any storage other than SQLite.
- High availability / clustering.
- Ping by email, slug-based ping URLs (`/ping/<ping_key>/<slug>`), status pages, badges.

These are candidates for later versions; the design should not block them (e.g. notifier is a trait, storage is behind a module boundary).

## 4. Anti-goals (failure even if it "works")

- A ping request performs a synchronous database write.
- Idle memory well above ~30 MB, or a Docker image above ~30 MB.
- Ping URL format diverges from Healthchecks for the supported endpoints.
- Code that is clever but unreadable — this is also learning material.
- Silent alert loss: a down transition that never produces a notification attempt (dropping old ping *logs* is acceptable; dropping *state transitions* is not).

## 5. Constraints

- Language: **Rust** (stable, edition 2024). Owner decision.
- Target host: 1 vCPU, 4 GB RAM.
- Storage: SQLite in WAL mode, single file.
- Must build without system dependencies for linux amd64/arm64 (musl static).
- Repo to be published publicly at `github.com/KeiBuii/ferroping` — creation/push requires the owner's explicit go-ahead at that moment.

## 6. Approaches considered

| Approach | Trade-off | Decision |
|---|---|---|
| **A. Rust, single process, in-memory hot state + batched SQLite writes** | Highest throughput and lowest memory; slightly more complex (state in two places, small window of unflushed pings on crash) | **Chosen** |
| B. Rust, every ping written directly to SQLite | Simplest code; throughput capped at a few thousand pings/s by SQLite write lock | Rejected — conflicts with high-load goal |
| C. Go, same architecture as A | Faster to write, `shoutrrr` gives notifiers for free | Rejected — owner chose Rust to learn it |

Name `ferroping` (ferrum/iron → rust, + ping) chosen by owner after checking GitHub/crates.io/Docker Hub for collisions (none found).

## 7. Design

### 7.1 Process architecture

One binary, one process, several tokio tasks:

```
HTTP server (axum)
 ├─ /ping/...            ping ingestion (hot path)
 ├─ /api/v1/...          REST management API (API key)
 ├─ /  (dashboard)       server-rendered HTML + HTMX (session login)
 ├─ /livez, /readyz      liveness and readiness (/healthz is an alias of /readyz)
 └─ /metrics             Prometheus text metrics
Writer task              drains ping-event channel, batches into SQLite transactions
Scheduler task           min-heap of deadlines → marks checks down
Dispatcher task          delivers the durable outbox to channels with retry
Retention task           periodically trims old pings, flips and finished outbox rows
```

*(Updated pre-release.)* The writer does not share the HTTP runtime: under a multi-thread runtime it runs on its own OS thread with a `current_thread` runtime, and it keeps one dedicated database connection. On a shared runtime every SQLite wake-up queued behind thousands of HTTP tasks and starved the writer under load.

### 7.2 Data model (SQLite)

*(Updated pre-release; `migrations/0001_init.sql` is the exact schema.)*

- `checks`: `seq` (integer, AUTOINCREMENT, never reused; the key that `pings` uses), `id` (UUID, public: API, dashboard URLs, alerts), `ping_key` (UUID, secret: the only thing in `/ping/{key}`), `name`, `description`, `tags`, `schedule_kind` (`period` | `cron`), `period_secs`, `cron_expr`, `timezone`, `grace_secs`, `status` (`new` | `up` | `down` | `paused`), `last_ping_at`, `last_start_at`, `last_start_rid`, `last_duration_ms`, `n_pings`, `created_at`, `updated_at`.
- `pings`: stored in two tables, `pings_new` (where the writer appends) and `pings_main` (everything older; the writer merges staged rows into it in sorted bulk), both indexed on `(check_seq, id)` and read through the `pings` view. Columns: `id`, `check_seq`, `kind` (`success` | `start` | `fail` | `log` | `exit_code`), `exit_code`, `rid`, `received_at`, `method`, `remote_addr`, `user_agent`, `body` (truncated, default limit 10 KB), `duration_ms`.
- `flips`: `id`, `check_id`, `from_status`, `to_status`, `at`, `reason` — the history of state transitions.
- `channels`: `id`, `name`, `kind` (`webhook` | `telegram` | `slack` | `discord`), `config` (JSON), `created_at`.
- `check_channels`: many-to-many link.
- `outbox`: see 7.5.1.
- `settings`: small server-wide key/value pairs (the dashboard session epoch). Dashboard login uses an encrypted cookie, not a table.

Migrations managed by `sqlx` migrations, embedded in the binary and applied on start.

### 7.3 Ping API (Healthchecks-compatible subset)

Accept GET, HEAD and POST on:

| Endpoint | Meaning |
|---|---|
| `/ping/{key}` | success |
| `/ping/{key}/start` | job started (enables duration measurement) |
| `/ping/{key}/fail` | explicit failure → down immediately |
| `/ping/{key}/log` | log only, no state change |
| `/ping/{key}/{exit_code}` (0–255) | 0 = success, non-zero = fail |

(`{key}` is the check's `ping_key`, see 7.2.)

- Query param `rid` (run id) pairs a start with its completion for concurrent runs, as in Healthchecks.
- Response: `200` with body `OK`; unknown key → `404` with body `not found` (same as Healthchecks).
- Request body (POST) is stored, truncated to the configured limit.
- Paused checks: a ping resumes them (Healthchecks behaviour).

### 7.4 Status semantics

Follow Healthchecks:

- `new` → `up` on first success ping.
- **Period**: down when `now > last_ping_at + period + grace`.
- **Cron**: compute the next expected run after `last_ping_at` in the check's timezone; down when `now > expected + grace`.
- `start` without completion: down when `now > last_start_at + grace` (as Healthchecks does). Duration = completion time − matching start (matched by `rid` when given).
- `fail` / non-zero exit code → down immediately.
- Each `up`↔`down` transition writes a `flips` row and enqueues a notification. Repeated pings in the same state do not notify.

### 7.5 High-load hot path

- All checks are loaded into memory at startup: a concurrent map `ping key → check` (the registry also indexes by public id) (e.g. `DashMap`, or sharded `RwLock<HashMap>`; builder's choice, document why).
- A ping handler: look up the ping key in memory (no DB on miss → 404), update in-memory state, compute the new deadline, push a `PingEvent` into a bounded channel, return.
- **Writer task** drains the channel and commits in batches (flush every ~100–200 ms or when ~5 000 events accumulate, configurable). Within a batch, `checks` row updates are coalesced to one per check.
- If the channel is full, the handler returns `503` with `Retry-After` rather than blocking unboundedly. Builder chooses default capacity.
- Status transitions (flips) produced by the ping path or the scheduler are sent to the writer on the same channel but **force a commit of the batch being built** (no wait for the flush timer). *(Updated pre-release.)* If a merge of staged pings is already running, the commit waits for it (about 0.5 s at full load). Transitions are rare compared to pings, so this costs little.
- The queue is bounded by event count and also by body bytes (`writer_queue_bytes`), so large bodies cannot use unbounded memory. Either limit full gives `503`.
- Accepted trade-off: on a crash, up to one flush interval of ping logs may be lost. In-memory status is rebuilt from the DB on restart. Documented in README.

### 7.5.1 Durable notification outbox (Claude's call)

To honour the "no silent alert loss" anti-goal across crashes:

- In the same transaction that writes a `flips` row and updates `checks.status`, the writer inserts one `outbox` row per linked channel: `id`, `flip_id`, `channel_id`, `state` (`pending` | `sent` | `failed`), `attempts`, `next_attempt_at`, `last_error`.
- The notifier works from the `outbox` table, not from an unbounded in-memory queue: after each commit the writer wakes the notifier (e.g. `Notify`), and the notifier sends due `pending` rows, updating `attempts` / `next_attempt_at` with exponential backoff. After the final attempt the row becomes `failed`, is logged and counted in `/metrics` — that counts as "attempted". *(Updated pre-release: the retry policy is in 7.7.)*
- On startup, `pending` rows are resent. A full notifier is therefore never a reason to drop a transition.
- Remaining window: a transition decided in memory but not yet committed can be lost on a hard crash. Normally that is a few ms (transitions force a flush); under heavy load a flip can wait behind up to `writer_queue_capacity` queued events (seconds). On restart, the scheduler re-evaluates deadlines from the DB, so missed-deadline downs are rediscovered; an explicit `fail` ping in that window is the one case that can be lost. Batches that carry a flip commit with `synchronous = FULL`, so committed flips and their outbox rows also survive power loss; ping-only batches use `NORMAL` (survive a process crash, may roll back on power loss). Documented in README. *(Updated after the final review.)*

### 7.6 Scheduler

*(Updated pre-release.)*

- Min-heap of `(deadline, check_id)`, plus a map holding the deadline each check is currently scheduled for. When a check's deadline changes, push a new entry; an entry whose time differs from the map's is stale and is skipped when popped (lazy invalidation). There is no generation number.
- Other code sends `(check_id, deadline)` to the scheduler through an unbounded mailbox channel. The task sleeps until the earliest deadline (at most 60 s at a time) and is woken by a message that may make it earlier.
- On startup, every check's deadline is scheduled again. After ferroping itself was impaired (restart, failing writer, `503` burst, a wall-clock jump the scheduler notices), a due check is held for up to one grace period before it flips, so jobs that could not reach ferroping are not reported down.
- Time is accessed through a small clock abstraction so schedule logic is unit-testable with a fake clock.

### 7.7 Notifications

- `Notifier` trait with implementations: Webhook (POST JSON, configurable URL), Telegram (bot token + chat id), Slack (incoming webhook), Discord (webhook).
- Message includes check name, new status, last ping time, and a link to the dashboard if `FERROPING_BASE_URL` is set.
- *(Updated pre-release.)* Delivery is driven by the durable `outbox` table (7.5.1), not a queue. Per-attempt timeout. Retry with exponential backoff: 10 s, 30 s, 90 s, ... capped at 1 h, for at most 30 attempts (about 25 hours), then the row is `failed`. Rows of one channel are sent one at a time and different channels in parallel; a channel that times out or rate-limits is paused so it cannot hold up the others. An HTTP `429` waits for `Retry-After` (at most 1 h) and does not count as an attempt. For one (check, channel) only the oldest pending row is sent, so an Up never overtakes the Down it ends. Target URLs are checked against SSRF rules. A "Test" action in API/dashboard sends a test message.

### 7.8 REST API (`/api/v1`)

Compatibility scope (Claude's call): **only the ping URLs are Healthchecks-compatible.** The REST API is ferroping's own clean design and does not aim to work with Healthchecks' Terraform provider or API clients. To ease migration, `POST /checks` accepts an optional `ping_key` so existing Healthchecks ping UUIDs can be kept. *(Updated pre-release.)* The API id (`id`) and the ping secret (`ping_key`) are separate, so a dashboard link or an alert never leaks the key.

Auth: `Authorization: Bearer <api_key>` (or `X-Api-Key`), key from config.

- `GET/POST /checks`, `GET/PATCH/DELETE /checks/{id}`, `POST /checks/{id}/pause`, `GET /checks/{id}/pings`, `GET /checks/{id}/flips`
- `GET/POST /channels`, `GET/PATCH/DELETE /channels/{id}`, `POST /channels/{id}/test`
- JSON in/out, consistent error shape `{ "error": "...", "code": "..." }`.
- Changes through the API update both DB and in-memory state.

### 7.9 Dashboard

- Server-rendered templates (askama) + HTMX, static assets embedded in the binary. No JS build step.
- Pages: login, check list (status, last ping, next due; auto-refresh), check detail (ping log, flips, ping URL with copy button, example `curl`), create/edit check, channels list/create/test.
- Single admin password from config (store/compare as an argon2 hash or constant-time compare; builder's call). Session via signed cookie.

### 7.9.1 Deployment modes: standalone or behind a reverse proxy

ferroping must work both on its own and behind any reverse proxy (Caddy, nginx, Traefik, Cloudflare Tunnel…). Caddy is only an example.

**Listen / TLS modes** (selected by config):

| Mode | Use when | Config |
|---|---|---|
| Plain HTTP | Behind a proxy that terminates TLS, or local/dev | `FERROPING_LISTEN=127.0.0.1:8000` (default) |
| Unix socket | Behind a proxy on the same host, no open port | `FERROPING_LISTEN=unix:/run/ferroping.sock` |
| TLS from files | Standalone, user supplies cert/key | `FERROPING_TLS_CERT`, `FERROPING_TLS_KEY` |
| Automatic TLS (ACME / Let's Encrypt) | Standalone, public domain, zero manual certs | `FERROPING_ACME_DOMAINS`, `FERROPING_ACME_EMAIL`; certs cached under the data dir |

- TLS uses `rustls` (pure Rust, no OpenSSL). ACME via a rustls-based ACME crate using the TLS-ALPN-01 challenge on port 443 (builder picks the crate). When TLS is on, an optional plain-HTTP listener on :80 redirects to HTTPS.
- Binding to 80/443 as non-root needs `CAP_NET_BIND_SERVICE`; documented for systemd and Docker.
- TLS support is behind a default-on cargo feature so a proxy-only build can drop it (builder's call on feature names).

**Proxy-awareness:**

- `FERROPING_TRUSTED_PROXIES` (list of IPs/CIDRs, default empty). Only requests from these peers may set the client IP via `X-Forwarded-For` / `Forwarded`; otherwise the socket peer address is used. Prevents IP spoofing of the stored `remote_addr` and any per-IP limits.
- Public URLs (ping URLs in the dashboard, links in notifications) come from `FERROPING_BASE_URL`, never from the listen address.
- Session cookies are `HttpOnly`, `SameSite=Lax`, and `Secure` when `BASE_URL` is https.
- The ping key is a secret: ferroping's own logs mask it (e.g. first 8 chars). Docs warn that proxy access logs record full ping URLs and show how to disable/filter them.

**Docs/examples:** `examples/` contains a standalone systemd unit (ACME mode), a `docker-compose.yml` standalone, and reverse-proxy configs for Caddy and nginx. Benchmarks report both direct (plain HTTP), standalone TLS, and behind-proxy numbers.

### 7.10 Configuration

Environment variables `FERROPING_*`, optionally overridden by a `ferroping.toml` path passed with `--config`. Includes: listen address, database path, base URL, admin password, API key, ping body limit, batch size/interval, retention (pings kept per check, default 100), log level/format.

### 7.11 Observability

- Structured logs via `tracing` (pretty in dev, JSON optional).
- `/metrics`: pings received (by kind), unknown-key pings, checks by status, writer batch size/latency, notification successes/failures, queue depths.

### 7.12 Packaging and repo

- Cargo workspace or single crate — builder's call; keep it simple (single crate with clear modules is fine).
- Dockerfile: multi-stage, musl static binary, final image `scratch` or distroless, runs as non-root, data volume `/data`.
- GitHub Actions: CI on push/PR (fmt, clippy `-D warnings`, test, build); release workflow on tag → binaries for linux amd64/arm64 (static musl), multi-arch image to GHCR. *(Updated pre-release: there are no macOS builds.)*
- License: **dual MIT OR Apache-2.0** (Rust ecosystem convention) — Claude's call, owner can override.
- Files: `README.md` (English), `README.vi.md` (Vietnamese), `LICENSE-MIT`, `LICENSE-APACHE`, `CONTRIBUTING.md`, `CHANGELOG.md`, `SECURITY.md`, issue/PR templates, `docker-compose.yml`, `examples/` (cron, systemd timer, shell wrapper).
- `bench/`: script using `oha` (or similar) to load the ping endpoint; README reports results on a 1 vCPU box. Target to verify, not promise: idle RSS < 30 MB, ≥ 20k pings/s plain HTTP on 1 vCPU, 100k checks in memory.

### 7.13 Code quality for learning

- Module-level doc comments explain *what* the module does and *which Rust concepts* it shows (ownership of state, `Arc`, channels, traits, error handling).
- Errors: `thiserror` for library-style errors, `anyhow` only at the binary edge.
- Tests: unit tests for schedule/status logic (fake clock), integration tests for ping API and REST API against a temp SQLite database.

## 8. Left to the builder

- Exact crate choices where several fit (DashMap vs sharded lock, askama vs maud, cron crate), with a one-line rationale in code or docs.
- Default numbers (channel capacity, batch size, retention) within the ranges above.
- Internal module layout.
- Session mechanism details.
