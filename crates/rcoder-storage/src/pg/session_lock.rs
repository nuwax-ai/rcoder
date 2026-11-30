//! PG session advisory lock 的通用形态：持锁连接存活即持有所有权。
//!
//! 调用方拿到的是原子所有权标记；连接保活失败会把标记翻回 false。锁会话永不回到业务连接池，
//! 进程退出或会话断开时由 PG 自动释放。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::config::PostgresConfig;
use crate::db::schema::Component;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

const POLL_INTERVAL: Duration = Duration::from_secs(5);

pub(crate) struct PgSessionLock {
    is_owner: Arc<AtomicBool>,
    cancel: CancellationToken,
    finished: tokio::sync::watch::Receiver<Option<Result<(), String>>>,
}

impl PgSessionLock {
    pub(crate) fn spawn(config: PostgresConfig, component: Component, key: i64) -> Self {
        let is_owner = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let task_owner = Arc::clone(&is_owner);
        let task_cancel = cancel.clone();
        let (finished_tx, finished) = tokio::sync::watch::channel(None);
        tokio::spawn(async move {
            let result = run(config, component, key, task_owner, task_cancel).await;
            finished_tx.send_replace(Some(result.map_err(|error| error.to_string())));
        });
        Self {
            is_owner,
            cancel,
            finished,
        }
    }

    pub(crate) fn is_owner(&self) -> bool {
        self.is_owner.load(Ordering::Acquire)
    }

    /// 等专用连接真正关闭。取消等待不会取消关闭本身。
    pub(crate) async fn shutdown(&self) -> anyhow::Result<()> {
        self.cancel.cancel();
        let mut finished = self.finished.clone();
        loop {
            if let Some(result) = finished.borrow_and_update().clone() {
                return result.map_err(anyhow::Error::msg);
            }
            finished.changed().await.map_err(|_| {
                anyhow::anyhow!("PG session-lock task exited without shutdown confirmation")
            })?;
        }
    }
}

impl Drop for PgSessionLock {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn run(
    mut config: PostgresConfig,
    component: Component,
    key: i64,
    is_owner: Arc<AtomicBool>,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    // 这把锁的连接永远不回到业务池；一次不确定的探测就结束整个 owner runtime。
    config.max_connections = Some(1);
    config.min_connections = Some(0);
    loop {
        if cancel.is_cancelled() {
            break;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
        if cancel.is_cancelled() {
            break;
        }
        let owner = match crate::db::postgres::open(&config, vec![component]).await {
            Ok(owner) => owner,
            Err(error) => {
                warn!(%error, "Warm-pool ownership connection unavailable");
                continue;
            }
        };
        let job_cancel = cancel.child_token();
        let stop_job = job_cancel.clone();
        let flag = is_owner.clone();
        let mut job = Box::pin(owner.execute(move |db| async move {
            let mut connection = db.connection().await?;
            loop {
                let query = async {
                    if flag.load(Ordering::Acquire) {
                        toasty::sql::query("SELECT 1").exec(&mut connection).await?;
                    } else {
                        let rows = toasty::sql::query("SELECT pg_try_advisory_lock($1)")
                            .bind(key)
                            .exec(&mut connection)
                            .await?;
                        let acquired = match rows.as_slice() {
                            [toasty_core::stmt::Value::Record(record)] => {
                                match record.fields.as_slice() {
                                    [toasty_core::stmt::Value::Bool(value)] => *value,
                                    _ => anyhow::bail!("Invalid session-lock result type"),
                                }
                            }
                            _ => anyhow::bail!("Invalid session-lock result shape"),
                        };
                        flag.store(acquired, Ordering::Release);
                    }
                    Ok::<_, anyhow::Error>(())
                };
                tokio::select! {
                    biased;
                    _ = job_cancel.cancelled() => break,
                    result = tokio::time::timeout(POLL_INTERVAL, query) => { result??; }
                }
                tokio::select! {
                    biased;
                    _ = job_cancel.cancelled() => break,
                    _ = tokio::time::sleep(POLL_INTERVAL) => {}
                }
            }
            Ok(())
        }));
        tokio::select! {
            biased;
            _ = cancel.cancelled() => { stop_job.cancel(); drop(job.as_mut().await); }
            result = job.as_mut() => { if let Err(error) = result { warn!(%error, "Warm-pool ownership session ended"); } }
        }
        is_owner.store(false, Ordering::Release);
        drop(job);
        owner.shutdown().await?;
    }
    is_owner.store(false, Ordering::Release);
    info!("[STORAGE_PG] warm-pool ownership stopped after dedicated runtime close");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn wait_for_owner(lock: &PgSessionLock, expected: bool) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while lock.is_owner() != expected {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("session lock ownership must converge");
    }

    #[tokio::test]
    async fn only_one_session_owns_the_lock_and_shutdown_hands_it_over() {
        let Some(dsn) = crate::pg::test_support::test_dsn().await else {
            return;
        };
        let schema = format!("warm_pool_lock_{}", uuid::Uuid::new_v4().simple());
        let mut admin = toasty::Db::builder()
            .connect(&dsn)
            .await
            .expect("connect the test database");
        toasty::sql::statement(format!("CREATE SCHEMA {schema}"))
            .exec(&mut admin)
            .await
            .expect("create an isolated schema");
        drop(admin);
        let separator = if dsn.contains('?') { '&' } else { '?' };
        let scoped = format!("{dsn}{separator}options=-csearch_path%3D{schema}");
        let config = PostgresConfig {
            url: Some(scoped),
            ..Default::default()
        };
        let key = 0x7465_7374_6c6f_636b;
        let first = PgSessionLock::spawn(config.clone(), Component::Sandbox, key);
        wait_for_owner(&first, true).await;
        let second = PgSessionLock::spawn(config, Component::Sandbox, key);
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(!second.is_owner(), "a second owner must not appear");

        first.shutdown().await.expect("release the first session");
        wait_for_owner(&second, true).await;
        second.shutdown().await.expect("release the second session");
        assert!(!first.is_owner());
        assert!(!second.is_owner());

        let mut admin = toasty::Db::builder()
            .connect(&dsn)
            .await
            .expect("reconnect the test database");
        drop(
            toasty::sql::statement(format!("DROP SCHEMA {schema} CASCADE"))
                .exec(&mut admin)
                .await,
        );
    }
}
