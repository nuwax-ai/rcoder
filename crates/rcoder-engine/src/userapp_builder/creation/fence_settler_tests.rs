// ============================================================================
// P1 围栏证据化收束测试（泛化 per-kind 谓词）
// ============================================================================

use super::*;
use crate::app_state::AppState;
use arc_swap::ArcSwap;
use container_runtime_api::{
    AgentContainerRuntime, ContainerRuntimeError, ContainerRuntimeResult, DeploymentStatus,
    UnboundBuilderCreationAuthority, UserAppDeploymentRuntime, WorkspaceRuntime,
};
use dashmap::DashMap;
use shared_types::{
    AppResourceIdentity, AppResourceKind, BuilderControlTarget, ContainerBasicInfo, ServiceType,
    UserAppAdmission, UserAppAdmissionOutcome, UserAppControlCommand, UserAppOperationKind,
};
use std::collections::HashMap;

/// validate_app_operation_receipt 的可控判定，模型各后端极性：
/// `Held` = Ok(true)（K8s 仍持有 / **Docker 孤儿 marker 的 authority 残留**）；
/// `NotHeld` = Ok(false)（K8s TTL 过期/对象缺失 / marker 已清）；
/// `TakenOver` = Err(Conflict)（K8s 被接管 / **Docker 活 flock "remains active"**）；
/// `Transport` = Err(K8sError)（查询/传输失败）。
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub(crate) enum ReceiptVerdict {
    #[default]
    NotHeld,
    Held,
    TakenOver,
    Transport,
}

/// 终态落库种子：默认围栏形态（runtime_updated + 保持已有 checkpoint），
/// 或 D2 反例的完成证据形态（compute_confirmed + 显式 checkpoint）。
struct TerminalSeed {
    state: UserAppOperationState,
    step: &'static str,
    checkpoint: Option<serde_json::Value>,
    /// 由已认领的记录构造 checkpoint（证据需引用记录的 lifecycle / executor 身份）。
    checkpoint_from: Option<fn(&UserAppOperationRecord) -> serde_json::Value>,
    error_message: Option<&'static str>,
}

impl TerminalSeed {
    fn fence(state: UserAppOperationState) -> Self {
        Self {
            state,
            step: "runtime_updated",
            checkpoint: None,
            checkpoint_from: None,
            error_message: None,
        }
    }
    fn completed_evidence(checkpoint: serde_json::Value) -> Self {
        Self {
            state: UserAppOperationState::RecoveryRequired,
            step: "compute_confirmed",
            checkpoint: Some(checkpoint),
            checkpoint_from: None,
            error_message: None,
        }
    }
}

/// 可控运行态：deployment 相位/副本 + 活代 generation + builder 观察 +
/// 物理租约 validate 判定 + 可选死亡探针覆写。
#[derive(Default)]
pub(crate) struct FenceRuntime {
    pub(crate) builder_create_calls: std::sync::atomic::AtomicUsize,
    pub(crate) expired_registered_creation_fence:
        Mutex<Option<shared_types::UserAppOperationLeaseReceipt>>,
    pub(crate) retained_creation_absent: std::sync::atomic::AtomicBool,
    pub(crate) retained_storage: Mutex<Option<shared_types::UserAppRetainedStorage>>,
    pub(crate) agent_replacement: Mutex<Option<shared_types::VerifiedAgentReplacement>>,
    pub(crate) agent_replacement_verifications: std::sync::atomic::AtomicUsize,
    pub(crate) agent_replacement_transport_fails: std::sync::atomic::AtomicBool,
    pub(crate) previous_compute_releases: std::sync::atomic::AtomicUsize,
    pub(crate) previous_compute_arguments: Mutex<
        Vec<(
            shared_types::UserAppExecutionContext,
            shared_types::UserAppExecutionContext,
            shared_types::UserAppOperationLeaseReceipt,
        )>,
    >,
    pub(crate) compute_release_succeeds: std::sync::atomic::AtomicBool,
    wake_write_version_retired: std::sync::atomic::AtomicBool,
    pub(crate) compute_stall: std::sync::atomic::AtomicBool,
    pub(crate) compute_inspection: Mutex<Option<shared_types::ComputeLeaseInspection>>,
    /// Optional actual OS lease fixture; other runtime behavior stays unchanged.
    pub(crate) physical_compute_runtime: Mutex<Option<Arc<dyn UserAppDeploymentRuntime>>>,
    pub(crate) compute_prepares: std::sync::atomic::AtomicUsize,
    pub(crate) compute_releases: std::sync::atomic::AtomicUsize,
    pub(crate) hot_observation: Mutex<Option<container_runtime_api::AppOperationLeaseObservation>>,
    pub(crate) hot_observation_replies: Mutex<
        std::collections::VecDeque<
            ContainerRuntimeResult<container_runtime_api::AppOperationLeaseObservation>,
        >,
    >,
    pub(crate) hot_target: Mutex<Option<shared_types::RuntimeConfigurationTarget>>,
    pub(crate) hot_owner: Mutex<Option<serde_json::Value>>,
    pub(crate) hot_env: Mutex<Option<shared_types::AppEnvSnapshot>>,
    pub(crate) hot_reads: std::sync::atomic::AtomicUsize,
    pub(crate) hot_writes: std::sync::atomic::AtomicUsize,
    status: Mutex<Option<Option<DeploymentStatus>>>,
    generation: Mutex<Option<String>>,
    pub(crate) builder_workload: Mutex<Option<String>>,
    /// 现场观察到的 builder Pod 身份（None = 夹具默认不报告 Pod）。
    pub(crate) builder_pod: Mutex<Option<shared_types::BuilderPodIdentity>>,
    pub(crate) receipt_verdict: Mutex<ReceiptVerdict>,
    /// app_compute_absent 探测开关，正向证实 image-roll 目标已不存在。
    pub(crate) app_target_absent: std::sync::atomic::AtomicBool,
    /// Only an explicit backend absence witness authorizes Dev convergence.
    /// The default false never turns ordinary discovery None into proof.
    pub(crate) builder_absent_proven: std::sync::atomic::AtomicBool,
    pub(crate) builder_absence_error: Mutex<Option<String>>,
    pub(crate) builder_absence_probes: std::sync::atomic::AtomicUsize,
    pub(crate) app_absence_error: Mutex<Option<String>>,
    pub(crate) app_absence_probes: std::sync::atomic::AtomicUsize,
    /// 显式 holder 死亡探针判定（模型 Docker flock 覆写）；
    /// None = 默认推导（K8s 极性）。
    pub(crate) receipt_holder_dead: Mutex<Option<bool>>,
    /// 结算对账证据旋钮：true 时 reconcile_builder_compute_start 报告运行中。
    pub(crate) builder_start_observed: std::sync::atomic::AtomicBool,
    /// 结算对账证据旋钮：true 时 prepare_builder_compute_retry 报告
    /// Ok(None)（启动已提交、只能观察——契约原文语义）。
    pub(crate) builder_retry_committed: std::sync::atomic::AtomicBool,
    /// 结算对账证据旋钮：true 时 prepare_builder_compute_retry 报告
    /// Ok(Some)（存在可重试目标——契约原文语义）；优先于 committed。
    pub(crate) builder_retry_partial: std::sync::atomic::AtomicBool,
    /// 结算对账证据旋钮：true 时 observe_builder_compute_running 报告
    /// Ok(true)（捕获控制器声明副本≥1，无需任何操作收据）。
    pub(crate) builder_running_observed: std::sync::atomic::AtomicBool,
    /// apply_builder_control 调用记录（workload uid, name, restart 标志）：
    /// 交接测试断言后继对正确 UID 的物理控制动作。
    pub(crate) builder_control_calls: Mutex<Vec<(String, String, bool)>>,
    /// 免回执的原创建运行时权威观测（陈旧 Running 对账用）；
    /// None = trait 默认 Unsupported（保守保持）。
    pub(crate) unbound_creation_authority: Mutex<Option<UnboundBuilderCreationAuthority>>,
    /// 注入免回执权威观测传输失败（fail-safe 反例）。
    pub(crate) unbound_authority_transport_fails: std::sync::atomic::AtomicBool,
    /// 注入 Vacant 交接（无物理 guard 的既有 K8s 形态）。
    pub(crate) compute_handoff_vacant: std::sync::atomic::AtomicBool,
    /// `register_absent_compute_fence` 的可控结果：可用时交出一个会记录
    /// 释放的假租约；不可用（名字又被占用、后端不支持）返回 None。
    pub(crate) compute_fence_available: std::sync::atomic::AtomicBool,
    /// 自取围栏的传输失败（未知 ≠ 缺席）。
    pub(crate) compute_fence_fails: std::sync::atomic::AtomicBool,
    pub(crate) compute_fences_registered: std::sync::atomic::AtomicUsize,
    pub(crate) compute_fence_released: Arc<std::sync::atomic::AtomicBool>,
    /// `release_app_operation_receipt` 实际收到的回执。
    pub(crate) released_receipts: Mutex<Vec<shared_types::UserAppOperationLeaseReceipt>>,
    /// 注入运行时创建取消回执（CreationCancelled）。
    pub(crate) builder_creation_cancelled: std::sync::atomic::AtomicBool,
}

/// 恢复器自取围栏的假租约：释放被记录下来，供用例断言"CAS 之后已释放"。
pub(crate) struct RegisteredFenceFixture(pub(crate) Arc<std::sync::atomic::AtomicBool>);

