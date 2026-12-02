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

### 100 000 checks, paced at 20 000 pings/s

| Scenario | 2xx/s | 503s | **saved/s** | p50 | p99 | ferroping CPU |
|---|---|---|---|---|---|---|
| Plain HTTP | 20 000 | 0 | **17 300** | 0.38 ms | 2.95 ms | 68 % |
| TLS (cert files) | 17 900 | 63 000 | **14 800** | 0.58 ms | 4.4 ms | 73 % |

Plain HTTP answers every ping at 20k/s. About 2.7k/s of them wait in the write queue, so this
rate can last about 35 s before ferroping starts shedding load. CPU stays below 75 %: at
this size, random writes to SQLite are the limit, not the CPU.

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
| ≥ 20k pings/s plain HTTP, 1 CPU | **Met with 10k checks** (32.6k/s saved). With 100k checks hit round-robin: 20k/s accepted, 17.3k/s sustained. |
| Idle RSS < 30 MB | **Met with 10k checks** (14.9 MB). Not met with 100k checks (~66 MB): the registry keeps every check in RAM. |
| 100k checks in memory | **Met**: 100k checks load, work, and survive restarts. |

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

A mid-way run reported ~50k 2xx/s, but every write was failing. SQLite could not find a
temp directory in the `scratch` image (`SQLITE_IOERR_GETTEMPPATH`), and `/healthz` still
said "ok". Three fixes followed:
- ferroping now sets `temp_store = MEMORY`;
- `/healthz` returns 503 while writes fail;
- this script refuses to report numbers when `ferroping_writer_errors_total` is not 0.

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
