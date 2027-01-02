//! ContainerRuntime trait 定义
//!
//! 阶段3 ISP 拆分: 原 `ContainerRuntime` 32 方法拆为 3 个聚焦子 trait + 1 个聚合 super-trait:
//! - [`AgentContainerRuntime`] (Group A, 13): agent 容器生命周期 (create/stop/find/list/health).
//! - [`WorkspaceRuntime`]    (Group B, 8):  workspace/file-server PVC 解析 (resolve/ensure/resize/destroy).
//! - [`UserAppDeploymentRuntime`] (Group C, 14): Userapp Deployment CRUD (create/patch/scale/logs/exec).
//! - [`ContainerRuntime`]:    聚合 super-trait = A + B + C; 旧调用点零改 (`Arc<dyn ContainerRuntime>`).
//! - [`UserAppRuntime`]:      B + C 视图; 供 app_manager 收紧 (不需 agent 能力).
//!
//! 默认实现逐字照搬原 trait; K8s/Docker 各自的 override 也保留原 method body.

use async_trait::async_trait;
use shared_types::{ContainerBasicInfo, ServiceType};

use super::container_params::ContainerCreateParams;
use super::types::{
    AgentPodDiagnostic, AgentWorkloadObservation, AppEventInfo, ContainerLogEntry,
    ContainerRuntimeError, ContainerRuntimeResult, ContainerRuntimeStatus, ContainerSpecSnapshot,
    DeploymentStatus, ExecResult, LogDirectoryMounts, ReclaimPermit, ReclaimRefused,
    RemovedContainerInfo, ResourceUsage, RuntimeContainerInfo, StorageResizeOutcome,
};

// mpsc 仍在 lib.rs re-export（`container_runtime_api::mpsc::Receiver` 被 docker_manager /
// app_manager 多处使用，trait 方法 stream_app_logs 用到）
pub use tokio::sync::mpsc;

/// Observe the submission boundary of each runtime write in a traffic wake.
/// Reads and local preparation stay outside that boundary.
#[async_trait]
pub trait UserAppWakeWrites: Send {
    async fn before_write(
        &mut self,
        resource: &shared_types::AppResourceIdentity,
    ) -> ContainerRuntimeResult<()>;

    /// The reply confirms the write, or proves that it was rejected.
    fn write_finished(&mut self);
}

// ============================================================================
// Group A — AgentContainerRuntime (13 方法)
// agent 容器生命周期: create / find / stop / list / health / sync / inplace-restart.
// 三个 *_by_identifier 方法保留行为默认实现 (委派 find / get_container_info / stop_container).
// ============================================================================