#[async_trait::async_trait]
impl shared_types::AppOperationLease for RegisteredFenceFixture {
    fn receipt(&self) -> Option<shared_types::UserAppOperationLeaseReceipt> {
        None
    }
    async fn release(self: Box<Self>) -> Result<(), String> {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

impl FenceRuntime {
    pub(crate) fn scenario(
        status: Option<DeploymentStatus>,
        generation: Option<&str>,
    ) -> Arc<Self> {
        Arc::new(Self {
            builder_create_calls: Default::default(),
            expired_registered_creation_fence: Default::default(),
            retained_creation_absent: Default::default(),
            retained_storage: Default::default(),
            agent_replacement: Default::default(),
            agent_replacement_verifications: Default::default(),
            agent_replacement_transport_fails: Default::default(),
            previous_compute_releases: Default::default(),
            previous_compute_arguments: Mutex::new(Vec::new()),
            compute_release_succeeds: Default::default(),
            wake_write_version_retired: Default::default(),
            compute_stall: Default::default(),
            compute_inspection: Default::default(),
            physical_compute_runtime: Default::default(),
            compute_prepares: Default::default(),
            compute_releases: Default::default(),
            hot_observation: Default::default(),
            hot_observation_replies: Default::default(),
            hot_target: Default::default(),
            hot_owner: Default::default(),
            hot_env: Default::default(),
            hot_reads: Default::default(),
            hot_writes: Default::default(),
            status: Mutex::new(Some(status)),
            generation: Mutex::new(generation.map(str::to_string)),
            builder_workload: Mutex::new(None),
            builder_pod: Mutex::new(None),
            receipt_verdict: Mutex::new(ReceiptVerdict::NotHeld),
            app_target_absent: Default::default(),
            builder_absent_proven: Default::default(),
            builder_absence_error: Default::default(),
            builder_absence_probes: Default::default(),
            app_absence_error: Default::default(),
            app_absence_probes: Default::default(),
            receipt_holder_dead: Mutex::new(None),
            builder_start_observed: Default::default(),
            builder_retry_committed: Default::default(),
            builder_retry_partial: Default::default(),
            builder_running_observed: Default::default(),
            builder_control_calls: Mutex::new(Vec::new()),
            unbound_creation_authority: Mutex::new(None),
            unbound_authority_transport_fails: Default::default(),
            compute_handoff_vacant: Default::default(),
            compute_fence_available: Default::default(),
            compute_fence_fails: Default::default(),
            compute_fences_registered: Default::default(),
            compute_fence_released: Default::default(),
            released_receipts: Mutex::new(Vec::new()),
            builder_creation_cancelled: Default::default(),
        })
    }
}

fn status_of(phase: &str, replicas: i32) -> DeploymentStatus {
    DeploymentStatus {
        app_id: "fenced".into(),
        lifecycle_id: None,
        replicas,
        ready_replicas: replicas,
        phase: phase.into(),
        message: None,
        reason: None,
        pod_ip: None,
        node: None,
        restart_count: 0,
        started_at: None,
        ports: vec![],
        resource_version: Some("9".into()),
        recycle_enabled: None,
        idle_timeout_seconds: None,
        wake_on_traffic: None,
        created_at: None,
        deployment_uid: None,
    }
}

#[async_trait::async_trait]
impl AgentContainerRuntime for FenceRuntime {
    // -- settlement-evidence knobs (deadline takeover tests) ------------------

    async fn reconcile_builder_compute_start(
        &self,
        _target: &BuilderControlTarget,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        if self
            .builder_start_observed
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(Some(ContainerBasicInfo {
                container_id: "settled-fixture-container".into(),
                container_name: "settled-fixture".into(),
                container_ip: "127.0.0.1".into(),
                internal_port: 1,
                external_port: 1,
                project_id: _target.context.app_id.clone(),
                status: "running".into(),
                created_at: chrono::Utc::now(),
                service_url: String::new(),
                workload_uid: _target.workload.as_ref().map(|w| w.uid.clone()),
            }));
        }
        Ok(None)
    }

    async fn prepare_builder_compute_retry(
        &self,
        _target: &BuilderControlTarget,
    ) -> ContainerRuntimeResult<Option<BuilderControlTarget>> {
        if self
            .builder_retry_partial
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            // 契约语义：Some = 存在可重试目标。
            return Ok(Some(_target.clone()));
        }
        if self
            .builder_retry_committed
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            // 契约语义：None = 原启动已提交、只能继续观察。
            return Ok(None);
        }
        Err(ContainerRuntimeError::ConfigurationError(
            "Conditional builder retry is unsupported".into(),
        ))
    }

    async fn observe_builder_compute_running(
        &self,
        _target: &BuilderControlTarget,
    ) -> ContainerRuntimeResult<bool> {
        Ok(self
            .builder_running_observed
            .load(std::sync::atomic::Ordering::SeqCst))
    }

    async fn apply_builder_control(
        &self,
        target: &BuilderControlTarget,
        restart: bool,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        // Record the physical control action against the captured workload
        // identity: handoff tests assert the successor acts on the residue's
        // EXACT uid, never a fabricated controller.
        if let Some(workload) = target.workload.as_ref() {
            self.builder_control_calls.lock().expect("lock").push((
                workload.uid.clone(),
                workload.name.clone(),
                restart,
            ));
        }
        Ok(None)
    }

    async fn observe_unbound_builder_creation_authority(
        &self,
        _context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<UnboundBuilderCreationAuthority> {
        if self
            .unbound_authority_transport_fails
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(ContainerRuntimeError::K8sError(
                "injected unbound authority observation failure".into(),
            ));
        }
        Ok(self
            .unbound_creation_authority
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(UnboundBuilderCreationAuthority::Unsupported))
    }

    async fn recover_builder_creation(
        &self,
        _context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<Option<shared_types::BuilderCreationEvidence>> {
        if self
            .builder_creation_cancelled
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(ContainerRuntimeError::CreationCancelled);
        }
        Ok(None)
    }

    async fn verify_absent_builder_recovery(
        &self,
        _context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<bool> {
        Ok(self
            .retained_creation_absent
            .load(std::sync::atomic::Ordering::SeqCst))
    }

    fn agent_workload_namespace(&self) -> String {
        "test-ns".into()
    }

    fn agent_workload_name(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<String> {
        assert_eq!(*service_type, ServiceType::UserappBuilder);
        Ok(format!("rcoder-app-builder-{identifier}"))
    }

    async fn verify_agent_replacement(
        &self,
        _params: &container_runtime_api::ContainerCreateParams,
        _previous: Option<&ContainerBasicInfo>,
        _replacement: &ContainerBasicInfo,
    ) -> ContainerRuntimeResult<shared_types::VerifiedAgentReplacement> {
        self.agent_replacement_verifications
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self
            .agent_replacement_transport_fails
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(ContainerRuntimeError::K8sError(
                "injected verification transport failure".into(),
            ));
        }
        self.agent_replacement
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| {
                ContainerRuntimeError::Conflict("injected runtime workspace owner mismatch".into())
            })
    }

    async fn create_container(
        &self,
        _params: container_runtime_api::ContainerCreateParams,
    ) -> ContainerRuntimeResult<ContainerBasicInfo> {
        self.builder_create_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(ContainerRuntimeError::ContainerNotFound("fence".into()))
    }
    async fn get_container_info(
        &self,
        _project_id: &str,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        Ok(None)
    }
    async fn find_container(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Option<container_runtime_api::RuntimeContainerInfo>> {
        Ok(None)
    }
    async fn builder_compute_absent(
        &self,
        context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<bool> {
        context
            .validate_identity(&context.app_id)
            .expect("valid captured context");
        self.builder_absence_probes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(message) = self.builder_absence_error.lock().unwrap().clone() {
            return Err(ContainerRuntimeError::K8sError(message));
        }
        Ok(self
            .builder_absent_proven
            .load(std::sync::atomic::Ordering::SeqCst))
    }
    async fn stop_container(&self, _project_id: &str) -> ContainerRuntimeResult<()> {
        Ok(())
    }
    async fn is_container_running(&self, _project_id: &str) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }
    async fn list_containers(
        &self,
    ) -> ContainerRuntimeResult<Vec<container_runtime_api::RuntimeContainerInfo>> {
        Ok(vec![])
    }
    async fn cleanup_all(&self) -> ContainerRuntimeResult<()> {
        Ok(())
    }
    async fn health_check(&self) -> ContainerRuntimeResult<()> {
        Ok(())
    }
    async fn inspect_builder_candidate(
        &self,
        _context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<BuilderControlTarget> {
        // workload=None → capture_bound_target 回落到 capture_builder_control。
        Ok(BuilderControlTarget {
            builder_startup_mode: Default::default(),
            resource_binding: None,
            context: _context.clone(),
            workload: None,
            pod: None,
            restart_image: None,
            restart_runtime_workspace: None,
        })
    }
    async fn capture_builder_control(
        &self,
        context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<BuilderControlTarget> {
        let workload = self.builder_workload.lock().expect("lock").clone();
        let pod = self.builder_pod.lock().expect("lock").clone();
        Ok(BuilderControlTarget {
            builder_startup_mode: Default::default(),
            resource_binding: None,
            context: context.clone(),
            workload: workload.map(|name| AppResourceIdentity {
                kind: AppResourceKind::StatefulSet,
                name,
                uid: "builder-uid".into(),
                resource_version: Some("3".into()),
            }),
            pod,
            restart_image: None,
            restart_runtime_workspace: None,
        })
    }
}

#[async_trait::async_trait]
impl WorkspaceRuntime for FenceRuntime {}

#[async_trait::async_trait]
impl UserAppDeploymentRuntime for FenceRuntime {
    async fn fence_app_wake_write(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<bool> {
        assert_eq!(target.resource.kind, AppResourceKind::PersistentVolumeClaim);
        assert_eq!(target.resource.uid, "workspace-uid");
        assert_eq!(target.resource.resource_version.as_deref(), Some("9"));
        Ok(self
            .wake_write_version_retired
            .load(std::sync::atomic::Ordering::SeqCst))
    }
    async fn discover_retained_app_storage(
        &self,
        _app_id: &str,
        _scope: shared_types::UserAppOperationScope,
    ) -> ContainerRuntimeResult<Option<shared_types::UserAppRetainedStorage>> {
        Ok(self.retained_storage.lock().unwrap().clone())
    }

    async fn observe_app_operation_lease(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<container_runtime_api::AppOperationLeaseObservation> {
        if let Some(reply) = self.hot_observation_replies.lock().unwrap().pop_front() {
            return reply;
        }
        Ok(self
            .hot_observation
            .lock()
            .unwrap()
            .unwrap_or(container_runtime_api::AppOperationLeaseObservation::Unconfirmed))
    }
    async fn exec_app_configuration_target(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        target: &shared_types::RuntimeConfigurationTarget,
        command: Vec<String>,
    ) -> ContainerRuntimeResult<container_runtime_api::ExecResult> {
        if self.hot_target.lock().unwrap().as_ref() != Some(target) {
            return Err(ContainerRuntimeError::Conflict(
                "Original hot target changed".into(),
            ));
        }
        assert_eq!(command.len(), 3);
        assert_eq!(&command[..2], &["sh", "-c"]);
        assert!(command[2].contains("http://127.0.0.1:3010/v1/deploy/status"));
        assert!(!command[2].contains("--data"));
        self.hot_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let reply = self.hot_owner.lock().unwrap().clone().ok_or_else(|| {
            ContainerRuntimeError::ConnectionError("Original owner read unavailable".into())
        })?;
        Ok(container_runtime_api::ExecResult {
            exit_code: 0,
            stdout: reply.to_string(),
            stderr: String::new(),
        })
    }
    async fn app_env_snapshot(
        &self,
        _app_id: &str,
    ) -> ContainerRuntimeResult<shared_types::AppEnvSnapshot> {
        self.hot_env.lock().unwrap().clone().ok_or_else(|| {
            ContainerRuntimeError::ConnectionError(
                "Original hot environment read unavailable".into(),
            )
        })
    }
    async fn update_env_configmap_if_version(
        &self,
        _app_id: &str,
        _env: &HashMap<String, String>,
        _snapshot: &shared_types::AppEnvSnapshot,
    ) -> ContainerRuntimeResult<()> {
        self.hot_writes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(ContainerRuntimeError::Conflict(
            "hot env compare-and-swap rejected".into(),
        ))
    }
    async fn discover_application_identity(
        &self,
        _: &str,
    ) -> ContainerRuntimeResult<Option<shared_types::UserAppDiscoveredIdentity>> {
        // This protocol fixture has no native metadata discovery witnesses;
        // the caller's real lifecycle store remains the existing identity.
        Ok(None)
    }
    async fn capture_app_mutation_target(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _expected_resource_version: Option<&str>,
    ) -> ContainerRuntimeResult<shared_types::UserAppMutationTarget> {
        // 与 trait 默认一致: 本 fixture 不支持 identity-bound capture。
        Err(ContainerRuntimeError::ConfigurationError(
            "Identity-bound application stop is not supported by this runtime".into(),
        ))
    }
    async fn app_compute_absent(
        &self,
        _context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<bool> {
        self.app_absence_probes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(message) = self.app_absence_error.lock().unwrap().clone() {
            return Err(ContainerRuntimeError::K8sError(message));
        }
        // 开关打开时正向证实缺席, 模拟 image-roll 目标(Deployment/容器)已被删除。
        Ok(self
            .app_target_absent
            .load(std::sync::atomic::Ordering::SeqCst))
    }
    async fn prepare_compute_operation(
        &self,
        context: &shared_types::UserAppExecutionContext,
        scope: shared_types::UserAppOperationScope,
    ) -> ContainerRuntimeResult<Box<dyn shared_types::PreparedComputeLease>> {
        self.compute_prepares
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Box::new(PreparedComputeFixture(
            shared_types::UserAppOperationLeaseReceipt::Docker {
                service_type: shared_types::compute_lease_family(scope).unwrap(),
                device: 1,
                inode: 1,
                token: context.executor_id.clone(),
            },
        )))
    }
    async fn inspect_compute_drain_lease(
        &self,
        context: &shared_types::UserAppExecutionContext,
        scope: shared_types::UserAppOperationScope,
        receipt: Option<&shared_types::UserAppOperationLeaseReceipt>,
    ) -> ContainerRuntimeResult<shared_types::ComputeLeaseInspection> {
        let physical = self.physical_compute_runtime.lock().expect("lock").clone();
        if let Some(physical) = physical {
            return physical
                .inspect_compute_drain_lease(context, scope, receipt)
                .await;
        }
        if self.compute_stall.load(std::sync::atomic::Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if *self.receipt_verdict.lock().unwrap() == ReceiptVerdict::Transport {
            return Err(ContainerRuntimeError::K8sError(
                "injected observation failure".into(),
            ));
        }
        Ok(self
            .compute_inspection
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| {
                receipt.map_or(shared_types::ComputeLeaseInspection::Absent, |r| {
                    shared_types::ComputeLeaseInspection::Releasable(r.clone())
                })
            }))
    }

    async fn prepare_compute_handoff(
        &self,
        context: &shared_types::UserAppExecutionContext,
        scope: shared_types::UserAppOperationScope,
        receipt: Option<&shared_types::UserAppOperationLeaseReceipt>,
    ) -> ContainerRuntimeResult<container_runtime_api::ComputeHandoff> {
        use container_runtime_api::ComputeHandoff;
        use shared_types::ComputeLeaseInspection;
        if self
            .compute_handoff_vacant
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(ComputeHandoff::Vacant {
                original_absent: true,
            });
        }
        let physical = self.physical_compute_runtime.lock().expect("lock").clone();
        if let Some(physical) = physical {
            return physical
                .prepare_compute_handoff(context, scope, receipt)
                .await;
        }
        match self
            .inspect_compute_drain_lease(context, scope, receipt)
            .await?
        {
            ComputeLeaseInspection::Held => Ok(ComputeHandoff::Held),
            observed @ (ComputeLeaseInspection::IdentityChanged(_)
            | ComputeLeaseInspection::PreviousOwner { .. }
            | ComputeLeaseInspection::PreviousOperation { .. }) => {
                Ok(ComputeHandoff::deferred(observed))
            }
            ComputeLeaseInspection::Discovered { receipt, attempt }
                if attempt.executor_id != context.executor_id =>
            {
                Ok(ComputeHandoff::deferred(
                    ComputeLeaseInspection::Discovered { receipt, attempt },
                ))
            }
            ComputeLeaseInspection::Absent
            | ComputeLeaseInspection::Releasable(_)
            | ComputeLeaseInspection::Discovered { .. } => Ok(ComputeHandoff::Acquired {
                guard: Box::new(
                    crate::userapp_builder::compute_drain_recovery::UnheldComputeFixture,
                ),
                original_absent: false,
            }),
        }
    }
    async fn release_app_operation_receipt(
        &self,
        context: &shared_types::UserAppExecutionContext,
        receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<()> {
        let physical = self.physical_compute_runtime.lock().expect("lock").clone();
        if let Some(physical) = physical {
            return physical
                .release_app_operation_receipt(context, receipt)
                .await;
        }
        self.compute_releases
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.released_receipts.lock().unwrap().push(receipt.clone());
        if self
            .compute_release_succeeds
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            Ok(())
        } else {
            Err(ContainerRuntimeError::K8sError(
                "injected lease release failure".into(),
            ))
        }
    }
    async fn clear_expired_registered_creation_fence(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        observed: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<bool> {
        let mut marked = self.expired_registered_creation_fence.lock().unwrap();
        if marked.as_ref() != Some(observed) {
            return Ok(false);
        }
        *marked = None;
        *self.unbound_creation_authority.lock().unwrap() =
            Some(UnboundBuilderCreationAuthority::Absent);
        Ok(true)
    }

    async fn register_absent_compute_fence(
        &self,
        context: &shared_types::UserAppExecutionContext,
        scope: shared_types::UserAppOperationScope,
    ) -> ContainerRuntimeResult<Option<Box<dyn shared_types::AppOperationLease>>> {
        assert_eq!(scope, shared_types::UserAppOperationScope::Dev);
        context
            .validate_identity("fenced")
            .expect("valid captured context");
        if self
            .compute_fence_fails
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(ContainerRuntimeError::K8sError(
                "injected fence registration failure".into(),
            ));
        }
        if !self
            .compute_fence_available
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(None);
        }
        self.compute_fences_registered
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Some(Box::new(RegisteredFenceFixture(
            self.compute_fence_released.clone(),
        ))))
    }
    async fn release_previous_compute_lease(
        &self,
        current: &shared_types::UserAppExecutionContext,
        scope: shared_types::UserAppOperationScope,
        owner: &shared_types::UserAppExecutionContext,
        receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<()> {
        assert_eq!(
            receipt.service_type(),
            &shared_types::compute_lease_family(scope).unwrap()
        );
        self.previous_compute_releases
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.previous_compute_arguments.lock().unwrap().push((
            current.clone(),
            owner.clone(),
            receipt.clone(),
        ));
        if self
            .compute_release_succeeds
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            let mut inspection = self.compute_inspection.lock().unwrap();
            let exact = match inspection.as_ref() {
                Some(shared_types::ComputeLeaseInspection::PreviousOwner {
                    owner: observed,
                    receipt: captured,
                }) => observed == owner && captured == receipt,
                Some(shared_types::ComputeLeaseInspection::PreviousOperation {
                    operation_id,
                    receipt: captured,
                }) => operation_id == &owner.operation_id && captured == receipt,
                None | Some(shared_types::ComputeLeaseInspection::Absent) => true,
                Some(
                    shared_types::ComputeLeaseInspection::Held
                    | shared_types::ComputeLeaseInspection::IdentityChanged(_)
                    | shared_types::ComputeLeaseInspection::Releasable(_)
                    | shared_types::ComputeLeaseInspection::Discovered { .. },
                ) => false,
            };
            if exact {
                // A successful exact release really removes the old mutex;
                // subsequent pre-fence observation must not see stale residue.
                *inspection = None;
                Ok(())
            } else {
                Err(ContainerRuntimeError::Conflict(
                    "previous mutex changed before release".into(),
                ))
            }
        } else {
            Err(ContainerRuntimeError::Conflict(
                "previous lease changed during conditional release".into(),
            ))
        }
    }
    async fn list_deployments(&self) -> ContainerRuntimeResult<Vec<DeploymentStatus>> {
        Ok(vec![])
    }
    async fn get_deployment_status(
        &self,
        _app_id: &str,
    ) -> ContainerRuntimeResult<Option<DeploymentStatus>> {
        Ok(self.status.lock().expect("lock").clone().flatten())
    }
    async fn get_app_container_spec(
        &self,
        _app_id: &str,
    ) -> ContainerRuntimeResult<container_runtime_api::ContainerSpecSnapshot> {
        Ok(container_runtime_api::ContainerSpecSnapshot {
            command: None,
            env: Some(HashMap::from([(
                shared_types::APP_DEPLOY_GENERATION_ID.to_string(),
                self.generation
                    .lock()
                    .expect("lock")
                    .clone()
                    .unwrap_or_else(|| "absent".into()),
            )])),
            secrets: None,
            resources: None,
            health_check: None,
            ports: None,
        })
    }

    async fn validate_app_operation_receipt(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<bool> {
        match *self.receipt_verdict.lock().expect("lock") {
            ReceiptVerdict::Held => Ok(true),
            ReceiptVerdict::NotHeld => Ok(false),
            ReceiptVerdict::TakenOver => {
                Err(ContainerRuntimeError::Conflict("mock taken over".into()))
            }
            ReceiptVerdict::Transport => Err(ContainerRuntimeError::K8sError("io".into())),
        }
    }

    async fn app_operation_receipt_holder_dead(
        &self,
        context: &shared_types::UserAppExecutionContext,
        receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<bool> {
        let physical = self.physical_compute_runtime.lock().expect("lock").clone();
        if let Some(physical) = physical {
            return physical
                .app_operation_receipt_holder_dead(context, receipt)
                .await;
        }
        if let Some(dead) = *self.receipt_holder_dead.lock().expect("lock") {
            return Ok(dead);
        }
        // None：复刻 trait 默认推导（模型 K8s 极性）。
        match self.validate_app_operation_receipt(context, receipt).await {
            Ok(held) => Ok(!held),
            Err(ContainerRuntimeError::Conflict(_)) => Ok(true),
            Err(error) => Err(error),
        }
    }
}

pub(crate) async fn fence_state(
    runtime: Arc<FenceRuntime>,
    kind: UserAppOperationKind,
    operation_id: &str,
) -> (Arc<AppState>, tempfile::TempDir) {
    fence_state_custom(runtime, kind, operation_id, None, None).await
}

/// 带围栏收束 grace 覆盖与可选租约绑定的围栏夹具（holder 死亡兜底反例用）。
pub(crate) async fn fence_state_custom(
    runtime: Arc<FenceRuntime>,
    kind: UserAppOperationKind,
    operation_id: &str,
    fence_settle_grace_secs: Option<u64>,
    bind_receipt: Option<shared_types::UserAppOperationLeaseReceipt>,
) -> (Arc<AppState>, tempfile::TempDir) {
    fence_state_with_terminal(
        runtime,
        kind,
        operation_id,
        UserAppOperationState::RecoveryRequired,
        fence_settle_grace_secs,
        bind_receipt,
    )
    .await
}

/// D2 反例夹具：StopBuilder 携带完成证据（compute_confirmed + 完成态
/// checkpoint）落 RecoveryRequired 围栏 + 可选租约绑定。
pub(crate) async fn fence_state_completed_builder(
    runtime: Arc<FenceRuntime>,
    operation_id: &str,
    bind_receipt: Option<shared_types::UserAppOperationLeaseReceipt>,
) -> (Arc<AppState>, tempfile::TempDir) {
    let checkpoint = serde_json::json!({
        "target": {"context": {"operation_id": operation_id}},
        "result": {"operation_id": operation_id},
    });
    fence_state_on_store_wrapped(
        runtime,
        UserAppOperationKind::StopBuilder,
        operation_id,
        None,
        bind_receipt,
        TerminalSeed::completed_evidence(checkpoint),
    )
    .await
}

async fn fence_state_with_terminal(
    runtime: Arc<FenceRuntime>,
    kind: UserAppOperationKind,
    operation_id: &str,
    terminal: UserAppOperationState,
    fence_settle_grace_secs: Option<u64>,
    bind_receipt: Option<shared_types::UserAppOperationLeaseReceipt>,
) -> (Arc<AppState>, tempfile::TempDir) {
    fence_state_on_store_wrapped(
        runtime,
        kind,
        operation_id,
        fence_settle_grace_secs,
        bind_receipt,
        TerminalSeed::fence(terminal),
    )
    .await
}

async fn fence_state_on_store_wrapped(
    runtime: Arc<FenceRuntime>,
    kind: UserAppOperationKind,
    operation_id: &str,
    fence_settle_grace_secs: Option<u64>,
    bind_receipt: Option<shared_types::UserAppOperationLeaseReceipt>,
    seed: TerminalSeed,
) -> (Arc<AppState>, tempfile::TempDir) {
    let metadata_dir = tempfile::tempdir().expect("metadata directory");
    let store = Arc::new(
        rcoder_storage::userapp_lifecycle::TursoUserAppStore::open_exclusive(
            &metadata_dir.path().join("userapp.turso.db"),
        )
        .await
        .expect("store"),
    );
    let (state, _keep) = fence_state_on_store(
        runtime,
        kind,
        operation_id,
        store,
        fence_settle_grace_secs,
        bind_receipt,
        seed,
    )
    .await;
    // TempDir 必须活过测试：把 _keep 换成泄露（测试进程级可接受）。
    std::mem::forget(metadata_dir);
    (state, tempfile::tempdir().expect("placeholder dir"))
}

/// PG 后端变体：store 走 Postgres（集群形态），RCODER_PG_TEST_DSN 门控。
#[cfg(feature = "rcoder-pg")]
pub(crate) async fn fence_state_pg(
    runtime: Arc<FenceRuntime>,
    kind: UserAppOperationKind,
    operation_id: &str,
    dsn: &str,
) -> (
    Arc<AppState>,
    Arc<rcoder_storage::userapp_lifecycle::TursoUserAppStore>,
) {
    let store = Arc::new(
        rcoder_storage::userapp_lifecycle::TursoUserAppStore::connect(
            &rcoder_storage::config::PostgresConfig {
                url: Some(dsn.into()),
                ..Default::default()
            },
        )
        .await
        .expect("PG store"),
    );
    fence_state_on_store(
        runtime,
        kind,
        operation_id,
        store,
        None,
        None,
        TerminalSeed::fence(UserAppOperationState::RecoveryRequired),
    )
    .await
}

async fn fence_state_on_store(
    runtime: Arc<FenceRuntime>,
    kind: UserAppOperationKind,
    operation_id: &str,
    store: Arc<rcoder_storage::userapp_lifecycle::TursoUserAppStore>,
    fence_settle_grace_secs: Option<u64>,
    bind_receipt: Option<shared_types::UserAppOperationLeaseReceipt>,
    seed: TerminalSeed,
) -> (
    Arc<AppState>,
    Arc<rcoder_storage::userapp_lifecycle::TursoUserAppStore>,
) {
    // 夹具里两类围栏共用同一覆盖值：无执行者用例同样需要可控门槛。
    let state = runtime_state_with_config(
        runtime,
        store.clone(),
        crate::config::AppConfig {
            fence_settle_grace_secs,
            unclaimed_settle_grace_secs: fence_settle_grace_secs,
            ..Default::default()
        },
        app_manager::config::AppAccessMode::Docker,
    )
    .await;
    // 构造围栏记录：admit(Pending) → advance(Running, executor) →
    // advance(RecoveryRequired, step=runtime_updated)。
    let lifecycle = store.ensure_identity("fenced").await.expect("identity");
    // 命令↔kind 严格对应（权威映射 = UserAppControlCommand::kind() 的
    // 穷尽 match）；EnsureBuilder/AdoptBuilder/AdoptApplication/HotDeploy
    // 无对应命令变体传 None。**禁止通配臂**：新增 kind 必须在此显式补
    // 映射，否则 admit 的命令↔摘要校验会拒绝（09-22 用户纪律：穷尽
    // match，`_` 会静默吞掉新增变体）。仅携带 input_digest 的命令附带
    // 执行输入。
    let input = shared_types::UserAppExecutionInput::new("{}".into());
    let digest = input.digest();
    let (command, with_input) = match kind {
        UserAppOperationKind::EnsureBuilder
        | UserAppOperationKind::AdoptBuilder
        | UserAppOperationKind::AdoptApplication
        | UserAppOperationKind::HotDeploy => (None, false),
        UserAppOperationKind::StartDeployment => (
            Some(UserAppControlCommand::Deploy {
                restart: false,
                input_digest: digest,
                serving_recovery: false,
            }),
            true,
        ),
        UserAppOperationKind::RestartDeployment => (
            Some(UserAppControlCommand::Deploy {
                restart: true,
                input_digest: digest,
                serving_recovery: false,
            }),
            true,
        ),
        UserAppOperationKind::Create => (
            Some(UserAppControlCommand::Create {
                input_digest: digest,
            }),
            true,
        ),
        UserAppOperationKind::Update => (
            Some(UserAppControlCommand::Update {
                input_digest: digest,
            }),
            true,
        ),
        UserAppOperationKind::Start => (
            Some(UserAppControlCommand::Start {
                traffic: matches!(
                    seed.step,
                    "traffic_wake_target" | shared_types::TRAFFIC_WAKE_WRITE_STEP
                ),
            }),
            false,
        ),
        UserAppOperationKind::Restart => (Some(UserAppControlCommand::Restart), false),
        UserAppOperationKind::Stop => (
            Some(UserAppControlCommand::Stop {
                wake_on_traffic: true,
            }),
            false,
        ),
        UserAppOperationKind::SetRecyclePolicy => (
            Some(UserAppControlCommand::SetRecyclePolicy {
                policy: shared_types::UserAppRuntimePolicy {
                    recycle_enabled: Some(true),
                    idle_timeout_seconds: Some(7200),
                    wake_on_traffic: Some(true),
                },
            }),
            false,
        ),
        UserAppOperationKind::DeleteCompute => (
            Some(UserAppControlCommand::DeleteResources {
                purge: false,
                expected_resource_version: None,
            }),
            false,
        ),
        UserAppOperationKind::PurgeResources => (
            Some(UserAppControlCommand::DeleteResources {
                purge: true,
                expected_resource_version: None,
            }),
            false,
        ),
        UserAppOperationKind::DeleteApplication => {
            (Some(UserAppControlCommand::DeleteApplication), false)
        }
        UserAppOperationKind::DestroyDevStorage => (
            Some(UserAppControlCommand::DestroyStorage { production: false }),
            false,
        ),
        UserAppOperationKind::DestroyProdStorage => (
            Some(UserAppControlCommand::DestroyStorage { production: true }),
            false,
        ),
        UserAppOperationKind::ClearDevStorage => (
            Some(UserAppControlCommand::ClearStorage { production: false }),
            false,
        ),
        UserAppOperationKind::ClearProdStorage => (
            Some(UserAppControlCommand::ClearStorage { production: true }),
            false,
        ),
        UserAppOperationKind::ResetDevDatabasePassword => (
            Some(UserAppControlCommand::ResetDatabasePassword {
                production: false,
                username: "app".into(),
            }),
            false,
        ),
        UserAppOperationKind::ResetProdDatabasePassword => (
            Some(UserAppControlCommand::ResetDatabasePassword {
                production: true,
                username: "app".into(),
            }),
            false,
        ),
        UserAppOperationKind::PrepareProdDatabase => {
            (Some(UserAppControlCommand::PrepareProdDatabase), false)
        }
        UserAppOperationKind::StopBuilder => (Some(UserAppControlCommand::StopBuilder), false),
        UserAppOperationKind::RestartBuilder => {
            (Some(UserAppControlCommand::RestartBuilder), false)
        }
    };
    let admitted = store
        .admit_with_input(
            &UserAppAdmission {
                app_id: "fenced".into(),
                lifecycle_id: Some(lifecycle.lifecycle_id.clone()),
                operation_id: operation_id.into(),
                request_id: Some(format!("req-{operation_id}")),
                request_fingerprint: "cd".repeat(32),
                kind,
                command,
                metadata: None,
                runtime_policy_on_success: None,
            },
            with_input.then_some(&input),
        )
        .await
        .expect("admit");
    let record = match admitted {
        UserAppAdmissionOutcome::Accepted(record) => record,
        other => panic!("unexpected admission: {other:?}"),
    };
    store
        .advance(&UserAppOperationProgress {
            app_id: record.app_id.clone(),
            lifecycle_id: record.lifecycle_id.clone(),
            operation_id: record.operation_id.clone(),
            expected_revision: record.revision,
            executor_id: "executor-fenced".into(),
            state: UserAppOperationState::Running,
            step: "claimed".into(),
            checkpoint: serde_json::Value::Null,
            error_code: None,
            error_message: None,
        })
        .await
        .expect("claim");
    if let Some(receipt) = &bind_receipt {
        store
            .bind_operation_lease(
                &shared_types::UserAppExecutionContext {
                    app_id: "fenced".into(),
                    lifecycle_id: lifecycle.lifecycle_id.clone(),
                    operation_id: operation_id.into(),
                    executor_id: "executor-fenced".into(),
                    request_fingerprint: "cd".repeat(32),
                },
                receipt,
            )
            .await
            .expect("bind lease");
    }
    let running = store
        .get_operation("fenced", operation_id)
        .await
        .expect("read")
        .expect("running record");
    let mut checkpoint = match (seed.checkpoint.clone(), seed.checkpoint_from) {
        (Some(checkpoint), _) => checkpoint,
        (None, Some(build)) => build(&running),
        (None, None) => running.checkpoint.clone(),
    };
    if seed.step == shared_types::TRAFFIC_WAKE_WRITE_STEP {
        checkpoint["target"]["context"] = serde_json::json!({
            "app_id": running.app_id,
            "lifecycle_id": running.lifecycle_id,
            "operation_id": running.operation_id,
            "executor_id": running.executor_id,
            "request_fingerprint": running.request_fingerprint,
        });
    }
    seed_terminal_fence(
        &store,
        &running,
        seed.state,
        seed.step,
        checkpoint,
        seed.error_message,
    )
    .await;
    (state, store)
}

/// 终态/围栏转移：失败与围栏保持已记录 checkpoint（domain 对删除/存储族
/// 有「必须保持证据」校验，真实执行器 fail 亦保点）；D2 反例用
/// compute_confirmed + 完成证据 checkpoint 复用同一落库路径。
async fn seed_terminal_fence(
    store: &Arc<rcoder_storage::userapp_lifecycle::TursoUserAppStore>,
    running: &UserAppOperationRecord,
    terminal: UserAppOperationState,
    step: &str,
    checkpoint: serde_json::Value,
    message: Option<&str>,
) {
    store
        .advance(&UserAppOperationProgress {
            app_id: running.app_id.clone(),
            lifecycle_id: running.lifecycle_id.clone(),
            operation_id: running.operation_id.clone(),
            expected_revision: running.revision,
            executor_id: "executor-fenced".into(),
            state: terminal,
            step: step.into(),
            checkpoint,
            error_code: Some("ERR_BACKEND_ERROR".into()),
            error_message: Some(
                message.unwrap_or("Capture explicit database target: Owned management container is not running").into(),
            ),
        })
        .await
        .expect("fence");
}

pub(crate) async fn settled(state: &Arc<AppState>, operation_id: &str) -> UserAppOperationRecord {
    state
        .userapp_store
        .get_operation("fenced", operation_id)
        .await
        .expect("read")
        .expect("record")
}

/// app 154 事故类：发布 rollout 已完成（活代=本操作、相位 Running）→
/// 围栏必须被证据化收束为 Failed（修复前永久卡死，需人工 SQL）。
#[tokio::test]
async fn unknown_wake_write_keeps_its_slot_until_the_exact_version_is_retired() {
    for step in ["traffic_wake_target", shared_types::TRAFFIC_WAKE_WRITE_STEP] {
        let id = "unknown-wake-write";
        let runtime = FenceRuntime::scenario(Some(status_of("Stopped", 0)), None);
        runtime
            .compute_release_succeeds
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let lease = shared_types::UserAppOperationLeaseReceipt::Kubernetes {
            service_type: ServiceType::Userapp,
            namespace: "test-ns".into(),
            name: "rcoder-operation-fenced".into(),
            uid: "leased-uid".into(),
            resource_version: "1".into(),
            token: "wake-worker".into(),
        };
        let (state, _dir) = fence_state_on_store_wrapped(
            runtime.clone(),
            UserAppOperationKind::Start,
            id,
            None,
            Some(lease.clone()),
            TerminalSeed {
                checkpoint_from: None,
                state: UserAppOperationState::RecoveryRequired,
                step,
                checkpoint: Some(serde_json::json!({"target": {"resource": {
                    "kind": "PersistentVolumeClaim", "name": "rcoder-app-fenced-workspace",
                    "uid": "workspace-uid", "resource_version": "9"
                }}})),
                error_message: Some("resource preparation reply was lost"),
            },
        )
        .await;
        let snapshot = settled(&state, id).await;
        assert!(snapshot.is_traffic_wake());
        assert!(
            state
                .userapp_store
                .settle_fenced_operation(
                    &snapshot,
                    &serde_json::json!({"kind":"prod_phase_definite"}),
                    "phase alone",
                )
                .await
                .is_err(),
        );
        reconcile_fenced_ensure(&state, &snapshot)
            .await
            .expect("observe");
        assert_eq!(settled(&state, id).await, snapshot);
        assert!(runtime.released_receipts.lock().expect("leases").is_empty());
        runtime
            .wake_write_version_retired
            .store(true, std::sync::atomic::Ordering::SeqCst);
        reconcile_fenced_ensure(&state, &snapshot)
            .await
            .expect("reconcile");
        let record = settled(&state, id).await;
        if step == shared_types::TRAFFIC_WAKE_WRITE_STEP {
            assert_eq!(record.state, UserAppOperationState::Failed);
            assert_eq!(
                record.checkpoint["fence_released_evidence"]["kind"],
                "captured_wake_write_fenced"
            );
            assert_eq!(
                *runtime.released_receipts.lock().expect("leases"),
                vec![lease]
            );
        } else {
            assert_eq!(record, snapshot);
            assert!(runtime.released_receipts.lock().expect("leases").is_empty());
        }
    }
}

#[tokio::test]
async fn start_deployment_fence_settles_when_rollout_completed() {
    let operation_id = "op-rollout-done";
    let runtime = FenceRuntime::scenario(Some(status_of("Running", 1)), Some(operation_id));
    let (state, _dir) =
        fence_state(runtime, UserAppOperationKind::StartDeployment, operation_id).await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_fenced_ensure(&state, &snapshot)
        .await
        .expect("settle");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, UserAppOperationState::Failed);
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["kind"],
        "rollout_completed"
    );
    assert!(
        record
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("fence released")),
        "{:?}",
        record.error_message
    );
}

