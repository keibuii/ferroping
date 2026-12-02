//! Retention: keeps the database small by trimming old history.
//!
//! Each check keeps its newest N pings and N flips; delivered or permanently
//! failed outbox rows are dropped after 7 days.

use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use tokio::task::JoinHandle;

use crate::clock::Clock;
use crate::db::{DbResult, ts};

#[derive(Debug, Clone, Copy)]
pub struct RetentionConfig {
    pub pings_kept: u32,
    pub flips_kept: u32,
    pub interval: Duration,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct RetentionStats {
    pub pings_deleted: u64,
    pub flips_deleted: u64,
    pub outbox_deleted: u64,
}

const OUTBOX_KEEP_DAYS: i64 = 7;

/// One retention pass.
pub async fn run_once(
    pool: &SqlitePool,
    cfg: &RetentionConfig,
    now: DateTime<Utc>,
) -> DbResult<RetentionStats> {
    let pings_kept = i64::from(cfg.pings_kept);
    let flips_kept = i64::from(cfg.flips_kept);
    // ROW_NUMBER() numbers each check's rows newest-first; anything past N goes.
    let pings_deleted = sqlx::query!(
        r#"DELETE FROM pings WHERE id IN (
             SELECT id FROM (
               SELECT id, ROW_NUMBER() OVER (PARTITION BY check_seq ORDER BY id DESC) AS rn FROM pings
             ) WHERE rn > ?)"#,
        pings_kept
    )
    .execute(pool)
    .await?
    .rows_affected();
    let flips_deleted = sqlx::query!(
        r#"DELETE FROM flips WHERE id IN (
             SELECT id FROM (
               SELECT id, ROW_NUMBER() OVER (PARTITION BY check_id ORDER BY id DESC) AS rn FROM flips
             ) WHERE rn > ?)
           AND id NOT IN (SELECT flip_id FROM outbox WHERE state = 'pending')"#,
        flips_kept
    )
    .execute(pool)
    .await?
    .rows_affected();
    let cutoff = ts(now - chrono::Duration::days(OUTBOX_KEEP_DAYS));
    let outbox_deleted = sqlx::query!(
        "DELETE FROM outbox WHERE state IN ('sent', 'failed') AND updated_at < ?",
        cutoff
    )
    .execute(pool)
    .await?
    .rows_affected();
    Ok(RetentionStats {
        pings_deleted,
        flips_deleted,
        outbox_deleted,
    })
}

pub fn spawn_retention(
    pool: SqlitePool,
    cfg: RetentionConfig,
    clock: std::sync::Arc<dyn Clock>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(cfg.interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            match run_once(&pool, &cfg, clock.now()).await {
                Ok(s) => tracing::debug!(?s, "retention pass"),
                Err(e) => tracing::error!(error = %e, "retention failed"),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{self, checks, ts};
    use crate::model::Check;
    use crate::schedule::period_secs;
    use chrono::{Duration as CDuration, TimeZone, Utc};
    use uuid::Uuid;

    fn t0() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap()
    }

    #[tokio::test]
    async fn retention_keeps_newest_n_per_check() {
        let (pool, _d) = db::tests::test_pool().await;
        let mut ids = Vec::new();
        for _ in 0..2 {
            let c = Check::new(
                Uuid::new_v4(),
                "c",
                period_secs(60),
                CDuration::seconds(0),
                t0(),
            );
            checks::insert(&pool, &c).await.unwrap();
            for i in 0..150 {
                sqlx::query("INSERT INTO pings (check_seq, kind, received_at, method, body) VALUES ((SELECT seq FROM checks WHERE id = ?), 'success', ?, 'GET', ?)")
                    .bind(c.id.to_string())
                    .bind(ts(t0() + CDuration::seconds(i)))
                    .bind(i.to_string())
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            for _ in 0..5 {
                sqlx::query("INSERT INTO flips (check_id, from_status, to_status, at, reason) VALUES (?, 'up', 'down', ?, 'x')")
                    .bind(c.id.to_string())
                    .bind(ts(t0()))
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            ids.push(c.id);
        }
        let cfg = RetentionConfig {
            pings_kept: 100,
            flips_kept: 3,
            interval: std::time::Duration::from_secs(300),
        };
        let stats = run_once(&pool, &cfg, t0()).await.unwrap();
        assert_eq!(stats.pings_deleted, 100);
        assert_eq!(stats.flips_deleted, 4);
        for id in ids {
            let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pings WHERE check_seq = (SELECT seq FROM checks WHERE id = ?)")
                .bind(id.to_string())
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(n, 100);
            let oldest: String =
                sqlx::query_scalar("SELECT body FROM pings WHERE check_seq = (SELECT seq FROM checks WHERE id = ?) ORDER BY id LIMIT 1")
                    .bind(id.to_string())
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(oldest, "50");
        }
    }

    #[tokio::test]
    async fn retention_drops_old_finished_outbox_rows() {
        let (pool, _d) = db::tests::test_pool().await;
        let c = Check::new(
            Uuid::new_v4(),
            "c",
            period_secs(60),
            CDuration::seconds(0),
            t0(),
        );
        checks::insert(&pool, &c).await.unwrap();
        let ch = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO channels (id, name, kind, config, created_at) VALUES (?, 'h', 'webhook', '{}', ?)")
            .bind(&ch).bind(ts(t0())).execute(&pool).await.unwrap();
        let flip = sqlx::query("INSERT INTO flips (check_id, from_status, to_status, at, reason) VALUES (?, 'up', 'down', ?, 'x')")
            .bind(c.id.to_string()).bind(ts(t0())).execute(&pool).await.unwrap().last_insert_rowid();
        for (state, age_days) in [("sent", 8), ("failed", 8), ("sent", 1), ("pending", 30)] {
            let at = ts(t0() - CDuration::days(age_days));
            sqlx::query("INSERT INTO outbox (flip_id, channel_id, state, next_attempt_at, updated_at) VALUES (?, ?, ?, ?, ?)")
                .bind(flip).bind(&ch).bind(state).bind(&at).bind(&at).execute(&pool).await.unwrap();
        }
        let cfg = RetentionConfig {
            pings_kept: 100,
            flips_kept: 100,
            interval: std::time::Duration::from_secs(300),
        };
        let stats = run_once(&pool, &cfg, t0()).await.unwrap();
        assert_eq!(stats.outbox_deleted, 2);
    }
}
