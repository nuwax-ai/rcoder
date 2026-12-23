//! `/computer/pod/restart-all` 的用例：受控运行时给出工作负载清单，受控 Restarter 记下重启请求，
//! 受控探针给出任务状态。夹具（`test_support::Fixture`）需要 `userapp-turso` 特性。
#![cfg(feature = "userapp-turso")]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use container_runtime_api::{
    AgentContainerRuntime, ContainerCreateParams, ContainerRuntimeResult, DeploymentStatus,
    ManagedWorkload, RuntimeContainerInfo, UserAppDeploymentRuntime, VolumeIdentity, VolumeMount,
    WorkloadKind, WorkspaceBinding, WorkspaceRuntime,
};
use rcoder_engine::sandbox_reconcile::busy::{BusyVerdict, TaskProbe};
use shared_types::{
    AppError, ContainerBasicInfo, HttpResult, ReconcileAction, ReconcileBusyState,
    ReconcileItemOutcome, ReconcileItemRecord, ReconcileOperationKind, ReconcileOperationRecord,
    ReconcileOperationStatus, ReconcileOperationStore, ReconcileStoreError, ReconcileWorkloadState,
    ServiceType, UserAppOperationScope,
};
use tower::ServiceExt;

use super::super::types::{PodContainerInfo, RestartPodRequest, RestartPodResponse};
use super::{
    RestartAllPodsRequest, execute, operation, plan, pod_restart_all, pod_restart_all_operation,
};
use crate::app_state::AppState;

const USER: &str = "7";
const OTHER_USER: &str = "8";
const APP: &str = "app-9";
const OLD_IMAGE: &str = "registry/runner:0.1.490";
const NEW_IMAGE: &str = "registry/runner:0.1.495";
const RUNTIME_OLD: &str = "registry/app-runtime:0.1.490";
const RUNTIME_NEW: &str = "registry/app-runtime:0.1.495";
const CREATED: &str = "2026-11-01T00:00:00Z";

fn computer(user: &str, image: &str, created: &str) -> ManagedWorkload {
    ManagedWorkload {
        name: format!("rcoder-computer-agent-runner-{user}"),
        uid: format!("uid-{user}"),
        kind: WorkloadKind::StatefulSet,
        service_type: ServiceType::ComputerAgentRunner,
        identifier: user.to_string(),
        replicas: 1,
        ready_replicas: 1,
        updated_replicas: None,
        image: image.to_string(),
        desired_image: NEW_IMAGE.to_string(),
        limits: [
            ("cpu".to_string(), "2".to_string()),
            ("memory".to_string(), "8Gi".to_string()),
        ]
        .into_iter()
        .collect(),
        requests: [
            ("cpu".to_string(), "50m".to_string()),
            ("memory".to_string(), "64Mi".to_string()),
        ]
        .into_iter()
        .collect(),
        identity_env: [
            ("PROJECT_ID".to_string(), format!("proj-{user}")),
            ("USER_ID".to_string(), user.to_string()),
        ]
        .into_iter()
        .collect(),
        env: BTreeMap::new(),
        workspace: Some(WorkspaceBinding {
            claim: format!("rcoder-computer-agent-runner-{user}-workspace"),
            sub_paths: Vec::new(),
        }),
        mounts: Vec::new(),
        created_at: Some(created.parse::<DateTime<Utc>>().unwrap()),
    }
}

fn bind(source: &str, destination: &str) -> VolumeMount {
    VolumeMount {
        kind: "bind".into(),
        name: String::new(),
        source: source.into(),
        destination: destination.into(),
        read_write: true,
        log_directory: false,
    }
}

/// Docker Compose 上的 computer 容器：没有控制器，数据在主机目录的 bind 挂载里。
fn docker_computer(user: &str, image: &str, created: &str) -> ManagedWorkload {
    ManagedWorkload {
        name: format!("computer-agent-runner-{user}"),
        uid: format!("container-{user}"),
        kind: WorkloadKind::Container,
        updated_replicas: Some(1),
        // Docker 没有 requests。
        requests: BTreeMap::new(),
        workspace: None,
        mounts: vec![
            bind(
                &format!("/host/computer-project-workspace/{user}"),
                "/home/user",
            ),
            bind("/host/wallpaper", "/app/assets"),
        ],
        ..computer(user, image, created)
    }
}

/// Docker Compose 上的 UserApp 生产实例：和 agent 一样是普通容器，按服务类型区分。
fn docker_app(app_id: &str, image: &str) -> ManagedWorkload {
    ManagedWorkload {
        kind: WorkloadKind::Container,
        updated_replicas: Some(1),
        workspace: None,
        mounts: vec![bind(
            &format!("/host/userapp-workspace/prod/u/data/{app_id}"),
            "/home/user/app",
        )],
        ..app(app_id, image)
    }
}

fn app(app_id: &str, image: &str) -> ManagedWorkload {
    ManagedWorkload {
        name: format!("rcoder-app-{app_id}"),
        uid: format!("uid-{app_id}"),
        kind: WorkloadKind::Deployment,
        service_type: ServiceType::Userapp,
        identifier: app_id.to_string(),
        replicas: 1,
        ready_replicas: 1,
        updated_replicas: None,
        image: image.to_string(),
        desired_image: RUNTIME_NEW.to_string(),
        limits: [("memory".to_string(), "4Gi".to_string())]
            .into_iter()
            .collect(),
        requests: [("memory".to_string(), "1Gi".to_string())]
            .into_iter()
            .collect(),
        identity_env: BTreeMap::new(),
        env: BTreeMap::new(),
        workspace: Some(WorkspaceBinding {
            claim: format!("rcoder-app-{app_id}-workspace"),
            sub_paths: Vec::new(),
        }),
        mounts: Vec::new(),
        created_at: Some(CREATED.parse::<DateTime<Utc>>().unwrap()),
    }
}

// ---------------------------------------------------------------------------
// 盘点与计划（纯计算）
// ---------------------------------------------------------------------------

fn options(request: &RestartAllPodsRequest) -> plan::Options {
    plan::Options::from_request(request).unwrap()
}

fn needs(request: &RestartAllPodsRequest) -> bool {
    let entry = plan::classify(computer(USER, OLD_IMAGE, CREATED), Vec::new());
    options(request).needs(&entry)
}

#[test]
fn a_stale_image_needs_reconcile_and_an_aligned_one_does_not() {
    let default = RestartAllPodsRequest::default();
    assert!(needs(&default));
    assert!(!options(&default).needs(&plan::classify(
        computer(USER, NEW_IMAGE, CREATED),
        Vec::new()
    )));
    // 判断不了的永远不算，即使要求全部重启。
    let foreign = plan::classify(
        ManagedWorkload {
            image: "docker.io/someone/custom:1".to_string(),
            ..computer(USER, OLD_IMAGE, CREATED)
        },
        Vec::new(),
    );
    assert_eq!(foreign.state, ReconcileWorkloadState::Unknown);
    assert!(
        !options(&RestartAllPodsRequest {
            only_drifted: false,
            ..default.clone()
        })
        .needs(&foreign)
    );
    // 期望镜像取不到也是判断不了。
    let no_target = plan::classify(
        ManagedWorkload {
            desired_image: String::new(),
            ..computer(USER, OLD_IMAGE, CREATED)
        },
        Vec::new(),
    );
    assert_eq!(no_target.state, ReconcileWorkloadState::Unknown);
}

#[test]
fn env_hints_only_count_when_asked_for() {
    let aligned = plan::classify(computer(USER, NEW_IMAGE, CREATED), Vec::new());
    let aligned_with_hints = plan::classify(
        computer(USER, NEW_IMAGE, CREATED),
        vec!["missing PIP_INDEX_URL (desired x)".to_string()],
    );
    assert_eq!(aligned_with_hints.state, ReconcileWorkloadState::Current);
    let plain = options(&RestartAllPodsRequest::default());
    let asking = options(&RestartAllPodsRequest {
        include_env_drift: true,
        ..RestartAllPodsRequest::default()
    });
    // 默认只提示；选了纳入才追平；没有差异的照旧不动。
    assert!(!plain.needs(&aligned_with_hints));
    assert!(asking.needs(&aligned_with_hints));
    assert!(!asking.needs(&aligned));
}