/// 被后续发布取代（活代属别的操作）同样是确定性状态——与 builder 族
/// "被另一次操作 ensure" 同义，收束并留痕。
#[tokio::test]
async fn start_deployment_fence_settles_when_superseded_by_newer_generation() {
    let operation_id = "op-superseded";
    let runtime = FenceRuntime::scenario(Some(status_of("Running", 1)), Some("op-newer"));
    let (state, _dir) =
        fence_state(runtime, UserAppOperationKind::StartDeployment, operation_id).await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_fenced_ensure(&state, &snapshot)
        .await
        .expect("settle");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, UserAppOperationState::Failed);
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["kind"],
        "superseded_by_newer_generation"
    );
}

/// 运行态查不到（部署不存在）：证据不足，围栏保持。
#[tokio::test]
async fn start_deployment_fence_kept_when_deployment_absent() {
    let operation_id = "op-absent";
    let runtime = FenceRuntime::scenario(None, Some(operation_id));
    let (state, _dir) =
        fence_state(runtime, UserAppOperationKind::StartDeployment, operation_id).await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_fenced_ensure(&state, &snapshot)
        .await
        .expect("scan");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, UserAppOperationState::RecoveryRequired);
    assert!(
        record
            .checkpoint
            .get("superseded_by_live_builder")
            .is_none()
    );
}

/// 无证据谓词的 kind：即使运行态可见也保持围栏——保守面不因泛化而
/// 扩大（超龄+holder 死亡由兜底收束，见 holder_expired 系列）。
/// 注：本测试原以 Update 为靶，Step B 给 Create/Update 补谓词后按批准
/// 需求换到仍无谓词的存储族 kind（测试预期随需求偏移，语义保持）。
#[tokio::test]
async fn unsupported_kind_fence_kept_even_when_running() {
    let operation_id = "op-destroy-storage";
    let runtime = FenceRuntime::scenario(Some(status_of("Running", 1)), Some(operation_id));
    let (state, _dir) = fence_state(
        runtime,
        UserAppOperationKind::DestroyDevStorage,
        operation_id,
    )
    .await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_fenced_ensure(&state, &snapshot)
        .await
        .expect("scan");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, UserAppOperationState::RecoveryRequired);
}

