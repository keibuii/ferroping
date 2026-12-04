# Architecture

ferroping is one process: an HTTP server plus a few background tasks, sharing
an in-memory registry of checks and one SQLite file.

## Data flow

```text
                 ┌──────────────── HTTP (axum) ────────────────┐
  job ──ping──▶  │ /ping/{key}       /api/v1/*      dashboard  │
                 └─────┬─────────────────┬──────────────┬──────┘
                       │ 1. look up      │ config       │ reads
                       ▼                 ▼ changes      ▼
                 ┌─────────────┐   ┌──────────────────────────┐
                 │  Registry   │◀──│ service::checks/channels │
                 │ (DashMap of │   └──────────────────────────┘
                 │  checks)    │
                 └──┬───────▲──┘
     2. new state,  │       │ deadline passed?
        deadline    │       │
                    ▼       │
              ┌───────────────┐    3. WriteEvent      ┌──────────────────┐
              │   Scheduler   │ ───(flip)───────────▶ │                  │
              │ (min-heap of  │                       │  bounded channel │
              │  deadlines)   │   ping handler ─────▶ │  (503 when full) │
              └───────────────┘   (ping + maybe flip) └────────┬─────────┘
                                                               ▼
                                              ┌───────────────────────────────┐
                                              │ Writer (own thread)           │
                                              │ batches ≤5 000 events/150 ms; │
                                              │ a flip forces a commit        │
                                              └───────┬───────────────────────┘
                                                      ▼ one transaction
   ┌──────────────────────────── SQLite (WAL) ──────────────────────────────┐
   │ checks │ pings_new ─merge─▶ pings_main │ flips + outbox (same tx) │ …  │
   └──────────────────────────────────────────────────┬─────────────────────┘
                                                      │ wake after commit
                                                      ▼
                                              ┌──────────────────┐
                                              │ Dispatcher       │──▶ Telegram, Slack,
                                              │ sends due outbox │    Discord, webhook
                                              │ rows, retries    │
                                              └──────────────────┘
   Retention: every 5 min, trims old flips of checks with new flips, drops
   sent/failed outbox rows older than 7 days and old login-limiter entries.
```

### The hot path, step by step

1. **Lookup.** `http/ping.rs` looks up the secret ping key in the in-memory
   `Registry`'s `ping_key → id` index. An unknown key is answered `404` without
   touching the database. From here on the check is addressed by its public id.
2. **Reserve a slot.** The handler reserves a slot in the writer's bounded
   channel and charges the ping body's bytes against `writer_queue_bytes`
   (`Metrics::queued_bytes`, one atomic add; the writer subtracts them when it
   takes the event off the channel). If the channel is full or the byte budget
   is exceeded, it answers `503 Retry-After: 1`. Load is shed instead of using
   unbounded memory.
3. **Apply in memory.** The handler applies the ping to the check in memory
   (`domain/state.rs`): status, last ping, run duration, next deadline. The ping's time
   is read under the check's lock, so `last_ping_at` never goes backwards. From this
   moment the status is correct, even before anything is on disk.
4. **Hand off.** The handler sends a `WriteEvent` (the ping record, a snapshot of
   the check, and a flip if the status changed) and answers `200 OK`.
5. **Write.** The writer (`tasks/writer/`) commits up to 5 000 events per
   transaction, or every 150 ms. A flip forces a commit of the current batch
   instead of waiting for the timer; if a merge of staged pings is already
   running, the commit waits for it (about 0.5 s at full load). Each flip and
   its outbox rows go in the same transaction, so a committed flip always has
   its alerts queued. A batch with a flip also commits with `synchronous = FULL`,
   so it survives power loss.
6. **Notify.** After a commit that created outbox rows, the writer wakes the
   dispatcher (`notify/dispatcher.rs`). It sends due rows (rows of one channel one
   at a time, different channels in parallel) and retries failures with exponential backoff (10 s growing to
   1 h) for up to 30 attempts, about 25 hours, before marking the row `failed`.
   A `429` waits for `Retry-After` and does not count as an attempt.

### The scheduler

`tasks/scheduler.rs` keeps a min-heap of `(deadline, check)` and, per check, the
deadline currently in force. It sleeps until the earliest deadline, re-checks
that check in the registry, and emits a `down` flip through the same writer
channel. When a ping moves a deadline, a new entry is pushed and the old one is
skipped when it comes out, because its time no longer matches the check's
current deadline ("lazy invalidation"; there is no generation number). Other
code tells the scheduler about new or earlier deadlines through an unbounded
mailbox channel.

After ferroping itself was impaired (a failing database, a queue that answered
`503`, a restart, a wall-clock jump the scheduler notices), pings may have been
missed through no fault of the jobs. A due check is then held back for up to one
grace period before it flips.

### Storage

`db/` holds the SQL. Pings are written through two tables:

- **`pings_new`** is where the writer appends. It stays small.
- **`pings_main`** holds everything older.

Each ping carries a per-check number `n` (the check's `n_pings` right after the ping).
`pings_main` has a unique index on `(check_seq, n)`.

Every 10 batches, and at shutdown, the writer merges the staged rows into
`pings_main` in one transaction. The same merge trims history: for each check it
deletes the stored rows older than the newest `pings_kept_per_check` pings and then
copies in the staged ones, in sorted order, in groups of 1000 checks (the delete loads
the pages the insert needs next). A staged ping whose `(check_seq, n)` already exists
replaces the stored one and is counted in `ferroping_ping_number_conflicts_total`.
Retention no longer touches pings. This matters because with many checks, appending each
ping straight into the big `(check_seq, n)` index would touch a random page per ping
(see `bench/RESULTS.md`). Readers use the `pings` view over both tables.

A check that gets no more pings is not trimmed (for example after lowering
`pings_kept_per_check`) until its next ping.

### Shutdown

Shutdown sets a drain flag. The writer stops waiting for new events, closes its
channel and keeps calling `recv` until it returns `None`. That makes sure a ping
handler that had already reserved a slot (and answered `200`) still gets its
event written. Then it merges the staged pings and closes its connection.

### Listeners

`http/server.rs` supports plain TCP, Unix sockets, TLS from files and ACME
(Let's Encrypt, TLS-ALPN-01). Every mode, and the optional HTTP → HTTPS
redirect listener, runs on one hand-written accept loop (`serve_listener`,
hyper-util): a 10 s header read timeout, a cap on open connections
(`max_connections`) and a bounded shutdown drain. The TLS modes add a
`tokio-rustls` handshake in front of it. TLS code is behind the default `tls`
Cargo feature. The request bodies read before authentication (pings, the login
form) have their own 10 s deadline (`http::read_body`).

## Design decisions worth knowing

These are the main ones. The full list, with reasons, is in
`docs/superpowers/specs/2026-12-02-ferroping-v0.1-design.md`.

- **All checks live in memory.** Pings never wait for the database, and status
  is decided in memory. The cost is ~500–600 bytes of RAM per check.
- **One writer.** Only the writer writes pings, flips and runtime state. SQLite
  allows one writer at a time anyway, and batching is what makes it fast.
- **A durable outbox instead of an in-memory notification queue.** A restart
  or an outage of Telegram does not lose alerts.
- **Failed batches are retried, not dropped.** Pings get `503` and `/readyz`
  fails until the disk works again. The writer replaces its dedicated database
  connection after repeated failures. Only a shutdown that cannot write for 8 s
  gives up on the batch it holds.