/// Agent 容器生命周期运行时 (Group A)。
///
/// 用于 rcoder 主服务对 agent pod/container (WebAgentRunner / ComputerAgentRunner) 的管理。
/// 不含 Userapp Deployment 或 workspace PVC 解析能力。
#[async_trait]
pub trait AgentContainerRuntime: Send + Sync {
    fn agent_workload_namespace(&self) -> String {
        "unsupported".into()
    }
    fn agent_workload_name(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
    ) -> ContainerRuntimeResult<String> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Agent workload naming is unsupported".into(),
        ))
    }
    /// Read actual managed resources, including controllers/Services without Pods.
    async fn agent_resource_inventory(
        &self,
    ) -> ContainerRuntimeResult<Vec<crate::AgentStopSnapshot>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Agent resource inventory is unsupported".into(),
        ))
    }
    async fn capture_agent_stop(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
    ) -> ContainerRuntimeResult<crate::AgentStopSnapshot> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Captured Agent retirement is unsupported".into(),
        ))
    }
    /// Positively prove no compute remains at the canonical name or captured
    /// physical identity. Lookup None, unready Pods and API errors are not proof.
    async fn agent_compute_absent(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
        _registered: &ContainerBasicInfo,
    ) -> ContainerRuntimeResult<bool> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Authoritative Agent absence observation is unsupported".into(),
        ))
    }
    /// Delete only original identities and versions; never refresh a failed target.
    async fn stop_captured_agent(
        &self,
        _snapshot: &crate::AgentStopSnapshot,
    ) -> ContainerRuntimeResult<crate::AgentStopOutcome> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Captured Agent retirement is unsupported".into(),
        ))
    }
    /// Automatic callers qualify empty remnants or idle Docker agents through
    /// activity, canonical-reference and deployment-owned workspace checks.
    async fn retire_agent_remnants(
        &self,
        _snapshot: &crate::AgentStopSnapshot,
    ) -> ContainerRuntimeResult<crate::AgentStopOutcome> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Agent remnant retirement is unsupported".into(),
        ))
    }
    /// Fence a delayed old DELETE before reusing actual resources. The caller
    /// holds its current admission guard. This never changes a Pod template.
    async fn refresh_agent_retirement_fence(
        &self,
        _snapshot: &crate::AgentStopSnapshot,
    ) -> ContainerRuntimeResult<crate::AgentStopSnapshot> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Agent retirement fencing is unsupported".into(),
        ))
    }
    async fn agent_resource_events(
        &self,
        _shutdown: tokio_util::sync::CancellationToken,
        _interval: std::time::Duration,
    ) -> ContainerRuntimeResult<crate::AgentResourceEvents> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Agent resource events are unsupported".into(),
        ))
    }
    /// 命名空间级 Pod 概览观测（`/computer/pod/overview` 数据源）。
    ///
    /// 采集当前 namespace（k8s）/ 本 daemon（docker）内**全部**容器/Pod 的
    /// 规格、健康与最近事件。分区失败以 `degraded` 标注（事件/卷），
    /// 列表本身失败返回 Err——没有列表这个查询没有意义。
    ///
    /// 容器已不存在时，探测它**最近一次终止**的证据。
    ///
    /// 场景：docker 下**auto_remove 的容器**退出即被删除，`inspect` 无从
    /// 查询；但 daemon 的**事件历史仍在**，其中 `oom` 事件是 Docker 专为
    /// cgroup OOM 发出的（比 exitCode 可靠——137 同样来自 SIGKILL）。
    /// ⚠️ agent 容器已不再 auto_remove（停止后保留 10 分钟，见 B1），
    /// 对它们 `inspect` 通常还能直接读到；本方法是**容器真被删掉**时的
    /// 兜底，不再是 agent 的常规路径。k8s 不需要本方法（Pod 保留
    /// terminated 状态）。
    ///
    /// 返回 `None` = 事件窗口内查不到（超出回放条数/时间窗，或从未运行过）。
    /// 默认实现返回 `None`（老实现/测试替身行为不变）。
    async fn container_termination_history(
        &self,
        _identifier: &str,
    ) -> ContainerRuntimeResult<Option<crate::LastTermination>> {
        Ok(None)
    }

    /// 单容器健康快照（`/computer/pod/health`，供前端轮询）。
    ///
    /// 只查**一个**容器：k8s 单 Pod GET、docker inspect(+events)。刻意不复用
    /// `observe_namespace_pods`（那是 namespace 全量 list，为一个容器付 48 个
    /// 的成本）。默认 Unsupported——老实现/测试替身行为不变。
    async fn container_health(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Option<crate::ContainerHealth>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "container health is unsupported by this runtime".to_string(),
        ))
    }

    /// 默认 Unsupported：老实现与测试替身行为不变；调用方（overview
    /// handler）把它映射为 503 + `error_detail`，不静默返回空。
    async fn observe_namespace_pods(
        &self,
        _events_limit: usize,
    ) -> ContainerRuntimeResult<crate::pod_overview::PodOverviewSnapshot> {
        Err(ContainerRuntimeError::ConfigurationError(
            "pod overview is unsupported by this runtime".into(),
        ))
    }

    /// Create and start a container
    async fn create_container(
        &self,
        params: ContainerCreateParams,
    ) -> ContainerRuntimeResult<ContainerBasicInfo>;

    /// Verify a fresh Agent workload replacement without stopping, creating or
    /// modifying resources. A cached address or a same-named workload is not
    /// sufficient. Unsupported backends retain their ordinary registration path.
    async fn verify_agent_replacement(
        &self,
        _params: &ContainerCreateParams,
        _previous: Option<&ContainerBasicInfo>,
        _replacement: &ContainerBasicInfo,
    ) -> ContainerRuntimeResult<super::types::VerifiedAgentReplacement> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Verified Agent workload replacement is unsupported".into(),
        ))
    }

    /// Stop only the captured Agent physical instance. Implementations must
    /// never resolve a later same-named resource as a replacement delete target.
    async fn stop_agent_container_if_matches(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
        _expected_container_id: &str,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Captured Agent stop is unsupported".into(),
        ))
    }

    async fn acquire_builder_operation(
        &self,
        _app_id: &str,
    ) -> ContainerRuntimeResult<Box<dyn shared_types::AppOperationLease>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "builder operation lease unsupported".into(),
        ))
    }
    async fn capture_builder_deletion(
        &self,
        _app_id: &str,
    ) -> ContainerRuntimeResult<shared_types::BuilderDeletionSnapshot> {
        Err(ContainerRuntimeError::ConfigurationError(
            "identity-bound builder deletion unsupported".into(),
        ))
    }

    /// Observe/fence the original captured deletion after its durable executor
    /// was revoked. Does not delete resources or grant continuation authority.
    async fn inspect_builder_deletion(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _receipt: Option<&shared_types::UserAppOperationLeaseReceipt>,
        _snapshot: &shared_types::BuilderDeletionSnapshot,
    ) -> ContainerRuntimeResult<shared_types::DeletionInspection> {
        Ok(shared_types::DeletionInspection::Unknown(
            "Builder deletion inspection is unsupported".into(),
        ))
    }

    /// 按 app 维度枚举全部 builder 实例 identifier（协作模型多实例——同 app
    /// 每用户独立容器，复合键 `{user_id}-{app_id}`）。destroy 链清盘用：
    /// owner 实例之外还要清扫全部协作者实例及其 PVC。
    /// K8s 按 `rcoder.io/app-id` label（STS + PVC）；Docker 按容器名前缀解析。
    /// 默认空（后端不支持时 destroy 仅覆盖 owner 实例，调用方自行告警）。
    async fn find_builder_instances(&self, _app_id: &str) -> ContainerRuntimeResult<Vec<String>> {
        Ok(Vec::new())
    }
    async fn delete_builder_snapshot(
        &self,
        _snapshot: &shared_types::BuilderDeletionSnapshot,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "identity-bound builder deletion unsupported".into(),
        ))
    }

    async fn inspect_builder_workspace(
        &self,
        _snapshot: &shared_types::BuilderDeletionSnapshot,
        _context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<shared_types::UserAppBuilderWorkspaceEndpoint> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Physical builder workspace inspection is unsupported".into(),
        ))
    }

    /// Read-only inspection for explicit adoption. It must verify immutable
    /// physical identity and owner; missing lifecycle metadata is allowed here.
    /// Read-only candidate identity, including a scaled-to-zero StatefulSet.
    /// Missing lifecycle labels do not authorize writes; callers must retrieve
    /// the durable binding and revalidate through capture_bound_builder_control.
    async fn inspect_builder_candidate(
        &self,
        _context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<shared_types::BuilderControlTarget> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Builder candidate inspection is unsupported".into(),
        ))
    }

    async fn capture_builder_adoption(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _expected_container_id: &str,
    ) -> ContainerRuntimeResult<shared_types::BuilderControlTarget> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Explicit builder adoption is unsupported".into(),
        ))
    }
    async fn capture_bound_builder_control(
        &self,
        context: &shared_types::UserAppExecutionContext,
        binding: Option<&shared_types::UserAppResourceBinding>,
    ) -> ContainerRuntimeResult<shared_types::BuilderControlTarget> {
        if binding.is_some() {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Physical builder bindings are unsupported".into(),
            ));
        }
        self.capture_builder_control(context).await
    }

    /// Recover an original successful create response from a durable runtime
    /// receipt. May release only that receipt's original inactive lease; never
    /// create/start resources or infer success from a same-named container.
    /// A durable cancellation acknowledgement returns `CreationCancelled`
    /// only after its original lease was released. It does not imply resource
    /// absence and must never be converted into a successful creation.
    async fn recover_builder_creation(
        &self,
        _context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<Option<shared_types::BuilderCreationEvidence>> {
        Ok(None)
    }

    /// Read-only authority observation for a historical EnsureBuilder whose
    /// creation receipt was never persisted (stale `Running` record, dead
    /// executor). Discovers the native operation mutex by durable identity
    /// only; `ExpiredOriginal`/`Absent` are candidates for a retained physical
    /// handoff before durable settlement, never a success or death proof alone.
    /// Transport errors propagate and must leave the record unsettled.
    async fn observe_unbound_builder_creation_authority(
        &self,
        _context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<super::types::UnboundBuilderCreationAuthority> {
        Ok(super::types::UnboundBuilderCreationAuthority::Unsupported)
    }

    /// Inspect an identity-bound orphan Pod for compute-only Stop. No adoption,
    /// storage mutation or controller creation is authorized by this witness.
    async fn capture_builder_orphan_stop(
        &self,
        _context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<Option<shared_types::BuilderOrphanStopTarget>> {
        Ok(None)
    }
    /// Read-only candidate discovery; missing native metadata still requires
    /// revalidation with a durable physical binding before a stop is allowed.
    async fn inspect_builder_orphan_stop(
        &self,
        context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<Option<shared_types::BuilderOrphanStopTarget>> {
        self.capture_builder_orphan_stop(context).await
    }
    async fn capture_bound_builder_orphan_stop(
        &self,
        context: &shared_types::UserAppExecutionContext,
        binding: Option<&shared_types::UserAppResourceBinding>,
    ) -> ContainerRuntimeResult<Option<shared_types::BuilderOrphanStopTarget>> {
        if binding.is_some() {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Orphan physical bindings are unsupported".into(),
            ));
        }
        self.capture_builder_orphan_stop(context).await
    }
    async fn stop_builder_orphan(
        &self,
        _target: &shared_types::BuilderOrphanStopTarget,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Orphan builder stop is unsupported".into(),
        ))
    }
    async fn confirm_builder_orphan_stopped(
        &self,
        _target: &shared_types::BuilderOrphanStopTarget,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    async fn capture_builder_control(
        &self,
        _context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<shared_types::BuilderControlTarget> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Identity-bound builder controls are unsupported".into(),
        ))
    }

    /// Prove that the builder controller and all executable instances are
    /// absent after the caller has fenced and drained the original operation.
    /// Discovery without a Pod, or a target eligible for replacement, is not
    /// physical absence. Unsupported backends retain the fence by returning false.
    async fn builder_compute_absent(
        &self,
        _context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    /// Execute only in the captured builder. Callers retain the durable operation
    /// and runtime lease; no name-based fallback is permitted on target mismatch.
    async fn exec_builder_control_target(
        &self,
        _target: &shared_types::BuilderControlTarget,
        _command: Vec<String>,
    ) -> ContainerRuntimeResult<ExecResult> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Identity-bound builder execution is unsupported".into(),
        ))
    }

    async fn apply_builder_control(
        &self,
        _target: &shared_types::BuilderControlTarget,
        _restart: bool,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Identity-bound builder controls are unsupported".into(),
        ))
    }

    /// Observe an atomic stop receipt and absence of the captured builder's Pods.
    /// Unsupported backends cannot infer completion from a stopped-looking state.
    async fn reconcile_builder_compute_stop(
        &self,
        _target: &shared_types::BuilderControlTarget,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    /// Read-only original-result classification. A stopped-looking container
    /// without its real Stop acknowledgement is never enough.
    async fn observe_builder_restart_stop(
        &self,
        _target: &shared_types::BuilderControlTarget,
    ) -> ContainerRuntimeResult<Option<shared_types::BuilderRestartStopKind>> {
        Ok(None)
    }

    /// Read actual stopped compute, including an external stop without a
    /// platform receipt. This does not authorize a write or retire a lease.
    /// Pending/restarting resources cannot be treated as stopped.
    async fn observe_builder_compute_stopped(
        &self,
        _target: &shared_types::BuilderControlTarget,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    /// Positive RUNNING observation of the captured workload: the exact
    /// captured controller currently declares at least one replica. Unlike
    /// the start reconciliation this requires no per-operation receipt, so a
    /// healthy instance started by a PREVIOUS operation still observes as
    /// running. Read-only; never authorizes a write. `Ok(false)` covers
    /// stopped, terminating and absent shapes — only a positive result is
    /// evidence of running.
    async fn observe_builder_compute_running(
        &self,
        _target: &shared_types::BuilderControlTarget,
    ) -> ContainerRuntimeResult<bool> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Builder running observation is unsupported".into(),
        ))
    }

    fn supports_builder_compute_fencing(&self) -> bool {
        false
    }

    /// Causal acknowledgement of a completed Docker API call. This is for
    /// draining superseded work, not for claiming current service readiness.
    async fn builder_compute_write_acknowledged(
        &self,
        _target: &shared_types::BuilderControlTarget,
        _starting: bool,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    /// Read an immutable completed creation under its original receipt. This
    /// never creates, retries or adopts a builder, and verifies the original
    /// lease identity as well as the currently running physical resources.
    async fn observe_completed_builder_creation(
        &self,
        _target: &shared_types::BuilderControlTarget,
        _receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        Ok(None)
    }

    /// Confirm missing builder compute and no live native creation holder.
    /// Used only to reconcile an acknowledged pre-creation failure.
    async fn verify_absent_builder_recovery(
        &self,
        _context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    /// Capture private original configuration before a compute-only restart.
    async fn archive_builder_restart(
        &self,
        _target: &shared_types::BuilderControlTarget,
    ) -> ContainerRuntimeResult<Option<shared_types::BuilderRestartTemplate>> {
        Ok(None)
    }

    /// Recapture the same retained stopped builder when its historical archive
    /// is unreadable. This only saves configuration; the caller must retain the
    /// original operation lease, validate its volume witnesses, and persist the
    /// replacement reference before any compute restore. Unsupported backends
    /// cannot infer this capability from an absent or pending resource.
    async fn recapture_stopped_builder_restart(
        &self,
        _target: &shared_types::BuilderControlTarget,
    ) -> ContainerRuntimeResult<shared_types::BuilderRestartTemplate> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Stopped builder restart recapture is unsupported".into(),
        ))
    }

    /// Observe the private archive referenced by an existing checkpoint.
    /// `Some(false)` identifies missing/damaged history; `None` means this
    /// backend did not observe its bytes. This is a recovery aid, not a normal
    /// query admission gate or authority to replace compute.
    async fn inspect_builder_restart_archive(
        &self,
        _template: &shared_types::BuilderRestartTemplate,
    ) -> ContainerRuntimeResult<Option<bool>> {
        Ok(None)
    }

    /// Recreate a lost controller from an operation-bound archive, retaining
    /// original volumes. Never infer this authority from a resource name. The
    /// only sources a runtime may change are one-time log directories, and it
    /// reports each change through [`Self::builder_restart_mount_witness`].
    async fn restore_builder_restart(
        &self,
        _template: &shared_types::BuilderRestartTemplate,
    ) -> ContainerRuntimeResult<shared_types::BuilderControlTarget> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Builder controller restoration is unsupported".into(),
        ))
    }

    /// The mounts this restart's replacement actually had changed, read back
    /// from that container: its physical ID and, for each changed mount, the
    /// archived and the new bind source. Call it after
    /// [`Self::restore_builder_restart`]. Recaptured mounts may differ from the
    /// archived ones only by the sources recorded here, and only when the
    /// recaptured container is the recorded one; every other mount must come
    /// back exactly as archived. `Ok(None)`: no replacement of this archive
    /// exists. The default records no change.
    async fn builder_restart_mount_witness(
        &self,
        _template: &shared_types::BuilderRestartTemplate,
    ) -> ContainerRuntimeResult<Option<shared_types::BuilderRestartMountWitness>> {
        Ok(None)
    }

    async fn capture_builder_compute_volumes(
        &self,
        _target: &shared_types::BuilderControlTarget,
    ) -> ContainerRuntimeResult<Vec<shared_types::AppResourceIdentity>> {
        Ok(Vec::new())
    }

    /// Observe a captured running Docker builder's Published reach. `None`
    /// means this runtime/mode is not eligible for automatic repair; an empty
    /// vector means all required ports are bound. This never mutates compute.
    async fn missing_builder_published_ports(
        &self,
        _target: &shared_types::BuilderControlTarget,
    ) -> ContainerRuntimeResult<Option<Vec<u16>>> {
        Ok(None)
    }

    async fn fence_builder_compute_write(
        &self,
        _target: &shared_types::BuilderControlTarget,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    async fn reconcile_builder_compute_start(
        &self,
        _target: &shared_types::BuilderControlTarget,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        Ok(None)
    }

    /// None means the original start committed and must only be observed.
    async fn prepare_builder_compute_retry(
        &self,
        _target: &shared_types::BuilderControlTarget,
    ) -> ContainerRuntimeResult<Option<shared_types::BuilderControlTarget>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Conditional builder retry is unsupported".into(),
        ))
    }

    /// Start a captured, stopped builder without deleting its controller or data.
    async fn start_builder_control(
        &self,
        _target: &shared_types::BuilderControlTarget,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Captured builder startup is unsupported".into(),
        ))
    }

    /// Restore actually absent builder compute under the original control lease.
    /// Retained workspace witnesses are verified before and after creation;
    /// this never opens another operation or reacquires the application lease.
    async fn ensure_absent_builder_control(
        &self,
        _target: &shared_types::BuilderControlTarget,
        _volumes: &[shared_types::AppResourceIdentity],
        _receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Absent builder creation under the original lease is unsupported".into(),
        ))
    }

    /// Start using the restart archive captured before stopping old compute.
    /// Runtimes that freeze a candidate configuration consume that same archive;
    /// legacy archives retain their original startup semantics.
    async fn start_builder_control_with_restart(
        &self,
        target: &shared_types::BuilderControlTarget,
        template: &shared_types::BuilderRestartTemplate,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        if template.source.context != target.context {
            return Err(ContainerRuntimeError::Conflict(
                "Builder restart archive belongs to a different operation".into(),
            ));
        }
        self.start_builder_control(target).await
    }

    /// Consume the original startup intent and optional restart snapshot.
    async fn start_builder_control_with_options(
        &self,
        target: &shared_types::BuilderControlTarget,
        options: &shared_types::BuilderStartOptions,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        if options.startup_mode != target.builder_startup_mode {
            return Err(ContainerRuntimeError::Conflict(
                "Builder startup options changed after admission".into(),
            ));
        }
        if options.startup_mode == shared_types::BuilderStartupMode::ManagementOnly {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Management-only builder startup is unsupported".into(),
            ));
        }
        match options.restart_template.as_ref() {
            Some(template) => {
                self.start_builder_control_with_restart(target, template)
                    .await
            }
            None => self.start_builder_control(target).await,
        }
    }

    /// Return the currently configured builder image for an explicit compute
    /// start. The coordinator freezes it in its durable checkpoint before any
    /// runtime write; backends without a managed image may return `None`.
    async fn current_builder_image(&self) -> ContainerRuntimeResult<Option<String>> {
        Ok(None)
    }

    /// Whether a retained stopped builder must be replaced to apply its frozen image.
    async fn builder_image_replacement_needed(
        &self,
        _target: &shared_types::BuilderControlTarget,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    /// Refresh an address observation without starting or replacing compute.
    async fn refresh_container_reach(
        &self,
        _info: &ContainerBasicInfo,
    ) -> ContainerRuntimeResult<()> {
        Ok(())
    }

    /// Get container information by project_id
    async fn get_container_info(
        &self,
        project_id: &str,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>>;

    /// Get container information by identifier + service type.
    ///
    /// `identifier` means:
    /// - RCoder: `project_id`
    /// - ComputerAgentRunner: `user_id`
    async fn get_container_info_by_identifier(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        if matches!(service_type, ServiceType::WebAgentRunner) {
            return self.get_container_info(identifier).await;
        }

        let info = self.find_container(identifier, service_type).await?;
        Ok(info.map(|pod| ContainerBasicInfo {
            container_id: pod.container_id,
            container_name: pod.container_name,
            container_ip: pod.container_ip.clone(),
            internal_port: shared_types::GRPC_DEFAULT_PORT,
            external_port: 0,
            project_id: identifier.to_string(),
            status: String::from(pod.status),
            created_at: pod.created_at,
            service_url: format!(
                "http://{}:{}",
                pod.container_ip,
                shared_types::GRPC_DEFAULT_PORT
            ),
            // workload 身份随 RuntimeContainerInfo 透传（§1.1 捕获链）。
            workload_uid: pod.workload_uid.clone(),
        }))
    }

    /// Find container by project_id (returns None if not running)
    async fn find_container(
        &self,
        project_id: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Option<RuntimeContainerInfo>>;

    /// Observe compute for execution admission, where a cached physical UID
    /// cannot authorize dispatch. Backends with a read cache override this;
    /// ordinary query callers retain `find_container` and its existing policy.
    async fn find_container_for_ensure(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Option<RuntimeContainerInfo>> {
        self.find_container(identifier, service_type).await
    }

    /// Observe a Computer workload without creating or changing it.
    ///
    /// K8s overrides this to distinguish an absent controller from a live STS
    /// whose Pod has not appeared yet. The default is sufficient for runtimes
    /// where container creation is synchronous (Docker).
    async fn observe_computer_workload(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<AgentWorkloadObservation> {
        let Some(info) = self
            .find_container_for_ensure(identifier, service_type)
            .await?
        else {
            return Ok(AgentWorkloadObservation::Absent);
        };
        Ok(match info.status {
            ContainerRuntimeStatus::Running => AgentWorkloadObservation::Running(info),
            ContainerRuntimeStatus::Pending => AgentWorkloadObservation::Starting {
                workload_uid: info.workload_uid,
            },
            ContainerRuntimeStatus::Succeeded | ContainerRuntimeStatus::Failed => {
                AgentWorkloadObservation::Terminal(info)
            }
            ContainerRuntimeStatus::Unknown(reason) => {
                return Err(ContainerRuntimeError::ConfigurationError(format!(
                    "Computer workload state is unknown: {reason}"
                )));
            }
        })
    }

    /// Host paths currently claimed by some container as a bind mount source,
    /// including containers that are stopped but not yet removed.
    ///
    /// Callers use it to protect host directories a container is still mounting:
    /// while a path is in this set it must not be deleted. Deciding by mounted
    /// paths rather than by container name is deliberate — a container that was
    /// renamed still holds its mounts, so a name lookup would wrongly report it
    /// as gone and get its log directory deleted.
    ///
    /// Implementations must read the real runtime and must not answer from the
    /// in-process container cache: that cache starts empty after a restart and
    /// only refills as containers are touched again. The default reports `Err`
    /// ("unknown"), so a caller can never mistake an unsupported inventory for
    /// "nothing is mounted".
    async fn mounted_host_paths(
        &self,
    ) -> ContainerRuntimeResult<std::collections::HashSet<std::path::PathBuf>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "mounted host path inventory is not supported by this runtime".to_string(),
        ))
    }

    /// Decide for every candidate log directory whether a container still
    /// mounts it. Candidates are in the RCoder process's filesystem namespace.
    ///
    /// Each candidate ends up mounted, unconfirmed, or in neither set, which
    /// means no container mounts it. A candidate that cannot be mapped or
    /// resolved is reported unconfirmed on its own, so one bad directory never
    /// stops the others from being reclaimed. Like the inventory above, the
    /// default reports `Err`: an unsupported runtime must never be mistaken for
    /// "nothing is mounted".
    async fn mounted_log_directories(
        &self,
        _candidates: &[std::path::PathBuf],
    ) -> ContainerRuntimeResult<LogDirectoryMounts> {
        Err(ContainerRuntimeError::ConfigurationError(
            "log directory mount inventory is not supported by this runtime".to_string(),
        ))
    }

    /// Take permission to delete one candidate log directory. Call it as
    /// the last step before deleting the directory and hold the permit
    /// until the deletion has returned. Candidates are in the RCoder
    /// process's filesystem namespace, as above.
    ///
    /// The inventory is one snapshot, and this call closes the gaps it
    /// leaves. It is one atomic step with the creators' registration:
    ///
    /// - A creator has already registered the candidate, or a path below
    ///   it: [`ReclaimRefused::InUse`]. The caller keeps the directory.
    /// - The runtime cannot decide: [`ReclaimRefused::Unconfirmed`]. Keep
    ///   it.
    /// - Otherwise a permit is returned, and until it is dropped a creator
    ///   that registers the candidate waits for the deletion to finish
    ///   instead of binding a directory that is being removed.
    ///
    /// A creation that both started and finished after the inventory was
    /// taken is in neither of its sets. The runtime keeps the inventory it
    /// handed out together with a generation of the creators' registry;
    /// when the generation has moved by the time of this call, it re-reads
    /// the runtime once the candidate is marked and works from the newer
    /// view for the rest of the sweep.
    ///
    /// Like the inventory, the default refuses: an unsupported runtime
    /// must never delete.
    async fn begin_log_directory_reclaim(
        &self,
        _candidate: &std::path::Path,
    ) -> Result<ReclaimPermit, ReclaimRefused> {
        Err(ReclaimRefused::Unconfirmed(
            "log directory reclaim is not supported by this runtime".to_string(),
        ))
    }

    /// Stop and remove container
    async fn stop_container(&self, project_id: &str) -> ContainerRuntimeResult<()>;

    /// Stop and remove container by identifier + service type.
    ///
    /// `identifier` means:
    /// - RCoder: `project_id`
    /// - ComputerAgentRunner: `user_id`
    async fn stop_container_by_identifier(
        &self,
        identifier: &str,
        _service_type: &ServiceType,
    ) -> ContainerRuntimeResult<()> {
        self.stop_container(identifier).await
    }

    /// Retire only the idle builder compute captured by the caller. A stable
    /// name is not deletion authority for a replacement container or Pod.
    /// Implementations must preserve workspace data and all volumes/PVCs.
    async fn stop_idle_builder_compute(
        &self,
        _identifier: &str,
        _captured: &ContainerBasicInfo,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Captured idle builder retirement is unsupported".into(),
        ))
    }

    /// agent 容器镜像是否漂移（当前进程期望 vs 存量容器实际）。
    ///
    /// 空闲滚动升级判据：true = 该 agent 落后于当前版本，闲置回收时可提前
    /// 换代（销毁后下次 ensure 用新模板重建）。默认 false——Docker 模式
    /// 容器重建即新镜像、测试桩无此语义，均不覆写。
    async fn is_agent_image_drifted(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    /// 列出运行时管理的全部沙箱及其当前快照（含已停止的）。
    ///
    /// `/computer/pod/restart-all` 的数据源。K8s 列 StatefulSet 和 Deployment，
    /// Docker 列带管理标签的容器。默认 Unsupported，只有测试替身不覆写；调用方映射为 503。
    async fn list_agent_workloads(&self) -> ContainerRuntimeResult<Vec<crate::ManagedWorkload>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "agent workload inventory is unsupported by this runtime".into(),
        ))
    }

    /// 用创建路径的同一个正向函数预演 `resolved`，要求算出的 limits 与
    /// `workload` 现有的逐项相等；不等时返回原因，调用方不得重启它。
    /// requests 不在比较之列（按平台当前策略重算）。默认 Unsupported，只有测试替身不覆写。
    fn verify_preserved_limits(
        &self,
        _workload: &crate::ManagedWorkload,
        _resolved: &shared_types::ServiceResourceLimits,
    ) -> Result<(), String> {
        Err("resource limits cannot be preserved by this runtime".into())
    }

    /// 按名字读单个受管沙箱，找不到或不是受管的返回 `None`。
    ///
    /// 镜像追平动手之前的复核用它，不重新读全量清单。默认 Unsupported，只有测试替身不覆写。
    async fn get_agent_workload(
        &self,
        _name: &str,
    ) -> ContainerRuntimeResult<Option<crate::ManagedWorkload>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "reading a single agent workload is unsupported by this runtime".into(),
        ))
    }

    /// PVC 的身份。追平前后比对，证明数据卷没有被删掉重建。
    /// 只有 K8s 实现；Docker 容器没有 claim，调用方不会对它们调用这一方法。
    async fn persistent_volume_claim_identity(
        &self,
        _claim: &str,
    ) -> ContainerRuntimeResult<Option<crate::VolumeIdentity>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "reading a PersistentVolumeClaim is unsupported by this runtime".into(),
        ))
    }

    /// 用创建路径的同一个构造函数，按 `params` 重建期望的 agent 容器环境变量，
    /// 与 `workload` 现有的比较，只报平台派生部分的差异。
    ///
    /// 生产实例不走那个构造函数，返回 `Ok(None)`。
    /// 默认 Unsupported，只有测试替身不覆写。
    async fn agent_env_drift(
        &self,
        _workload: &crate::ManagedWorkload,
        _params: &ContainerCreateParams,
    ) -> ContainerRuntimeResult<Option<crate::EnvDrift>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "comparing agent environment is unsupported by this runtime".into(),
        ))
    }

    /// Get container status
    async fn is_container_running(&self, project_id: &str) -> ContainerRuntimeResult<bool>;

    /// Get container status by identifier + service type.
    async fn is_container_running_by_identifier(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<bool> {
        Ok(self
            .find_container(identifier, service_type)
            .await?
            .map(|c| c.status == ContainerRuntimeStatus::Running)
            .unwrap_or(false))
    }

    /// List all containers managed by this runtime
    async fn list_containers(&self) -> ContainerRuntimeResult<Vec<RuntimeContainerInfo>>;

    /// 同步缓存状态，清理失效的容器记录
    ///
    /// 对于 Docker：遍历 ContainerStateActor 缓存，通过 Docker API 验证容器是否仍存在
    /// 对于 K8s：遍历 pod_cache，通过 K8s API 验证 Pod 是否仍存在
    ///
    /// # Returns
    /// 返回元组 (已检查数量, 已移除容器信息列表)
    async fn sync_states(&self) -> ContainerRuntimeResult<(u32, Vec<RemovedContainerInfo>)> {
        // 默认实现：不做任何事（向后兼容）
        Ok((0, Vec::new()))
    }

    /// Cleanup all containers (used on shutdown)
    async fn cleanup_all(&self) -> ContainerRuntimeResult<()>;

    /// Health check - verify runtime is accessible
    async fn health_check(&self) -> ContainerRuntimeResult<()>;

    /// 原地重启 agent 容器（exec SIGTERM PID 1 → kubelet restartPolicy 重启容器，卷不 unstage → 快）。
    ///
    /// 用于 agent-runner pod 重启，避免 delete+recreate 触发 CephFS `NodeStageVolume` re-stage（~60s）。
    /// K8s：exec 进 agent 容器 `kill -TERM 1` → agent_runner SIGTERM handler 优雅退出 → kubelet
    /// `restartPolicy=Always` 原地重启容器（PID 1 = agent_runner，已实测确认）。
    /// 默认 NotImplemented；调用方（pod_restart）失败应回落 destroy+recreate。
    async fn restart_container_inplace(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<()> {
        let _ = (identifier, service_type);
        Err(ContainerRuntimeError::ConfigurationError(
            "restart_container_inplace not supported by this runtime".to_string(),
        ))
    }

    /// 诊断 agent pod 容器状态(gRPC 连接失败时定位真实根因:OOM/CrashLoop/缺失等)。
    ///
    /// 返回 [`AgentPodDiagnostic`];真实根因(若有)在其字段里。默认实现返回"未知"
    /// 诊断(不抛 Err —— 避免错误路径二次失败),调用方按"无根因"处理、保留 transport 原文。
    /// K8s 实现覆盖为完整诊断;Docker 实现覆盖为基础诊断(inspect)。
    async fn diagnose_agent_pod(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<AgentPodDiagnostic> {
        let _ = (identifier, service_type);
        Ok(AgentPodDiagnostic::default())
    }
}

// ============================================================================
// Group B — WorkspaceRuntime (5 方法)
// workspace / file-server PVC 解析与生命周期:
//   resolve_workspace_path / resolve_workspace_path_by_pvcname / list_workspace_identifiers /
//   ensure_workspace / destroy_app_pvc.
// 默认实现: resolve_*=Ok(None), list=Ok(vec![]), ensure/destroy=Ok(()) (Docker / 未实现).
// ============================================================================

/// rcoder 凭**内存里的缓存**知道的卷布局。
///
/// 只用来给日志分类，不代表权威状态：缓存里没有、或者已经过期，就是 `Unknown`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceLayoutHint {
    /// 已知在 per-agent 卷上（迁移状态是已迁移）。
    KnownPerAgent,
    /// 已知还在共享卷上。
    KnownShared,
    /// 缓存里没有，或者已经过期。
    Unknown,
}

/// Workspace (per-agent / per-app PVC) 解析与生命周期运行时 (Group B)。
///
/// 用于 file-server 经 rcoder 挂根聚合访问 agent 数据 (不启动 agent pod 也能服务),
/// 以及 app_manager 维护 per-app PVC (含孤儿检测 / destroy).
#[async_trait]
pub trait WorkspaceRuntime: Send + Sync {
    /// 解析 agent workspace 在 rcoder 主进程可访问的路径 (阶段2 挂根聚合)。
    ///
    /// K8s 模式: 返回 per-agent PVC 的 CephFS subvolume 聚合路径
    ///   `{RCODER_CEPHFS_ROOT}/{subvolumePath}` (rcoder 静态 PV 挂根, 访问 agent 数据;
    ///   file-server 经此读 tree/git/skills, 不启动 agent pod 也能服务)。
    /// Docker 模式: 不提供聚合视角, 用默认 None (file-server 走 LocalWorkspaceResolver)。
    async fn resolve_workspace_path(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Option<String>> {
        Ok(None)
    }

    /// 解析任意 PVC 名(per-agent 或共享)的 CephFS subvolume 聚合路径 (阶段3 lazy mv 用)。
    ///
    /// 与 `resolve_workspace_path` 同, 但直接接受 PVC 名 (共享 PVC 如 rcoder-workspace,
    /// 非按 identifier 生成)。供 rcoder 经挂根做 lazy mv 时定位共享 PVC 的数据根。
    /// Docker 模式默认 None。
    async fn resolve_workspace_path_by_pvcname(
        &self,
        _pvc_name: &str,
    ) -> ContainerRuntimeResult<Option<String>> {
        Ok(None)
    }

    /// 列出某 service_type 下所有 workspace（per-app PVC / 工作空间目录）对应的 identifier。
    ///
    /// 供 storage/query 枚举"有持久数据"的 app——含**已 delete 但 PVC/目录保留的孤儿**。
    /// 这是 orphan 检测的数据源：`list_deployments` 只能拿到运行中的 app，看不到已删的残留，
    /// 故 storage/query 需用它才能发现孤儿存储（v2 §5.4 / §9.2 的数据侧对账）。
    /// K8s 实现：枚举带 `service_type=<st>` label 的 PVC，从 PVC 名反解 identifier；
    /// Docker 默认空（dev 模式，孤儿检测非关键）。
    async fn list_workspace_identifiers(
        &self,
        _service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Vec<String>> {
        Ok(vec![])
    }

    /// 该 identifier 的 per-agent workspace PVC 是否存在（**纯存在性, 不创建**）。
    ///
    /// per-agent RBD 转发层数据面判据的输入之一：与迁移状态、共享目录探测、卷来历
    /// 一起经 `shared_types::legacy_workspace::classify_legacy_workspace` 归类。
    /// "不存在"**不再**等于共享用户——无卷且共享目录不存在的真新用户同样转发给
    /// agent（由唤醒 ensure 完成 fresh-init），不得仅凭本方法判定路由。
    /// 与 [`Self::ensure_workspace`] 的关键差异：ensure 会创建（把共享用户误变
    /// RBD 用户），本方法只读。K8s 实现带短 TTL 缓存（30s，对齐 userapp 探活
    /// 缓存口径——迁移翻转标记后最多一个 TTL 窗口内判据滞后）；Docker 模式
    /// 恒 false（无 per-agent PVC 概念）。
    async fn workspace_pvc_exists(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    /// per-agent workspace 的迁移状态（PVC annotation 投影）。
    ///
    /// 判据层三态的真源: PVC 不存在 = NotMigrated; 存在但无/无法识别
    /// annotation = NotMigrated(fail-safe); `migrated` = Migrated。
    /// K8s 实现带 30s TTL 缓存（与 workspace_pvc_exists 同口径）;
    /// Docker 恒 NotMigrated。
    async fn workspace_migration_state(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
    ) -> ContainerRuntimeResult<shared_types::WorkspaceMigrationState> {
        Ok(shared_types::WorkspaceMigrationState::NotMigrated)
    }

    /// per-agent PVC 的**新鲜读数**（不经 30s 判据缓存）：迁移标记 + 来源标。
    ///
    /// 两类调用方必须用它而不是缓存判据：
    /// - 转发层在把**写**放行到共享卷之前、以及需要卷来历区分"首建中断"与"应留共享"时；
    /// - ensure 在选择 agent 建在哪块卷之前（另一副本刚完成迁移时本副本的缓存会滞后）。
    /// K8s 实现读后回写判据缓存；PVC 不存在 → `None`。Docker 等无 per-agent PVC 的形态恒 `None`。
    /// 判据表见 `shared_types::legacy_workspace::classify_legacy_workspace`。
    async fn workspace_pvc_fresh_state(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Option<shared_types::legacy_workspace::WorkspacePvcState>> {
        Ok(None)
    }

    /// 地址为 `pod_ip` 的 agent Pod 是否确实把 `identifier` 的 per-agent workspace PVC
    /// 挂在工作区挂载点（**实际转发目标**的挂载核验）。
    ///
    /// VolumeAttachment 一类的卷级查询只能说明"这块卷被某个 Pod 挂着"——迁移 Job 或
    /// 旧 Pod 持有卷时，共享卷 agent 也能通过。这里核对的是地址对应的那个 Pod：
    /// 归属（名称/标签）、Pod IP 与转发目标一致、工作区挂载点上的卷是 per-agent PVC。
    /// 任一不满足 → `false`（调用方 503，不转发）。Docker 等形态恒 `false`。
    async fn pod_mounts_workspace_pvc(
        &self,
        _pod_ip: &str,
        _identifier: &str,
        _service_type: &ServiceType,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    /// 翻迁移状态（cutover 落 / 回滚撤）。K8s: patch PVC annotation
    /// （UID+resourceVersion 条件化, 与 resize 同款 CAS 语义）; PVC 不存在
    /// 报 NotFound（未 phase-a 不能 cutover）。Docker: 不支持。
    /// rollback 后把 fresh-init 卷的来源标记改写为 rolled-back（复审第四
    /// 轮 P1）：ensure 的首建续接分支只认 NotMigrated + fresh-init，改写后
    /// 显式回滚不会被自动切回 RBD。默认 no-op（无 PVC 概念的形态）。
    async fn mark_workspace_volume_rolled_back(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
    ) -> ContainerRuntimeResult<()> {
        Ok(())
    }

    async fn set_workspace_migration_state(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
        _state: shared_types::WorkspaceMigrationState,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "workspace migration state is unsupported by this runtime".to_string(),
        ))
    }

    /// per-agent workspace 卷当前是否仍被 Pod 挂载（迁移 cutover 防呆）。
    ///
    /// K8s: PVC→PV→VolumeAttachment(status.attached) 查询。**fail-closed 语义
    /// 由调用方保证**：查询出错时调用方必须中止（RWO 同节点双挂 = ext4 损坏）。
    /// Docker: 恒 false（无 VA 概念, 宿主机 bind 无此风险）。
    async fn workspace_volume_attached(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    /// 申请空间：per-agent PVC 的容量（字节），取 `status.capacity.storage`。
    ///
    /// 给资源接口的 `disk.provisioned_bytes` 用，只展示。这个调用**只读内存里的
    /// 缓存**：缓存里没有时返回 `Ok(None)` 并触发一次后台查询，调用本身不发
    /// I/O、也不等待，所以调用方拿到 `None` 只说明"这一轮还没有"，不代表卷没有
    /// 容量。K8s 实现；Docker 没有"申请空间"的概念，默认 `Ok(None)`。
    async fn workspace_provisioned_bytes(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Option<u64>> {
        Ok(None)
    }

    /// 工作区所在文件系统的统计（Docker Compose：用户目录所在宿主机文件系统的
    /// 总量、已用、可用，来自一次 statvfs）。
    ///
    /// 与 [`Self::workspace_provisioned_bytes`] 同一条规则：只读缓存，没有或
    /// 过期时返回 `Ok(None)` 并触发一次后台采样，不在调用里等。K8s 不实现
    /// ——K8s 的磁盘信息来自 agent 容器内的采样，不经过这里。
    async fn workspace_disk_usage(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Option<shared_types::WorkspaceFilesystemUsage>> {
        Ok(None)
    }

    /// 这个用户的卷布局，只凭运行时内存里的缓存回答。纯内存操作。
    ///
    /// 给日志分类用：agent 没带回磁盘样本时，只有已知在 per-agent 卷上的用户才
    /// 值得提示一句"磁盘信息不可用"，共享卷用户本来就没有样本。缓存里没有或
    /// 已过期时返回 [`WorkspaceLayoutHint::Unknown`]——调用方不要为了分类再
    /// 去查 API。默认 `Unknown`。
    fn workspace_layout_hint(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
    ) -> WorkspaceLayoutHint {
        WorkspaceLayoutHint::Unknown
    }

    /// 跑一轮 rclone 同步（Job 载体: src 共享卷 RO + dst per-agent RBD RW）。
    ///
    /// `mode` 见 [`shared_types::WorkspaceSyncMode`]。Job 完成判据用
    /// `.status.succeeded>=1`（**不是** failed!=0——failed 是累计计数器,
    /// backoffLimit 重试成功后仍为 1）。Job 失败/超时返回 Err（含尾部日志）。
    /// Docker: 不支持（宿主机无 PVC 双卷形态）。
    async fn run_workspace_migration_sync(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
        _mode: shared_types::WorkspaceSyncMode,
        _src_pvc: &str,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "workspace migration sync is unsupported by this runtime".to_string(),
        ))
    }

    /// 补迁：往**已迁移**用户的 per-agent 卷上，从共享卷只补目标上没有的文件
    /// （Job 载体同同步：src RO + dst RW；`rclone copy --ignore-existing`，不覆盖、不删除）。
    ///
    /// 范围与模式见 [`shared_types::WorkspaceBackfill`]（调用方须已校验，这里是纵深防御）。
    /// Job 补完后对自己拷过的范围做一遍软链完整性校验，仍有"源上能解析、目标上悬空"
    /// 的软链即 Job 失败。Job 失败/超时返回 Err（带 Job 日志尾部：空间不够、坏软链的
    /// 清单都只在那里）。Docker: 不支持（宿主机无 PVC 双卷形态）。
    async fn backfill_workspace(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
        _backfill: &shared_types::WorkspaceBackfill,
        _src_pvc: &str,
    ) -> ContainerRuntimeResult<shared_types::WorkspaceBackfillReport> {
        Err(ContainerRuntimeError::ConfigurationError(
            "workspace backfill is unsupported by this runtime".to_string(),
        ))
    }

    /// 迁移 Job 的前置配置校验（镜像等）——**无 I/O、无副作用**。
    ///
    /// 编排入口在产生任何副作用（建 PVC、停 agent）之前调用：配置问题若拖到
    /// `run_workspace_migration_sync` 里才报，留下的是残留 PVC 或停机。
    /// 默认 `Ok(())`：不支持迁移的后端与测试替身无需实现。
    async fn check_workspace_migration_config(&self) -> ContainerRuntimeResult<()> {
        Ok(())
    }

    /// 确保 per-agent workspace PVC 存在 (幂等: 已存在则复用, 不存在则创建)。
    ///
    /// K8s: 调 `ensure_workspace_pvc`; Docker: no-op。
    /// 供 file-server (经 `WorkspacePathResolver::ensure_and_resolve`) 在 resolve 时
    /// 主动确保 PVC 存在 (file-server 先于 rcoder create_container 被调)。
    async fn ensure_workspace(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
        _storage_size: Option<&str>,
    ) -> ContainerRuntimeResult<()> {
        Ok(()) // default no-op (Docker / 未实现)
    }

    /// 解析 identifier 对应持久卷的**标识字符串**（storage 面展示/对账用）。
    ///
    /// K8s: 返回 PVC 名（`{prefix}-{id}-workspace`——RBD 卷 rcoder 不可挂载，
    /// 无路径视角，PVC 名即存储事实）；Docker: 返回 userapp-workspace prod 树
    /// 通配标识（`{锚点}/prod/*/{app_id}`——四目录无单一物理路径，存在性由
    /// storage 层按元数据 uid 精确定位）。
    async fn workspace_volume_name(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
    ) -> ContainerRuntimeResult<String> {
        Err(ContainerRuntimeError::ConfigurationError(
            "workspace_volume_name not supported by this runtime".to_string(),
        ))
    }

    /// 销毁 per-app PVC(Userapp 专用;Docker 默认 no-op)。
    ///
    /// K8s: 删 PVC 对象 → ceph-csi 回收 subvolume(释放配额)。调用方须保证 app 已 delete
    /// (PVC 无 Pod 引用 → pvc-protection finalizer 正常移除,不会卡)。幂等:PVC 不存在返 Ok。
    /// 见 `docs/application-management-service-v2-design.md` §5.4 destroy。
    async fn destroy_app_pvc(&self, _app_id: &str) -> ContainerRuntimeResult<()> {
        Ok(()) // default no-op (Docker / 未实现)
    }

    /// Destroy only the storage identities captured before compute deletion.
    async fn destroy_app_storage_snapshot(
        &self,
        _snapshot: &shared_types::AppDeletionSnapshot,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "identity-bound storage deletion is not supported by this runtime".into(),
        ))
    }

    /// None explicitly means a backend without volume-capacity semantics.
    async fn capture_app_storage_resize(
        &self,
        _context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<Option<shared_types::UserAppStorageResizeTarget>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Captured application storage resize is unsupported".into(),
        ))
    }

    async fn resize_app_storage_target(
        &self,
        _target: &shared_types::UserAppStorageResizeTarget,
        _new_size: &str,
    ) -> ContainerRuntimeResult<StorageResizeOutcome> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Captured application storage resize is unsupported".into(),
        ))
    }

    /// 调整 per-app PVC 容量（Userapp 专用；K8s PVC **只扩不能缩**）。
    ///
    /// K8s: 读 PVC 当前 `requests.storage` → 等量 no-op / 更大 patch 扩容
    /// （external-resizer 异步生效，不重建 Pod）/ 更小 [`StorageResizeOutcome::ShrinkRejected`]
    /// 事实上抛（调用方转 400）。Docker 默认 no-op（bind 目录无容量语义）。
    /// 前提：StorageClass `allowVolumeExpansion=true`，否则 patch 被接受但静默不生效。
    async fn resize_app_storage(
        &self,
        _app_id: &str,
        _new_size: &str,
    ) -> ContainerRuntimeResult<StorageResizeOutcome> {
        Ok(StorageResizeOutcome::Noop) // default no-op (Docker / 未实现)
    }

    /// 按 service_type 销毁 workspace PVC（幂等；Docker 默认 no-op）。
    ///
    /// 现有调用方：UserappBuilder 开发 PVC 回收（app purge 经 `UserappDevCleanup`
    /// 契约）。Userapp 运行 PVC 走语义化包装 [`Self::destroy_app_pvc`]。
    /// 调用方须保证该 service_type 的容器已停（PVC 无 Pod 引用才可删）。
    async fn destroy_workspace_pvc(
        &self,
        _identifier: &str,
        _service_type: &ServiceType,
    ) -> ContainerRuntimeResult<()> {
        Ok(()) // default no-op (Docker / 未实现)
    }
}

