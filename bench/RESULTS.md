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
| ≥ 20k pings/s plain HTTP, 1 CPU | **Met before hardening** (2026-12-02): 32.6k/s saved with 10k checks; 23.5k/s sustained with 100k checks hit round-robin. **Not shown for the hardened v0.1.0 build:** paced at 20 000/s with 100k checks it saved 14 420–14 822/s on 2026-12-03, on a host that ran about half as fast as on 12-02 (main itself: 8.0–9.2k saved/s overload against 16.7k). On the same host, the hardened build saves 84% of main's saved/s with the same compiler (91% in an earlier run where main used a newer compiler). Accepted for v0.1 by the owner (2026-12-03); see "Regression status" below. |
| Idle RSS < 30 MB | **Met with 10k checks** (14.9 MB). Not met with 100k checks (~66 MB): the registry keeps every check in RAM. |
| 100k checks in memory | **Met**: 100k checks load, work, and survive restarts. |

**What these numbers leave out.** Retention (trimming old pings, flips and outbox rows) did not
run during a measured window: a run lasts 30 s and `retention_interval_secs` defaults to 300,
so no trim pass competed with the writer. In a long-running deployment a pass does work
every interval (short transactions of 200 checks each), and the sustained rates above
are not measured with it. The same goes for notification delivery: no check has channels
in the benchmark, so the outbox stays empty.
*Update 2026-12-03:* retention under load is now measured. See "Retention under load" in
the pre-release run below: a heavy pass cuts saved/s by about 85% for 60–120 s.
Notification delivery is still not measured.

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

These items and the three "not benchmarked on its own" entries further down were
measured together, not one by one, by the pre-release run: see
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
- **Merging staged pings less often.** Merging every 20 batches instead of 10, or
  skipping the merge while a full batch is queued (up to 150 000 staged rows), saved
  99.1–99.8% of the every-10 rate when saturated (all n.s.), not the hoped-for +1%.
  A merge costs ~7 µs per row however large it is, so fewer, bigger merges only hold
  the write lock longer: ~0.8 s and ~1.05 s instead of ~0.45 s. See "merge cadence
  spike" (2026-12-05).

## 2026-12-03: writer queue bounded by bytes (not benchmarked on its own)

The accepted ping path gained one relaxed atomic `fetch_add` (body bytes against
`writer_queue_bytes`), and the writer one saturating compare-exchange loop per event taken off the
channel. Not measured on its own. Its cost is included in the pre-release run below, which
measured the whole hardened build against `main` but not this change by itself.

## 2026-12-03: ping time read under the check lock (not benchmarked on its own)

The clock read for a ping moved inside the per-check lock (`Registry::apply_ping_then` takes a
`now` closure), so `last_ping_at` cannot go backwards when two pings race. Same number of clock
reads and locks as before; not benchmarked separately. Included, but not isolated, in the
pre-release run below.

## 2026-12-03: writer on its own connection; checkpoint on shutdown (not benchmarked on its own)

The writer now checks one connection out of the pool at start and keeps it (the pool grew
from 8 to 9 so the other users still share 8). Batches no longer pay a pool `acquire` each,
and the per-batch `PRAGMA synchronous` toggle stays on that connection. `merge_staged` runs
on the same connection. `connect_tuned` sets `journal_size_limit = 64 MiB`; shutdown runs
`wal_checkpoint(TRUNCATE)` and closes the pool (off the hot path). Not benchmarked
separately. Included, but not isolated, in the pre-release run below. That run's flat
profiles show no large writer-side difference from `main` (contention on the writer's sqlx
channel lock: 0.8% against 0.9%). The regression traced there is on the HTTP side. The shutdown checkpoint is visible there: every measured run starts
with a 0-byte WAL.

## 2026-12-03: pre-release run (hardened build)

Branch `fix/review-findings` at `35344501b085dd413182fedcf477caefbba87dcc` against `main`
at `7d4c79b563addc6f0f2721a9fbf0fbe6c6f5bd9e`. The `bench/run.sh` used for every run is the
one committed with this section in `4aa169c`; it was uncommitted while the runs were made
(`meta.txt` lists it as the only uncommitted file). `32876cc` changed it after the runs:
the prefill retry loop is now bounded, and the sampled min/max summary only counts
intervals under load. The sampled minimum quoted under "Retention under load" was
recomputed offline from the saved samples with that new filter. Same host and Docker layout as above,
but Docker now runs in a Colima VM (2 CPUs, 2 GiB). Unless a section says otherwise, the
runs use 100 000 checks, overload (`RATE=0`), 30 s and a fresh volume.

**Compiler confounder.** Each side was built from its own `Dockerfile`. Main uses
`rust:1-alpine`, which today is rustc 1.100.1 (`rust@sha256:18f976945a72e7862f00f6aa3b3c96e4abb0db4316dbb098498b0eb1b936c915`).
The branch pinned `rust:1.94-alpine3.22`. Part of any difference could come from the
compiler. It is unlikely to explain a gap that the profile places in kernel network
wakeups, but this run cannot rule it out. *Since settled:* see "Same compiler" below.
Rebuilt on the same rust 1.100.1 image, the branch is still behind (84%).

Image ids (`docker image inspect --format '{{.Id}}'`, from `bench/out/meta.txt` and each
run's log):

| Runs | ferroping image | loadgen image |
|---|---|---|
| main: acceptance pairs, single-change tests | `sha256:73583e8e43c5d1c8a1b718c3cd2d4c1afb081c80c58a6e1c23a1325264b69706` | `sha256:92ed3dd83a579979478728d20314f4654cc1c5640fff99562226cf53b6a04871` |
| main: first two runs | `sha256:eee221565d650873549a647ad5414476755e98a0a71c8e97caeb631e5a4a2ceb` | (not recorded) |
| branch: acceptance pairs, "unchanged" test, retention, WAL | `sha256:5a7350013df352137f7cd83e6f46088c0c59f654552ccb42931f384d75cda1ff` | `sha256:b963131bb5d083b6f8178df4c242aa09a87923371ff5f1a489382317a47fe04f` |
| branch: first two runs | `sha256:e8f1c3fe74ff0b512cfb7aab0fe6b8be20c90ac5c7e5e5feeb231d519c941226` | `sha256:dd4ac4fe8701e9f42c9977e174822f3d8b9b67acebca155a6a0651dfe0118cbc` |
| branch without `security_headers` | `sha256:d7f40e21aadef6fcc24dfe123b521dd96766ac8b5fcf60c46cfc0cf0cd28de63` | as branch |
| branch without either change | `sha256:484d09f923843e2c79cc19186052e062f34823118571a83fb8db35e82aa58f04` | as branch |
| branch without `set_nodelay` | `sha256:36451f1b798c4b61557c110f5675fae618d0acb8739b3ababa7d4405fbb02dea` | as branch |

The branch's first two runs were built from the main checkout, and the later branch runs
from a clean worktree of the same commit. `.dockerignore` excludes the untracked files.
The ids most likely differ because the layers were rebuilt after a cache prune during
the session, and an image id covers the build timestamps. This is not verified layer by
layer.

**Absolute numbers today are about half of the 2026-12-02 table** (main: 8 000–9 200 saved/s
here against 16 700 then), on both sides. That is the host, not the code, so only compare
numbers measured in the same session.

### Host noise

The first comparison ran while another process on the Mac (a TypeScript type-check loop
of an unrelated project) kept the 1-minute load at 5–10. Inside the VM, throughput then
swung by about ±30% between runs of the same build, so those runs are kept only as a
record. The acceptance numbers below were taken after that load stopped, with main and
branch runs interleaved. The 1-minute host load was 2.5–4.0 during the acceptance pairs
and 1.8–4.4 during the single-change tests, mostly the VM itself. In the acceptance pairs
the branch runs saw slightly higher load (3.1–4.0) than the main runs (2.5–3.5).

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

**Result: confirmed regression, under the 95% bar (91.2%).** *Owner decision 2026-12-03:
accepted for v0.1; optimising `server::serve_listener` is planned for v0.2.* See
"Regression status" below.
The compiler difference does not explain it: see "Same compiler" below.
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
| no `set_nodelay(true)` | 7 517 · 6 359 (+10% vs unchanged; inconclusive: two runs, within the noise) | — | ~flat vs unchanged |
| main, for the next two rows | 8 916 · 8 429 | 100% | 68.0k |
| no `security_headers` layer | 8 144 · 7 898 | **92.5%** | 87.9% |
| neither | 7 066 · 8 363 | 89.0% | 87.8% |

Neither change reaches 95%, alone or together, so neither was applied. The headers explain
about a third of the req/s gap. Removing nodelay leaves req/s flat, and its saved/s gain
is inconclusive. The rest is
elsewhere in the new serving path. Untested candidates: the per-connection header-read
timer (removing it on the noisy host gave a meaningless 3 697 saved/s), the `ConnectInfo`
insert and the `service_fn` router clone per request. Leading hypothesis: the
hand-written accept loop costs ~10% more per request than `axum::serve`, a third of it in the
security headers.

### Same compiler (2026-12-03, later the same day)

Built with rust 1.94, the branch's image was compiled by an older rustc than main's.
That pin was a mistake: 1.94 is only the MSRV. The `Dockerfile` now uses
`rust:1.100.1-alpine3.22@sha256:419cec9d3164c20ff947f01dc63ac3f0c826d8dadb04946099353b05526ebfb5`
(commit `a1c5dc6`). For this comparison main's `Dockerfile` was edited, in a scratch
worktree only, to the same image. The reason: main's own `rust:1-alpine` is also rustc
1.100.1, but on Alpine 3.24 with musl 1.2.6, against Alpine 3.22 with musl 1.2.5. musl
(and its malloc) is linked into the binary. With the same image, only the code differs.

| | |
|---|---|
| main | `7d4c79b563addc6f0f2721a9fbf0fbe6c6f5bd9e` + build image swapped; ferroping `sha256:9d3a81d7b70e997c74650c914d5d338af73eada68048a0f02769586eca8fef6d` |
| branch | `a1c5dc6c8af280996d37868c9937956ae815fb37`, no uncommitted files; ferroping `sha256:41e0ec7a36ad85b20e42ef3de3fb177529131aaf256590463993b83079cd54a3` |
| both | rustc 1.100.1 (20ddd0171 2026-11-25), `bench/run.sh` from `32876cc`, settings as in the acceptance runs |

Three interleaved pairs, host load checked before each run (the script stops above 5):

| Run | Host load (1 min) | req/s | 2xx/s | **saved/s** | p99 | idle RSS | RSS under load |
|---|---|---|---|---|---|---|---|
| main 1 | 3.90 | 67 258 | 11 410 | **8 244** | 3.60 ms | 83 MiB | 144 MiB |
| branch 1 | 3.91 | 51 204 | 9 926 | **6 760** | 3.98 ms | 94 MiB | 139 MiB |
| main 2 | 3.76 | 56 957 | 9 524 | **6 191** | 4.23 ms | 86 MiB | 157 MiB |
| branch 2 | 4.49 | 49 729 | 9 564 | **6 398** | 4.04 ms | 88 MiB | 152 MiB |
| main 3 | 4.93 | 65 224 | 12 749 | **9 583** | 3.64 ms | 88 MiB | 146 MiB |
| branch 3 | 3.95 | 52 737 | 10 197 | **7 030** | 3.77 ms | 94 MiB | 157 MiB |
| **main avg** | | 63 146 | | **8 006** | | | |
| **branch avg** | | 51 223 (**81.1%**) | | **6 729 (84.1%)** | | | |

Host load was 3.8–4.9, higher than in the acceptance pairs (2.5–4.0). Main's runs spread
widely (6 191–9 583 saved/s); the branch's runs are tight. Pair by pair, the branch's
saved/s is 82%, 103% and 73% of the main run before it. Its req/s is 76%, 87% and 81%,
lower in every pair.

**Conclusion: the compiler explains none of the 91.2%.** With the same compiler, musl
and build image, the branch is still clearly behind: 84% of main's saved/s and 81% of
its req/s, with the same per-request signature. The two sessions are not directly
comparable (different host load), so this does not show that the branch got slower on
1.100. It does show that the gap is in the code. Leading cause unchanged: the new accept
loop in `server.rs`, about a third of it in the `security_headers` layer.

### Regression status

**Accepted for v0.1 (owner decision, 2026-12-03).** The hardened build saves 84% of
`main`'s pings per second with the same compiler (91% in an earlier run where `main`
used rustc 1.100.1 and the branch 1.94) and answers ~81–83% of its requests per second,
same host. The cause is the hand-written accept loop (`server::serve_listener`), about a
third of it in the `security_headers` layer. The security headers stay. Optimising
`serve_listener` is planned for v0.2. The CHANGELOG lists this under "Known limitations",
and the README's performance table says which numbers were measured before hardening.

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
by about 85% (to 3k–8k/s) for 60–120 s**. Some single 2 s intervals inside passes
saved nothing at all (the sampled minimum under load is 0). Likely cause (not profiled): retention competes
with the writer for the one CPU and for SQLite's write lock, 200 checks per transaction.
Outside passes the same server saves 25k–42k/s. With a 60 s interval under this overload
(about 4× more requests than the server saves), a pass is running more than half of the
time. Every ping saved is eventually also deleted. A guess, not profiled: at a sustained
rate, retention may cost about as much as ingestion. The default interval is 300 s and real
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
checkpoint and does not shrink it below `journal_size_limit` (64 MiB), so the metric only
shows growth until the first checkpoint. Both runs start at 0 bytes (the setup container's
shutdown checkpoint truncates the WAL), grow to 31.8 MB (creation order) and 33.6 MB
(shuffled) within the first 3–5 batches, then plateau at 36–38 MB in **both** orders.

**The measured numbers do not show the `checks` rewrite.** The first commits are
dominated by something else: every check is new, so its first ping flips it `new → up`.
In these runs the DB holds 100 000 such flips, one per check. Each flip inserts a `flips`
row and an entry in `flips_check_id`, an index keyed by the check's UUID text, so the
entry lands on a random page in either order. That index has only 326 pages (~5.3 MB),
so it bounds the flip-index part at about 5 MB per batch. Add ~1 MB of `checks` pages in
creation order and the `flips` row appends, and the first 3 commits (batches 3–5) are
explained up to roughly 20 MB of the 31.8 MB. **The rest, about 10 MB, is not explained.**
`synchronous = FULL` on flip batches changes when SQLite fsyncs, not how many bytes it
writes to the WAL, so it does not add to the size. What I am confident of: the WAL
started at 0 bytes, so nothing is left over from creating the checks, and no merge had
run yet (batch 5). I have not broken it down page by page. The plateau is the largest pre-checkpoint span ever reached,
set in this flip phase. It is the same for both orders, so it says nothing about the
steady-state cost of each order.

A **model** gives the steady-state cost; it is not a measurement. Each batch updates one
`checks` row per event (`UPDATE checks … WHERE id = ?`). No indexed column changes, so
only table leaf pages are dirtied. In this DB `checks` is 1 336 pages of 16 KiB (~75 rows
per page, 22 MB). For a 5 000-event batch:

- **creation order:** ~67 consecutive pages, **~1.1 MB of WAL per batch**;
- **random order** (closer to real traffic): 1 336 × (1 − e^(−5000/1336)) ≈ 1 300 pages,
  **~21 MB of WAL per batch**, almost the whole table, written again by the checkpoint.

At ~3 batches/s the random case would be ~60 MB/s of WAL, plus the same again in
checkpoints.

**Is it the next bottleneck?** The measurement argues against it on this host. Shuffled
and creation-order saved/s differ by only 2.7% (14 420 against 14 822, within noise),
although the model predicts ~20× more WAL for the shuffled run. The CPU (the HTTP path
above) is the limit here. **The claim that it becomes the bottleneck on a slower or
IOPS-capped disk rests only on the model.** The rewrite would grow with the number of
distinct checks per batch, not with the number of pings, but no run here shows it. v0.2
work (not done here):
- a WAL-frames counter (`sqlite3_wal_hook`) to measure the per-batch WAL directly;
- if that confirms the model: move the per-ping runtime columns (`last_ping_at`,
  `n_pings`, …) out of `checks`, or write them only every N batches;
- a WAL run on a slow disk.

## 2026-12-03: final review fixes (not benchmarked)

Two changes after the runs above touch the serving path. Neither was measured.