#[test]
fn stopped_is_stale_stopped_and_not_running() {
    let entry = plan::classify(
        ManagedWorkload {
            replicas: 0,
            ready_replicas: 0,
            ..computer(USER, OLD_IMAGE, CREATED)
        },
        Vec::new(),
    );
    assert_eq!(entry.state, ReconcileWorkloadState::StaleStopped);
    assert!(!entry.workload.running());
}

#[test]
fn plan_skips_protected_not_ready_busy_and_unknown_and_orders_apps_last() {
    let now = Utc::now();
    let protected = ManagedWorkload {
        created_at: Some(now - chrono::Duration::seconds(30)),
        ..computer("10", OLD_IMAGE, CREATED)
    };
    let not_ready = ManagedWorkload {
        ready_replicas: 0,
        ..computer("11", OLD_IMAGE, CREATED)
    };
    let mut sorted = vec![
        plan::classify(app(APP, RUNTIME_OLD), Vec::new()),
        plan::classify(
            computer(USER, OLD_IMAGE, "2026-10-01T00:00:00Z"),
            Vec::new(),
        ),
        plan::classify(
            computer(OTHER_USER, OLD_IMAGE, "2026-09-01T00:00:00Z"),
            Vec::new(),
        ),
        plan::classify(protected, Vec::new()),
        plan::classify(not_ready, Vec::new()),
        plan::classify(computer("12", NEW_IMAGE, CREATED), Vec::new()),
    ];
    plan::sort_entries(&mut sorted);
    let busy = BTreeMap::from([
        (
            format!("rcoder-computer-agent-runner-{OTHER_USER}"),
            BusyVerdict::Busy("agent for proj-8 is Processing".to_string()),
        ),
        (
            "rcoder-computer-agent-runner-10".to_string(),
            BusyVerdict::Unknown("agent status unavailable".to_string()),
        ),
        (
            format!("rcoder-computer-agent-runner-{USER}"),
            BusyVerdict::Idle,
        ),
        ("rcoder-app-app-9".to_string(), BusyVerdict::Idle),
    ]);

    let items = plan::plan(
        &sorted,
        &options(&RestartAllPodsRequest::default()),
        &busy,
        chrono::Duration::seconds(300),
        now,
    );

    let action_of = |name: &str| {
        items
            .iter()
            .find(|item| item.name == name)
            .map(|item| (item.action, item.outcome))
            .unwrap()
    };
    // 先 StatefulSet 后 Deployment；StatefulSet 里最老的在前（10 是 30 秒前创建的，最新）。
    let names: Vec<&str> = items.iter().map(|item| item.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "rcoder-computer-agent-runner-8",
            "rcoder-computer-agent-runner-7",
            "rcoder-computer-agent-runner-11",
            "rcoder-computer-agent-runner-12",
            "rcoder-computer-agent-runner-10",
            "rcoder-app-app-9",
        ]
    );
    assert_eq!(
        action_of("rcoder-computer-agent-runner-7"),
        (ReconcileAction::Reconcile, ReconcileItemOutcome::Pending)
    );
    assert_eq!(
        action_of("rcoder-computer-agent-runner-8"),
        (ReconcileAction::SkipBusy, ReconcileItemOutcome::Skipped)
    );
    // 保护期内的不查任务状态，即使查到判断不了也按保护期报。
    assert_eq!(
        action_of("rcoder-computer-agent-runner-10"),
        (
            ReconcileAction::SkipProtected,
            ReconcileItemOutcome::Skipped
        )
    );
    assert_eq!(
        action_of("rcoder-computer-agent-runner-11"),
        (ReconcileAction::SkipNotReady, ReconcileItemOutcome::Skipped)
    );
    assert_eq!(
        action_of("rcoder-computer-agent-runner-12"),
        (ReconcileAction::SkipAligned, ReconcileItemOutcome::Skipped)
    );
    assert_eq!(
        action_of("rcoder-app-app-9"),
        (ReconcileAction::Reconcile, ReconcileItemOutcome::Pending)
    );
}

