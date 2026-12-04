//! ringbench: a micro-benchmark of ping retention strategies on SQLite.
//!
//! It replays ferroping's write pattern (batches into a staging table, a sorted
//! merge every few batches) and compares five ways to keep only the newest K
//! pings per check:
//!
//! - `retention`: today's design. A separate thread trims every changed check
//!   on a timer, 200 checks per transaction, competing for the write lock.
//! - `modulo`: a ring buffer. Each ping goes to `slot = n % K`, and the merge
//!   overwrites the old row with `INSERT OR REPLACE` on `UNIQUE(check_seq, slot)`.
//! - `logical`: a "logical ring". Rows are keyed by `UNIQUE(check_seq, n)`, and the
//!   merge deletes `n <= max_n - K` for the checks it touches, in the same transaction.
//! - `slim`: `logical` with a smaller row (integers instead of text) and bodies
//!   in their own table (`--body-index` adds a partial index for trimming them).
//! - `compact`: `slim`'s integer columns, with the body kept in the row.
//!
//! `--merge-group N` makes `logical`, `slim` and `compact` trim and insert N
//! checks at a time inside the merge, so the pages the DELETE loaded are still
//! cached when the INSERT reaches them. The merge's statements are profiled
//! (time, VM steps, page-cache hits, misses and writes) and printed at the end.
//!
//! Every check is prefilled with K pings, so each new ping implies one delete:
//! the steady state of a long-running server.
//!
//! Rust concepts shown here:
//! - `clap::ValueEnum`: command-line options parsed straight into enums.
//! - `std::thread::scope`: a thread that borrows local data and is joined
//!   before the scope ends.
//! - `rusqlite::types::Value`: dynamically typed SQL parameters, so one
//!   multi-row `INSERT` can be built for any row layout.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use rusqlite::types::Value;
use rusqlite::{Connection, TransactionBehavior, params_from_iter};

#[derive(Clone, Copy, ValueEnum, Debug, PartialEq, Eq)]
enum Strategy {
    Retention,
    Modulo,
    Logical,
    Slim,
    /// `slim`'s integer columns, with the body kept in the row (no body table).
    Compact,
}

#[derive(Clone, Copy, ValueEnum, Debug, PartialEq, Eq)]
enum Workload {
    /// Every check in turn, like `bench/run.sh`.
    Uniform,
    /// 1% of the checks get half of the pings; the rest are picked at random.
    Mixed,
    /// Like uniform, but 20% of the pings carry a 2 KiB body.
    Bigbody,
}

#[derive(Parser, Debug, Clone)]
struct Args {
    #[arg(long, value_enum)]
    strategy: Strategy,
    #[arg(long, value_enum, default_value = "uniform")]
    workload: Workload,
    #[arg(long, default_value_t = 50_000)]
    checks: i64,
    /// Pings kept per check (K).
    #[arg(long, default_value_t = 100)]
    keep: i64,
    /// Seconds of measured writing.
    #[arg(long, default_value_t = 90)]
    duration: u64,
    #[arg(long, default_value_t = 5_000)]
    batch: usize,
    #[arg(long, default_value_t = 10)]
    merge_every: u64,
    /// Seconds between retention passes (strategy `retention` only).
    #[arg(long, default_value_t = 30)]
    retention_interval: u64,
    /// Checks trimmed per retention transaction.
    #[arg(long, default_value_t = 200)]
    chunk: usize,
    #[arg(long, default_value_t = 16)]
    cache_mb: i64,
    #[arg(long, default_value = "/data/bench.db")]
    db: String,
    #[arg(long, default_value_t = 42)]
    seed: u64,
    /// `logical`/`slim` only: trim and insert this many checks at a time inside
    /// the merge transaction, so a group's pages are still cached when the INSERT
    /// comes back to them. 0 = all checks in one pass.
    #[arg(long, default_value_t = 0)]
    merge_group: usize,
    /// `slim` only: a partial index `(check_seq, n) WHERE has_body`, so trimming
    /// bodies scans only rows that have one instead of reading the main table.
    #[arg(long)]
    body_index: bool,
}

const ROWS_PER_INSERT: usize = 500;
const BODY_LEN: usize = 2048;

/// The SQL that differs between strategies.
struct Layout {
    strat: Strategy,
    body_index: bool,
}