/// Deployment absence alone cannot authorize retiring a deletion whose original
/// captured targets are unavailable: a detached dev/storage write may remain.
#[tokio::test]
async fn delete_compute_absence_does_not_retire_unknown_deletion() {
    let operation_id = "op-delete-absent";
    let runtime = FenceRuntime::scenario(None, None);
    let (state, _dir) =
        fence_state(runtime, UserAppOperationKind::DeleteCompute, operation_id).await;
    let snapshot = settled(&state, operation_id).await;
    let error = reconcile_fenced_ensure(&state, &snapshot)
        .await
        .expect_err("deployment absence must not retire unknown deletion writes");
    assert!(
        error
            .to_string()
            .contains("Original deletion targets are unavailable")
    );
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, UserAppOperationState::RecoveryRequired);
    assert!(record.checkpoint.get("fence_released_evidence").is_none());
}

/// Step B 反例（修复前必挂）：Create 报错且什么都没建出来 → no_trace
/// 收束（app-166 同族的 prod 面）。
#[tokio::test]
async fn create_fence_settles_no_trace_when_nothing_created() {
    let operation_id = "op-create-no-trace";
    let runtime = FenceRuntime::scenario(None, None);
    let (state, _dir) = fence_state(runtime, UserAppOperationKind::Create, operation_id).await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_fenced_ensure(&state, &snapshot)
        .await
        .expect("settle");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, UserAppOperationState::Failed);
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["kind"], "no_trace",
        "{:?}",
        record.checkpoint["fence_released_evidence"]
    );
}

/// Step B 反例（修复前必挂）：SetRecyclePolicy 的注解可读即确定状态
/// ——已达 desired 收束留痕（policy 观察值入证据）。
#[tokio::test]
async fn set_recycle_policy_fence_settles_with_observed_policy() {
    let operation_id = "op-recycle-policy";
    let mut status = status_of("Running", 1);
    status.recycle_enabled = Some(true);
    status.idle_timeout_seconds = Some(7200);
    status.wake_on_traffic = Some(true);
    let runtime = FenceRuntime::scenario(Some(status), None);
    let (state, _dir) = fence_state(
        runtime,
        UserAppOperationKind::SetRecyclePolicy,
        operation_id,
    )
    .await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_fenced_ensure(&state, &snapshot)
        .await
        .expect("settle");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, UserAppOperationState::Failed);
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["kind"], "already_at_desired",
        "{:?}",
        record.checkpoint["fence_released_evidence"]
    );
}

/// builder 族原语义不回退：存活 builder（指纹无关观察）→ 收束。
#[tokio::test]
async fn ensure_builder_fence_settles_with_live_builder() {
    let operation_id = "op-builder-live";
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.builder_workload.lock().expect("lock") = Some("rcoder-app-builder-fenced".into());
    let (state, _dir) =
        fence_state(runtime, UserAppOperationKind::EnsureBuilder, operation_id).await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_fenced_ensure(&state, &snapshot)
        .await
        .expect("settle");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, UserAppOperationState::Failed);
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["kind"],
        "live_builder"
    );
}

/// builder 缺失：保持围栏（受保护目标未证实）。
#[tokio::test]
async fn ensure_builder_fence_kept_when_builder_absent() {
    let operation_id = "op-builder-absent";
    let runtime = FenceRuntime::scenario(None, None);
    let (state, _dir) =
        fence_state(runtime, UserAppOperationKind::EnsureBuilder, operation_id).await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_fenced_ensure(&state, &snapshot)
        .await
        .expect("scan");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, UserAppOperationState::RecoveryRequired);
}

/// 判定表锁（探针化后，模型 K8s 极性的默认推导）：非持有（Ok(false)）
/// 与被接管（Err(Conflict)）都是 holder 死亡证明；传输失败保守保持围栏。
#[tokio::test]
async fn not_held_and_taken_over_settle_via_default_derivation() {
    for (verdict, operation_id) in [
        (ReceiptVerdict::NotHeld, "op-expired-lease"),
        (ReceiptVerdict::TakenOver, "op-taken-over-lease"),
    ] {
        let runtime = FenceRuntime::scenario(None, None);
        *runtime.receipt_verdict.lock().expect("lock") = verdict;
        let receipt = shared_types::UserAppOperationLeaseReceipt::Kubernetes {
            service_type: ServiceType::UserappBuilder,
            namespace: "test-ns".into(),
            name: format!("rcoder-operation-builder-{operation_id}"),
            uid: "lease-uid".into(),
            resource_version: "1".into(),
            token: "lease-token".into(),
        };
        let (state, _dir) = fence_state_custom(
            runtime,
            UserAppOperationKind::EnsureBuilder,
            operation_id,
            Some(0),
            Some(receipt),
        )
        .await;
        let snapshot = settled(&state, operation_id).await;
        reconcile_fenced_ensure(&state, &snapshot)
            .await
            .expect("settle");
        let record = settled(&state, operation_id).await;
        assert_eq!(
            record.state,
            UserAppOperationState::Failed,
            "默认推导必须把 {verdict:?} 判为 holder 已死"
        );
        assert_eq!(
            record.checkpoint["fence_released_evidence"]["kind"],
            "holder_expired"
        );
    }
}

/// 探针传输失败（fail-safe）：保守保持围栏，绝不凭查询失败判死。
#[tokio::test]
async fn holder_death_probe_failure_keeps_fence() {
    let operation_id = "op-probe-transport";
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.receipt_verdict.lock().expect("lock") = ReceiptVerdict::Transport;
    let receipt = shared_types::UserAppOperationLeaseReceipt::Kubernetes {
        service_type: ServiceType::UserappBuilder,
        namespace: "test-ns".into(),
        name: format!("rcoder-operation-builder-{operation_id}"),
        uid: "lease-uid".into(),
        resource_version: "1".into(),
        token: "lease-token".into(),
    };
    let (state, _dir) = fence_state_custom(
        runtime,
        UserAppOperationKind::EnsureBuilder,
        operation_id,
        Some(0),
        Some(receipt),
    )
    .await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_fenced_ensure(&state, &snapshot)
        .await
        .expect("scan");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, UserAppOperationState::RecoveryRequired);
}

/// D1 反例之一（修复前必挂）：Docker flock 极性——validate 对孤儿
/// marker 返回 Ok(true)（authority 残留），旧推导把它判成「仍持有」
/// → 兜底死代码、Compose 上围栏永久保持。修复后走死亡探针
/// （flock 已被内核释放=已死），超龄围栏必须收束。
#[tokio::test]
async fn docker_orphan_marker_binding_settles_via_death_probe() {
    let operation_id = "op-docker-orphan";
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.receipt_verdict.lock().expect("lock") = ReceiptVerdict::Held;
    *runtime.receipt_holder_dead.lock().expect("lock") = Some(true);
    let receipt = shared_types::UserAppOperationLeaseReceipt::Docker {
        service_type: ServiceType::UserappBuilder,
        device: 1,
        inode: 2,
        token: "orphan-token".into(),
    };
    let (state, _dir) = fence_state_custom(
        runtime,
        UserAppOperationKind::EnsureBuilder,
        operation_id,
        Some(0),
        Some(receipt),
    )
    .await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_fenced_ensure(&state, &snapshot)
        .await
        .expect("settle");
    let record = settled(&state, operation_id).await;
    assert_eq!(
        record.state,
        UserAppOperationState::Failed,
        "孤儿 marker 不是活性证明，探针判死必须收束"
    );
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["kind"],
        "holder_expired"
    );
}

/// D1 反例之二（修复前必挂，危险面）：Docker 活 flock——validate 返回
/// Err(Conflict)（"remains active"），旧推导把 Conflict 一律当死亡证明
/// → 会从**活持有者**手里收束围栏。修复后探针（flock 被持有=未死）
/// 必须保持围栏。
#[tokio::test]
async fn docker_live_flock_binding_keeps_fence_under_probe() {
    let operation_id = "op-docker-live-flock";
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.receipt_verdict.lock().expect("lock") = ReceiptVerdict::TakenOver;
    *runtime.receipt_holder_dead.lock().expect("lock") = Some(false);
    let receipt = shared_types::UserAppOperationLeaseReceipt::Docker {
        service_type: ServiceType::UserappBuilder,
        device: 1,
        inode: 2,
        token: "live-token".into(),
    };
    let (state, _dir) = fence_state_custom(
        runtime,
        UserAppOperationKind::EnsureBuilder,
        operation_id,
        Some(0),
        Some(receipt),
    )
    .await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_fenced_ensure(&state, &snapshot)
        .await
        .expect("scan");
    let record = settled(&state, operation_id).await;
    assert_eq!(
        record.state,
        UserAppOperationState::RecoveryRequired,
        "活 flock 持有者未死，围栏必须保持"
    );
}

/// Step A 反例（修复前必挂，app-166 事故类）：创建报错落围栏后什么都没
/// 建出来（无 workload、无租约绑定）——持有者已死（0 绑定）且超龄
/// （grace=0）时必须兜底收束为 Failed，不再永久占受理 slot。
#[tokio::test]
async fn holder_expired_fence_without_binding_settles() {
    let operation_id = "op-holder-expired";
    let runtime = FenceRuntime::scenario(None, None); // 无 workload → 谓词 Insufficient
    let (state, _dir) = fence_state_custom(
        runtime,
        UserAppOperationKind::EnsureBuilder,
        operation_id,
        Some(0),
        None,
    )
    .await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_fenced_ensure(&state, &snapshot)
        .await
        .expect("settle");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, UserAppOperationState::Failed);
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["kind"], "holder_expired",
        "evidence 必须留痕 holder 死亡判定: {:?}",
        record.checkpoint["fence_released_evidence"]
    );
    assert!(
        record
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("holder expired")),
        "{:?}",
        record.error_message
    );
    // 端到端：slot 已释放——同 app 同 scope 新受理必须 Accepted。
    let admitted = state
        .userapp_store
        .admit_with_input(
            &UserAppAdmission {
                app_id: "fenced".into(),
                lifecycle_id: Some(record.lifecycle_id.clone()),
                operation_id: format!("{operation_id}-retry"),
                request_id: Some(format!("req-{operation_id}-retry")),
                request_fingerprint: "ef".repeat(32),
                kind: UserAppOperationKind::EnsureBuilder,
                command: None,
                metadata: None,
                runtime_policy_on_success: None,
            },
            None,
        )
        .await
        .expect("admit after settle");
    assert!(
        matches!(admitted, UserAppAdmissionOutcome::Accepted(_)),
        "收束后同 scope 必须可受理: {admitted:?}"
    );
}

/// D2 反例（修复前必挂）：StopBuilder 已携带完成证据，收尾清理的
/// release 失败（本 mock 的 release 走 trait 默认=Err；现实中对应租约
/// 被接管被包成 K8sError / 瞬态传输错误）。修复前 release 错误把已
/// 完成的操作翻回围栏（advance RecoveryRequired + 错误传播）——
/// completed→fence 翻转正是 154 类永久阻塞的成因；修复后清理失败只留
/// warn、绑定行交终态租约清扫重试，操作必须落 Succeeded。
#[tokio::test]
async fn completed_builder_survives_release_failure() {
    let operation_id = "op-release-fails";
    let runtime = FenceRuntime::scenario(None, None);
    let receipt = shared_types::UserAppOperationLeaseReceipt::Kubernetes {
        service_type: ServiceType::UserappBuilder,
        namespace: "test-ns".into(),
        name: format!("rcoder-operation-builder-{operation_id}"),
        uid: "lease-uid".into(),
        resource_version: "1".into(),
        token: "lease-token".into(),
    };
    let (state, _dir) = fence_state_completed_builder(runtime, operation_id, Some(receipt)).await;
    let snapshot = settled(&state, operation_id).await;
    assert!(
        shared_types::userapp_operation_has_final_evidence(&snapshot),
        "fixture must carry final evidence"
    );
    super::super::control::reconcile_completed(&state, &snapshot)
        .await
        .expect("finalize");
    let record = settled(&state, operation_id).await;
    assert_eq!(
        record.state,
        UserAppOperationState::Succeeded,
        "release 清理失败不得把已完成操作翻回围栏"
    );
    // 清理记录（租约绑定行）保留，交终态租约清扫重试成功后 forget。
    assert!(
        state
            .userapp_store
            .get_operation_lease("fenced", operation_id)
            .await
            .expect("read binding")
            .is_some(),
        "release 失败时保留绑定行供终态清扫重试"
    );
}

/// 锁：围栏未超龄（默认 grace）→ 即使无绑定也保持围栏——兜底只对
/// 超龄围栏生效，给在途收尾留出宽限。
#[tokio::test]
async fn fresh_fence_without_binding_keeps() {
    let operation_id = "op-fresh-fence";
    let runtime = FenceRuntime::scenario(None, None);
    let (state, _dir) = fence_state_custom(
        runtime,
        UserAppOperationKind::EnsureBuilder,
        operation_id,
        None,
        None,
    )
    .await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_fenced_ensure(&state, &snapshot)
        .await
        .expect("scan");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, UserAppOperationState::RecoveryRequired);
}

/// 锁：绑定行存在且物理租约仍持有（validate=true）→ holder 未死，
/// 即使超龄也保持围栏——兜底不得从活持有者手里收束。
#[tokio::test]
async fn live_lease_binding_keeps_fence() {
    let operation_id = "op-live-lease";
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.receipt_verdict.lock().expect("lock") = ReceiptVerdict::Held;
    let receipt = shared_types::UserAppOperationLeaseReceipt::Kubernetes {
        service_type: ServiceType::UserappBuilder,
        namespace: "test-ns".into(),
        name: format!("rcoder-operation-builder-{operation_id}"),
        uid: "lease-uid".into(),
        resource_version: "1".into(),
        token: "lease-token".into(),
    };
    let (state, _dir) = fence_state_custom(
        runtime,
        UserAppOperationKind::EnsureBuilder,
        operation_id,
        Some(0),
        Some(receipt),
    )
    .await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_fenced_ensure(&state, &snapshot)
        .await
        .expect("scan");
    let record = settled(&state, operation_id).await;
    assert_eq!(
        record.state,
        UserAppOperationState::RecoveryRequired,
        "活租约必须保持围栏"
    );
}

/// app 159 事故回归：创建中的瞬时 RecoveryRequired 必须被骑代——3s 后
/// 恢复核验把操作收束为真终态 Failed，等待方观察到的是真终态而非在
/// 中间态上提前宣判。修复前必红：立即返回 "ended as RecoveryRequired"。
#[tokio::test]
async fn transient_fence_is_ridden_through_to_real_terminal() {
    let operation_id = "op-ride-through";
    let runtime = FenceRuntime::scenario(None, None);
    let (state, _dir) =
        fence_state(runtime, UserAppOperationKind::StartDeployment, operation_id).await;
    let fenced = settled(&state, operation_id).await;
    // 3s 后恢复扫描器的核验收束路径把围栏落为真终态（Failed+证据）。
    let store = state.userapp_store.clone();
    let snapshot = fenced.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(3)).await;
        store
            .settle_fenced_operation(
                &snapshot,
                &serde_json::json!({"kind": "test"}),
                "test fixture settle",
            )
            .await
            .expect("settle");
    });
    let result = wait_record(
        &state.userapp_store,
        &fenced,
        Instant::now() + Duration::from_secs(30),
    )
    .await;
    let error = result.expect_err("terminal failure").to_string();
    assert!(
        error.contains("ended as Failed"),
        "waiter must observe the real terminal, not the transient fence: {error}"
    );
    assert!(
        !error.contains("RecoveryRequired"),
        "waiter must not report the intermediate state as terminal: {error}"
    );
}

/// 真围栏（持续不改判）在宽限后仍按终态失败——骑代不变成永久等待。
#[tokio::test]
async fn persistent_fence_fails_only_after_grace() {
    let operation_id = "op-persistent-fence";
    let runtime = FenceRuntime::scenario(None, None);
    let (state, _dir) =
        fence_state(runtime, UserAppOperationKind::StartDeployment, operation_id).await;
    let fenced = settled(&state, operation_id).await;
    let started = Instant::now();
    let result = wait_record(
        &state.userapp_store,
        &fenced,
        Instant::now() + Duration::from_secs(45),
    )
    .await;
    let error = result.expect_err("persistent fence must fail").to_string();
    assert!(error.contains("ended as RecoveryRequired"), "{error}");
    assert!(
        started.elapsed() >= RECOVERY_REQUIRED_GRACE,
        "must not fail before the grace window: {:?}",
        started.elapsed()
    );
}

