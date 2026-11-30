//! rcoder 库
//!
//! Phase 0 后 rcoder = HTTP 面（handler/router/middleware/server，Phase 1 迁
//! http-server）+ 组合根（main.rs 经 `rcoder::` 引用）。引擎模块已整体迁
//! `rcoder-engine` crate，此处 re-export 保持 `crate::X` 路径兼容——HTTP 层
//! 与 bin 的既有引用零改动，行为零变化。
/// dial9 事件级 Tokio tracing 装配（`dial9` feature 专用；bin 的 main 手动
/// 构建 runtime 时经 `rcoder::dial9_obs` 调用，须 pub）
#[cfg(feature = "dial9")]
pub use rcoder_engine::dial9_obs;
pub use rcoder_engine::{
    app_state, background_tasks, batch_migrate, bootstrap, cleanup_task, config, config_watcher,
    docker_init, file_server_admin, file_server_embed, grpc, http_client, preview_assembly,
    proxy_init, service, shutdown, skill_sync_reconciler, storage, userapp_builder,
    userapp_forward, userapp_recycle, utils, vnc, workspace_migrate,
};

// HTTP 面（Phase 1 迁 http-server crate 后 re-export）
pub use http_server::{handler, middleware, router, router_docs, server};

mod opensandbox;

// 重新导出主要的类型和函数
pub use storage::{ProjectAdapter, ProjectStore, ProjectStoreBackend};
pub use utils::*;

// 重新导出 shared_types 中的类型
pub use shared_types::{
    AgentSessionUpdate, AgentStatus, AgentStatusResponse, AppError, Attachment, AttachmentError,
    AttachmentSource, AudioAttachment, CancelNotificationResponse, ChatPrompt, ChatPromptResponse,
    ChatResponse, DocumentAttachment, HttpResult, ImageAttachment, ImageDimensions,
    ModelProviderConfig, ModelProviderSafeInfo, ProjectAndAgentInfo, SessionMessageType,
    SessionNotify, SessionPromptEnd, SessionPromptStart, TextAttachment, UnifiedSessionMessage,
};

/// 服务组合入口：CLI 探测后的完整启动序（bootstrap → 引擎装配 → 路由挂载 →
/// serve → 优雅关停）。bin 的两个变体（dial9 手动 runtime / `#[tokio::main]`）
/// 都经此入口；desktop（Phase 6）复用 `rcoder_engine::assemble` 同一装配序。
///
/// 引擎装配序（docker_init/存储/Pingora/AppState/后台任务，含三处 ArcSwap 槽
/// 回填的晚绑定协议）收敛在 `rcoder_engine::assemble`——为何必须晚绑定见该
/// 模块文档（构造环 + 数据平面先行 + 失败隔离）。
pub async fn run() -> anyhow::Result<()> {
    use std::sync::Arc;

    // Feature 开关: 启动读一次 env + eprintln 打印状态 (console, tracing 未就绪也可见)
    shared_types::FeatureFlags::init();

    // Hotpath tokio runtime 指标采样线程（feature 关闭时 no-op）
    hotpath::tokio_runtime!();

    // 版本标识 (先 eprintln 保证 console 一定输出; bootstrap 后再 info! 写文件日志)
    let version_line = format!(
        "🚀 rcoder v{} — BUILD: {} @ {} (branch: {})",
        env!("CARGO_PKG_VERSION"),
        env!("RCODER_BUILD_GIT_HASH"),
        env!("RCODER_BUILD_TIME"),
        env!("RCODER_BUILD_GIT_BRANCH")
    );
    eprintln!("{version_line}");

    let bootstrap_result = bootstrap::bootstrap().await?;

    // bootstrap 完成 (tracing 已初始化) → 再写一次到文件日志
    tracing::info!("{version_line}");
    tracing::info!(target: "feature_flags", "{:?}", shared_types::FeatureFlags::get());

    let engine = rcoder_engine::assemble::assemble(bootstrap_result).await?;
    let rcoder_engine::assemble::AssembledEngine {
        state,
        merged_fs,
        proxy_result,
        bg_handles,
        startup_tasks,
        shutdown_tx,
        mut shutdown_rx,
        config,
        telemetry,
        runtime_for_shutdown,
        projects_for_shutdown,
        userapp_store_control,
        activity_for_shutdown,
        userapp_op_flight,
        userapp_recovery,
        _config_watcher,
        _controller_scope_locks,
    } = engine;

    let sse_registry = Arc::clone(&state.session_stream_registry);
    let (sandbox_deps, sandbox_tasks) = build_sandbox_deps(&config, &shutdown_tx).await;
    // OpenSandbox 的专用监听先起：端口被占这类问题在主服务开始接请求之前就暴露。
    let opensandbox_tasks = opensandbox::start(&config, &shutdown_tx).await?;
    let app = router::create_router(state, Some(Arc::clone(&telemetry)), merged_fs, sandbox_deps);
    let server_handle = server::start_http_server(
        app,
        config.port,
        shutdown_tx.clone(),
        Arc::clone(&sse_registry),
    )
    .await?;

    let _ = shutdown_rx.recv().await;
    let deadline = tokio::time::Instant::now() + shutdown::SHUTDOWN_BUDGET;
    sse_registry.close();
    startup_tasks.stop();
    userapp_op_flight.close();
    // Tasks created after the first signal still need the shutdown notification.
    let _ = shutdown_tx.send(());
    if let Some(tx) = proxy_result.pingora_shutdown_tx {
        // A closed receiver is verified by the thread join below.
        let _ = tx.send(deadline);
    }
    // Both producers receive shutdown before either is awaited. Detached business
    // tasks keep their admission guards through durable terminal publication.
    tokio::time::timeout_at(deadline, server_handle)
        .await
        .map_err(|_| anyhow::anyhow!("HTTP drain timed out; storage remains owned"))??;
    if let Some(tasks) = opensandbox_tasks {
        tasks.drain(deadline).await?;
    }
    sandbox_tasks.drain_background_task(deadline).await;
    sse_registry.drain(deadline).await?;
    if let Some(handle) = proxy_result.proxy_handle {
        tokio::time::timeout_at(deadline, handle)
            .await
            .map_err(|_| anyhow::anyhow!("proxy drain timed out; storage remains owned"))???;
    }
    tokio::time::timeout_at(deadline, file_server_proxy::stop())
        .await
        .map_err(|_| anyhow::anyhow!("file-server proxy drain timed out; storage remains owned"))?
        .map_err(anyhow::Error::msg)?;
    bg_handles.drain(deadline).await?;
    startup_tasks.drain(deadline).await?;
    shutdown::graceful_shutdown(
        deadline,
        config.clone(),
        runtime_for_shutdown,
        Some(projects_for_shutdown),
        activity_for_shutdown,
        shutdown::UserAppShutdown {
            store: userapp_store_control,
            operations: Some(userapp_op_flight),
            recovery: userapp_recovery,
        },
    )
    .await?;

    Ok(())
}