#[test]
fn an_unknown_task_state_is_skipped_not_assumed_idle_in_the_plan() {
    let now = Utc::now();
    let sorted = vec![plan::classify(
        computer(USER, OLD_IMAGE, CREATED),
        Vec::new(),
    )];
    let busy = BTreeMap::from([(
        format!("rcoder-computer-agent-runner-{USER}"),
        BusyVerdict::Unknown("agent status unavailable: connection refused".to_string()),
    )]);
    let items = plan::plan(
        &sorted,
        &options(&RestartAllPodsRequest::default()),
        &busy,
        chrono::Duration::seconds(0),
        now,
    );
    assert_eq!(items[0].action, ReconcileAction::SkipUnknownBusy);
    assert_eq!(items[0].busy, Some(ReconcileBusyState::Unknown));
    assert!(
        items[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("connection refused")
    );
    assert_eq!(items[0].state, ReconcileWorkloadState::Stale);
    assert_eq!(
        items[0].claim.as_deref(),
        Some("rcoder-computer-agent-runner-7-workspace")
    );
}

#[test]
fn request_validation_rejects_blank_filters_and_unknown_types() {
    let blank = RestartAllPodsRequest {
        identifiers: vec!["  ".to_string()],
        ..RestartAllPodsRequest::default()
    };
    assert!(plan::Options::from_request(&blank).is_err());
    let unknown = RestartAllPodsRequest {
        service_types: vec!["no-such-type".to_string()],
        ..RestartAllPodsRequest::default()
    };
    assert!(plan::Options::from_request(&unknown).is_err());
}

// ---------------------------------------------------------------------------
// 夹具：受控运行时、受控重启原语、受控探针、内存记录
// ---------------------------------------------------------------------------

struct FakeRuntime {
    workloads: Mutex<Vec<ManagedWorkload>>,
    /// 重启后在清单上留下的结果。
    effect: Mutex<RestartEffect>,
    /// 重启后副本就绪吗。
    ready_after_restart: AtomicBool,
    listings: AtomicUsize,
    /// 期望有、现有没有的环境变量。
    env_missing: Mutex<Vec<(String, String)>>,
    /// 环境变量比较直接报错。
    env_fails: AtomicBool,
    /// PVC 身份查了几次。Docker 容器没有 PVC，一次都不该查。
    volume_lookups: AtomicUsize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestartEffect {
    Aligned,
    StillDrifted,
    LimitsChanged,
    VolumeChanged,
    /// Docker 容器重建后挂载源变了。
    MountsChanged,
}

impl FakeRuntime {
    fn new(workloads: Vec<ManagedWorkload>) -> Arc<Self> {
        Arc::new(Self {
            workloads: Mutex::new(workloads),
            effect: Mutex::new(RestartEffect::Aligned),
            ready_after_restart: AtomicBool::new(true),
            listings: AtomicUsize::new(0),
            env_missing: Mutex::new(Vec::new()),
            env_fails: AtomicBool::new(false),
            volume_lookups: AtomicUsize::new(0),
        })
    }

    fn find(&self, name: &str) -> Option<ManagedWorkload> {
        self.workloads
            .lock()
            .unwrap()
            .iter()
            .find(|w| w.name == name)
            .cloned()
    }

    /// 模拟重启在清单上留下的结果。
    fn apply(&self, name: &str) {
        let effect = *self.effect.lock().unwrap();
        let ready = self.ready_after_restart.load(Ordering::SeqCst);
        let mut workloads = self.workloads.lock().unwrap();
        let Some(workload) = workloads.iter_mut().find(|w| w.name == name) else {
            return;
        };
        workload.uid = format!("{}-after", workload.uid);
        workload.ready_replicas = if ready { workload.replicas } else { 0 };
        workload.updated_replicas = Some(workload.replicas);
        match effect {
            RestartEffect::StillDrifted => {}
            RestartEffect::Aligned
            | RestartEffect::LimitsChanged
            | RestartEffect::VolumeChanged
            | RestartEffect::MountsChanged => {
                workload.image = workload.desired_image.clone();
                // Docker 没有 requests，重建之后照旧是空的。
                workload.requests = if workload.kind == WorkloadKind::Container {
                    BTreeMap::new()
                } else {
                    [("memory".to_string(), "1Gi".to_string())]
                        .into_iter()
                        .collect()
                };
                // 按当前模板重建之后环境变量也一致了。
                self.env_missing.lock().unwrap().clear();
                if effect == RestartEffect::LimitsChanged {
                    workload
                        .limits
                        .insert("memory".to_string(), "4Gi".to_string());
                }
                if effect == RestartEffect::VolumeChanged
                    && let Some(binding) = workload.workspace.as_mut()
                {
                    binding.claim = format!("{}-replacement", binding.claim);
                }
                if effect == RestartEffect::MountsChanged
                    && let Some(mount) = workload.mounts.first_mut()
                {
                    mount.source = format!("{}-replacement", mount.source);
                }
            }
        }
    }
}

#[async_trait]
impl AgentContainerRuntime for FakeRuntime {
    async fn list_agent_workloads(&self) -> ContainerRuntimeResult<Vec<ManagedWorkload>> {
        self.listings.fetch_add(1, Ordering::SeqCst);
        Ok(self.workloads.lock().unwrap().clone())
    }
    async fn get_agent_workload(
        &self,
        name: &str,
    ) -> ContainerRuntimeResult<Option<ManagedWorkload>> {
        Ok(self.find(name))
    }
    async fn persistent_volume_claim_identity(
        &self,
        claim: &str,
    ) -> ContainerRuntimeResult<Option<VolumeIdentity>> {
        self.volume_lookups.fetch_add(1, Ordering::SeqCst);
        Ok(Some(VolumeIdentity {
            uid: format!("pvc-{claim}"),
            created_at: "2026-11-20T01:02:03Z".parse().unwrap(),
        }))
    }
    async fn agent_env_drift(
        &self,
        _workload: &ManagedWorkload,
        _params: &ContainerCreateParams,
    ) -> ContainerRuntimeResult<Option<container_runtime_api::EnvDrift>> {
        if self.env_fails.load(Ordering::SeqCst) {
            return Err(
                container_runtime_api::ContainerRuntimeError::ConfigurationError(
                    "controlled comparison failure".into(),
                ),
            );
        }
        let missing = self
            .env_missing
            .lock()
            .unwrap()
            .clone()
            .into_iter()
            .collect();
        Ok(Some(container_runtime_api::EnvDrift {
            missing,
            changed: BTreeMap::new(),
        }))
    }
    fn verify_preserved_limits(
        &self,
        _: &ManagedWorkload,
        _: &shared_types::ServiceResourceLimits,
    ) -> Result<(), String> {
        Ok(())
    }
    fn agent_workload_name(
        &self,
        identifier: &str,
        _: &ServiceType,
    ) -> ContainerRuntimeResult<String> {
        Ok(format!("owned-{identifier}"))
    }
    async fn create_container(
        &self,
        _: ContainerCreateParams,
    ) -> ContainerRuntimeResult<ContainerBasicInfo> {
        Err(
            container_runtime_api::ContainerRuntimeError::ConfigurationError(
                "unexpected create".into(),
            ),
        )
    }
    async fn get_container_info(
        &self,
        _: &str,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        Ok(None)
    }
    /// 登记信息带着地址：任务状态的探针和就绪判定都靠它找到 agent。
    async fn get_container_info_by_identifier(
        &self,
        identifier: &str,
        _: &ServiceType,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        Ok(Some(ContainerBasicInfo {
            container_id: format!("container-{identifier}"),
            container_name: format!("pod-{identifier}"),
            container_ip: "127.0.0.1".into(),
            internal_port: shared_types::GRPC_DEFAULT_PORT,
            external_port: 0,
            project_id: identifier.to_string(),
            status: "Running".into(),
            created_at: Utc::now(),
            service_url: "http://127.0.0.1:50051".into(),
            workload_uid: None,
        }))
    }
    async fn find_container(
        &self,
        _: &str,
        _: &ServiceType,
    ) -> ContainerRuntimeResult<Option<RuntimeContainerInfo>> {
        Ok(None)
    }
    async fn stop_container(&self, _: &str) -> ContainerRuntimeResult<()> {
        Err(
            container_runtime_api::ContainerRuntimeError::ConfigurationError(
                "unexpected stop".into(),
            ),
        )
    }
    async fn is_container_running(&self, _: &str) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }
    async fn list_containers(&self) -> ContainerRuntimeResult<Vec<RuntimeContainerInfo>> {
        Ok(vec![])
    }
    async fn cleanup_all(&self) -> ContainerRuntimeResult<()> {
        Ok(())
    }
    async fn health_check(&self) -> ContainerRuntimeResult<()> {
        Ok(())
    }
}

#[async_trait]
impl WorkspaceRuntime for FakeRuntime {}

#[async_trait]
impl UserAppDeploymentRuntime for FakeRuntime {
    async fn list_deployments(&self) -> ContainerRuntimeResult<Vec<DeploymentStatus>> {
        Ok(vec![])
    }
}

/// 受控探针：按工作负载名给出任务状态。
struct FakeProbe {
    verdicts: Mutex<BTreeMap<String, BusyVerdict>>,
}

impl FakeProbe {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            verdicts: Mutex::new(BTreeMap::new()),
        })
    }
    fn set(&self, identifier: &str, verdict: BusyVerdict) {
        self.verdicts
            .lock()
            .unwrap()
            .insert(identifier.to_string(), verdict);
    }
}

#[async_trait]
impl TaskProbe for FakeProbe {
    async fn executions(&self, _: &str, identifier: &str) -> Result<Vec<(String, String)>, String> {
        match self.verdicts.lock().unwrap().get(identifier).cloned() {
            Some(BusyVerdict::Busy(_)) => {
                Ok(vec![(identifier.to_string(), "Processing".to_string())])
            }
            Some(BusyVerdict::Unknown(reason)) => Err(reason),
            Some(BusyVerdict::Idle) | None => Ok(vec![]),
        }
    }
    async fn project_status(&self, _: &str, _: &str) -> Result<String, String> {
        Ok("idle".to_string())
    }
}

/// 受控重启原语：记下调用，按运行时的效果改清单。
struct FakeRestarter {
    runtime: Arc<FakeRuntime>,
    calls: Mutex<Vec<String>>,
    /// 这些名字的重启调用报错。
    failures: Mutex<BTreeSet<String>>,
    /// 这些名字的重启在复核时被叫停。
    declines: Mutex<BTreeMap<String, super::review::Stale>>,
}

impl FakeRestarter {
    fn new(runtime: Arc<FakeRuntime>) -> Arc<Self> {
        Arc::new(Self {
            runtime,
            calls: Mutex::new(Vec::new()),
            failures: Mutex::new(BTreeSet::new()),
            declines: Mutex::new(BTreeMap::new()),
        })
    }
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    fn fail_for(&self, names: &[&str]) {
        self.failures
            .lock()
            .unwrap()
            .extend(names.iter().map(|n| (*n).to_string()));
    }
}

#[async_trait]
impl execute::Restarter for FakeRestarter {
    async fn restart_agent(
        &self,
        state: Arc<AppState>,
        planned: &plan::Entry,
        options: &plan::Options,
        probe: Arc<dyn TaskProbe>,
        request: RestartPodRequest,
    ) -> execute::AgentRestart {
        let name = planned.name().to_string();
        self.calls.lock().unwrap().push(name.clone());
        if let Some(stale) = self.declines.lock().unwrap().get(&name).cloned() {
            return execute::AgentRestart::Declined { stale };
        }
        // 和生产实现一样：复核在独占准入之下做。
        if let Err(abort) =
            super::review::review_now(&state, planned, options, probe.as_ref()).await
        {
            return match abort {
                super::review::Abort::Restart(error) => {
                    execute::AgentRestart::Attempted(Err(error))
                }
                super::review::Abort::Declined { stale } => {
                    execute::AgentRestart::Declined { stale }
                }
            };
        }
        if self.failures.lock().unwrap().contains(&name) {
            return execute::AgentRestart::Attempted(Err(AppError::internal_server_error(
                "controlled restart failure",
            )));
        }
        drop(request);
        self.runtime.apply(&name);
        execute::AgentRestart::Attempted(Ok(Box::new(restarted_response())))
    }