/// 已是真终态（Failed）的操作保持立即失败——骑代只对中间态生效。
#[tokio::test]
async fn real_terminal_failure_still_fails_fast() {
    let operation_id = "op-already-failed";
    let runtime = FenceRuntime::scenario(None, None);
    let (state, _dir) = fence_state_with_terminal(
        runtime,
        UserAppOperationKind::StartDeployment,
        operation_id,
        UserAppOperationState::Failed,
        None,
        None,
    )
    .await;
    let failed = settled(&state, operation_id).await;
    let started = Instant::now();
    let result = wait_record(
        &state.userapp_store,
        &failed,
        Instant::now() + Duration::from_secs(10),
    )
    .await;
    let error = result.expect_err("failed operation must error").to_string();
    assert!(error.contains("ended as Failed"), "{error}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "real terminal must fail fast: {:?}",
        started.elapsed()
    );
}

/// Shared real-store AppState fixture for lifecycle recovery protocols.
pub(crate) async fn runtime_state(
    runtime: Arc<dyn container_runtime_api::ContainerRuntime>,
    store: Arc<rcoder_storage::userapp_lifecycle::TursoUserAppStore>,
    fence_settle_grace_secs: Option<u64>,
) -> Arc<AppState> {
    runtime_state_with_mode(
        runtime,
        store,
        fence_settle_grace_secs,
        app_manager::config::AppAccessMode::Docker,
    )
    .await
}

pub(crate) async fn runtime_state_with_mode(
    runtime: Arc<dyn container_runtime_api::ContainerRuntime>,
    store: Arc<rcoder_storage::userapp_lifecycle::TursoUserAppStore>,
    fence_settle_grace_secs: Option<u64>,
    access_mode: app_manager::config::AppAccessMode,
) -> Arc<AppState> {
    runtime_state_with_config(
        runtime,
        store,
        crate::config::AppConfig {
            fence_settle_grace_secs,
            ..Default::default()
        },
        access_mode,
    )
    .await
}

/// 带完整 [`crate::config::AppConfig`] 覆盖的 AppState 夹具：陈旧 Running
/// 对账的确认年龄门需要覆盖 `ensure_timeout_seconds`。
pub(crate) async fn runtime_state_with_config(
    runtime: Arc<dyn container_runtime_api::ContainerRuntime>,
    store: Arc<rcoder_storage::userapp_lifecycle::TursoUserAppStore>,
    config: crate::config::AppConfig,
    access_mode: app_manager::config::AppAccessMode,
) -> Arc<AppState> {
    let adapter =
        crate::storage::ProjectAdapter::new("test-ns".to_string(), "cluster.local".to_string());
    let activity = Arc::new(app_manager::AppActivityRegistry::new(Duration::from_secs(
        300,
    )));
    let manager_config = app_manager::config::AppManagerConfig {
        access_mode,
        ..app_manager::config::AppManagerConfig::default()
    };
    let app_service: Arc<dyn app_manager::AppServiceTrait> = Arc::new(
        app_manager::service::AppService::new(
            manager_config,
            runtime.clone(),
            activity.clone(),
            None,
            store.clone(),
        )
        .await
        .expect("AppService"),
    );
    let download_dir = tempfile::tempdir().expect("download directory");
    let (pod_created_tx, _) = tokio::sync::broadcast::channel(8);
    Arc::new(AppState {
        reconcile_store: None,
        userapp_store: store.clone(),
        userapp_store_control: store.clone(),
        userapp_op_flight: Arc::new(
            crate::userapp_builder::shutdown_gate::OperationFlightGate::default(),
        ),
        userapp_recovery_handle: Arc::new(Mutex::new(None)),
        config,
        projects: Arc::new(crate::storage::ProjectStoreBackend::Memory(Arc::new(
            adapter,
        ))),
        pingora_service: None,
        userapp_error_page: None,
        grpc_pool: Arc::new(crate::grpc::GrpcChannelPool::new()),
        session_stream_registry: Arc::new(crate::grpc::SessionStreamRegistry::new()),
        api_key_config: Arc::new(ArcSwap::from_pointee(
            crate::config::ApiKeyAuthConfig::default(),
        )),
        pod_creating: Arc::new(DashMap::new()),
        pod_created_tx: Arc::new(pod_created_tx),
        container_prefix_rcoder: "dev-rcoder".to_string(),
        container_prefix_computer: "computer-agent-runner".to_string(),
        runtime,

        agent_download_manager: Arc::new(
            agent_provisioning::AgentDownloadManager::new(download_dir.path())
                .expect("download manager"),
        ),
        app_service,
        activity,
        cluster_domain: "cluster.local".to_string(),
    })
}

/// 陈旧 Running/claimed 夹具（生产 app 50/128 形态）：claim 后不落任何
/// 终态/中断记录——无 deadline、无租约绑定、无完成回执，执行者死亡后
/// 无人再转换状态。`ensure_timeout_secs` 覆盖确认年龄门。
pub(crate) async fn stale_running_state(
    runtime: Arc<FenceRuntime>,
    operation_id: &str,
    ensure_timeout_secs: u64,
) -> (Arc<AppState>, tempfile::TempDir) {
    runtime
        .compute_release_succeeds
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let metadata_dir = tempfile::tempdir().expect("metadata directory");
    let store = Arc::new(
        rcoder_storage::userapp_lifecycle::TursoUserAppStore::open_exclusive(
            &metadata_dir.path().join("userapp.turso.db"),
        )
        .await
        .expect("store"),
    );
    let mut config = crate::config::AppConfig::default();
    config.userapp_storage.ensure_timeout_seconds = ensure_timeout_secs;
    let state = runtime_state_with_config(
        runtime.clone(),
        store.clone(),
        config,
        app_manager::config::AppAccessMode::Docker,
    )
    .await;
    let lifecycle = store.ensure_identity("fenced").await.expect("identity");
    let admitted = store
        .admit_with_input(
            &UserAppAdmission {
                app_id: "fenced".into(),
                lifecycle_id: Some(lifecycle.lifecycle_id.clone()),
                operation_id: operation_id.into(),
                request_id: Some(format!("req-{operation_id}")),
                request_fingerprint: "ab".repeat(32),
                kind: UserAppOperationKind::EnsureBuilder,
                command: None,
                metadata: None,
                runtime_policy_on_success: None,
            },
            None,
        )
        .await
        .expect("admit");
    let record = match admitted {
        UserAppAdmissionOutcome::Accepted(record) => record,
        other => panic!("unexpected admission: {other:?}"),
    };
    store
        .advance(&UserAppOperationProgress {
            app_id: record.app_id.clone(),
            lifecycle_id: record.lifecycle_id.clone(),
            operation_id: record.operation_id.clone(),
            expected_revision: record.revision,
            executor_id: "executor-fenced".into(),
            state: UserAppOperationState::Running,
            step: "claimed".into(),
            checkpoint: serde_json::Value::Null,
            error_code: None,
            error_message: None,
        })
        .await
        .expect("claim");
    // TempDir 必须活过测试：把目录泄露（测试进程级可接受）。
    std::mem::forget(metadata_dir);
    (state, tempfile::tempdir().expect("placeholder dir"))
}

/// 生产 app 54 形态：EnsureBuilder 已完成存储捕获（`creation_storage_captured`）
/// 后执行者消失——记录停在 Running，checkpoint 只有 retained_storage。
pub(crate) async fn stale_storage_captured_state(
    runtime: Arc<FenceRuntime>,
    operation_id: &str,
    ensure_timeout_secs: u64,
) -> (Arc<AppState>, tempfile::TempDir) {
    let (state, dir) = stale_running_state(runtime, operation_id, ensure_timeout_secs).await;
    let claimed = state
        .userapp_store
        .get_operation("fenced", operation_id)
        .await
        .expect("read claimed")
        .expect("claimed record");
    let checkpoint = serde_json::json!({
        "retained_storage": shared_types::UserAppRetainedStorage {
            app_id: "fenced".into(),
            scope: shared_types::UserAppOperationScope::Dev,
            lifecycle_id: Some(claimed.lifecycle_id.clone()),
            volumes: vec![AppResourceIdentity {
                kind: AppResourceKind::PersistentVolumeClaim,
                name: "rcoder-app-builder-fenced-workspace".into(),
                uid: "retained-pvc-uid".into(),
                resource_version: None,
            }],
            services: vec![],
        },
    });
    state
        .userapp_store
        .advance(&UserAppOperationProgress {
            app_id: claimed.app_id.clone(),
            lifecycle_id: claimed.lifecycle_id.clone(),
            operation_id: claimed.operation_id.clone(),
            expected_revision: claimed.revision,
            executor_id: "executor-fenced".into(),
            state: UserAppOperationState::Running,
            step: "creation_storage_captured".into(),
            checkpoint,
            error_code: None,
            error_message: None,
        })
        .await
        .expect("capture storage");
    (state, dir)
}

/// 创建超时后落入围栏（RecoveryRequired / creation_confirmation_timed_out），
/// checkpoint 保留已捕获的存储。
pub(crate) async fn fenced_storage_timeout_state(
    runtime: Arc<FenceRuntime>,
    operation_id: &str,
) -> (Arc<AppState>, tempfile::TempDir) {
    let (state, dir) = stale_storage_captured_state(runtime, operation_id, 1).await;
    let captured = state
        .userapp_store
        .get_operation("fenced", operation_id)
        .await
        .expect("read captured")
        .expect("captured record");
    state
        .userapp_store
        .advance(&UserAppOperationProgress {
            app_id: captured.app_id.clone(),
            lifecycle_id: captured.lifecycle_id.clone(),
            operation_id: captured.operation_id.clone(),
            expected_revision: captured.revision,
            executor_id: captured.executor_id.clone().expect("executor"),
            state: UserAppOperationState::RecoveryRequired,
            step: "creation_confirmation_timed_out".into(),
            checkpoint: captured.checkpoint.clone(),
            error_code: None,
            error_message: Some("Builder confirmation deadline exceeded".into()),
        })
        .await
        .expect("timeout fence");
    (state, dir)
}

struct PreparedComputeFixture(shared_types::UserAppOperationLeaseReceipt);
#[async_trait::async_trait]
impl shared_types::AppOperationLease for PreparedComputeFixture {
    fn receipt(&self) -> Option<shared_types::UserAppOperationLeaseReceipt> {
        Some(self.0.clone())
    }
    async fn release(self: Box<Self>) -> Result<(), String> {
        Ok(())
    }
}
#[async_trait::async_trait]
impl shared_types::PreparedComputeLease for PreparedComputeFixture {
    async fn activate(&mut self) -> Result<(), String> {
        Ok(())
    }
}

#[tokio::test]
async fn default_recovery_settles_acknowledged_legacy_identity_rejection_only_with_absent_execution()
 {
    for confirmed_absent in [false, true] {
        let runtime = FenceRuntime::scenario(None, None);
        runtime
            .retained_creation_absent
            .store(confirmed_absent, std::sync::atomic::Ordering::SeqCst);
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            rcoder_storage::userapp_lifecycle::TursoUserAppStore::open_exclusive(
                &dir.path().join("legacy-fence.db"),
            )
            .await
            .unwrap(),
        );
        let (state,_) = fence_state_on_store(runtime,UserAppOperationKind::EnsureBuilder,"legacy-preflight",store,None,None,
            TerminalSeed { checkpoint_from: None, state:UserAppOperationState::RecoveryRequired,step:"creation_result",checkpoint:Some(serde_json::Value::Null),
                error_message:Some("ensure UserappBuilder failed: Concurrent resource update: Application resource identity mismatch: rcoder.io/application-id")}).await;
        let snapshot = settled(&state, "legacy-preflight").await;
        reconcile_default_recovery_before_ensure(
            &state,
            &state
                .userapp_store
                .get_application("fenced")
                .await
                .unwrap()
                .unwrap(),
        )
        .await
        .unwrap();
        let after = settled(&state, "legacy-preflight").await;
        if confirmed_absent {
            assert_eq!(after.state, UserAppOperationState::Failed);
            assert_eq!(after.operation_id, snapshot.operation_id);
            assert!(
                state
                    .userapp_store
                    .get_application("fenced")
                    .await
                    .unwrap()
                    .unwrap()
                    .active_operations
                    .dev
                    .is_none()
            );
            assert_eq!(
                after.checkpoint["fence_released_evidence"]["kind"],
                "legacy_creation_preflight_rejected_compute_absent"
            );
        } else {
            assert_eq!(after.state, UserAppOperationState::RecoveryRequired);
        }
    }
}

#[tokio::test]
async fn default_recovery_metadata_claim_reconciles_but_unknown_generation_write_remains_fenced() {
    for stage in [
        container_runtime_api::CreationStage::StorageClaim,
        container_runtime_api::CreationStage::WriteGeneration,
    ] {
        let runtime = FenceRuntime::scenario(None, None);
        runtime
            .retained_creation_absent
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            rcoder_storage::userapp_lifecycle::TursoUserAppStore::open_exclusive(
                &dir.path().join("claim.db"),
            )
            .await
            .unwrap(),
        );
        let app = store.ensure_identity("fenced").await.unwrap();
        let captured = shared_types::UserAppRetainedStorage {
            app_id: "fenced".into(),
            scope: shared_types::UserAppOperationScope::Dev,
            lifecycle_id: Some(app.lifecycle_id),
            services: vec![],
            volumes: vec![AppResourceIdentity {
                kind: AppResourceKind::PersistentVolumeClaim,
                name: "original".into(),
                uid: "original-uid".into(),
                resource_version: None,
            }],
        };
        *runtime.retained_storage.lock().unwrap() = Some(captured.clone());
        let (state,_)=fence_state_on_store(runtime,UserAppOperationKind::EnsureBuilder,"metadata-claim",store,None,None,
            TerminalSeed { checkpoint_from: None, state:UserAppOperationState::RecoveryRequired,step:"creation_result",error_message:Some("metadata reply lost"),
                checkpoint:Some(serde_json::json!({"retained_storage":captured,"creation_abort":container_runtime_api::CreationProgress {failed_at:stage,definitive_rejection:false,retained_idempotent_resources:vec!["original volume".into()]}}))}).await;
        let record = settled(&state, "metadata-claim").await;
        reconcile_fenced_ensure(&state, &record).await.unwrap();
        let after = settled(&state, "metadata-claim").await;
        assert_eq!(
            after.state,
            if stage == container_runtime_api::CreationStage::StorageClaim {
                UserAppOperationState::Failed
            } else {
                UserAppOperationState::RecoveryRequired
            }
        );
    }
}

/// 无执行者围栏夹具：自定义围栏 step，返回 store 句柄供 test-support 钩子
/// 清空执行者（构造历史版本数据 / 人工 SQL 的形态）。
async fn unclaimed_fence_state(
    runtime: Arc<FenceRuntime>,
    kind: shared_types::UserAppOperationKind,
    operation_id: &str,
    seed: TerminalSeed,
    fence_settle_grace_secs: Option<u64>,
    bind_receipt: Option<shared_types::UserAppOperationLeaseReceipt>,
) -> (
    Arc<AppState>,
    Arc<rcoder_storage::userapp_lifecycle::TursoUserAppStore>,
) {
    let metadata_dir = tempfile::tempdir().expect("metadata directory");
    let store = Arc::new(
        rcoder_storage::userapp_lifecycle::TursoUserAppStore::open_exclusive(
            &metadata_dir.path().join("userapp.turso.db"),
        )
        .await
        .expect("store"),
    );
    std::mem::forget(metadata_dir);
    fence_state_on_store(
        runtime,
        kind,
        operation_id,
        store,
        fence_settle_grace_secs,
        bind_receipt,
        seed,
    )
    .await
}

fn legacy_preflight_seed() -> TerminalSeed {
    TerminalSeed {
        checkpoint_from: None,
        state: UserAppOperationState::RecoveryRequired,
        step: "creation_result",
        checkpoint: Some(serde_json::Value::Null),
        error_message: Some(
            "ensure UserappBuilder failed: Concurrent resource update: Application resource identity mismatch: rcoder.io/application-id",
        ),
    }
}

/// A positive observation of the recognized historical rejection frees admission.
#[tokio::test]
async fn unclaimed_legacy_preflight_settles_after_positive_absence() {
    let operation_id = "op-unclaimed-legacy-preflight";
    let runtime = FenceRuntime::scenario(None, None);
    runtime
        .retained_creation_absent
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (state, store) = unclaimed_fence_state(
        runtime,
        UserAppOperationKind::EnsureBuilder,
        operation_id,
        legacy_preflight_seed(),
        Some(0),
        None,
    )
    .await;
    store
        .clear_operation_executor_for_test("fenced", operation_id)
        .await
        .expect("clear executor");
    let snapshot = settled(&state, operation_id).await;
    assert!(snapshot.executor_id.is_none(), "fixture: 无执行者声明");
    reconcile_fenced_ensure(&state, &snapshot)
        .await
        .expect("settle");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, UserAppOperationState::Failed);
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["kind"],
        shared_types::LEGACY_BUILDER_PREFLIGHT_ABSENCE_EVIDENCE,
        "{:?}",
        record.checkpoint["fence_released_evidence"]
    );
    assert_eq!(
        record.executor_id.as_deref(),
        Some("rcoder-recovery-settle")
    );
    let admitted = state
        .userapp_store
        .admit_with_input(
            &UserAppAdmission {
                app_id: "fenced".into(),
                lifecycle_id: Some(record.lifecycle_id.clone()),
                operation_id: format!("{operation_id}-retry"),
                request_id: Some(format!("req-{operation_id}-retry")),
                request_fingerprint: "ef".repeat(32),
                kind: UserAppOperationKind::EnsureBuilder,
                command: None,
                metadata: None,
                runtime_policy_on_success: None,
            },
            None,
        )
        .await
        .expect("admit after settle");
    assert!(matches!(admitted, UserAppAdmissionOutcome::Accepted(_)));
}