- **Ping body deadline.** `http::read_body` reads the ping body (and the `/login` form)
  with a 10 s deadline, answering `408` past it, so a client that sends headers and then
  stalls the body cannot hold a connection slot. The read is polled once first. An empty
  body (`GET`/`HEAD`, the benchmark's workload) is complete at that poll, so no timer is
  armed. A `POST` whose body has not reached the handler yet arms one tokio timer.
- **Redirect listener.** The optional HTTP → HTTPS listener now runs on
  `serve_listener` too. It is off the ping path.

## 2026-12-04: ping retention strategies (`bench/ringbench`, micro-benchmark)

"Retention under load" above showed that a heavy retention pass cuts saved/s by about 85%
for minutes. `bench/ringbench` (its own crate, not built with ferroping) replays the
writer's pattern on rusqlite (5 000-event batches into `pings_new`, a merge every 10
batches, the same pragmas, 16 MiB cache) and compares ways to keep the newest K pings per
check. Every check is prefilled with K = 100 pings, so each new ping implies one delete.
50 000 checks, writing as fast as possible, in Docker pinned to one CPU (Colima, 2 CPUs,
2 GiB). One run per cell; repeated cells moved by up to ±10%.

It measures the database only: ferroping itself is CPU-bound by HTTP at ~23k saved/s
(above), so these rates are headroom, not server throughput.

Strategies:

- `retention`: today's design. A second connection runs a pass every 30 s (merge, then
  `TRIM_PINGS_SQL` per changed check, 200 checks per transaction).
- `modulo`: a ring buffer. `UNIQUE(check_seq, slot)` with `slot = n % K`; the merge
  writes with `INSERT OR REPLACE`.
- `logical`: `UNIQUE(check_seq, n)`. The merge deletes `n <= max_n - K` for the checks
  it touches, then inserts, in the same transaction. Changing K needs no rewrite.
- `slim`: `logical` with integer columns (time, kind, method, address) and bodies in a
  separate `ping_bodies` table.
- `compact`: `slim`'s integer columns, with the body kept in the row.

Both ring designs move only the newest K staged pings of a check (`n > max_n - K`), so a
check pinged more than K times between merges costs no extra work. `n` is the per-check
ping number the writer already counts.

Workloads: `uniform` (every check in turn, like `bench/run.sh`), `mixed` (1% of the checks
get half of the pings, the rest at random) and `bigbody` (uniform, 20% of the pings carry a
2 KiB body).

### Whole merge in one pass (90 s runs)

| saved/s during the run / effective* | retention | modulo | logical | slim |
|---|---|---|---|---|
| uniform | 47 800 / **15 000** | 113 000 | 94 000 | 88 000 |
| mixed | 38 900 / **13 100** | 60 000 | 50 000 | 53 000 |
| bigbody | 34 500 / **8 000** | 73 000 | 62 000 | 60 000 |

\*effective = events / (run time + time to clear the retention backlog after writing
stops). The ring designs leave no backlog, so both numbers are the same.

- `retention`: the first pass started at 30 s and ran 230–358 s, longer than the run,
  deleting 3.1–4.2 M rows. From then on saved/s alternated between 0 and 50k per second;
  the longest gap between two commits was 3.0–5.2 s, and clearing the backlog after
  writing stopped took 177–299 s. This is the "Retention under load" drop at full load.
- The ring designs had no such drop: their dips are single merges (merge p50 0.4–0.9 s).

### Why `logical` was slower than `modulo`, profiled

The merge's statements were profiled through `sqlite3_db_status` (page-cache hits,
misses, writes) and VM steps, per merge (60 s runs):

| uniform, per merge | ms | cache hits | cache misses |
|---|---|---|---|
| logical: DELETE + INSERT | 110 + 165 | 290k + 247k | 9.2k + 4.9k |
| modulo: INSERT OR REPLACE | 195 | 543k | 4.7k |

| mixed, per merge | ms | cache hits | cache misses |
|---|---|---|---|
| logical: DELETE + INSERT | 319 + 235 | 283k + 241k | 30.4k + 33.7k |
| modulo: INSERT OR REPLACE | 324 | 564k | 8.6k |

Both touch about the same number of pages (hits), and the commit writes the same
~900 pages. The difference is misses: `logical` walks the touched checks twice (DELETE
over all of them, then INSERT), and with a 16 MiB cache the pages the DELETE loaded are
gone before the INSERT reaches them. Check: with `--cache-mb 128` (mixed), `logical` went
from 50 800 to 67 500/s and `modulo` from 64 200 to 69 000/s (gap 26% → 2%); the
INSERT's misses fell from 33.7k to 0.6k.

### Merge in groups of checks (`--merge-group`, 60 s runs)

Inside the same transaction, trim and insert N checks at a time:

| saved/s | modulo | logical, one pass | logical, groups of 500 | logical, groups of 2 000 |
|---|---|---|---|---|
| uniform | 113 300 | 95 800 | **116 700** | 114 200 |
| mixed | 61 700 | 50 000 | 60 800 | **61 700** |
| longest commit gap, uniform / mixed | 1.14 / 1.28 s | 0.53 / 1.43 s | **0.44 / 0.89 s** | 0.46 / 0.78 s |

The INSERT's misses fell from 4.9k to 0.3k (uniform) and from 33.7k to 15.8k (mixed).
Grouped `logical` matches `modulo` and its slowest merges are shorter.

### Row layout, groups of 1 000 (60 s runs)

| saved/s | compact | logical | slim | slim + partial body index |
|---|---|---|---|---|
| uniform | **124 200** | 115 800–117 500 | 115 800 | 115 000–118 300 |
| mixed | **76 800** | 55 800–62 500 | 71 700 | 70 800–75 000 |
| bigbody | **85 800** | 78 300–80 800 | 66 700 | 70 000–76 700 |

| Database size | compact | logical | slim |
|---|---|---|---|
| uniform / mixed | 278 / 382 MB | 471 / 623–642 MB | 278 / 375 MB |
| bigbody | 2 354 MB | 2 596 MB | 2 524–2 542 MB |

- Most of `slim`'s gain comes from the integer columns: an empty body costs about one byte
  in the row. Moving bodies to their own table costs a second B-tree per merge (~74 ms per
  merge at bigbody: delete 40 ms, insert 34 ms), so `slim` loses when bodies are common.
- The partial index `(check_seq, n) WHERE has_body` cut the body trim from 46 to 3.5 ms
  (uniform) and from 106 to 54 ms (bigbody), but slowed the main DELETE a little: 0–5% net.
- The first bigbody runs of `compact`, `logical` and `slim + index` ran while the host's
  disk was filling up (1–2 s commit gaps, seconds with nothing saved). They were rerun on
  a free disk; the table shows the rerun. In the rerun every variant's slowest second
  saved 50k and the longest commit gap was 0.56–0.62 s.

### Outcome

Candidate for v0.2 (not implemented): **`compact`**: `UNIQUE(check_seq, n)`, trim during
the merge in groups of ~1 000 checks, integer columns, body in the row. Against today's
design it removes the retention pass for pings and its multi-minute drop, keeps the
database bounded at K rows per check, and changing K (or a per-check K) needs no rewrite.
Not yet measured: the end-to-end server under `bench/run.sh`, flip latency while a merge
runs, and repeated runs. It needs migration `0002`.

Reproduce (a bigbody run writes a ~2.5 GB database):

```sh
bench/ringbench/run.sh                                    # all strategies x workloads, 90 s each
STRATEGIES="logical compact" MERGE_GROUP=1000 DURATION=60 bench/ringbench/run.sh
```

## 2026-12-04: ping storage 0002 before/after, with flips under load

Spec `docs/superpowers/specs/2026-12-04-ping-storage-0002-design.md` §7. Branch
`feat/ping-storage-0002` at `3d459057cc734b6bed8dfc2b736c88af76466761` against `main` at
`1ffff11e2dfc8be365676171bf0008a1fc16b3c6` with the flip-delay metric (`36235fd`)
cherry-picked onto it in a throwaway worktree (`e0aae750a116e4d5a23b3822a282b8e979e12def`,
never merged). Both built from their own `Dockerfile`, which use the same build image
(`rust:1.100.1-alpine3.22@sha256:419cec9d…`); the only difference between the two
Dockerfiles is the `HEALTHCHECK --start-period`. Same host and layout as the sections
above (Colima VM, 2 CPUs, ferroping pinned to CPU 0). Host load (1 min) 1.8–3.1.

| | image (`docker image inspect --format '{{.Id}}'`) |
|---|---|
| main + `36235fd` (`ferroping-bench:baseline-main`) | `sha256:5a8b223e7891843cc38d93f79dc2187b106dae7a689f20ef6d453f70fe507397` |
| branch (`ferroping-bench:branch-0002`) | `sha256:82221c00fa3cc083539dbe6eac1c37ae2e8691d92084403f1eb459ce55fc0e13` |
| loadgen, both sides (`ferroping-loadgen:bench-0002`) | `sha256:06001c863118bf309dc83fded474f2f4b648b135a5da4ccbea4f2e7f4ba0dac8` |

**New in the bench (committed with this section).** `loadgen run --flip-checks F`:
requests that land on one of the first F ids alternate `/ping/{key}/fail` and
`/ping/{key}` (one toggle per check, shared by all workers), so each of them flips the
check. `bench/run.sh` passes `FLIP_CHECKS` to the measured runs (not the prefill), prints
`ferroping_flip_commit_delay_max_seconds`, `ferroping_ping_number_conflicts_total` and the
fail-ping count when present, lists the database files after the final graceful stop
(`bench/out/db-size.txt`), and takes `FP_IMAGE`, `LOADGEN_IMAGE` and `VOLUME`, so two
builds can be measured from one checkout. The run.sh and loadgen used for every run below
are the committed ones (uncommitted at run time, as `meta.txt` shows). Every run started
from a fresh volume.

**Flip latency** is `ferroping_flip_commit_delay_max_seconds`: the longest time since
start from a flip's own time to the commit that stored it. It includes the time the flip
sat in the writer queue behind other events, so under overload it mostly measures the
queue's backlog. There is no p99: the metric is a maximum only.

### Retention under load, with flips

`PREFILL=1 DURATION=600 RETENTION_INTERVAL=60 CHECKS=10000 SAMPLE_SECS=2 FLIP_CHECKS=100`,
one run each.

| | req/s | 2xx/s | **saved/s (600 s)** | p99 | load RSS | flip delay max | DB after stop |
|---|---|---|---|---|---|---|---|
| main | 46 935 | 12 317 | **12 158** | 4.55 ms | 151 MiB | **28.04 s** | **224 264 192 B** |
| branch | 48 657 | 31 868 | **31 701** (2.6×, inflated: see below) | 3.82 ms | 90 MiB | **8.22 s** | **79 446 016 B** |

Saved/s in non-overlapping 20 s windows, from the 2 s samples. Each window runs from one
sample to the first sample at least 19.5 s later; the first and last sample of the run
are dropped:

| | median | min (% of median) | windows below 70% of median |
|---|---|---|---|
| main | 10 665 | 3 966 (37%) | 7 of 29: +0, +20, +40, +61, +121, +363, +483 s |
| branch | 32 338 | 24 602 (**76%**) | **none** |

- main: `4.4k 4.5k 4.0k 4.7k 12.6k 13.4k 6.2k 10.7k 13.4k 9.9k 10.4k 8.7k 10.7k 12.4k 9.9k 17.4k 28.6k 8.7k 5.7k 7.7k 16.6k 16.6k 23.6k 12.7k 5.7k 9.4k 17.4k 11.7k 34.3k`.
  Nine retention passes deleted 0.58–1.53 M pings each; 111 of 297 2 s intervals saved
  under 5 000/s. 155 "slow statement" warnings.
- branch: `33.6k 33.8k 32.0k 33.3k 33.1k 30.6k 32.3k 32.1k 32.8k 24.6k 32.1k 29.3k 31.8k 32.1k 28.8k 32.4k 31.8k 30.6k 32.6k 32.8k 29.6k 32.8k 33.1k 30.1k 32.6k 32.3k 30.6k 32.3k 32.6k`.
  Retention deletes only flips now (up to 17k per pass, from the flipping checks).
  3 of 297 2 s intervals saved nothing. `ferroping_ping_number_conflicts_total` 0.

**Confounders.** The prefill runs 30 s rounds until the DB holds 120 pings per check:
main needed two rounds (2 309 661 pings saved, ~230 per check), the branch one
(1 270 495, ~127 per check), 1.8× more. Main's retention passes therefore had more to
delete, which weighs on its whole run, not only its first minute. **The 2.6× saved/s is
inflated by this and is not the speed-up of the design.** The rerun below had an equal
prefill by chance (two rounds on both sides) and gives 2.5×. The windows target does not
depend on main's run: it compares the branch with its own median. The DB size is a
high-water mark: SQLite files never shrink, so the size after stop also counts the
freelist and the extra prefill main wrote. See the verdict table, and the live-data
numbers in the rerun below.

**Merge failures on the branch (not on main).** The branch logged 20 `merging staged
pings failed; will retry` warnings, `database is locked` (18 × code 5 `SQLITE_BUSY`,
2 × code 517 `SQLITE_BUSY_SNAPSHOT`), in bursts of 1–5 around each 60 s retention pass.
No write batch failed (`ferroping_writer_errors_total` 0) and the next merge retried, so
nothing was lost, but `ferroping_merge_failing` was 1 for those seconds. The likely cause,
not verified: `merge_staged` opens a deferred transaction, reads the main database (the
conflict count) and then writes to it. If retention holds the write lock or has committed
since that read, SQLite returns `SQLITE_BUSY` at the upgrade at once, without the busy
timeout. `BEGIN IMMEDIATE` for the merge would avoid that. *Fixed in `fa08c97`; no merge failure
in the rerun below.*

### 2026-12-04, later: branch rerun after the merge lock fix

Branch at `fa08c97679c64db06f92d46b74872ca2e54fac2e` (the merge transaction starts with
`BEGIN IMMEDIATE`), ferroping
`sha256:355e3b6343af321e7ed644609ec1d8d0cbcbe39c32bdad795d280061202e6aeb`, loadgen
`sha256:ec26e8cfe3d7b62ca8a64d09c6e0ebc436b1ee4aaf782eb88e422730bdae1ba0` (the same code
plus a comment). Same command, fresh volume, one run, host load 3.0–4.1. `run.sh` now also
prints `ferroping_merge_errors_total`.

This time the prefill also took two rounds and saved 2 282 561 pings (~228 per check),
close to main's 2 309 661 (~231). **So this run, not the first branch run, is the
fair comparison with main's retention run.**

| | main (above) | branch, first run | **branch after fix** |
|---|---|---|---|
| prefill pings saved | 2 309 661 | 1 270 495 | **2 282 561** |
| saved/s (600 s) | 12 158 | 31 701 | **30 459** (2.5× main, equal prefill) |
| 20 s windows: min / median | 3 966 / 10 665 (37%) | 24 602 / 32 338 (76%) | **22 592 / 30 815 (73%)**, none below 70% |
| 2 s intervals with 0 saved | 5 | 3 | **0** (none below 5 000/s) |
| merge warnings / `ferroping_merge_errors_total` | n/a | 20 / not printed | **0 / 0** (so `ferroping_merge_failing` never set) |
| flip delay max | 28.04 s | 8.22 s | 5.87 s |
| p99 | 4.55 ms | 3.82 ms | 4.12 ms |
| DB file after stop | 224 264 192 B | 79 446 016 B | **67 551 232 B** |
| live data, (page_count − freelist_count) × page_size | not available | not available | **61 046 784 B** (4 123 pages, 397 free, 16 KiB) |
| pings stored | not available | not available | **1 000 000** (exactly 100 per check, all in `pings_main`) |

Main's live size is not available: its volume was removed after the run, and getting it
needs a full rerun. With an equal prefill the branch's file is 30% of main's, so the
size target is met on a fair basis for the file size. It is not met on a fair basis for
live data, which was not measured on main.

**One retention error after the fix.** No merge failed, but one retention pass
failed: `retention failed`, `database is locked` (code 5, at +12 min). With the merge now
taking the write lock at its start, a retention transaction can lose the same race. The
next pass (60 s later) succeeded. Retention now only trims flips and the outbox, so
nothing was lost, but it is logged at ERROR. Not investigated further. *Addressed in
`4d0137e` (not benchmarked): a pass opened one write transaction per 200 pinged checks,
because it keyed "changed" on the ping count; it now visits only checks with a new flip,
and the outbox cleanup runs even when the flip trim fails.*

### Paced 20 000/s, 100 000 checks, with flips

`RATE=20000 FLIP_CHECKS=100 SAMPLE_SECS=2`, 30 s, ten runs each, interleaved, in this
order by run number: main 1, branch 1, main 2, branch 2, main 3, branch 3, branch 4,
main 4, main 5, branch 5, branch 6, main 6, main 7, branch 7, branch 8, main 8, main 9,
branch 9, branch 10, main 10. Runs 3–10 were added after the first two pairs disagreed
(main 14 989 / 18 771, branch 14 758 / 14 743).

