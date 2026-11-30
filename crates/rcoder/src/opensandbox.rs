//! OpenSandbox 兼容门面的装配：独立库 + 独立的 kube client + 核心 + 种子 + 重启对账 + 回收任务
//! + 专用监听。组合根的一部分。
//!
//! 没启用时什么都不做——无监听、无任务、无连接，进程行为与没有这个功能时完全一致。
//! 启用后任何一步失败都直接让启动失败：不静默降级成"监听在、功能坏"。
//!
//! 装配前提是 `kubernetes` 与 `rcoder-pg` 两个 feature：核心在 `kubernetes` 下才编译，
//! 独立库走 `rcoder-pg` 的 PG 连接层。

use rcoder_engine::config::AppConfig;
#[cfg(all(feature = "kubernetes", feature = "rcoder-pg"))]
use rcoder_engine::config::StorageBackend;
#[cfg(all(feature = "kubernetes", feature = "rcoder-pg"))]
use rcoder_storage::config::PostgresConfig;

/// 关机时等回收器停手的上限。它一轮很短；真卡在一次 K8s 调用上，不值得为它把后面的排空
/// 都拖过关机的截止时刻——锁照样放开，遗留的半行由下一个进程的重启对账接着收。
const REAPER_DRAIN_CAP: std::time::Duration = std::time::Duration::from_secs(5);

/// OpenSandbox 门面的长活任务：专用监听、补池器、回收器，外加温池的所有权。
pub(crate) struct OpensandboxTasks {
    listener: tokio::task::JoinHandle<()>,
    replenisher: tokio::task::JoinHandle<()>,
    reaper: tokio::task::JoinHandle<()>,
    ownership: Option<std::sync::Arc<dyn shared_types::sandbox::WarmPoolOwnership>>,
}

impl OpensandboxTasks {
    /// 关机：先等专用监听排空，等补池器收尾，等回收器停手，最后才放开温池的所有权。
    ///
    /// 等补池器是必要的：它收到停止信号时会把在建的保温实例当场收尾（撤销那一行、删 Pod），
    /// 这要一次写库加一次 K8s 调用。不等的话，运行时一关它就没了，那一行要占到创建预算才被回收器收走，
    /// 这期间它算在水位里，池子不补（31.45 上实测：节点忙的时候三秒内做不完）。到截止时刻还没做完不算
    /// 关机失败——那一行由回收器或下一个进程的重启对账收敛。
    ///
    /// 所有权放在最后：先放开的话，下一个进程可能在旧进程的回收器还没停手时就按新配置接管，
    /// 两边又各按各的配置收敛同一个池子。
    ///
    /// 这段顺序要进程真的优雅退出才轮得到：当前镜像的入口脚本给 rcoder 发完 TERM 几毫秒就退出，
    /// rcoder 随之被 SIGKILL，锁靠 PG 在连接断开时释放。
    pub(crate) async fn drain(self, deadline: tokio::time::Instant) -> anyhow::Result<()> {
        let Self {
            mut listener,
            mut replenisher,
            mut reaper,
            ownership,
        } = self;
        tokio::time::timeout_at(deadline, &mut listener)
            .await
            .map_err(|_| anyhow::anyhow!("OpenSandbox listener drain timed out"))??;
        match tokio::time::timeout_at(deadline, &mut replenisher).await {
            Ok(Ok(())) => {}
            // 任务自己出错退出（panic）：不说一声就只剩一个再也不跑的后台任务。
            Ok(Err(error)) => tracing::error!(
                %error,
                "opensandbox_sandbox: the warm pool replenisher ended with an error at shutdown"
            ),
            Err(_) => tracing::warn!(
                "opensandbox_sandbox: the warm pool replenisher did not finish before the shutdown deadline; \
                 an in-flight warm instance is left to the reaper or the restart recovery"
            ),
        }
        let reaper_deadline = deadline.min(tokio::time::Instant::now() + REAPER_DRAIN_CAP);
        match tokio::time::timeout_at(reaper_deadline, &mut reaper).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::error!(
                %error,
                "opensandbox_sandbox: the reaper ended with an error at shutdown"
            ),
            Err(_) => tracing::warn!(
                "opensandbox_sandbox: the reaper did not stop within {:?}; \
                 an instance it was retiring is left to the restart recovery",
                REAPER_DRAIN_CAP
            ),
        }
        if let Some(ownership) = ownership {
            match tokio::time::timeout_at(deadline, ownership.release()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, "opensandbox_sandbox: releasing warm-pool ownership failed")
                }
                Err(_) => tracing::warn!(
                    "opensandbox_sandbox: warm-pool ownership did not close before the shutdown deadline"
                ),
            }
        }
        Ok(())
    }
}