// ============================================================================
// Group C — UserAppDeploymentRuntime (14 方法)
// Userapp Deployment CRUD: create/patch/scale/restart/delete + status/logs/events/exec.
// 默认实现: 核心操作返 ConfigurationError; 容器快照/events/resource/prerequisites Ok(default).
// ============================================================================

/// Userapp Deployment 运行时 (Group C)。
///
/// K8s 由 `KubernetesRuntime` 实现真实 Deployment 操作；
/// Docker 由 `DockerRuntime` 做等价语义映射（容器 create/stop/start）。
#[async_trait]
pub trait UserAppDeploymentRuntime: Send + Sync {
    /// Observe the current physical configuration source without adopting,
    /// starting or rebinding it. The UID lets the caller look up an existing
    /// resource binding before retaining an adopted Docker configuration.
    async fn app_runtime_configuration_uid(
        &self,
        _app_id: &str,
    ) -> ContainerRuntimeResult<Option<String>> {
        Ok(None)
    }

    /// Preserve the current production configuration independently of compute.
    /// Docker stores its verified live specification; runtimes with native
    /// desired-state controllers do not need this additional snapshot.
    async fn retain_app_runtime_configuration(
        &self,
        _app_id: &str,
        _lifecycle_id: &str,
        _binding: Option<&shared_types::UserAppResourceBinding>,
    ) -> ContainerRuntimeResult<()> {
        Ok(())
    }