| Run | main saved/s | main flip max | branch saved/s | branch flip max |
|---|---|---|---|---|
| 1 | 14 989 | 9.603 s | 14 758 | 9.376 s |
| 2 | 18 771 (no 503) | 5.002 s | 14 743 | 9.611 s |
| 3 | 16 110 | 8.140 s | 16 516 | 7.104 s |
| 4 | 15 145 | 9.416 s | 14 630 | 9.546 s |
| 5 | 19 636 (no 503) | 3.994 s | 14 696 | 9.497 s |
| 6 | 15 286 | 9.539 s | 18 446 (no 503) | 4.327 s |
| 7 | 17 463 | 6.606 s | 14 625 | 9.622 s |
| 8 | 15 581 | 9.043 s | 15 454 | 8.949 s |
| 9 | 15 273 | 9.303 s | 14 769 | 9.607 s |
| 10 | 14 169 | 9.659 s | 17 085 | 6.232 s |
| **mean** | **16 242** | 8.03 s | **15 572 (95.9%)** | 8.39 s |
| **median** | **15 434** | 9.17 s | **14 764 (95.7%)** | 9.44 s |
| **max** | | **9.659 s** | | **9.622 s** |

p99 2.89–3.70 ms (main) and 2.91–3.16 ms (branch); CPU 88–95% on both.

**The runs are bimodal, on both sides.** The first ping of each of the 100 000 new checks
flips it `new → up`, and a flip forces a commit with `synchronous = FULL`. For the first
~10–14 s the writer saves only ~7 400/s, the queue fills and ferroping answers 503s; then
it saves 20–25k/s. In some runs the flip phase ends after ~4 s and nothing is rejected
(main runs 2 and 5, branch run 6), and those runs dominate the spread. The flip-delay
maximum follows the same split (~4–5 s in a fast run, ~9.5 s in a slow one): it is the
queue wait of the flip phase, not merge time. The 100 `FLIP_CHECKS` add only 200–400
fail pings per run. Outside the flip phase both builds save the same 20–25k/s.

### Against the §7 targets

| Target | Result |
|---|---|
| Retention scenario: no 20 s window below 70% of the run's median saved/s (branch) | **Pass**: min 76% in the first run, 73% after the lock fix with an equal prefill (main: 37%, 7 windows below). One retention pass in the rerun failed with `database is locked` (see "One retention error after the fix"); addressed in `4d0137e`, where a pass visits only checks with new flips, not every pinged check. Not rerun |
| Paced 20 000/s: saved/s within 5% of main | **Pass, narrowly; not distinguishable from main.** 95.9% of the mean, 95.7% of the median. That is within run-to-run noise: single runs spread 14 169–19 636 on main and 14 625–18 446 on the branch, and the result rests on how many runs left the flip phase early |
| Flip delay max ≤ main + 0.5 s (paced) | **Pass, but not discriminating**: 9.622 s against 9.659 s. The delay is the queue wait of the initial `new → up` flip phase under backlog, the same on both sides; no run measures flip latency while a merge runs |
| Flip delay max ≤ main + 0.5 s (retention) | **Pass, but not discriminating**: 8.22 s against 28.04 s. Under overload the delay is again mostly queue wait (main's is long because its retention passes stall the writer), not a flip waiting on a merge |
| DB size at the end of the retention scenario ≤ main | First run: **met in letter only**: the branch's file was not larger (79.4 MB against 224.3 MB), but the runs started from different amounts of data (1.8×). After the fix, with an equal prefill: **pass on file size** (67.6 MB against 224.3 MB; branch live data 61.0 MB, 100 pings per check). Main's live data was not measured |

Spec §7 also asks for flip-latency p99. Only the maximum is measured. A discriminating
flip-latency test would send flips at a light paced load (so the queue is short) and
time each one, separating those that land during a merge.

## 2026-12-04: ping storage 0002 system benchmark (branch only)

Branch `feat/ping-storage-0002` at `37086288a2fdc0839a3ff54b702584e0618de518`. First
measurement of `2f4bc40` (migration numbers pings in a narrow temp table), `4d0137e`
(retention visits only checks with new flips) and `3708628` (recent pings read by
`ORDER BY n DESC`, no sort). **Only the branch was run.** Every "main" number below is
copied from the sections above (earlier runs, other host load): a cross-session
comparison, low confidence.

| | image (`docker image inspect --format '{{.Id}}'`) |
|---|---|
| ferroping, built from HEAD (`fp0002sys:head`) | `sha256:a4135dbc505bdc087f676d32805ee21273852987a7f18126e48e644ade5584bd` |
| loadgen, with the additions below (`fp0002sys-loadgen:bench`) | `sha256:706ae8d965f19e798aa9763f0bd98defbe054a255bb28e88ba0549863fb288f1` |

Same host and layout as above: Colima VM with 2 CPUs and 2 GiB, ferroping pinned to
CPU 0 with `--cpus=1 --memory=1g`, the load generators on CPU 1. Host load (1 min) at
the start of each run: paced 3.0, 3.7, 4.8; retention 4.1; flips 3.2; reads 1.5 and
2.5 (the earlier paced runs had 1.8–3.1). Every run used `FP_IMAGE`, `LOADGEN_IMAGE` and
`VOLUME=fp0002sys-data`, and started from a fresh volume.

**New in the bench (committed with this section).**
- `loadgen run --body-bytes B` (`BODY_BYTES` in `run.sh`): pings are POSTs with a B-byte
  body, in the prefill and the measured runs.
- `loadgen flips` (`FLIP_WATCH=1`, `FLIP_INTERVAL_MS`): creates 5 checks of its own and
  flips one of them (`/fail`, then a success ping, ...) at random gaps of 0.5–1.5 × the
  interval. Each flip is timed from sending its ping until
  `GET /api/v1/checks/{id}/flips?limit=1` shows a new flip, polled every 5 ms. A flip
  row is only readable once committed, so this is ping-to-committed-and-visible,
  including the ping's HTTP round trip and up to 5 ms of polling.
- `loadgen reads` (`READS=C`, `READ_LIMIT`): C connections send
  `GET /api/v1/checks/{id}/pings?limit=L` back to back on random checks (ids from the
  paged `GET /api/v1/checks`), with the API key. The API caps `limit` at 100.
- `KEPT` sets `pings_kept_per_check` for the prefill and the measured runs.
- `bench/migrate.sh` with `bench/migration/build_v01.sql`: the migration measurement of
  step 5, below.

### Paced 20 000/s, 100 000 checks, with flips

`RATE=20000 FLIP_CHECKS=100 SAMPLE_SECS=2 bench/run.sh plain`, 30 s, 3 runs.

| Run | saved/s | 503s | p99 | flip delay max |
|---|---|---|---|---|
| 1 | 14 198 | 88 912 | 3.15 ms | 9.556 s |
| 2 | 11 727 | 155 821 | 4.09 ms | 12.920 s |
| 3 | 11 794 | 154 784 | 3.55 ms | 12.224 s |
| **mean** | **12 573** | | | |
| **median** | **11 794** | | | **max 12.920 s** |

| | mean | median | flip delay max |
|---|---|---|---|
| this run (3 runs) | 12 573 | 11 794 | 12.920 s |
| branch at `3d45905`, recorded above (10 runs) | 15 572 | 14 764 | 9.622 s |
| main, recorded above (10 runs) | 16 242 | 15 434 | 9.659 s |
| this run / main | 77% | 76% | +3.26 s |

CPU 93–94%, load RSS 129–137 MiB, 264–364 fail pings per run, no write or merge error.
**All three runs were slow-mode runs** of the bimodal pattern described above: per 2 s
interval the writer saved 3–7.5k/s for the first 16–18 s (the `new → up` flip phase of
the 100 000 new checks, each flip a `synchronous = FULL` commit) and 15–22k/s after. In
the earlier sessions the flip phase lasted 10–14 s in slow runs and ~4 s in fast runs.
The longer flip phase explains both the lower saved/s and the longer flip delay (the
queue wait of that phase). Whether it comes from the host (load 3.0–4.8 against
1.8–3.1 before) or from the code since `3d45905` is not separated: with three runs, no
fast run and no main run in this session, this result does not show a regression or
rule one out.

Run 1 per 2 s interval: `0 2947 7463 7463 4950 9950 7426 7463 19802 17413 19802 19802 19900 22277 19900 19802`.

### Retention under load, with flips

`PREFILL=1 DURATION=600 RETENTION_INTERVAL=60 CHECKS=10000 SAMPLE_SECS=2 FLIP_CHECKS=100 bench/run.sh plain`,
one run. Prefill: two rounds, 2 277 026 pings saved (~228 per check; the fair rerun
above had 2 282 561, main 2 309 661).

| | main (recorded) | branch after the lock fix (recorded) | **this run** |
|---|---|---|---|
| saved/s (600 s) | 12 158 | 30 459 | **31 216** |
| 20 s windows: min / median | 3 966 / 10 665 (37%) | 22 592 / 30 815 (73%) | **28 635 / 31 375 (91%)**, none below 70% |
| 2 s intervals: min saved/s | 0 | 5 000+ | **24 631** |
| "database is locked" log lines (merge / retention) | n/a | 0 / 1 | **0 / 0** |
| `ferroping_merge_errors_total` | n/a | 0 | **0** |
| flip delay max | 28.04 s | 5.87 s | **3.811 s** |
| p99 | 4.55 ms | 4.12 ms | 4.11 ms |
| DB file after stop | 224 264 192 B | 67 551 232 B | **65 519 616 B** |
| live data, (page_count − freelist_count) × page_size | not measured | 61 046 784 B | **61 030 400 B** (3 999 pages, 274 free, 16 KiB) |
| pings stored | not measured | 1 000 000 | **1 000 000** (exactly 100 per check, all in `pings_main`) |

Windows (same method as above: non-overlapping 20 s windows from the 2 s samples,
first and last sample dropped): `32.9k 32.3k 31.6k 30.6k 29.9k 28.6k 29.9k 29.1k 31.8k 32.3k 30.4k 31.1k 30.8k 32.1k 29.8k 32.3k 30.6k 31.6k 32.1k 32.6k 31.1k 31.6k 31.6k 30.1k 31.4k 32.1k 31.1k 32.4k 30.6k`.

Retention: 11 passes. The first after the start visited all 10 000 checks; every later
pass visited only the 100 flipping checks (as `4d0137e` intends) and deleted 7–16k
flips. No pass failed. The log has 6 `slow statement` warnings, all the per-check flip
`DELETE` of retention (70 rows each) taking 1.43–2.43 s: most likely the busy wait for
the write lock while a merge holds it; it no longer fails. Load RSS 96 MiB.

### Flip latency under light load (new)

`PREFILL=1 CHECKS=10000 RATE=10000 DURATION=305 SAMPLE_SECS=2 FLIP_WATCH=1 FLIP_INTERVAL_MS=1000 bench/run.sh plain`.
Background: 10 000 pings/s on 10 000 prefilled checks (1 288 034 pings, so every merge
trims), half the paced rate: all 10 001/s saved, no 503, server CPU 42%, ping p99
3.53 ms. The writer merges every 10 batches, about every 1.5 s at this rate.

| timed flips | not visible in 30 s | min | p50 | p90 | **p99** | **max** |
|---|---|---|---|---|---|---|
| 287 | 0 | 8.3 ms | 31.6 ms | 58.3 ms | **250.8 ms** | **282.8 ms** |

252 of 287 flips were visible within 50 ms, 35 took longer, 6 over 200 ms: those landed
while a merge held the write lock. The server's own `ferroping_flip_commit_delay_max_seconds`
(flip time to commit, no HTTP or polling) agrees: 0.279 s. The measured maximum is well
below the ~0.9 s full-load merge the spec names. There is no main number for this
measurement.

### Read path: `GET /api/v1/checks/{id}/pings?limit=100` (new)

4 reader connections, back to back, random checks, beside 5 000 pings/s with 200-byte
bodies; 60 s of reads. Every answer held 100 pings (36 901 bytes).

```
PREFILL=1 CHECKS=10000 BODY_BYTES=200 RATE=5000 DURATION=65 READS=4 SAMPLE_SECS=2 bench/run.sh plain
PREFILL=1 PREFILL_PINGS=10000 KEPT=10000 CHECKS=200 BODY_BYTES=200 RATE=5000 DURATION=65 READS=4 SAMPLE_SECS=2 bench/run.sh plain
```

| K (`pings_kept_per_check`) | checks | pings saved in prefill | DB after stop | **reads/s** | **p50** | **p99** | p99.9 | ping p99 | pings saved/s |
|---|---|---|---|---|---|---|---|---|---|
| 100 | 10 000 | 1 736 921 | 311 771 136 B | **803** | **4.54 ms** | **12.41 ms** | 17.35 ms | 5.82 ms | 5 001 (all) |
| 10 000 | 200 | 2 486 727 | 571 949 056 B | **2 010** | **1.71 ms** | **5.88 ms** | 8.81 ms | 4.32 ms | 5 001 (all) |

Server CPU 100% in both (the readers are not paced), and the ping load still saved
everything. The read cost does not grow with K: the K=10 000 history is 100× deeper per
check, yet reads were faster. The plan reads the newest rows from the `(check_seq, n)`
indexes and stops after 100 (no sort, `3708628`). The K=100 case is slower because its
reads touch 10 000 checks whose rows are spread over a 312 MB file (more cold pages per
read), while 200 checks' newest rows sit in a few hot pages. These are two shapes, not
a K sweep with everything else equal.

### Migration 0002 in Docker (new)

`bench/migrate.sh` (it builds the database and runs the steps below). The run recorded
here used the same steps from a scratch script before they were moved into
`bench/migrate.sh`. The committed script was then run once more end to end, on an
image rebuilt from the same commit (`sha256:093118c5…`): migration 11 497 ms, `VmHWM`
160 636 kB, cgroup at its limit with oom 0, volume peak 2 348 992 kB, healthy at ~17 s,
ping 200, 100 migrated pings read back.

- Database: `bench/migration/build_v01.sql` builds a 0001-schema file of
  1 207 173 120 B with sqlite3 on the host (16 KiB pages, WAL): 10 000 checks with
  UUID ids and ping keys, 2 000 000 pings with 500-character bodies (1 990 000 in
  `pings_main`, 10 000 staged in `pings_new`), and the `_sqlx_migrations` row for 0001
  (checksum = SHA-384 of `migrations/0001_init.sql`), so only 0002 is pending.
- Copied into a fresh volume; the branch image started on it with `--cpus=1
  --memory=1g`, the image's own `HEALTHCHECK --start-period=10m --interval=30s`.

| | result |
|---|---|
| migration time (`database migrations done`, `elapsed_ms`) | **11 759 ms** (the 0002 statement alone 8.9 s; 6 000 011 rows affected) |
| peak process memory (`VmHWM`) | **157 MiB** (160 740 kB) |
| container cgroup `memory.peak` | 1 GiB, the limit: page cache of the 2.3 GB file. `memory.events`: max 23 160, **oom 0, oom_kill 0**; anon 58 MiB after |
| peak disk of the volume (2 s samples) | **2 348 992 kB**: DB file 2 337 652 736 B + WAL 67 108 864 B. The file grew from 1.21 GB to 2.34 GB (1.94×) and keeps that size |
| health | `starting` (2 failed probes, "connection refused", while migrating) → **`healthy` at ~15 s; never `unhealthy`** |
| afterwards | ping `200 OK`; `GET .../pings` returned the new ping and the migrated ones (body, method, address, millisecond time); `n_pings` 201; `ferroping_checks_unreadable` 0, writer and merge errors 0 |

The container memory figure is not the program's: the cgroup charges the kernel's file
cache to the container, which filled to the limit and was reclaimed without any OOM.

### Against the §7 targets

| Target | Result |
|---|---|
| Retention scenario: no 20 s window below 70% of the run's median saved/s | **Pass (absolute)**: min 91% of median, none below 70% |
| No "database is locked" in the retention scenario (merge and retention) | **Pass (absolute)**: 0 log lines, `ferroping_merge_errors_total` 0, no failed retention pass |
| Paced 20 000/s: saved/s within 5% of main | **Fail vs recorded main numbers (cross-session, low confidence)**: 77% of main's mean, 76% of its median; also 80% of the branch's own earlier mean. All three runs were in the slow mode of the bimodal flip phase, with higher host load. Needs an interleaved main/branch rerun in one session before it can be called a regression |
| Flip latency: p99 and max reported; max ≤ main + 0.5 s | Light load: **p99 250.8 ms, max 282.8 ms (absolute: bounded, below the ~0.9 s merge)**. Paced: max 12.920 s, **fail vs recorded main numbers (cross-session, low confidence)** (main 9.659 s + 0.5 s); it is the queue wait of the longer flip phase above, not merge time. Retention: 3.811 s against main's 28.04 s, **pass vs recorded main numbers (cross-session, low confidence)** |
| DB size at the end of the retention scenario ≤ main | **Pass vs recorded main numbers (cross-session, low confidence)**: 65.5 MB file against main's 224.3 MB, with an equal prefill; live data 61.0 MB, 100 pings per check |
| Read path (not in §7) | K=100: p99 12.4 ms at 803 reads/s; K=10 000: p99 5.9 ms at 2 010 reads/s. No growth with K |
| Upgrade cost (not in §7; spec 6.7) | 1.2 GB / 2M pings migrate in 11.8 s, 157 MiB peak RSS, 1.94× disk; never unhealthy |

## 2026-12-04: interleaved paced runs, main vs ping storage 0002

Is the branch's paced saved/s really lower than main's? The branch-only session above
measured 77% of main, but across sessions. This time main and the branch ran in one
session, interleaved, and a short bisection followed.

**Setup.** Branch `feat/ping-storage-0002` at `1749837` (`run.sh` and loadgen from this
commit for every run). Main baseline built as before: `main` (`1ffff11`) with `36235fd`
cherry-picked in a throwaway worktree (`7cd2daa`, same tree as the earlier `e0aae75`,
other commit date). Each image was built from its own checkout's `Dockerfile`. Same host
and layout as above: Colima VM with 2 CPUs and 2 GiB, ferroping on CPU 0 with
`--cpus=1 --memory=1g`, the loadgen on CPU 1. Each run was one invocation of
`RATE=20000 FLIP_CHECKS=100 SAMPLE_SECS=2 bench/run.sh plain` (100 000 checks, 30 s),
with `FP_IMAGE`, `LOADGEN_IMAGE` and its own fresh volume. Host load (1 min) was read at
the start of each run.

| | image (`docker image inspect --format '{{.Id}}'`) |
|---|---|
| main + `36235fd` | `sha256:3a8e46402a2fbec738dadc979075dab73ef87853bb237b8bb0c921c0c6e73592` |
| branch HEAD `1749837` | `sha256:95bdf197e1fb0b799549a33dc50621a7e7e4e3fad18c8034d85f61b155cdb86c` |
| `bbf8e05` (before the merge lock fix) | `sha256:18aa5ca490b3e2f80a15ddc972dbaef9ddcc6e711f8443b47c5a3ed715b478b0` |
| `fa08c97` (merge `BEGIN IMMEDIATE`) | `sha256:ac2a308c3c98591a6512e48f53e8ffa75aacbbc230a7a3afc178a333169c5d91` |
| loadgen (all runs) | `sha256:a4d3ea509df584b423f2e8a156d931c7c28c1805c77ac04513c7e5cb014e89e9` |

**Mode.** The flip phase is the time from the first 2 s interval that saved over
1 000/s to the first interval that saved at least 15 000/s: the `new → up` flips of the
100 000 new checks, each committed with `synchronous = FULL`, at 5–7.5k/s. The runs fall
into three phase lengths:
- **fast**: ~8 s, no 503;
- **mid**: 10–12 s, some 503s;
- **slow**: 14 s or more, 60–115k 503s.

The earlier section's "fast" (no 503) corresponds to fast here plus one 10 s mid run.

### Main against the branch, ABBA

The run order was main, branch, branch, main, main, branch, branch, main, main, branch.

| Run | side | host load | saved/s | 2xx/s | p99 | 503s | flip delay max | flip phase | mode |
|---|---|---|---|---|---|---|---|---|---|
| 1 | main | 2.07 | 14 625 | 16 906 | 3.22 ms | 92 864 | 9.891 s | 14 s | slow |
| 2 | branch | 2.69 | 14 925 | 17 251 | 2.99 ms | 82 512 | 9.345 s | 14 s | slow |
| 3 | branch | 1.98 | 16 256 | 18 470 | 3.06 ms | 45 952 | 7.545 s | 12 s | mid |
| 4 | main | 2.09 | 19 454 | 20 002 | 3.13 ms | 0 | 4.096 s | 8 s | fast |
| 5 | main | 2.24 | 16 100 | 17 967 | 3.13 ms | 61 056 | 8.301 s | 12 s | mid |
| 6 | branch | 1.82 | 15 796 | 17 876 | 3.41 ms | 63 768 | 8.379 s | 14 s | slow |
| 7 | branch | 3.78 | 14 149 | 16 218 | 3.57 ms | 113 496 | 10.753 s | **16 s** | slow |
| 8 | main | 2.67 | 15 313 | 17 143 | 2.96 ms | 85 760 | 9.537 s | 14 s | slow |
| 9 | main | 2.49 | 18 093 | 19 596 | 2.98 ms | 12 169 | 5.859 s | 10 s | mid |
| 10 | branch | 2.75 | 15 046 | 17 333 | 2.88 ms | 80 088 | 9.226 s | 14 s | slow |

CPU 89–92%, 264–396 fail pings per run. In every run: write errors 0, merge errors 0,
`ferroping_ping_number_conflicts_total` 0 (branch).

| | main | branch | branch / main |
|---|---|---|---|
| mean | 16 717 | 15 234 | **91.1%** |
| median | 16 100 | 15 046 | **93.5%** |
| modes (fast / mid / slow) | 1 / 2 / 2 | 0 / 1 / 4 | |
| slow mode only, mean | 14 969 (2 runs) | 14 979 (4 runs) | **100.1%** |
| mid mode only, mean | 17 096 (2 runs) | 16 256 (1 run) | 95.1% |
| flip delay max | 9.891 s | 10.753 s | +0.86 s |

Within a mode the two builds save the same. After the flip phase both save
20–25k/s, as before. The whole gap comes from the mode mix: main had a fast run and two
mid runs, the branch one mid run, and the branch also had a 16 s flip phase. The
branch's median is below 95% of main's, so the bisection below was run.

### Bisection: `bbf8e05`, `fa08c97`, HEAD

Nine runs, interleaved in the order `bbf8e05`, `fa08c97`, HEAD, HEAD, `fa08c97`,
`bbf8e05`, `fa08c97`, `bbf8e05`, HEAD (runs 11–19). Same command, image and volume rules.

| Run | build | host load | saved/s | p99 | 503s | flip delay max | flip phase | mode |
|---|---|---|---|---|---|---|---|---|
| 11 | `bbf8e05` | 2.34 | 16 271 | 2.77 ms | 74 368 | 8.967 s | 14 s | slow |
| 12 | `fa08c97` | 1.96 | 16 431 | 2.90 ms | 59 248 | 8.032 s | 12 s | mid |
| 13 | HEAD | 1.98 | 15 262 | 3.26 ms | 90 888 | 9.793 s | 14 s | slow |
| 14 | HEAD | 2.13 | 17 157 | 2.91 ms | 37 016 | 7.053 s | 12 s | mid |
| 15 | `fa08c97` | 2.18 | 15 736 | 2.88 ms | 77 976 | 9.116 s | 14 s | slow |
| 16 | `bbf8e05` | 2.00 | 17 245 | 3.02 ms | 33 632 | 6.901 s | 12 s | mid |
| 17 | `fa08c97` | 1.93 | 16 108 | 3.06 ms | 52 352 | 7.866 s | 12 s | mid |
| 18 | `bbf8e05` | 1.98 | 15 038 | 3.06 ms | 78 808 | 9.111 s | 14 s | slow |
| 19 | HEAD | 2.26 | 13 031 | 3.29 ms | 115 184 | 9.498 s | **16 s** | slow |

| build | mean | median | modes (mid / slow) | slow-mode mean |
|---|---|---|---|---|
| `bbf8e05` | 16 185 | 16 271 | 1 / 2 | 15 654 |
| `fa08c97` | 16 092 (99.4% of `bbf8e05`) | 16 108 | 2 / 1 | 15 736 |
| HEAD | 15 150 (94.1% of `fa08c97`) | 15 262 | 1 / 2 | 14 146 |

**`fa08c97` does not cause the drop.** The first build with lower saved/s is HEAD, so
the drop, if it is real, comes after `fa08c97`. Of the commits after it, `2f4bc40`
only changes the migration SQL (it runs once, on an empty database, before the load)
and `3708628` only changes the read query, which the paced run never calls. That
leaves **`4d0137e`** (retention visits only checks with new flips) as the only
candidate by elimination. Its hot-path change is one `Relaxed` `fetch_add` per status
change in `transition()`, which is too small to add seconds. Retention's first pass
(it visits every check) runs at start, before the load. So no mechanism is known,
and this attribution is weak.

Over all 19 runs, the eight HEAD runs (mean 15 203, median 15 154) are against the
eleven runs of main, `bbf8e05` and `fa08c97` (mean 16 401): 92.7%. A Mann-Whitney test
gives p ≈ 0.08 two-sided, which is suggestive, not significant. The one pattern that
separates the builds is the **16 s flip phase**. It appeared in 2 of 8 HEAD runs here
(runs 7 and 19, the two lowest saved/s of the session) and in all 3 runs of the
`3708628` session (16–18 s). It never appeared in the 31 runs of main, `3d45905`,
`bbf8e05` and `fa08c97` across both sessions, whose phases were all 14 s or less.
Host load does not explain it alone: run 7 had the session's highest load (3.78), but
run 19 had 2.26. HEAD runs with a 14 s phase saved as much as main's (15 257 against
14 969).