impl Layout {
    fn has_n(&self) -> bool {
        self.strat != Strategy::Retention
    }
    fn slim(&self) -> bool {
        self.strat == Strategy::Slim
    }
    /// Integer columns (kind, time, method, address) instead of text.
    fn ints(&self) -> bool {
        matches!(self.strat, Strategy::Slim | Strategy::Compact)
    }

    /// Columns of the staging table, in the order `row` pushes them.
    fn stage_cols(&self) -> &'static str {
        if self.has_n() {
            "check_seq, n, kind, exit_code, rid, received_at, method, remote_addr, user_agent, body, duration_ms"
        } else {
            "check_seq, kind, exit_code, rid, received_at, method, remote_addr, user_agent, body, duration_ms"
        }
    }

    fn schema(&self) -> String {
        let (text, int) = ("TEXT", "INTEGER");
        let (kind, ts, method, addr) = if self.ints() {
            (int, int, int, "BLOB")
        } else {
            (text, text, text, text)
        };
        let n_col = if self.has_n() {
            "n INTEGER NOT NULL,"
        } else {
            ""
        };
        let slot_col = if self.strat == Strategy::Modulo {
            "slot INTEGER NOT NULL,"
        } else {
            ""
        };
        let main_body = if self.slim() {
            "has_body INTEGER NOT NULL DEFAULT 0"
        } else {
            "body TEXT NOT NULL DEFAULT ''"
        };
        let common = |id: &str| {
            format!(
                "id {id}, check_seq INTEGER NOT NULL, {n_col} kind {kind} NOT NULL, exit_code INTEGER, \
                 rid TEXT, received_at {ts} NOT NULL, method {method} NOT NULL, remote_addr {addr}, \
                 user_agent TEXT, duration_ms INTEGER"
            )
        };
        let stage_index = if self.has_n() {
            "check_seq, n"
        } else {
            "check_seq, id"
        };
        let mut sql = format!(
            "CREATE TABLE checks (seq INTEGER PRIMARY KEY AUTOINCREMENT, n_pings INTEGER NOT NULL DEFAULT 0, \
               last_ping_at TEXT, status TEXT NOT NULL DEFAULT 'up');
             CREATE TABLE pings_main ({main}, {slot_col} {main_body});
             CREATE TABLE pings_new ({stage}, body TEXT NOT NULL DEFAULT '');
             CREATE INDEX pings_new_check ON pings_new({stage_index});",
            main = common("INTEGER PRIMARY KEY"),
            stage = common("INTEGER PRIMARY KEY AUTOINCREMENT"),
        );
        if self.slim() {
            sql.push_str(
                "CREATE TABLE ping_bodies (ping_id INTEGER PRIMARY KEY, body TEXT NOT NULL);",
            );
        }
        sql
    }

    /// Built after the prefill: a sorted bulk build is much faster than
    /// inserting 5M rows into a random-order index.
    fn main_index(&self) -> String {
        let sql = match self.strat {
            Strategy::Retention => "CREATE INDEX pings_check ON pings_main(check_seq, id)",
            Strategy::Modulo => "CREATE UNIQUE INDEX pings_slot ON pings_main(check_seq, slot)",
            Strategy::Logical | Strategy::Slim | Strategy::Compact => {
                "CREATE UNIQUE INDEX pings_n ON pings_main(check_seq, n)"
            }
        };
        if self.slim() && self.body_index {
            format!("{sql}; CREATE INDEX pings_body ON pings_main(check_seq, n) WHERE has_body")
        } else {
            sql.to_owned()
        }
    }

    /// Main-table columns filled by the merge, and the SELECT list that feeds
    /// them from `pings_new p`.
    fn merge_cols(&self) -> (String, String) {
        let base = "check_seq, n, kind, exit_code, rid, received_at, method, remote_addr, user_agent, duration_ms";
        let sel_base = "p.check_seq, p.n, p.kind, p.exit_code, p.rid, p.received_at, p.method, p.remote_addr, p.user_agent, p.duration_ms";
        match self.strat {
            Strategy::Retention => unreachable!("retention merges with stage_cols"),
            Strategy::Modulo => (
                format!("id, {base}, slot, body"),
                format!("p.id, {sel_base}, p.n % ?1, p.body"),
            ),
            Strategy::Logical | Strategy::Compact => (
                format!("id, {base}, body"),
                format!("p.id, {sel_base}, p.body"),
            ),
            Strategy::Slim => (
                format!("id, {base}, has_body"),
                format!("p.id, {sel_base}, p.body <> ''"),
            ),
        }
    }

    /// Push one ping's staging values, in `stage_cols` order.
    fn row(&self, out: &mut Vec<Value>, seq: i64, n: i64, t_us: i64, body: &str) {
        out.push(Value::Integer(seq));
        if self.has_n() {
            out.push(Value::Integer(n));
        }
        let post = !body.is_empty();
        if self.ints() {
            out.push(Value::Integer(0));
        } else {
            out.push(Value::Text("success".into()));
        }
        out.push(Value::Null);
        out.push(Value::Null);
        if self.ints() {
            out.push(Value::Integer(t_us / 1000));
            out.push(Value::Integer(post as i64));
            out.push(Value::Blob(vec![172, 18, 0, 3]));
        } else {
            out.push(Value::Text(rfc3339(t_us)));
            out.push(Value::Text(if post { "POST" } else { "GET" }.into()));
            out.push(Value::Text("172.18.0.3".into()));
        }
        out.push(Value::Text("curl/8.5.0".into()));
        out.push(Value::Text(body.to_owned()));
        out.push(Value::Null);
    }

    fn cols_per_row(&self) -> usize {
        if self.has_n() { 11 } else { 10 }
    }
}

