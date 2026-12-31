use super::wake::{WakeGuard, WakeHandle, WakePurpose};
use super::*;
use Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use tokio::sync::watch;
use tokio::time::sleep;

use container_runtime_api::{
    ContainerRuntimeError, ContainerRuntimeResult, DeploymentStatus, UserAppDeploymentRuntime,
    WorkspaceRuntime,
};
use shared_types::AppWakeControl;

/// 构造一个 DeploymentStatus(仅填测试关心字段)
fn mk_status(app_id: &str, phase: &str) -> DeploymentStatus {
    DeploymentStatus {
        app_id: app_id.to_string(),
        replicas: 1,
        ready_replicas: if phase == "Running" { 1 } else { 0 },
        phase: phase.to_string(),
        ..Default::default()
    }
}

/// mock runtime:计数 scale 调用,可配置 status 相位与 scale 行为(panic/err)
struct MockRuntime {
    replace_after_start: AtomicBool,
    lease_held: Arc<AtomicBool>,
    fail_scale: AtomicBool,
    pause_scale: AtomicBool,
    scale_entered: Notify,
    scale_calls: Arc<AtomicU32>,
    // 返回的相位;首次 scale 后切到 running_after_scale
    running_after_scale: bool,
    // >0 时第 N 次(1-based)scale panic;0=永不 panic
    panic_on_nth: AtomicU32,
    // 互斥保护相位切换
    phase: StdMutex<String>,
    // get_deployment_status 调用计数(remote_wake_pending TTL 缓存断言用)
    status_calls: AtomicU32,
    // 返回的 wake_on_traffic 注解值(manual_stop 档断言用)
    wake_on_traffic: StdMutex<Option<bool>>,
    // 流量唤醒收到的请求级资源规格
    resource_limits: StdMutex<Vec<Option<shared_types::ServiceResourceLimits>>>,
    // true 时 get_deployment_status 返回 Err(瞬断注入,验证 Err 不缓存)
    fail_status: AtomicBool,
}

impl MockRuntime {
    fn new(running_after_scale: bool) -> Self {
        Self {
            replace_after_start: AtomicBool::new(false),
            lease_held: Arc::new(AtomicBool::new(false)),
            fail_scale: AtomicBool::new(false),
            pause_scale: AtomicBool::new(false),
            scale_entered: Notify::new(),
            scale_calls: Arc::new(AtomicU32::new(0)),
            running_after_scale,
            panic_on_nth: AtomicU32::new(0),
            phase: StdMutex::new("Starting".to_string()),
            status_calls: AtomicU32::new(0),
            wake_on_traffic: StdMutex::new(None),
            resource_limits: StdMutex::new(Vec::new()),
            fail_status: AtomicBool::new(false),
        }
    }
}

struct TestWakeLease(Arc<AtomicBool>, String);
#[async_trait::async_trait]
impl shared_types::AppOperationLease for TestWakeLease {
    fn receipt(&self) -> Option<shared_types::UserAppOperationLeaseReceipt> {
        Some(shared_types::UserAppOperationLeaseReceipt::Kubernetes {
            service_type: shared_types::ServiceType::Userapp,
            namespace: "test".into(),
            name: format!("rcoder-operation-prod-{}", self.1),
            uid: format!("lease-{}", self.1),
            resource_version: "1".into(),
            token: "test-wake-operation".into(),
        })
    }
    async fn release(self: Box<Self>) -> Result<(), String> {
        self.0.store(false, Ordering::SeqCst);
        Ok(())
    }
}
#[async_trait::async_trait]
impl WorkspaceRuntime for MockRuntime {}
#[async_trait::async_trait]
impl UserAppDeploymentRuntime for MockRuntime {
    async fn acquire_app_operation(
        &self,
        app_id: &str,
    ) -> ContainerRuntimeResult<Option<Box<dyn shared_types::AppOperationLease>>> {
        if self.lease_held.swap(true, Ordering::SeqCst) {
            return Err(ContainerRuntimeError::Conflict(
                "operation still owned".into(),
            ));
        }
        Ok(Some(Box::new(TestWakeLease(
            self.lease_held.clone(),
            app_id.to_owned(),
        ))))
    }