/// OpenSandbox 专用监听的端口决定：`Ok(None)` = 没启用，不起监听。
///
/// 与主服务端口相撞在这里就报错，而不是等到两边都去 bind、其中一边起不来。
pub(crate) fn listener_port(config: &AppConfig) -> anyhow::Result<Option<u16>> {
    if !config.opensandbox_sandbox.enabled {
        return Ok(None);
    }
    let port = config.opensandbox_sandbox.listen_port;
    if port == 0 {
        anyhow::bail!("opensandbox_sandbox.listen_port must not be 0");
    }
    if port == config.port {
        anyhow::bail!(
            "opensandbox_sandbox.listen_port ({port}) collides with the main service port; pick another port"
        );
    }
    Ok(Some(port))
}

#[cfg(all(feature = "kubernetes", feature = "rcoder-pg"))]
/// OpenSandbox 独立库的连接配置：复用主 PG 的连接参数，只把库名换掉。
///
/// 主 PG 有两种配法：离散字段（chart 经 `RCODER_PG_*` 环境变量注入的就是这种）或整串 DSN
/// （设了之后优先）。两种都只动库名。连接池也是独立的一份，大小与主库的配置相同——
/// 主库的 `max_connections` 是"每个池"的上限。
pub(crate) fn database_config(config: &AppConfig) -> anyhow::Result<PostgresConfig> {
    if config.storage.backend != StorageBackend::Postgres {
        anyhow::bail!("opensandbox_sandbox.enabled=true needs storage.backend = postgres");
    }
    let database = config.opensandbox_sandbox.postgres_database.as_str();
    if !is_plain_database_name(database) {
        anyhow::bail!(
            "opensandbox_sandbox.postgres_database {database:?}: use lowercase letters, digits and underscores, starting with a letter or underscore"
        );
    }
    let mut postgres = config.storage.postgres.clone();
    match postgres.url.as_deref() {
        Some(url) => {
            postgres.url = Some(replace_database(url, database).map_err(anyhow::Error::msg)?)
        }
        None if postgres.host.is_some() => postgres.database = Some(database.to_string()),
        None => anyhow::bail!(
            "opensandbox_sandbox.enabled=true needs the main PostgreSQL connection (storage.postgres.url or storage.postgres.host)"
        ),
    }
    Ok(postgres)
}

#[cfg(all(feature = "kubernetes", feature = "rcoder-pg"))]
/// 库名只用不需要加引号的字符：它会原样出现在 URL 路径与提示操作的 SQL 里。
fn is_plain_database_name(database: &str) -> bool {
    let Some(first) = database.as_bytes().first() else {
        return false;
    };
    let starts_well = first.is_ascii_lowercase() || *first == b'_';
    let rest_is_well = database
        .bytes()
        .skip(1)
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
    starts_well && rest_is_well && database.len() <= 63
}

#[cfg(all(feature = "kubernetes", feature = "rcoder-pg"))]
/// 把 `postgres://user:pass@host:5432/main?sslmode=disable` 的库名换成 `database`。
fn replace_database(url: &str, database: &str) -> Result<String, String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("storage.postgres.url {url:?} is not a URL"))?;
    if scheme.is_empty() || rest.is_empty() {
        return Err(format!("storage.postgres.url {url:?} is not a URL"));
    }
    // 主机部分到第一个 `/` 为止；查询串跟在库名后面
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    let query = tail
        .split_once('?')
        .map(|(_, query)| format!("?{query}"))
        .unwrap_or_default();
    if authority.is_empty() {
        return Err(format!("storage.postgres.url {url:?} has no host"));
    }
    Ok(format!("{scheme}://{authority}/{database}{query}"))
}