/// 无执行者围栏但原租约回执仍在 → 保持围栏（原生锁可能仍活着且可续租）。
#[tokio::test]
async fn unclaimed_fence_with_original_receipt_keeps() {
    let operation_id = "op-unclaimed-receipt";
    let runtime = FenceRuntime::scenario(None, None);
    let (state, store) = unclaimed_fence_state(
        runtime,
        UserAppOperationKind::EnsureBuilder,
        operation_id,
        legacy_preflight_seed(),
        Some(0),
        Some(shared_types::UserAppOperationLeaseReceipt::Docker {
            service_type: ServiceType::UserappBuilder,
            device: 1,
            inode: 3,
            token: "legacy".into(),
        }),
    )
    .await;
    store
        .clear_operation_executor_for_test("fenced", operation_id)
        .await
        .expect("clear executor");
    let snapshot = settled(&state, operation_id).await;
    assert!(snapshot.executor_id.is_none(), "fixture: 无执行者声明");
    reconcile_fenced_ensure(&state, &snapshot)
        .await
        .expect("scan keeps receipt fence");
    assert_eq!(
        settled(&state, operation_id).await.state,
        UserAppOperationState::RecoveryRequired,
        "回执仍在时不得收束"
    );
}

#[tokio::test]
async fn unclaimed_fences_without_preflight_and_runtime_evidence_stay_fenced() {
    for (step, seed, confirms_absence) in [
        (
            "claimed",
            TerminalSeed {
                checkpoint_from: None,
                state: UserAppOperationState::RecoveryRequired,
                step: "claimed",
                checkpoint: Some(serde_json::Value::Null),
                error_message: None,
            },
            true,
        ),
        (
            "runtime_updated",
            TerminalSeed::fence(UserAppOperationState::RecoveryRequired),
            true,
        ),
        ("creation_result", legacy_preflight_seed(), false),
    ] {
        let operation_id = format!("op-unclaimed-{step}");
        let runtime = FenceRuntime::scenario(None, None);
        runtime
            .retained_creation_absent
            .store(confirms_absence, std::sync::atomic::Ordering::SeqCst);
        let (state, store) = unclaimed_fence_state(
            runtime,
            UserAppOperationKind::EnsureBuilder,
            &operation_id,
            seed,
            Some(0),
            None,
        )
        .await;
        store
            .clear_operation_executor_for_test("fenced", &operation_id)
            .await
            .expect("clear executor");
        let snapshot = settled(&state, &operation_id).await;
        assert_eq!(snapshot.step, step);
        assert!(snapshot.executor_id.is_none());
        reconcile_fenced_ensure(&state, &snapshot)
            .await
            .expect("scan leaves fence in place");
        assert_eq!(settled(&state, &operation_id).await, snapshot);
        let app = state
            .userapp_store
            .get_application("fenced")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            app.active_operations.dev.as_deref(),
            Some(operation_id.as_str())
        );
    }
}

/// 独立评审 P1：创建超时后记录带捕获 checkpoint，通用围栏不能只凭"同生命
/// 周期 builder 还活着"就清槽——原租约仍活跃时必须保持围栏。
#[tokio::test]
async fn timed_out_creation_with_live_original_lease_keeps_the_fence() {
    let (active_state, active_record) =
        timed_out_captured_fence(UnboundBuilderCreationAuthority::ActiveOriginal).await;
    reconcile_fenced_ensure(&active_state, &active_record)
        .await
        .expect("scan");
    assert_eq!(
        settled(&active_state, &active_record.operation_id)
            .await
            .state,
        UserAppOperationState::RecoveryRequired,
        "an active original lease forbids closing the fence"
    );

    let (expired_state, expired_record) =
        timed_out_captured_fence(UnboundBuilderCreationAuthority::ExpiredOriginal {
            holder: "executor-fenced:op-timeout-captured".into(),
            receipt: shared_types::UserAppOperationLeaseReceipt::Docker {
                service_type: ServiceType::UserappBuilder,
                device: 1,
                inode: 1,
                token: "executor-fenced".into(),
            },
        })
        .await;
    reconcile_fenced_ensure(&expired_state, &expired_record)
        .await
        .expect("settle");
    assert_eq!(
        settled(&expired_state, &expired_record.operation_id)
            .await
            .state,
        UserAppOperationState::Failed,
        "an expired original lease plus a live builder closes the fence"
    );
}

async fn timed_out_captured_fence(
    authority: UnboundBuilderCreationAuthority,
) -> (Arc<AppState>, UserAppOperationRecord) {
    timed_out_captured_fence_with(runtime_for_authority(authority), None).await
}

pub(crate) fn runtime_for_authority(
    authority: UnboundBuilderCreationAuthority,
) -> Arc<FenceRuntime> {
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.builder_workload.lock().expect("lock") = Some("rcoder-app-builder-fenced".into());
    *runtime.unbound_creation_authority.lock().expect("lock") = Some(authority);
    runtime
}

pub(crate) async fn timed_out_captured_fence_with(
    runtime: Arc<FenceRuntime>,
    fence_settle_grace_secs: Option<u64>,
) -> (Arc<AppState>, UserAppOperationRecord) {
    let dir = tempfile::tempdir().expect("dir");
    let store = Arc::new(
        rcoder_storage::userapp_lifecycle::TursoUserAppStore::open_exclusive(
            &dir.path().join("timeout.db"),
        )
        .await
        .expect("store"),
    );
    std::mem::forget(dir);
    let app = store.ensure_identity("fenced").await.expect("identity");
    let checkpoint = serde_json::json!({
        "retained_storage": shared_types::UserAppRetainedStorage {
            app_id: "fenced".into(),
            scope: shared_types::UserAppOperationScope::Dev,
            lifecycle_id: Some(app.lifecycle_id.clone()),
            volumes: vec![AppResourceIdentity {
                kind: AppResourceKind::PersistentVolumeClaim,
                name: "rcoder-app-builder-fenced-workspace".into(),
                uid: "retained-pvc-uid".into(),
                resource_version: None,
            }],
            services: vec![],
        },
    });
    let (state, _keep) = fence_state_on_store(
        runtime,
        UserAppOperationKind::EnsureBuilder,
        "op-timeout-captured",
        store,
        fence_settle_grace_secs,
        None,
        TerminalSeed {
            checkpoint_from: None,
            state: UserAppOperationState::RecoveryRequired,
            step: "creation_confirmation_timed_out",
            checkpoint: Some(checkpoint),
            error_message: Some("Builder confirmation deadline exceeded"),
        },
    )
    .await;
    let record = settled(&state, "op-timeout-captured").await;
    (state, record)
}

/// 独立评审 P1：泛化路径把活体 builder 当收束证据时，必须把原生栅栏
/// 持有到终态 CAS；Vacant（无栅栏）且登记不到围栏时不得收束。登记得到
/// 围栏的形态见 `settlement_fence_tests`。
#[tokio::test]
async fn timed_out_creation_without_a_holdable_fence_keeps_the_fence() {
    let runtime = runtime_for_authority(UnboundBuilderCreationAuthority::ExpiredOriginal {
        holder: "executor-fenced:op-timeout-vacant".into(),
        receipt: shared_types::UserAppOperationLeaseReceipt::Docker {
            service_type: ServiceType::UserappBuilder,
            device: 1,
            inode: 1,
            token: "executor-fenced".into(),
        },
    });
    runtime
        .compute_handoff_vacant
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (state, record) = timed_out_captured_fence_with(runtime, None).await;
    reconcile_fenced_ensure(&state, &record)
        .await
        .expect("scan");
    assert_eq!(
        settled(&state, &record.operation_id).await.state,
        UserAppOperationState::RecoveryRequired,
        "a vacant handoff holds no native fence across the CAS"
    );
}

/// 独立评审 P1：创建阶段的超龄兜底不得绕过原生权威检查——原租约仍活跃
/// 时，即使围栏已超过 grace，也必须保持。
#[tokio::test]
async fn timed_out_creation_age_fallback_does_not_bypass_authority() {
    let runtime = runtime_for_authority(UnboundBuilderCreationAuthority::ActiveOriginal);
    let (state, record) = timed_out_captured_fence_with(runtime, Some(0)).await;
    reconcile_fenced_ensure(&state, &record)
        .await
        .expect("scan");
    assert_eq!(
        settled(&state, &record.operation_id).await.state,
        UserAppOperationState::RecoveryRequired,
        "age alone must not close a creation fence while the lease is active"
    );
}

// ============================================================================
// 2026-01-03 执行者已消失的 Running 操作 / 目标被替换的创建围栏：有界收束
//
// 生产事故：app 521（Start/claimed）与 app 414（StartDeployment/explicit_pg_applied）
// 的执行者 Pod 在服务滚动重启中消失后，`running` 记录被扫描器静默跳过，各围栏 3–4 天；
// app 523 的 EnsureBuilder 围栏因 builder Pod 在恢复期间被重建，每次恢复都被拒，围栏 8 天。
// ============================================================================

/// Running 操作夹具：admit → claim（executor-fenced）→ 可选租约绑定，停在没有任何
/// step 级恢复器认领的 step。
pub(crate) async fn orphaned_running_state(
    runtime: Arc<FenceRuntime>,
    kind: UserAppOperationKind,
    operation_id: &str,
    fence_settle_grace_secs: Option<u64>,
    bind_receipt: Option<shared_types::UserAppOperationLeaseReceipt>,
) -> (Arc<AppState>, tempfile::TempDir) {
    fence_state_with_terminal(
        runtime,
        kind,
        operation_id,
        UserAppOperationState::Running,
        fence_settle_grace_secs,
        bind_receipt,
    )
    .await
}

fn k8s_receipt(operation_id: &str) -> shared_types::UserAppOperationLeaseReceipt {
    shared_types::UserAppOperationLeaseReceipt::Kubernetes {
        service_type: ServiceType::Userapp,
        namespace: "test-ns".into(),
        name: format!("rcoder-operation-prod-{operation_id}"),
        uid: "lease-uid".into(),
        resource_version: "1".into(),
        token: "lease-token".into(),
    }
}

/// 围栏时落库的创建证据。`pod_uid` 是当时观察到的 builder Pod 物理身份。
fn creation_evidence(running: &UserAppOperationRecord, pod_uid: &str) -> serde_json::Value {
    let context = shared_types::UserAppExecutionContext {
        app_id: running.app_id.clone(),
        lifecycle_id: running.lifecycle_id.clone(),
        operation_id: running.operation_id.clone(),
        executor_id: running.executor_id.clone().expect("claimed record"),
        request_fingerprint: running.request_fingerprint.clone(),
    };
    serde_json::to_value(shared_types::BuilderCreationEvidence {
        creation_lease_released: true,
        registration_predecessor: None,
        container: ContainerBasicInfo {
            container_id: pod_uid.into(),
            container_name: "rcoder-app-builder-fenced".into(),
            container_ip: "127.0.0.1".into(),
            internal_port: 60000,
            external_port: 0,
            project_id: running.app_id.clone(),
            status: "Running".into(),
            created_at: chrono::Utc::now(),
            service_url: "http://127.0.0.1:60000".into(),
            workload_uid: Some("builder-uid".into()),
        },
        target: BuilderControlTarget {
            builder_startup_mode: Default::default(),
            resource_binding: None,
            context,
            workload: Some(AppResourceIdentity {
                kind: AppResourceKind::StatefulSet,
                name: "rcoder-app-builder-fenced".into(),
                uid: "builder-uid".into(),
                resource_version: Some("3".into()),
            }),
            pod: Some(shared_types::BuilderPodIdentity {
                name: "rcoder-app-builder-fenced-0".into(),
                uid: pod_uid.into(),
                resource_version: "9".into(),
            }),
            restart_image: None,
            restart_runtime_workspace: None,
        },
    })
    .expect("evidence")
}

/// `runtime` 的租约判定 / Pod 观察由调用方控制；夹具里 builder workload 与证据一致。
async fn replaced_target_fence(
    runtime: Arc<FenceRuntime>,
    operation_id: &str,
    grace: Option<u64>,
    bind_receipt: Option<shared_types::UserAppOperationLeaseReceipt>,
) -> Arc<AppState> {
    *runtime.builder_workload.lock().expect("lock") = Some("rcoder-app-builder-fenced".into());
    let (state, _dir) = fence_state_on_store_wrapped(
        runtime,
        UserAppOperationKind::EnsureBuilder,
        operation_id,
        grace,
        bind_receipt,
        TerminalSeed {
            state: UserAppOperationState::RecoveryRequired,
            step: "builder_created_observed",
            checkpoint: None,
            checkpoint_from: Some(|running| creation_evidence(running, "old-pod-uid")),
            error_message: Some("Builder readiness deadline exceeded: deadline has elapsed"),
        },
    )
    .await;
    state
}

/// app 523 形态：EnsureBuilder 围栏的 builder Pod 在恢复期间被重建（记录的 Pod UID
/// 已不存在，替换证据）。持有者已死（无租约回执）且围栏超龄 → 收束为可重试的
/// Failed、释放 dev 槽位。修复前：每 5 秒重试失败一次，围栏 8 天。
#[tokio::test]
async fn replaced_creation_target_settles_the_builder_fence_once_the_holder_is_gone() {
    let runtime = FenceRuntime::scenario(None, None);
    runtime
        .compute_release_succeeds
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let state = replaced_target_fence(runtime, "op-replaced-target", Some(0), None).await;
    let fenced = settled(&state, "op-replaced-target").await;
    assert_eq!(fenced.state, UserAppOperationState::RecoveryRequired);
    assert_eq!(fenced.step, "builder_created_observed");

    assert!(
        reconcile_created(&state, &fenced).await.unwrap(),
        "the replaced target is settled, not retried"
    );

    let record = settled(&state, "op-replaced-target").await;
    assert_eq!(
        record.state,
        UserAppOperationState::Failed,
        "never manufacture success"
    );
    assert_eq!(record.step, "builder_created_observed");
    assert_eq!(
        record.error_code.as_deref(),
        Some("ERR_BACKEND_ERROR"),
        "the original error code is preserved"
    );
    assert!(
        record
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("fence released")),
        "the release reason is appended to the original error"
    );
    let evidence = &record.checkpoint["fence_released_evidence"];
    assert_eq!(evidence["kind"], "creation_target_replaced");
    assert_eq!(evidence["recorded"]["pod_uid"], "old-pod-uid");
    assert_eq!(evidence["recorded"]["executor_id"], "executor-fenced");
    assert!(
        evidence["observed"]["pod_uid"].is_null(),
        "the live target has no matching pod"
    );
    assert_eq!(
        record.checkpoint["creation_lease_released"], true,
        "the original creation evidence is kept for audit"
    );
    assert!(
        state
            .userapp_store
            .get_application("fenced")
            .await
            .unwrap()
            .unwrap()
            .active_operations
            .dev
            .is_none(),
        "the dev slot is released with the terminal write"
    );
    assert!(
        state
            .userapp_store
            .get_operation_lease("fenced", "op-replaced-target")
            .await
            .unwrap()
            .is_none()
    );
}

/// 替换证据不是唯一门槛：围栏未超龄，或原租约仍被持有者续期，一律保持——
/// 创建阶段"证据不足不按年龄兜底、不绕过原生权威"的约束不变。
#[tokio::test]
async fn replaced_creation_target_keeps_the_fence_within_grace_or_with_a_live_holder() {
    // 未超龄（宽限 1h），无租约回执。
    let state = replaced_target_fence(
        FenceRuntime::scenario(None, None),
        "op-replaced-grace",
        Some(3600),
        None,
    )
    .await;
    let fenced = settled(&state, "op-replaced-grace").await;
    assert!(!reconcile_created(&state, &fenced).await.unwrap());
    let record = settled(&state, "op-replaced-grace").await;
    assert_eq!(
        record.state,
        UserAppOperationState::RecoveryRequired,
        "within grace"
    );
    assert!(record.checkpoint.get("fence_released_evidence").is_none());

    // 已超龄（宽限 0），但原租约仍被持有者续期。
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.receipt_verdict.lock().expect("lock") = ReceiptVerdict::Held;
    let receipt = shared_types::UserAppOperationLeaseReceipt::Kubernetes {
        service_type: ServiceType::UserappBuilder,
        namespace: "test-ns".into(),
        name: "rcoder-operation-builder-op-replaced-live".into(),
        uid: "lease-uid".into(),
        resource_version: "1".into(),
        token: "lease-token".into(),
    };
    let state = replaced_target_fence(runtime, "op-replaced-live", Some(0), Some(receipt)).await;
    let fenced = settled(&state, "op-replaced-live").await;
    assert!(!reconcile_created(&state, &fenced).await.unwrap());
    let record = settled(&state, "op-replaced-live").await;
    assert_eq!(
        record.state,
        UserAppOperationState::RecoveryRequired,
        "a live holder keeps the fence regardless of the replacement"
    );
    assert!(record.checkpoint.get("fence_released_evidence").is_none());
    assert!(
        state
            .userapp_store
            .get_operation_lease("fenced", "op-replaced-live")
            .await
            .unwrap()
            .is_some(),
        "the live lease binding is untouched"
    );
}