/// A fixed-width timestamp, like the ones ferroping stores.
fn rfc3339(t_us: i64) -> String {
    let s = t_us / 1_000_000;
    format!(
        "2026-12-04T{:02}:{:02}:{:02}.{:06}Z",
        (s / 3600) % 24,
        (s / 60) % 60,
        s % 60,
        t_us % 1_000_000
    )
}

/// Picks which check each ping goes to.
struct Gen {
    rng: u64,
    cursor: i64,
    checks: i64,
    workload: Workload,
    body: String,
}

impl Gen {
    fn next_u64(&mut self) -> u64 {
        // xorshift64: fast and good enough for picking checks.
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        x
    }

    fn next_check(&mut self) -> i64 {
        match self.workload {
            Workload::Uniform | Workload::Bigbody => {
                let seq = self.cursor % self.checks + 1;
                self.cursor += 1;
                seq
            }
            Workload::Mixed => {
                let hot = (self.checks / 100).max(1);
                if self.next_u64().is_multiple_of(2) {
                    1 + (self.next_u64() % hot as u64) as i64
                } else {
                    hot + 1 + (self.next_u64() % (self.checks - hot) as u64) as i64
                }
            }
        }
    }

    fn next_body(&mut self) -> &str {
        if self.workload == Workload::Bigbody && self.next_u64().is_multiple_of(5) {
            &self.body
        } else {
            ""
        }
    }
}

fn open(path: &str, cache_mb: i64) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    // page_size must be set before WAL is enabled, as in db::connect_tuned.
    conn.execute_batch(&format!(
        "PRAGMA page_size = 16384;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -{};
         PRAGMA journal_size_limit = 67108864;
         CREATE TEMP TABLE IF NOT EXISTS mx (check_seq INTEGER PRIMARY KEY, mx INTEGER NOT NULL);",
        cache_mb * 1024
    ))?;
    conn.busy_timeout(Duration::from_secs(60))?;
    Ok(conn)
}