#[cfg(all(feature = "kubernetes", feature = "rcoder-pg"))]
pub(crate) async fn start(
    config: &AppConfig,
    shutdown_tx: &tokio::sync::broadcast::Sender<()>,
) -> anyhow::Result<Option<OpensandboxTasks>> {
    use std::sync::Arc;

    use rcoder_engine::service::opensandbox::{OpensandboxManager, runtime::K8sOpensandboxRuntime};
    use sandbox_opensandbox::OpensandboxCore;

    let Some(port) = listener_port(config)? else {
        return Ok(None);
    };
    let settings = &config.opensandbox_sandbox;
    let k8s =
        docker_manager::runtime::k8s_sandbox::SandboxK8s::discover(settings.namespace.clone())
            .await
            .map_err(|error| anyhow::anyhow!("opensandbox_sandbox: kube discover: {error}"))?;
    let postgres = database_config(config)?;
    // 温池的单 owner 门控：拿不到锁、库连不上都不影响启动，只是这个进程不补池。
    let ownership: Arc<dyn shared_types::sandbox::WarmPoolOwnership> = Arc::new(
        rcoder_storage::warm_pool_ownership::PgWarmPoolOwnership::opensandbox(postgres.clone()),
    );
    let store = Arc::new(
        rcoder_storage::opensandbox_store::PgOpensandboxStore::connect(&postgres)
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "opensandbox_sandbox: {}",
                    hint_database(&settings.postgres_database, error)
                )
            })?,
    );
    let manager = Arc::new(
        OpensandboxManager::new(
            store,
            K8sOpensandboxRuntime::new(k8s).shared(),
            settings,
            ownership.clone(),
        )
        .map_err(|error| anyhow::anyhow!("opensandbox_sandbox: {error}"))?,
    );
    manager
        .seed_registry(settings)
        .await
        .map_err(|error| anyhow::anyhow!("opensandbox_sandbox: seed: {error}"))?;
    // 重启对账：创建途中遇到重启的实例、Pod 已经不在的实例，在开始接请求之前收敛。
    // Pod 还在的保温实例原样留着，补池器接着用。
    manager.recover().await;
    let reaper = Arc::clone(&manager);
    let shutdown_rx = shutdown_tx.subscribe();
    let reaper = tokio::spawn(reaper.run_reaper(shutdown_rx, settings.reaper_interval_seconds));
    // 补池器：温池没开时它只把上一份配置留下的保温实例收走就退出。它的句柄留给关机：
    // 关机时要等它把在建的保温实例收完尾（见 `OpensandboxTasks::drain`）。
    let replenisher = Arc::clone(&manager);
    let shutdown_rx = shutdown_tx.subscribe();
    let replenisher = tokio::spawn(replenisher.run_replenisher(shutdown_rx));

    let deps = sandbox_opensandbox::OpensandboxDeps::new(OpensandboxCore::new(manager));
    let app = sandbox_opensandbox::routes(deps.clone()).layer(
        axum::middleware::from_fn_with_state(deps, sandbox_opensandbox::data_plane_guard),
    );
    let listener =
        http_server::server::start_sandbox_facade_listener(app, port, shutdown_tx.clone()).await?;
    Ok(Some(OpensandboxTasks {
        listener,
        replenisher,
        reaper,
        ownership: Some(ownership),
    }))
}