/// 物理身份一致的不是"替换"：恢复照常走就绪观察（此处尚无就绪结果 → 本轮不处理），
/// 绝不会被收束。
#[tokio::test]
async fn matching_creation_target_is_never_settled_as_replaced() {
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.builder_workload.lock().expect("lock") = Some("rcoder-app-builder-fenced".into());
    *runtime.builder_pod.lock().expect("lock") = Some(shared_types::BuilderPodIdentity {
        name: "rcoder-app-builder-fenced-0".into(),
        uid: "live-pod-uid".into(),
        resource_version: "9".into(),
    });
    let (state, _dir) = fence_state_on_store_wrapped(
        runtime.clone(),
        UserAppOperationKind::EnsureBuilder,
        "op-replaced-match",
        Some(0),
        None,
        TerminalSeed {
            state: UserAppOperationState::RecoveryRequired,
            step: "builder_created_observed",
            checkpoint: None,
            checkpoint_from: Some(|running| creation_evidence(running, "live-pod-uid")),
            error_message: Some("Builder readiness deadline exceeded: deadline has elapsed"),
        },
    )
    .await;
    let fenced = settled(&state, "op-replaced-match").await;
    assert!(!reconcile_created(&state, &fenced).await.unwrap());
    let record = settled(&state, "op-replaced-match").await;
    assert_eq!(record.state, UserAppOperationState::RecoveryRequired);
    assert!(record.checkpoint.get("fence_released_evidence").is_none());
}

/// app 521 形态：Start 认领后执行者在服务滚动重启中消失，原生租约已过期。
/// 持有者死亡证明 → 收束为 Failed、释放 prod 槽位、释放回执并遗忘租约绑定；
/// 同一用户的重试随即被受理。与宽限无关：租约 TTL 本身就是死亡证明。
#[tokio::test]
async fn orphaned_running_with_expired_lease_settles_and_frees_the_slot() {
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.receipt_verdict.lock().expect("lock") = ReceiptVerdict::NotHeld;
    runtime
        .compute_release_succeeds
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (state, _dir) = orphaned_running_state(
        runtime.clone(),
        UserAppOperationKind::Start,
        "op-orphan-expired",
        Some(3600),
        Some(k8s_receipt("op-orphan-expired")),
    )
    .await;
    let running = settled(&state, "op-orphan-expired").await;
    assert_eq!(running.state, UserAppOperationState::Running);
    assert_eq!(
        state
            .userapp_store
            .get_application("fenced")
            .await
            .unwrap()
            .unwrap()
            .active_operations
            .prod
            .as_deref(),
        Some("op-orphan-expired"),
        "the dead executor still fences the prod slot"
    );

    reconcile_orphaned_running(&state, &running).await.unwrap();

    let record = settled(&state, "op-orphan-expired").await;
    assert_eq!(
        record.state,
        UserAppOperationState::Failed,
        "never manufacture success"
    );
    assert_eq!(
        record.executor_id.as_deref(),
        running.executor_id.as_deref()
    );
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["kind"],
        "lease_expired"
    );
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["step"],
        "runtime_updated"
    );
    assert!(
        record
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("orphaned running released"))
    );
    assert!(
        state
            .userapp_store
            .get_operation_lease("fenced", "op-orphan-expired")
            .await
            .unwrap()
            .is_none(),
        "the lease binding is forgotten after the release"
    );
    assert_eq!(runtime.released_receipts.lock().expect("leases").len(), 1);
    let app = state
        .userapp_store
        .get_application("fenced")
        .await
        .unwrap()
        .unwrap();
    assert!(
        app.active_operations.prod.is_none(),
        "the prod slot is released"
    );

    // 原入口可重复使用：重试被受理为后继操作。
    let retry = UserAppAdmission {
        app_id: "fenced".into(),
        lifecycle_id: Some(app.lifecycle_id.clone()),
        operation_id: "op-orphan-retry".into(),
        request_id: Some("req-op-orphan-retry".into()),
        request_fingerprint: "ef".repeat(32),
        kind: UserAppOperationKind::Start,
        command: Some(UserAppControlCommand::Start { traffic: false }),
        metadata: None,
        runtime_policy_on_success: None,
    };
    assert!(matches!(
        state.userapp_store.admit(&retry).await.unwrap(),
        UserAppAdmissionOutcome::Accepted(_)
    ));
}

/// 租约仍被持有者续期 = 执行者活着：保持，不动租约绑定。
#[tokio::test]
async fn orphaned_running_with_a_live_lease_is_kept() {
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.receipt_verdict.lock().expect("lock") = ReceiptVerdict::Held;
    let (state, _dir) = orphaned_running_state(
        runtime.clone(),
        UserAppOperationKind::Start,
        "op-orphan-live",
        Some(0),
        Some(k8s_receipt("op-orphan-live")),
    )
    .await;
    let running = settled(&state, "op-orphan-live").await;
    reconcile_orphaned_running(&state, &running).await.unwrap();
    assert_eq!(
        settled(&state, "op-orphan-live").await.state,
        UserAppOperationState::Running,
        "a live holder must never be settled"
    );
    assert!(
        state
            .userapp_store
            .get_operation_lease("fenced", "op-orphan-live")
            .await
            .unwrap()
            .is_some()
    );
    assert!(runtime.released_receipts.lock().expect("leases").is_empty());
}

/// 回执释放失败：记录仍已收束为终态（原入口不再被围栏），租约绑定保留给终态租约
/// 扫描器重试清理——与围栏收束路径同一约定。
#[tokio::test]
async fn orphaned_running_settles_even_when_the_receipt_release_fails() {
    let runtime = FenceRuntime::scenario(None, None);
    // 夹具默认：释放回执失败。
    let (state, _dir) = orphaned_running_state(
        runtime.clone(),
        UserAppOperationKind::Start,
        "op-orphan-release-fails",
        Some(0),
        Some(k8s_receipt("op-orphan-release-fails")),
    )
    .await;
    let running = settled(&state, "op-orphan-release-fails").await;
    reconcile_orphaned_running(&state, &running).await.unwrap();
    let record = settled(&state, "op-orphan-release-fails").await;
    assert_eq!(
        record.state,
        UserAppOperationState::Failed,
        "the record is terminal regardless"
    );
    assert!(
        state
            .userapp_store
            .get_operation_lease("fenced", "op-orphan-release-fails")
            .await
            .unwrap()
            .is_some(),
        "a failed release stays bound for the terminal lease discovery"
    );
    assert!(
        state
            .userapp_store
            .get_application("fenced")
            .await
            .unwrap()
            .unwrap()
            .active_operations
            .prod
            .is_none()
    );
}

/// 探针传输失败（fail-safe）：不判死、不收束，错误上抛交给扫描器的去重告警。
#[tokio::test]
async fn orphaned_running_probe_transport_failure_keeps_the_record() {
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.receipt_verdict.lock().expect("lock") = ReceiptVerdict::Transport;
    let (state, _dir) = orphaned_running_state(
        runtime,
        UserAppOperationKind::Start,
        "op-orphan-transport",
        Some(0),
        Some(k8s_receipt("op-orphan-transport")),
    )
    .await;
    let running = settled(&state, "op-orphan-transport").await;
    assert!(
        reconcile_orphaned_running(&state, &running).await.is_err(),
        "an unavailable probe is reported, never treated as death"
    );
    assert_eq!(
        settled(&state, "op-orphan-transport").await.state,
        UserAppOperationState::Running
    );
}

/// 没有租约回执的已认领记录（claim 与绑定之间执行者死亡）：只有自最近一次状态
/// 变更起超过收束宽限才算证明；宽限内保持。
#[tokio::test]
async fn orphaned_running_without_a_receipt_settles_only_beyond_the_grace() {
    let runtime = FenceRuntime::scenario(None, None);
    let (state, _dir) = orphaned_running_state(
        runtime.clone(),
        UserAppOperationKind::Start,
        "op-orphan-fresh",
        Some(3600),
        None,
    )
    .await;
    let running = settled(&state, "op-orphan-fresh").await;
    reconcile_orphaned_running(&state, &running).await.unwrap();
    assert_eq!(
        settled(&state, "op-orphan-fresh").await.state,
        UserAppOperationState::Running,
        "a recent claim without a receipt may still be binding its lease"
    );

    let (state, _dir) = orphaned_running_state(
        runtime,
        UserAppOperationKind::Start,
        "op-orphan-aged",
        Some(0),
        None,
    )
    .await;
    let running = settled(&state, "op-orphan-aged").await;
    reconcile_orphaned_running(&state, &running).await.unwrap();
    let record = settled(&state, "op-orphan-aged").await;
    assert_eq!(record.state, UserAppOperationState::Failed);
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["kind"],
        "no_receipt_beyond_grace"
    );
}

/// 离开当前快照的记录（并发推进/收束）不被处理。
#[tokio::test]
async fn orphaned_running_ignores_a_stale_snapshot() {
    let runtime = FenceRuntime::scenario(None, None);
    let (state, _dir) = orphaned_running_state(
        runtime,
        UserAppOperationKind::Start,
        "op-orphan-stale",
        Some(0),
        None,
    )
    .await;
    let mut stale = settled(&state, "op-orphan-stale").await;
    stale.revision += 7;
    reconcile_orphaned_running(&state, &stale).await.unwrap();
    assert_eq!(
        settled(&state, "op-orphan-stale").await.state,
        UserAppOperationState::Running
    );
}

/// 流量唤醒在 `traffic_wake_target`（已捕获唤醒写、尚未观察）时执行者消失、租约已
/// 过期：**不能**凭租约过期收束——那次唤醒写可能已派发，唤醒恢复协议要求先核对其
/// 结局（"no age/policy-based takeover of uncertain or foreign work"）。
#[tokio::test]
async fn a_captured_traffic_wake_is_never_settled_on_a_dead_lease_alone() {
    let runtime = FenceRuntime::scenario(None, None);
    runtime
        .compute_release_succeeds
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (state, _dir) = fence_state_on_store_wrapped(
        runtime.clone(),
        UserAppOperationKind::Start,
        "op-wake-captured",
        Some(0),
        Some(k8s_receipt("op-wake-captured")),
        TerminalSeed {
            state: UserAppOperationState::Running,
            step: "traffic_wake_target",
            checkpoint: None,
            checkpoint_from: Some(|running| {
                serde_json::json!({
                    "target": {
                        "context": {
                            "app_id": running.app_id,
                            "lifecycle_id": running.lifecycle_id,
                            "operation_id": running.operation_id,
                            "executor_id": running.executor_id,
                            "request_fingerprint": running.request_fingerprint,
                        },
                        "resource": {
                            "kind": "Deployment",
                            "name": "captureddeployment",
                            "uid": "capturedworkloaduid",
                            "resource_version": "1",
                        },
                    },
                })
            }),
            error_message: None,
        },
    )
    .await;
    let record = settled(&state, "op-wake-captured").await;
    assert!(
        record.is_traffic_wake(),
        "the fixture seeds a traffic wake with a captured write"
    );
    assert_eq!(record.state, UserAppOperationState::Running);

    reconcile_orphaned_running(&state, &record).await.unwrap();

    assert_eq!(
        settled(&state, "op-wake-captured").await,
        record,
        "a possibly dispatched wake write is left to the wake recovery protocol"
    );
    assert!(
        state
            .userapp_store
            .get_operation_lease("fenced", "op-wake-captured")
            .await
            .unwrap()
            .is_some(),
        "the captured write's lease binding is untouched"
    );
    assert!(runtime.released_receipts.lock().expect("leases").is_empty());
}

/// 真实认领形态的记录：admit → advance(Running, `claimed`, 空 checkpoint) → 可选绑定
/// 回执。与执行器的第一步完全一致（不带围栏种子的错误字段），用于"确定从未派发"的
/// 用例；回执族随记录的 scope 取（dev ↔ builder 族是绑定契约）。
pub(crate) async fn claimed_state(
    runtime: Arc<FenceRuntime>,
    kind: UserAppOperationKind,
    command: Option<UserAppControlCommand>,
    operation_id: &str,
    fence_settle_grace_secs: Option<u64>,
    bind_lease: bool,
) -> (
    Arc<AppState>,
    Arc<rcoder_storage::userapp_lifecycle::TursoUserAppStore>,
) {
    let metadata_dir = tempfile::tempdir().expect("metadata directory");
    let store = Arc::new(
        rcoder_storage::userapp_lifecycle::TursoUserAppStore::open_exclusive(
            &metadata_dir.path().join("userapp.turso.db"),
        )
        .await
        .expect("store"),
    );
    let state = runtime_state_with_config(
        runtime,
        store.clone(),
        crate::config::AppConfig {
            fence_settle_grace_secs,
            unclaimed_settle_grace_secs: fence_settle_grace_secs,
            ..Default::default()
        },
        app_manager::config::AppAccessMode::Docker,
    )
    .await;
    let lifecycle = store.ensure_identity("fenced").await.expect("identity");
    // 采用类受理时必须携带原始输入摘要（与执行器相同的受理形态）。
    let input = shared_types::UserAppExecutionInput::new("{}".into());
    let (fingerprint, input) = if kind == UserAppOperationKind::AdoptBuilder {
        (input.digest(), Some(&input))
    } else {
        ("cd".repeat(32), None)
    };
    let admitted = store
        .admit_with_input(
            &UserAppAdmission {
                app_id: "fenced".into(),
                lifecycle_id: Some(lifecycle.lifecycle_id.clone()),
                operation_id: operation_id.into(),
                request_id: Some(format!("req-{operation_id}")),
                request_fingerprint: fingerprint,
                kind,
                command,
                metadata: None,
                runtime_policy_on_success: None,
            },
            input,
        )
        .await
        .expect("admit");
    let record = match admitted {
        UserAppAdmissionOutcome::Accepted(record) => record,
        other => panic!("unexpected admission: {other:?}"),
    };
    store
        .advance(&UserAppOperationProgress {
            app_id: record.app_id.clone(),
            lifecycle_id: record.lifecycle_id.clone(),
            operation_id: record.operation_id.clone(),
            expected_revision: record.revision,
            executor_id: "executor-fenced".into(),
            state: UserAppOperationState::Running,
            step: "claimed".into(),
            checkpoint: serde_json::Value::Null,
            error_code: None,
            error_message: None,
        })
        .await
        .expect("claim");
    if bind_lease {
        let dev = record.scope == shared_types::UserAppOperationScope::Dev;
        store
            .bind_operation_lease(
                &shared_types::UserAppExecutionContext {
                    app_id: "fenced".into(),
                    lifecycle_id: lifecycle.lifecycle_id.clone(),
                    operation_id: operation_id.into(),
                    executor_id: "executor-fenced".into(),
                    request_fingerprint: record.request_fingerprint.clone(),
                },
                &shared_types::UserAppOperationLeaseReceipt::Kubernetes {
                    service_type: if dev {
                        ServiceType::UserappBuilder
                    } else {
                        ServiceType::Userapp
                    },
                    namespace: "test-ns".into(),
                    name: format!(
                        "rcoder-operation-{}-{operation_id}",
                        if dev { "builder" } else { "prod" }
                    ),
                    uid: "lease-uid".into(),
                    resource_version: "1".into(),
                    token: "lease-token".into(),
                },
            )
            .await
            .expect("bind lease");
    }
    // TempDir 必须活过测试（与 fence_state_on_store_wrapped 同一处理）。
    std::mem::forget(metadata_dir);
    (state, store)
}

async fn no_slots(state: &Arc<AppState>) -> bool {
    let app = state
        .userapp_store
        .get_application("fenced")
        .await
        .expect("read")
        .expect("app");
    app.active_operations.dev.is_none()
        && app.active_operations.prod.is_none()
        && app.active_operations.application.is_none()
}

