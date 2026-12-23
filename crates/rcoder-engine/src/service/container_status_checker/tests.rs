//! 状态检查器状态机回归网（历史上 4 次误杀事故的防线，此前 0 测试）。
//! 锁住的偏移敏感点：
//! - 失败计数升降级与 first_failure_time 只钉首次（窗口锚点漂移 = skip 永期推迟）
//! - skip 窗口的阈值与时长双条件
//! - check_container_exists 按 service_type 的查找键分派（分派轴改错 = 清理错容器）
//! - 健康状态的清理双轴（不在存储 / 超期）

use super::checker::ContainerStatusChecker;
use super::state::{ContainerHealthState, ContainerStatusCheckerConfig, HealthScope};
use crate::app_state::AppState;
use crate::config::AppConfig;
use crate::grpc::{GrpcChannelPool, SessionStreamRegistry};
use crate::storage::{ProjectAdapter, ProjectStoreBackend};
use agent_provisioning::AgentDownloadManager;
use app_manager::config::{AppAccessMode, AppManagerConfig};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use chrono::Utc;
use container_runtime_api::{
    AgentContainerRuntime, ContainerCreateParams, ContainerRuntimeError, ContainerRuntimeResult,
    ContainerRuntimeStatus, RuntimeContainerInfo, UserAppDeploymentRuntime, WorkspaceRuntime,
};
use dashmap::DashMap;
use shared_types::{
    ApiKeyAuthConfig, ContainerBasicInfo, ProjectAndContainerInfo, ProjectExtendedFields,
    ServiceType,
};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::broadcast;

/// find_container 的可重复响应行为（多次查询返回一致结果）。
/// `StoppedBuilder` = 缺席候选 + 已停 controller 观察（F2 确认停态形态）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum FindBehavior {
    Found,
    Missing,
    Fail,
    StoppedBuilder,
}

/// 可编程桩运行时：记录 find_container 的每次查询参数，返回行为可由测试预设。
/// 分派语义测试的核心——验证查找键用的是 user_id 还是 project_id。
struct ProbeRuntime {
    behavior: FindBehavior,
    queries: Mutex<Vec<(String, ServiceType)>>,
}

impl ProbeRuntime {
    fn new(behavior: FindBehavior) -> Self {
        Self {
            behavior,
            queries: Mutex::new(Vec::new()),
        }
    }