/// 库不存在时把该执行的那条 SQL 带出来：库由部署负责创建，rcoder 只建表。
#[cfg(all(feature = "kubernetes", feature = "rcoder-pg"))]
fn hint_database(name: &str, error: shared_types::sandbox::SandboxStoreError) -> String {
    let text = error.to_string();
    if text.contains("does not exist") {
        format!(
            "{text}; the OpenSandbox database must exist before rcoder starts — create it with \
             CREATE DATABASE \"{name}\" (or add it to the deployment's database init), then restart"
        )
    } else {
        format!("open database {name:?}: {text}")
    }
}

/// 没有这两个 feature 就没有核心：配置却要求启用，直接拒绝启动。
#[cfg(not(all(feature = "kubernetes", feature = "rcoder-pg")))]
pub(crate) async fn start(
    config: &AppConfig,
    _shutdown_tx: &tokio::sync::broadcast::Sender<()>,
) -> anyhow::Result<Option<OpensandboxTasks>> {
    if let Some(port) = listener_port(config)? {
        anyhow::bail!(
            "opensandbox_sandbox.enabled=true (listen_port {port}) needs the kubernetes and rcoder-pg features; refusing to start"
        );
    }
    Ok(None)
}

#[cfg(test)]
mod tasks_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use shared_types::sandbox::WarmPoolOwnership;

    use super::{OpensandboxTasks, REAPER_DRAIN_CAP};

    /// 记下 `release()` 被调过几次。
    #[derive(Default)]
    struct RecordingOwnership(AtomicUsize);

    #[async_trait::async_trait]
    impl WarmPoolOwnership for RecordingOwnership {
        fn is_owner(&self) -> bool {
            true
        }

        async fn release(&self) -> Result<(), String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn tasks(
        replenisher: tokio::task::JoinHandle<()>,
        reaper: tokio::task::JoinHandle<()>,
        ownership: Option<Arc<RecordingOwnership>>,
    ) -> OpensandboxTasks {
        OpensandboxTasks {
            listener: tokio::spawn(async {}),
            replenisher,
            reaper,
            ownership: ownership.map(|ownership| ownership as Arc<dyn WarmPoolOwnership>),
        }
    }

    /// 关机要等补池器把在手的那一轮做完：没做完之前不返回，做完才返回。
    #[tokio::test]
    async fn drain_waits_for_the_replenisher_to_finish() {
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let tasks = tasks(
            tokio::spawn(async move {
                let _unused = released.await;
            }),
            tokio::spawn(async {}),
            None,
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let drain = tokio::spawn(tasks.drain(deadline));
        // 监听早就退了；补池器还被挡着，drain 不该自己返回
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!drain.is_finished(), "the replenisher has not finished yet");

        release.send(()).expect("the replenisher is listening");
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("drain returns once the replenisher is done")
            .expect("the drain task never panics")
            .expect("a finished replenisher drains cleanly");
    }

    /// 到了关机的截止时刻补池器还没完：不算关机失败（那一行由回收器或重启对账收敛）；
    /// 补池器自己出错退出也一样。
    #[tokio::test]
    async fn drain_gives_up_at_the_deadline_without_failing_the_shutdown() {
        let stuck = tasks(
            tokio::spawn(std::future::pending()),
            tokio::spawn(async {}),
            None,
        );
        // 先让监听那个任务跑完：这里只考"截止时刻到了、补池器还没完"的情形
        tokio::task::yield_now().await;
        let past = tokio::time::Instant::now();
        stuck
            .drain(past)
            .await
            .expect("a timed-out replenisher is not a shutdown failure");

        let crashed = tasks(
            tokio::spawn(async { panic!("the replenisher died") }),
            tokio::spawn(async {}),
            None,
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        crashed
            .drain(past)
            .await
            .expect("a crashed replenisher is not a shutdown failure either");
    }

    /// 温池的所有权要等监听、补池器、回收器都停手才放开：先放开的话，下一个进程可能在旧进程的
    /// 回收器还没停手时就按新配置接管，两边又各按各的配置收敛同一个池子。
    #[tokio::test]
    async fn drain_releases_warm_pool_ownership_only_after_every_task_stopped() {
        let ownership = Arc::new(RecordingOwnership::default());
        let (finish_replenisher, replenisher_done) = tokio::sync::oneshot::channel::<()>();
        let (finish_reaper, reaper_done) = tokio::sync::oneshot::channel::<()>();
        let tasks = tasks(
            tokio::spawn(async move {
                let _unused = replenisher_done.await;
            }),
            tokio::spawn(async move {
                let _unused = reaper_done.await;
            }),
            Some(ownership.clone()),
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let drain = tokio::spawn(tasks.drain(deadline));

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(ownership.0.load(Ordering::SeqCst), 0, "补池器还在收尾");

        finish_replenisher
            .send(())
            .expect("the replenisher is listening");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!drain.is_finished(), "the reaper has not stopped yet");
        assert_eq!(ownership.0.load(Ordering::SeqCst), 0, "回收器还没停手");

        finish_reaper.send(()).expect("the reaper is listening");
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("drain returns once the reaper has stopped")
            .expect("the drain task never panics")
            .expect("a finished set of tasks drains cleanly");
        assert_eq!(ownership.0.load(Ordering::SeqCst), 1);
    }

    /// 回收器卡在一次 K8s 调用上：只等 [`REAPER_DRAIN_CAP`]，不把后面的排空拖过关机的截止时刻；
    /// 所有权照样放开。
    #[tokio::test(start_paused = true)]
    async fn a_stuck_reaper_delays_the_handover_by_the_cap_only() {
        let ownership = Arc::new(RecordingOwnership::default());
        let tasks = tasks(
            tokio::spawn(async {}),
            tokio::spawn(std::future::pending()),
            Some(ownership.clone()),
        );
        let started = tokio::time::Instant::now();
        let deadline = started + Duration::from_secs(60);

        tasks
            .drain(deadline)
            .await
            .expect("a stuck reaper is not a shutdown failure");

        assert_eq!(started.elapsed(), REAPER_DRAIN_CAP);
        assert_eq!(ownership.0.load(Ordering::SeqCst), 1);
    }
}

#[cfg(test)]
mod listener_tests {
    use rcoder_engine::config::AppConfig;

    use super::listener_port;

    fn config() -> AppConfig {
        AppConfig {
            port: 8087,
            ..AppConfig::default()
        }
    }

    /// 装配形态由 OpenSandbox 自己的开关决定：E2B 开不开，不影响它的监听决定。
    /// 两个都关 = 与现在完全一致（没有监听）；只开 E2B、只开 OpenSandbox、都开，各自的端口互不相干。
    #[test]
    fn the_listener_follows_the_opensandbox_switch_alone() {
        for e2b in [false, true] {
            let mut config = config();
            config.e2b_sandbox.enabled = e2b;
            assert_eq!(listener_port(&config).unwrap(), None, "e2b={e2b}");

            config.opensandbox_sandbox.enabled = true;
            assert_eq!(listener_port(&config).unwrap(), Some(8089), "e2b={e2b}");
        }
    }

    #[test]
    fn a_listener_port_that_collides_with_the_main_port_is_refused() {
        let mut config = config();
        config.opensandbox_sandbox.enabled = true;
        config.opensandbox_sandbox.listen_port = 8087;
        let error = listener_port(&config).unwrap_err().to_string();
        assert!(
            error.contains("collides with the main service port"),
            "{error}"
        );

        config.opensandbox_sandbox.listen_port = 0;
        let error = listener_port(&config).unwrap_err().to_string();
        assert!(error.contains("must not be 0"), "{error}");
    }
}

#[cfg(all(test, feature = "kubernetes", feature = "rcoder-pg"))]
mod database_tests {
    use rcoder_engine::config::{AppConfig, StorageBackend};

    use super::{database_config, is_plain_database_name, replace_database};

    fn with_postgres(config: &mut AppConfig, url: &str) {
        config.storage.backend = StorageBackend::Postgres;
        config.storage.postgres.url = Some(url.to_string());
    }

    #[test]
    fn the_database_config_reuses_the_main_connection_with_another_name() {
        let mut config = AppConfig::default();
        with_postgres(
            &mut config,
            "postgres://rcoder:secret@10.43.0.7:5432/nuwax?sslmode=disable&application_name=rcoder",
        );
        let postgres = database_config(&config).unwrap();
        assert_eq!(
            postgres.url.as_deref(),
            Some(
                "postgres://rcoder:secret@10.43.0.7:5432/rcoder_opensandbox?sslmode=disable&application_name=rcoder"
            )
        );
        assert_eq!(
            postgres.max_connections(),
            config.storage.postgres.max_connections(),
            "连接池参数原样沿用"
        );
    }

    #[test]
    fn the_database_config_needs_postgres_and_a_plain_name() {
        let mut config = AppConfig::default();
        let error = database_config(&config).unwrap_err().to_string();
        assert!(error.contains("storage.backend = postgres"), "{error}");

        with_postgres(&mut config, "postgres://rcoder:secret@10.43.0.7:5432/nuwax");
        for bad in ["Nuwax", "1abc", "with-dash", "a b", "", "rcoder;drop"] {
            config.opensandbox_sandbox.postgres_database = bad.to_string();
            assert!(database_config(&config).is_err(), "{bad:?}");
        }
        config.opensandbox_sandbox.postgres_database = "a".repeat(64);
        assert!(
            database_config(&config).is_err(),
            "PostgreSQL 标识符上限 63"
        );
        assert!(is_plain_database_name(&"a".repeat(63)));
        config.opensandbox_sandbox.postgres_database = "_osb_2".to_string();
        assert!(database_config(&config).is_ok());

        config.opensandbox_sandbox.postgres_database = "rcoder_opensandbox".to_string();
        config.storage.postgres.url = None;
        let error = database_config(&config).unwrap_err().to_string();
        assert!(
            error.contains("storage.postgres.url or storage.postgres.host"),
            "{error}"
        );
    }

    /// chart 管理的部署是这种形态：连接参数是离散字段（RCODER_PG_* 环境变量），没有整串 DSN。
    #[test]
    fn the_database_config_keeps_discrete_fields_and_only_swaps_the_name() {
        let mut config = AppConfig::default();
        config.storage.backend = StorageBackend::Postgres;
        let pg = &mut config.storage.postgres;
        pg.host = Some("10.43.0.7".to_string());
        pg.port = Some(5432);
        pg.username = Some("rcoder".to_string());
        pg.password = Some("secret".to_string());
        pg.database = Some("rcoder".to_string());

        let postgres = database_config(&config).unwrap();
        assert_eq!(postgres.database.as_deref(), Some("rcoder_opensandbox"));
        assert_eq!(postgres.host.as_deref(), Some("10.43.0.7"));
        assert_eq!(postgres.port, Some(5432));
        assert_eq!(postgres.username.as_deref(), Some("rcoder"));
        assert_eq!(postgres.password.as_deref(), Some("secret"));
        assert!(
            postgres.url.is_none(),
            "不把离散字段拼成 DSN：拼装留给连接层"
        );

        // 什么都不给的配置：不替它猜一个库
        config.storage.postgres.host = None;
        assert!(database_config(&config).is_err());
    }

    #[test]
    fn replace_database_keeps_everything_but_the_path() {
        for (url, expected) in [
            ("postgres://u:p@h:5432/main", "postgres://u:p@h:5432/osb"),
            (
                "postgresql://h/main?sslmode=require",
                "postgresql://h/osb?sslmode=require",
            ),
            ("postgres://h", "postgres://h/osb"),
            ("postgres://u@h/?x=1", "postgres://u@h/osb?x=1"),
            ("postgres://h/a/b?x=1", "postgres://h/osb?x=1"),
        ] {
            assert_eq!(replace_database(url, "osb").unwrap(), expected, "{url}");
        }
        for broken in ["", "main", "://h/x", "postgres://", "postgres:///x"] {
            assert!(replace_database(broken, "osb").is_err(), "{broken:?}");
        }
    }
}