/// E2B 兼容沙箱装配：PG store + 独立 kube client + manager + 种子 + 回收与补池任务。
/// 失败 fail-fast（token key 非法/PG 不可达/kube 配置缺失都不允许静默降级）。
///
/// 返回 deps 与两个后台任务的句柄：关机时要等它们收尾（见 [`E2bBackgroundTasks`]）。
#[cfg(all(feature = "kubernetes", feature = "rcoder-pg"))]
async fn build_sandbox_deps(
    config: &config::AppConfig,
    shutdown_tx: &tokio::sync::broadcast::Sender<()>,
) -> (sandbox_e2b::SandboxDeps, E2bBackgroundTasks) {
    use std::sync::Arc as StdArc;
    if !config.e2b_sandbox.enabled {
        return (
            sandbox_e2b::SandboxDeps::default(),
            E2bBackgroundTasks::none(),
        );
    }
    let assembled = async {
        let k8s = docker_manager::runtime::k8s_sandbox::SandboxK8s::discover(
            config.e2b_sandbox.namespace.clone(),
        )
        .await
        .map_err(|error| format!("kube discover: {error}"))?;
        let store = StdArc::new(
            rcoder_storage::sandbox_store::PgSandboxStore::connect(&config.storage.postgres)
                .await
                .map_err(|error| format!("sandbox pg: {error}"))?,
        );
        let ownership = StdArc::new(
            rcoder_storage::warm_pool_ownership::PgWarmPoolOwnership::e2b(
                config.storage.postgres.clone(),
            ),
        );
        let manager = StdArc::new(
            service::sandbox_manager::SandboxManager::new(
                store,
                k8s,
                &config.e2b_sandbox,
                ownership.clone(),
            )
            .map_err(|error| format!("sandbox manager: {error}"))?,
        );
        manager
            .seed_registry(&config.e2b_sandbox)
            .await
            .map_err(|error| format!("sandbox seed: {error}"))?;
        // M3: 重启恢复——扫描非终态记录与实际 Pod 对账收敛
        manager.recover_orphans().await;
        Ok::<_, String>((manager, ownership))
    };
    match assembled.await {
        Ok((manager, ownership)) => {
            let reaper = std::sync::Arc::clone(&manager);
            let shutdown_rx = shutdown_tx.subscribe();
            let reaper_handle = tokio::spawn(
                reaper.run_reaper(shutdown_rx, config.e2b_sandbox.reaper_interval_seconds),
            );
            // M4 温池补池器（run_pool_replenisher 内部检查 warm_pool_enabled，
            // 关闭时立即返回——保持装配路径与开关解耦）。两个任务的句柄都留给关机：
            // 补池器收到停止信号时会把在建的保温实例收尾，这要一次删 Pod，不等它进程就可能已经退出。
            let replenisher = std::sync::Arc::clone(&manager);
            let shutdown_rx = shutdown_tx.subscribe();
            let replenisher_handle =
                tokio::spawn(replenisher.run_pool_replenisher(
                    shutdown_rx,
                    config.e2b_sandbox.warm_pool_interval_seconds,
                ));
            let core = sandbox_e2b::SandboxCore::new(manager);
            (
                sandbox_e2b::SandboxDeps::new(
                    core,
                    config.e2b_sandbox.allowed_ports.clone(),
                    config.e2b_sandbox.public_domain.clone(),
                ),
                E2bBackgroundTasks::new(reaper_handle, replenisher_handle, Some(ownership)),
            )
        }
        Err(error) => {
            tracing::error!("e2b_sandbox 装配失败（fail-fast 禁止静默降级）: {error}");
            std::process::exit(1);
        }
    }
}