### Was the 77% host noise?

**Mostly yes.** The 77% (mean 12 573) came from three runs, all with a 16–18 s flip
phase, under host load 3.0–4.8. In this session, at load 1.8–3.8, HEAD averaged
15 203 over eight runs. That is 91–93% of main in the same session, not 77%. Main
itself measured 16 717 here and 16 242 in the first paired session, so main is
stable. A gap of about 6–9% does remain, carried by the mode mix and by the
occasional 16 s flip phase seen only on code after `fa08c97`.

### Against §7: paced saved/s within 5% of main

**Not met in this session, and not shown to be a regression.** The branch got 91.1%
of main's mean and 93.5% of its median, over 5 runs per side. Same mode against same
mode it is equal (slow 100.1%, mid 95.1% on a single branch run). The previous paired
session gave 95.9% / 95.7%. Combining both paired sessions (15 main runs, mean 16 400;
10 branch runs at `3d45905` and 5 at HEAD, mean 15 459) gives 94.3%. The spread
between runs (13 031–19 454) is 3–4× the gap being judged. Settling it needs either a
benchmark without the bimodal `new → up` phase (for example, starting the measurement
after every check has had its first ping), or about 20 runs per side. If the 16 s
phase is real, the place to look is a build at `4d0137e` against `2f4bc40`.

## 2026-12-04: steady-state paced runs; isolating the flip-phase change

Two follow-ups to the interleaved session above. First, does `4d0137e` (retention visits
only checks with new flips) make the initial `new → up` phase longer? Second, a paced
benchmark without that phase, and with it the main against branch comparison again.

**Setup.** Same host and layout as above: Colima VM with 2 CPUs and 2 GiB, ferroping on
CPU 0 with `--cpus=1 --memory=1g`, the loadgen on CPU 1, nothing else running. Each run
was one invocation of `RATE=20000 FLIP_CHECKS=100 SAMPLE_SECS=2 bench/run.sh plain`
(100 000 checks, 30 s), with its own `FP_IMAGE`, a fresh volume and the host's 1-minute
load read at the start. Every image was built from its own worktree's `Dockerfile`.
The main baseline is `main` (`1ffff11`) with `36235fd` cherry-picked, as before.