    /// Read a retained production specification for this exact lifecycle.
    /// None means there is no recoverable specification; callers must never
    /// substitute an empty/default deployment for a missing configured app.
    /// Observe retained managed PVCs without creating, adopting or starting anything.
    async fn discover_retained_app_storage(
        &self,
        _app_id: &str,
        _scope: shared_types::UserAppOperationScope,
    ) -> ContainerRuntimeResult<Option<shared_types::UserAppRetainedStorage>> {
        Ok(None)
    }

    async fn retained_app_runtime_configuration(
        &self,
        _app_id: &str,
        _lifecycle_id: &str,
    ) -> ContainerRuntimeResult<Option<ContainerCreateParams>> {
        Ok(None)
    }

    /// Inspect the exact dev/prod compute instance without ensure, adoption,
    /// cache registration or operation admission. Missing is a confirmed absence.
    async fn observe_userapp_readiness(
        &self,
        _app_id: &str,
        _stage: shared_types::UserappStage,
    ) -> ContainerRuntimeResult<crate::UserAppRuntimeReadiness> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Read-only UserApp discovery is unsupported".into(),
        ))
    }

    /// Run only the fixed readiness command in this captured physical instance.
    /// None means the target disappeared/changed; callers may observe again.
    async fn exec_userapp_readiness(
        &self,
        _target: &crate::UserAppReadinessTarget,
    ) -> ContainerRuntimeResult<Option<ExecResult>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Read-only UserApp exec is unsupported".into(),
        ))
    }

    /// Run only USERAPP_DBX_READINESS_COMMAND in the captured instance, with
    /// identity checked before and after. None means the target changed.
    async fn exec_userapp_dbx_readiness(
        &self,
        _target: &crate::UserAppReadinessTarget,
    ) -> ContainerRuntimeResult<Option<ExecResult>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Read-only DBX exec is unsupported".into(),
        ))
    }

    /// Remove only a successful restart's private archive. Caller must have
    /// committed its terminal result and released the original operation lease.
    async fn cleanup_builder_restart_archive(
        &self,
        _template: &shared_types::BuilderRestartTemplate,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Restart archive cleanup is unsupported".into(),
        ))
    }

    /// Capture private original configuration before an application (prod)
    /// compute-only restart. None means the backend cannot archive; the
    /// restart then fails closed when the controller disappears.
    async fn archive_app_restart(
        &self,
        _target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<Option<shared_types::AppRestartTemplate>> {
        Ok(None)
    }

    /// Recreate a lost application controller from an operation-bound archive,
    /// retaining the original volumes. The replacement starts at zero
    /// replicas; never infer this authority from a resource name.
    async fn restore_app_restart(
        &self,
        _template: &shared_types::AppRestartTemplate,
    ) -> ContainerRuntimeResult<shared_types::UserAppMutationTarget> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Application compute restoration is unsupported".into(),
        ))
    }

    /// Verify that the existing application controller was committed by
    /// exactly this operation's identity, returning the live resource view.
    /// The stamped identity is the durable receipt for a creation whose
    /// checkpoint was lost to a crash. None means the controller is absent or
    /// belongs to a different operation; callers keep their conflict.
    async fn verify_committed_creation(
        &self,
        _context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        Ok(None)
    }

    /// Remove a successful application restart's private archive under the
    /// same terminal-committed preconditions as the builder variant.
    async fn cleanup_app_restart_archive(
        &self,
        _template: &shared_types::AppRestartTemplate,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Application restart archive cleanup is unsupported".into(),
        ))
    }

    /// List operation contexts that still hold durable builder creation or
    /// cancellation receipts. Receipt sweeps use this to find reclaimable
    /// recovery evidence; an empty list skips the pass entirely.
    async fn list_builder_creation_receipt_contexts(
        &self,
    ) -> ContainerRuntimeResult<Vec<shared_types::UserAppExecutionContext>> {
        Ok(Vec::new())
    }

    /// Remove one operation's builder creation and cancellation receipts.
    /// Callers must first confirm the operation record is terminal — the
    /// record itself then carries the durable outcome.
    async fn cleanup_builder_creation_receipts(
        &self,
        _context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Builder creation receipt cleanup is unsupported".into(),
        ))
    }

    /// Remove a terminal compute operation's durable stop/start receipt files.
    /// Backends without file receipts are a no-op; callers must have confirmed
    /// the operation's terminal state before invoking this.
    async fn cleanup_compute_receipt_files(
        &self,
        _context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<()> {
        Ok(())
    }

    /// Live-verify an existing production controller as an adoption candidate:
    /// name matches, UID equals the operator's expectation, the resource is
    /// not deleting, and rcoder family identity is present (an older
    /// lifecycle's values are acceptable — rebinding is the point). Volume
    /// witnesses pin the workspace. None means absent or not adoptable.
    async fn capture_app_adoption(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _expected_uid: &str,
    ) -> ContainerRuntimeResult<Option<shared_types::AppAdoptionTarget>> {
        Ok(None)
    }

    /// Register the adopted controller under the current operation identity.
    /// K8s stamps the lifecycle annotations on the Deployment (preconditioned
    /// on the verified UID and resource version); Docker labels are immutable,
    /// so registration is the caller's durable store binding alone.
    async fn bind_app_adoption(
        &self,
        _target: &shared_types::AppAdoptionTarget,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Application adoption is unsupported".into(),
        ))
    }

    /// Read the application controller's physical UID by its derived name
    /// without any lifecycle validation. Binding lookups use this; absence
    /// yields None. This grants no authority by itself.
    async fn adopted_app_physical_uid(
        &self,
        _context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<Option<String>> {
        Ok(None)
    }

    /// Capture the application mutation target for a resource whose native
    /// identity does not validate against the current lifecycle: a durable
    /// binding that matches the observed physical UID authorizes the capture
    /// instead. Mirrors the builder's bound control capture.
    async fn capture_bound_app_control(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _binding: &shared_types::UserAppResourceBinding,
    ) -> ContainerRuntimeResult<shared_types::UserAppMutationTarget> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Bound application capture is unsupported".into(),
        ))
    }

    /// Verify preserved physical storage before a recovered workspace is used.
    /// This is read-only and is deliberately not a prerequisite for Stop.
    async fn verify_recovered_volumes(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _scope: shared_types::UserAppOperationScope,
        volumes: &[shared_types::AppResourceIdentity],
    ) -> ContainerRuntimeResult<()> {
        if volumes.is_empty() {
            return Ok(());
        }
        Err(ContainerRuntimeError::ConfigurationError(
            "Recovered volume verification is unsupported".into(),
        ))
    }
    /// Inspect both scopes before creating a replacement SQL lifecycle. Never
    /// repairs resource labels or starts workloads. Conflicting owners are errors.
    async fn discover_application_identity(
        &self,
        _app_id: &str,
    ) -> ContainerRuntimeResult<Option<shared_types::UserAppDiscoveredIdentity>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Lifecycle discovery is unsupported".into(),
        ))
    }

    /// 创建并启动一个 Deployment（K8s）或等价容器（Docker）
    async fn create_deployment(
        &self,
        _params: ContainerCreateParams,
    ) -> ContainerRuntimeResult<ContainerBasicInfo> {
        Err(ContainerRuntimeError::ConfigurationError(
            "create_deployment not supported by this runtime".to_string(),
        ))
    }

    async fn app_env_snapshot(
        &self,
        app_id: &str,
    ) -> ContainerRuntimeResult<shared_types::AppEnvSnapshot> {
        let spec = self.get_app_container_spec(app_id).await?;
        Ok(shared_types::AppEnvSnapshot {
            env: spec.env.unwrap_or_default(),
            ..Default::default()
        })
    }

    async fn update_env_configmap_if_version(
        &self,
        app_id: &str,
        env: &std::collections::HashMap<String, String>,
        snapshot: &shared_types::AppEnvSnapshot,
    ) -> ContainerRuntimeResult<()> {
        if snapshot.resource_version.is_some() {
            return Err(ContainerRuntimeError::ConfigurationError(
                "conditional env writes unsupported".into(),
            ));
        }
        self.update_env_configmap(app_id, env).await
    }

    async fn patch_deployment_if_version(
        &self,
        params: ContainerCreateParams,
        expected: shared_types::AppMutationPrecondition,
    ) -> ContainerRuntimeResult<ContainerBasicInfo> {
        if expected.resource_version.is_some() {
            return Err(ContainerRuntimeError::ConfigurationError(
                "conditional deployment writes unsupported".into(),
            ));
        }
        self.patch_deployment(params).await
    }

    /// 仅更新 app env 的 ConfigMap（K8s），**不触碰 Deployment 模板**——热部署成功后
    /// 把部署三元组收敛进 env（Pod 重建时恢复最新版本），又不触发 config-hash
    /// 变更导致的 Recreate（保持热部署"不换 Pod"的效果）。
    ///
    /// Docker 无 ConfigMap 概念（env 恒为容器创建时注入）：默认 no-op——热部署后
    /// 容器重启将按 env 种子部署（本地开发已知限制，生产 K8s 不受影响）。
    async fn update_env_configmap(
        &self,
        _app_id: &str,
        _env: &std::collections::HashMap<String, String>,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "runtime does not support mutable deployment environment".into(),
        ))
    }

    /// 更新一个已存在的 Deployment/容器（全量替换 desired state）。
    ///
    /// K8s：SSA re-apply 全部资源（幂等）+ 清理不再需要的端口/配置资源（orphan）。
    /// Docker：image/command/env 变化需重建容器（force-remove + create）。
    /// 返回新的 ContainerBasicInfo（Docker 含新 container_ip，供 service 层重注 pingora）。
    async fn patch_deployment(
        &self,
        _params: ContainerCreateParams,
    ) -> ContainerRuntimeResult<ContainerBasicInfo> {
        Err(ContainerRuntimeError::ConfigurationError(
            "patch_deployment not supported by this runtime".to_string(),
        ))
    }

    /// Capture and validate a mutation target for the already admitted lifecycle.
    async fn capture_app_mutation_target(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _expected_resource_version: Option<&str>,
    ) -> ContainerRuntimeResult<shared_types::UserAppMutationTarget> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Identity-bound application stop is not supported by this runtime".into(),
        ))
    }

    async fn restart_app_target(
        &self,
        _target: &shared_types::UserAppMutationTarget,
        _image: Option<&str>,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Identity-bound application restart is unsupported".into(),
        ))
    }

    /// Start the captured compute solely for management; preserve wake policy.
    /// Never substitute ordinary start, which may enable automatic traffic wake.
    async fn start_app_management_target(
        &self,
        _target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Identity-bound management startup is unsupported by this runtime".into(),
        ))
    }

    async fn start_app_target(
        &self,
        _target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Identity-bound application start is unsupported".into(),
        ))
    }

    /// Explicit start with an optional platform image. Implementations should
    /// retain their ordinary start receipt and wake policy while updating the
    /// image in the same identity-fenced runtime write.
    async fn start_app_target_with_image(
        &self,
        target: &shared_types::UserAppMutationTarget,
        image: Option<&str>,
    ) -> ContainerRuntimeResult<()> {
        if image.is_some() {
            self.restart_app_target(target, image).await
        } else {
            self.start_app_target(target).await
        }
    }

    /// Prepare non-start resource writes (K8s PVC expansion, Docker in-place
    /// limit update) before the application start write. Keeping this phase
    /// separate lets the coordinator record an explicit rejection independently
    /// from a possibly-ambiguous start write.
    async fn prepare_app_start_resources(
        &self,
        _target: &shared_types::UserAppMutationTarget,
        resource_limits: Option<&shared_types::ServiceResourceLimits>,
        _writes: Option<&mut dyn UserAppWakeWrites>,
    ) -> ContainerRuntimeResult<()> {
        if resource_limits.is_some() {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Request-scoped resource preparation is not supported by this runtime".into(),
            ));
        }
        Ok(())
    }

    /// Start a captured application with optional request-scoped resource
    /// overrides (`x-resource-*` headers) applied to the workload template in
    /// the same start write. Call [`Self::prepare_app_start_resources`] first
    /// for resource preparation that cannot join that write.
    /// Runtimes that cannot apply overrides must reject them explicitly rather
    /// than silently starting with stale limits.
    async fn start_app_target_with_image_and_resources(
        &self,
        target: &shared_types::UserAppMutationTarget,
        image: Option<&str>,
        resource_limits: Option<&shared_types::ServiceResourceLimits>,
    ) -> ContainerRuntimeResult<()> {
        if resource_limits.is_some() {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Request-scoped resource overrides are not supported by this runtime".into(),
            ));
        }
        self.start_app_target_with_image(target, image).await
    }

    /// Start a captured application and return the physical target the
    /// coordinator must use for readiness observation. K8s keeps the captured
    /// UID; Docker image alignment may replace the container and must return
    /// the newly confirmed container UID.
    async fn start_app_target_with_image_observed(
        &self,
        target: &shared_types::UserAppMutationTarget,
        image: Option<&str>,
        resource_limits: Option<&shared_types::ServiceResourceLimits>,
        writes: Option<&mut dyn UserAppWakeWrites>,
    ) -> ContainerRuntimeResult<shared_types::UserAppMutationTarget> {
        if let Some(writes) = writes {
            writes.before_write(&target.resource).await?;
        }
        let result = if resource_limits.is_some() {
            self.start_app_target_with_image_and_resources(target, image, resource_limits)
                .await
        } else {
            self.start_app_target_with_image(target, image).await
        };
        result?;
        Ok(target.clone())
    }

    /// Refresh readiness observations after confirming the startup write.
    async fn refresh_app_wake_address(
        &self,
        _target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<()> {
        Ok(())
    }

    /// Confirm or retire an exact unresolved wake write without replaying it.
    async fn fence_app_wake_write(
        &self,
        _target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    /// Stop only this captured target. K8s commits wake policy and scale in one
    /// conditional write; Docker addresses the immutable physical container ID.
    async fn stop_app_target(
        &self,
        _target: &shared_types::UserAppMutationTarget,
        _wake_on_traffic: bool,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Identity-bound application stop is not supported by this runtime".into(),
        ))
    }

    /// Capture restart-only startup witnesses without changing storage ownership.
    async fn prepare_app_compute_start(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<shared_types::UserAppComputeStartTarget> {
        Ok(shared_types::UserAppComputeStartTarget {
            target: target.clone(),
            compute_start_single_write: false,
            volumes: Vec::new(),
            restart_image: None,
            resources: None,
        })
    }

    /// Prepare a stopped image replacement. A returned target is still stopped;
    /// the coordinator persists its UID before authorizing start. Backends which
    /// can update images in place return None.
    async fn replace_stopped_app_image(
        &self,
        _prior: &shared_types::UserAppComputeStartTarget,
    ) -> ContainerRuntimeResult<Option<shared_types::UserAppMutationTarget>> {
        Ok(None)
    }

    /// 列出本运行时管理的 UserApp 工作负载及其当前模板镜像（只读）。
    /// 漂移对账台账（spec sandbox-image-version-drift R3/R5）的数据源；
    /// 不做任何判定或收敛，分类与记录由引擎侧扫描器完成。
    async fn list_userapp_workload_images(
        &self,
    ) -> ContainerRuntimeResult<Vec<shared_types::UserAppWorkloadImageInfo>> {
        Ok(Vec::new())
    }

    /// 启动镜像漂移观察兜底（spec sandbox-image-version-drift R4，K8s 专有；
    /// Docker 无控制器自愈形态，默认不启动）。返回后台任务句柄；None 表示
    /// 该运行时不支持。收敛动作复用既有启动/补丁路径，观察只做事件排队。
    async fn start_userapp_image_drift_watch(
        &self,
        _config: shared_types::UserAppImageDriftWatchConfig,
        _shutdown: tokio::sync::broadcast::Receiver<()>,
    ) -> ContainerRuntimeResult<Option<tokio::task::JoinHandle<()>>> {
        Ok(None)
    }

    /// Refresh only a single-write restart target after proving its original
    /// write has not committed. None means observe the original result instead.
    async fn prepare_app_compute_start_retry(
        &self,
        _target: &shared_types::UserAppComputeStartTarget,
    ) -> ContainerRuntimeResult<Option<shared_types::UserAppComputeStartTarget>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Conditional compute retry is unsupported".into(),
        ))
    }

    /// Fence the exact conditional startup write of a superseded compute
    /// operation. True proves it cannot commit later, not that compute is stopped.
    async fn fence_app_compute_start(
        &self,
        _target: &shared_types::UserAppComputeStartTarget,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    /// Fence the captured single-write scale-down of a superseded Restart.
    /// The successor must still perform and confirm its own Stop.
    async fn fence_app_compute_stop(
        &self,
        _target: &shared_types::UserAppComputeStartTarget,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    async fn start_app_compute(
        &self,
        target: &shared_types::UserAppComputeStartTarget,
    ) -> ContainerRuntimeResult<()> {
        self.start_app_target(&target.target).await
    }

    /// Live absence observation under the caller's drained operation lease.
    /// False means absence is not proven; errors must never be treated as absence.
    async fn app_compute_absent(
        &self,
        _context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    /// Reconcile a lost stop response using an atomic runtime receipt, not age
    /// or readiness alone. Implementations that cannot prove it return false.
    async fn reconcile_app_compute_stop(
        &self,
        _target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    async fn app_compute_write_acknowledged(
        &self,
        _target: &shared_types::UserAppMutationTarget,
        _starting: bool,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    /// Verify the exact atomic start receipt after a lost restart response.
    /// Positive RUNNING observation of the captured application workload:
    /// desired replicas in the spec AND replicas the controller actually
    /// reports executing. No operation receipt is consulted, and readiness is
    /// deliberately not judged (the question is whether the captured write
    /// surface kept its desired replicas). Read-only with a recheck.
    async fn observe_app_compute_running(
        &self,
        _target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<bool> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Application running observation is unsupported".into(),
        ))
    }

    async fn reconcile_app_compute_start(
        &self,
        _target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    /// Confirm no old compute remains before reusing its workspace volume.
    async fn confirm_app_compute_stopped(
        &self,
        _target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Compute stop confirmation is unsupported".into(),
        ))
    }

    /// 伸缩 Deployment 副本数（K8s scale；Docker: 0=stop, >=1=start）
    async fn scale_deployment(&self, app_id: &str, replicas: i32) -> ContainerRuntimeResult<()> {
        let _ = (app_id, replicas);
        Err(ContainerRuntimeError::ConfigurationError(
            "scale_deployment not supported by this runtime".to_string(),
        ))
    }

    /// 触发滚动重启（K8s rollout annotation；Docker: stop+start）
    async fn restart_deployment(&self, app_id: &str) -> ContainerRuntimeResult<()> {
        let _ = app_id;
        Err(ContainerRuntimeError::ConfigurationError(
            "restart_deployment not supported by this runtime".to_string(),
        ))
    }

    /// 修改闲置回收策略（只 patch Deployment `metadata.annotations`，不碰 pod template → 不触发 rollout）。
    /// Project policy onto a captured workload. Docker deliberately leaves policy
    /// persistence to the coordinator's lifecycle store; K8s updates all supplied
    /// annotations in one UID/resourceVersion-conditional request.
    async fn patch_app_policy_target(
        &self,
        _target: &shared_types::UserAppMutationTarget,
        _policy: &shared_types::UserAppRuntimePolicy,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Captured policy projection is unsupported".into(),
        ))
    }

    /// Legacy uncoordinated policy interface; formal controls use captured targets.
    /// Fields set to None remain unchanged. K8s retains this adapter for internal
    /// compatibility; Docker rejects it because applied policy belongs to the
    /// lifecycle store and cannot be persisted by an uncoordinated runtime call.
    async fn patch_recycle_policy(
        &self,
        app_id: &str,
        recycle_enabled: Option<bool>,
        idle_timeout_seconds: Option<u64>,
    ) -> ContainerRuntimeResult<()> {
        let _ = (app_id, recycle_enabled, idle_timeout_seconds);
        Err(ContainerRuntimeError::ConfigurationError(
            "patch_recycle_policy not supported by this runtime".to_string(),
        ))
    }

    /// 持久化 scale-to-zero 的流量唤醒语义。默认 runtime 没有持久注解能力，允许 no-op。
    async fn patch_wake_on_traffic(
        &self,
        app_id: &str,
        enabled: bool,
    ) -> ContainerRuntimeResult<()> {
        let _ = (app_id, enabled);
        Ok(())
    }

    /// 删除 Deployment 及其关联资源（Service/HTTPRoute/ConfigMap/Secret 等）
    async fn capture_app_deletion(
        &self,
        _app_id: &str,
        _expected_resource_version: Option<&str>,
    ) -> ContainerRuntimeResult<shared_types::AppDeletionSnapshot> {
        Err(ContainerRuntimeError::ConfigurationError(
            "identity-bound deletion is not supported by this runtime".into(),
        ))
    }

    /// Inspect the original target set after durable deletion revocation. A
    /// Kubernetes adapter may advance captured resource versions to retire old
    /// conditional DELETEs; it must never replay storage destruction.
    async fn inspect_app_deletion(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _receipt: Option<&shared_types::UserAppOperationLeaseReceipt>,
        _snapshot: &shared_types::AppDeletionSnapshot,
    ) -> ContainerRuntimeResult<shared_types::DeletionInspection> {
        Ok(shared_types::DeletionInspection::Unknown(
            "Application deletion inspection is unsupported".into(),
        ))
    }

    /// Read-only verification of the retained physical operation lease.
    /// Absence or an unsupported backend never grants continuation authority.
    async fn validate_app_operation_receipt(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    /// Observe the retained original identity without granting write authority.
    /// Validation's false result also includes absence and unsupported backends,
    /// so it cannot be converted into a same-owner expiry observation.
    async fn observe_app_operation_lease(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<super::types::AppOperationLeaseObservation> {
        Ok(super::types::AppOperationLeaseObservation::Unconfirmed)
    }

    /// Read only the production application's physical mutex. This is a wake
    /// hint, separate from operation admission, holder-death proof and writes.
    async fn observe_app_operation_mutex(
        &self,
        _app_id: &str,
        _lifecycle_id: &str,
    ) -> ContainerRuntimeResult<super::types::AppOperationMutexObservation> {
        Ok(super::types::AppOperationMutexObservation::Unconfirmed)
    }

    /// Wait for a change from this exact observation under one total budget.
    /// A renewal is another `Occupied` observation, never a release. Timeout
    /// and unsupported runtimes remain `Unconfirmed`; callers must re-enter
    /// normal admission after any wake, including a confirmed absence.
    async fn wait_app_operation_mutex_change(
        &self,
        _app_id: &str,
        _lifecycle_id: &str,
        _observed: &super::types::AppOperationMutexIdentity,
        _budget: std::time::Duration,
    ) -> ContainerRuntimeResult<super::types::AppOperationMutexObservation> {
        Ok(super::types::AppOperationMutexObservation::Unconfirmed)
    }

    /// Holder-death proof for fenced-operation settlement: `Ok(true)` only
    /// when the receipt's holder is provably gone (released, expired, or
    /// superseded by takeover); `Ok(false)` while a holder may still be
    /// active; transport errors propagate and keep the fence (fail-safe).
    ///
    /// 默认实现从 [`Self::validate_app_operation_receipt`] 推导：authority
    /// 已释放/过期（`Ok(false)`）或身份被取代（`Err(Conflict)`）都证明旧
    /// 持有者已去。但 `Ok(true)` 的语义各后端不同——Docker 文件租约的
    /// `Ok(true)` 是「孤儿 marker 的 authority 残留」而非「活跃持有」，
    /// 极性相反的后端必须覆写本探针，不得由 validate 极性推导。
    async fn app_operation_receipt_holder_dead(
        &self,
        context: &shared_types::UserAppExecutionContext,
        receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<bool> {
        match self.validate_app_operation_receipt(context, receipt).await {
            Ok(held) => Ok(!held),
            Err(ContainerRuntimeError::Conflict(_)) => Ok(true),
            Err(error) => Err(error),
        }
    }

    /// Release only the captured mutex after the coordinator has reserved a
    /// confirmed final checkpoint with a database revision claim.
    async fn release_app_operation_receipt(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Conditional operation release is unsupported".into(),
        ))
    }

    /// Serving admission only: atomically create a vacant application mutex.
    /// A 409 must never patch, take over, renew, or release the occupied object,
    /// even when it appears expired. A preceding GET is not write authority.
    /// Unsupported backends fail explicitly; never forward to a takeover API.
    async fn acquire_vacant_app_operation(
        &self,
        _app_id: &str,
    ) -> ContainerRuntimeResult<Option<Box<dyn shared_types::AppOperationLease>>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Vacant-only application mutex acquisition is unsupported".into(),
        ))
    }

    /// Acquire only the exact observed, still-expired native mutex. The caller
    /// must first verify current lifecycle, priority ledger and target ownership,
    /// then repeat normal durable admission before any business mutation. A
    /// changed/renewed/missing object is a definitive occupied result, never
    /// permission to create, rebase the observation, or take over its successor.
    async fn acquire_observed_expired_app_operation(
        &self,
        _app_id: &str,
        _current_lifecycle_id: &str,
        _observed: &super::types::AppOperationMutexIdentity,
    ) -> ContainerRuntimeResult<Option<Box<dyn shared_types::AppOperationLease>>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Observed-expired application mutex acquisition is unsupported".into(),
        ))
    }

    async fn acquire_app_operation(
        &self,
        _app_id: &str,
    ) -> ContainerRuntimeResult<Option<Box<dyn shared_types::AppOperationLease>>> {
        Ok(None)
    }

    /// Prepare an attempt-specific mutex without an unregistered Docker marker.
    /// The caller binds its receipt durably before activation or compute writes.
    async fn prepare_compute_operation(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _scope: shared_types::UserAppOperationScope,
    ) -> ContainerRuntimeResult<Box<dyn shared_types::PreparedComputeLease>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Prepared compute leases are unsupported".into(),
        ))
    }

    /// Retain the exact original Docker fd/inode/token while recovering a
    /// proven Stop result. This must not create, truncate or renew a marker.
    async fn resume_original_compute_operation(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _scope: shared_types::UserAppOperationScope,
        _receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<Box<dyn shared_types::AppOperationLease>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Retained compute guards are unsupported".into(),
        ))
    }

    /// Retain physical exclusion BEFORE revoking an early compute executor.
    /// A live holder must leave the original durable Running record unchanged.
    /// Dropping an acquired guard must not clear markers or delete Leases.
    async fn prepare_compute_handoff(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _scope: shared_types::UserAppOperationScope,
        _receipt: Option<&shared_types::UserAppOperationLeaseReceipt>,
    ) -> ContainerRuntimeResult<super::types::ComputeHandoff> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Early compute handoff observation is unsupported".into(),
        ))
    }

    /// Retain a creation settlement fence without allowing unqualified
    /// receipt cleanup to remove it before the terminal CAS.
    async fn prepare_creation_settlement_handoff(
        &self,
        context: &shared_types::UserAppExecutionContext,
        receipt: Option<&shared_types::UserAppOperationLeaseReceipt>,
    ) -> ContainerRuntimeResult<super::types::ComputeHandoff> {
        self.prepare_compute_handoff(context, shared_types::UserAppOperationScope::Dev, receipt)
            .await
    }

    /// Remove an expired, marked recovery-only Lease of the exact execution.
    /// Business leases and still-held recovery leases are kept.
    async fn clear_expired_registered_creation_fence(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _observed: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }

    /// Register the native mutex of an execution whose mutex the handoff just
    /// observed absent, under that execution's own durable identity, so a
    /// settlement can hold physical exclusion across its database CAS. The
    /// handle authorizes no compute write and is released once that CAS has
    /// returned. `Ok(None)`: the name is occupied again, or the backend has no
    /// such mutex for this scope; the caller keeps its record and observes
    /// again later.
    async fn register_absent_compute_fence(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _scope: shared_types::UserAppOperationScope,
    ) -> ContainerRuntimeResult<Option<Box<dyn shared_types::AppOperationLease>>> {
        Ok(None)
    }

    /// Inspect only an executor already revoked by an early-stage store CAS.
    /// No fallback from an observation error to an absent or released lease.
    async fn inspect_compute_drain_lease(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _scope: shared_types::UserAppOperationScope,
        _receipt: Option<&shared_types::UserAppOperationLeaseReceipt>,
    ) -> ContainerRuntimeResult<shared_types::ComputeLeaseInspection> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Compute lease inspection is unsupported".into(),
        ))
    }

    /// The coordinator has verified this exact previous ordinary owner is
    /// terminal and has no execution authority. Release only an unchanged,
    /// expired mutex using the observed UID/token/resourceVersion. This never
    /// authorizes compute mutations or releases a successor's lease.
    async fn release_previous_compute_lease(
        &self,
        _current: &shared_types::UserAppExecutionContext,
        _scope: shared_types::UserAppOperationScope,
        _owner: &shared_types::UserAppExecutionContext,
        _receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Previous compute lease release is unsupported".into(),
        ))
    }

    /// Builder-family runtime mutex for dev-scope operations. Durable receipts
    /// must carry the UserappBuilder service family. Named distinctly from
    /// AgentContainerRuntime::acquire_builder_operation so `dyn ContainerRuntime`
    /// call sites stay unambiguous.
    async fn acquire_builder_family_operation(
        &self,
        _app_id: &str,
    ) -> ContainerRuntimeResult<Box<dyn shared_types::AppOperationLease>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "builder-family operation lease unsupported".into(),
        ))
    }

    /// Sweep migration-stock operation locks: delete those older than
    /// `older_than` under uid preconditions and return their names for
    /// logging. Deletion only releases a stale mutex — it never authorizes
    /// any mutation. Runtimes without a legacy lock mechanism no-op.
    async fn sweep_legacy_operation_locks(
        &self,
        _older_than: std::time::Duration,
    ) -> ContainerRuntimeResult<Vec<String>> {
        Ok(Vec::new())
    }

    /// Delete only the captured compute identities, never newly discovered resources.
    async fn delete_app_snapshot(
        &self,
        _snapshot: &shared_types::AppDeletionSnapshot,
    ) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "identity-bound deletion is not supported by this runtime".into(),
        ))
    }

    async fn delete_deployment(&self, app_id: &str) -> ContainerRuntimeResult<()> {
        let _ = app_id;
        Err(ContainerRuntimeError::ConfigurationError(
            "delete_deployment not supported by this runtime".to_string(),
        ))
    }

    /// 实时查询 Deployment 运行时状态（供 app_manager 无状态化读路径）
    async fn get_deployment_status(
        &self,
        app_id: &str,
    ) -> ContainerRuntimeResult<Option<DeploymentStatus>> {
        let _ = app_id;
        Err(ContainerRuntimeError::ConfigurationError(
            "get_deployment_status not supported by this runtime".to_string(),
        ))
    }

    /// 结构化应用 Pod 故障观察（部署等待循环的确定性失败信号数据源）。
    ///
    /// 按 [`AppDeployTarget`] 核验每个 Pod 的归属身份（完整 owner 链 → 目标
    /// Deployment UID ∧ pod template 携带目标令牌）；列表观察失败返回 Err
    /// （与"无 Pod"的 NoPod 严格区分）。默认返回空 vec = 该运行时无观察
    /// 能力（Docker 模式天然 no-op，等待循环只跳过故障分类）。
    async fn observe_app_pods(
        &self,
        app_id: &str,
        target: &crate::AppDeployTarget,
    ) -> ContainerRuntimeResult<Vec<crate::PodObservation>> {
        let _ = (app_id, target);
        Ok(Vec::new())
    }

    /// 读 app 当前容器的 `command`/`env` 快照（`update` 部分更新回退用，见
    /// [`ContainerSpecSnapshot`]）。
    ///
    /// 默认返回空快照（不支持时回退为空 = 保持旧行为）；K8s/Docker 重写读 live 容器。
    /// 仅在 `request.command`/`env` 为 None 时由 `app_manager::build_container_params_from_update`
    /// 用作回退，避免部分更新静默清空 → CrashLoop / 丢环境变量。
    async fn get_app_container_spec(
        &self,
        app_id: &str,
    ) -> ContainerRuntimeResult<ContainerSpecSnapshot> {
        let _ = app_id;
        Ok(ContainerSpecSnapshot::default())
    }

    /// 列出当前 runtime 托管的所有 Userapp Deployment（供对账接口）
    async fn list_deployments(&self) -> ContainerRuntimeResult<Vec<DeploymentStatus>> {
        Err(ContainerRuntimeError::ConfigurationError(
            "list_deployments not supported by this runtime".to_string(),
        ))
    }

    /// 拉取 app 容器的 stdout/stderr 日志（最近 `tail` 行）。
    ///
    /// K8s 经 Pod logs API（按 app-id label 定位 Pod）；Docker 经 `docker logs`。
    /// `timestamps=true` 时 K8s/Docker 在每行前缀 RFC3339 时间戳，由实现解析回 timestamp 字段。
    /// **`follow` 流式当前未实现**（返回 tail 快照），SSE/WebSocket 流式留待后续增强。
    async fn get_app_logs(
        &self,
        app_id: &str,
        tail: u32,
        timestamps: bool,
    ) -> ContainerRuntimeResult<Vec<ContainerLogEntry>> {
        let _ = (app_id, tail, timestamps);
        Err(ContainerRuntimeError::ConfigurationError(
            "get_app_logs not supported by this runtime".to_string(),
        ))
    }

    /// 启动日志**流**（follow），返回一个 mpsc::Receiver。
    ///
    /// runtime 内部 spawn 任务读取容器日志源（K8s `log_stream(follow)` / Docker `logs(follow)`），
    /// 逐行 send 到 channel。**receiver drop 即取消**：客户端断开 → handler 退出 → receiver 析构
    /// → runtime 任务的 send 出错 → 任务终止并释放日志源（服务端停止 follow）。
    /// `tail` 为起始历史行数（0 = 不取历史，仅 follow 新行）。
    async fn stream_app_logs(
        &self,
        app_id: &str,
        tail: u32,
    ) -> ContainerRuntimeResult<mpsc::Receiver<ContainerLogEntry>> {
        let _ = (app_id, tail);
        Err(ContainerRuntimeError::ConfigurationError(
            "stream_app_logs not supported by this runtime".to_string(),
        ))
    }

    /// 在 Userapp 容器内执行命令（exec）。
    ///
    /// 用于数据库管理等场景（reset-password / create-database：在 app 容器内跑 psql，
    /// 利用本地 trust 认证绕过当前密码）。默认不支持（返回 ConfigurationError），
    /// DockerRuntime 用 bollard exec、KubernetesRuntime 用 kube-rs exec 实现。
    /// `command` 是完整命令（如 `["sh","-c","psql -c ..."]`），容器内 sh 可展开镜像 ENV。
    async fn exec(
        &self,
        _app_id: &str,
        _command: Vec<String>,
    ) -> ContainerRuntimeResult<ExecResult> {
        Err(ContainerRuntimeError::ConfigurationError(
            "exec not supported by this runtime".to_string(),
        ))
    }

    /// Execute against a captured physical container/pod and deployment generation.
    /// Caller must own the durable operation and retain its runtime lease. Never
    /// fall back to name-based exec when identity-bound execution is unavailable.
    async fn capture_app_configuration_target(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _generation: &str,
    ) -> ContainerRuntimeResult<shared_types::RuntimeConfigurationTarget> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Identity-bound configuration target capture is unsupported by this runtime".into(),
        ))
    }

    async fn exec_app_configuration_target(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _target: &shared_types::RuntimeConfigurationTarget,
        _command: Vec<String>,
    ) -> ContainerRuntimeResult<ExecResult> {
        Err(ContainerRuntimeError::ConfigurationError(
            "Identity-bound configuration execution is unsupported by this runtime".into(),
        ))
    }

    /// 查询 app 相关的 K8s Events（Pod 调度/拉取/启动/崩溃事件）。
    /// 默认返回空（Docker 模式无 events 概念）。
    async fn get_app_events(&self, app_id: &str) -> ContainerRuntimeResult<Vec<AppEventInfo>> {
        let _ = app_id;
        Ok(vec![])
    }

    /// 查询 app 实时资源用量（CPU/内存用量 + 限额）。
    /// K8s 实现：metrics.k8s.io PodMetrics（用量）+ pod spec resources.limits（限额）。
    /// network（rx/tx）metrics.k8s.io 不提供，故不含。默认返回空（后端未实现/无 metrics-server），
    /// app_manager 层据此 + restart_count 组装对外 ResourceStats（用量 0 即降级为 0，不 500）。
    async fn get_app_resource_usage(&self, app_id: &str) -> ContainerRuntimeResult<ResourceUsage> {
        let _ = app_id;
        Ok(ResourceUsage::default())
    }

    /// 按[`ServiceType`]维度查询容器资源用量——env 显式化路由用：
    /// prod 运行容器走 [`Self::get_app_resource_usage`]；开发容器
    /// （UserappBuilder）经此方法以双键 label selector
    /// （`app.kubernetes.io/instance` + `rcoder.io/service-type`）定位 Pod。
    /// 默认返回空（Docker/compose 形态 metrics 本就缺失，语义为降级 0 不报错）。
    async fn get_app_resource_usage_for(
        &self,
        app_id: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<ResourceUsage> {
        let _ = (app_id, service_type);
        Ok(ResourceUsage::default())
    }

    /// 校验 app 管理前置条件（启动时 Fail Fast，防静默失败）
    ///
    /// K8s 模式探测 RBAC（list deployments，403 则明确报错指向 ClusterRole 缺权限）；
    /// Docker 模式默认 Ok。失败返回错误，调用方（AppService::new）据此 log warn 不阻塞启动
    /// （避免 API Server 临时不可达导致 rcoder 启动卡死）。
    async fn validate_app_prerequisites(&self) -> ContainerRuntimeResult<()> {
        Ok(())
    }
}