    async fn capture_app_mutation_target(
        &self,
        context: &shared_types::UserAppExecutionContext,
        _expected_version: Option<&str>,
    ) -> ContainerRuntimeResult<shared_types::UserAppMutationTarget> {
        context
            .validate_identity(&context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        Ok(shared_types::UserAppMutationTarget {
            context: context.clone(),
            resource: shared_types::AppResourceIdentity {
                kind: shared_types::AppResourceKind::Deployment,
                name: format!("rcoder-app-{}", context.app_id),
                uid: if self.replace_after_start.load(Ordering::SeqCst)
                    && self.scale_calls.load(Ordering::SeqCst) > 0
                {
                    format!("replacement-{}", context.app_id)
                } else {
                    format!("uid-{}", context.app_id)
                },
                resource_version: Some("1".into()),
            },
        })
    }

    async fn prepare_app_start_resources(
        &self,
        _target: &shared_types::UserAppMutationTarget,
        _resource_limits: Option<&shared_types::ServiceResourceLimits>,
        _writes: Option<&mut dyn container_runtime_api::UserAppWakeWrites>,
    ) -> ContainerRuntimeResult<()> {
        Ok(())
    }

    async fn start_app_target_with_image_and_resources(
        &self,
        target: &shared_types::UserAppMutationTarget,
        _image: Option<&str>,
        resource_limits: Option<&shared_types::ServiceResourceLimits>,
    ) -> ContainerRuntimeResult<()> {
        self.resource_limits
            .lock()
            .expect("resource limits")
            .push(resource_limits.cloned());
        self.start_app_target(target).await
    }

    async fn start_app_target_with_image_observed(
        &self,
        target: &shared_types::UserAppMutationTarget,
        _image: Option<&str>,
        resource_limits: Option<&shared_types::ServiceResourceLimits>,
        writes: Option<&mut dyn container_runtime_api::UserAppWakeWrites>,
    ) -> ContainerRuntimeResult<shared_types::UserAppMutationTarget> {
        if let Some(writes) = writes {
            writes.before_write(&target.resource).await?;
        }
        self.resource_limits
            .lock()
            .expect("resource limits")
            .push(resource_limits.cloned());
        self.start_app_target(target).await?;
        Ok(target.clone())
    }

    async fn start_app_target(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<()> {
        assert_eq!(
            target.resource.uid,
            format!("uid-{}", target.context.app_id)
        );
        self.scale_deployment(&target.context.app_id, 1).await
    }

    async fn scale_deployment(&self, _app_id: &str, _replicas: i32) -> ContainerRuntimeResult<()> {
        let n = self.scale_calls.fetch_add(1, Ordering::SeqCst) + 1;
        self.scale_entered.notify_one();
        if self.pause_scale.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if self.fail_scale.load(Ordering::SeqCst) {
            return Err(ContainerRuntimeError::ConnectionError(
                "uncertain scale result".into(),
            ));
        }
        let panic_nth = self.panic_on_nth.load(Ordering::SeqCst);
        if panic_nth > 0 && n == panic_nth {
            panic!("mock scale panic #{}", n);
        }
        // 对齐真实运行时的注解回写（k8s_app_lifecycle start/stop_captured_target）：
        // start（scale-up）把 wake-on-traffic 写回 true（手动停档随之解除），
        // stop（scale 0）写 false——观察循环按注解识别"启动中途被 stop"。
        *self.wake_on_traffic.lock().unwrap() = Some(_replicas > 0);
        if self.running_after_scale {
            *self.phase.lock().unwrap() = "Running".to_string();
        }
        Ok(())
    }
    async fn get_deployment_status(
        &self,
        app_id: &str,
    ) -> ContainerRuntimeResult<Option<DeploymentStatus>> {
        self.status_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_status.load(Ordering::SeqCst) {
            return Err(ContainerRuntimeError::ConnectionError(format!(
                "injected transient failure for {app_id}"
            )));
        }
        let phase = self.phase.lock().unwrap().clone();
        let mut status = mk_status(app_id, &phase);
        // 对齐集群语义:replicas==0 即 Stopped(远端状态按 replicas 判定)
        if phase == "Stopped" {
            status.replicas = 0;
        }
        status.wake_on_traffic = *self.wake_on_traffic.lock().unwrap();
        Ok(Some(status))
    }
}

// Real SQLite admission with an infrastructure runtime adapter. Keep both the
// coordinator and its database directory alive until all wake tasks have joined.
async fn attach_coordinator(
    registry: &Arc<AppActivityRegistry>,
    runtime: Arc<MockRuntime>,
    app_id: &str,
) -> (Arc<crate::service::AppService>, tempfile::TempDir) {
    let directory = tempfile::tempdir().expect("wake database directory");
    let store = Arc::new(
        rcoder_storage::userapp_lifecycle::TursoUserAppStore::open_exclusive(
            &directory.path().join("wake.turso.db"),
        )
        .await
        .expect("wake database"),
    );
    use shared_types::UserAppLifecycleStore as _;
    store
        .ensure_identity(app_id)
        .await
        .expect("application identity");
    let service = Arc::new(crate::service::AppService {
        operation_flight: Arc::default(),
        file_credentials: OnceLock::new(),
        config: crate::config::AppManagerConfig {
            access_mode: crate::config::AppAccessMode::Kubernetes,
            ..Default::default()
        },
        runtime,
        activity: registry.clone(),
        pingora: None,
        pingora_ports: DashMap::new(),
        release_locks: DashMap::new(),
        metadata: crate::runtime::metadata::AppMetadataStore::new(store.clone()),
        dev_cleanup: std::sync::RwLock::new(None),
        dev_locator: std::sync::RwLock::new(None),
        builder_recovery: std::sync::RwLock::new(None),
        readiness_reader: std::sync::RwLock::new(None),
        dbx_prober: std::sync::RwLock::new(None),
        deploy_list_cache: tokio::sync::Mutex::new(None),
    });
    service
        .attach_activity_coordinator()
        .expect("attach coordinator");
    (service, directory)
}

#[tokio::test]
async fn touch_throttle_collapses_writes_within_window() {
    // 窗口取 500ms（循环名义 50ms 留 10 倍余量）：此前 100ms 窗口下负载漂移
    // 可使循环实际超窗（实测 ~110ms），第一段断言高频 flaky
    let reg = AppActivityRegistry::new_with(Duration::from_secs(1), Duration::from_millis(500));
    reg.record_local_access("appa");
    let t0 = reg.last_accessed_at("appa").expect("first touch recorded");

    // 窗口内多次 touch 不更新
    for _ in 0..10 {
        reg.record_local_access("appa");
        sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(reg.last_accessed_at("appa"), Some(t0), "throttled");

    // 超过窗口后更新
    sleep(Duration::from_millis(600)).await;
    reg.record_local_access("appa");
    assert!(
        reg.last_accessed_at("appa").unwrap() > t0,
        "updated after window"
    );
}

#[tokio::test]
async fn wake_concurrent_dedup_scales_once() {
    let rt = Arc::new(MockRuntime::new(true)); // scale 后转 Running
    let reg = AppActivityRegistry::new_with(Duration::from_secs(5), Duration::from_millis(100));
    reg.set_runtime(rt.clone());
    let reg = Arc::new(reg);
    let _fixture = attach_coordinator(&reg, rt.clone(), "appx").await;
    reg.mark_stopped("appx");

    // 5 并发唤醒:无论时序如何都只 scale 一次——
    // leader 拉起后 mark_running 清 stopped,后到者走 leader 路径时 is_stopped=false → AlreadyRunning(不再 scale);
    // 或 join 到同一 leader 的 follower 经 channel 拿到 Ready。两种路径 scale 都只发生一次。
    let mut handles = vec![];
    for _ in 0..5 {
        let r = reg.clone();
        handles.push(tokio::spawn(async move { r.ensure_running("appx").await }));
    }
    let outcomes: Vec<WakeOutcome> = futures_util::future::join_all(handles)
        .await
        .into_iter()
        .map(|r| r.unwrap())
        .collect();

    assert!(
        outcomes
            .iter()
            .all(|o| matches!(o, WakeOutcome::Ready | WakeOutcome::AlreadyRunning)),
        "outcomes: {:?}",
        outcomes
    );
    assert_eq!(
        rt.scale_calls.load(Ordering::SeqCst),
        1,
        "scale called exactly once"
    );
}

#[tokio::test]
async fn wake_timeout_when_never_ready() {
    let rt = Arc::new(MockRuntime::new(false)); // scale 后仍 Starting,永不 Running
    let reg = AppActivityRegistry::new_with(Duration::from_millis(300), Duration::from_millis(50));
    reg.set_runtime(rt.clone());
    let reg = Arc::new(reg);
    let _fixture = attach_coordinator(&reg, rt.clone(), "appt").await;
    reg.mark_stopped("appt");

    let outcome = reg.ensure_running("appt").await;
    assert!(matches!(outcome, WakeOutcome::Timeout(_)));
    // Timeout closes the attempt with evidence (confirmed start write +
    // observation deadline) instead of leaving an un-reconciled operation.
    // The stopped mark is retained, so a later traffic wake is a fresh,
    // legitimate retry — not a bypass of the stop semantics (single-flight
    // still serializes concurrent wakeups).
    assert!(reg.is_stopped("appt"));
    assert!(
        matches!(reg.ensure_running("appt").await, WakeOutcome::Timeout(_)),
        "a retry after an observed-timeout wakes again and times out again"
    );
    assert_eq!(
        rt.scale_calls.load(Ordering::SeqCst),
        2,
        "each wake attempt scales once"
    );
}

/// 删除围栏档（拍板 2026-09-23 统一唤醒后，wake_blocked 仅表示删除围栏）：
/// 流量唤醒被拒且零 runtime 写（无协调器挂接 → Failed）。
#[tokio::test]
async fn deletion_fenced_app_rejects_traffic_without_runtime_write() {
    let reg = AppActivityRegistry::new_with(Duration::from_millis(50), Duration::from_millis(1));
    let runtime = Arc::new(MockRuntime::new(true));
    let scale_calls = runtime.scale_calls.clone();
    reg.set_runtime(runtime);
    reg.mark_wake_blocked("appmanual");

    let outcome = reg.ensure_running("appmanual").await;

    assert!(matches!(outcome, WakeOutcome::Failed(_)), "got {outcome:?}");
    assert_eq!(scale_calls.load(Ordering::SeqCst), 0);
    assert!(reg.is_wake_blocked("appmanual"));
}

#[tokio::test]
async fn recycle_transition_waits_for_stop_then_wakes_once() {
    let runtime = Arc::new(MockRuntime::new(true));
    let registry = Arc::new(AppActivityRegistry::new_with(
        Duration::from_secs(2),
        Duration::from_millis(10),
    ));
    registry.set_runtime(runtime.clone());
    let _fixture = attach_coordinator(&registry, runtime.clone(), "appr").await;
    registry.seed_accessed("appr");
    let observed = registry
        .last_accessed_at("appr")
        .expect("seeded access timestamp");
    let transition = registry
        .try_begin_recycle("appr", observed)
        .expect("unchanged app may enter recycle transition");

    let wake = tokio::spawn({
        let registry = registry.clone();
        async move { registry.ensure_running("appr").await }
    });
    tokio::task::yield_now().await;
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);

    registry.mark_stopped("appr");
    drop(transition);
    let outcome = wake.await.expect("wake task");
    assert_eq!(outcome, WakeOutcome::Ready);
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn recycle_transition_rejects_stale_access_observation() {
    let registry = AppActivityRegistry::new_with(Duration::from_secs(2), Duration::from_millis(0));
    registry.seed_accessed("appr");
    let observed = registry
        .last_accessed_at("appr")
        .expect("seeded access timestamp");
    sleep(Duration::from_millis(1)).await;
    registry.record_local_access("appr");

    assert!(registry.try_begin_recycle("appr", observed).is_none());
    assert!(!registry.is_stopped("appr"));
}

#[tokio::test]
async fn wake_leader_panic_cleans_flight_but_retains_uncertain_operation() {
    // Panic after starting a remote mutation cannot authorize a second writer.
    let rt = Arc::new(MockRuntime::new(true));
    rt.panic_on_nth.store(1, Ordering::SeqCst); // panic_on_nth 同模块可访问
    let reg = Arc::new(AppActivityRegistry::new_with(
        Duration::from_secs(2),
        Duration::from_millis(50),
    ));
    reg.set_runtime(rt.clone());
    let _fixture = attach_coordinator(&reg, rt.clone(), "appp").await;
    reg.mark_stopped("appp");

    // 第一次唤醒(leader panic)
    let jh = tokio::spawn({
        let r = reg.clone();
        async move { r.ensure_running("appp").await }
    });
    drop(jh.await); // task panic → JoinError,吞掉

    // 守卫应已移除 waking 条目(未泄漏)
    assert!(
        !reg.is_waking("appp"),
        "waking entry must be cleaned after leader panic"
    );

    // The flight is gone, but the durable mutation and lease remain fenced.
    let outcome = reg.ensure_running("appp").await;
    assert!(
        matches!(outcome, WakeOutcome::Failed(_)),
        "second wake must not retry an uncertain mutation: {:?}",
        outcome
    );
    assert!(reg.is_stopped("appp"));
    assert_eq!(rt.scale_calls.load(Ordering::SeqCst), 1);
}

// ── remote_wake_pending 多副本兜底 ──

/// 内存无任何标记（模拟其他副本 stop 后本副本不知情）+ 集群 replicas=0：
/// ensure_running 经兜底回填后正常唤醒。
#[tokio::test]
async fn remote_wake_pending_backfills_and_wakes_when_cluster_says_stopped() {
    let rt = Arc::new(MockRuntime::new(true)); // scale 后转 Running
    *rt.phase.lock().unwrap() = "Stopped".to_string();
    let reg = AppActivityRegistry::new_with(Duration::from_secs(5), Duration::from_millis(100));
    reg.set_runtime(rt.clone());
    let reg = Arc::new(reg);
    let _fixture = attach_coordinator(&reg, rt.clone(), "appx").await;
    assert!(!reg.is_stopped("appx"), "前置：内存视图无记录");

    let outcome = reg.ensure_running("appx").await;
    assert!(matches!(outcome, WakeOutcome::Ready), "got {outcome:?}");
    assert_eq!(rt.scale_calls.load(Ordering::SeqCst), 1);
    assert!(!reg.is_stopped("appx"), "唤醒成功后内存标记清除");
}

/// Running app 的兜底查询负缓存：TTL 内重复判定零额外集群查询。
#[tokio::test]
async fn remote_wake_pending_negative_cache_avoids_extra_queries() {
    let rt = Arc::new(MockRuntime::new(true));
    *rt.phase.lock().unwrap() = "Running".into();
    let reg = AppActivityRegistry::new_with(Duration::from_secs(5), Duration::from_millis(100));
    reg.set_runtime(rt.clone());

    assert!(!reg.remote_wake_pending("apprun").await);
    assert!(!reg.remote_wake_pending("apprun").await);
    assert_eq!(
        rt.status_calls.load(Ordering::SeqCst),
        1,
        "TTL 内第二次零额外查询"
    );

    // The negative probe cache must not authorize control success without a
    // coordinator that can check durable lifecycle and resource identity.
    assert!(matches!(
        reg.ensure_running("apprun").await,
        WakeOutcome::Failed(_)
    ));
    assert_eq!(rt.status_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn starting_traffic_waits_for_running_and_repairs_cached_state() {
    let rt = Arc::new(MockRuntime::new(true));
    let reg = Arc::new(AppActivityRegistry::new(Duration::from_secs(5)));
    reg.set_runtime(rt.clone());
    let _fixture = attach_coordinator(&reg, rt.clone(), "startingapp").await;

    assert!(
        !reg.remote_wake_pending("startingapp").await,
        "starting is not an ordinary wake for tool/read traffic"
    );
    assert!(
        reg.remote_serving_pending_result("startingapp")
            .await
            .expect("serving pending probe"),
        "application traffic still waits on starting"
    );
    assert!(!reg.is_stopped("startingapp"), "starting is not stopped");
    let outcome = reg.ensure_running("startingapp").await;
    assert!(matches!(outcome, WakeOutcome::Ready), "{outcome:?}");
    assert_eq!(rt.scale_calls.load(Ordering::SeqCst), 1);
    let calls_after_wake = rt.status_calls.load(Ordering::SeqCst);
    assert!(!reg.remote_wake_pending("startingapp").await);
    assert_eq!(rt.status_calls.load(Ordering::SeqCst), calls_after_wake);
}

#[tokio::test]
async fn stale_starting_cache_is_cleared_by_already_running_observation() {
    let rt = Arc::new(MockRuntime::new(true));
    let reg = Arc::new(AppActivityRegistry::new(Duration::from_secs(5)));
    reg.set_runtime(rt.clone());
    let _fixture = attach_coordinator(&reg, rt.clone(), "becameready").await;

    assert!(!reg.remote_wake_pending("becameready").await);
    assert!(
        reg.remote_serving_pending_result("becameready")
            .await
            .expect("serving pending probe")
    );
    *rt.phase.lock().unwrap() = "Running".into();
    let outcome = reg.ensure_running("becameready").await;
    assert!(
        matches!(outcome, WakeOutcome::AlreadyRunning),
        "{outcome:?}"
    );
    assert_eq!(rt.scale_calls.load(Ordering::SeqCst), 0);
    let calls_after_wake = rt.status_calls.load(Ordering::SeqCst);
    assert!(!reg.remote_wake_pending("becameready").await);
    assert_eq!(rt.status_calls.load(Ordering::SeqCst), calls_after_wake);
}

#[tokio::test]
async fn fresh_state_separates_starting_from_stopped() {
    let rt = Arc::new(MockRuntime::new(false));
    let reg = AppActivityRegistry::new(Duration::from_secs(5));
    reg.set_runtime(rt.clone());
    assert_eq!(
        reg.remote_wake_state_fresh("fresh").await,
        shared_types::RemoteWakeState::Starting
    );
    assert!(!reg.remote_wake_pending("fresh").await);
    assert!(
        reg.remote_serving_pending_result("fresh")
            .await
            .expect("serving pending probe")
    );
    *rt.phase.lock().unwrap() = "Stopped".into();
    assert_eq!(
        reg.remote_wake_state_fresh("fresh").await,
        shared_types::RemoteWakeState::WakePending
    );
    assert!(reg.remote_wake_pending("fresh").await);
}

#[tokio::test]
async fn error_phase_is_not_wake_pending_or_cached_as_starting() {
    let rt = Arc::new(MockRuntime::new(false));
    *rt.phase.lock().unwrap() = "Error".into();
    let reg = AppActivityRegistry::new(Duration::from_secs(5));
    reg.set_runtime(rt.clone());

    assert!(!reg.remote_wake_pending("failedapp").await);
    assert!(!reg.remote_wake_pending("failedapp").await);
    assert_eq!(rt.status_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        reg.remote_wake_state_fresh("failedapp").await,
        shared_types::RemoteWakeState::Unavailable
    );
    assert_eq!(rt.status_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn fresh_error_observation_discards_stale_starting_cache() {
    let rt = Arc::new(MockRuntime::new(false));
    let reg = AppActivityRegistry::new(Duration::from_secs(5));
    reg.set_runtime(rt.clone());
    assert!(!reg.remote_wake_pending("failedlater").await);
    assert!(
        reg.remote_serving_pending_result("failedlater")
            .await
            .expect("serving pending probe")
    );
    *rt.phase.lock().unwrap() = "Error".into();
    assert_eq!(
        reg.remote_wake_state_fresh("failedlater").await,
        shared_types::RemoteWakeState::Unavailable
    );
    assert!(!reg.remote_wake_pending("failedlater").await);
    assert_eq!(rt.status_calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn connection_failure_bypasses_stale_running_cache() {
    let rt = Arc::new(MockRuntime::new(false));
    *rt.phase.lock().unwrap() = "Running".into();
    let reg = AppActivityRegistry::new(Duration::from_secs(5));
    reg.set_runtime(rt.clone());
    assert!(!reg.remote_wake_pending("crossreplica").await);
    *rt.phase.lock().unwrap() = "Stopped".into();
    assert_eq!(
        reg.remote_wake_state_fresh("crossreplica").await,
        shared_types::RemoteWakeState::WakePending
    );
    assert_eq!(rt.status_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn mark_running_before_readiness_invalidates_remote_cache() {
    let rt = Arc::new(MockRuntime::new(false));
    *rt.phase.lock().unwrap() = "Running".into();
    let reg = AppActivityRegistry::new(Duration::from_secs(5));
    reg.set_runtime(rt.clone());
    assert!(!reg.remote_wake_pending("justcreated").await);
    *rt.phase.lock().unwrap() = "Starting".into();
    reg.mark_running("justcreated");
    assert!(
        !reg.remote_wake_pending("justcreated").await,
        "starting is not ordinary wake-pending"
    );
    assert!(
        reg.remote_serving_pending_result("justcreated")
            .await
            .expect("serving pending probe")
    );
    assert_eq!(rt.status_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn traffic_wakes_a_remote_manual_stop() {
    let runtime = Arc::new(MockRuntime::new(true));
    *runtime.phase.lock().expect("phase") = "Running".into();
    let registry = Arc::new(AppActivityRegistry::new(Duration::from_secs(2)));
    registry.set_runtime(runtime.clone());
    let _fixture = attach_coordinator(&registry, runtime.clone(), "cachedstop").await;
    assert!(!registry.remote_wake_pending("cachedstop").await);
    assert_eq!(runtime.status_calls.load(Ordering::SeqCst), 1);

    // Another replica commits a manual stop while this replica retains its
    // negative probe cache and has no local stopped flag. 拍板 2026-09-23：
    // 手动 stop 与闲置回收统一——兜底探查到 stopped 后照常唤醒。
    *runtime.phase.lock().expect("phase") = "Stopped".into();
    *runtime.wake_on_traffic.lock().expect("policy") = Some(false);
    let outcome = registry.ensure_running("cachedstop").await;
    assert!(
        matches!(outcome, WakeOutcome::Ready | WakeOutcome::AlreadyRunning),
        "{outcome:?}"
    );
    assert!(runtime.status_calls.load(Ordering::SeqCst) > 1);
    assert!(runtime.scale_calls.load(Ordering::SeqCst) >= 1);
    assert!(registry.waking.is_empty());
}

/// 拍板 2026-09-23（手动 stop 与闲置回收统一）：被动流量与显式入口
/// （pod/ensure）共用 ensure_running 语义——有请求即唤醒；历史注解
/// wake-on-traffic=false 不再作为闸门（start 写回 true 后观察循环放行）。
#[tokio::test]
async fn traffic_wakes_intentionally_stopped_app() {
    let runtime = Arc::new(MockRuntime::new(true));
    *runtime.phase.lock().expect("phase") = "Stopped".into();
    *runtime.wake_on_traffic.lock().expect("policy") = Some(false);
    let registry = Arc::new(AppActivityRegistry::new(Duration::from_secs(2)));
    registry.set_runtime(runtime.clone());
    let _fixture = attach_coordinator(&registry, runtime.clone(), "manualstart").await;

    let outcome = registry.ensure_running("manualstart").await;
    assert!(
        matches!(outcome, WakeOutcome::Ready | WakeOutcome::AlreadyRunning),
        "流量必须能唤醒显式停止的应用: {outcome:?}"
    );
    assert!(
        runtime.scale_calls.load(Ordering::SeqCst) >= 1,
        "唤醒必须发生 scale up"
    );
    assert!(registry.waking.is_empty());
    assert!(!registry.is_wake_blocked("manualstart"));
}

#[tokio::test]
async fn existing_wake_carries_resource_limits_into_coordinator() {
    let runtime = Arc::new(MockRuntime::new(true));
    *runtime.phase.lock().expect("phase") = "Stopped".into();
    *runtime.wake_on_traffic.lock().expect("policy") = Some(false);
    let registry = Arc::new(AppActivityRegistry::new(Duration::from_secs(2)));
    registry.set_runtime(runtime.clone());
    let _fixture = attach_coordinator(&registry, runtime.clone(), "resourcewake").await;
    registry.mark_stopped("resourcewake");
    let limits = shared_types::ServiceResourceLimits {
        cpu: Some(4.0),
        memory: Some(8_589_934_592.0),
        storage_size: Some("150Gi".into()),
        ..Default::default()
    };
    let outcome = registry
        .ensure_running_with_resource_limits("resourcewake", Some(limits))
        .await;
    assert!(
        matches!(outcome, WakeOutcome::Ready | WakeOutcome::AlreadyRunning),
        "{outcome:?}"
    );
    let recorded = runtime.resource_limits.lock().expect("limits");
    assert_eq!(recorded.len(), 1);
    let captured = recorded[0].as_ref().expect("resource limits forwarded");
    assert_eq!(captured.cpu, Some(4.0));
    assert_eq!(captured.memory, Some(8_589_934_592.0));
    assert_eq!(captured.storage_size.as_deref(), Some("150Gi"));
}

#[tokio::test]
async fn cached_running_state_requires_a_durable_application_identity() {
    let runtime = Arc::new(MockRuntime::new(true));
    *runtime.phase.lock().expect("phase") = "Running".into();
    let registry = Arc::new(AppActivityRegistry::new(Duration::from_secs(2)));
    registry.set_runtime(runtime.clone());
    let _fixture = attach_coordinator(&registry, runtime.clone(), "registeredapp").await;
    assert!(!registry.remote_wake_pending("unregisteredapp").await);

    let outcome = registry.ensure_running("unregisteredapp").await;
    assert!(
        matches!(&outcome, WakeOutcome::Failed(message) if message.message.contains("Application identity not found")),
        "{outcome:?}"
    );
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
    assert!(registry.waking.is_empty());
}

/// 查询瞬断（Err）不缓存：下次调用重查，恢复后返回真实值。
#[tokio::test]
async fn remote_wake_pending_err_not_cached_retries_next_call() {
    let rt = Arc::new(MockRuntime::new(true));
    *rt.phase.lock().expect("phase") = "Stopped".into();
    rt.fail_status.store(true, Ordering::SeqCst);
    let reg = AppActivityRegistry::new_with(Duration::from_secs(5), Duration::from_millis(100));
    reg.set_runtime(rt.clone());

    assert!(!reg.remote_wake_pending("appe").await, "瞬断退化为 false");
    assert_eq!(rt.status_calls.load(Ordering::SeqCst), 1);

    rt.fail_status.store(false, Ordering::SeqCst);
    assert!(
        reg.remote_wake_pending("appe").await,
        "恢复后重查（Err 未缓存）"
    );
    assert_eq!(rt.status_calls.load(Ordering::SeqCst), 2);
}

/// 拍板 2026-09-23：手动 stop 与闲置回收统一——注解为 false 的远程停止
/// 同样回填 stopped 档（可被流量唤醒），不再有 wake_blocked 档位。
#[tokio::test]
async fn remote_manual_stop_backfills_wakeable_stopped_tier() {
    let rt = Arc::new(MockRuntime::new(true));
    *rt.phase.lock().unwrap() = "Stopped".to_string();
    *rt.wake_on_traffic.lock().unwrap() = Some(false);
    let reg = AppActivityRegistry::new_with(Duration::from_secs(5), Duration::from_millis(100));
    reg.set_runtime(rt);

    assert!(reg.remote_wake_pending("appm").await);
    assert!(
        reg.is_stopped("appm"),
        "manual_stop 统一回填 stopped（可唤醒）档"
    );
    assert!(!reg.is_wake_blocked("appm"));
}

/// 本副本状态写点即时刷新兜底缓存（防 TTL 窗口旧值）。
#[tokio::test]
async fn mark_writes_refresh_remote_cache_immediately() {
    let rt = Arc::new(MockRuntime::new(true));
    *rt.phase.lock().unwrap() = "Running".into();
    let reg = AppActivityRegistry::new_with(Duration::from_secs(5), Duration::from_millis(100));
    reg.set_runtime(rt.clone());
    assert!(!reg.remote_wake_pending("appc").await); // 查一次（Running）缓存 false
    assert_eq!(rt.status_calls.load(Ordering::SeqCst), 1);

    reg.mark_stopped("appc"); // 本副本 stop → 缓存即时刷新
    assert!(
        reg.remote_wake_pending("appc").await,
        "mark 后缓存立即为 stopped"
    );
    assert_eq!(rt.status_calls.load(Ordering::SeqCst), 1, "零额外集群查询");
}

/// 跨副本访问时间合并：PG 较新覆盖内存（并回写，保 epoch 复核），较旧保内存值。
#[test]
fn merge_accessed_takes_max_and_backfills_memory() {
    let reg = AppActivityRegistry::new_with(Duration::from_secs(5), Duration::from_millis(1));
    let old_t = Utc::now() - chrono::Duration::hours(10);
    let new_t = Utc::now() - chrono::Duration::minutes(1);
    reg.last_accessed.insert("appg".to_string(), old_t);

    // PG 较新 → 覆盖内存并返回新值
    assert_eq!(reg.merge_accessed("appg", new_t), new_t);
    assert_eq!(reg.last_accessed_at("appg"), Some(new_t), "新值已回写内存");

    // PG 较旧 → 保内存新值（返回值仍为较新者）
    let stale_t = old_t - chrono::Duration::hours(1);
    assert_eq!(reg.merge_accessed("appg", stale_t), new_t);
    assert_eq!(reg.last_accessed_at("appg"), Some(new_t), "旧值不覆盖");
}

#[test]
fn activity_collection_and_deletion_keep_captured_lifecycle() {
    let registry = AppActivityRegistry::new(Duration::from_secs(5));
    assert!(registry.bind_lifecycle("activityapp", "old", 1));
    registry.record_local_access("activityapp");
    let captured = registry.collect_dirty();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].lifecycle_id, "old");
    registry.forget_app("activityapp");
    assert!(registry.bind_lifecycle("activityapp", "new", 2));
    registry.record_local_access("activityapp");
    assert!(!registry.bind_lifecycle("activityapp", "old", 1));
    assert_eq!(
        registry.drain_deleted(),
        vec![("activityapp".into(), "old".into())]
    );
    let current = registry.collect_dirty();
    assert_eq!(current[0].lifecycle_id, "new");
    assert_eq!(
        captured[0].lifecycle_id, "old",
        "In-flight batch cannot be rebound by recreation"
    );
}

#[test]
fn loaded_activity_never_restores_wake_policy_or_regresses_epoch() {
    let registry = AppActivityRegistry::new(Duration::from_secs(5));
    assert!(registry.bind_lifecycle("activityapp", "new", 2));
    registry.record_local_access("activityapp");
    let before = registry.last_accessed_at("activityapp");
    registry.apply_loaded(vec![shared_types::ActivityRow {
        app_id: "activityapp".into(),
        lifecycle_id: "old".into(),
        lifecycle_epoch: 1,
        last_accessed: Some(Utc::now() + chrono::Duration::days(1)),
    }]);
    assert_eq!(registry.last_accessed_at("activityapp"), before);
    assert!(!registry.is_stopped("activityapp"));
    assert!(!registry.is_wake_blocked("activityapp"));
}

/// 验证 Fix3:leader 中途 panic(result 未写入)时,`WakeGuard` drop 必须广播 `Failed`,
/// 让已 subscribe 的 follower 立即收到(而非干等 dead-man 超时)。
#[tokio::test]
async fn guard_broadcasts_failed_on_drop_when_leader_did_not_finish() {
    let map: Arc<DashMap<String, Arc<WakeHandle>>> = Arc::new(DashMap::new());
    let (tx, _) = watch::channel(None::<WakeOutcome>);
    let handle = Arc::new(WakeHandle {
        tx,
        purpose: WakePurpose::Existing,
        resource_limits: None,
    });
    map.insert("appg".to_string(), handle.clone());

    // follower 先 subscribe(模拟并发请求 join 到 leader)
    let rx = handle.tx.subscribe();
    assert!(
        !rx.has_changed().unwrap_or(false),
        "leader 尚未完成,channel 仍为初始 None"
    );

    // leader 中途 panic:result 仍为 None,guard drop
    {
        let _guard = WakeGuard {
            map: map.clone(),
            key: "appg".to_string(),
            handle: handle.clone(),
            outcome: None,
        };
        // _guard 在此 drop(模拟 leader task 终止):result=None → 广播 Failed + 移除条目
    }

    // follower 应立即收到 Failed(不等待 wake_timeout)
    assert!(
        rx.has_changed().unwrap_or(false),
        "follower must be notified on guard drop"
    );
    match (*rx.borrow()).clone() {
        Some(WakeOutcome::Failed(_)) => {}
        other => panic!("expected Failed, got {:?}", other),
    }
    assert!(
        !map.contains_key("appg"),
        "entry must be removed on guard drop"
    );
}

#[test]
fn wake_completion_respects_all_manual_stops() {
    let registry = AppActivityRegistry::new(Duration::from_secs(2));
    // A stop arriving during wake cannot be cleared by completion.
    registry.mark_stopped("appstoprace");
    registry.mark_wake_blocked("appstoprace");
    assert!(!registry.try_mark_woken("appstoprace"));
    assert!(registry.is_wake_blocked("appstoprace"));
    assert!(registry.is_stopped("appstoprace"));

    // A preexisting manual stop is equally authoritative.
    let registry2 = AppActivityRegistry::new(Duration::from_secs(2));
    registry2.mark_wake_blocked("appstopold");
    assert!(!registry2.try_mark_woken("appstopold"));
    assert!(registry2.is_wake_blocked("appstopold"));
}

#[test]
fn completed_wake_is_retained_for_follower_that_has_not_subscribed_yet() {
    for outcome in [WakeOutcome::Ready, WakeOutcome::Failed("cancelled".into())] {
        let map = Arc::new(DashMap::new());
        let (tx, initial_rx) = watch::channel(None::<WakeOutcome>);
        drop(initial_rx);
        let handle = Arc::new(WakeHandle {
            tx,
            purpose: WakePurpose::Existing,
            resource_limits: None,
        });
        map.insert("latefollower".into(), handle.clone());
        // The follower selected its role but has not subscribed yet.
        let follower_handle = handle.clone();
        drop(WakeGuard {
            map,
            key: "latefollower".into(),
            handle,
            outcome: Some(outcome.clone()),
        });
        let receiver = follower_handle.tx.subscribe();
        assert_eq!(
            format!("{:?}", *receiver.borrow()),
            format!("{:?}", Some(outcome))
        );
    }
}

#[test]
fn deletion_outcome_is_retained_for_a_late_wake_subscriber() {
    let registry = AppActivityRegistry::new(Duration::from_secs(2));
    let (tx, receiver) = watch::channel(None);
    drop(receiver);
    let handle = Arc::new(WakeHandle {
        tx,
        purpose: WakePurpose::Existing,
        resource_limits: None,
    });
    registry
        .waking
        .insert("deletedlatesubscriber".into(), handle.clone());
    registry.forget_app("deletedlatesubscriber");
    let receiver = handle.tx.subscribe();
    assert!(
        matches!(&*receiver.borrow(), Some(WakeOutcome::Failed(message)) if message.message == "Application was deleted")
    );
    assert!(!registry.waking.contains_key("deletedlatesubscriber"));
}

#[test]
fn forget_app_clears_deleted_app_state() {
    let registry = AppActivityRegistry::new(Duration::from_secs(2));
    registry.seed_accessed("appdeleted");
    registry.mark_wake_blocked("appdeleted");

    registry.forget_app("appdeleted");

    assert!(!registry.is_stopped("appdeleted"));
    assert!(!registry.is_wake_blocked("appdeleted"));
    assert_eq!(registry.last_accessed_at("appdeleted"), None);
}

#[tokio::test]
async fn wake_failed_mutation_retains_lease_but_success_releases() {
    for fail in [false, true] {
        let rt = MockRuntime::new(true);
        rt.fail_scale.store(fail, Ordering::SeqCst);
        let rt = Arc::new(rt);
        let reg = AppActivityRegistry::new_with(Duration::from_secs(2), Duration::from_millis(1));
        reg.set_runtime(rt.clone());
        let reg = Arc::new(reg);
        let _fixture = attach_coordinator(&reg, rt.clone(), "leasewake").await;
        reg.mark_stopped("leasewake");
        let outcome = reg.ensure_running("leasewake").await;
        assert_eq!(matches!(outcome, WakeOutcome::Failed(_)), fail);
        assert_eq!(rt.lease_held.load(Ordering::SeqCst), fail);
        if fail {
            assert!(rt.acquire_app_operation("leasewake").await.is_err());
        }
    }
}

#[tokio::test]
async fn cancelled_wake_after_scale_started_retains_lease() {
    let rt = MockRuntime::new(true);
    rt.pause_scale.store(true, Ordering::SeqCst);
    let rt = Arc::new(rt);
    let reg = Arc::new(AppActivityRegistry::new_with(
        Duration::from_secs(2),
        Duration::from_millis(1),
    ));
    reg.set_runtime(rt.clone());
    let _fixture = attach_coordinator(&reg, rt.clone(), "cancelledwake").await;
    reg.mark_stopped("cancelledwake");
    let task = tokio::spawn(async move { reg.ensure_running("cancelledwake").await });
    tokio::time::timeout(Duration::from_secs(2), rt.scale_entered.notified())
        .await
        .expect("scale entered");
    task.abort();
    assert!(task.await.expect_err("cancelled").is_cancelled());
    assert!(rt.lease_held.load(Ordering::SeqCst));
    assert!(rt.acquire_app_operation("cancelledwake").await.is_err());
}

/// 拍板 2026-09-23：手动 stop 与闲置回收统一——兜底观察到远程手动停止
/// （注解 false）的流量也照常唤醒并就绪。
#[tokio::test]
async fn traffic_observing_remote_manual_stop_starts_the_application() {
    let runtime = Arc::new(MockRuntime::new(true));
    *runtime.phase.lock().expect("phase") = "Stopped".into();
    *runtime.wake_on_traffic.lock().expect("wake policy") = Some(false);
    let registry = Arc::new(AppActivityRegistry::new_with(
        Duration::from_secs(1),
        Duration::from_millis(1),
    ));
    registry.set_runtime(runtime.clone());
    let _fixture = attach_coordinator(&registry, runtime.clone(), "remotemanualstop").await;
    let outcome = registry.ensure_running("remotemanualstop").await;
    assert!(
        matches!(outcome, WakeOutcome::Ready | WakeOutcome::AlreadyRunning),
        "{outcome:?}"
    );
    assert!(runtime.scale_calls.load(Ordering::SeqCst) >= 1);
    assert!(!registry.is_wake_blocked("remotemanualstop"));
    assert!(
        registry.waking.is_empty(),
        "completed traffic wake must not retain a wake flight"
    );
}

#[tokio::test]
async fn wake_runtime_query_failure_is_not_already_running() {
    let runtime = Arc::new(MockRuntime::new(true));
    runtime.fail_status.store(true, Ordering::SeqCst);
    let registry = AppActivityRegistry::new(Duration::from_secs(1));
    registry.set_runtime(runtime.clone());
    assert!(matches!(
        registry.ensure_running("queryfailure").await,
        WakeOutcome::Failed(_)
    ));
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
    assert!(registry.remote_state.get("queryfailure").is_none());
}

#[tokio::test]
async fn wake_requires_an_attached_live_coordinator() {
    let runtime = Arc::new(MockRuntime::new(true));
    let registry = Arc::new(AppActivityRegistry::new(Duration::from_secs(1)));
    registry.set_runtime(runtime.clone());
    registry.mark_stopped("detached");
    assert!(matches!(
        registry.ensure_running("detached").await,
        WakeOutcome::Failed(_)
    ));
    let fixture = attach_coordinator(&registry, runtime.clone(), "detached").await;
    drop(fixture);
    assert!(matches!(
        registry.ensure_running("detached").await,
        WakeOutcome::Failed(_)
    ));
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn traffic_wake_does_not_confirm_a_replacement_running_resource() {
    let runtime = Arc::new(MockRuntime::new(true));
    runtime.replace_after_start.store(true, Ordering::SeqCst);
    let registry = Arc::new(AppActivityRegistry::new(Duration::from_secs(2)));
    registry.set_runtime(runtime.clone());
    let fixture = attach_coordinator(&registry, runtime.clone(), "replacedwake").await;
    registry.mark_stopped("replacedwake");
    let outcome = registry.ensure_running("replacedwake").await;
    assert!(
        matches!(outcome, WakeOutcome::Failed(ref message) if message.message.contains("replaced")),
        "{outcome:?}"
    );
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 1);
    // 确认启动写之后的观察失败按证据精确终结（codex wake 批次语义）：
    // 操作终态 Failed@traffic_wake_observation_failed，checkpoint 携带
    // start_write_acknowledged 与原捕获目标；确认写+终态成立后原租约
    // 随终态释放（N1"确认终态+释放原租约"同序），不再是未收束的
    // RecoveryRequired 保护。
    assert!(!runtime.lease_held.load(Ordering::SeqCst));
    let operations = fixture
        .0
        .metadata
        .store
        .unfinished_operations(None, 10)
        .await
        .expect("persisted operations");
    assert!(operations.is_empty(), "operation closed terminally");
    assert!(registry.is_stopped("replacedwake"));
}

#[tokio::test]
async fn traffic_wake_retains_confirmation_gate_while_start_is_in_flight() {
    let runtime = Arc::new(MockRuntime::new(true));
    runtime.pause_scale.store(true, Ordering::SeqCst);
    let registry = Arc::new(AppActivityRegistry::new(Duration::from_secs(2)));
    registry.set_runtime(runtime.clone());
    let _fixture = attach_coordinator(&registry, runtime.clone(), "pendingready").await;
    registry.mark_stopped("pendingready");
    let worker = tokio::spawn({
        let registry = registry.clone();
        async move { registry.ensure_running("pendingready").await }
    });
    tokio::time::timeout(Duration::from_secs(2), runtime.scale_entered.notified())
        .await
        .expect("start request entered");
    assert!(
        registry.is_stopped("pendingready"),
        "Starting replicas must not clear the confirmation gate"
    );
    assert!(registry.is_waking("pendingready"));
    assert!(runtime.lease_held.load(Ordering::SeqCst));
    let result = tokio::time::timeout(Duration::from_secs(4), worker)
        .await
        .expect("bounded observation")
        .expect("worker");
    assert!(matches!(result, WakeOutcome::Timeout(_)));
    assert!(registry.is_stopped("pendingready"));
    assert!(runtime.lease_held.load(Ordering::SeqCst));
    assert!(matches!(
        registry.ensure_running("pendingready").await,
        WakeOutcome::Failed(_)
    ));
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn late_identity_lookup_cannot_restore_deleted_activity() {
    let registry = Arc::new(AppActivityRegistry::new(Duration::from_secs(5)));
    let (service, _directory) =
        attach_coordinator(&registry, Arc::new(MockRuntime::new(true)), "lateactivity").await;
    let identity = service
        .metadata
        .store
        .get_application("lateactivity")
        .await
        .unwrap()
        .unwrap();
    let before = registry.access_identity_version("lateactivity");
    // The request read an Active root, then local deletion invalidated it before
    // its async lookup completed. Even the previously unregistered case is fenced.
    registry.forget_app("lateactivity");
    assert!(
        registry
            .record_verified_access("lateactivity", before, &identity)
            .is_none()
    );
    assert!(registry.last_accessed_at("lateactivity").is_none());
    assert!(registry.collect_dirty().is_empty());
}

#[test]
fn old_peer_activity_cannot_merge_into_new_lifecycle() {
    let registry = AppActivityRegistry::new(Duration::from_secs(5));
    registry.bind_lifecycle("peeractivity", "old", 1);
    registry.bind_lifecycle("peeractivity", "new", 2);
    registry.record_local_access("peeractivity");
    let before = registry.last_accessed_at("peeractivity");
    assert!(
        registry
            .merge_lifecycle_accessed(
                "peeractivity",
                "old",
                1,
                Utc::now() + chrono::Duration::hours(1)
            )
            .is_none()
    );
    assert_eq!(registry.last_accessed_at("peeractivity"), before);
}

#[derive(Default)]
struct ActivityFlushStub {
    fail_write: AtomicBool,
    fail_delete: AtomicBool,
    writes: StdMutex<Vec<shared_types::ActivityRow>>,
    deletes: StdMutex<Vec<(String, String)>>,
}
#[async_trait::async_trait]
impl shared_types::ActivityPersistence for ActivityFlushStub {
    async fn flush_batch(&self, rows: Vec<shared_types::ActivityRow>) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.fail_write.load(Ordering::SeqCst),
            "injected activity write failure"
        );
        self.writes.lock().unwrap().extend(rows);
        Ok(())
    }
    async fn delete(&self, app: &str, lifecycle: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.fail_delete.load(Ordering::SeqCst),
            "injected activity delete failure"
        );
        self.deletes
            .lock()
            .unwrap()
            .push((app.into(), lifecycle.into()));
        Ok(())
    }
    async fn load_all(&self) -> anyhow::Result<Vec<shared_types::ActivityRow>> {
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn failed_final_activity_flush_retains_rows_and_deletion_identity() {
    let registry = AppActivityRegistry::new(Duration::from_secs(5));
    let persistence = Arc::new(ActivityFlushStub::default());
    registry.set_persistence(persistence.clone());
    registry.bind_lifecycle("flushactivity", "old", 1);
    registry.record_local_access("flushactivity");
    persistence.fail_write.store(true, Ordering::SeqCst);
    assert!(registry.flush_pending().await.is_err());
    persistence.fail_write.store(false, Ordering::SeqCst);
    registry.flush_pending().await.unwrap();
    assert_eq!(persistence.writes.lock().unwrap().len(), 1);
    assert_eq!(persistence.writes.lock().unwrap()[0].lifecycle_id, "old");

    registry.forget_app("flushactivity");
    registry.bind_lifecycle("flushactivity", "new", 2);
    registry.record_local_access("flushactivity");
    persistence.fail_delete.store(true, Ordering::SeqCst);
    assert!(registry.flush_pending().await.is_err());
    persistence.fail_delete.store(false, Ordering::SeqCst);
    registry.flush_pending().await.unwrap();
    assert_eq!(
        *persistence.deletes.lock().unwrap(),
        vec![("flushactivity".into(), "old".into())]
    );
    assert_eq!(
        persistence
            .writes
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .lifecycle_id,
        "new"
    );
    registry.flush_pending().await.unwrap();
    assert_eq!(
        persistence.writes.lock().unwrap().len(),
        2,
        "Successful final flush drains the batch"
    );
}

#[test]
fn late_deletion_completion_cannot_clear_recreated_activity() {
    let registry = AppActivityRegistry::new(Duration::from_secs(5));
    registry.bind_lifecycle("recreatedactivity", "new", 2);
    registry.record_local_access("recreatedactivity");
    let before = registry.last_accessed_at("recreatedactivity");
    assert!(!registry.forget_lifecycle("recreatedactivity", "old"));
    assert_eq!(registry.last_accessed_at("recreatedactivity"), before);
    assert_eq!(
        registry.lifecycle_identity("recreatedactivity"),
        Some(("new".into(), 2))
    );
    assert!(registry.drain_deleted().is_empty());
}

#[tokio::test]
async fn typed_remote_probe_keeps_query_error_without_authorizing_wake() {
    let runtime = Arc::new(MockRuntime::new(true));
    runtime.fail_status.store(true, Ordering::SeqCst);
    let registry = AppActivityRegistry::new(Duration::from_secs(5));
    registry.set_runtime(runtime.clone());
    let failure = registry
        .remote_wake_pending_result("querycase")
        .await
        .expect_err("failed query");
    assert_eq!(failure.code.as_ref(), shared_types::ERR_RUNTIME_UNAVAILABLE);
    assert_eq!(failure.stage.as_ref(), "wake_runtime_probe");
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
    runtime.fail_status.store(false, Ordering::SeqCst);
    *runtime.phase.lock().unwrap() = "Running".into();
    assert!(
        !registry
            .remote_wake_pending_result("querycase")
            .await
            .expect("repaired query")
    );
    assert_eq!(
        runtime.status_calls.load(Ordering::SeqCst),
        2,
        "failed query must not become negative cache"
    );
}

async fn serving_follower_fixture(
    app_id: &str,
    budget: Duration,
) -> (
    Arc<AppActivityRegistry>,
    Arc<crate::service::AppService>,
    Arc<crate::test_support::MockRuntime>,
    tempfile::TempDir,
) {
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(crate::test_support::MockRuntime::default());
    let registry = Arc::new(AppActivityRegistry::new(budget));
    registry.set_runtime(runtime.clone());
    let mut service = crate::test_support::test_service(root.path(), runtime.clone()).await;
    service.activity = registry.clone();
    service
        .create_app(crate::models::CreateAppRequest {
            app_id: Some(app_id.into()),
            lifecycle_id: None,
            request_id: None,
            name: "retained follower application".into(),
            image: Some("registry.example/app-runtime:applied".into()),
            command: None,
            env: None,
            secrets: None,
            resources: None,
            ports: None,
            health_check: None,
            tenant_id: None,
            space_id: None,
            recycle_enabled: None,
            idle_timeout_seconds: None,
        })
        .await
        .unwrap();
    runtime.deployments.remove(app_id);
    // Existing callers can already have observed stopped before compute was
    // removed. They enter the flight but cannot reconstruct the missing runtime.
    registry.mark_stopped(app_id);
    let service = Arc::new(service);
    service.attach_activity_coordinator().unwrap();
    (registry, service, runtime, root)
}

fn observation_flight(
    registry: &AppActivityRegistry,
    app_id: &str,
    purpose: WakePurpose,
) -> WakeGuard {
    let (tx, receiver) = watch::channel(None);
    drop(receiver);
    let handle = Arc::new(WakeHandle {
        tx,
        purpose,
        resource_limits: None,
    });
    registry.waking.insert(app_id.into(), handle.clone());
    WakeGuard {
        map: registry.waking.clone(),
        key: app_id.into(),
        handle,
        outcome: None,
    }
}

async fn wait_for_flight_followers(handle: &WakeHandle, count: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while handle.tx.receiver_count() < count {
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("callers subscribed to the original flight");
}

fn missing_observation() -> WakeOutcome {
    WakeOutcome::Failed(shared_types::WakeFailure::new(
        shared_types::ERR_CONTAINER_NOT_FOUND,
        "wake_runtime_probe",
        "existing workload is physically absent",
    ))
}

#[tokio::test]
async fn serving_followers_rejoin_after_an_existing_leader_observes_missing_compute() {
    let app_id = "mixedfollowers";
    let (registry, _service, runtime, _root) =
        serving_follower_fixture(app_id, Duration::from_secs(5)).await;
    let mut original = observation_flight(&registry, app_id, WakePurpose::Existing);
    let mut callers = Vec::new();
    for _ in 0..4 {
        let registry = registry.clone();
        callers.push(tokio::spawn(async move {
            registry.ensure_serving(app_id).await
        }));
    }
    wait_for_flight_followers(&original.handle, 4).await;
    original.outcome = Some(missing_observation());
    drop(original);
    for caller in callers {
        let outcome = tokio::time::timeout(Duration::from_secs(5), caller)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(outcome, WakeOutcome::Ready | WakeOutcome::AlreadyRunning),
            "{outcome:?}"
        );
    }
    assert_eq!(
        runtime.create_calls.load(Ordering::SeqCst),
        2,
        "one original create and one serving reconstruction"
    );
    assert_eq!(runtime.create_params_history.get(app_id).unwrap().len(), 2);
    assert_eq!(runtime.deployments.len(), 1);
    assert!(registry.waking.is_empty());
    assert!(runtime.exec_commands.lock().unwrap().is_empty());
}

#[tokio::test]
async fn serving_follower_does_not_retry_query_failure_unknown_write_or_timeout() {
    let known_missing = shared_types::WakeFailure {
        operation_id: Some("original-admitted-operation".into()),
        ..shared_types::WakeFailure::new(
            shared_types::ERR_CONTAINER_NOT_FOUND,
            "wake",
            "captured runtime disappeared during an admitted operation",
        )
    };
    let cases = [
        (
            WakePurpose::Existing,
            WakeOutcome::Failed(shared_types::WakeFailure::new(
                shared_types::ERR_RUNTIME_UNAVAILABLE,
                "wake_runtime_probe",
                "runtime query unavailable",
            )),
        ),
        (WakePurpose::Existing, WakeOutcome::Failed(known_missing)),
        (
            WakePurpose::Existing,
            WakeOutcome::Timeout(shared_types::WakeFailure::timeout("wake_wait", None, false)),
        ),
        (WakePurpose::Serving, missing_observation()),
    ];
    for (index, (purpose, expected)) in cases.into_iter().enumerate() {
        let app_id = format!("mixednegative{index}");
        let (registry, _service, runtime, _root) =
            serving_follower_fixture(&app_id, Duration::from_secs(5)).await;
        let mut original = observation_flight(&registry, &app_id, purpose);
        let caller = tokio::spawn({
            let registry = registry.clone();
            let app_id = app_id.clone();
            async move { registry.ensure_serving(&app_id).await }
        });
        wait_for_flight_followers(&original.handle, 1).await;
        original.outcome = Some(expected.clone());
        drop(original);
        assert_eq!(caller.await.unwrap(), expected);
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
        assert!(!runtime.deployments.contains_key(&app_id));
        assert!(registry.waking.is_empty());
    }
}

#[tokio::test]
async fn serving_follower_rejoins_only_once_when_another_existing_leader_wins() {
    let app_id = "mixedretrylimit";
    let (registry, _service, runtime, _root) =
        serving_follower_fixture(app_id, Duration::from_secs(5)).await;
    let mut first = observation_flight(&registry, app_id, WakePurpose::Existing);
    let caller = tokio::spawn({
        let registry = registry.clone();
        async move { registry.ensure_serving(app_id).await }
    });
    wait_for_flight_followers(&first.handle, 1).await;
    // A new tool leader wins the map slot after the old flight retires, but
    // before this serving follower consumes the old result.
    registry.waking.remove(app_id);
    let mut second = observation_flight(&registry, app_id, WakePurpose::Existing);
    first.outcome = Some(missing_observation());
    drop(first);
    wait_for_flight_followers(&second.handle, 1).await;
    second.outcome = Some(missing_observation());
    drop(second);
    assert_eq!(caller.await.unwrap(), missing_observation());
    assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
    assert!(registry.waking.is_empty());
}

#[tokio::test]
async fn serving_follower_wait_does_not_extend_the_original_wake_budget() {
    let app_id = "mixeddeadline";
    let (registry, _service, runtime, _root) =
        serving_follower_fixture(app_id, Duration::from_millis(60)).await;
    let mut original = observation_flight(&registry, app_id, WakePurpose::Existing);
    let caller = tokio::spawn({
        let registry = registry.clone();
        async move { registry.ensure_serving(app_id).await }
    });
    wait_for_flight_followers(&original.handle, 1).await;
    let outcome = tokio::time::timeout(Duration::from_millis(500), caller)
        .await
        .expect("serving wait must not acquire the existing follower grace budget")
        .unwrap();
    assert!(matches!(outcome, WakeOutcome::Timeout(_)), "{outcome:?}");
    original.outcome = Some(missing_observation());
    drop(original);
    assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
    assert!(!runtime.deployments.contains_key(app_id));
}