| | image (`docker image inspect --format '{{.Id}}'`) |
|---|---|
| `2f4bc40` (parent of `4d0137e`) | `sha256:ce954e6ec545d2de869823c9cd2fd912c9c9ece6ab9965b7ecc8507d2c69379f` |
| `4d0137e` | `sha256:11596f85b2c324582b3f00d94d77ba2e5978de7def7f53b49151aedf673c351c` |
| main + `36235fd` | `sha256:36460ff449490f0fc31e728e3719c4ca0c003bf95722102a6f6f470151912546` |
| branch HEAD `907700c` | `sha256:c5400b8a5be4553d37cd00d0e6e75f594a50e225307cf3d467d70ee397e32f54` |
| loadgen (all runs; this commit's source) | `sha256:15673a540d31ab0d44b32125bfc76e3e2f86f998c73ef9e9eb373a7b9cc6b5a7` |

The loadgen's `run` subcommand is unchanged by this commit (only `warmup` was added), so
the `WARMUP=0` runs below measure what every earlier paced run measured.

### Does `4d0137e` slow the flip phase? No

**The diff.** On the ping path `4d0137e` adds one thing: `transition()` stamps
`check.flip_mark = FLIP_MARKS.fetch_add(1, Relaxed) + 1`. That runs once per status change,
under the check's DashMap shard lock that `apply_ping_then` already holds; it adds no
lock, no registry pass, no work in the writer or the scheduler. The counter is one
static cache line. Only the HTTP workers touch it, and with a 1-CPU limit they never run
in parallel, so the line cannot bounce between cores. `Check` grows by 8 bytes (100 000 ×
8 B = 0.8 MB more registry memory). Everything else in the commit is in retention. Its
first pass after a start still visits every check, before and after the commit, and the
next pass comes after `retention_interval_secs` (300 s), past the end of the run. So
during a run, retention does the same work on both builds. No mechanism was found.

**A/B, `2f4bc40` (A) against `4d0137e` (B), ABBA ×3 (A B B A A B B A A B B A), twice.**
In the first set (runs 1–12) the `/metrics` samples were lost. The worktree the script
ran from sat outside the paths Colima shares with the VM, so the sampler wrote inside
the VM. For that set the 503 count stands in for the phase: in the 19 runs of the
previous session, 0 503s meant an 8 s phase, about 50k a 12 s phase, 75–95k a 14 s
phase, and 113–115k a 16 s phase. The second set (runs 13–24) ran from the main
checkout with `WARMUP=0`, and has real samples. Flip phase, as above: from the first
2 s interval that saved over 1 000/s to the first that saved at least 15 000/s.

| Run | build | host load | saved/s | p99 | 503s | flip delay max | flip phase | mode |
|---|---|---|---|---|---|---|---|---|
| 1 | `2f4bc40` | 3.37 | 12 869 | 3.42 ms | 124 680 | 10.699 s | (≥16 s) | slow |
| 2 | `4d0137e` | 4.49 | 14 925 | 3.33 ms | 63 232 | 8.172 s | (12–14 s) | slow |
| 3 | `4d0137e` | 3.61 | 13 927 | 3.10 ms | 97 296 | 10.024 s | (14–16 s) | slow |
| 4 | `2f4bc40` | 3.17 | 14 758 | 2.60 ms | 90 236 | 9.702 s | (14 s) | slow |
| 5 | `2f4bc40` | 2.56 | 13 493 | 3.54 ms | 104 152 | 9.308 s | (14–16 s) | slow |
| 6 | `4d0137e` | 2.64 | 13 145 | 3.12 ms | 111 488 | 10.645 s | (16 s) | slow |
| 7 | `4d0137e` | 3.45 | 13 478 | 2.96 ms | 109 191 | 10.612 s | (16 s) | slow |
| 8 | `2f4bc40` | 3.33 | 14 927 | 2.49 ms | 96 196 | 9.972 s | (14–16 s) | slow |
| 9 | `2f4bc40` | 3.14 | 15 080 | 2.89 ms | 80 520 | 9.275 s | (14 s) | slow |
| 10 | `4d0137e` | 2.12 | 14 944 | 2.99 ms | 80 464 | 9.245 s | (14 s) | slow |
| 11 | `4d0137e` | 2.31 | 16 589 | 2.95 ms | 41 920 | 7.344 s | (12 s) | mid |
| 12 | `2f4bc40` | 2.43 | 15 335 | 2.85 ms | 77 784 | 9.123 s | (14 s) | slow |
| 13 | `2f4bc40` | 2.33 | 15 961 | 3.01 ms | 65 984 | 8.548 s | 14 s | slow |
| 14 | `4d0137e` | 2.41 | 15 587 | 2.93 ms | 76 672 | 9.080 s | 14 s | slow |
| 15 | `4d0137e` | 2.10 | 18 660 | 2.96 ms | 0 | 4.529 s | 10 s | fast |
| 16 | `2f4bc40` | 3.05 | 17 617 | 2.89 ms | 20 120 | 6.232 s | 10 s | mid |
| 17 | `2f4bc40` | 3.08 | 15 431 | 2.90 ms | 77 632 | 9.130 s | 14 s | slow |
| 18 | `4d0137e` | 3.18 | 15 107 | 2.69 ms | 79 229 | 9.127 s | 14 s | slow |
| 19 | `4d0137e` | 2.85 | 15 219 | 2.83 ms | 79 624 | 9.230 s | 14 s | slow |
| 20 | `2f4bc40` | 2.08 | 15 469 | 2.86 ms | 80 104 | 9.114 s | 14 s | slow |
| 21 | `2f4bc40` | 1.88 | 15 593 | 3.02 ms | 73 344 | 8.918 s | 14 s | slow |
| 22 | `4d0137e` | 3.26 | 16 119 | 2.91 ms | 46 736 | 7.580 s | 12 s | mid |
| 23 | `4d0137e` | 2.17 | 19 129 | 3.09 ms | 0 | 4.194 s | 8 s | fast |
| 24 | `2f4bc40` | 1.98 | 16 617 | 2.89 ms | 47 040 | 7.600 s | 12 s | mid |

(Phases in brackets are estimated from the 503 count.) Write errors, merge errors and
ping-number conflicts were 0 in every run.

| | `2f4bc40` | `4d0137e` | B / A |
|---|---|---|---|
| saved/s, runs 1–12: mean / median | 14 410 / 14 843 | 14 501 / 14 426 | 100.6% |
| saved/s, runs 13–24: mean / median | 16 115 / 15 777 | 16 637 / 15 853 | 103.2% |
| saved/s, all 12 per build: mean / median | 15 262 / 15 383 | 15 569 / 15 163 | **102.0%** |
| flip phase (measured, runs 13–24): mean / median | 13.0 s / 14 s | 12.0 s / 13 s | −1.0 s |
| 503s, all 12: mean / median | 78 149 / 78 944 | 65 488 / 77 951 | 83.8% |

**Verdict.** `4d0137e` makes neither the flip phase longer nor saved/s lower. On saved/s
it is +2.0% (Mann-Whitney p ≈ 0.95, permutation test on the mean p ≈ 0.64). On the
measured phase it is −1.0 s (p ≈ 0.6). The 95% interval of the saved/s difference is
roughly −4.5% to +8.5%, so an effect as large as the 6–9% gap seen before is unlikely.
No measured run had a 16 s phase. Two runs of the first set may have had one (by their
503 count), and both were `4d0137e` runs. But the slowest run of all, run 1, was
`2f4bc40`, and the first set ran at higher host load (2.1–4.5, against 1.9–3.3). The
16 s phases of the earlier sessions are best read as the slow end of the same host-noise
distribution, not as a property of code after `fa08c97`. No product change is proposed.

### Steady-state method (`WARMUP=1`, now the default)

`bench/run.sh` now runs a warm-up before each measured run, in the same ferroping
container:
1. `loadgen warmup` sends exactly one success ping per check, as fast as the server
   takes them, retrying a 503 after 50 ms.
2. The script then polls `/metrics` until four conditions hold:
   - `ferroping_writer_events_total` has grown by at least `CHECKS`;
   - that count is unchanged since the previous poll, 1 s earlier;
   - `ferroping_checks{status="new"}` is 0 or absent;
   - `ferroping_writer_queue_depth` is 0.
3. The 3 s pause, the idle RSS and the `w0` snapshot of the saved-event counter follow as
   before, so saved/s, the 2xx/503 counts, p99, the samples and the CPU figure now cover
   only the window after the burst.

The warm-up's figures go to `bench/out/<scenario>.warmup`. In this session it took
13–17 s, with 0 503s (the queue takes the 100 000 pings in about 2.3 s). Its
first-start retention pass, which visits every check, also falls inside the warm-up.
`WARMUP=0` gives the old behaviour.

**Why it is the default.** Every scenario's number should describe a running server.
Each check makes its `new → up` flip once in its life, so on a live server that phase
is rare. Here it is a startup transient. Its 8–16 s length is decided by host timing,
and it is what made paced runs bimodal. Results recorded before this section are
`WARMUP=0` numbers. Compare them only with `WARMUP=0` runs. Note also that
`flip_commit_delay_max` is a since-start maximum, so with the warm-up it includes the
warm-up burst (10–13 s here).

**Validation: three HEAD runs.** saved/s was 20 002, 20 002 and 20 002. p99 was 3.06,
3.06 and 3.08 ms, with 0 503s; the 2 s samples ranged from 17.3k to 22.4k. Before the
change, the twelve `WARMUP=0` runs of this session spread from 15 107 to 19 129 (range
4 022, ±12%), and the 22 paced runs of the earlier sessions from 13 031 to 19 454. After
it, three runs span 0 and the ten runs below span 3 (20 000–20 003), which is ±0.01%.

### Main against the branch, steady state

Order M H H M M H H M M H, `WARMUP=1` (default), otherwise as above.

| Run | build | host load | saved/s | p50 | p99 | p99.9 | 503s | CPU | warm-up |
|---|---|---|---|---|---|---|---|---|---|
| 28 | main | 2.46 | 20 002 | 0.55 ms | 3.17 ms | 4.69 ms | 0 | 81.8% | 16 s |
| 29 | HEAD | 2.59 | 20 002 | 0.64 ms | 3.20 ms | 5.49 ms | 0 | 83.5% | 16 s |
| 30 | HEAD | 2.24 | 20 000 | 0.56 ms | 3.08 ms | 6.19 ms | 0 | 82.7% | 17 s |
| 31 | main | 2.65 | 20 002 | 0.72 ms | 3.36 ms | 5.50 ms | 0 | 83.9% | 17 s |
| 32 | main | 2.40 | 20 003 | 0.70 ms | 3.26 ms | 5.15 ms | 0 | 82.5% | 17 s |
| 33 | HEAD | 2.35 | 20 002 | 0.65 ms | 3.07 ms | 6.35 ms | 0 | 85.5% | 16 s |
| 34 | HEAD | 2.04 | 20 003 | 0.59 ms | 3.09 ms | 5.63 ms | 0 | 86.0% | 17 s |
| 35 | main | 1.78 | 20 002 | 0.62 ms | 3.16 ms | 5.94 ms | 0 | 84.8% | 13 s |
| 36 | main | 2.26 | 20 003 | 0.69 ms | 3.05 ms | 5.76 ms | 0 | 78.9% | 17 s |
| 37 | HEAD | 1.86 | 20 002 | 0.70 ms | 3.08 ms | 5.45 ms | 0 | 89.7% | 17 s |

| | main | HEAD | HEAD / main |
|---|---|---|---|
| saved/s mean | 20 002.4 | 20 001.8 | **100.0%** |
| saved/s median | 20 002 | 20 002 | **100.0%** |
| saved/s range | 20 002–20 003 | 20 000–20 003 | |
| p99 mean | 3.20 ms | 3.10 ms | |
| p99.9 mean | 5.41 ms | 5.82 ms | |
| CPU (one `docker stats` reading mid-run), mean | 82.4% | 85.5% | +3.1 points |

Write errors, merge errors and ping-number conflicts were 0 in every run.

**Against §7 (paced saved/s within 5% of main): met.** HEAD saves 100.0% of main's paced
rate, by mean and by median, with no 503 on either side. In steady state, both builds
sustain 20 000 pings/s on one CPU, and saved/s equals the offered rate. The earlier
91–96% figures came from the flip-phase mix, not from steady-state throughput.

**What this does not show.** At 20 000/s both builds keep up, so this paced rate
cannot reveal a headroom difference. Two hints that HEAD has slightly less headroom:
- CPU is about 3 points higher, from one noisy reading per run.
- A short overload check (`RATE=0`, `WARMUP=1`; order M H H M M H, runs 38–43):

  | | saved/s, three runs | mean |
  |---|---|---|
  | main | 16 031, 15 172, 15 691 | 15 631 |
  | HEAD | 15 186, 15 025, 14 870 | 15 027 (96.1%) |

  Overload runs answer about 1 million 503s in 30 s, and that HTTP work lowers saved/s
  below the paced figure.

To measure the headroom itself, the next step is a paced run above 20 000/s (for
example `RATE=22000` and `RATE=24000`) with `WARMUP=1`.

## 2026-12-04: headroom above 20k/s, main against ping storage 0002

At 20 000/s both builds keep up (section above), so that rate cannot show a difference
in capacity. This session raises the paced rate until both fall behind.

**Setup.** Same host and layout as above: Colima VM with 2 CPUs and 2 GiB, ferroping on
CPU 0 with `--cpus=1 --memory=1g`, the loadgen on CPU 1. Each run was one invocation of
`RATE=<r> FLIP_CHECKS=100 SAMPLE_SECS=2 bench/run.sh plain` (100 000 checks, 30 s,
`WARMUP=1`), with a fresh volume. Per rate, 5 runs per build in the order
M H H M M H H M M H. Rates in the order run: 22 000, 24 000, 30 000, then 21 000 to
place the knee. Every image was built from its own worktree's `Dockerfile`.

| | image (`docker image inspect --format '{{.Id}}'`) |
|---|---|
| main `1ffff11` + `36235fd` | `sha256:c0331ca8ff3cd604de3beb2370f6c05623a0c8b16241adb047a998a907319492` |
| branch HEAD `9116424` | `sha256:7a4ed1900b7a6b19c5a93feb9957f0fbf68f5d7f5bcbf2ca946a950bfdd7fcab` |
| loadgen | `sha256:9381c1df07b3960e4d25cc81fbe7805584a176ec8f81a6fe10751783e4bb5d58` |

Besides `run.sh`'s own output, two side recorders ran per run (not part of `run.sh`):
- a sampler container on CPU 1 that read `/metrics` every second
  (`ferroping_writer_queue_depth`, `ferroping_pings_rejected_total`, events);
- `docker stats` streamed on the host. "CPU" below is the mean of its readings from
  3 s to 28 s into the load (about 50 readings), not the single mid-run reading.

"Queue max" is the largest writer queue depth seen during the load. The queue holds
100 000 events; once full, pings get 503. "Adj. saved/s" is (2xx count − queue max) / 30:
what was accepted minus what was still queued. It is finer-grained than saved/s
whenever the queue only grows (22k and up). Under backlog every batch is a full 5 000
events, so saved/s moves in steps of 5 000 / 30 ≈ 167. At 21k the queue drains and
refills, so queue max overstates the backlog at the end, and adj. is too low there.

### Per run

Runs numbered in their order within each rate. Write errors, merge errors and
ping-number conflicts were 0 in all 40 runs.

| Rate | Run | build | host load | saved/s | 2xx/s | 503s | p99 | CPU | queue max | adj. saved/s |
|---|---|---|---|---|---|---|---|---|---|---|
| 21k | 1 | main | 1.93 | 20 972 | 21 001 | 0 | 3.65 ms | 88.2% | 7 952 | 20 738 |
| 21k | 2 | HEAD | 1.84 | 20 967 | 21 002 | 0 | 3.36 ms | 87.5% | 10 074 | 20 667 |
| 21k | 3 | HEAD | 3.12 | 20 984 | 21 000 | 0 | 3.42 ms | 88.0% | 10 552 | 20 649 |
| 21k | 4 | main | 2.17 | 20 979 | 21 001 | 0 | 3.44 ms | 88.3% | 7 061 | 20 766 |
| 21k | 5 | main | 2.27 | 20 972 | 21 002 | 0 | 3.38 ms | 88.4% | 7 432 | 20 755 |
| 21k | 6 | HEAD | 2.73 | 20 974 | 21 001 | 0 | 3.33 ms | 88.4% | 9 488 | 20 686 |
| 21k | 7 | HEAD | 2.28 | 20 965 | 21 002 | 0 | 3.25 ms | 86.8% | 9 316 | 20 692 |
| 21k | 8 | main | 2.57 | 20 961 | 21 002 | 0 | 3.53 ms | 88.2% | 8 003 | 20 737 |
| 21k | 9 | main | 2.65 | 20 967 | 21 001 | 0 | 3.39 ms | 88.1% | 7 288 | 20 760 |
| 21k | 10 | HEAD | 3.20 | 20 809 | 21 003 | 0 | 3.37 ms | 87.5% | 10 189 | 20 664 |
| 22k | 1 | main | 1.92 | 21 811 | 22 002 | 0 | 3.43 ms | 90.8% | 12 448 | 21 588 |
| 22k | 2 | HEAD | 2.43 | 21 309 | 22 001 | 0 | 3.30 ms | 89.7% | 26 080 | 21 133 |
| 22k | 3 | HEAD | 2.89 | 20 647 | 22 000 | 0 | 3.34 ms | 93.1% | 48 283 | 20 391 |
| 22k | 4 | main | 2.36 | 21 305 | 22 002 | 0 | 3.35 ms | 89.3% | 22 681 | 21 247 |
| 22k | 5 | main | 2.25 | 21 640 | 22 002 | 0 | 3.11 ms | 92.0% | 19 888 | 21 340 |
| 22k | 6 | HEAD | 2.26 | 20 976 | 22 000 | 0 | 3.29 ms | 89.9% | 37 362 | 20 756 |
| 22k | 7 | HEAD | 2.32 | 21 480 | 22 002 | 0 | 3.30 ms | 92.2% | 22 321 | 21 258 |
| 22k | 8 | main | 1.98 | 21 647 | 22 002 | 0 | 3.42 ms | 90.2% | 17 546 | 21 418 |
| 22k | 9 | main | 1.97 | 20 978 | 22 001 | 0 | 3.55 ms | 89.9% | 31 273 | 20 959 |
| 22k | 10 | HEAD | 2.09 | 21 642 | 22 001 | 0 | 3.33 ms | 91.8% | 17 376 | 21 277 |
| 24k | 1 | main | 2.26 | 20 983 | 23 999 | 0 | 3.59 ms | 90.9% | 94 782 | 20 841 |
| 24k | 2 | HEAD | 3.50 | 20 822 | 23 877 | 3 672 | 3.34 ms | 94.3% | 100 000 | 20 544 |
| 24k | 3 | HEAD | 2.36 | 20 822 | 23 927 | 2 208 | 3.44 ms | 91.3% | 98 036 | 20 661 |
| 24k | 4 | main | 2.04 | 20 655 | 23 608 | 11 744 | 3.67 ms | 90.8% | 99 160 | 20 304 |
| 24k | 5 | main | 2.23 | 20 656 | 23 714 | 8 632 | 3.66 ms | 91.8% | 100 000 | 20 382 |
| 24k | 6 | HEAD | 2.51 | 20 491 | 23 490 | 15 361 | 3.23 ms | 92.8% | 96 888 | 20 262 |
| 24k | 7 | HEAD | 2.28 | 20 830 | 23 915 | 2 577 | 3.12 ms | 92.3% | 91 824 | 20 583 |
| 24k | 8 | main | 2.88 | 21 510 | 24 001 | 0 | 3.32 ms | 92.5% | 76 186 | 21 177 |
| 24k | 9 | main | 1.95 | 20 653 | 23 822 | 5 328 | 3.42 ms | 93.5% | 97 267 | 20 581 |
| 24k | 10 | HEAD | 3.00 | 20 491 | 23 767 | 7 072 | 3.31 ms | 92.1% | 98 060 | 20 499 |
| 30k | 1 | main | 2.05 | 19 838 | 22 840 | 214 880 | 3.39 ms | 95.3% | 100 000 | 19 507 |
| 30k | 2 | HEAD | 2.26 | 19 364 | 22 531 | 224 099 | 3.44 ms | 92.2% | 100 000 | 19 198 |
| 30k | 3 | HEAD | 1.75 | 19 506 | 22 817 | 215 416 | 3.34 ms | 95.8% | 100 000 | 19 484 |
| 30k | 4 | main | 2.83 | 19 529 | 22 695 | 219 197 | 3.56 ms | 92.0% | 100 000 | 19 362 |
| 30k | 5 | main | 2.19 | 19 532 | 22 634 | 221 000 | 3.46 ms | 92.2% | 100 000 | 19 302 |
| 30k | 6 | HEAD | 2.12 | 19 174 | 22 273 | 231 860 | 3.39 ms | 94.8% | 100 000 | 18 940 |
| 30k | 7 | HEAD | 1.82 | 20 034 | 23 090 | 207 216 | 3.47 ms | 94.2% | 100 000 | 19 758 |
| 30k | 8 | main | 2.36 | 20 011 | 23 109 | 206 745 | 3.49 ms | 92.8% | 100 000 | 19 777 |
| 30k | 9 | main | 2.21 | 20 182 | 23 222 | 203 342 | 3.39 ms | 95.3% | 100 000 | 19 890 |
| 30k | 10 | HEAD | 2.38 | 19 536 | 22 737 | 217 917 | 3.42 ms | 96.5% | 100 000 | 19 404 |

### Per rate

Mann-Whitney is exact and two-sided, 5 against 5. The CI is a 95% bootstrap of the
ratio of means.

| Rate | saved/s main: mean / median | saved/s HEAD: mean / median | HEAD / main (mean) | MW p | 95% CI | adj. HEAD / main | CPU main / HEAD | queue max main / HEAD | 503s main / HEAD |
|---|---|---|---|---|---|---|---|---|---|
| 21k | 20 970 / 20 972 | 20 940 / 20 967 | 99.9% | 0.91 | 99.5–100.0% | (99.6%) | 88.2 / 87.6% | 7 547 / 9 924 | 0 / 0 |
| 22k | 21 476 / 21 640 | 21 211 / 21 309 | 98.8% | 0.31 | 96.9–100.6% | 98.4% | 90.4 / 91.3% | 20 767 / 30 284 | 0 / 0 |
| 24k | 20 891 / 20 656 | 20 691 / 20 822 | 99.0% | 0.53 | 97.4–100.5% | 99.3% | 91.9 / 92.6% | 93 479 / 96 962 | 5 141 / 6 178 |
| 30k | 19 818 / 19 838 | 19 523 / 19 506 | 98.5% | 0.22 | 96.9–100.2% | 98.9% | 93.5 / 94.7% | 100 000 / 100 000 | 213 033 / 219 302 |

Pooled over the three rates where both fall behind (22k, 24k, 30k), the mean of the
per-rate ratios is **98.8%**. A permutation test that shuffles labels only within each
rate gives p ≈ 0.037 (bootstrap 95% CI 97.8–99.8%). Adj. saved/s gives 98.9%,
p ≈ 0.033 (CI 98.0–99.8%). No single rate is significant on its own; the pooled
result is just under 0.05.

### Where each build stops keeping up

- **21 000/s: both keep up.** The queue drains to 0 again and again during the load.
  Saved/s is within 0.2% of the offered rate on both builds (one HEAD run 0.9%); the
  small shortfall is what was still queued when the window closed. No 503s.
- **22 000/s: neither keeps up.** In all ten runs the queue only grows: by the end of
  30 s it holds 12k–31k events on main and 17k–48k on HEAD. Neither run answered a 503
  yet, only because the queue holds 100 000 events. A longer run would reach 503s.
- **24 000/s: the queue fills** within the 30 s on almost every run, and 503s start
  (0–15k per run, on both builds).
- So the knee is between 21k and 22k on both builds. Maximum sustained saved/s, with
  the queue full of backlog: main about 21.3–21.5k, HEAD about 21.0–21.2k (22k row).
  At 30k, the HTTP work for about 210 000 503s per run takes CPU from the writer, and
  saved/s falls to about 19.8k (main) and 19.5k (HEAD).

### Mechanism (where the 1–1.5% goes)

At 21k, where both keep up, HEAD's queue peaks are about 2 400 events (≈ 0.11 s of
input) higher than main's, with the same mean CPU. The 1 s queue samples show a
saw-tooth on HEAD that reaches 7–10k every few seconds, which fits `merge_staged`
running every `MERGE_EVERY_BATCHES` (10) batches. Each merge moves about 50 000 rows
from `pings_new` into `pings_main` on the writer's own connection, so for its length
the writer saves nothing new. Main writes each ping once, into one indexed table; HEAD
writes it twice (staged, then merged) and deletes the staged copy. In these runs the
database starts empty and every `pings` index page stays in cache, so main does not pay
the random index-page writes that 0002 was built to avoid (see "ping storage 0002
before/after"). This setup is therefore main's best case, and the ~1.2% is the fixed
cost of the second write while the writer is the bottleneck.

A possible fix, not tried: defer the merge while the writer has a backlog, for example
skip it while `writer_queue_depth` is above one batch, up to a cap on staged rows
(e.g. 3× the usual 50 000), so that a merge never stalls the writer under backlog and
still always runs. Merging every 20 batches instead of 10 would halve the number of
merge starts at a higher peak per merge. Both would need the merge-stall and flip-delay
measurements repeated.

### Verdict

**Against §7 (paced saved/s within 5% of main): met at every rate measured.** HEAD/main
is 99.9% at 21k, 98.8% at 22k, 99.0% at 24k and 98.5% at 30k. Every 95% interval has
its lower end at 96.9% or above. Both builds stop keeping up between 21 000 and
22 000 pings/s on one CPU; neither has more headroom than the other in a way that
changes that knee. Pooled, HEAD is about 1.2% slower when the writer is saturated
(p ≈ 0.04). That is a real but small cost, within the §7 budget. The earlier overload
figure of 96.1% (`RATE=0`, 3 runs each) is not repeated here: paced at 30k, 5 runs
each, the ratio is 98.5%. p99 latency is not worse on HEAD (3.3–3.4 ms against
3.4–3.5 ms). CPU differs by at most 1.2 points, not the 3 points of the single
readings above.

## 2026-12-05: merge cadence spike (every 10 / 20 batches, defer on backlog)

The headroom section above found HEAD about 1.2% slower than pre-0002 main when the
writer is saturated, and guessed that the cause is `merge_staged` stalling the writer
every 10 batches. This spike tests whether merging less often, or not merging while
the writer is behind, buys back more than 1% of saturated saved/s, while keeping the
merge's hold on the write lock (and so the delay of a flip that arrives meanwhile)
under about 0.9 s.

**Spike build (throwaway, not committed).** One image from `2d9e229` with two changes
in `tasks/writer/mod.rs`: the merge cadence read from environment variables, and one
log line per merge with its duration (time inside `merge_staged`), rows moved, rows
staged since the last merge, queue length, and the largest flip commit wait since the
previous merge. Three configurations, each a one-line image on top of it (`ENV` only):

| | cadence | image |
|---|---|---|
| A | every 10 batches (same as `main`) | `sha256:17f0dcd7e79e417cf16233076a9b4b2ed1af83e93d924916faa3760efdd3bf27` |
| B | every 20 batches | `sha256:5b0b506665662205fbea6553a9fdd03b867ef24e4f0daef20a1efe883f971642` |
| C | every 10 batches, but skipped while a full batch (≥ `writer_batch_max`, 5 000 events) is already queued, unless 150 000 pings are staged | `sha256:56b1b35683d00458da8382cf017984170cc6cafe649eb5fd19728e5a9cff4d09` |
| loadgen | | `sha256:f57e3815feb37ab9106294ae40bbeb24e0a98565737c6d222ea7d29af83f9df0` |

C re-checks after every batch once 10 have passed, so under a constant backlog it
merges only at the cap (every ~30 batches). A fourth configuration (every 40) was
planned only if B looked promising; it did not, so it was not run.

**Runs.** Same host and layout as the headroom section. `RATE=<r> DURATION=60
FLIP_CHECKS=100 SAMPLE_SECS=2 WARMUP=1 bench/run.sh plain`, 100 000 checks, fresh
volume per run, 5 runs per configuration per rate, interleaved in the order
A B C, B C A, C A B, A B C, B C A. `DURATION=60` (not 30) halves the ~167/s step that
full 5 000-event batches put on saved/s. Merge figures count only merges logged inside
the load window. "Flip wait max" is the largest commit wait of a flip in the window
(the first in-window merge's figure is left out: it still covers the warm-up's 100 000
`new → up` flips). Under backlog it is dominated by the queue, not by the merge.
Write errors, merge errors and ping-number conflicts: 0 in all 33 runs (plus one
30 s smoke run of C, not counted).

### Per run

| Rate | Run | config | host load | saved/s | adj. saved/s | 503s | CPU | queue max | merges | merge mean / max | flip wait max |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 22k | 1 | A | 2.51 | 21 069 | 20 987 | 0 | 90.8% | 60 856 | 25 | 343 / 420 ms | 2.9 s |
| 22k | 2 | B | 2.82 | 20 903 | 20 741 | 0 | 90.4% | 75 629 | 12 | 682 / 752 ms | 3.4 s |
| 22k | 3 | C | 2.08 | 20 572 | 20 413 | 375 | 92.5% | 94 902 | 9 | 829 / 1021 ms | 4.2 s |
| 22k | 4 | B | 2.97 | 20 901 | 20 770 | 0 | 90.4% | 73 873 | 12 | 668 / 749 ms | 3.3 s |
| 22k | 5 | C | 2.65 | 20 991 | 20 840 | 0 | 91.2% | 75 136 | 9 | 796 / 1008 ms | 3.0 s |
| 22k | 6 | A | 2.25 | 20 823 | 20 740 | 0 | 91.5% | 69 280 | 24 | 345 / 417 ms | 3.0 s |
| 22k | 7 | C | 1.96 | 20 492 | 20 351 | 2 878 | 93.5% | 96 153 | 9 | 844 / 1018 ms | 4.0 s |
| 22k | 8 | A | 1.92 | 20 662 | 20 661 | 0 | 91.3% | 80 416 | 24 | 349 / 475 ms | 3.5 s |
| 22k | 9 | B | 2.49 | 21 068 | 20 892 | 0 | 90.7% | 66 601 | 12 | 678 / 766 ms | 2.9 s |
| 22k | 10 | A | 3.04 | 20 738 | 20 688 | 0 | 92.7% | 74 256 | 24 | 345 / 419 ms | 3.2 s |
| 22k | 11 | B | 2.07 | 20 734 | 20 551 | 0 | 92.3% | 86 986 | 12 | 677 / 751 ms | 3.7 s |
| 22k | 12 | C | 2.09 | 20 569 | 20 427 | 0 | 92.2% | 94 440 | 9 | 851 / 1039 ms | 3.8 s |
| 22k | 13 | B | 2.83 | 20 487 | 20 359 | 1 288 | 91.0% | 97 266 | 12 | 680 / 742 ms | 4.2 s |
| 22k | 14 | C | 2.02 | 21 150 | 20 925 | 0 | 92.1% | 67 168 | 10 | 722 / 1015 ms | 2.8 s |
| 22k | 15 | A | 1.69 | 21 402 | 21 403 | 0 | 89.7% | 38 624 | 25 | 345 / 413 ms | 1.9 s |
| 30k | 1 | A | 2.69 | 19 758 | 19 759 | 514 513 | 93.7% | 100 000 | 23 | 369 / 447 ms | 5.5 s |
| 30k | 2 | B | 1.90 | 19 672 | 19 575 | 526 600 | 95.2% | 100 000 | 11 | 694 / 761 ms | 5.3 s |
| 30k | 3 | C | 2.00 | 19 517 | 19 357 | 538 656 | 91.8% | 100 000 | 7 | 1019 / 1081 ms | 5.6 s |
| 30k | 4 | B | 2.72 | 19 837 | 19 671 | 519 833 | 95.0% | 100 000 | 11 | 699 / 768 ms | 5.2 s |
| 30k | 5 | C | 2.00 | 19 589 | 19 466 | 532 082 | 92.1% | 100 000 | 7 | 1011 / 1057 ms | 5.7 s |
| 30k | 6 | A | 2.27 | 19 502 | 19 420 | 534 927 | 93.1% | 100 000 | 23 | 361 / 427 ms | 5.4 s |
| 30k | 7 | C | 1.98 | 19 267 | 19 194 | 549 060 | 94.5% | 100 000 | 7 | 1007 / 1042 ms | 5.7 s |
| 30k | 8 | A | 2.08 | 19 428 | 19 323 | 540 655 | 95.5% | 100 000 | 23 | 346 / 409 ms | 5.4 s |
| 30k | 9 | B | 2.28 | 17 923 | 17 743 | 635 504 | 97.0% | 100 000 | 10 | 726 / 843 ms | 6.2 s |
| 30k | 10 | A | 7.13 | 19 175 | 19 090 | 555 272 | 95.3% | 100 000 | 23 | 367 / 440 ms | 5.4 s |
| 30k | 11 | B | 4.32 | 19 100 | 18 976 | 561 544 | 93.9% | 100 000 | 11 | 703 / 759 ms | 5.5 s |
| 30k | 12 | C | 6.38 | 19 176 | 19 065 | 556 167 | 92.7% | 100 000 | 7 | 1014 / 1070 ms | 5.8 s |
| 30k | 13 | B | 3.95 | 19 343 | 19 229 | 546 191 | 95.0% | 100 000 | 11 | 699 / 759 ms | 5.4 s |
| 30k | 14 | C | 2.85 | 19 002 | 18 836 | 569 905 | 91.3% | 100 000 | 7 | 1015 / 1062 ms | 5.9 s |
| 30k | 15 | A | 2.94 | 18 845 | 18 846 | 569 278 | 91.7% | 100 000 | 22 | 364 / 434 ms | 5.5 s |

Host load rose to 4–7 during runs 10–13 at 30k (other processes on the Mac); the
interleaving spreads it over all three configurations.

### Per configuration

Mann-Whitney is exact and two-sided, 5 against 5; the CI is a 95% bootstrap of the
ratio of means. Merge p99 is over all in-window merges of the 5 runs pooled.

| Rate | config | saved/s mean / median | vs A (mean) | MW p | 95% CI | adj. vs A | merges per run | merge p50 / p99 / max | share of time in merge | flip wait max (mean of runs) | 503s (mean) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 22k | A | 20 939 / 20 823 | | | | | 24.4 | 323 / 420 / 475 ms | 14.0% | 2.9 s | 0 |
| 22k | B | 20 819 / 20 901 | 99.4% | 0.69 | 98.0–100.8% | 98.9% | 12.0 | 693 / 752 / 766 ms | 13.5% | 3.5 s | 258 |
| 22k | C | 20 755 / 20 572 | 99.1% | 0.31 | 97.6–100.6% | 98.5% | 9.2 | 953 / 1 039 / 1 039 ms | 12.4% | 3.5 s | 651 |
| 30k | A | 19 342 / 19 428 | | | | | 22.8 | 343 / 440 / 447 ms | 13.7% | 5.4 s | 542 929 |
| 30k | B | 19 175 / 19 343 | 99.1% | 1.00 | 95.5–102.2% | 98.7% | 10.8 | 710 / 768 / 843 ms | 12.7% | 5.5 s | 557 934 |
| 30k | C | 19 310 / 19 267 | 99.8% | 1.00 | 98.2–101.6% | 99.5% | 7.0 | 1 007 / 1 081 / 1 081 ms | 11.8% | 5.8 s | 549 174 |

Pooled over both rates (rate-stratified permutation test, bootstrap CI):
- B / A: saved/s 99.3% (p ≈ 0.54, CI 97.3–101.0%); adj. 98.8% (p ≈ 0.29).
- C / A: saved/s 99.5% (p ≈ 0.43, CI 98.3–100.7%); adj. 99.0% (p ≈ 0.15).

**Light load, flip latency.** `PREFILL=1 CHECKS=10000 RATE=10000 FLIP_WATCH=1
FLIP_INTERVAL_MS=1000 DURATION=120`, one run each. All three save 10 001/s.

| config | timed flips | flip visible p50 / p99 / max | merges | rows per merge | merge p50 / max | flip_commit_delay_max |
|---|---|---|---|---|---|---|
| A | 112 | 31 / 236 / 248 ms | 65 | 18 541 | 191 / 227 ms | 0.244 s |
| B | 107 | 33 / 319 / 320 ms | 32 | 36 753 | 286 / 322 ms | 0.315 s |
| C | 111 | 32 / 233 / 238 ms | 65 | 18 404 | 184 / 220 ms | 0.231 s |

C never deferred here (the queue never held a full batch), so it behaved as A. B's
merges are twice as large and its worst flip waits ~70 ms longer: the flip tail is the
merge.

### What this shows

- **No configuration gains anything.** Every ratio is below 100% (99.1–99.8%), none is
  significant, and every CI includes 100%. +1% lies inside a CI only at 30k (upper
  ends 102.2% for B, widened by one slow B run at 17 923/s, and 101.6% for C); pooled,
  the upper ends are 101.0% (B) and 100.7% (C), with point estimates below 100%.
- **A merge costs the same per row however large it is.** About 7 µs per moved row in
  A, B and C (6.5–7.3), so a merge takes ~0.35 s per 50 000 rows, ~0.7 s per 100 000
  and ~1.0 s per 150 000. Batching merges saves only a little fixed cost: the time
  spent merging drops from 14.0% to 12.4% (22k) and from 13.7% to 11.8% (30k), but
  saved/s does not rise with it. Our guess is that the larger `pings_new` (2–3× the
  rows) makes each batch's insert and the merge's own scans costlier; the spike did
  not measure that.
- **Lock time.** A's merges stay at or under 0.48 s. B's reach 0.77–0.84 s, just under
  the 0.9 s budget. C's 150 000-row merges take 1.0–1.08 s, over it. A lower cap would
  bring C back under 0.9 s, but then C is B with extra logic.
- **The deferral makes the queue worse, not better.** At 22k, C's queue max averaged
  86k against A's 65k, and C and B answered 503s in some runs where A answered none.

### Verdict

**Tried and not kept.** Merging every 20 batches or deferring the merge on a backlog
does not recover the ~1.2% the 0002 merge costs at saturation (99.1–99.8% of the
every-10 baseline, all n.s.), and it raises the longest write-lock hold from ~0.45 s to
~0.8 s (every 20) or ~1.05 s (defer, cap 150k). The merge stays every 10 batches.

## 2026-12-05: TLS and Caddy on ping storage 0002

The first table's TLS and Caddy rows were measured on 2026-12-02 with v0.1.0, before the
hardened accept loop and before ping storage 0002. This re-measures both on the current
code, in the same scenario, so the README can quote current numbers.

| | |
|---|---|
| Code | `92836ddc22a514c4c22c76bc563efcd4470fbe0c` (main; the branch it was run from differs only in docs) |
| ferroping image | `sha256:20fa8a14474da2aba3f67d935ea3877658057adb83026439f1e71b333d427193` |
| loadgen image | `sha256:1cebb48b2c1442ac64805b1f3207980c3623022299eeb0a3a792d363f41c6bf3` |
| Caddy | `caddy:2` = v2.11.9 (as on 2026-12-02), `sha256:4851e54a46b206517c574821bb5cc67f170d2156041e9fbc4c9193b45e84a75b` |
| Host | same Mac, Colima VM with 2 CPUs and 2 GiB; 1-minute host load 1.9–2.4 at the start of each invocation |

**Scenario.** Exactly the 2026-12-02 one: `bench/run.sh plain tls caddy`, 100 000 checks,
overload (`RATE=0`), concurrency 64, 30 s per scenario, one fresh volume per invocation
shared by the three scenarios in that order. So TLS and Caddy start on checks that are
already `up` (plain ran first) and a database that already holds plain's pings, as then.

**WARMUP.** `WARMUP=1` is now the default; the 2026-12-02 rows predate it, so they are
`WARMUP=0`. For TLS and Caddy the choice hardly matters: plain has already flipped every
check `new → up`, and the warm-up only adds 100 000 pings first. Both were run, 3
invocations each, interleaved (0, 1, 0, 1, 0, 1). The headline uses `WARMUP=0`, the
original scenario. CPU is the mean of ~13 `docker stats` readings from 3 s to 28 s of
the load window (the script's own single mid-run reading of ferroping gave 99–100% for
TLS and 40–49% in the Caddy runs). RSS is the process alone, mid-run. Write
errors, merge errors and ping-number conflicts: 0 in all 18 scenario runs.

### Per run

| WARMUP | Run | Scenario | req/s | 2xx/s | **saved/s** | p50 | p99 | ferroping CPU | Caddy CPU | RSS idle / load | Caddy RSS |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 0 | 1 | TLS | 43 101 | 17 685 | **14 500** | 0.82 ms | 4.44 ms | 98.9% | | 94 / 153 MiB | |
| 0 | 2 | TLS | 45 503 | 18 095 | **14 833** | 0.80 ms | 4.42 ms | 99.1% | | 100 / 142 MiB | |
| 0 | 3 | TLS | 43 108 | 17 666 | **14 500** | 0.82 ms | 4.41 ms | 98.7% | | 100 / 161 MiB | |
| 1 | 1 | TLS | 45 219 | 17 833 | **14 666** | 0.80 ms | 4.50 ms | 99.3% | | 95 / 143 MiB | |
| 1 | 2 | TLS | 46 028 | 18 000 | **14 833** | 0.80 ms | 4.43 ms | 98.8% | | 96 / 134 MiB | |
| 1 | 3 | TLS | 45 117 | 17 348 | **14 166** | 0.80 ms | 4.32 ms | 99.1% | | 95 / 132 MiB | |
| 0 | 1 | Caddy | 7 861 | 7 861 | **7 840** | 7.12 ms | 21.52 ms | 42.5% | 56.1% | 99 / 117 MiB | 60 MiB |
| 0 | 2 | Caddy | 7 929 | 7 929 | **7 883** | 7.02 ms | 21.58 ms | 41.7% | 56.9% | 94 / 131 MiB | 60 MiB |
| 0 | 3 | Caddy | 7 932 | 7 932 | **7 841** | 7.03 ms | 21.69 ms | 41.8% | 56.9% | 99 / 121 MiB | 59 MiB |
| 1 | 1 | Caddy | 7 879 | 7 879 | **7 810** | 7.13 ms | 21.15 ms | 42.7% | 56.1% | 106 / 123 MiB | 59 MiB |
| 1 | 2 | Caddy | 7 898 | 7 898 | **7 822** | 7.08 ms | 21.26 ms | 42.0% | 57.2% | 108 / 121 MiB | 59 MiB |
| 1 | 3 | Caddy | 7 849 | 7 849 | **7 724** | 7.15 ms | 21.10 ms | 42.7% | 56.0% | 108 / 118 MiB | 59 MiB |

Saved/s moves in steps of ~167/s here (full 5 000-event batches over 30 s), so the TLS
values 14 166 / 14 500 / 14 666 / 14 833 are neighbouring steps. Spread of saved/s
within each group of three: TLS 2.3% (`WARMUP=0`) and 4.6% (`WARMUP=1`), Caddy 0.5% and
1.3%, so three runs each were enough.

### Summary, against 2026-12-02

| Scenario | | req/s | 2xx/s | **saved/s** (mean / median) | p50 | p99 | ferroping CPU | RSS under load |
|---|---|---|---|---|---|---|---|---|
| TLS (cert files) | 2026-12-02 | 62 400 | 18 300 | **15 200** | 0.58 ms | 3.9 ms | 98% | |
| | now, `WARMUP=0` | 43 900 | 17 800 | **14 600 / 14 500** | 0.82 ms | 4.4 ms | 99% | 142–161 MiB |
| | now, `WARMUP=1` | 45 500 | 17 700 | **14 560 / 14 670** | 0.80 ms | 4.4 ms | 99% | 132–143 MiB |
| Behind Caddy (same CPU) | 2026-12-02 | 8 200 | 8 200 | **8 100** | 6.7 ms | 21.6 ms | 39% (Caddy 60%) | |
| | now, `WARMUP=0` | 7 910 | 7 910 | **7 855 / 7 841** | 7.0 ms | 21.6 ms | 42% (Caddy 57%) | 117–131 MiB (Caddy 59–60) |
| | now, `WARMUP=1` | 7 880 | 7 880 | **7 785 / 7 810** | 7.1 ms | 21.2 ms | 42% (Caddy 56%) | 118–123 MiB (Caddy 59) |

Plain HTTP in the same invocations, as a control for the host: with `WARMUP=1`, 53 900
req/s, 17 900 2xx/s, **14 600 saved/s** (14 500–14 666), p99 4.1–4.4 ms, against 68 600 /
19 700 / 16 700 on 2026-12-02. With `WARMUP=0` plain saves only 7 500–7 900/s: its
window includes the 100 000 one-time `new → up` flips, each committed with
`synchronous = FULL` (why `WARMUP=1` became the default). TLS and Caddy never pay this,
because plain runs before them.

### What this shows

- **TLS and Caddy work on the current build.** No errors, no failed batches, and the
  same shape as on 2026-12-02.
- **Saved/s is close to the old rows: TLS ~96%, Caddy ~97%** of the 2026-12-02 figures.
  These are different days on a laptop host, and the runs then used Docker's own VM,
  now Colima. The plain control is ~87% of its old figure on the same host today, so a
  few percent either way is not a code change.
- **TLS answers ~30% fewer requests per second** (43.9–46.0k against 62.4k), mostly
  rejected ones: 2xx/s is only ~3% lower. Under overload most requests get a fast 503,
  so req/s mostly measures the cost of that path, which the hardened accept loop and
  the security headers raised (see "Regression status" in the 2026-12-03 section). A
  cheaper 503 path would raise req/s more than saved/s. p50 rose from 0.58 to 0.80 ms
  and p99 from 3.9 to 4.4 ms.
- **TLS now saves as much as plain** (14 600/s each, `WARMUP=1`). On 2026-12-02 it saved
  91% of plain. Fewer rejected requests per second leave the writer about the same CPU.
- **Behind Caddy nothing has changed.** Caddy on the same CPU is still the limit:
  ferroping uses ~42% of the core and nothing is rejected (2xx/s = req/s), so saved/s
  follows the requests Caddy forwards. Latency is Caddy's (p99 ~21.5 ms, as then).

## 2026-12-05: Caddy over a Unix socket

**Question.** How much does ferroping gain behind Caddy when Caddy reaches it over a
Unix socket instead of TCP, with the same CPU layout?

### Method

- New scenario `caddy-unix` in `bench/run.sh` (not in the default list). ferroping
  listens on `unix:/sock/ferroping.sock` in a second named volume (`SOCK_VOLUME`, default
  `fpbench-sock`), mounted in both containers; Caddy has
  `reverse_proxy unix//sock/ferroping.sock`. Everything else is the `caddy` scenario:
  Caddy 2.11.9 with `tls internal`, both pinned to CPU 0, the load generator on CPU 1.
- The volume's root is chowned to 65532 (the image's user) by a one-off container, so
  ferroping can create the socket. ferroping creates it `srwxr-xr-x` (umask 022), owned by
  65532; Caddy runs as root, so it can connect. A proxy that does not run as root or as
  65532 could not (connecting needs write permission on the socket).
