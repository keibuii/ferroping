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
                 │  Registry   │◀──│ api::v1::checks services │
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
                                              │ a flip commits at once        │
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
   Retention: every 5 min, trims old pings/flips of checks that changed.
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
   (`state.rs`): status, last ping, run duration, next deadline. From this
   moment the status is correct, even before anything is on disk.
4. **Hand off.** The handler sends a `WriteEvent` (the ping record, a snapshot of
   the check, and a flip if the status changed) and answers `200 OK`.
5. **Write.** The writer (`writer.rs`) commits up to 5 000 events per
   transaction, or every 150 ms. A flip forces an immediate commit. Each flip and
   its outbox rows go in the same transaction, so an alert can never be "decided
   but not queued" once committed.
6. **Notify.** After a commit that created outbox rows, the writer wakes the
   dispatcher (`notify/dispatcher.rs`). It sends due rows and retries failures
   with exponential backoff.

### The scheduler

`scheduler.rs` keeps a min-heap of `(deadline, check)` and, per check, the
deadline currently in force. It sleeps until the earliest deadline, re-checks
that check in the registry, and emits a `down` flip through the same writer
channel. When a ping moves a deadline, a new entry is pushed and the old one is
skipped when it comes out, because its time no longer matches the check's
current deadline ("lazy invalidation").

### Storage

`db/` holds the SQL. Pings are written through two tables:

- **`pings_new`** is where the writer appends. It stays small.
- **`pings_main`** holds everything older.

Every 10 batches the writer moves staged rows into `pings_main` in one sorted
statement. This matters because with many checks, appending each ping straight
into the big `(check_seq, id)` index would touch a random page per ping (see
`bench/RESULTS.md`). Readers use the `pings` view over both tables.

### Listeners

`server.rs` supports plain TCP, Unix sockets, TLS from files and ACME
(Let's Encrypt, TLS-ALPN-01). The TLS modes use its own accept loop on
`tokio-rustls`. TLS code is behind the default `tls` Cargo feature.

## Design decisions worth knowing

These are the main ones. The full list, with reasons, is in
`docs/superpowers/specs/2026-12-02-ferroping-v0.1-design.md`.

- **All checks live in memory.** Pings never wait for the database, and status
  is decided in memory. The cost is ~500–600 bytes of RAM per check.
- **One writer.** Only the writer writes pings, flips and runtime state. SQLite
  allows one writer at a time anyway, and batching is what makes it fast.
- **A durable outbox instead of an in-memory notification queue.** A restart
  or an outage of Telegram does not lose alerts.
- **Failed batches are retried, not dropped.** Pings get `503` and `/healthz`
  fails until the disk works again.
