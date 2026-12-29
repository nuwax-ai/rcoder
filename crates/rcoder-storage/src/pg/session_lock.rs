//! PG session advisory lock 的通用形态：持锁连接存活即持有所有权。
//!
//! 调用方拿到的是原子所有权标记；连接保活失败会把标记翻回 false。锁会话永不回到业务连接池，
//! 进程退出或会话断开时由 PG 自动释放（进程被 SIGKILL 也一样：内核会关掉它的套接字）。
//!
//! 对端没了（节点宕机、网络分区）时 PG 那一侧要能及时发现并关掉会话，锁才会被释放。PG 默认的
//! TCP keepalive 要两个多小时才放弃，所以锁会话一建立就把它调短（[`KEEPALIVE_STATEMENTS`]）；
//! 调不动就照常用，只告警——不让"锁拿不到"挡住启动或补池以外的任何事。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::config::PostgresConfig;
use crate::db::schema::Component;

/// 抢锁/保活轮询间隔（故障切换时延上限 ≈ 本间隔 + 连接超时）。
const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// 锁会话的 TCP keepalive：空闲 15 秒开始探测，每 5 秒一次，3 次不通就断——对端没了约 30 秒后发现。
const KEEPALIVE_STATEMENTS: &[&str] = &[
    "SET tcp_keepalives_idle = 15",
    "SET tcp_keepalives_interval = 5",
    "SET tcp_keepalives_count = 3",
];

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
            if let Err(error) = &result {
                // 锁任务退出了、又没人叫它停：之后这个进程永远不是 owner，温池不会再补。必须留下痕迹。
                error!(
                    %error,
                    "warm-pool ownership: the lock task gave up; this process will not own the pool until it restarts"
                );
            }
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
            for statement in KEEPALIVE_STATEMENTS {
                if let Err(error) = toasty::sql::statement(*statement)
                    .exec(&mut connection)
                    .await
                {
                    warn!(
                        %error,
                        statement,
                        "Warm-pool ownership: the lock session's TCP keepalive could not be shortened; \
                         a lost peer may keep the lock until PostgreSQL's default keepalive gives up"
                    );
                    break;
                }
            }
            let mut held = false;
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
                        if acquired && !held {
                            held = true;
                            info!(key, "Warm-pool ownership acquired");
                        }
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
        if is_owner.swap(false, Ordering::AcqRel) {
            info!(key, "Warm-pool ownership released");
        }
        drop(job);
        // 专用运行时没关干净也不让锁任务死掉：连接随线程结束而断，锁由 PG 释放，换一条连接重来。
        if let Err(error) = owner.shutdown().await {
            error!(%error, "Warm-pool ownership: closing the dedicated runtime failed; reopening");
        }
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

    /// 一次性的隔离 schema：建表基线只落在这里，不碰库里的其它表。
    async fn isolated_dsn(dsn: &str) -> (String, String) {
        let schema = format!("warm_pool_lock_{}", uuid::Uuid::new_v4().simple());
        let mut admin = toasty::Db::builder()
            .connect(dsn)
            .await
            .expect("connect the test database");
        toasty::sql::statement(format!("CREATE SCHEMA {schema}"))
            .exec(&mut admin)
            .await
            .expect("create an isolated schema");
        drop(admin);
        let separator = if dsn.contains('?') { '&' } else { '?' };
        (
            format!("{dsn}{separator}options=-csearch_path%3D{schema}"),
            schema,
        )
    }

    async fn drop_schema(dsn: &str, schema: &str) {
        let mut admin = toasty::Db::builder()
            .connect(dsn)
            .await
            .expect("reconnect the test database");
        drop(
            toasty::sql::statement(format!("DROP SCHEMA {schema} CASCADE"))
                .exec(&mut admin)
                .await,
        );
    }

    #[tokio::test]
    async fn only_one_session_owns_the_lock_and_shutdown_hands_it_over() {
        let Some(dsn) = crate::pg::test_support::test_dsn().await else {
            return;
        };
        let (scoped, schema) = isolated_dsn(&dsn).await;
        let config = PostgresConfig {
            url: Some(scoped),
            ..Default::default()
        };
        let key = 0x7465_7374_6c6f_636b;
        let first = PgSessionLock::spawn(config.clone(), Component::Opensandbox, key);
        wait_for_owner(&first, true).await;
        let second = PgSessionLock::spawn(config, Component::Opensandbox, key);
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(!second.is_owner(), "a second owner must not appear");

        first.shutdown().await.expect("release the first session");
        assert!(!first.is_owner());
        wait_for_owner(&second, true).await;
        second.shutdown().await.expect("release the second session");
        assert!(!second.is_owner());

        drop_schema(&dsn, &schema).await;
    }

    /// 持锁会话被 PG 掐掉（连接断了，不是正常 shutdown）：本方先放弃所有权——探活发现连接没了——
    /// 再换一条连接把锁拿回来。掐掉到放弃不超过一个探活周期加一次探活超时。
    #[tokio::test]
    async fn a_dropped_session_gives_up_ownership_and_then_takes_the_lock_back() {
        let Some(dsn) = crate::pg::test_support::test_dsn().await else {
            return;
        };
        let (mut scoped, schema) = isolated_dsn(&dsn).await;
        let application_name = format!("warmlock{}", uuid::Uuid::new_v4().simple());
        scoped.push_str("&application_name=");
        scoped.push_str(&application_name);
        let holder = PgSessionLock::spawn(
            PostgresConfig {
                url: Some(scoped),
                ..Default::default()
            },
            Component::Opensandbox,
            0x7465_7374_6b69_6c6c,
        );
        wait_for_owner(&holder, true).await;
        assert_eq!(
            session_count(&dsn, &application_name).await,
            1,
            "the lock owns one dedicated connection"
        );

        terminate_sessions(&dsn, &application_name).await;
        wait_for_owner(&holder, false).await;
        wait_for_owner(&holder, true).await;

        holder.shutdown().await.expect("release");
        assert!(!holder.is_owner());
        drop_schema(&dsn, &schema).await;
    }

    async fn session_count(dsn: &str, application_name: &str) -> i64 {
        let mut admin = toasty::Db::builder()
            .connect(dsn)
            .await
            .expect("connect the test database");
        let rows = toasty::sql::query(
            "SELECT count(*) FROM pg_stat_activity WHERE application_name=$1 AND datname=current_database()",
        )
        .bind(application_name.to_string())
        .exec(&mut admin)
        .await
        .expect("count the lock sessions");
        match rows.as_slice() {
            [toasty_core::stmt::Value::Record(record)] => match record.fields.as_slice() {
                [toasty_core::stmt::Value::I64(count)] => *count,
                _ => panic!("Unexpected count column type"),
            },
            _ => panic!("Unexpected count row shape"),
        }
    }

    async fn terminate_sessions(dsn: &str, application_name: &str) {
        let mut admin = toasty::Db::builder()
            .connect(dsn)
            .await
            .expect("connect the test database");
        // 先记下 pid 再逐个终止：不能在一条语句里一边读一边杀。
        let rows = toasty::sql::query(
            "SELECT pid FROM pg_stat_activity WHERE application_name=$1 AND datname=current_database()",
        )
        .bind(application_name.to_string())
        .exec(&mut admin)
        .await
        .expect("find the lock sessions");
        for row in rows {
            let toasty_core::stmt::Value::Record(record) = row else {
                panic!("Unexpected row shape");
            };
            let [toasty_core::stmt::Value::I32(pid)] = record.fields.as_slice() else {
                panic!("Unexpected pid column type");
            };
            toasty::sql::statement(format!("SELECT pg_terminate_backend({pid})"))
                .exec(&mut admin)
                .await
                .expect("terminate the lock session");
        }
    }

    /// 锁会话建立时把 TCP keepalive 调短：对端没了约 30 秒后 PG 就会关掉会话、放开锁，
    /// 而不是等到默认的两个多小时。
    #[tokio::test]
    async fn the_lock_session_shortens_tcp_keepalive() {
        let Some(dsn) = crate::pg::test_support::test_dsn().await else {
            return;
        };
        let mut connection = toasty::Db::builder()
            .connect(&dsn)
            .await
            .expect("connect the test database");
        for statement in KEEPALIVE_STATEMENTS {
            toasty::sql::statement(*statement)
                .exec(&mut connection)
                .await
                .expect("SET is accepted on a plain session");
        }
        // 三个都是以秒 / 次计的整数 GUC，SHOW 回来的是不带单位的数字
        for (name, expected) in [
            ("tcp_keepalives_idle", "15"),
            ("tcp_keepalives_interval", "5"),
            ("tcp_keepalives_count", "3"),
        ] {
            let rows = toasty::sql::query(format!("SHOW {name}"))
                .exec(&mut connection)
                .await
                .expect("SHOW the setting");
            let shown = match rows.as_slice() {
                [toasty_core::stmt::Value::Record(record)] => match record.fields.as_slice() {
                    [toasty_core::stmt::Value::String(value)] => value.clone(),
                    _ => panic!("Unexpected SHOW column type for {name}"),
                },
                _ => panic!("Unexpected SHOW row shape for {name}"),
            };
            assert_eq!(shown, expected, "{name}");
        }
    }
}