/// Fill every check with K pings, in time order (round after round), so the
/// starting state is what a long-running server would have.
fn prefill(conn: &mut Connection, l: &Layout, a: &Args, g: &mut Gen) -> rusqlite::Result<()> {
    conn.execute_batch(&l.schema())?;
    let tx = conn.transaction()?;
    {
        let mut ins_check =
            tx.prepare("INSERT INTO checks (seq, n_pings, last_ping_at) VALUES (?1, ?2, ?3)")?;
        for seq in 1..=a.checks {
            ins_check.execute(rusqlite::params![seq, a.keep, rfc3339(0)])?;
        }
        // Main-table insert: staging columns, then the strategy's extra ones.
        let (cols, extra) = match l.strat {
            Strategy::Retention | Strategy::Logical | Strategy::Compact => (format!("id, {}", l.stage_cols()), 0),
            Strategy::Modulo => (format!("id, {}, slot", l.stage_cols()), 1),
            Strategy::Slim => (
                "id, check_seq, n, kind, exit_code, rid, received_at, method, remote_addr, user_agent, duration_ms, has_body"
                    .to_owned(),
                0,
            ),
        };
        let n_params = if l.slim() {
            12
        } else {
            1 + l.cols_per_row() + extra
        };
        let marks = vec!["?"; n_params].join(", ");
        let mut ins = tx.prepare(&format!("INSERT INTO pings_main ({cols}) VALUES ({marks})"))?;
        let mut ins_body = if l.slim() {
            Some(tx.prepare("INSERT INTO ping_bodies (ping_id, body) VALUES (?1, ?2)")?)
        } else {
            None
        };
        let mut vals = Vec::with_capacity(16);
        let mut id = 0i64;
        for n in 1..=a.keep {
            for seq in 1..=a.checks {
                id += 1;
                let body = g.next_body().to_owned();
                vals.clear();
                vals.push(Value::Integer(id));
                l.row(&mut vals, seq, n, id * 1000, &body);
                match l.strat {
                    Strategy::Modulo => vals.push(Value::Integer(n % a.keep)),
                    Strategy::Slim => {
                        // Staging order: id, seq, n, kind, exit, rid, ts, method, addr, ua, body, dur.
                        let dur = vals.pop().unwrap();
                        vals.pop(); // body moves to ping_bodies
                        vals.push(dur);
                        vals.push(Value::Integer(!body.is_empty() as i64));
                        if let (false, Some(ins_body)) = (body.is_empty(), ins_body.as_mut()) {
                            ins_body.execute(rusqlite::params![id, body])?;
                        }
                    }
                    _ => {}
                }
                ins.execute(params_from_iter(vals.iter()))?;
            }
        }
        tx.execute(
            "INSERT INTO sqlite_sequence (name, seq) VALUES ('pings_new', ?1)",
            [id],
        )?;
    }
    tx.commit()?;
    conn.execute_batch(&l.main_index())?;
    conn.execute_batch("ANALYZE; PRAGMA wal_checkpoint(TRUNCATE);")?;
    Ok(())
}

/// Per-statement counters for the merge, printed at the end of the run.
#[derive(Default, Clone)]
struct Stat {
    calls: u64,
    secs: f64,
    rows: u64,
    vm_steps: u64,
    cache_hit: u64,
    cache_miss: u64,
    cache_write: u64,
}

