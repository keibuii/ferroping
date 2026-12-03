//! Test harness: runs a real ferroping server on a random port with a temp DB.
#![allow(dead_code)]

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ferroping::app::{self, AppState, Background, WriterMode};
use ferroping::common::clock::SystemClock;
use ferroping::common::config::Config;
use tempfile::TempDir;
use tokio::sync::oneshot;
use uuid::Uuid;

pub struct TestApp {
    pub addr: SocketAddr,
    pub base: String,
    pub client: reqwest::Client,
    pub state: AppState,
    pub dir: TempDir,
    stop: Option<oneshot::Sender<()>>,
    server: Option<tokio::task::JoinHandle<()>>,
    background: Option<Background>,
}

pub fn test_config(dir: &TempDir) -> Config {
    Config {
        data_dir: dir.path().to_path_buf(),
        writer_flush_ms: 20,
        api_key: Some("test-key".into()),
        admin_password: Some("admin-pass".into()),
        ..Config::default()
    }
}

impl TestApp {
    pub async fn spawn(f: impl FnOnce(&mut Config)) -> TestApp {
        Self::spawn_in(tempfile::tempdir().unwrap(), WriterMode::Normal, f).await
    }

    pub async fn spawn_in(dir: TempDir, mode: WriterMode, f: impl FnOnce(&mut Config)) -> TestApp {
        ferroping::install_crypto_provider();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = test_config(&dir);
        cfg.base_url = format!("http://{addr}");
        f(&mut cfg);
        let (router, state, background) = app::build_with(cfg, Arc::new(SystemClock), mode)
            .await
            .unwrap();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await
            .unwrap();
        });
        TestApp {
            addr,
            base: format!("http://{addr}"),
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            state,
            dir,
            stop: Some(stop_tx),
            server: Some(server),
            background: Some(background),
        }
    }

    /// Stop the server and background tasks; returns the data dir for reuse.
    pub async fn shutdown(self) -> TempDir {
        let TestApp {
            state,
            dir,
            stop,
            server,
            background,
            ..
        } = self;
        if let Some(stop) = stop {
            let _ = stop.send(());
        }
        if let Some(server) = server {
            let _ = server.await;
        }
        background.unwrap().shutdown(state).await;
        dir
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    /// Create a period check through the REST API; returns its public id.
    /// Ping it with `ping_key(id)`.
    pub async fn create_check(&self, period_secs: i64, grace_secs: i64) -> Uuid {
        let res = self
            .client
            .post(self.url("/api/v1/checks"))
            .bearer_auth("test-key")
            .json(&serde_json::json!({
                "name": "test-check",
                "schedule": {"kind": "period", "period_secs": period_secs},
                "grace_secs": grace_secs,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 201);
        let v: serde_json::Value = res.json().await.unwrap();
        v["id"].as_str().unwrap().parse().unwrap()
    }

    /// The secret ping key of a check (what `/ping/...` URLs use).
    pub fn ping_key(&self, id: Uuid) -> Uuid {
        self.state.registry.get(&id).expect("check exists").ping_key
    }

    pub async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
            .fetch_one(&self.state.pool)
            .await
            .unwrap()
    }
}

/// Poll `f` until it returns true, or panic after `timeout`.
pub async fn eventually<F, Fut>(timeout: Duration, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let start = tokio::time::Instant::now();
    loop {
        if f().await {
            return;
        }
        if start.elapsed() > timeout {
            panic!("condition not met within {timeout:?}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