    async fn restart_app(
        &self,
        state: Arc<AppState>,
        planned: &plan::Entry,
        options: &plan::Options,
        probe: Arc<dyn TaskProbe>,
        scope: UserAppOperationScope,
    ) -> execute::AppRestart {
        let name = planned.name().to_string();
        self.calls.lock().unwrap().push(format!("{scope:?}:{name}"));
        if let Err(abort) =
            super::review::review_now(&state, planned, options, probe.as_ref()).await
        {
            return match abort {
                super::review::Abort::Restart(error) => {
                    execute::AppRestart::Done(Err(error.to_string()))
                }
                super::review::Abort::Declined { stale } => execute::AppRestart::Declined { stale },
            };
        }
        if self.failures.lock().unwrap().contains(&name) {
            return execute::AppRestart::Done(Err("controlled restart failure".to_string()));
        }
        self.runtime.apply(&name);
        execute::AppRestart::Done(Ok("compute-op-1".to_string()))
    }
}

fn restarted_response() -> HttpResult<RestartPodResponse> {
    HttpResult::success(RestartPodResponse {
        was_existing: true,
        restarted: true,
        container_info: PodContainerInfo {
            container_id: "fresh-physical".into(),
            status: "Running".into(),
        },
        message: "Container restarted; workspace data preserved".into(),
    })
}

/// 内存里的操作记录，带 revision 的条件更新。
struct MemoryStore {
    records: Mutex<Vec<ReconcileOperationRecord>>,
    touches: AtomicUsize,
}

impl MemoryStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            records: Mutex::new(Vec::new()),
            touches: AtomicUsize::new(0),
        })
    }
    fn get_sync(&self, id: &str) -> Option<ReconcileOperationRecord> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.operation_id == id)
            .cloned()
    }
}

#[async_trait]
impl ReconcileOperationStore for MemoryStore {
    async fn insert(&self, record: &ReconcileOperationRecord) -> Result<(), ReconcileStoreError> {
        self.records.lock().unwrap().push(record.clone());
        Ok(())
    }
    async fn save(&self, record: &ReconcileOperationRecord) -> Result<i64, ReconcileStoreError> {
        let mut records = self.records.lock().unwrap();
        let Some(stored) = records
            .iter_mut()
            .find(|r| r.operation_id == record.operation_id)
        else {
            return Err(ReconcileStoreError::Conflict("missing".into()));
        };
        if stored.revision != record.revision {
            return Err(ReconcileStoreError::Conflict("revision".into()));
        }
        let next = record.revision + 1;
        *stored = record.clone();
        stored.revision = next;
        Ok(next)
    }
    async fn get(
        &self,
        operation_id: &str,
    ) -> Result<Option<ReconcileOperationRecord>, ReconcileStoreError> {
        Ok(self.get_sync(operation_id))
    }
    async fn running(&self) -> Result<Vec<ReconcileOperationRecord>, ReconcileStoreError> {
        Ok(self
            .records
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.status == ReconcileOperationStatus::Running)
            .cloned()
            .collect())
    }
    async fn touch(&self, operation_id: &str) -> Result<(), ReconcileStoreError> {
        self.touches.fetch_add(1, Ordering::SeqCst);
        if let Some(stored) = self
            .records
            .lock()
            .unwrap()
            .iter_mut()
            .find(|r| r.operation_id == operation_id)
            && stored.status == ReconcileOperationStatus::Running
        {
            stored.updated_at = Utc::now();
        }
        Ok(())
    }
    async fn prune(&self, older_than: DateTime<Utc>) -> Result<u64, ReconcileStoreError> {
        let mut records = self.records.lock().unwrap();
        let before = records.len();
        records.retain(|r| {
            r.status == ReconcileOperationStatus::Running || r.updated_at >= older_than
        });
        Ok((before - records.len()) as u64)
    }
}

struct Fixture {
    state: Arc<AppState>,
    runtime: Arc<FakeRuntime>,
    restarter: Arc<FakeRestarter>,
    probe: Arc<FakeProbe>,
    store: Arc<MemoryStore>,
}

impl Fixture {
    async fn new(workloads: Vec<ManagedWorkload>) -> Self {
        let support = crate::handler::userapp_agent_target::test_support::Fixture::new().await;
        let runtime = FakeRuntime::new(workloads);
        let store = MemoryStore::new();
        let mut state = (*support.state).clone();
        state.runtime = runtime.clone();
        state.reconcile_store = Some(store.clone());
        let state = Arc::new(state);
        drop(support);
        Self {
            state,
            restarter: FakeRestarter::new(runtime.clone()),
            runtime,
            probe: FakeProbe::new(),
            store,
        }
    }

    fn router(&self) -> Router {
        Router::new()
            .route("/restart-all", post(pod_restart_all))
            .route(
                "/restart-all/operations/{operation_id}",
                get(pod_restart_all_operation),
            )
            .with_state(self.state.clone())
    }

    async fn post(&self, body: Option<&str>) -> (StatusCode, serde_json::Value) {
        let request = Request::post("/restart-all");
        let request = match body {
            Some(json) => request
                .header("content-type", "application/json")
                .body(Body::from(json.to_string())),
            None => request.body(Body::empty()),
        }
        .unwrap();
        let response = self.router().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    fn options(&self, request: &RestartAllPodsRequest) -> plan::Options {
        plan::Options::from_request(request).unwrap()
    }

    /// 直接跑一次执行（不经 HTTP），返回最终记录。
    async fn run(&self, request: RestartAllPodsRequest) -> ReconcileOperationRecord {
        self.run_with_timeout(request, Duration::from_secs(5)).await
    }

    async fn run_with_timeout(
        &self,
        request: RestartAllPodsRequest,
        readiness: Duration,
    ) -> ReconcileOperationRecord {
        let options = self.options(&request);
        let probe: Arc<dyn TaskProbe> = self.probe.clone();
        let (entries, items, targets) = execute::make_plan(&self.state, &probe, &options)
            .await
            .unwrap();
        let mut record = operation::new_record(
            ReconcileOperationKind::Execute,
            serde_json::Value::Null,
            targets,
            items,
        );
        record.started_at = Some(Utc::now());
        self.store.insert(&record).await.unwrap();
        let admission = self
            .state
            .acquire_reconcile_admission()
            .await
            .expect("the admission is free");
        let ctx = execute::RunContext {
            state: self.state.clone(),
            options,
            restarter: self.restarter.clone(),
            probe: self.probe.clone(),
            store: self.store.clone(),
            entries,
            readiness_timeout: readiness,
            poll_interval: Duration::from_millis(10),
        };
        execute::execute_run(ctx, record, admission).await
    }
}

fn item<'a>(record: &'a ReconcileOperationRecord, name: &str) -> &'a ReconcileItemRecord {
    record.items.iter().find(|item| item.name == name).unwrap()
}

// ---------------------------------------------------------------------------
// 执行
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_stale_sandbox_is_restarted_and_verified() {
    let fixture = Fixture::new(vec![
        computer(USER, OLD_IMAGE, CREATED),
        computer(OTHER_USER, NEW_IMAGE, CREATED),
    ])
    .await;

    let record = fixture.run(RestartAllPodsRequest::default()).await;

    assert_eq!(record.status, ReconcileOperationStatus::Succeeded);
    let restarted = item(&record, "rcoder-computer-agent-runner-7");
    assert_eq!(restarted.outcome, ReconcileItemOutcome::Restarted);
    assert_eq!(restarted.image_before.as_deref(), Some(OLD_IMAGE));
    assert_eq!(restarted.image_after.as_deref(), Some(NEW_IMAGE));
    assert_eq!(restarted.requests_changed["memory"], "64Mi -> 1Gi");
    // 镜像一致的不动。
    assert_eq!(
        item(&record, "rcoder-computer-agent-runner-8").action,
        ReconcileAction::SkipAligned
    );
    assert_eq!(
        fixture.restarter.calls(),
        vec!["rcoder-computer-agent-runner-7".to_string()]
    );
    // 进度落了记录，并且是终态。
    let stored = fixture.store.get_sync(&record.operation_id).unwrap();
    assert_eq!(stored.status, ReconcileOperationStatus::Succeeded);
    assert!(stored.finished_at.is_some());
    assert!(record.revision > 1);
}

#[tokio::test]
async fn a_production_instance_is_restarted_through_its_own_operation() {
    let fixture = Fixture::new(vec![app(APP, RUNTIME_OLD)]).await;

    let record = fixture.run(RestartAllPodsRequest::default()).await;

    assert_eq!(record.status, ReconcileOperationStatus::Succeeded);
    assert_eq!(
        item(&record, "rcoder-app-app-9").outcome,
        ReconcileItemOutcome::Restarted
    );
    assert_eq!(
        fixture.restarter.calls(),
        vec![format!(
            "{:?}:rcoder-app-app-9",
            UserAppOperationScope::Prod
        )]
    );
}

