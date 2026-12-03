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

These items and the three "not yet benchmarked" entries at the end of this file were
measured together by the pre-release run: see
"2026-12-03: pre-release run (hardened build)" below.

## Reproduce

```sh
bench/run.sh                         # 100k checks, all three scenarios, overload
RATE=20000 bench/run.sh plain tls    # paced
CHECKS=10000 bench/run.sh plain      # fewer checks (recreates the data volume)
```

The script needs Docker with at least 2 CPUs. `CONCURRENCY`, `DURATION`, `MEMORY`,
`SERVER_CPU`, `LOADGEN_CPU` and `CADDY_IMAGE` can be overridden. Raw output goes to `bench/out/`.

Every invocation starts from an empty data volume and fresh checks. `bench/out/meta.txt`
records the commit, uncommitted files, both image ids and the settings. More variables:

```sh
PREFILL=1 DURATION=600 RETENTION_INTERVAL=60 CHECKS=10000 SAMPLE_SECS=2 bench/run.sh plain
RATE=20000 SAMPLE_SECS=0.25 SHUFFLE=1 bench/run.sh plain
```

- `PREFILL=1` warms up (retention off) until the DB holds `PREFILL_PINGS` (120) pings per check.
- `RETENTION_INTERVAL` sets `retention_interval_secs` and logs each pass.
- `SAMPLE_SECS` samples `/metrics` into `bench/out/<scenario>.samples`.
- `SHUFFLE=1` pings the checks in random order.
- `METRICS_TOKEN` is passed to the server and used for scrapes.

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

## 2026-12-03: pre-release run (hardened build)

Branch `fix/review-findings` at `3534450` (plus the `bench/run.sh` changes committed with
this section) against `main` at `7d4c79b`. Same host and Docker layout as above, but Docker
now runs in a Colima VM (2 CPUs, 2 GiB). Both sides were built from their own `Dockerfile`
(main: `rust:1-alpine`; branch: `rust:1.94-alpine3.22`, pinned) and driven by the same
`bench/run.sh`. All runs: 100 000 checks, overload (`RATE=0`), 30 s, fresh volume.

**Absolute numbers today are about half of the 2026-12-02 table** (main: 8 000–9 200 saved/s
here against 16 700 then), on both sides. That is the host, not the code, so only compare
numbers measured in the same session.

### Host noise

The first comparison ran while another process on the Mac (a TypeScript type-check loop
of an unrelated project) kept the 1-minute load at 5–10. Inside the VM, throughput then
swung by about ±30% between runs of the same build, so those runs are kept only as a
record. The acceptance numbers below were taken after that load stopped (host load
1.8–4.4, mostly the VM itself), with main and branch runs interleaved.

| Noisy host (load 5–10), interleaved | saved/s | req/s |
|---|---|---|
| main | 6 500 · 8 667 · 7 762 (avg 7 643) | 48.6k–64.4k |
| branch | 3 833 · 6 032 · 7 251 (avg 5 705) | 38.4k–51.6k |

### Acceptance: branch vs main, quiet host

Four interleaved pairs (main, branch, main, branch, …), stock release builds:

| Run | Host load (1 min) | req/s | 2xx/s | **saved/s** | p99 | RSS under load |
|---|---|---|---|---|---|---|
| main 1 | 2.54 | 64 237 | 11 355 | **8 021** | 3.68 ms | 150 MiB |
| branch 1 | 3.49 | 53 245 | 10 795 | **7 629** | 3.75 ms | 151 MiB |
| main 2 | 3.46 | 64 564 | 12 439 | **9 237** | 3.65 ms | 160 MiB |
| branch 2 | 3.42 | 53 892 | 10 763 | **7 547** | 3.74 ms | 160 MiB |
| main 3 | 2.79 | 62 871 | 11 440 | **8 273** | 3.74 ms | 139 MiB |
| branch 3 | 3.13 | 52 827 | 10 705 | **7 538** | 3.86 ms | 157 MiB |
| main 4 | 3.43 | 64 135 | 11 377 | **8 053** | 3.75 ms | 157 MiB |
| branch 4 | 4.04 | 53 010 | 11 078 | **7 910** | 3.77 ms | 152 MiB |
| **main avg** | | 63 952 | | **8 396** | | |
| **branch avg** | | 53 244 (83%) | | **7 656 (91.2%)** | | |