static PROFILE: Mutex<Vec<(&'static str, Stat)>> = Mutex::new(Vec::new());

/// Read one `sqlite3_db_status` counter and reset it to zero.
fn take_db_counter(conn: &Connection, op: i32) -> u64 {
    let (mut cur, mut hi) = (0, 0);
    // SAFETY: the handle is valid while `conn` lives, and db_status only reads counters.
    unsafe { rusqlite::ffi::sqlite3_db_status(conn.handle(), op, &mut cur, &mut hi, 1) };
    cur as u64
}

fn record(conn: &Connection, label: &'static str, t0: Instant, rows: usize, vm_steps: i32) {
    use rusqlite::ffi::{
        SQLITE_DBSTATUS_CACHE_HIT, SQLITE_DBSTATUS_CACHE_MISS, SQLITE_DBSTATUS_CACHE_WRITE,
    };
    let secs = t0.elapsed().as_secs_f64();
    let mut p = PROFILE.lock().unwrap();
    let i = match p.iter().position(|(l, _)| *l == label) {
        Some(i) => i,
        None => {
            p.push((label, Stat::default()));
            p.len() - 1
        }
    };
    let st = &mut p[i].1;
    st.calls += 1;
    st.secs += secs;
    st.rows += rows as u64;
    st.vm_steps += vm_steps.max(0) as u64;
    st.cache_hit += take_db_counter(conn, SQLITE_DBSTATUS_CACHE_HIT);
    st.cache_miss += take_db_counter(conn, SQLITE_DBSTATUS_CACHE_MISS);
    st.cache_write += take_db_counter(conn, SQLITE_DBSTATUS_CACHE_WRITE);
}

fn reset_db_counters(conn: &Connection) {
    use rusqlite::ffi::{
        SQLITE_DBSTATUS_CACHE_HIT, SQLITE_DBSTATUS_CACHE_MISS, SQLITE_DBSTATUS_CACHE_WRITE,
    };
    for op in [
        SQLITE_DBSTATUS_CACHE_HIT,
        SQLITE_DBSTATUS_CACHE_MISS,
        SQLITE_DBSTATUS_CACHE_WRITE,
    ] {
        take_db_counter(conn, op);
    }
}

/// Run one statement of the merge and add its cost to `PROFILE` under `label`.
fn prof_exec<P: rusqlite::Params>(
    conn: &Connection,
    label: &'static str,
    sql: &str,
    params: P,
) -> rusqlite::Result<usize> {
    use rusqlite::StatementStatus;
    reset_db_counters(conn);
    let t0 = Instant::now();
    let mut stmt = conn.prepare_cached(sql)?;
    stmt.reset_status(StatementStatus::VmStep);
    let rows = stmt.execute(params)?;
    let vm = stmt.get_status(StatementStatus::VmStep);
    drop(stmt);
    record(conn, label, t0, rows, vm);
    Ok(rows)
}

/// Move staged pings into `pings_main`, trimming as the strategy says.
fn merge(conn: &mut Connection, l: &Layout, keep: i64, group: usize) -> rusqlite::Result<usize> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let moved = if l.strat == Strategy::Retention {
        let c = l.stage_cols();
        prof_exec(
            &tx,
            "insert main (sorted)",
            &format!(
                "INSERT INTO pings_main (id, {c}) SELECT id, {c} FROM pings_new ORDER BY check_seq, id"
            ),
            [],
        )?
    } else {
        prof_exec(&tx, "clear temp.mx", "DELETE FROM temp.mx", [])?;
        prof_exec(
            &tx,
            "build temp.mx",
            "INSERT INTO temp.mx SELECT check_seq, MAX(n) FROM pings_new GROUP BY check_seq",
            [],
        )?;
        // Group bounds over the touched checks: [lo, hi] ranges of `group` checks each.
        let bounds: Vec<(i64, i64)> = if group == 0 {
            vec![(i64::MIN, i64::MAX)]
        } else {
            let seqs: Vec<i64> = tx
                .prepare_cached("SELECT check_seq FROM temp.mx ORDER BY check_seq")?
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            seqs.chunks(group).map(|c| (c[0], c[c.len() - 1])).collect()
        };
        let (cols, sel) = l.merge_cols();
        let (verb, label) = if l.strat == Strategy::Modulo {
            ("INSERT OR REPLACE", "insert main (REPLACE)")
        } else {
            ("INSERT", "insert main")
        };
        // Only the newest K staged pings of a check are moved: older ones would be
        // trimmed right away. With `n` this is a plain comparison, no window function.
        let insert_sql = format!(
            "{verb} INTO pings_main ({cols}) SELECT {sel} FROM temp.mx s \
             CROSS JOIN pings_new p ON p.check_seq = s.check_seq AND p.n > s.mx - ?1 \
             WHERE s.check_seq BETWEEN ?2 AND ?3 ORDER BY p.check_seq, p.n"
        );
        let mut moved = 0;
        for (lo, hi) in bounds {
            if l.slim() {
                prof_exec(&tx, "trim bodies", TRIM_BODIES_SQL, [keep, lo, hi])?;
            }
            if matches!(
                l.strat,
                Strategy::Logical | Strategy::Slim | Strategy::Compact
            ) {
                prof_exec(&tx, "trim main (DELETE)", TRIM_MAIN_SQL, [keep, lo, hi])?;
            }
            moved += prof_exec(&tx, label, &insert_sql, [keep, lo, hi])?;
            if l.slim() {
                prof_exec(
                    &tx,
                    "insert bodies",
                    "INSERT INTO ping_bodies (ping_id, body) SELECT p.id, p.body FROM temp.mx s \
                     CROSS JOIN pings_new p ON p.check_seq = s.check_seq AND p.n > s.mx - ?1 \
                     WHERE p.body <> '' AND s.check_seq BETWEEN ?2 AND ?3 ORDER BY p.id",
                    [keep, lo, hi],
                )?;
            }
        }
        moved
    };
    prof_exec(&tx, "clear pings_new", "DELETE FROM pings_new", [])?;
    reset_db_counters(&tx);
    let t0 = Instant::now();
    tx.commit()?;
    record(conn, "commit", t0, 0, 0);
    Ok(moved)
}

