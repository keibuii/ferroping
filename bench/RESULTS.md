# Benchmark results

Measured on 2026-12-02 with `bench/run.sh` (ferroping v0.1.0 at the commit that adds this file).

## Setup

| | |
|---|---|
| Host | Apple M1, 8 cores, 16 GB RAM, macOS 27.2 |
| Docker | Docker Engine 29.5.2; Linux VM (aarch64) with **2 CPUs, 2 GB RAM** |
| ferroping container | pinned to CPU 0 (`--cpuset-cpus=0 --cpus=1`), `--memory=1g`, image built from `Dockerfile` |
| Load generator | `bench/loadgen`, pinned to CPU 1, 64 keep-alive HTTP/1.1 connections |
| Caddy scenario | Caddy 2.11.9 with `tls internal`, pinned to **the same CPU 0** as ferroping |
| Workload | `GET /ping/<uuid>` round-robin over every check, 30 s per run |
| Config | defaults (`sqlite_cache_mb = 16`, writer queue 100 000, batches up to 5 000) |

**Read these numbers with care.** This is a CPU-limited container on a laptop, not a real
1 vCPU VPS: an M1 core is faster than a typical cloud vCPU, and the disk is the Mac's SSD
behind Docker's VM. The plan called for `--memory=4g`, but this Docker VM only has 2 GB,
so the limit was set to 1 GB. ferroping never came close to it.

Round-robin over every check is the **worst case** for the database. Every ping lands on a
different check, so each one updates a different page of the per-check index. Real traffic,
where most checks ping once a minute or less, is much kinder.

### Two throughput numbers

- **2xx/s**: pings the HTTP layer accepted. An accepted ping is already applied in memory:
  status, deadlines and alerts are correct from that moment.
- **saved/s**: rows committed to SQLite during the run, from `/metrics`. This is the
  sustainable rate. If 2xx/s is higher, the difference is building up in the write queue.
  When the queue is full, ferroping answers `503 Retry-After: 1` instead of growing memory.

The script fails a run if `ferroping_writer_errors_total` is not 0.

## Results

### 100 000 checks, overload (no rate limit)

The load generator sends as fast as it can, so most requests are answered with a fast 503.

| Scenario | req/s | 2xx/s | **saved/s** | p50 | p99 | ferroping CPU |
|---|---|---|---|---|---|---|
| Plain HTTP | 68 600 | 19 700 | **16 700** | 0.50 ms | 3.7 ms | 96 % |
| TLS (cert files) | 62 400 | 18 300 | **15 200** | 0.58 ms | 3.9 ms | 98 % |
| Behind Caddy (same CPU) | 8 200 | 8 200 | **8 100** | 6.7 ms | 21.6 ms | 39 % (Caddy 60 %) |

### 100 000 checks, paced

With staged ping writes (see "What changed" below):

| Plain HTTP, paced at | 2xx/s | 503s | **saved/s** | p99 | ferroping CPU |
|---|---|---|---|---|---|
| 20 000/s | 20 000 | 0 | **19 900** | 2.94 ms | 83 % |
| 25 000/s | 25 000 | 0 | **23 500** | 2.97 ms | 90 % |
| 30 000/s | 25 300 | 142 000 | **22 200** | 3.15 ms | 92 % |

Before staging, the same 20 000/s run saved only 17 300–17 800/s at 68 % CPU: SQLite's
random index writes were the limit. Now the ceiling is about 23k/s and the CPU is the
limit. The overload runs above were not improved by staging (16 500/s), because there the
CPU is busy answering ~45 000 rejected requests per second.

TLS paced at 20 000/s (before staging): 17 900 2xx/s, 14 800 saved/s.

### 10 000 checks, overload

| Scenario | req/s | 2xx/s | **saved/s** | p50 | p99 |
|---|---|---|---|---|---|
| Plain HTTP | 67 100 | 35 800 | **32 600** | 0.56 ms | 3.9 ms |

### Memory

RSS is the ferroping process alone. Docker's "cgroup" figure also counts the kernel's cache
of the database file, and is shown in the raw output.

| Checks | Idle RSS | RSS under load |
|---|---|---|
| 10 000 | 14.9 MB | 82 MB |
| 100 000 | 66–93 MB | 113–155 MB |

Every check lives in memory, at about 500–600 bytes each. On top of that comes SQLite's page
cache (up to `sqlite_cache_mb` per connection, once warm). Under overload, the full 100 000-event
write queue adds ~40 MB. The Docker image is 18.6 MB.

## Against the design targets

| Target (design §8) | Result |
|---|---|
| ≥ 20k pings/s plain HTTP, 1 CPU | **Met**: 32.6k/s saved with 10k checks; 23.5k/s sustained with 100k checks hit round-robin. |
| Idle RSS < 30 MB | **Met with 10k checks** (14.9 MB). Not met with 100k checks (~66 MB): the registry keeps every check in RAM. |
| 100k checks in memory | **Met**: 100k checks load, work, and survive restarts. |

**What these numbers leave out.** Retention (trimming old pings, flips and outbox rows) did not
run during a measured window: a run lasts 30 s and `retention_interval_secs` defaults to 300,
so no trim pass competed with the writer. In a long-running deployment a pass does work
every interval (short transactions of 200 checks each), and the sustained rates above
are not measured with it. The same goes for notification delivery: no check has channels
in the benchmark, so the outbox stays empty.

## What changed while benchmarking

The first run (per-row SQL) gave about 15k 2xx/s with 100k checks in Docker. Profiling
found three problems in the writer:

1. **One statement per ping.** sqlx runs SQLite on its own thread, so each statement is a
   round trip between threads. Pings and snapshots are now written with multi-row
   statements, 500 rows each.