Idle RSS: main 81–86 MiB, branch 93–99 MiB (100 000 checks). The first two runs of each
side (not interleaved, host load ~5) agree: main 8 662 / 8 659, branch 7 611 / 7 534 (87%).

**Result: confirmed regression, under the 95% bar (91.2%). Unresolved; left to the owner.**
p99 is unchanged. The loss is per-request CPU: the branch answers ~17% fewer requests per
second (52.8k–53.9k against 62.9k–64.6k, very stable), and on one CPU under overload
that CPU is taken from the writer.

### Where the per-request cost went

Flat `perf` profiles (builds with symbols, 12 s mid-load, ferroping only) differ mainly in
kernel wakeups: `__wake_up_sync_key` 4.1% on the branch against 1.8% on main, plus
`eventfd_write` and `__mod_timer` that only the branch shows. malloc/mmap churn is the same
on both. A call graph puts the extra wakeups in `writev` on the response socket, called from
the new `server::serve_listener` loop (the loopback TCP send wakes the load generator).

The branch replaced `axum::serve` with its own accept loop (`server.rs`). Compared with
main it adds, per connection or per request: `TCP_NODELAY` (main left Nagle on), hyper's
`header_read_timeout` timer, a `ConnectInfo` insert, and the `security_headers` layer
(four headers, ~280 bytes, on every response including 503s). Single-change tests, each
interleaved with main or the unchanged branch on the quiet host:

| Variant of the branch | saved/s | vs main (same session) | req/s vs main |
|---|---|---|---|
| unchanged | 6 282 · 6 356 | — | — |
| no `set_nodelay(true)` | 7 517 · 6 359 (+10% vs unchanged) | — | ~flat vs unchanged |
| main, for the next two rows | 8 916 · 8 429 | 100% | 68.0k |
| no `security_headers` layer | 8 144 · 7 898 | **92.5%** | 87.9% |
| neither | 7 066 · 8 363 | 89.0% | 87.8% |

Neither change reaches 95%, alone or together, so neither was applied. The headers explain
about a third of the req/s gap; nodelay helps saved/s a little but not req/s. The rest is
elsewhere in the new serving path. Untested candidates: the per-connection header-read
timer (removing it on the noisy host gave a meaningless 3 697 saved/s), the `ConnectInfo`
insert and the `service_fn` router clone per request. Leading hypothesis: the
hand-written accept loop costs ~10% more per request than `axum::serve`, a third of it in the
security headers.

### Retention under load

`PREFILL=1 DURATION=600 RETENTION_INTERVAL=60 CHECKS=10000 SAMPLE_SECS=2`: the warm-up
saved 1 330 043 pings (133 per check) with retention off, then ferroping restarted with
a 60 s interval and took 600 s of overload. Host load 1.9–3.1.

| req/s | 2xx/s | **saved/s (600 s)** | p99 | idle RSS | RSS under load |
|---|---|---|---|---|---|
| 55 903 | 14 333 | **14 166** | 4.47 ms | 53 MiB | 102 MiB |

Saved/s in 20 s windows (from the samples). Retention passes are logged when they end.
Each heavy pass deleted 1.4–2.2 M pings:

| Window | +0 | +20 | +40 | +60…+160 | +180 | +200…+240 | +260…+320 | +340…+400 | +420…+460 | +480…+540 | +560…+600 |
|---|---|---|---|---|---|---|---|---|---|---|---|
| saved/s | 27.9k | 41.6k | 33.3k | **3.0k–4.0k** | 7.5k | 17.9k–34.0k | **5.0k–6.5k** | 13.7k–36.8k | **5.0k–8.0k** | 14.4k–36.1k | **5.0k–7.4k** |

Passes ended at +13 s (417k deleted), +194 s (2.2 M), +231 s (561k), +344 s (1.49 M),
+381 s (590k), +488 s (1.45 M), +524 s (596k). **While a heavy pass runs, saved/s drops
by about 85% (to 3k–8k/s) for 60–120 s**. Likely cause (not profiled): retention competes
with the writer for the one CPU and for SQLite's write lock, 200 checks per transaction.
Outside passes the same server saves 25k–42k/s. With a 60 s interval under this overload
(about 4× more requests than the server saves), a pass is running more than half of the
time. Every ping saved is eventually also deleted, so at a sustained rate retention costs
about as much as ingestion. The default interval is 300 s and real
traffic is far below overload, but this is the number to watch: a pass of 1.5 M deletes
takes ~1.5 min on this host. v0.2 candidates: pace retention (sleep between 200-check
transactions while the writer queue is non-empty) or delete per merge.

### WAL per batch (arch M6: the `checks` rewrite)

`RATE=20000 SAMPLE_SECS=0.25` at 100 000 checks, creation order and `SHUFFLE=1`
(host load ~2–2.7):

| Order | req/s | 2xx/s | **saved/s** | p99 | CPU |
|---|---|---|---|---|---|
| creation order | 20 001 | 17 019 | **14 822** | 5.06 ms | 92% |
| shuffled | 20 002 | 16 975 | **14 420** | 5.27 ms | 91% |

The branch did not keep up with 20 000/s on this host (the 2026-12-02 build saved 19 900/s
paced at 20 000 on the quieter host of that day; see the acceptance section for today's
per-request regression).

`ferroping_db_wal_size_bytes` is the WAL **file** size. SQLite reuses the file after each
checkpoint and never shrinks it below `journal_size_limit`, so the metric only shows
growth until the first checkpoint: after 2–3 batches it plateaus at 36–38 MB in both runs.
Only the first commits can be read, and they include startup work, so they are an upper
bound: 31.8 MB for the first 4 672 events in creation order (≈ 6.8 KB per ping), and
33.6 MB for at most 2 624 events shuffled (≥ 12.8 KB per ping), about twice as much.

A model fills the gap. Each batch updates one `checks` row per event (`UPDATE checks …
WHERE id = ?`; no indexed column changes, so only table leaf pages are dirtied). In this
DB `checks` is 1 336 pages of 16 KiB (~75 rows per page, 22 MB). A 5 000-event batch:

- **creation order:** ~67 consecutive pages → **~1.1 MB of WAL per batch**;
- **random order** (what real traffic looks like): 1 336 × (1 − e^(−5000/1336)) ≈ 1 300
  pages → **~21 MB of WAL per batch**, almost the whole table, then written again by the
  checkpoint.

The 36 MB plateau matches the random case: the 16 MB autocheckpoint threshold plus one
~20 MB batch. At ~3 batches/s that is ~60 MB/s of WAL plus the same again in checkpoints.

**Is it the next bottleneck?** Not on this host: shuffled and ordered saved/s differ by
2.7% (within noise), because the CPU (the HTTP path above) is the limit, and the Mac's SSD absorbs the
estimated ~120 MB/s of WAL and checkpoint writes. On a VPS with a slower or IOPS-capped disk it probably will be: the
`checks` rewrite grows with the number of distinct checks per batch, not with the
number of pings. v0.2 work (not done here):
- a WAL-frames counter (`sqlite3_wal_hook`) to measure this directly;
- moving the per-ping runtime columns (`last_ping_at`, `n_pings`, …) out of `checks`, or
  writing them only every N batches.