#[tokio::test]
async fn a_busy_sandbox_is_skipped_and_retried_once_at_the_end() {
    let fixture = Fixture::new(vec![computer(USER, OLD_IMAGE, CREATED)]).await;
    fixture.probe.set(
        USER,
        BusyVerdict::Busy("agent for proj-7 is Processing".to_string()),
    );

    let record = fixture.run(RestartAllPodsRequest::default()).await;

    let skipped = item(&record, "rcoder-computer-agent-runner-7");
    assert_eq!(skipped.action, ReconcileAction::SkipBusy);
    assert_eq!(skipped.busy, Some(ReconcileBusyState::Busy));
    assert!(skipped.reason.as_deref().unwrap().contains("Processing"));
    // 本轮结束再看了一次，复核时任务还在跑，依旧不动它。
    assert_eq!(
        fixture.restarter.calls().len(),
        1,
        "re-checked once at the end"
    );
    let untouched = fixture
        .runtime
        .find("rcoder-computer-agent-runner-7")
        .unwrap();
    assert_eq!(untouched.image, OLD_IMAGE);
    assert_eq!(untouched.uid, format!("uid-{USER}"));
    assert_eq!(record.status, ReconcileOperationStatus::Succeeded);
}

#[tokio::test]
async fn an_unknown_task_state_is_skipped_not_assumed_idle() {
    let fixture = Fixture::new(vec![computer(USER, OLD_IMAGE, CREATED)]).await;
    fixture.probe.set(
        USER,
        BusyVerdict::Unknown("agent status unavailable: connection refused".to_string()),
    );

    let record = fixture.run(RestartAllPodsRequest::default()).await;

    let skipped = item(&record, "rcoder-computer-agent-runner-7");
    assert_eq!(skipped.action, ReconcileAction::SkipUnknownBusy);
    assert_eq!(skipped.busy, Some(ReconcileBusyState::Unknown));
    assert!(fixture.restarter.calls().is_empty());
}

#[tokio::test]
async fn skip_busy_off_restarts_even_when_the_agent_reports_busy() {
    let fixture = Fixture::new(vec![computer(USER, OLD_IMAGE, CREATED)]).await;
    fixture
        .probe
        .set(USER, BusyVerdict::Busy("Processing".to_string()));

    let record = fixture
        .run(RestartAllPodsRequest {
            skip_busy: false,
            ..RestartAllPodsRequest::default()
        })
        .await;

    assert_eq!(
        item(&record, "rcoder-computer-agent-runner-7").outcome,
        ReconcileItemOutcome::Restarted
    );
}

#[tokio::test]
async fn failure_stops_the_run_and_leaves_the_rest_pending() {
    let fixture = Fixture::new(vec![
        computer("7", OLD_IMAGE, "2026-09-01T00:00:00Z"),
        computer("8", OLD_IMAGE, "2026-10-01T00:00:00Z"),
        computer("9", OLD_IMAGE, "2026-11-01T00:00:00Z"),
    ])
    .await;
    fixture
        .restarter
        .fail_for(&["rcoder-computer-agent-runner-8"]);

    let record = fixture.run(RestartAllPodsRequest::default()).await;

    assert_eq!(record.status, ReconcileOperationStatus::Failed);
    assert_eq!(
        item(&record, "rcoder-computer-agent-runner-7").outcome,
        ReconcileItemOutcome::Restarted
    );
    let failed = item(&record, "rcoder-computer-agent-runner-8");
    assert_eq!(failed.outcome, ReconcileItemOutcome::Failed);
    assert!(
        failed
            .reason
            .as_deref()
            .unwrap()
            .contains("controlled restart failure")
    );
    let pending = item(&record, "rcoder-computer-agent-runner-9");
    assert_eq!(pending.outcome, ReconcileItemOutcome::Pending);
    assert!(
        !fixture
            .restarter
            .calls()
            .contains(&"rcoder-computer-agent-runner-9".to_string())
    );
}

#[tokio::test]
async fn continue_on_failure_processes_the_rest_and_still_reports_failed() {
    let fixture = Fixture::new(vec![
        computer("7", OLD_IMAGE, "2026-09-01T00:00:00Z"),
        computer("8", OLD_IMAGE, CREATED),
    ])
    .await;
    fixture
        .restarter
        .fail_for(&["rcoder-computer-agent-runner-7"]);

    let record = fixture
        .run(RestartAllPodsRequest {
            continue_on_failure: true,
            ..RestartAllPodsRequest::default()
        })
        .await;

    assert_eq!(record.status, ReconcileOperationStatus::Failed);
    assert_eq!(
        item(&record, "rcoder-computer-agent-runner-7").outcome,
        ReconcileItemOutcome::Failed
    );
    assert_eq!(
        item(&record, "rcoder-computer-agent-runner-8").outcome,
        ReconcileItemOutcome::Restarted
    );
    assert_eq!(fixture.restarter.calls().len(), 2);
}

#[tokio::test]
async fn limit_leaves_the_rest_pending_and_the_run_incomplete() {
    let fixture = Fixture::new(vec![
        computer("7", OLD_IMAGE, "2026-09-01T00:00:00Z"),
        computer("8", OLD_IMAGE, CREATED),
    ])
    .await;

    let record = fixture
        .run(RestartAllPodsRequest {
            limit: 1,
            ..RestartAllPodsRequest::default()
        })
        .await;

    assert_eq!(record.status, ReconcileOperationStatus::Incomplete);
    assert_eq!(
        item(&record, "rcoder-computer-agent-runner-7").outcome,
        ReconcileItemOutcome::Restarted
    );
    assert_eq!(
        item(&record, "rcoder-computer-agent-runner-8").outcome,
        ReconcileItemOutcome::Pending
    );
    assert_eq!(fixture.restarter.calls().len(), 1);
}

#[tokio::test]
async fn a_restart_that_leaves_the_image_behind_or_breaks_the_guarantees_fails() {
    // 重启后镜像还是旧的。
    let fixture = Fixture::new(vec![computer(USER, OLD_IMAGE, CREATED)]).await;
    *fixture.runtime.effect.lock().unwrap() = RestartEffect::StillDrifted;
    let record = fixture.run(RestartAllPodsRequest::default()).await;
    let failed = item(&record, "rcoder-computer-agent-runner-7");
    assert_eq!(failed.outcome, ReconcileItemOutcome::Failed);
    assert!(
        failed
            .reason
            .as_deref()
            .unwrap()
            .contains("still needs reconcile"),
        "{}",
        failed.reason.clone().unwrap()
    );

    // limits 变了。
    let fixture = Fixture::new(vec![computer(USER, OLD_IMAGE, CREATED)]).await;
    *fixture.runtime.effect.lock().unwrap() = RestartEffect::LimitsChanged;
    let record = fixture.run(RestartAllPodsRequest::default()).await;
    assert!(
        item(&record, "rcoder-computer-agent-runner-7")
            .reason
            .as_deref()
            .unwrap()
            .contains("limits changed")
    );

    // 数据卷换了。
    let fixture = Fixture::new(vec![computer(USER, OLD_IMAGE, CREATED)]).await;
    *fixture.runtime.effect.lock().unwrap() = RestartEffect::VolumeChanged;
    let record = fixture.run(RestartAllPodsRequest::default()).await;
    assert_eq!(record.status, ReconcileOperationStatus::Failed);
    assert!(
        item(&record, "rcoder-computer-agent-runner-7")
            .reason
            .as_deref()
            .unwrap()
            .contains("data volume")
    );

    // 超过就绪时限。
    let fixture = Fixture::new(vec![computer(USER, OLD_IMAGE, CREATED)]).await;
    fixture
        .runtime
        .ready_after_restart
        .store(false, Ordering::SeqCst);
    let record = fixture
        .run_with_timeout(RestartAllPodsRequest::default(), Duration::from_millis(30))
        .await;
    assert_eq!(record.status, ReconcileOperationStatus::Failed);
    assert!(
        item(&record, "rcoder-computer-agent-runner-7")
            .reason
            .as_deref()
            .unwrap()
            .contains("not ready within")
    );
}