    /// F2 已停 builder 的 controller 捕获（Pod 无、注册代次 sts-stopped）。
    fn stopped_target(
        &self,
        context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<shared_types::BuilderControlTarget> {
        Ok(shared_types::BuilderControlTarget {
            context: context.clone(),
            resource_binding: None,
            workload: Some(shared_types::AppResourceIdentity {
                kind: shared_types::AppResourceKind::StatefulSet,
                name: context.app_id.clone(),
                uid: "sts-stopped".into(),
                resource_version: Some("9".into()),
            }),
            pod: None,
            restart_image: None,
            restart_runtime_workspace: None,
            builder_startup_mode: Default::default(),
        })
    }

    fn queried_identifiers(&self) -> Vec<String> {
        self.queries
            .lock()
            .unwrap()
            .iter()
            .map(|(id, _)| id.clone())
            .collect()
    }
}

#[async_trait]
impl AgentContainerRuntime for ProbeRuntime {
    async fn create_container(
        &self,
        _params: ContainerCreateParams,
    ) -> ContainerRuntimeResult<ContainerBasicInfo> {
        Err(ContainerRuntimeError::ContainerNotFound("probe".into()))
    }
    async fn get_container_info(
        &self,
        _project_id: &str,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        Ok(None)
    }
    async fn find_container(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Option<RuntimeContainerInfo>> {
        self.queries
            .lock()
            .unwrap()
            .push((identifier.to_string(), *service_type));
        match self.behavior {
            FindBehavior::StoppedBuilder | FindBehavior::Missing => Ok(None),
            FindBehavior::Found => Ok(Some(RuntimeContainerInfo {
                container_id: "stub".to_string(),
                container_name: "stub".to_string(),
                container_ip: "127.0.0.1".to_string(),
                status: ContainerRuntimeStatus::Running,
                created_at: Utc::now(),
                env_vars: None,
                service_type: None,
                project_id: None,
                user_id: None,
                pod_id: None,
                app_id: None,
                workload_uid: None,
            })),
            FindBehavior::Fail => Err(ContainerRuntimeError::ConnectionError(
                "probe error".to_string(),
            )),
        }
    }
    async fn stop_container(&self, _project_id: &str) -> ContainerRuntimeResult<()> {
        Ok(())
    }
    async fn is_container_running(&self, _project_id: &str) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }
    async fn list_containers(&self) -> ContainerRuntimeResult<Vec<RuntimeContainerInfo>> {
        Ok(vec![])
    }
    async fn cleanup_all(&self) -> ContainerRuntimeResult<()> {
        Ok(())
    }
    async fn inspect_builder_candidate(
        &self,
        context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<shared_types::BuilderControlTarget> {
        self.stopped_target(context)
    }
    async fn capture_builder_control(
        &self,
        context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<shared_types::BuilderControlTarget> {
        self.stopped_target(context)
    }
    async fn capture_bound_builder_control(
        &self,
        context: &shared_types::UserAppExecutionContext,
        _binding: Option<&shared_types::UserAppResourceBinding>,
    ) -> ContainerRuntimeResult<shared_types::BuilderControlTarget> {
        self.stopped_target(context)
    }
    async fn observe_builder_compute_stopped(
        &self,
        _target: &shared_types::BuilderControlTarget,
    ) -> ContainerRuntimeResult<bool> {
        Ok(self.behavior == FindBehavior::StoppedBuilder)
    }
    async fn health_check(&self) -> ContainerRuntimeResult<()> {
        Ok(())
    }
}

// 空 impl 继承默认实现 → ProbeRuntime impl B/C → 自动 impl ContainerRuntime
// 例外：list_deployments 必须返回空列表——AppService::new 构造期会调它
// （rebuild_stopped_apps），默认实现的"not supported"会让构造直接失败
#[async_trait]
impl WorkspaceRuntime for ProbeRuntime {}
#[async_trait]
impl UserAppDeploymentRuntime for ProbeRuntime {
    async fn list_deployments(
        &self,
    ) -> ContainerRuntimeResult<Vec<container_runtime_api::DeploymentStatus>> {
        Ok(vec![])
    }
}

/// 轻量 AppState 字面量构造（绕过 AppState::new 的 AppService 装配副作用）。
/// 状态检查器只消费 runtime / grpc_pool / projects 三个字段。
async fn test_state(runtime: Arc<ProbeRuntime>) -> (Arc<AppState>, tempfile::TempDir) {
    let adapter = ProjectAdapter::new("test-ns".to_string(), "cluster.local".to_string());
    let activity = Arc::new(app_manager::AppActivityRegistry::new(Duration::from_secs(
        300,
    )));
    // 显式 Docker 模式：AppService::new 的 K8s 分支会调 validate_app_prerequisites
    let manager_config = AppManagerConfig {
        access_mode: AppAccessMode::Docker,
        ..AppManagerConfig::default()
    };
    let metadata_dir = tempfile::tempdir().expect("metadata directory");
    let metadata_store = rcoder_storage::userapp_lifecycle::TursoUserAppStore::open_exclusive(
        &metadata_dir.path().join("userapp.turso.db"),
    )
    .await
    .expect("Turso metadata store");
    let metadata_store = Arc::new(metadata_store);
    let app_service: Arc<dyn app_manager::AppServiceTrait> = Arc::new(
        app_manager::service::AppService::new(
            manager_config,
            runtime.clone(),
            activity.clone(),
            None,
            metadata_store.clone(),
        )
        .await
        .expect("AppService 构造失败"),
    );
    let download_dir = tempfile::tempdir().expect("tempdir");
    let agent_download_manager =
        Arc::new(AgentDownloadManager::new(download_dir.path()).expect("下载管理器构造失败"));
    let (pod_created_tx, _) = broadcast::channel(32);
    let state = Arc::new(AppState {
        reconcile_store: None,
        userapp_store: metadata_store.clone(),
        userapp_store_control: metadata_store,
        userapp_op_flight: Arc::new(
            crate::userapp_builder::shutdown_gate::OperationFlightGate::default(),
        ),
        userapp_recovery_handle: Arc::new(Mutex::new(None)),
        config: AppConfig::default(),
        projects: Arc::new(ProjectStoreBackend::Memory(Arc::new(adapter))),
        pingora_service: None,
        userapp_error_page: None,
        grpc_pool: Arc::new(GrpcChannelPool::new()),
        session_stream_registry: Arc::new(SessionStreamRegistry::new()),
        api_key_config: Arc::new(ArcSwap::from_pointee(ApiKeyAuthConfig::default())),
        pod_creating: Arc::new(DashMap::new()),
        pod_created_tx: Arc::new(pod_created_tx),
        container_prefix_rcoder: "dev-rcoder".to_string(),
        container_prefix_computer: "computer-agent-runner".to_string(),
        runtime,

        agent_download_manager,
        app_service,
        activity,
        cluster_domain: "cluster.local".to_string(),
    });
    (state, metadata_dir)
}

fn checker(config: ContainerStatusCheckerConfig, state: Arc<AppState>) -> ContainerStatusChecker {
    ContainerStatusChecker::new(config, state)
}

/// 测试载体：可控 service_type / user_id 的容器信息
fn container_info(
    project_id: &str,
    user_id: Option<&str>,
    service_type: ServiceType,
) -> Arc<ProjectAndContainerInfo> {
    container_info_with_uid(
        project_id,
        user_id,
        service_type,
        &format!("container_{project_id}"),
    )
}

/// 测试载体：显式物理 UID 的容器信息（退避代次隔离用）
fn container_info_with_uid(
    project_id: &str,
    user_id: Option<&str>,
    service_type: ServiceType,
    uid: &str,
) -> Arc<ProjectAndContainerInfo> {
    let container = ContainerBasicInfo {
        container_id: uid.to_string(),
        container_name: uid.to_string(),
        container_ip: "127.0.0.1".to_string(),
        internal_port: 8086,
        external_port: 0,
        project_id: project_id.to_string(),
        status: "running".to_string(),
        created_at: Utc::now(),
        service_url: format!("http://{project_id}"),
        workload_uid: None,
    };
    Arc::new(ProjectAndContainerInfo::from_parts(
        project_id.to_string(),
        user_id.map(str::to_string),
        None,
        None,
        Some(container),
        ProjectExtendedFields {
            service_type: Some(service_type),
            ..Default::default()
        },
    ))
}

/// 健康代次（物理身份）辅助
fn scope_of(info: &ProjectAndContainerInfo) -> HealthScope {
    HealthScope::of(&info.container_info().expect("容器信息"))
}

#[tokio::test]
async fn record_failure_escalates_and_pins_first_failure_time() {
    let (state, _metadata_dir) =
        test_state(Arc::new(ProbeRuntime::new(FindBehavior::Missing))).await;
    let c = checker(ContainerStatusCheckerConfig::default(), state);
    let info = container_info("proj", None, ServiceType::WebAgentRunner);
    let scope = scope_of(&info);

    c.record_failure("k", &scope, "addr", &anyhow::anyhow!("boom"));
    c.record_failure("k", &scope, "addr", &anyhow::anyhow!("boom"));
    c.record_failure("k", &scope, "addr", &anyhow::anyhow!("boom"));

    let health = c
        .health_states
        .get(&scope.key("k"))
        .expect("状态条目存在")
        .clone();
    assert_eq!(health.consecutive_failures, 3, "连续失败应累计到阈值");
    let pinned = health.first_failure_time.expect("首次失败时间应被记录");
    // 再失败一次：first_failure_time 不得漂移（skip 窗口锚定首次失败，
    // 若改为每次更新，容器会因间歇失败被永久跳过检查）
    std::thread::sleep(Duration::from_millis(5));
    c.record_failure("k", &scope, "addr", &anyhow::anyhow!("boom"));
    let health = c
        .health_states
        .get(&scope.key("k"))
        .expect("状态条目存在")
        .clone();
    assert_eq!(health.consecutive_failures, 4);
    assert_eq!(
        health.first_failure_time.expect("仍有首次时间"),
        pinned,
        "first_failure_time 必须钉在首次失败"
    );
}

#[tokio::test]
async fn record_success_resets_failure_state_completely() {
    let (state, _metadata_dir) =
        test_state(Arc::new(ProbeRuntime::new(FindBehavior::Missing))).await;
    let c = checker(ContainerStatusCheckerConfig::default(), state);
    let info = container_info("proj", None, ServiceType::WebAgentRunner);
    let scope = scope_of(&info);

    c.record_failure("k", &scope, "addr", &anyhow::anyhow!("boom"));
    c.record_failure("k", &scope, "addr", &anyhow::anyhow!("boom"));
    c.record_success("k", &scope);

    let health = c
        .health_states
        .get(&scope.key("k"))
        .expect("状态条目存在")
        .clone();
    assert_eq!(health.consecutive_failures, 0, "成功必须清零失败计数");
    assert!(
        health.first_failure_time.is_none(),
        "成功必须清掉 first_failure_time——否则恢复后一次失败即重新进入 skip 窗口语义"
    );
    assert!(health.last_success_time.is_some());
}

#[tokio::test]
async fn should_skip_requires_threshold_and_unexpired_window() {
    let (state, _metadata_dir) =
        test_state(Arc::new(ProbeRuntime::new(FindBehavior::Missing))).await;
    let config = ContainerStatusCheckerConfig {
        failure_threshold: 3,
        skip_duration: Duration::from_secs(300),
        ..Default::default()
    };
    let c = checker(config, state);
    let info = container_info("proj", None, ServiceType::WebAgentRunner);
    let scope = scope_of(&info);

    // 未达阈值：不跳过
    c.health_states.insert(
        scope.key("below"),
        ContainerHealthState {
            scope: Some(scope.clone()),
            consecutive_failures: 2,
            first_failure_time: Some(Utc::now()),
            last_check_time: Utc::now(),
            last_success_time: None,
        },
    );
    assert!(!c.should_skip_check("below", &scope), "未达阈值不应跳过");

    // 达阈值且在窗口内：跳过
    c.health_states.insert(
        scope.key("inside"),
        ContainerHealthState {
            scope: Some(scope.clone()),
            consecutive_failures: 3,
            first_failure_time: Some(Utc::now() - chrono::Duration::seconds(60)),
            last_check_time: Utc::now(),
            last_success_time: None,
        },
    );
    assert!(
        c.should_skip_check("inside", &scope),
        "达阈值且窗口内应跳过"
    );

    // 窗口已过：恢复检查（容器若被重建，正是靠这条路径自愈）
    c.health_states.insert(
        scope.key("expired"),
        ContainerHealthState {
            scope: Some(scope.clone()),
            consecutive_failures: 5,
            first_failure_time: Some(Utc::now() - chrono::Duration::seconds(301)),
            last_check_time: Utc::now(),
            last_success_time: None,
        },
    );
    assert!(
        !c.should_skip_check("expired", &scope),
        "窗口过期必须恢复检查"
    );

    // 无条目：不跳过
    assert!(!c.should_skip_check("absent", &scope));
}

/// D3：同逻辑键的新物理实例不继承前任失败窗口；旧代次自身仍被跳过。
#[tokio::test]
async fn new_physical_instance_does_not_inherit_failure_backoff() {
    let (state, _metadata_dir) =
        test_state(Arc::new(ProbeRuntime::new(FindBehavior::Missing))).await;
    let c = checker(ContainerStatusCheckerConfig::default(), state);

    let old = container_info_with_uid("p", None, ServiceType::WebAgentRunner, "pod-old");
    let old_scope = scope_of(&old);
    let new = container_info_with_uid("p", None, ServiceType::WebAgentRunner, "pod-new");
    let new_scope = scope_of(&new);

    for _ in 0..3 {
        c.record_failure("p", &old_scope, "addr", &anyhow::anyhow!("boom"));
    }
    assert!(
        c.should_skip_check("p", &old_scope),
        "同代次持续故障仍应被退避跳过"
    );
    assert!(
        !c.should_skip_check("p", &new_scope),
        "新物理实例必须立即恢复探测，不继承前任失败窗口"
    );

    // 换代后旧代次的迟到失败回调也不得叠加到新代次计数上
    c.record_failure("p", &old_scope, "addr", &anyhow::anyhow!("late"));
    let health = c
        .health_states
        .get(&old_scope.key("p"))
        .expect("状态条目存在")
        .clone();
    assert_eq!(
        health.scope,
        Some(old_scope),
        "旧回调保持旧代次归属，不污染新实例"
    );
    assert!(!c.should_skip_check("p", &new_scope));
}

/// D3：旧代次的迟到成功不得清掉新代次的退避窗口。
#[tokio::test]
async fn stale_success_callback_does_not_reset_new_scope_backoff() {
    let (state, _metadata_dir) =
        test_state(Arc::new(ProbeRuntime::new(FindBehavior::Missing))).await;
    let c = checker(ContainerStatusCheckerConfig::default(), state);

    let old = container_info_with_uid("p", None, ServiceType::WebAgentRunner, "pod-old");
    let new = container_info_with_uid("p", None, ServiceType::WebAgentRunner, "pod-new");
    let old_scope = scope_of(&old);
    let new_scope = scope_of(&new);

    for _ in 0..3 {
        c.record_failure("p", &new_scope, "addr", &anyhow::anyhow!("boom"));
    }
    assert!(c.should_skip_check("p", &new_scope));
    // 旧实例的迟到成功回调
    c.record_success("p", &old_scope);
    assert!(
        c.should_skip_check("p", &new_scope),
        "旧回调不得清掉新代次的失败退避"
    );
}

#[tokio::test]
async fn check_container_exists_dispatches_lookup_key_by_service_type() {
    let probe = Arc::new(ProbeRuntime::new(FindBehavior::Found));
    let (state, _metadata_dir) = test_state(probe.clone()).await;
    let c = checker(ContainerStatusCheckerConfig::default(), state);

    // ComputerAgentRunner：用 user_id 查
    let info = container_info("proj-1", Some("user-1"), ServiceType::ComputerAgentRunner);
    assert!(c.check_container_exists(&info, "addr").await.unwrap());
    assert_eq!(
        probe.queried_identifiers(),
        vec!["user-1".to_string()],
        "ComputerAgentRunner 必须以 user_id 为查找键"
    );

    // WebAgentRunner：用 project_id 查
    let info = container_info("proj-2", Some("user-2"), ServiceType::WebAgentRunner);
    assert!(c.check_container_exists(&info, "addr").await.unwrap());
    assert_eq!(
        probe.queried_identifiers().last().unwrap(),
        "proj-2",
        "WebAgentRunner 必须以 project_id 为查找键"
    );

    // UserappBuilder：复用 project_id 路径
    let info = container_info("proj-3", Some("user-3"), ServiceType::UserappBuilder);
    assert!(c.check_container_exists(&info, "addr").await.unwrap());
    assert_eq!(
        probe.queried_identifiers().last().unwrap(),
        "proj-3",
        "UserappBuilder 必须以 project_id 为查找键"
    );

    // Userapp：不查 runtime，恒视为不存在（由 app_manager 独立管理）
    let before = probe.queried_identifiers().len();
    let info = container_info("proj-4", Some("user-4"), ServiceType::Userapp);
    assert!(
        c.check_container_exists(&info, "addr").await.is_err(),
        "Userapp must not be mistaken for absent Agent compute"
    );
    assert_eq!(
        probe.queried_identifiers().len(),
        before,
        "Userapp 分支不得触碰 runtime 查询"
    );
}

#[tokio::test]
async fn check_container_lookup_preserves_errors_and_missing_identity() {
    let (state, _metadata_dir) = test_state(Arc::new(ProbeRuntime::new(FindBehavior::Fail))).await;
    let c = checker(ContainerStatusCheckerConfig::default(), state);
    let info = container_info("proj", Some("user"), ServiceType::ComputerAgentRunner);
    assert!(c.check_container_exists(&info, "addr").await.is_err());

    let probe = Arc::new(ProbeRuntime::new(FindBehavior::Found));
    let (state, _metadata_dir) = test_state(probe.clone()).await;
    let c = checker(ContainerStatusCheckerConfig::default(), state);
    let info = container_info("proj", None, ServiceType::ComputerAgentRunner);
    assert!(c.check_container_exists(&info, "addr").await.is_err());
    assert!(probe.queried_identifiers().is_empty());
}

#[tokio::test]
async fn cleanup_stale_health_states_removes_unknown_or_expired_only() {
    let probe = Arc::new(ProbeRuntime::new(FindBehavior::Missing));
    let (state, _metadata_dir) = test_state(probe).await;
    let config = ContainerStatusCheckerConfig {
        health_reset_interval: Duration::from_secs(1800),
        ..Default::default()
    };
    let c = checker(config, state.clone());

    // 条目 A：不在 projects 存储 → 移除
    let unknown_scope = HealthScope {
        container_id: "x".into(),
        workload_uid: None,
    };
    c.health_states.insert(
        unknown_scope.key("unknown"),
        ContainerHealthState::new(HealthScope {
            container_id: "x".into(),
            workload_uid: None,
        }),
    );
    // 条目 B：在存储且新近检查 → 保留
    let known = container_info("known", Some("u"), ServiceType::WebAgentRunner);
    state
        .insert_project("known".to_string(), known.clone())
        .expect("插入 known");
    c.health_states.insert(
        scope_of(&known).key(known.container_key()),
        ContainerHealthState::new(scope_of(&known)),
    );
    // 条目 C：在存储但 last_check 超 reset 周期 → 移除
    let stale = container_info("stale", Some("u"), ServiceType::WebAgentRunner);
    state
        .insert_project("stale".to_string(), stale.clone())
        .expect("插入 stale");
    c.health_states.insert(
        scope_of(&stale).key(stale.container_key()),
        ContainerHealthState {
            scope: Some(scope_of(&stale)),
            consecutive_failures: 1,
            first_failure_time: None,
            last_check_time: Utc::now() - chrono::Duration::seconds(1801),
            last_success_time: None,
        },
    );

    c.cleanup_stale_health_states();

    assert!(
        c.health_states.get(&unknown_scope.key("unknown")).is_none(),
        "不在存储的条目应被清理"
    );
    assert!(
        c.health_states
            .get(&scope_of(&known).key(known.container_key()))
            .is_some(),
        "在存储且未过期的条目必须保留"
    );
    assert!(
        c.health_states
            .get(&scope_of(&stale).key(stale.container_key()))
            .is_none(),
        "超期条目应被清理"
    );
}

/// Exercise the actual primary routing table and forwarding handler, not just its path whitelist.
#[tokio::test]
async fn dev_operation_recovery_route_uses_body_app_and_never_provisions_or_routes_prod() {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    let runtime = Arc::new(ProbeRuntime::new(FindBehavior::Missing));
    let (state, _metadata_dir) = test_state(runtime.clone()).await;
    let router = crate::userapp_forward::routes().with_state(state);
    let request = Request::builder()
        .method("POST")
        .uri("/api/v1/userapp/dev/operations/original-operation/recover")
        .header("content-type", "application/json")
        .header("x-app-stage", "prod")
        .body(Body::from(r#"{"app_id":"123"}"#))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let body = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        body["code"],
        shared_types::error_codes::ERR_CONTAINER_NOT_FOUND,
        "{body}"
    );
    assert_eq!(body["success"], false);
    assert_eq!(
        *runtime.queries.lock().unwrap(),
        vec![("123".into(), ServiceType::UserappBuilder)]
    );
    // Conflicting header/body identity must fail before any container lookup.
    let request = Request::builder()
        .method("POST")
        .uri("/api/v1/userapp/dev/operations/original-operation/recover")
        .header("content-type", "application/json")
        .header("x-app-id", "456")
        .body(Body::from(r#"{"app_id":"123"}"#))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    let body = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["success"], false);
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("matching X-App-Id")
    );
    assert_eq!(runtime.queries.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn late_failure_does_not_replace_current_generation_backoff() {
    let (state, _dir) = test_state(Arc::new(ProbeRuntime::new(FindBehavior::Found))).await;
    let c = checker(ContainerStatusCheckerConfig::default(), state);
    let old = scope_of(&container_info(
        "old",
        None,
        ServiceType::ComputerAgentRunner,
    ));
    let new = scope_of(&container_info(
        "new",
        None,
        ServiceType::ComputerAgentRunner,
    ));
    for _ in 0..3 {
        c.record_failure(
            "shared",
            &new,
            "new-address",
            &anyhow::anyhow!("new failure"),
        );
    }
    assert!(c.should_skip_check("shared", &new));
    c.record_failure(
        "shared",
        &old,
        "old-address",
        &anyhow::anyhow!("late predecessor failure"),
    );
    assert!(
        c.should_skip_check("shared", &new),
        "a late predecessor failure erased the current generation's backoff"
    );
}

#[tokio::test]
async fn cleanup_keeps_health_for_shared_user_without_a_same_named_project() {
    let (state, _dir) = test_state(Arc::new(ProbeRuntime::new(FindBehavior::Found))).await;
    let checker = checker(ContainerStatusCheckerConfig::default(), state.clone());
    let first = container_info(
        "shared-project-a",
        Some("shared-user"),
        ServiceType::ComputerAgentRunner,
    );
    let mut second = (*container_info(
        "shared-project-b",
        Some("shared-user"),
        ServiceType::ComputerAgentRunner,
    ))
    .clone();
    second.set_container(first.container_info());
    state
        .insert_project("shared-project-a".into(), first.clone())
        .unwrap();
    state
        .insert_project("shared-project-b".into(), Arc::new(second))
        .unwrap();
    let scope = scope_of(&first);
    checker.record_failure(
        "shared-user",
        &scope,
        "address",
        &anyhow::anyhow!("failure"),
    );
    checker.cleanup_stale_health_states();
    assert!(
        checker
            .health_states
            .contains_key(&scope.key("shared-user")),
        "logical user key was mistaken for a missing project ID"
    );
}

/// F2 §5.2/§5.6：已确认预期停态（Succeeded Stop 回执 + desired-stopped +
/// 注册代次上 controller 实际停止）跳过失效地址的 gRPC 探测与失败计数——
/// 既不报错也不累积失败；Start/Restart 后证据失效恢复正常探测。
#[tokio::test]
async fn confirmed_stop_skips_probe_and_failure_counting() {
    let (state, _metadata_dir) =
        test_state(Arc::new(ProbeRuntime::new(FindBehavior::StoppedBuilder))).await;
    let app = state
        .userapp_store
        .ensure_identity("stoppedapp")
        .await
        .unwrap();
    let project = ProjectAndContainerInfo::from_parts(
        "stoppedapp".to_string(),
        None,
        None,
        None,
        Some(ContainerBasicInfo {
            container_id: "pod-old".to_string(),
            container_name: "stoppedapp".to_string(),
            container_ip: "127.0.0.1".to_string(),
            internal_port: 8086,
            external_port: 0,
            project_id: "stoppedapp".to_string(),
            status: "running".to_string(),
            created_at: Utc::now(),
            service_url: String::new(),
            workload_uid: Some("sts-stopped".to_string()),
        }),
        ProjectExtendedFields {
            service_type: Some(ServiceType::UserappBuilder),
            ..Default::default()
        },
    );
    let project = Arc::new(project);
    state
        .insert_project("stoppedapp".to_string(), project.clone())
        .unwrap();
    crate::userapp_builder::access::tests::stopped(&state, &app, true).await;

    let c = checker(ContainerStatusCheckerConfig::default(), state);
    let active = c.check_single_container("stoppedapp", &project).await;
    assert_eq!(
        active.map_err(|error| format!("{error:#}")),
        Ok(false),
        "a confirmed expected stop is neither an error nor an activity update"
    );
    // Keep→record_failure 路径在返回值上即为 Err；Ok(false) 证明既未探测、
    // 也未走失败计数（失败计数只在 record_failure 内发生）。
}

/// 未确认（无停机意图）：保持既有 Keep→失败路径（错误可见，不伪造停态）。
#[tokio::test]
async fn unconfirmed_missing_stays_a_visible_failure() {
    let (state, _metadata_dir) =
        test_state(Arc::new(ProbeRuntime::new(FindBehavior::Missing))).await;
    let project = ProjectAndContainerInfo::from_parts(
        "stoppedapp".to_string(),
        None,
        None,
        None,
        Some(ContainerBasicInfo {
            container_id: "pod-old".to_string(),
            container_name: "stoppedapp".to_string(),
            container_ip: "127.0.0.1".to_string(),
            internal_port: 8086,
            external_port: 0,
            project_id: "stoppedapp".to_string(),
            status: "running".to_string(),
            created_at: Utc::now(),
            service_url: String::new(),
            workload_uid: Some("sts-stopped".to_string()),
        }),
        ProjectExtendedFields {
            service_type: Some(ServiceType::UserappBuilder),
            ..Default::default()
        },
    );
    let project = Arc::new(project);
    state
        .insert_project("stoppedapp".to_string(), project.clone())
        .unwrap();

    let c = checker(ContainerStatusCheckerConfig::default(), state);
    let active = c.check_single_container("stoppedapp", &project).await;
    assert!(
        active.is_err(),
        "without a confirmed receipt the stale address stays a visible failure"
    );
}