#[cfg(all(feature = "kubernetes", not(feature = "rcoder-pg")))]
async fn build_sandbox_deps(
    config: &config::AppConfig,
    _shutdown_tx: &tokio::sync::broadcast::Sender<()>,
) -> (sandbox_e2b::SandboxDeps, E2bBackgroundTasks) {
    if config.e2b_sandbox.enabled {
        tracing::error!("e2b_sandbox.enabled=true 需要 rcoder-pg feature，拒绝启动");
        std::process::exit(1);
    }
    (
        sandbox_e2b::SandboxDeps::default(),
        E2bBackgroundTasks::none(),
    )
}

#[cfg(not(feature = "kubernetes"))]
async fn build_sandbox_deps(
    _config: &config::AppConfig,
    _shutdown_tx: &tokio::sync::broadcast::Sender<()>,
) -> (sandbox_e2b::SandboxDeps, E2bBackgroundTasks) {
    (
        sandbox_e2b::SandboxDeps::default(),
        E2bBackgroundTasks::none(),
    )
}

/// E2B 门面的两个长活任务：回收器与温池补池器。
pub struct E2bBackgroundTasks {
    reaper: Option<tokio::task::JoinHandle<()>>,
    replenisher: Option<tokio::task::JoinHandle<()>>,
    #[cfg(all(feature = "kubernetes", feature = "rcoder-pg"))]
    warm_pool_ownership:
        Option<std::sync::Arc<rcoder_storage::warm_pool_ownership::PgWarmPoolOwnership>>,
}

impl E2bBackgroundTasks {
    fn none() -> Self {
        Self {
            reaper: None,
            replenisher: None,
            #[cfg(all(feature = "kubernetes", feature = "rcoder-pg"))]
            warm_pool_ownership: None,
        }
    }

    #[cfg(all(feature = "kubernetes", feature = "rcoder-pg"))]
    fn new(
        reaper: tokio::task::JoinHandle<()>,
        replenisher: tokio::task::JoinHandle<()>,
        warm_pool_ownership: Option<
            std::sync::Arc<rcoder_storage::warm_pool_ownership::PgWarmPoolOwnership>,
        >,
    ) -> Self {
        Self {
            reaper: Some(reaper),
            replenisher: Some(replenisher),
            warm_pool_ownership,
        }
    }

    /// 关机：等两个任务收尾，共用同一个截止时刻。
    ///
    /// 等补池器是必要的：它收到停止信号时会把在建的保温实例当场收尾（删那一行的 Pod、行落 Failed），
    /// 不等的话，运行时一关它就没了，那一行要占到创建预算才被回收器收走，这期间它算在温池水位之外、
    /// Pod 一直在跑。到截止时刻还没做完不算关机失败——那一行由回收器或下一个进程的重启对账收敛。
    pub async fn drain_background_task(self, deadline: tokio::time::Instant) {
        for (name, handle) in [
            ("e2b reaper", self.reaper),
            ("e2b warm pool replenisher", self.replenisher),
        ] {
            let Some(handle) = handle else {
                continue;
            };
            if tokio::time::timeout_at(deadline, handle).await.is_err() {
                tracing::warn!(
                    "e2b_sandbox: {name} did not finish before the shutdown deadline; \
                     an instance it was closing is left to the reaper or the restart recovery"
                );
            }
        }
        #[cfg(all(feature = "kubernetes", feature = "rcoder-pg"))]
        if let Some(ownership) = self.warm_pool_ownership {
            match tokio::time::timeout_at(deadline, ownership.shutdown()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(
                    %error,
                    "e2b_sandbox: warm-pool ownership shutdown failed"
                ),
                Err(_) => tracing::warn!(
                    "e2b_sandbox: warm-pool ownership did not close before the shutdown deadline"
                ),
            }
        }
    }
}