- With no TCP port, the health wait and every `/metrics` read go through Caddy
  (`MURL=https://fpb-caddy`). saved/s still comes from ferroping's own writer counter.
- **Client IPs.** `client_ip` trusts a Unix-socket peer (it has no address) and takes the
  rightmost `X-Forwarded-For` entry that is not in `trusted_proxies`. Caddy does not
  trust incoming `X-Forwarded-For` by default and replaces it with the client's address,
  so `caddy-unix` sets no `FERROPING_TRUSTED_PROXIES`. Checked: a ping sent through Caddy
  with `X-Forwarded-For: 6.6.6.6` was stored with the sender's container address.
- Image from `a1343b1` (ping storage 0002), 100 000 checks, `WARMUP=1`, concurrency 64,
  30 s. Each invocation creates fresh checks and runs both scenarios on the same volume;
  the order alternates (caddy first in invocations 1, 3, 5, caddy-unix first in 2, 4).
- Overload (`RATE=0`): 5 invocations, so 5 runs each. Paced (`RATE=6000`, below the TCP
  setup's ~7 900/s ceiling, so both keep up): 3 invocations.
- CPU is the mean of streamed `docker stats` readings from 3 to 28 s of each run
  (13 readings). p is an exact two-sided Mann-Whitney test. With 5 against 5 the
  smallest possible p is 0.008; with 3 against 3 it is 0.10.

### Overload (`RATE=0`)

| | req/s | **saved/s** mean / median | p50 | p99 | p99.9 | ferroping CPU | Caddy CPU | ferroping RSS load | Caddy RSS |
|---|---|---|---|---|---|---|---|---|---|
| TCP | 7 902 | **7 862 / 7 864** | 7.07 ms | 21.5 ms | 24.9 ms | 42.0% | 56.8% | 107–117 MiB | 59 MiB |
| Unix socket | 9 424 | **9 364 / 9 370** | 5.96 ms | 17.7 ms | 20.8 ms | 43.4% | 55.9% | 100–112 MiB | 59 MiB |
| socket / TCP | 1.19 | **1.19** (p 0.008) | 0.84 | 0.82 | 0.83 | | | | |

Ranges of saved/s: TCP 7 740–7 985, socket 9 301–9 403; every socket run beat every TCP
run. 2xx/s = req/s in every run: nothing rejected, no 5xx, no connection errors, no
write errors, no merge errors.

| Invocation | TCP saved/s | socket saved/s | TCP p99 | socket p99 |
|---|---|---|---|---|
| 1 (TCP first) | 7 740 | 9 403 | 21.8 ms | 17.5 ms |
| 2 (socket first) | 7 804 | 9 301 | 21.7 ms | 17.8 ms |
| 3 (TCP first) | 7 985 | 9 370 | 21.5 ms | 17.6 ms |
| 4 (socket first) | 7 864 | 9 362 | 21.4 ms | 17.9 ms |
| 5 (TCP first) | 7 917 | 9 386 | 21.1 ms | 17.4 ms |

### Paced (`RATE=6000`)

| | saved/s | p50 | p99 | p99.9 | ferroping CPU | Caddy CPU | both |
|---|---|---|---|---|---|---|---|
| TCP | 5 999 | 5.17 ms | 18.4 ms | 22.5 ms | 31.4% | 49.0% | 80.5% |
| Unix socket | 6 001 | 4.17 ms | 14.8 ms | 18.3 ms | 26.8% | 42.7% | 69.4% |
| socket / TCP | 1.00 | 0.81 | 0.80 | 0.81 | 0.85 | 0.87 | 0.86 |

All three runs of each kind kept up (5 992–6 002 saved/s). Every socket value of
latency and CPU is below every TCP value (p 0.10, the smallest possible for 3 against 3).

### What this shows

- **The socket is worth ~19% more saved/s behind Caddy** (7 860 to 9 360/s), with the
  same shape: Caddy and ferroping still share one core (~99% together) and Caddy still
  takes the larger part, so the request rate is still what Caddy forwards.
- **The gain is CPU per request.** At 6 000 req/s the pair uses 134 µs of CPU per
  request over TCP and 116 µs over the socket (−14%): ferroping −15%, Caddy −13%. The
  TCP path between the two containers (TCP stack and the Docker bridge, on both sides)
  is what the socket skips; this run does not split that cost further. Under overload
  this saving is what turns into the extra 19% of requests.
- **Latency drops ~20%** at both rates (p99 21.5 to 17.7 ms under overload, 18.4 to
  14.8 ms paced), because the shared core is less busy.
- **Memory does not change** (Caddy 59 MiB either way; ferroping's RSS ranges overlap).
- **Scope.** Both containers on one Docker host and one core. Caddy's TCP upstream here
  crosses a Docker bridge (veth), which is dearer than plain host loopback, so on a
  host without Docker the TCP gap is probably smaller. The socket does not reach
  direct TLS (14 600 saved/s): Caddy's own work is still the limit.
- **Practical.** Behind a proxy on the same host, prefer `FERROPING_LISTEN=unix:…`. The
  socket is created `0755`, so the proxy must run as root or as ferroping's user
  (nothing in ferroping sets a socket mode or group today); `trusted_proxies` is not needed for a socket peer, but
  the proxy must set `X-Forwarded-For` itself (Caddy does by default).

## 2026-12-05: nginx over TCP and a Unix socket

**Question.** Does the Unix socket help behind nginx as it does behind Caddy, and does
the documented setup for a proxy that is not root (shared group, socket mode `660`)
work and stay safe?

### Method

- New scenarios in `bench/run.sh` (none in the default list):
  - `nginx` and `nginx-unix`: nginx 1.30.8 (`nginx:stable-alpine`), plain HTTP from the
    load generator, `worker_processes 1`, and the upstream settings of
    `examples/nginx.conf` (`keepalive 64`, HTTP/1.1, `X-Forwarded-For $remote_addr`).
    nginx's workers run as the image's user `nginx` (uid 101). In `nginx-unix` that user
    joins a group with gid 65532 (ferroping's), the socket directory is `0750`, and
    ferroping sets `FERROPING_UNIX_SOCKET_MODE=660`: the documented setup for a proxy
    that is not root.
  - `caddy-http` and `caddy-http-unix`: `caddy` and `caddy-unix` with a plain-HTTP site
    (`http://fpb-caddy`), so Caddy and nginx are compared without TLS. Caddy 2.11.9
    runs as root (default socket mode).
- Same layout as the Caddy runs: ferroping and the proxy pinned to CPU 0 (ferroping
  `--cpus=1`), the load generator on CPU 1. Colima VM, 2 CPUs, 2 GB. Image from
  `0371f11`, 100 000 checks, `WARMUP=1`, concurrency 64, 30 s.
- nginx vs nginx-unix: 5 invocations under overload (`RATE=0`) and 3 paced
  (`RATE=6000`), order ABBA (TCP first in invocations 1, 4, 5). caddy-http pair: 3
  invocations under overload. Each invocation creates fresh checks.
- CPU is the mean of streamed `docker stats` readings from 3 to 28 s of each run. p is
  an exact two-sided Mann-Whitney test (smallest possible: 0.008 for 5 against 5, 0.10
  for 3 against 3).
- Under overload the writer commits full batches of 5 000 events, so saved/s moves in
  steps of ~167/s.

### Overload (`RATE=0`)

| | req/s | 2xx/s | **saved/s** mean / median | p50 | p99 | ferroping CPU | proxy CPU | proxy RSS |
|---|---|---|---|---|---|---|---|---|
| nginx, TCP | 25 250 | 13 500 | **10 266 / 10 333** | 2.34 ms | 5.84 ms | 57.3% | 41.8% | 9.4 MiB |
| nginx, Unix socket | 29 440 | 15 070 | **11 766 / 11 666** | 1.96 ms | 5.11 ms | 59.2% | 44.2% | 9.3 MiB |
| socket / TCP | 1.17 | 1.12 | **1.15** (p 0.008) | 0.84 | 0.88 | | | |
| Caddy HTTP, TCP | 8 276 | 8 276 | **8 230 / 8 225** | 6.85 ms | 20.2 ms | 43.3% | 56.1% | 55 MiB |
| Caddy HTTP, Unix socket | 9 906 | 9 906 | **9 765 / 9 808** | 5.63 ms | 16.7 ms | 44.5% | 55.1% | 55 MiB |
| socket / TCP | 1.20 | 1.20 | **1.19** (p 0.10) | 0.82 | 0.83 | | | |

Ranges of saved/s: nginx TCP 10 000–10 500, socket 11 666–12 000; Caddy HTTP TCP
8 194–8 270, socket 9 660–9 827. Every socket run beat every TCP run. No write errors,
merge errors or ping-number conflicts in any counted run. ferroping's RSS under load:
130–141 MiB behind nginx (either way), 98–114 MiB behind Caddy.

- **Behind nginx, ferroping is the limit, not the proxy.** About half the requests get
  a 503 (writer queue full: 2xx/s is above saved/s by the 100 000-event queue filled
  during the run), and ferroping takes ~58% of the core against nginx's ~42%. Behind
  Caddy nothing is rejected (2xx/s = req/s) and Caddy takes ~56%.
- nginx closes a client connection after 1 000 requests (its default
  `keepalive_requests`): the load generator counts one connection error each time
  (704–832 per run under overload, 128 paced, on 180 000 to 880 000 requests).
- The CPU columns of the nginx-unix rows add to ~103%: `docker stats` sampling noise on
  a shared core, not real.

### Paced (`RATE=6000`), nginx

| | saved/s | p50 | p99 | p99.9 | ferroping CPU | nginx CPU | both | CPU per request |
|---|---|---|---|---|---|---|---|---|
| TCP | 5 993 | 2.01 ms | 6.85 ms | 8.86 ms | 28.5% | 16.0% | 44.4% | 74 µs |
| Unix socket | 5 998 | 1.71 ms | 5.72 ms | 7.19 ms | 27.2% | 14.6% | 41.8% | 70 µs |
| socket / TCP | 1.00 | 0.85 | 0.84 | 0.81 | 0.96 | 0.91 | 0.94 | 0.94 |

All runs kept up (5 984–5 998 saved/s), no 5xx. Every socket value of CPU and p50 is
below every TCP value (p 0.10, the smallest possible for 3 against 3).

### What this shows

- **nginx costs far less CPU than Caddy.** At 6 000 req/s nginx uses 16% of the core
  (27 µs per request) where Caddy with TLS used 49% (2026-12-05, "Caddy over a Unix
  socket"). Without TLS Caddy is still the limit at ~8 200 req/s, so most of Caddy's
  cost is not TLS here. Behind nginx, ferroping itself becomes the limit and saves
  ~10 300 pings/s over TCP, ~70% of direct plain HTTP (14 600/s).
- **The socket gains less behind nginx: +15% saved/s and −6% CPU per request**, against
  +19% and −14% behind Caddy. nginx's own TCP path is already cheap, so the socket saves
  ~2 µs per request on each side (ferroping −4%, nginx −9%). Latency drops ~15%.
- **Memory:** nginx ~9 MiB, Caddy ~55 MiB; the socket changes neither.

### Unix socket with a proxy that is not root (functional check)

Compose project with ferroping (`unix:/sock/ferroping.sock`, socket volume `0750`,
owned by 65532), nginx 1.30.8 with the workers' user in a group with gid 65532, and two
client containers. All passed:

| Step | Expected | Result |
|---|---|---|
| socket mode unset | nginx gets no access | socket `srwxr-xr-x`; nginx 502, error log `connect() to unix:/sock/ferroping.sock failed (13: Permission denied)` |
| `FERROPING_UNIX_SOCKET_MODE=660` | everything works through nginx | socket `srw-rw----`; `/livez` 200, `POST /api/v1/checks` 201, `/ping/{key}` 200 |
| other container, uid and gid 4242, same volume | cannot connect | `curl --unix-socket`: exit 7, `Permission denied` already on `/sock` |
| same, gid 65532 (primary, or supplementary via `--group-add`) | can connect | `/livez` → `ok` |
| ping with `X-Forwarded-For: 6.6.6.6` (also with `Forwarded: for=6.6.6.6`) | stored address is the real client | `remote_addr` = the client container's address |
| 10 wrong passwords from client A | A locked out | ten 401s, then 429 (`Retry-After: 899`) even with the right password, and for the right API key |
| A again, right password, `X-Forwarded-For: 9.9.9.9` | still locked | 429 |
| client B, right password | logged in | 303 to `/`, session cookie |

One trap found: in nginx's image, Docker's `group_add` reaches only the master process.
The workers switch to the user `nginx` and take its groups from `/etc/group`
(initgroups), so they still got 502. The user must be added to the group in
`/etc/group` (as `nginx-unix` does); `examples/docker-compose.caddy-unix.yml` now says so.

### Runs that did not count

Three caddy-http invocations stopped with a failed write batch
(`database is locked`, after the 5 s `busy_timeout`) and were repeated. Each failure
came about 6 s after a ferroping start, during the warm-up's flood of `new → up` flips
(each committed with `synchronous = FULL`), with slow `DELETE FROM flips` statements
from retention's first pass in the same seconds. That pass visits every check after a
start (100 000 checks, 500 back-to-back transactions), so it likely held the write
lock often enough for the writer to wait out its `busy_timeout`. The batch is retried
and nothing is lost, but `writer_errors_total` counts it and `/readyz` is 503 for a
moment. 0 of 8 nginx invocations hit it. Not fixed here; see "retention no longer locks the
writer out" below.

## 2026-12-05: retention no longer locks the writer out

Follow-up to "Runs that did not count" above. `bench/run.sh caddy-http` (100 000
checks, ferroping and Caddy on one CPU, `RETENTION_INTERVAL=300`, so one retention
pass per run: the first, which visits every check), images built from main (`c4928e6`)
and from this branch.

### Cause (instrumented build)

A build that logged each retention transaction's lock hold showed:

| | idle CPU | under caddy-http load (3 runs) |
|---|---|---|
| transactions in the pass | 500 (200 checks each) | 500 |
| lock hold per transaction, median / max | 5.1 ms / 13 ms | 16.8 ms / 37 to 46 ms |
| pass duration | 2.6 s | 7.7 to 7.9 s |
| share of the pass with the lock held | | ~99.6% |
| writer INSERT waits | none | 4.7 s, 5.0 s (failed), 5.0 s (failed) |

No single hold is long. The transactions ran back to back, and SQLite's busy handler
does not wait in line: it sleeps and retries (sleeps of up to 100 ms) and is not woken
when the lock is freed, so the writer slept through every microsecond gap between two
transactions. Under load each transaction also held the lock while the task waited to
be polled between its 200 statements (5 ms of work became 17 to 46 ms). Once the pass
lasted longer than the writer's 5 s `busy_timeout`, the batch failed.

### Fix

Each 200 checks are trimmed by one autocommit statement (`json_each` over their ids),
so no lock is held across an await, and the pass pauses 150 ms between statements,
longer than the busy handler's longest sleep. A first pass over 100 000 checks now
takes ~75 s instead of 3 to 8 s; later passes visit only checks with new flips.

The pause makes the writer win, so it is now retention that can wait out its
`busy_timeout` while the writer commits back to back (the warm-up's flip flood). That
pass is logged as a warning ("retention pass postponed") and retried at the next
interval; nothing is lost.

### Results

| | main | fix |
|---|---|---|
| caddy-http runs with a failed write batch | **5 of 7** | **0 of 10** |
| caddy-http saved/s, median | 8 193 | 8 135 |
| caddy-http `flip_commit_delay_max`, median | 11.1 s | 8.1 s |
| retention pass postponed | | 6 of 10 caddy-http runs, 3 of 7 plain runs |
| paced `RATE=20000` saved/s (2 runs each) | 19 771, 19 771 | 19 940, 19 937 |
| overload saved/s (5 runs each), median | 14 000 (13 500 to 14 833) | 14 000 (12 833 to 14 666) |
| `writer_errors_total` in paced and overload runs | 0 | 0 |

The overload numbers are lower than the ~21k recorded earlier for the same scenario:
the host was busier (load average ~3.3). In the first 7 caddy-http runs of the fix
the postponed pass was still logged as an error; the warning came with the final build. Main and fix ran interleaved, so they compare
with each other; the difference (mean -1.4%) is within the spread of main's own runs.


## 2026-12-05: SQLite page cache with a full database (`writer_cache_mb`)

`PREFILL=1 PREFILL_PINGS=105 PREFILL_ROUNDS=40 DURATION=60 bench/run.sh plain`: 100 000
checks, a database filled to 10.6 million pings (each check just over its
`pings_kept_per_check` of 100, so every merge trims), 583 MB on disk, then 60 s of
overload. 1 CPU, 1 GiB memory limit. The prefill always ran with the default cache, so
every run measured the same database. Host load average 2.3 to 4.8.

On an empty database (the other scenarios here) the cache hardly matters: the pages
the writer touches stay in it anyway.

### One cache for every connection (`CACHE_MB`, main `ad8a069`, one run each)

| `sqlite_cache_mb` | saved/s | vs 16 | RSS under load | RSS idle | p99.9 | write errors |
|---|---|---|---|---|---|---|
| 4 | 7 666 | -8% | 132 MiB | 93 MiB | 5.1 ms | 0 |
| 16 (default) | 8 333 | | 147 MiB | 111 MiB | 6.0 ms | 0 |
| 64 | 10 833 | +30% | 195 MiB | 171 MiB | 8.8 ms | 0 |
| 256 | 12 500 | +50% | 400 MiB | 357 MiB | 7.5 ms | 0 |

Each merge deletes and inserts the pings of thousands of checks in `pings_main`, so it
touches pages all over the 583 MB file. A page missing from SQLite's cache is read
again from the kernel's page cache: no disk I/O, but a system call and a page copy of
CPU each time, and on one CPU that is the limit. The RSS grows by about the cache
size: only one connection fills its cache, the writer's.

### A cache for the writer only (`writer_cache_mb`, default 64)

Hence `writer_cache_mb`: a page cache for the writer's connection alone (set with
`PRAGMA cache_size` when the writer takes it; it never goes back to the pool), while
the 8 shared connections keep `sqlite_cache_mb` = 16. Main (writer at 16 MiB) against
the branch (writer at 64 MiB), defaults otherwise, runs interleaved:

| | main | branch |
|---|---|---|
| saved/s, run 1 / run 2 | 9 166 / 10 000 | **12 250 / 12 250** |
| RSS under load | 142 / 139 MiB | 193 / 196 MiB |
| RSS idle | 117 / 111 MiB | 166 / 172 MiB |
| p99 / p99.9 | 4.1 / 5.2 ms | 4.0 / 5.2–6.2 ms |
| prefill (10.5 M pings at overload) | 1 063 / 1 028 s | 808 / 782 s |
| write errors | 0 | 0 |

+28% saved/s (mean of two) for about 55 MiB more RSS. The prefill, which runs with
each image's defaults, was 25% shorter for the same reason. Main's two runs here are
higher than the 16 MiB row of the table above (8 333): host noise between batches.
Within a batch the runs alternated.

## 2026-12-16: TLS crypto provider, `ring` against `aws-lc-rs`

**Question.** rustls 0.23.48 deprecates its `ring` provider, so #52 switched to
`aws-lc-rs`. What does that cost on the built-in HTTPS listener, for pings on
keep-alive connections and for new connections (a cron job that runs `curl` opens one
per ping)?

### Method

| | |
|---|---|
| `ring` | the published `ghcr.io/keibuii/ferroping:0.5.2` (rustls 0.23.46) |
| `aws-lc-rs` | the same image with the binary replaced by one built from #52's code (rustls 0.23.48), with the release's `cargo zigbuild` versions and target (`aarch64-unknown-linux-musl`) |
| Host | Colima VM (aarch64) with 2 CPUs and 2 GiB; ferroping on CPU 0, the client on CPU 1 |
| Certificate | **RSA-2048**, self-signed (the one `bench/run.sh` makes) |

Three runs each, alternating `ring` and `aws-lc-rs`.

- **Keep-alive:** `FP_IMAGE=… CHECKS=10000 DURATION=30 bench/run.sh tls` (overload,
  concurrency 64, `WARMUP=1`).
- **New connections:** not a `bench/run.sh` scenario. Four parallel
  `openssl s_time -new -time 12` (OpenSSL 3.5.10, TLS 1.3 handshakes without a request)
  from one container. The result is ferroping's **CPU time per connection**: the
  container's `cpu_stats.cpu_usage.total_usage` (Docker stats API) after minus before,
  divided by the connections made. The client was the limit, not ferroping, so
  connections/s would not compare the two. Each run was done with a client offering
  `X25519MLKEM768` and `X25519`, and with one offering only `X25519`; `openssl s_client`
  confirmed the negotiated group.

### Keep-alive

| Run | Provider | 2xx/s | **saved/s** | p50 | p99 | CPU | RSS under load |
|---|---|---|---|---|---|---|---|
| 1 | `ring` | 51 669 | **51 666** | 0.70 ms | 3.80 ms | 98.1% | 97 MiB |
| 1 | `aws-lc-rs` | 51 384 | **51 333** | 0.71 ms | 3.76 ms | 98.6% | 98 MiB |
| 2 | `ring` | 50 091 | **50 000** | 0.73 ms | 3.90 ms | 97.7% | 95 MiB |
| 2 | `aws-lc-rs` | 49 741 | **49 741** | 0.72 ms | 4.01 ms | 97.6% | 96 MiB |
| 3 | `ring` | 52 284 | **52 166** | 0.70 ms | 3.73 ms | 98.1% | 97 MiB |
| 3 | `aws-lc-rs` | 51 084 | **51 000** | 0.71 ms | 3.77 ms | 98.1% | 101 MiB |

Write errors, 5xx and connection errors: 0 in all six runs. These runs use 10 000 checks
on a fresh database, so do not compare them with the 100 000-check TLS rows above.

### New connections: ferroping CPU per handshake

| Client offers | Provider | Negotiated | Run 1 / 2 / 3 | **Mean** | |
|---|---|---|---|---|---|
| `X25519MLKEM768`, `X25519` | `ring` | `X25519` | 689 / 683 / 683 µs | **685 µs** | |
| | `aws-lc-rs` | `X25519MLKEM768` | 967 / 968 / 968 µs | **968 µs** | +41% |
| `X25519` only | `ring` | `X25519` | 668 / 668 / 667 µs | **667 µs** | |
| | `aws-lc-rs` | `X25519` | 949 / 946 / 947 µs | **947 µs** | +42% |

### What this shows

- **Keep-alive pings cost about the same.** Mean saved/s is 1.1% lower (50 691 against
  51 277): lower in each pair, but less than the 4% spread between runs.
- **A new HTTPS connection costs ~41% more CPU**, about 0.28 ms. One CPU has room for
  roughly 1 030 handshakes/s instead of 1 460 (1 s divided by the CPU per handshake,
  not a measured rate).
- **The post-quantum key exchange is not the reason.** With `aws-lc-rs` it adds about
  20 µs; the rest is there with plain `X25519` too.
- **Behind a proxy that talks plain HTTP or a Unix socket to ferroping, pings are not
  affected**: the proxy does the handshakes, with its own TLS library.

**Not measured.** An ECDSA certificate (the RSA signature is a likely cause of the
difference, but this was not tested) and x86_64. Either could give a different result.

**Kept:** `aws-lc-rs`, for a provider that is not deprecated and the post-quantum key
exchange.