#[tokio::test]
async fn a_sandbox_recreated_after_the_plan_is_left_alone() {
    let fixture = Fixture::new(vec![computer(USER, OLD_IMAGE, CREATED)]).await;
    fixture.restarter.declines.lock().unwrap().insert(
        "rcoder-computer-agent-runner-7".to_string(),
        super::review::Stale::Recreated,
    );

    let record = fixture.run(RestartAllPodsRequest::default()).await;

    let skipped = item(&record, "rcoder-computer-agent-runner-7");
    assert_eq!(skipped.action, ReconcileAction::SkipChanged);
    assert_eq!(skipped.outcome, ReconcileItemOutcome::Skipped);
    assert_eq!(record.status, ReconcileOperationStatus::Succeeded);
    // 第二轮只重试因任务在跑被跳过的，这个不会再碰。
    assert_eq!(fixture.restarter.calls().len(), 1);
}

#[tokio::test]
async fn include_env_drift_restarts_an_aligned_sandbox_with_hints() {
    let fixture = Fixture::new(vec![computer(USER, NEW_IMAGE, CREATED)]).await;
    fixture.runtime.env_missing.lock().unwrap().push((
        "PIP_INDEX_URL".to_string(),
        "registry.internal/simple".to_string(),
    ));

    // 默认只提示：差异列出来了，但不重启。
    let record = fixture.run(RestartAllPodsRequest::default()).await;
    let listed = item(&record, "rcoder-computer-agent-runner-7");
    assert_eq!(listed.action, ReconcileAction::SkipAligned);
    assert_eq!(listed.env_hints, vec!["missing PIP_INDEX_URL".to_string()]);

    let record = fixture
        .run(RestartAllPodsRequest {
            include_env_drift: true,
            ..RestartAllPodsRequest::default()
        })
        .await;
    let restarted = item(&record, "rcoder-computer-agent-runner-7");
    assert_eq!(
        restarted.outcome,
        ReconcileItemOutcome::Restarted,
        "{}",
        restarted.reason.clone().unwrap_or_default()
    );
    assert!(!restarted.env_hints.is_empty());
}

#[tokio::test]
async fn a_failed_environment_comparison_is_reported_and_never_treated_as_no_drift() {
    let fixture = Fixture::new(vec![computer(USER, NEW_IMAGE, CREATED)]).await;
    fixture.runtime.env_fails.store(true, Ordering::SeqCst);

    let record = fixture
        .run(RestartAllPodsRequest {
            include_env_drift: true,
            ..RestartAllPodsRequest::default()
        })
        .await;

    // 比不了：提示里写明原因，沙箱不动，也不假装"没有差异"去重启它。
    let listed = item(&record, "rcoder-computer-agent-runner-7");
    assert_eq!(listed.action, ReconcileAction::SkipAligned);
    assert_eq!(listed.env_hints.len(), 1);
    assert!(
        listed.env_hints[0].starts_with("environment could not be compared: "),
        "{:?}",
        listed.env_hints
    );
    assert!(fixture.restarter.calls().is_empty());
}

#[tokio::test]
async fn a_failure_stays_visible_even_when_the_limit_cuts_the_run_short() {
    let fixture = Fixture::new(vec![
        computer("7", OLD_IMAGE, "2026-09-01T00:00:00Z"),
        computer("8", OLD_IMAGE, "2026-10-01T00:00:00Z"),
        computer("9", OLD_IMAGE, CREATED),
    ])
    .await;
    fixture
        .restarter
        .fail_for(&["rcoder-computer-agent-runner-7"]);

    let record = fixture
        .run(RestartAllPodsRequest {
            limit: 2,
            continue_on_failure: true,
            ..RestartAllPodsRequest::default()
        })
        .await;

    // 失败比"没轮到"更需要被看到：状态是失败，汇总里待处理和失败各一。
    assert_eq!(record.status, ReconcileOperationStatus::Failed);
    assert_eq!(
        item(&record, "rcoder-computer-agent-runner-7").outcome,
        ReconcileItemOutcome::Failed
    );
    assert_eq!(
        item(&record, "rcoder-computer-agent-runner-8").outcome,
        ReconcileItemOutcome::Restarted
    );
    assert_eq!(
        item(&record, "rcoder-computer-agent-runner-9").outcome,
        ReconcileItemOutcome::Pending
    );
}

#[tokio::test]
async fn a_rollout_that_has_not_finished_is_left_alone() {
    // 副本都就绪了，但还有一个按旧模板跑：这时重启会打断一次进行中的滚动，不动它。
    let mut lagging = computer("7", OLD_IMAGE, CREATED);
    lagging.replicas = 2;
    lagging.ready_replicas = 2;
    lagging.updated_replicas = Some(1);
    let fixture = Fixture::new(vec![lagging]).await;

    let record = fixture.run(RestartAllPodsRequest::default()).await;

    let skipped = item(&record, "rcoder-computer-agent-runner-7");
    assert_eq!(skipped.action, ReconcileAction::SkipNotReady);
    assert!(!skipped.ready);
    assert!(
        skipped
            .reason
            .as_deref()
            .unwrap()
            .contains("current template"),
        "{}",
        skipped.reason.clone().unwrap_or_default()
    );
    assert!(fixture.restarter.calls().is_empty());
}

#[tokio::test]
async fn every_candidate_gets_its_task_state_probed() {
    let users: Vec<String> = (100..140).map(|n| n.to_string()).collect();
    let fixture = Fixture::new(
        users
            .iter()
            .map(|user| computer(user, OLD_IMAGE, CREATED))
            .collect(),
    )
    .await;

    let (status, body) = fixture.post(None).await;

    assert_eq!(status, StatusCode::OK);
    let items = body["data"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 40);
    assert!(
        items.iter().all(|item| item["busy"] == "unknown"),
        "the production probe cannot reach these agents; every one of them is reported, none is assumed idle"
    );
}

#[tokio::test]
async fn dropping_the_heartbeat_guard_stops_the_heartbeat() {
    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let dropped = Arc::new(AtomicBool::new(false));
    // 标志在 async 块外面构造、被 future 持有：future 没被轮询就被丢弃时，它照样会 drop。
    let flag = DropFlag(dropped.clone());
    let handle = tokio::spawn(async move {
        let _flag = flag;
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });

    drop(execute::Heartbeat(handle));

    // 中止要等运行时处理一次；给它一个上限，不靠固定的睡眠。
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !dropped.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        dropped.load(Ordering::SeqCst),
        "the heartbeat task is aborted when its guard is dropped"
    );
}

// ---------------------------------------------------------------------------
// 接口
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dry_run_returns_the_plan_and_never_restarts() {
    let fixture = Fixture::new(vec![computer(USER, OLD_IMAGE, CREATED)]).await;

    let (status, body) = fixture.post(None).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["mode"], "dry_run");
    // 接口走生产探针，夹具里没有 agent 在应答：任务状态如实报判断不了，不排进追平。
    assert_eq!(body["data"]["items"][0]["action"], "skip_unknown_busy");
    assert_eq!(body["data"]["items"][0]["outcome"], "skipped");
    assert_eq!(body["data"]["items"][0]["busy"], "unknown");
    assert_eq!(body["data"]["summary"]["stale"], 1);
    assert!(fixture.restarter.calls().is_empty());
    let operation_id = body["data"]["operation_id"].as_str().unwrap().to_string();
    let stored = fixture.store.get_sync(&operation_id).unwrap();
    assert_eq!(stored.kind, ReconcileOperationKind::DryRun);
    assert_eq!(stored.status, ReconcileOperationStatus::Planned);
}