// ============================================================================
// 聚合 super-trait — ContainerRuntime (A + B + C) / UserAppRuntime (B + C 视图)
// ============================================================================

/// Userapp 视图: 同时具备 workspace (B) + Userapp Deployment (C) 能力, **不含 agent (A)**.
///
/// 供 app_manager 类型收紧 (file_server_embed 同理用 [`WorkspaceRuntime`] 单独收紧):
/// 任何调用点声明 `Arc<dyn UserAppRuntime>` 即可在编译期阻止使用 agent 方法 (Group A),
/// 暴露 ISP 违规 (设计上 app_manager 不该依赖 agent 能力).
///
/// **必须**作为 [`ContainerRuntime`] 的声明式 super-trait (而非仅 blanket impl) 才能让
/// trait 对象经 trait upcasting (Rust 1.86+) 从 `dyn ContainerRuntime` 收缩到 `dyn UserAppRuntime` ——
/// blanket impl 只对具体类型生效, 不改变 trait 对象的 super-trait 链.
pub trait UserAppRuntime: WorkspaceRuntime + UserAppDeploymentRuntime {}
impl<T> UserAppRuntime for T where T: WorkspaceRuntime + UserAppDeploymentRuntime {}

/// 聚合 super-trait: 同时具备 agent / workspace / Userapp 三类能力。
///
/// 旧调用点 (`Arc<dyn ContainerRuntime>`) 零改 —— 任何 impl A+B+C 的具体类型
/// (KubernetesRuntime / DockerRuntime) 自动 impl ContainerRuntime:
///   - A/B/C 由具体 impl 块提供;
///   - UserAppRuntime 由上方 blanket impl 自动提供 (B+C 已满足);
///   - ContainerRuntime 由下方 blanket impl 自动提供 (A+B+C+UserAppRuntime 已满足).
///
/// trait 对象经 trait upcasting (Rust 1.86+) 可收缩到任一子 trait:
///   `Arc<dyn ContainerRuntime>` → `Arc<dyn AgentContainerRuntime>` / `Arc<dyn WorkspaceRuntime>`
///   / `Arc<dyn UserAppDeploymentRuntime>` / `Arc<dyn UserAppRuntime>` 均可直接 upcast.
pub trait ContainerRuntime:
    AgentContainerRuntime + WorkspaceRuntime + UserAppDeploymentRuntime + UserAppRuntime
{
}

// Blanket impl: 任何 A+B+C+UserAppRuntime 类型自动 impl ContainerRuntime.
// Rust 不凭 super-trait bounds 自动 impl (即使 trait 体为空), 需显式声明 blanket impl.
// 含 `?Sized` 以覆盖 `dyn ContainerRuntime` 自身 (理论上可被嵌套 upcast).
impl<T> ContainerRuntime for T where
    T: AgentContainerRuntime
        + WorkspaceRuntime
        + UserAppDeploymentRuntime
        + UserAppRuntime
        + ?Sized
{
}