fn print_profile() {
    let p = PROFILE.lock().unwrap();
    let merges = p
        .iter()
        .find(|(l, _)| *l == "commit")
        .map_or(1, |(_, st)| st.calls.max(1));
    println!(
        "merge profile (per merge):  step | ms | rows | VM steps | cache hit | cache miss | pages written"
    );
    for (label, st) in p.iter() {
        let c = merges as f64;
        println!(
            "  {label:<22} {:>7.1} {:>8.0} {:>11.0} {:>10.0} {:>10.0} {:>8.0}",
            st.secs * 1000.0 / c,
            st.rows as f64 / c,
            st.vm_steps as f64 / c,
            st.cache_hit as f64 / c,
            st.cache_miss as f64 / c,
            st.cache_write as f64 / c,
        );
    }
}

/// `CROSS JOIN` makes SQLite keep `temp.mx` as the outer loop, so each check
/// is one range scan of the `(check_seq, n)` index.
const TRIM_MAIN_SQL: &str = "DELETE FROM pings_main WHERE id IN (SELECT m.id FROM temp.mx s \
     CROSS JOIN pings_main m ON m.check_seq = s.check_seq AND m.n <= s.mx - ?1 \
     WHERE s.check_seq BETWEEN ?2 AND ?3)";
const TRIM_BODIES_SQL: &str = "DELETE FROM ping_bodies WHERE ping_id IN (SELECT m.id FROM temp.mx s \
     CROSS JOIN pings_main m ON m.check_seq = s.check_seq AND m.n <= s.mx - ?1 \
     WHERE m.has_body AND s.check_seq BETWEEN ?2 AND ?3)";
/// Today's per-check trim from `tasks/retention.rs`, by `check_seq`.
const TRIM_RETENTION_SQL: &str = "DELETE FROM pings_main WHERE check_seq = ?1 AND id < \
     (SELECT id FROM pings_main WHERE check_seq = ?1 ORDER BY id DESC LIMIT 1 OFFSET ?2)";

fn trim_checks(conn: &mut Connection, checks: &[i64], a: &Args) -> rusqlite::Result<usize> {
    let mut deleted = 0;
    for chunk in checks.chunks(a.chunk) {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare_cached(TRIM_RETENTION_SQL)?;
            for &seq in chunk {
                deleted += stmt.execute(rusqlite::params![seq, a.keep - 1])?;
            }
        }
        tx.commit()?;
    }
    Ok(deleted)
}

fn print_plans(conn: &Connection, l: &Layout) -> rusqlite::Result<()> {
    let queries: Vec<String> = match l.strat {
        Strategy::Retention => vec![TRIM_RETENTION_SQL.to_owned()],
        _ => {
            let (cols, sel) = l.merge_cols();
            let mut q = vec![format!(
                "INSERT INTO pings_main ({cols}) SELECT {sel} FROM temp.mx s CROSS JOIN pings_new p \
                 ON p.check_seq = s.check_seq AND p.n > s.mx - ?1 \
                 WHERE s.check_seq BETWEEN ?2 AND ?3 ORDER BY p.check_seq, p.n"
            )];
            if l.strat != Strategy::Modulo {
                q.push(TRIM_MAIN_SQL.to_owned());
            }
            if l.slim() {
                q.push(TRIM_BODIES_SQL.to_owned());
            }
            q
        }
    };
    for q in queries {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {q}"))?;
        let rows: Vec<String> = stmt
            .query_map(params_from_iter(vec![1i64; stmt.parameter_count()]), |r| {
                r.get::<_, String>(3)
            })?
            .collect::<Result<_, _>>()?;
        println!("plan: {}", rows.join(" | "));
    }
    Ok(())
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let i = ((v.len() - 1) as f64 * p).round() as usize;
    v[i]
}