#[tokio::test]
async fn execute_is_accepted_with_an_operation_id_and_runs_detached() {
    let fixture = Fixture::new(vec![computer(USER, OLD_IMAGE, CREATED)]).await;

    let (status, body) = fixture.post(Some(r#"{"dry_run": false}"#)).await;

    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let operation_id = body["data"]["operation_id"].as_str().unwrap().to_string();
    assert_eq!(
        body["data"]["status_url"].as_str().unwrap(),
        format!("/computer/pod/restart-all/operations/{operation_id}")
    );
    // 执行脱离请求运行：等它收敛。
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let stored = fixture.store.get_sync(&operation_id).unwrap();
        if stored.status != ReconcileOperationStatus::Running {
            assert_eq!(stored.status, ReconcileOperationStatus::Succeeded);
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the run did not finish"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn the_operation_is_readable_by_id_and_a_stale_runner_reports_interrupted() {
    let fixture = Fixture::new(vec![]).await;
    let mut record = operation::new_record(
        ReconcileOperationKind::Execute,
        serde_json::Value::Null,
        BTreeMap::new(),
        vec![],
    );
    record.status = ReconcileOperationStatus::Running;
    record.updated_at = Utc::now() - chrono::Duration::seconds(600);
    fixture.store.insert(&record).await.unwrap();

    let response = fixture
        .router()
        .oneshot(
            Request::get(format!("/restart-all/operations/{}", record.operation_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["data"]["status"], "interrupted");
    assert_eq!(body["data"]["recorded_status"], "running");
    assert_eq!(body["data"]["stale_running"], true);

    // 新鲜的 running 记录照常报 running。
    let mut fresh = fixture.store.get_sync(&record.operation_id).unwrap();
    fresh.updated_at = Utc::now();
    fixture.store.save(&fresh).await.unwrap();
    let response = fixture
        .router()
        .oneshot(
            Request::get(format!("/restart-all/operations/{}", record.operation_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["data"]["status"], "running");

    // 不存在的 ID。
    let response = fixture
        .router()
        .oneshot(
            Request::get("/restart-all/operations/nope")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_second_execution_while_one_is_running_is_rejected_with_its_id() {
    let fixture = Fixture::new(vec![]).await;
    let mut record = operation::new_record(
        ReconcileOperationKind::Execute,
        serde_json::Value::Null,
        BTreeMap::new(),
        vec![],
    );
    record.status = ReconcileOperationStatus::Running;
    fixture.store.insert(&record).await.unwrap();
    // 持有互斥准入，模拟另一次执行正在进行。
    let _held = fixture
        .state
        .acquire_reconcile_admission()
        .await
        .expect("free");

    let (status, body) = fixture.post(Some(r#"{"dry_run": false}"#)).await;

    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains(&record.operation_id),
        "{body}"
    );
}

#[tokio::test]
async fn an_unavailable_admission_without_a_runner_is_reported_as_unavailable() {
    let fixture = Fixture::new(vec![]).await;
    // 锁被别人拿着，但没有还在刷新的 running 记录：这是准入自己出了问题，不是有人在跑。
    let _held = fixture
        .state
        .acquire_reconcile_admission()
        .await
        .expect("free");

    let (status, body) = fixture.post(Some(r#"{"dry_run": false}"#)).await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(
        body["error_detail"]["stage"].as_str().unwrap() == "pod.restart_all.admission"
            || body["message"].as_str().unwrap().contains("admission"),
        "{body}"
    );
}

#[tokio::test]
async fn a_leftover_running_record_is_interrupted_when_the_lock_is_free() {
    let fixture = Fixture::new(vec![]).await;
    let mut record = operation::new_record(
        ReconcileOperationKind::Execute,
        serde_json::Value::Null,
        BTreeMap::new(),
        vec![],
    );
    record.status = ReconcileOperationStatus::Running;
    record.updated_at = Utc::now() - chrono::Duration::seconds(600);
    fixture.store.insert(&record).await.unwrap();

    let (status, _) = fixture.post(Some(r#"{"dry_run": false}"#)).await;

    assert_eq!(status, StatusCode::ACCEPTED);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if fixture.store.get_sync(&record.operation_id).unwrap().status
            == ReconcileOperationStatus::Interrupted
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the stale record was not interrupted"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn without_the_record_store_or_with_an_unsupported_runtime_the_call_is_refused() {
    let fixture = Fixture::new(vec![computer(USER, OLD_IMAGE, CREATED)]).await;
    let mut state = (*fixture.state).clone();
    state.reconcile_store = None;
    let router = Router::new()
        .route("/restart-all", post(pod_restart_all))
        .with_state(Arc::new(state));
    let response = router
        .oneshot(Request::post("/restart-all").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    // 默认实现（测试替身）的清单不受支持；两种真实运行时都实现了它。
    struct Unsupported;
    #[async_trait]
    impl AgentContainerRuntime for Unsupported {
        async fn create_container(
            &self,
            _: ContainerCreateParams,
        ) -> ContainerRuntimeResult<ContainerBasicInfo> {
            unreachable!()
        }
        async fn get_container_info(
            &self,
            _: &str,
        ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
            unreachable!()
        }
        async fn find_container(
            &self,
            _: &str,
            _: &ServiceType,
        ) -> ContainerRuntimeResult<Option<RuntimeContainerInfo>> {
            unreachable!()
        }
        async fn stop_container(&self, _: &str) -> ContainerRuntimeResult<()> {
            unreachable!()
        }
        async fn is_container_running(&self, _: &str) -> ContainerRuntimeResult<bool> {
            unreachable!()
        }
        async fn list_containers(&self) -> ContainerRuntimeResult<Vec<RuntimeContainerInfo>> {
            unreachable!()
        }
        async fn cleanup_all(&self) -> ContainerRuntimeResult<()> {
            unreachable!()
        }
        async fn health_check(&self) -> ContainerRuntimeResult<()> {
            unreachable!()
        }
    }
    #[async_trait]
    impl WorkspaceRuntime for Unsupported {}
    #[async_trait]
    impl UserAppDeploymentRuntime for Unsupported {
        async fn list_deployments(&self) -> ContainerRuntimeResult<Vec<DeploymentStatus>> {
            Ok(vec![])
        }
    }
    let mut state = (*fixture.state).clone();
    state.runtime = Arc::new(Unsupported);
    let router = Router::new()
        .route("/restart-all", post(pod_restart_all))
        .with_state(Arc::new(state));
    let response = router
        .oneshot(Request::post("/restart-all").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn invalid_parameters_are_rejected_before_any_change() {
    let fixture = Fixture::new(vec![computer(USER, OLD_IMAGE, CREATED)]).await;

    let (status, _) = fixture.post(Some(r#"{"identifiers": "  "}"#)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = fixture
        .post(Some(r#"{"service_types": "no-such-type"}"#))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = fixture.post(Some(r#"{"identifier": "7"}"#)).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a misspelled filter is not silently dropped"
    );
    let (status, _) = fixture.post(Some(r#"{"dry_run": 0.5}"#)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(fixture.store.records.lock().unwrap().is_empty());
    assert_eq!(
        fixture.runtime.listings.load(Ordering::SeqCst),
        0,
        "rejected before reading the inventory"
    );
}

#[tokio::test]
async fn an_unreachable_agent_is_reported_as_unknown_in_the_dry_run() {
    // 接口走生产探针：沙箱里的 agent 连不上，任务状态如实报判断不了，不猜成空闲。
    let fixture = Fixture::new(vec![computer(USER, OLD_IMAGE, CREATED)]).await;

    let (status, body) = fixture.post(None).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["items"][0]["action"], "skip_unknown_busy");
    assert_eq!(body["data"]["items"][0]["busy"], "unknown");
    assert!(
        body["data"]["items"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("agent status unavailable"),
        "{}",
        body["data"]["items"][0]["reason"]
    );
}

// ---------------------------------------------------------------------------
// Docker Compose：沙箱是 rcoder 直接创建的容器
// ---------------------------------------------------------------------------

#[test]
fn docker_containers_rank_with_the_agent_sandboxes_and_carry_their_mounts() {
    let mut sorted = vec![
        plan::classify(docker_app(APP, RUNTIME_OLD), Vec::new()),
        plan::classify(
            docker_computer(USER, OLD_IMAGE, "2026-10-01T00:00:00Z"),
            Vec::new(),
        ),
        plan::classify(
            computer(OTHER_USER, OLD_IMAGE, "2026-09-01T00:00:00Z"),
            Vec::new(),
        ),
    ];
    plan::sort_entries(&mut sorted);

    let items = plan::plan(
        &sorted,
        &options(&RestartAllPodsRequest::default()),
        &BTreeMap::new(),
        chrono::Duration::seconds(0),
        Utc::now(),
    );

    // Docker 容器和 K8s 的 StatefulSet 是同一档 agent 沙箱，按创建时间排；生产实例最后。
    let names: Vec<&str> = items.iter().map(|item| item.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "rcoder-computer-agent-runner-8",
            "computer-agent-runner-7",
            "rcoder-app-app-9",
        ]
    );
    let docker = &items[1];
    assert_eq!(
        (
            docker.kind.as_str(),
            docker.claim.as_ref(),
            docker.sub_paths.len()
        ),
        ("container", None, 0)
    );
    assert_eq!(
        docker.mounts,
        vec![
            "bind:/host/computer-project-workspace/7 -> /home/user".to_string(),
            "bind:/host/wallpaper -> /app/assets".to_string(),
        ]
    );
    // K8s 的条目照旧带 claim、不带挂载清单。
    let kubernetes = &items[0];
    assert_eq!(kubernetes.kind, "statefulset");
    assert_eq!(
        kubernetes.claim.as_deref(),
        Some("rcoder-computer-agent-runner-8-workspace")
    );
    assert!(kubernetes.mounts.is_empty());
    // 只有核对过的数据挂载进记录：每次重建都换新目录的日志挂载不算。
    let mut logging = docker_computer(USER, OLD_IMAGE, CREATED);
    logging.mounts.push(VolumeMount {
        kind: "bind".into(),
        name: String::new(),
        source: "/host/logs/container/7-20261101".into(),
        destination: "/app/container-logs".into(),
        read_write: true,
        log_directory: true,
    });
    let record = plan::item(
        &plan::classify(logging, Vec::new()),
        ReconcileAction::Reconcile,
        None,
    );
    assert_eq!(record.mounts.len(), 2);
}

#[test]
fn a_stopped_or_not_ready_docker_container_is_left_alone_with_a_reason() {
    let now = Utc::now();
    let mut exited = docker_computer(USER, OLD_IMAGE, CREATED);
    exited.replicas = 0;
    exited.ready_replicas = 0;
    exited.updated_replicas = Some(0);
    let mut paused = docker_computer(OTHER_USER, OLD_IMAGE, CREATED);
    paused.ready_replicas = 0;
    let mut sorted = vec![
        plan::classify(exited, Vec::new()),
        plan::classify(paused, Vec::new()),
    ];
    plan::sort_entries(&mut sorted);

    let items = plan::plan(
        &sorted,
        &options(&RestartAllPodsRequest::default()),
        &BTreeMap::new(),
        chrono::Duration::seconds(0),
        now,
    );

    let stopped = &items[0];
    assert_eq!(stopped.state, ReconcileWorkloadState::StaleStopped);
    assert_eq!(stopped.action, ReconcileAction::SkipStopped);
    assert_eq!(stopped.reason.as_deref(), Some(plan::NOT_RUNNING_REASON));
    assert!(!stopped.ready);
    let not_ready = &items[1];
    assert_eq!(not_ready.action, ReconcileAction::SkipNotReady);
    assert_eq!(
        not_ready.reason.as_deref(),
        Some(
            "the container is running but not ready (paused, restarting or failing its health check)"
        )
    );
}

#[tokio::test]
async fn a_docker_container_is_rebuilt_on_the_same_mounts_without_looking_up_a_pvc() {
    let fixture = Fixture::new(vec![
        docker_computer(USER, OLD_IMAGE, CREATED),
        docker_app(APP, RUNTIME_OLD),
    ])
    .await;

    let record = fixture.run(RestartAllPodsRequest::default()).await;

    assert_eq!(record.status, ReconcileOperationStatus::Succeeded);
    let restarted = item(&record, "computer-agent-runner-7");
    assert_eq!(restarted.outcome, ReconcileItemOutcome::Restarted);
    assert_eq!(restarted.kind, "container");
    assert_eq!(
        (
            restarted.image_before.as_deref(),
            restarted.image_after.as_deref()
        ),
        (Some(OLD_IMAGE), Some(NEW_IMAGE))
    );
    assert_eq!(
        restarted.requests_changed.len(),
        0,
        "Docker has no requests"
    );
    let after = fixture.runtime.find("computer-agent-runner-7").unwrap();
    // 物理身份换了（新容器），数据挂载逐项不变。
    assert_eq!(after.uid, "container-7-after");
    assert_eq!(
        after.mounts,
        docker_computer(USER, NEW_IMAGE, CREATED).mounts
    );
    // 生产实例同样按容器走它自己的重启操作。
    assert_eq!(
        item(&record, "rcoder-app-app-9").outcome,
        ReconcileItemOutcome::Restarted
    );
    assert_eq!(fixture.restarter.calls().len(), 2);
    // Docker 容器没有 PVC：一次身份查询都不该有。
    assert_eq!(fixture.runtime.volume_lookups.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_docker_container_rebuilt_on_different_mounts_fails_verification() {
    let fixture = Fixture::new(vec![docker_computer(USER, OLD_IMAGE, CREATED)]).await;
    *fixture.runtime.effect.lock().unwrap() = RestartEffect::MountsChanged;

    let record = fixture.run(RestartAllPodsRequest::default()).await;

    assert_eq!(record.status, ReconcileOperationStatus::Failed);
    let failed = item(&record, "computer-agent-runner-7");
    assert_eq!(failed.outcome, ReconcileItemOutcome::Failed);
    let reason = failed.reason.clone().unwrap();
    assert!(reason.contains("data mounts changed"), "{reason}");
    assert!(
        reason.contains("/host/computer-project-workspace/7 -> /home/user"),
        "{reason}"
    );
    assert!(
        reason.contains("/host/computer-project-workspace/7-replacement -> /home/user"),
        "{reason}"
    );
}

#[tokio::test]
async fn a_docker_container_with_an_anonymous_volume_is_left_alone() {
    let mut with_volume = docker_computer(USER, OLD_IMAGE, CREATED);
    with_volume.mounts.push(VolumeMount {
        kind: "volume".into(),
        name: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
        source: "/var/lib/docker/volumes/0123456789abcdef/_data".into(),
        destination: "/data".into(),
        read_write: true,
        log_directory: false,
    });
    let fixture = Fixture::new(vec![with_volume]).await;

    let record = fixture.run(RestartAllPodsRequest::default()).await;

    // 重建会换一个新的空卷：不重启，原因写明是哪个挂载。
    let skipped = item(&record, "computer-agent-runner-7");
    assert_eq!(skipped.action, ReconcileAction::SkipAnonymousVolume);
    assert_eq!(skipped.outcome, ReconcileItemOutcome::Skipped);
    let reason = skipped.reason.clone().unwrap();
    assert!(reason.contains("/data"), "{reason}");
    assert!(reason.contains("anonymous volume"), "{reason}");
    assert!(fixture.restarter.calls().is_empty());
    assert_eq!(record.status, ReconcileOperationStatus::Succeeded);
    assert_eq!(
        fixture.runtime.find("computer-agent-runner-7").unwrap().uid,
        format!("container-{USER}")
    );
}

#[tokio::test]
async fn a_docker_agent_must_answer_after_the_restart() {
    let fixture = Fixture::new(vec![docker_computer(USER, OLD_IMAGE, CREATED)]).await;
    // 点名重启：不查任务状态。重启之后 agent 一直不应答，就绪判定不能只看容器在跑。
    fixture
        .probe
        .set(USER, BusyVerdict::Unknown("connection refused".to_string()));

    let record = fixture
        .run_with_timeout(
            RestartAllPodsRequest {
                skip_busy: false,
                ..RestartAllPodsRequest::default()
            },
            Duration::from_millis(60),
        )
        .await;

    assert_eq!(record.status, ReconcileOperationStatus::Failed);
    let reason = item(&record, "computer-agent-runner-7")
        .reason
        .clone()
        .unwrap();
    assert!(reason.contains("the agent did not answer"), "{reason}");
    assert!(reason.contains("connection refused"), "{reason}");
}

#[tokio::test]
async fn a_docker_production_instance_needs_no_agent_answer() {
    let fixture = Fixture::new(vec![docker_app(APP, RUNTIME_OLD)]).await;
    // 生产实例没有 agent 可问：即便探针对谁都不应答，它也按自己的重启操作收场。
    fixture
        .probe
        .set(APP, BusyVerdict::Unknown("connection refused".to_string()));

    let record = fixture
        .run_with_timeout(
            RestartAllPodsRequest {
                skip_busy: false,
                ..RestartAllPodsRequest::default()
            },
            Duration::from_millis(60),
        )
        .await;

    assert_eq!(record.status, ReconcileOperationStatus::Succeeded);
    assert_eq!(
        item(&record, "rcoder-app-app-9").outcome,
        ReconcileItemOutcome::Restarted
    );
}