2. **36-byte UUID text in the hottest index.** Pings now reference their check by an
   integer `seq`. In an isolated test with 100k checks and 1.8M stored pings, the writer went
   from 6 200 to 9 700 events/s (2 MB cache) and to 14 100 events/s (16 MB cache). The
   database file halved in size.
3. **A starved writer.** With 1 CPU, tokio runs a single worker thread, and the writer's
   ~20 awaits per batch waited behind thousands of HTTP tasks. The writer now has its own
   thread.

4. **Random index writes.** Even with an integer key, 100k checks pinged in turn put
   every ping on a different page of the `(check_seq, id)` index. The writer now appends
   to a small staging table (`pings_new`) and moves rows into the big one (`pings_main`)
   every 10 batches with one sorted `INSERT … SELECT … ORDER BY check_seq, id`, so each
   index page is written about once per merge. Pages are 16 KiB instead of 4 KiB. Readers
   use the `pings` view over both tables. A micro-benchmark of this write pattern went from
   23k to 195k events/s; in the container the sustained rate went from ~17.5k to ~23.5k/s,
   where the CPU becomes the limit.

A mid-way run reported ~50k 2xx/s, but every write was failing. SQLite could not find a
temp directory in the `scratch` image (`SQLITE_IOERR_GETTEMPPATH`), and `/healthz` still
said "ok". Three fixes followed:
- ferroping now sets `temp_store = MEMORY`;
- `/healthz` returns 503 while writes fail;
- this script refuses to report numbers when `ferroping_writer_errors_total` is not 0.

### Pending re-measurement (pre-release hardening)

- **Ping key lookup.** A ping now arrives with the check's secret `ping_key`, not its
  public `id`, so the hot path looks up `ping_key → id` in an in-memory `DashMap` first. That lookup
  replaces the old "does the check exist" test, so the number of map lookups per ping is
  unchanged. No database work was added. The numbers above predate this;
  the final pre-release run re-measures. `loadgen setup` now writes ping keys to
  `ids.txt`, so an `ids.txt` from an older run must be regenerated.
- **503 path stores one atomic (2026-12-03).** When the writer queue is full, the ping
  handler now also records the time in `Metrics::impaired_at_ms` (one relaxed
  `fetch_max`, plus a clock read) so DOWN flips are held for one grace period. Accepted
  pings are unchanged. Not benchmarked yet; the final pre-release run covers it.

## Reproduce

```sh
bench/run.sh                         # 100k checks, all three scenarios, overload
RATE=20000 bench/run.sh plain tls    # paced
CHECKS=10000 bench/run.sh plain      # fewer checks (recreates the data volume)
```

The script needs Docker with at least 2 CPUs. `CONCURRENCY`, `DURATION`, `MEMORY`,
`SERVER_CPU`, `LOADGEN_CPU` and `CADDY_IMAGE` can be overridden. Raw output goes to `bench/out/`.

## Tried and not kept

- **Writer on rusqlite instead of sqlx.** A synchronous rusqlite connection on the writer
  thread, with prepared statements and no thread hop per statement. It saved 16.0k/s under
  overload (vs 16.7k) and 19.1k/s paced at 20k (vs 17.3k, measured on a smaller database).
  That is under the 25% gain we required before adding a second SQLite library, so the
  writer stays on sqlx.
- **Merging staged pings in slices.** Moving staged rows in transactions of ~5 000 rows,
  one check range each, would cap how long a merge holds SQLite's write lock (~50 ms
  instead of ~0.5 s). But staged rows are stored in arrival order, so deleting one check
  range touches almost every page of `pings_new`, and ten slices rewrite it ten times.
  Paced at 25 000/s this saved 18 100–18 600/s instead of 23 500/s, so the merge stays
  one transaction. (A first attempt was also quadratic: `?2 IS NULL OR check_seq < ?2`
  let SQLite use only the lower bound of the index.)
- **Swapping the storage engine.** A micro-benchmark of the same write pattern (100k checks,
  random keys, 5 000-event batches), measured outside ferroping on the Mac's SSD:

  | Engine | events/s (no fsync) | with fsync per batch |
  |---|---|---|
  | SQLite (this schema, rusqlite) | 21 000 | 19 900 |
  | fjall (LSM, pure Rust) | 248 000 | 237 000 |
  | LMDB (heed) | 115 000 | 24 100 |
  | redb | 32 700 | 15 500 |

  An LSM engine such as fjall removes the random-page-write limit. It would come at the cost of a second
  store whose writes are not atomic with SQLite's, losing one-transaction flips and alerts.
  It is the candidate if real deployments ever need more than ~15k pings/s sustained.

## 2026-12-03: writer queue bounded by bytes (not yet benchmarked)

The accepted ping path gained one relaxed atomic `fetch_add` (body bytes against
`writer_queue_bytes`), and the writer one saturating compare-exchange loop per event taken off the
channel. Not benchmarked yet; the final run is a later task of the hardening plan.

## 2026-12-03: ping time read under the check lock (not yet benchmarked)

The clock read for a ping moved inside the per-check lock (`Registry::apply_ping_then` takes a
`now` closure), so `last_ping_at` cannot go backwards when two pings race. Same number of clock
reads and locks as before; not benchmarked separately.

## 2026-12-03: writer on its own connection; checkpoint on shutdown (not yet benchmarked)

The writer now checks one connection out of the pool at start and keeps it (the pool grew
from 8 to 9 so the other users still share 8). Batches no longer pay a pool `acquire` each,
and the per-batch `PRAGMA synchronous` toggle stays on that connection. `merge_staged` runs
on the same connection. `connect_tuned` sets `journal_size_limit = 64 MiB`; shutdown runs
`wal_checkpoint(TRUNCATE)` and closes the pool (off the hot path). Not benchmarked
separately; the final run is a later task of the hardening plan.