fn main() -> rusqlite::Result<()> {
    let a = Args::parse();
    let l = Layout {
        strat: a.strategy,
        body_index: a.body_index,
    };
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", a.db));
    }
    let mut g = Gen {
        rng: a.seed | 1,
        cursor: 0,
        checks: a.checks,
        workload: a.workload,
        body: "x".repeat(BODY_LEN),
    };

    let mut conn = open(&a.db, a.cache_mb)?;
    let t = Instant::now();
    prefill(&mut conn, &l, &a, &mut g)?;
    println!(
        "== {:?} / {:?}: {} checks x {} pings prefilled in {:.1}s",
        a.strategy,
        a.workload,
        a.checks,
        a.keep,
        t.elapsed().as_secs_f64()
    );
    print_plans(&conn, &l)?;

    // n_pings per check, kept in memory like the Registry does.
    let mut n_pings = vec![a.keep; a.checks as usize + 1];
    let changed: Mutex<HashSet<i64>> = Mutex::new(HashSet::new());
    let stop = AtomicBool::new(false);
    let start = Instant::now();
    let base_us = a.checks * a.keep * 1000;

    let mut buckets = vec![0u64; a.duration as usize + 2];
    let mut gaps_ms = Vec::new();
    let mut merges_ms = Vec::new();
    let mut lock_wait_ms = Vec::new();
    let mut events = 0u64;

    let (passes, catch_up) = std::thread::scope(|s| -> rusqlite::Result<_> {
        // Today's retention task: its own connection, on a timer.
        let retention = (a.strategy == Strategy::Retention).then(|| {
            let (a, l, changed, stop) = (&a, &l, &changed, &stop);
            s.spawn(move || -> rusqlite::Result<Vec<(f64, f64, usize)>> {
                let mut rconn = open(&a.db, a.cache_mb)?;
                let mut passes = Vec::new();
                let mut next = Instant::now() + Duration::from_secs(a.retention_interval);
                while !stop.load(Ordering::Relaxed) {
                    if Instant::now() < next {
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    let p0 = Instant::now();
                    merge(&mut rconn, l, a.keep, a.merge_group)?;
                    let todo: Vec<i64> = std::mem::take(&mut *changed.lock().unwrap())
                        .into_iter()
                        .collect();
                    let deleted = trim_checks(&mut rconn, &todo, a)?;
                    passes.push((
                        (p0 - start).as_secs_f64(),
                        p0.elapsed().as_secs_f64(),
                        deleted,
                    ));
                    // Like MissedTickBehavior::Delay: the next pass starts one interval after this one ends.
                    next = Instant::now() + Duration::from_secs(a.retention_interval);
                }
                Ok(passes)
            })
        });

        let deadline = start + Duration::from_secs(a.duration);
        let cols = l.stage_cols();
        let per = l.cols_per_row();
        let row_marks = format!("({})", vec!["?"; per].join(", "));
        let mut last_commit = start;
        let mut batches = 0u64;
        let mut vals: Vec<Value> = Vec::with_capacity(a.batch * per);
        let mut snap: HashMap<i64, (i64, i64)> = HashMap::new();
        while Instant::now() < deadline {
            vals.clear();
            snap.clear();
            let t_us = base_us + start.elapsed().as_micros() as i64;
            for _ in 0..a.batch {
                let seq = g.next_check();
                let n = &mut n_pings[seq as usize];
                *n += 1;
                let n = *n;
                let body = g.next_body().to_owned();
                l.row(&mut vals, seq, n, t_us, &body);
                snap.insert(seq, (n, t_us));
            }
            let t0 = Instant::now();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            lock_wait_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            for chunk in vals.chunks(ROWS_PER_INSERT * per) {
                let rows = chunk.len() / per;
                let sql = format!(
                    "INSERT INTO pings_new ({cols}) VALUES {}",
                    vec![row_marks.as_str(); rows].join(", ")
                );
                tx.prepare_cached(&sql)?
                    .execute(params_from_iter(chunk.iter()))?;
            }
            {
                let mut up = tx.prepare_cached(
                    "UPDATE checks SET n_pings = ?1, last_ping_at = ?2 WHERE seq = ?3",
                )?;
                for (&seq, &(n, ts)) in &snap {
                    up.execute(rusqlite::params![n, rfc3339(ts), seq])?;
                }
            }
            tx.commit()?;
            let now = Instant::now();
            events += a.batch as u64;
            let b = (now - start).as_secs() as usize;
            if b < buckets.len() {
                buckets[b] += a.batch as u64;
            }
            gaps_ms.push((now - last_commit).as_secs_f64() * 1000.0);
            last_commit = now;
            if retention.is_some() {
                changed.lock().unwrap().extend(snap.keys().copied());
            }
            batches += 1;
            if batches.is_multiple_of(a.merge_every) {
                let m0 = Instant::now();
                merge(&mut conn, &l, a.keep, a.merge_group)?;
                merges_ms.push(m0.elapsed().as_secs_f64() * 1000.0);
            }
        }

        // Catch-up: the time until no retention debt is left once writing stops.
        let t_stop = Instant::now();
        stop.store(true, Ordering::Relaxed);
        let passes = match retention {
            Some(h) => h.join().expect("retention thread panicked")?,
            None => Vec::new(),
        };
        merge(&mut conn, &l, a.keep, a.merge_group)?;
        if a.strategy == Strategy::Retention {
            let todo: Vec<i64> = std::mem::take(&mut *changed.lock().unwrap())
                .into_iter()
                .collect();
            trim_checks(&mut conn, &todo, &a)?;
        }
        Ok((passes, t_stop.elapsed().as_secs_f64()))
    })?;

    let elapsed = a.duration as f64;
    let mut windows: Vec<f64> = buckets[1..a.duration as usize]
        .iter()
        .map(|&v| v as f64)
        .collect();
    let timeline: Vec<String> = windows
        .iter()
        .map(|v| format!("{:.0}", v / 1000.0))
        .collect();

    // Correctness: after the catch-up every check holds exactly its newest K pings.
    let wrong_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM (SELECT check_seq FROM pings_main GROUP BY check_seq HAVING COUNT(*) <> ?1)",
        [a.keep],
        |r| r.get(0),
    )?;
    let too_old: i64 = if l.has_n() {
        conn.query_row(
            "SELECT COUNT(*) FROM pings_main m JOIN checks c ON c.seq = m.check_seq WHERE m.n <= c.n_pings - ?1",
            [a.keep],
            |r| r.get(0),
        )?
    } else {
        0
    };
    let orphan_bodies: i64 = if l.slim() {
        conn.query_row(
            "SELECT COUNT(*) FROM ping_bodies b WHERE NOT EXISTS (SELECT 1 FROM pings_main m WHERE m.id = b.ping_id)",
            [],
            |r| r.get(0),
        )?
    } else {
        0
    };
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    let size_mb = std::fs::metadata(&a.db).map(|m| m.len()).unwrap_or(0) as f64 / 1_048_576.0;

    println!("saved/s (during)      {:.0}", events as f64 / elapsed);
    println!("catch-up after stop   {:.1} s", catch_up);
    println!(
        "effective/s           {:.0}  (events / (duration + catch-up))",
        events as f64 / (elapsed + catch_up)
    );
    println!(
        "1s windows k/s        min {:.1} | p5 {:.1} | p50 {:.1} | max {:.1}",
        pct(&mut windows.clone(), 0.0) / 1000.0,
        pct(&mut windows.clone(), 0.05) / 1000.0,
        pct(&mut windows.clone(), 0.5) / 1000.0,
        pct(&mut windows, 1.0) / 1000.0
    );
    println!(
        "commit gap ms         p50 {:.0} | p99 {:.0} | max {:.0}",
        pct(&mut gaps_ms.clone(), 0.5),
        pct(&mut gaps_ms.clone(), 0.99),
        pct(&mut gaps_ms, 1.0)
    );
    println!(
        "merge ms              p50 {:.0} | max {:.0}  ({} merges)",
        pct(&mut merges_ms.clone(), 0.5),
        pct(&mut merges_ms.clone(), 1.0),
        merges_ms.len()
    );
    println!(
        "lock wait ms          max {:.0}",
        pct(&mut lock_wait_ms, 1.0)
    );
    for (at, dur, deleted) in &passes {
        println!("retention pass        at {at:.0}s took {dur:.1}s deleted {deleted}");
    }
    println!("db size               {size_mb:.0} MB");
    print_profile();
    println!(
        "verify                {}  (checks with != K rows: {wrong_count}, rows older than K: {too_old}, orphan bodies: {orphan_bodies})",
        if wrong_count == 0 && too_old == 0 && orphan_bodies == 0 {
            "OK"
        } else {
            "FAILED"
        }
    );
    println!("timeline k/s          {}", timeline.join(" "));
    Ok(())
}
