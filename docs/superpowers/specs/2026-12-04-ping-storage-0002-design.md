# Migration 0002: ping history trimmed during the merge ("compact" storage)

Date: 2026-12-04
Status: approved by the owner on 2026-12-04 (scope A; startup handling B).
Evidence: `bench/RESULTS.md`, section "2026-12-04: ping retention strategies" (PR #21).

## 1. Intent and why

Each check keeps its newest `pings_kept_per_check` (K, default 100) pings. Today a
retention pass (`tasks/retention.rs`) deletes the older ones every
`retention_interval_secs`. Under sustained load that pass is a burst of millions of
deletes that competes with the writer for the one CPU and SQLite's write lock:

- in `bench/run.sh`, a heavy pass cut saved/s by about 85% for 60–120 s;
- in `bench/ringbench` at full load, one pass ran longer than the run itself
  (230–358 s), and effective throughput fell to 8–15k/s.

This change trims history **inside the staged-ping merge**, a little at a time, so no pass
is needed for pings. It also makes the rows smaller. In `bench/ringbench` this design
("compact") saved 124k / 77k / 86k pings/s (uniform / mixed / bigbody), had no burst, and
left a database about 40% smaller when pings carry no body.

The goal is **steady ingestion and a bounded database**, not a higher peak: the server is
CPU-bound by HTTP at ~23k saved/s, well below these database rates.

## 2. Goals

1. No retention pass over pings. Each merge removes the history its own new pings push out.
2. The database holds at most K pings per check after each merge, and its size stays
   bounded under sustained load.
3. Changing K needs no data rewrite: a new K applies from the next merge on.
4. No change to any public contract: `/ping/…`, REST v1 responses, the dashboard, webhooks.
5. A failed or conflicting merge never loses a ping within the newest K, and never stops
   ingestion.
6. Existing v0.1 databases upgrade in place through `migrations/0002_…sql`.

## 3. Non-goals

- A per-check K (a later spec; this one must not block it: `n` makes it a parameter).
- A per-check ping rate limit.
- `PRAGMA secure_delete` (see §8.4: unchanged, documented).
- Time-based retention ("keep 30 days").
- Exposing the ping number `n` in REST v1 (additive later; not needed now).
- A dictionary table for `user_agent`.
- Another storage engine (fjall, etc.).
- Changes to `flips` or `outbox` retention.

## 4. Anti-goals (a failure even if it works)

- Any ping among a check's newest K missing after a merge.
- The writer slowing or stalling because of the trim (that is the problem being removed).
- Flip-to-commit latency (and so alert latency) growing noticeably under load.
- A change in what REST v1 or the dashboard returns.
- Editing `migrations/0001_init.sql` (frozen since v0.1.0).

## 5. Approaches considered

All were measured in `bench/ringbench` (1 CPU, 50k checks, K = 100, database only).

| Approach | Result | Verdict |
|---|---|---|
| Today: timed retention pass | 8–15k/s effective; multi-minute drops; 3–5 min backlog | the problem |
| Ring buffer: `UNIQUE(check_seq, n % K)`, `INSERT OR REPLACE` | fast (113k / 62k / 82k) | changing K needs a rewrite of every slot; a gap in `n` leaves a stale ping; per-check K is hard |
| `UNIQUE(check_seq, n)`, trim in the merge, one pass | 15–25% slower than the ring | profiled: page-cache misses from walking all checks twice |
| **Same, in groups of ~1 000 checks, integer columns, body in the row ("compact")** | **124k / 77k / 86k**, steadiest, smallest | **chosen** |
| Same, bodies in a separate table ("slim") | 10–15% slower when bodies are common | extra B-tree per merge for little gain |

Chosen by the owner on 2026-12-04, with scope A: storage only, global K.

## 6. Design

### 6.1 The ping number `n`

`n` is the check's ping number: the value of `n_pings` right after the ping was applied
(`domain::state::on_ping` increments it). It already travels with every ping event as
`WriteEvent::Ping { snapshot.n_pings }`, and the writer stores `n_pings` in `checks` in
the same transaction as the ping row. So `n` is strictly increasing per check on every
normal path. Gaps are possible (events dropped at shutdown after the retry budget) and
harmless: the check then holds slightly fewer than K pings.

`PingRecord` (or the writer's insert) gains `n`. Builder's choice which.

### 6.2 Schema after 0002

```sql
-- Same columns in both tables; ids still come from pings_new's AUTOINCREMENT.
CREATE TABLE pings_main (
  id INTEGER PRIMARY KEY,
  check_seq INTEGER NOT NULL REFERENCES checks(seq) ON DELETE CASCADE,
  n INTEGER NOT NULL,              -- the check's ping number (6.1)
  kind INTEGER NOT NULL,           -- code, see below
  exit_code INTEGER,
  rid TEXT,
  received_at INTEGER NOT NULL,    -- Unix time in milliseconds, UTC
  method INTEGER NOT NULL,         -- code, see below
  remote_addr BLOB,                -- new rows: 4 or 16 raw bytes; migrated rows: the old text
  user_agent TEXT,
  body TEXT NOT NULL DEFAULT '',
  duration_ms INTEGER
);
CREATE UNIQUE INDEX pings_main_check_n ON pings_main(check_seq, n);

CREATE TABLE pings_new ( id INTEGER PRIMARY KEY AUTOINCREMENT, ...same columns... );
CREATE INDEX pings_new_check_n ON pings_new(check_seq, n);
```

- `kind` codes: 0 success, 1 start, 2 fail, 3 log, 4 exit_code (with `exit_code`).
  `method` codes cover the methods `http/ping.rs` accepts (today GET, HEAD, POST).
  Decoding an unknown code is `DbError::Corrupt`, like an unknown text today.
- `received_at` in milliseconds loses nothing: `db::ts` already stores milliseconds.
- **`remote_addr` is stored as raw bytes from now on** (owner's decision, 2026-12-04):
  4 bytes for IPv4, 16 for IPv6. A SQL migration cannot parse IP text, so migrated rows
  keep their text value; SQLite lets one column hold both, and the old rows disappear as
  each check's history is trimmed. Reads decide by `typeof(remote_addr)` (`'blob'` → raw
  bytes, `'text'` → the old string), never by length: some IPv6 texts are 16 bytes long.
  The API and dashboard still show the same IP string. Saves about 8–30 bytes per row.
- **Not in this change:** a dictionary table for `user_agent` (repeated long strings).
  It needs its own benchmark with long user agents; a later spec.
- The old index `pings_check (check_seq, id)` is gone: `(check_seq, n)` serves reads too.
- The view `pings` (UNION ALL of both tables) and its `INSTEAD OF INSERT` trigger are
  recreated with the new columns. **Call (mine):** the trigger requires `n` (tests pass it).

### 6.3 The merge

`db::pings::merge_staged` becomes, in **one transaction**:

1. Per staged check, its newest number:
   `mx(check_seq, max_n) = SELECT check_seq, MAX(n) FROM pings_new GROUP BY check_seq`
   (a temp table, as in the benchmark; `temp_store = MEMORY` is already set).
2. Split the staged checks, in `check_seq` order, into groups of
   `MERGE_GROUP_CHECKS = 1000`. For each group `[lo, hi]`:
   1. `DELETE FROM pings_main` the rows of those checks with `n <= max_n - K`.
   2. `INSERT INTO pings_main … SELECT … FROM pings_new` the staged rows of those checks
      with `n > max_n - K`, in `(check_seq, n)` order,
      `ON CONFLICT(check_seq, n) DO UPDATE SET` every column to the staged value (6.4).
3. `DELETE FROM pings_new`.

Notes:

- Both statements must keep `mx` as the outer loop and range-scan `(check_seq, n)`
  (the benchmark pinned this with `CROSS JOIN`). Add `EXPLAIN QUERY PLAN` tests for both,
  like the other hot queries.
- Staged pings older than a check's newest K are never copied (a check pinged more than
  K times between merges costs nothing extra).
- K is the current `pings_kept_per_check`, bound as a parameter, never formatted into SQL.
  The writer needs K (from the config) to run the merge.
- Groups exist because the DELETE loads pages the INSERT needs next; with a 16 MiB cache
  a single pass loses them (profiled; see RESULTS). **Call (mine):** 1 000 is a constant,
  not a setting; it was flat between 500 and 2 000.
- When the merge runs is unchanged: every `MERGE_EVERY_BATCHES` (10) batches, on the
  writer's own connection, and on shutdown. Retention no longer calls it.
- A failed merge behaves as today (`merge_or_warn`): logged, counted, rows stay staged and
  visible, retried by the next merge.

### 6.4 Duplicate `(check_seq, n)`

On normal paths a duplicate cannot happen (6.1). It can after a hand edit, a mismatched
restore, or a future feature (import, counter reset). If the INSERT simply failed, every
later merge would fail too: `pings_new` would grow without bound, `merge_failing` would
stay 1, reads would slow down, and nothing would be trimmed. So:

- the INSERT uses `ON CONFLICT(check_seq, n) DO UPDATE`: the staged ping (the one that
  really happened last) replaces the stored one, **including its `id`**, so reads ordered
  by `id` still put it first;
- the merge counts these overwrites in a new counter
  `ferroping_ping_number_conflicts_total` and logs one warning per merge that had any.

The view orders by `id`, so the dashboard and API still list pings newest first even
after a conflict.

### 6.5 Retention

`tasks/retention.rs` stops trimming pings and stops calling `merge_staged`. It keeps
trimming flips (`flips_kept_per_check`), old outbox rows, and the login limiter, on
`retention_interval_secs`. `TRIM_PINGS_SQL` and its tests go.

### 6.6 Configuration

- `pings_kept_per_check` is validated at startup: **1 ..= 10 000** (call, mine). This is a
  breaking config change for anyone above 10 000: `CHANGELOG.md` says so. Today it is
  unchecked; 0 or a huge value would now be read on every merge and, for a huge value,
  lets the database grow to `checks × K × ping_body_limit`.
- Lowering K: the next merge of each check trims it. A check that never gets another ping
  keeps its old rows (reads still return at most `limit`). **Call (mine):** no one-off sweep
  in this change; noted in the README.
- Both READMEs (`README.md`, `README.vi.md`): the config table says
  `retention_interval_secs` now covers flips and outbox only, and `pings_kept_per_check`
  has a range and applies at each merge. "Capacity" stays
  `pings_kept_per_check × ping_body_limit × checks`.

### 6.7 Migration `0002`

`migrations/0002_ping_numbers.sql` (name is the builder's), one transaction (sqlx's):

1. Create `pings_main_v2` and `pings_new_v2` with the 6.2 columns.
2. Copy **every** row of the `pings` view into `pings_main_v2`, with
   - `n = checks.n_pings - ROW_NUMBER() OVER (PARTITION BY check_seq ORDER BY id DESC) + 1`
     (the newest row gets `n_pings`, then counting down);
   - `kind`, `method` mapped to their codes with `CASE`;
   - `received_at` to milliseconds, **exactly**: no floating-point step that can round a
     value off by one millisecond (for example whole seconds from `unixepoch(received_at)`
     times 1000 plus the three digits after the dot). The builder checks what the bundled
     SQLite supports, and test 7 includes values with milliseconds;
   - ids kept.
   Rows are not trimmed here: SQL cannot read K. The first merge of each check trims it.
3. Drop the old view, trigger, tables and index; rename the new tables; create the 6.2
   indexes, view and trigger.
4. Make `pings_new`'s AUTOINCREMENT continue above the largest copied id
   (`sqlite_sequence`).

Upgrade cost: the copy rewrites the ping tables, so it takes time on a large database and
needs free disk about the size of the database. Both go in `CHANGELOG.md` and in the
README "Upgrading" note. Rolling back stays unsupported (restore the backup).

**Startup during the migration** (owner's decision, option B, 2026-12-04). Migrations run
in `db::connect_tuned` before any listener starts, so during a long copy `/livez` does not
answer. Docker would mark the container unhealthy, and an orchestrator that restarts
unhealthy containers would kill the copy, whose transaction rolls back, and start it again,
forever. So:

- both `Dockerfile` and `Dockerfile.release` get `--start-period=10m` on `HEALTHCHECK`;
- startup logs a line before pending migrations run and one after (with the duration), so
  an operator watching the log sees why the server is not answering yet;
- `CHANGELOG.md` and the README "Upgrading" note say a large database can take minutes to
  upgrade, and that Kubernetes users should give the first start enough time (startup
  probe) or upgrade with probes relaxed.

Serving `/livez` before migrations is out of scope (a startup-order change for a later
spec).

`db::tests::migration_0001_is_frozen` must still pass unchanged.

## 7. Verification

Tests (unit or integration, builder's choice where):

1. A merge keeps exactly the newest K per check; older rows are gone.
2. A check pinged more than K times between merges ends with its newest K.
3. Lowering K: the next merge of a check trims it to the new K; an untouched check keeps
   its rows.
4. A duplicate `(check_seq, n)` (a row inserted by hand) does not fail the merge: the
   staged row wins, the conflict counter is 1, and `pings_new` is empty after.
5. A check deleted while its pings are staged: the merge succeeds, its rows are gone
   (`ON DELETE CASCADE`, and staged rows of a missing check are skipped as today).
6. `EXPLAIN QUERY PLAN` for the trim and the insert: range search on `(check_seq, n)`, no
   full scan of `pings_main`. The existing read-plan test
   (`db::tests::recent_pings_read_uses_the_index`, which names `pings_check`) is rewritten
   for the new index.
7. Migration: a database built with 0001 and filled with pings (including staged ones)
   migrates; every row survives with the right `n`, kind, method, millisecond timestamp
   and body; `list_for_check` returns the same pings as before the migration.
8. Retention no longer touches pings; flips and outbox trimming still work.
9. Config: `pings_kept_per_check` 0 and 10 001 are rejected.
10. `remote_addr`: IPv4 and IPv6 round-trip through the raw-byte form; a migrated text
    value (including a 16-character IPv6 text such as `2001:db8::1:2:34`) reads back
    unchanged; a NULL stays NULL.

Benchmarks (`bench/run.sh`, recorded in `bench/RESULTS.md`, before and after):

- **The target:** the "Retention under load" scenario
  (`PREFILL=1 DURATION=600 RETENTION_INTERVAL=60 CHECKS=10000 SAMPLE_SECS=2`): no 20 s
  window below 70% of the run's median saved/s (today: 85% drops).
- Paced 20 000/s with 100k checks: saved/s within 5% of `main` on the same host.
- **Flip latency:** time from a flip event entering the writer's queue to its commit,
  under the paced run. Report p99 and max for `main` and the branch. Budget: max no more
  than 0.5 s above `main`. Builder's choice how to measure (a metric or the bench log).
- Database size at the end of the retention scenario: not larger than `main`.

## 8. Risks and security

1. **Duplicate `n`** would block every merge: handled in 6.4 and test 4.
2. **Longer merges** hold the write lock longer (benchmark p50 0.35–0.5 s, max ~0.9 s
   at full load). Flips wait for a running merge today too; the flip-latency budget in §7
   is the guard. If it fails, smaller groups or a lower `MERGE_EVERY_BATCHES` are the
   first knobs.
3. **History eviction by a ping-key holder.** Someone who has a check's secret ping key can
   push its newest K pings out within about a second (today: up to the next retention
   pass). Flips and sent alerts are not affected. A per-check rate limit is the remedy and
   is out of scope (§3); noted in the README's security notes.
4. **Deleted bodies stay in free pages** until reused, as today; `secure_delete` is not
   enabled (cost not measured). Unchanged by this design; documented in
   `docs/operations.md`.
5. **Disk growth** is bounded by `checks × K × ping_body_limit`, now with K capped (6.6).
   There is still no cap on the number of checks (unchanged).
6. **SQL injection:** every value (K, group bounds) is a bound parameter.

## 9. Documentation to update

- `CLAUDE.md` ("Ping storage is split", retention in "Other background tasks"),
  `docs/architecture.md`.
- `README.md` and `README.vi.md` (config table, Upgrading, security note on ping keys).
- `Dockerfile`, `Dockerfile.release`: `HEALTHCHECK --start-period=10m` (6.7).
- `CHANGELOG.md` `[Unreleased]`: the storage change, the K range, the upgrade cost.
- `bench/RESULTS.md`: the before/after runs from §7.

## 10. Left to the builder

- Exact SQL text, temp table versus CTE for `mx`, and the migration's SQL details.
- Where `n` is carried (`PingRecord` or the insert).
- How flip latency is measured.
- Test placement and fixtures.
- The migration's file name.