/// 流量唤醒死在认领之后、捕获目标之前（`claimed` + 空 checkpoint）：确定从未派发，
/// 租约过期即收束、与宽限无关。不收束的后果比 521 更直接——serving 侧恢复遇到非空
/// 的 prod 槽位一律拒绝，应用会被自己的死唤醒记录堵死。
#[tokio::test]
async fn a_claimed_traffic_wake_whose_executor_vanished_settles_and_reopens_the_app() {
    let runtime = FenceRuntime::scenario(None, None);
    runtime
        .compute_release_succeeds
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (state, _store) = claimed_state(
        runtime.clone(),
        UserAppOperationKind::Start,
        Some(UserAppControlCommand::Start { traffic: true }),
        "op-wake-claimed",
        Some(3600),
        true,
    )
    .await;
    let record = settled(&state, "op-wake-claimed").await;
    assert!(
        record.is_traffic_wake() && record.never_dispatched(),
        "the fixture seeds a traffic wake that never dispatched"
    );

    reconcile_orphaned_running(&state, &record).await.unwrap();

    let record = settled(&state, "op-wake-claimed").await;
    assert_eq!(
        record.state,
        UserAppOperationState::Failed,
        "never manufacture success"
    );
    assert_eq!(record.step, "claimed");
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["kind"],
        "lease_expired"
    );
    assert_eq!(
        record.error_code.as_deref(),
        Some("ERR_OPERATION_RECOVERY"),
        "no prior error: the settlement names its own reason"
    );
    assert!(
        state
            .userapp_store
            .get_operation_lease("fenced", "op-wake-claimed")
            .await
            .unwrap()
            .is_none(),
        "the lease binding is forgotten after the release"
    );
    assert_eq!(runtime.released_receipts.lock().expect("leases").len(), 1);
    assert!(no_slots(&state).await, "the prod slot is released");

    // 原入口可重复使用：下一次流量唤醒被正常受理。
    let next = UserAppAdmission {
        app_id: "fenced".into(),
        lifecycle_id: Some(record.lifecycle_id.clone()),
        operation_id: "op-wake-next".into(),
        request_id: Some("req-op-wake-next".into()),
        request_fingerprint: "ef".repeat(32),
        kind: UserAppOperationKind::Start,
        command: Some(UserAppControlCommand::Start { traffic: true }),
        metadata: None,
        runtime_policy_on_success: None,
    };
    assert!(matches!(
        state.userapp_store.admit(&next).await.unwrap(),
        UserAppAdmissionOutcome::Accepted(_)
    ));
}

/// 有自有权威协议的 kind 死在 `claimed` + 空 checkpoint：没有任何已派发的写需要核对，
/// 持有者死亡证明即足够——与执行器自身的失败路径（`OwnedOperation::fail` 在同一判定下
/// 直接 Failed）一致。逐个 kind 验证领域层的终态校验确实接受这种收束：哪个 kind 被
/// 拒绝，这里会直接失败，而不是留到线上变成永久失败的恢复循环。
#[tokio::test]
async fn every_protocol_owning_kind_settles_once_it_provably_never_dispatched() {
    let commands = protocol_owning_commands();
    for (index, (kind, command)) in commands.into_iter().enumerate() {
        let runtime = FenceRuntime::scenario(None, None);
        runtime
            .compute_release_succeeds
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let operation_id = format!("op-never-{index}");
        let (state, _store) =
            claimed_state(runtime, kind, command, &operation_id, Some(3600), true).await;
        let record = settled(&state, &operation_id).await;
        assert!(record.never_dispatched(), "{kind:?}");
        assert!(orphan_settlement_allowed(&record), "{kind:?}");
        reconcile_orphaned_running(&state, &record)
            .await
            .unwrap_or_else(|error| panic!("{kind:?}: {error:#}"));
        let record = settled(&state, &operation_id).await;
        assert_eq!(record.state, UserAppOperationState::Failed, "{kind:?}");
        assert!(
            no_slots(&state).await,
            "{kind:?}: the admission slot is released"
        );
    }
}

/// 有自有权威协议的 kind 离开"确定从未派发"之后：租约过期不是收束依据，保持。
/// 数据库密码流程是最隐蔽的形态——步骤一直是 `claimed`，但 checkpoint 已依次落下
/// `Captured` / `WriteSubmitted` 证据，`WriteSubmitted` 之后 SQL 可能已在途。
#[tokio::test]
async fn a_protocol_owning_record_with_dispatched_evidence_is_never_settled() {
    let runtime = FenceRuntime::scenario(None, None);
    runtime
        .compute_release_succeeds
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (state, store) = claimed_state(
        runtime.clone(),
        UserAppOperationKind::ResetProdDatabasePassword,
        Some(UserAppControlCommand::ResetDatabasePassword {
            production: true,
            username: "app".into(),
        }),
        "op-reset-dispatched",
        Some(0),
        true,
    )
    .await;
    // 真实流程：claimed（空）→ Captured 证据（只读预检前）→ WriteSubmitted 证据 → SQL。
    let password_evidence =
        |record: &UserAppOperationRecord, stage: shared_types::DatabasePasswordStage| {
            serde_json::to_value(shared_types::DatabasePasswordEvidence {
                receipt_protocol: Some(1),
                context: shared_types::UserAppExecutionContext {
                    app_id: record.app_id.clone(),
                    lifecycle_id: record.lifecycle_id.clone(),
                    operation_id: record.operation_id.clone(),
                    executor_id: record.executor_id.clone().expect("claimed"),
                    request_fingerprint: record.request_fingerprint.clone(),
                },
                username: "app".into(),
                target: shared_types::DatabasePasswordTarget::Prod(
                    shared_types::RuntimeConfigurationTarget {
                        physical_uid: "pod-uid".into(),
                        deployment_generation: "7".into(),
                    },
                ),
                stage,
            })
            .expect("evidence")
        };
    let mut record = settled(&state, "op-reset-dispatched").await;
    assert!(
        record.never_dispatched(),
        "nothing is dispatched at the bare claim"
    );
    for stage in [
        shared_types::DatabasePasswordStage::Captured,
        shared_types::DatabasePasswordStage::WriteSubmitted,
    ] {
        record = store
            .advance(&UserAppOperationProgress {
                app_id: record.app_id.clone(),
                lifecycle_id: record.lifecycle_id.clone(),
                operation_id: record.operation_id.clone(),
                expected_revision: record.revision,
                executor_id: record.executor_id.clone().expect("claimed"),
                state: UserAppOperationState::Running,
                step: "claimed".into(),
                checkpoint: password_evidence(&record, stage),
                error_code: None,
                error_message: None,
            })
            .await
            .expect("password evidence");
    }
    assert_eq!(record.step, "claimed");
    assert!(
        !record.never_dispatched(),
        "the SQL write may be in flight although the step is still `claimed`"
    );

    reconcile_orphaned_running(&state, &record).await.unwrap();

    assert_eq!(
        settled(&state, "op-reset-dispatched").await,
        record,
        "an in-flight SQL write is left to the database write fence protocol"
    );
    assert!(runtime.released_receipts.lock().expect("leases").is_empty());

    // 热部署离开 `claimed` 之后同样保持（热执行/收敛步骤另有 step 级恢复器）。
    let (state, _dir) = orphaned_running_state(
        runtime,
        UserAppOperationKind::HotDeploy,
        "op-hot-later",
        Some(0),
        Some(k8s_receipt("op-hot-later")),
    )
    .await;
    let record = settled(&state, "op-hot-later").await;
    reconcile_orphaned_running(&state, &record).await.unwrap();
    assert_eq!(
        settled(&state, "op-hot-later").await,
        record,
        "a hot deployment past its claim keeps its own recovery protocol"
    );
}

/// `AdoptApplication` 不在此表：`userapp_operations` 的 `operation_scope` CHECK 约束
/// prod 列表自引入起就没有 `'adopt_application'`，真实存储上受理即被拒绝（既有缺陷，
/// 与本改动无关，已单独上报）；它的收束判定由纯白名单用例覆盖。
fn protocol_owning_commands() -> [(UserAppOperationKind, Option<UserAppControlCommand>); 12] {
    [
        (UserAppOperationKind::AdoptBuilder, None),
        (UserAppOperationKind::HotDeploy, None),
        (
            UserAppOperationKind::DeleteCompute,
            Some(UserAppControlCommand::DeleteResources {
                purge: false,
                expected_resource_version: None,
            }),
        ),
        (
            UserAppOperationKind::PurgeResources,
            Some(UserAppControlCommand::DeleteResources {
                purge: true,
                expected_resource_version: None,
            }),
        ),
        (
            UserAppOperationKind::DeleteApplication,
            Some(UserAppControlCommand::DeleteApplication),
        ),
        (
            UserAppOperationKind::DestroyDevStorage,
            Some(UserAppControlCommand::DestroyStorage { production: false }),
        ),
        (
            UserAppOperationKind::DestroyProdStorage,
            Some(UserAppControlCommand::DestroyStorage { production: true }),
        ),
        (
            UserAppOperationKind::ClearDevStorage,
            Some(UserAppControlCommand::ClearStorage { production: false }),
        ),
        (
            UserAppOperationKind::ClearProdStorage,
            Some(UserAppControlCommand::ClearStorage { production: true }),
        ),
        (
            UserAppOperationKind::ResetDevDatabasePassword,
            Some(UserAppControlCommand::ResetDatabasePassword {
                production: false,
                username: "app".into(),
            }),
        ),
        (
            UserAppOperationKind::ResetProdDatabasePassword,
            Some(UserAppControlCommand::ResetDatabasePassword {
                production: true,
                username: "app".into(),
            }),
        ),
        (
            UserAppOperationKind::PrepareProdDatabase,
            Some(UserAppControlCommand::PrepareProdDatabase),
        ),
    ]
}

/// 收束白名单是穷尽决定，且按形态分两档：
/// - **确定从未派发**（`claimed` + 空 checkpoint）：任何 kind 都没有需要核对的已派发写，
///   持有者死亡证明即足够；
/// - **离开 `claimed` 之后**：只有没有自有权威协议的 kind 才开放；删除/存储/数据库族、
///   采用、热部署与流量唤醒各有需要先核对结局的写。
#[test]
fn orphan_settlement_allowlist_decides_every_kind_in_both_shapes() {
    use shared_types::UserAppOperationScope as Scope;
    use shared_types::UserAppOperationState as State;
    let record = |kind: UserAppOperationKind,
                  command: Option<UserAppControlCommand>,
                  step: &str,
                  checkpoint: serde_json::Value| {
        UserAppOperationRecord {
            runtime_policy_on_success: None,
            command,
            admitted_metadata: None,
            operation_id: "op".into(),
            app_id: "app".into(),
            lifecycle_id: "lifecycle".into(),
            request_id: Some("request".into()),
            request_fingerprint: "ab".repeat(32),
            kind,
            scope: Scope::Prod,
            state: State::Running,
            revision: 3,
            executor_id: Some("executor".into()),
            step: step.into(),
            checkpoint,
            error_code: None,
            error_message: None,
            created_at: chrono::Utc::now(),
        }
    };
    let wake = Some(UserAppControlCommand::Start { traffic: true });
    let dispatched = serde_json::json!({"captured": "target"});
    for (kind, own_protocol) in [
        (UserAppOperationKind::EnsureBuilder, false),
        (UserAppOperationKind::Start, false),
        (UserAppOperationKind::StartDeployment, false),
        (UserAppOperationKind::RestartDeployment, false),
        (UserAppOperationKind::Create, false),
        (UserAppOperationKind::Update, false),
        (UserAppOperationKind::Restart, false),
        (UserAppOperationKind::Stop, false),
        (UserAppOperationKind::SetRecyclePolicy, false),
        (UserAppOperationKind::StopBuilder, false),
        (UserAppOperationKind::RestartBuilder, false),
        (UserAppOperationKind::AdoptBuilder, true),
        (UserAppOperationKind::AdoptApplication, true),
        (UserAppOperationKind::HotDeploy, true),
        (UserAppOperationKind::DeleteCompute, true),
        (UserAppOperationKind::PurgeResources, true),
        (UserAppOperationKind::DeleteApplication, true),
        (UserAppOperationKind::DestroyDevStorage, true),
        (UserAppOperationKind::DestroyProdStorage, true),
        (UserAppOperationKind::ClearDevStorage, true),
        (UserAppOperationKind::ClearProdStorage, true),
        (UserAppOperationKind::ResetDevDatabasePassword, true),
        (UserAppOperationKind::ResetProdDatabasePassword, true),
        (UserAppOperationKind::PrepareProdDatabase, true),
    ] {
        // 确定从未派发：任何 kind 都开放（流量唤醒亦然）。
        assert!(
            orphan_settlement_allowed(&record(kind, None, "claimed", serde_json::Value::Null)),
            "{kind:?}: a claim that never dispatched carries no protocol to honour"
        );
        assert!(
            orphan_settlement_allowed(&record(
                kind,
                wake.clone(),
                "claimed",
                serde_json::Value::Null
            )) || kind != UserAppOperationKind::Start,
            "{kind:?}: an undispatched traffic wake is settleable"
        );
        // 离开 claimed 之后：只有没有自有权威协议的 kind 才开放。
        assert_eq!(
            orphan_settlement_allowed(&record(kind, None, "runtime_updated", dispatched.clone())),
            !own_protocol,
            "{kind:?}"
        );
    }
    // 流量唤醒离开 claimed 之后一律不开放（旧版本在 traffic_wake_target 即可能有
    // PVC 写在途，checkpoint 形状无法区分版本；observing 另有超时恢复）。
    for step in [
        "traffic_wake_target",
        shared_types::TRAFFIC_WAKE_WRITE_STEP,
        "traffic_wake_observing",
    ] {
        assert!(
            !orphan_settlement_allowed(&record(
                UserAppOperationKind::Start,
                wake.clone(),
                step,
                serde_json::json!({"target": {"resource": "Deployment"}}),
            )),
            "{step}"
        );
    }
    // 普通启动不受流量唤醒规则影响。
    assert!(orphan_settlement_allowed(&record(
        UserAppOperationKind::Start,
        Some(UserAppControlCommand::Start { traffic: false }),
        "runtime_updated",
        dispatched.clone(),
    )));
    assert!(orphan_settlement_allowed(&record(
        UserAppOperationKind::Start,
        None,
        "runtime_updated",
        dispatched,
    )));
    // 步骤仍是 `claimed` 但已落证据（数据库密码流程的 WriteSubmitted）不算"从未派发"。
    assert!(!orphan_settlement_allowed(&record(
        UserAppOperationKind::ResetProdDatabasePassword,
        None,
        "claimed",
        serde_json::json!({"stage": "WriteSubmitted"}),
    )));
}

/// 替换判定是纯身份比较：执行上下文、workload UID、Pod UID 任一不同即为"已被替换"，
/// 全部一致才不是。Pod 重建、Pod 消失 / 新出现、STS 重建、执行者变更都被识别；判定
/// 不触发任何运行时变更，也不会把"尚未就绪"误判成替换。
#[test]
fn creation_target_replaced_recognizes_every_physical_identity_change() {
    let running = UserAppOperationRecord {
        runtime_policy_on_success: None,
        command: None,
        admitted_metadata: None,
        operation_id: "op-identity".into(),
        app_id: "fenced".into(),
        lifecycle_id: "lifecycle-1".into(),
        request_id: Some("request-identity".into()),
        request_fingerprint: "ab".repeat(32),
        kind: UserAppOperationKind::EnsureBuilder,
        scope: shared_types::UserAppOperationScope::Dev,
        state: UserAppOperationState::RecoveryRequired,
        revision: 2,
        executor_id: Some("executor-1".into()),
        step: "builder_created_observed".into(),
        checkpoint: serde_json::Value::Null,
        error_code: None,
        error_message: None,
        created_at: chrono::Utc::now(),
    };
    let evidence: shared_types::BuilderCreationEvidence =
        serde_json::from_value(creation_evidence(&running, "pod-a"))
            .expect("evidence deserializes");
    let recorded = evidence.target.clone();
    assert!(
        !creation_target_replaced(&evidence, &recorded),
        "an unchanged target is not a replacement"
    );

    // Pod 重建：同名、新 UID。
    let mut current = recorded.clone();
    current.pod.as_mut().expect("recorded pod").uid = "pod-b".into();
    assert!(
        creation_target_replaced(&evidence, &current),
        "a recreated pod"
    );
    // Pod 消失 / 现场不再报告该 Pod。
    current.pod = None;
    assert!(
        creation_target_replaced(&evidence, &current),
        "a missing pod"
    );
    // 记录时没有 Pod、现场出现了 Pod，同样是目标变化。
    let mut without_pod = evidence.clone();
    without_pod.target.pod = None;
    assert!(
        creation_target_replaced(&without_pod, &recorded),
        "a pod appeared"
    );
    // STS 重建：workload UID 变化，Pod UID 恰好相同也不算匹配。
    let mut current = recorded.clone();
    current.workload.as_mut().expect("recorded workload").uid = "builder-uid-new".into();
    assert!(
        creation_target_replaced(&evidence, &current),
        "a recreated StatefulSet"
    );
    // 执行者变更（另一次尝试的上下文）。
    let mut current = recorded.clone();
    current.context.executor_id = "executor-2".into();
    assert!(
        creation_target_replaced(&evidence, &current),
        "a different executor context"
    );
}
