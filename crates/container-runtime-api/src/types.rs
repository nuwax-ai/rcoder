//! Container runtime 类型定义（错误、状态、Userapp 相关 DTO）

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use shared_types::ServiceType;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;
use utoipa::ToSchema;

use crate::ContainerRuntime;
pub use shared_types::{AgentWorkspaceIdentity, VerifiedAgentReplacement};

/// Observation of an original coordinator lease, separate from write authority.
/// No persisted or HTTP representation. Unsupported backends stay unconfirmed;
/// observed absence and expiry never prove a completed runtime mutation or
/// authorize a write by themselves.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AppOperationLeaseObservation {
    Held,
    ExpiredOriginalIdentity,
    /// The receipt's own runtime object is verifiably absent at observation
    /// time (backend checked both the Lease and legacy ConfigMap forms and
    /// found nothing under the recorded name/scope). Distinct from
    /// `Unconfirmed`, which also covers backends that cannot check.
    /// This proves ONLY the object's absence then: it does not prove the
    /// holder process exited, does not prove already-issued writes have
    /// settled, and never authorizes drain or takeover by itself.
    AbsentOriginalIdentity,
    Unconfirmed,
}

/// Per-candidate outcome of one mount lookup for log directories.
///
/// A candidate that appears in neither field is confirmed to be mounted by no
/// container. A failure that concerns one candidate is reported in
/// `unconfirmed` and leaves the other candidates decidable; an `Err` from
/// [`crate::AgentContainerRuntime::mounted_log_directories`] is reserved for
/// failures that invalidate the whole inventory.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LogDirectoryMounts {
    /// Candidates that some container still mounts.
    pub mounted: HashSet<PathBuf>,
    /// Candidates whose mount status could not be confirmed, with the reason,
    /// indexed by path. Callers must keep them: none of them may be treated as
    /// unmounted.
    pub unconfirmed: HashMap<PathBuf, String>,
}

impl LogDirectoryMounts {
    /// The recorded reason when `candidate` is unconfirmed.
    #[must_use]
    pub fn unconfirmed_reason(&self, candidate: &Path) -> Option<&str> {
        self.unconfirmed.get(candidate).map(String::as_str)
    }
}

/// Why the runtime refused permission to delete a candidate log directory.
/// The directory stays in both cases; the two differ only in whether the
/// caller should treat it as noteworthy.
#[derive(Debug, Eq, PartialEq)]
pub enum ReclaimRefused {
    /// A container still being created has registered the candidate, or a
    /// path below it. Normal and transient: the directory is looked at
    /// again on a later sweep.
    InUse(String),
    /// The runtime could not decide. Needs attention.
    Unconfirmed(String),
}

impl ReclaimRefused {
    /// The recorded reason.
    #[must_use]
    pub fn reason(&self) -> &str {
        match self {
            Self::InUse(reason) | Self::Unconfirmed(reason) => reason,
        }
    }
}

impl std::fmt::Display for ReclaimRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InUse(reason) => write!(f, "still in use: {reason}"),
            Self::Unconfirmed(reason) => write!(f, "unconfirmed: {reason}"),
        }
    }
}

/// Permission to delete one candidate log directory, taken from the runtime
/// as the last step before deleting it and held until the deletion has
/// returned. Dropping it is what tells creators they may bind the path
/// again, so keep it alive for exactly as long as the deletion runs.
pub struct ReclaimPermit {
    release: Option<Box<dyn FnOnce() + Send>>,
}

impl ReclaimPermit {
    /// A permit with no runtime state behind it.
    #[must_use]
    pub fn noop() -> Self {
        Self { release: None }
    }

    /// A permit that runs `release` once, when dropped.
    pub fn release_on_drop(release: impl FnOnce() + Send + 'static) -> Self {
        Self {
            release: Some(Box::new(release)),
        }
    }
}

impl Drop for ReclaimPermit {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

impl std::fmt::Debug for ReclaimPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReclaimPermit")
    }
}

/// Pre-fence physical exclusion for an early compute coordinator. This is not
/// a stop receipt and never grants permission to submit a runtime mutation.
#[async_trait::async_trait]
pub trait ComputeHandoffGuard: Send + Sync {
    /// Release this exact holder after the terminal CAS. Backends without a
    /// generation-aware release drop their guard and use the persisted receipt.
    async fn release_after_settlement(self: Box<Self>) -> Option<ContainerRuntimeResult<()>> {
        None
    }
}

/// Result of physically observing an early coordinator before durable fencing.
pub enum ComputeHandoff {
    /// A real FD holder or an exact Lease with current renewal still executes.
    Held,
    /// The current native mutex was actually observed absent. No object is
    /// created merely to observe it; durable CAS fences any late prepare.
    Vacant { original_absent: bool },
    /// Keep the physical exclusion until the durable reservation has committed.
    Acquired {
        guard: Box<dyn ComputeHandoffGuard>,
        /// The captured physical identity is absent or no longer owns this
        /// mutex. A same-original prepared attempt may now occupy it; this
        /// observation must not replace the stored historical receipt.
        original_absent: bool,
    },
    /// An observed predecessor or changed identity requires its existing proof
    /// path. Historical metadata alone cannot authorize taking that mutex.
    Deferred(Box<shared_types::ComputeLeaseInspection>),
}

impl ComputeHandoff {
    /// Retain detailed physical evidence without inflating the common result.
    pub fn deferred(inspection: shared_types::ComputeLeaseInspection) -> Self {
        Self::Deferred(Box::new(inspection))
    }
}

/// Ephemeral observation of the production application mutex, never a receipt
/// or permission to acquire, renew, release, or mutate an application. A missing
/// lifecycle annotation is observable, but cannot authorize any write.
/// Deliberately has no serialization or HTTP schema representation.
#[derive(Clone, Eq, PartialEq)]
pub struct AppOperationMutexIdentity {
    pub namespace: String,
    pub name: String,
    pub uid: String,
    pub token: String,
    pub resource_version: String,
    pub lifecycle_id: Option<String>,
}

impl std::fmt::Debug for AppOperationMutexIdentity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AppOperationMutexIdentity")
            .field("namespace", &self.namespace)
            .field("name", &self.name)
            .field("uid", &self.uid)
            .field("token", &"[redacted]")
            .field("resource_version", &self.resource_version)
            .field("lifecycle_id", &self.lifecycle_id)
            .finish()
    }
}

/// Read-only native Lease state, not proof that legacy lock metadata is absent.
/// Even `Absent` requires vacant-only acquisition and normal durable admission
/// before writes; it says nothing about completion of old in-flight work.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AppOperationMutexObservation {
    Absent,
    Occupied(AppOperationMutexIdentity),
    /// The native mutex is present but its renewal expired. This is only a
    /// candidate for exact conditional acquisition after current admission
    /// checks; it never establishes completion of the old business writes.
    Expired(AppOperationMutexIdentity),
    Unconfirmed,
}

/// Read-only discovery of a historical builder creation's native operation
/// authority for a stale `Running` EnsureBuilder that never persisted a
/// lease receipt binding. Located by durable identity only (name from the
/// app/family, holder from the record's executor/operation) — never from a
/// fabricated receipt. `ExpiredOriginal` is the only positive "the original
/// executor provably stopped renewing" witness; no variant grants write
/// authority or proves the original business writes completed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UnboundBuilderCreationAuthority {
    /// Held by exactly this execution identity (holder `executor:operation`,
    /// required execution annotations matching) and the native
    /// renewal is expired. Carries the observed holder for audit.
    ExpiredOriginal {
        holder: String,
        /// Actual native UID/version or device/inode, never a synthetic
        /// completion receipt. Persist before settlement so terminal cleanup
        /// can retry across crashes, including historical unbound markers.
        receipt: shared_types::UserAppOperationLeaseReceipt,
    },
    /// Held by this identity and still being renewed: a live executor may
    /// still be executing or confirming. The record must stay untouched.
    ActiveOriginal,
    /// Present but owned by another execution (successor takeover or a
    /// different operation): not ours to judge or release.
    Foreign { holder: Option<String> },
    /// No native mutex was observed. This is a hint for conditional physical
    /// handoff, not proof that a delayed execution cannot acquire it later.
    Absent,
    /// This backend cannot discover authority without a persisted receipt.
    Unsupported,
}

/// Container runtime errors
#[derive(Error, Debug)]
pub enum ContainerRuntimeError {
    /// All issued writes have returned; retained resources are for Stop to clean.
    /// Never produced by dropping an in-flight mutation future.
    #[error("Builder creation cancelled after acknowledged writes")]
    CreationCancelled,
    #[error(transparent)]
    OperationInProgress(Box<shared_types::UserAppOperationInProgress>),
    #[error("Runtime request rejected: {0}")]
    RequestRejected(shared_types::RuntimeRequestRejection),
    #[error("Application preparation failed before replacement: {0}")]
    PreparationFailed(shared_types::AppPreparationFailure),
    #[error("Concurrent resource update: {0}")]
    Conflict(String),
    #[error("Connection error: {0}")]
    ConnectionError(String),

    #[error("Container creation failed: {0}")]
    ContainerCreationError(String),

    /// Docker create already acknowledged this physical container. A later
    /// request's rejection does not reject or roll back the whole creation.
    /// Retain its recovery fence until the confirmed partial resource settles.
    #[error(
        "Docker container {container_id} exists but {phase} failed: {source}{recording_note}",
        recording_note = docker_recording_failure_note(.recording_failure.as_deref())
    )]
    DockerCreationIncomplete {
        container_id: String,
        phase: DockerCreationPhase,
        #[source]
        source: Box<ContainerRuntimeError>,
        /// Secondary diagnostic; never replaces the original phase failure or
        /// turns the acknowledged create into a whole-operation rejection.
        recording_failure: Option<Box<ContainerRuntimeError>>,
    },

    #[error("Container start failed: {0}")]
    ContainerStartError(String),

    #[error("Container stop failed: {0}")]
    ContainerStopError(String),

    /// The owned workload exists, but no running management container is available.
    /// Not an ownership/transport error and never permission to bypass admission.
    #[error("Owned management container is not running")]
    ManagementNotRunning,

    #[error("Container not found: {0}")]
    ContainerNotFound(String),

    #[error("Configuration error: {0}")]
    ConfigurationError(String),

    #[error("Timeout: {0}")]
    Timeout(String),

    #[error("Kubernetes error: {0}")]
    K8sError(String),

    #[error("Docker error: {0}")]
    DockerError(String),

    #[error("Container exec failed: {0}")]
    ContainerExecError(String),

    /// A multi-stage creation chain aborted at [`CreationProgress::failed_at`].
    /// The `source` preserves the original error for wire-faithful mapping;
    /// `progress` carries the in-process orchestration knowledge (stages,
    /// retained idempotent resources, rejection definitiveness) that upper
    /// layers may use to prove the whole operation can safely finish as
    /// Failed. This is NOT derived from remote observation.
    #[error("Application creation aborted: {source}")]
    CreationAborted {
        progress: CreationProgress,
        source: Box<ContainerRuntimeError>,
    },
}

fn docker_recording_failure_note(error: Option<&ContainerRuntimeError>) -> String {
    error
        .map(|error| format!("; partial creation evidence could not be recorded: {error}"))
        .unwrap_or_default()
}

/// Docker stages after create has returned a physical container ID. These are
/// separate from the Kubernetes application orchestration stages below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockerCreationPhase {
    Start,
    Observe,
}

impl std::fmt::Display for DockerCreationPhase {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Start => "start",
            Self::Observe => "observe started container",
        })
    }
}

/// One stage of the K8s application creation chain, in execution order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub enum CreationStage {
    /// Read-only capture of the current deployment identity (no write-capable
    /// call exists at this stage).
    #[default]
    Capture,
    /// Workspace PVC ensure: read-verify when the PVC exists, create only
    /// when absent.
    PvcEnsure,
    /// Conditional storage-claim annotation writes (uid/resourceVersion
    /// preconditions; may touch several PVCs in sequence).
    StorageClaim,
    /// Generation ConfigMap/Secret writes plus the conditional Deployment
    /// submit. The first stage whose retained artifacts are not idempotent.
    WriteGeneration,
    /// Service publish.
    ApplyService,
}

impl CreationStage {
    /// Stages whose failure can never carry a whole-operation safe-finish
    /// proof: once generation writes start, retained artifacts are no longer
    /// idempotent and a definitive rejection of one request does not describe
    /// the whole operation.
    pub fn generation_started(self) -> bool {
        matches!(self, Self::WriteGeneration | Self::ApplyService)
    }
}

/// Cumulative progress of a creation chain up to its failure point. Recorded
/// by the orchestrator as stages complete — in-process knowledge, never
/// inferred from post-hoc remote reads (a late-landing in-flight request is
/// invisible to observation, which is exactly why the proof below only relies
/// on per-request definitive outcomes).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CreationProgress {
    /// Stage whose request failed.
    pub failed_at: CreationStage,
    /// Whether the failing request itself returned a definitive rejection
    /// (conditional-write precondition failure, explicit API denial, or local
    /// validation before dispatch) rather than a timeout/transport/5xx whose
    /// remote outcome remains pending.
    pub definitive_rejection: bool,
    /// Idempotent artifacts this operation may leave behind (PVC ensure /
    /// claim annotations). Recorded explicitly so a safe failure never
    /// masquerades as zero mutation.
    pub retained_idempotent_resources: Vec<String>,
}

impl CreationProgress {
    /// Whole-operation safe-finish predicate: the caller may settle the
    /// operation as Failed (releasing fences) because every issued request
    /// either completed or was definitively rejected, and no
    /// generation-or-later stage was ever attempted.
    pub fn safe_finish_ok(&self) -> bool {
        if self.failed_at.generation_started() {
            return false;
        }
        // Capture has no write-capable call: nothing was dispatched, so a
        // lost response proves nothing is pending. Ensure/claim stages may
        // dispatch writes, so only a definitive rejection counts.
        self.failed_at == CreationStage::Capture || self.definitive_rejection
    }

    /// Human-readable retention summary (empty means nothing was attempted).
    pub fn retained_summary(&self) -> String {
        if self.retained_idempotent_resources.is_empty() {
            "no remote writes were issued".to_string()
        } else {
            self.retained_idempotent_resources.join(", ")
        }
    }
}

impl ContainerRuntimeError {
    /// Whether this error class represents a definitive rejection of the
    /// request (nothing remains pending remotely), as opposed to
    /// timeout/transport/5xx classes whose outcome may still land.
    pub fn is_definitive_rejection(&self) -> bool {
        matches!(
            self,
            Self::Conflict(_)
                | Self::RequestRejected(_)
                | Self::ConfigurationError(_)
                | Self::ContainerNotFound(_)
        )
    }

    /// Whether this failure proves that no runtime mutation remains in flight:
    /// a definitive/local rejection, or a preparation failure that happened
    /// before replacement/start writes. Callers may release the operation fence
    /// and retry from the original entry; transport/5xx write failures remain
    /// unknown and protected.
    pub fn is_pre_mutation_failure(&self) -> bool {
        self.is_definitive_rejection() || matches!(self, Self::PreparationFailed(_))
    }

    /// Convert a known pre-write failure into the common preparation-failure
    /// class without flattening definitive rejection types. Must only be used
    /// at a boundary where no write-capable request has been dispatched.
    pub fn into_pre_mutation_failure(self) -> Self {
        if self.is_pre_mutation_failure() {
            self
        } else {
            Self::PreparationFailed(shared_types::AppPreparationFailure {
                message: self.to_string(),
            })
        }
    }

    /// True when this error is a creation abort carrying a whole-operation
    /// safe-finish proof (see [`CreationProgress::safe_finish_ok`]).
    pub fn creation_safe_finish(&self) -> bool {
        matches!(
            self,
            Self::CreationAborted { progress, .. } if progress.safe_finish_ok()
        )
    }

    /// Retention note for a safe finish; `None` when the abort does not
    /// qualify (upper layers must not decorate unsafe failures with it).
    pub fn creation_safe_finish_note(&self) -> Option<String> {
        match self {
            Self::CreationAborted { progress, .. } if progress.safe_finish_ok() => {
                Some(progress.retained_summary())
            }
            _ => None,
        }
    }
}

/// Result type for container operations
pub type ContainerRuntimeResult<T> = Result<T, ContainerRuntimeError>;

/// exec 命令执行结果(Userapp 容器内跑命令的输出)
#[derive(Debug, Clone)]
pub struct ExecResult {
    /// 标准输出
    pub stdout: String,
    /// 标准错误
    pub stderr: String,
    /// 退出码(0 = 成功;-1 表示无法获取)
    pub exit_code: i64,
}

/// Non-persisted evidence for attributing a diagnostic to one observed stream.
/// A logical name alone cannot identify a replaced Pod or Docker container.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentPodDiagnosticEvidence {
    pub physical_id: String,
    pub termination_finished_at: Option<DateTime<Utc>>,
    pub current_termination: bool,
}

/// agent pod 容器诊断结果(用于 gRPC 连接失败时定位真实根因:OOM/CrashLoop/缺失等)。
///
/// `transport error` 往往只是"连不上"的表象,真实根因可能是容器被 OOMKilled、
/// CrashLoopBackOff、或容器不存在。本结构承载诊断出的结构化根因,供错误生成层
/// 据此决定错误信息(根因为主,transport 原文降级为日志/附注)。
#[derive(Debug, Clone, PartialEq)]
pub struct AgentPodDiagnostic {
    /// Missing evidence only limits error attribution; never compute admission.
    pub evidence: Option<AgentPodDiagnosticEvidence>,
    /// pod/容器是否存在(不存在本身就是一种根因)
    pub exists: bool,
    /// 容器是否 ready(ready=false 可能是启动中或异常)
    pub ready: bool,
    /// 重启次数(频繁重启暗示崩溃)
    pub restart_count: u32,
    /// 上一次终止原因(如 "OOMKilled")
    pub last_terminate_reason: Option<String>,
    /// 上一次退出码(如 137 = SIGKILL/OOM)
    pub last_exit_code: Option<i32>,
    /// 当前 waiting 原因(如 "CrashLoopBackOff" / "ContainerCreating")
    pub waiting_reason: Option<String>,
    /// 可读详情(组合描述,供日志/排查)
    pub detail: Option<String>,
}

impl AgentPodDiagnostic {
    /// 是否存在明确根因(OOM 终止 / CrashLoop / 容器缺失)。
    ///
    /// 返回 true 时,`transport error` 多半只是表象,真实根因在此结构里,
    /// 错误信息应以根因为主。`ContainerCreating` 是正常拉起中间态,不计为根因。
    pub fn has_root_cause(&self) -> bool {
        self.last_terminate_reason.is_some()
            || matches!(self.waiting_reason.as_deref(), Some(r) if r != "ContainerCreating")
            || !self.exists
    }

    /// 是否为 OOMKilled 根因
    pub fn is_oom(&self) -> bool {
        self.last_terminate_reason.as_deref() == Some("OOMKilled")
    }

    /// 是否正在启动/重启中(pod 存在但未 ready,且非 CrashLoopBackOff —— 值得等 ready)。
    /// 默认诊断(未知)返回 false,避免误触发智能等待。
    pub fn is_starting_up(&self) -> bool {
        self.exists && !self.ready && self.waiting_reason.as_deref() != Some("CrashLoopBackOff")
    }

    /// 是否 CrashLoopBackOff(反复崩溃,不该傻等 ready)
    pub fn is_crash_loop(&self) -> bool {
        self.waiting_reason.as_deref() == Some("CrashLoopBackOff")
    }
}

/// 诊断上下文:把"诊断一次 agent 容器"所需的输入(runtime + identifier + service_type)打包,
/// 供不持有 `AppState` 的层(如 rcoder SSE 共享流的后台 task)按需触发诊断。
///
/// 定义在共享 crate(`container-runtime-api`)而非 rcoder 内部,是为了规避 rcoder 同时作为
/// lib + bin 编译时"同一类型出现两个 crate 实例"导致的类型分裂 —— 放这里 lib/bin 引用的是
/// **同一个** `DiagCtx`。`Option<Arc<DiagCtx>>` 语义:Some 才诊断,O None 回退通用文案。
pub struct DiagCtx {
    /// Physical origin resolved for this SSE, not a later logical-name lookup.
    pub expected_container_id: Option<String>,
    /// 容器运行时抽象(Docker / K8s),来自 AppState.runtime()
    pub runtime: Arc<dyn ContainerRuntime>,
    /// 容器逻辑标识:ComputerAgentRunner=user_id,WebAgentRunner=project_id
    pub identifier: String,
    /// 服务类型(决定 agent_pod_name 如何拼装)
    pub service_type: ServiceType,
}

/// 默认诊断 = "未知/不支持"。
///
/// 关键:exists=true、ready=true,使 [`AgentPodDiagnostic::has_root_cause`] 与
/// [`AgentPodDiagnostic::is_starting_up`] 均返回 false —— 调用方据此走"无根因保留原文"
/// 分支,不会把不支持诊断的 runtime 误判为"容器缺失"或"启动中"。
impl Default for AgentPodDiagnostic {
    fn default() -> Self {
        Self {
            evidence: None,
            exists: true,
            ready: true,
            restart_count: 0,
            last_terminate_reason: None,
            last_exit_code: None,
            waiting_reason: None,
            detail: None,
        }
    }
}

#[cfg(test)]
mod creation_progress_tests {
    use super::{ContainerRuntimeError, CreationProgress, CreationStage};

    fn progress(failed_at: CreationStage, definitive: bool) -> CreationProgress {
        CreationProgress {
            failed_at,
            definitive_rejection: definitive,
            retained_idempotent_resources: Vec::new(),
        }
    }

    /// 安全结束谓词矩阵：捕获阶段任意错误安全（无写能力调用被发出）；
    /// ensure/claim 阶段仅确定性拒绝安全；generation 之后永不安全。
    #[test]
    fn safe_finish_matrix() {
        // 捕获阶段：只读，无在途写——超时也算安全
        assert!(progress(CreationStage::Capture, false).safe_finish_ok());
        assert!(progress(CreationStage::Capture, true).safe_finish_ok());
        // ensure/claim：确定性拒→安全；未知（超时/传输/5xx）→保持围栏
        assert!(progress(CreationStage::PvcEnsure, true).safe_finish_ok());
        assert!(!progress(CreationStage::PvcEnsure, false).safe_finish_ok());
        assert!(progress(CreationStage::StorageClaim, true).safe_finish_ok());
        assert!(!progress(CreationStage::StorageClaim, false).safe_finish_ok());
        // generation 写面开始后：确定性拒也不构成整操作证明（保留物非幂等）
        assert!(!progress(CreationStage::WriteGeneration, true).safe_finish_ok());
        assert!(!progress(CreationStage::ApplyService, true).safe_finish_ok());
    }

    /// 确定性拒绝分类：条件写冲突/结构化拒绝/本地前置校验/404 是确定性；
    /// 超时/连接/5xx/K8sError 字符串不可证。
    #[test]
    fn definitive_rejection_classification() {
        assert!(ContainerRuntimeError::Conflict("precondition".into()).is_definitive_rejection());
        assert!(
            ContainerRuntimeError::RequestRejected(shared_types::RuntimeRequestRejection {
                status: 403,
                message: "denied".into()
            })
            .is_definitive_rejection()
        );
        assert!(
            ContainerRuntimeError::ConfigurationError("local".into()).is_definitive_rejection()
        );
        assert!(ContainerRuntimeError::ContainerNotFound("gone".into()).is_definitive_rejection());
        assert!(!ContainerRuntimeError::Timeout("pending".into()).is_definitive_rejection());
        assert!(!ContainerRuntimeError::ConnectionError("lost".into()).is_definitive_rejection());
        assert!(!ContainerRuntimeError::K8sError("503 text".into()).is_definitive_rejection());
    }

    #[test]
    fn pre_mutation_failure_classification() {
        let preparation =
            ContainerRuntimeError::PreparationFailed(shared_types::AppPreparationFailure {
                message: "read PVC failed before patch".into(),
            });
        assert!(preparation.is_pre_mutation_failure());
        assert!(
            ContainerRuntimeError::K8sError("PVC GET returned 503".into())
                .into_pre_mutation_failure()
                .is_pre_mutation_failure()
        );
        assert!(
            !ContainerRuntimeError::ConnectionError("write reply lost".into())
                .is_pre_mutation_failure()
        );
    }

    /// 安全结束注记仅在证明成立时给出，且显式列出保留物（无保留物=
    /// 「无远端写被发出」，不冒充零变更语义由清单自证）。
    #[test]
    fn safe_finish_note_gates_on_proof() {
        let safe = ContainerRuntimeError::CreationAborted {
            progress: CreationProgress {
                failed_at: CreationStage::StorageClaim,
                definitive_rejection: true,
                retained_idempotent_resources: vec!["workspace pvc ensured: p1".into()],
            },
            source: Box::new(ContainerRuntimeError::Conflict("rejected".into())),
        };
        assert_eq!(
            safe.creation_safe_finish_note().as_deref(),
            Some("workspace pvc ensured: p1")
        );
        assert!(safe.creation_safe_finish());

        let unsafe_abort = ContainerRuntimeError::CreationAborted {
            progress: progress(CreationStage::StorageClaim, false),
            source: Box::new(ContainerRuntimeError::Timeout("pending".into())),
        };
        assert_eq!(unsafe_abort.creation_safe_finish_note(), None);
        assert!(!unsafe_abort.creation_safe_finish());

        // 捕获阶段安全且无保留物：注记如实陈述「无远端写被发出」
        let nothing_issued = ContainerRuntimeError::CreationAborted {
            progress: progress(CreationStage::Capture, false),
            source: Box::new(ContainerRuntimeError::ConnectionError("probe lost".into())),
        };
        assert_eq!(
            nothing_issued.creation_safe_finish_note().as_deref(),
            Some("no remote writes were issued")
        );
    }
}

#[cfg(test)]
mod agent_pod_diagnostic_tests {
    use super::AgentPodDiagnostic;

    /// "存在且 ready、无任何根因" 的基准诊断
    fn healthy() -> AgentPodDiagnostic {
        AgentPodDiagnostic {
            evidence: None,
            exists: true,
            ready: true,
            restart_count: 0,
            last_terminate_reason: None,
            last_exit_code: None,
            waiting_reason: None,
            detail: None,
        }
    }

    #[test]
    fn default_is_unknown_no_root_cause_not_starting() {
        // 默认=未知:不应误判为根因或启动中(否则会误导错误生成 / 智能等待)
        let d = AgentPodDiagnostic::default();
        assert!(!d.has_root_cause());
        assert!(!d.is_starting_up());
        assert!(!d.is_oom());
        assert!(!d.is_crash_loop());
    }

    #[test]
    fn oomkilled_is_root_cause_and_oom() {
        let mut d = healthy();
        d.last_terminate_reason = Some("OOMKilled".to_string());
        d.last_exit_code = Some(137);
        d.restart_count = 2;
        assert!(d.has_root_cause());
        assert!(d.is_oom());
    }

    #[test]
    fn crash_loop_is_root_cause_but_not_starting() {
        let mut d = healthy();
        d.ready = false;
        d.waiting_reason = Some("CrashLoopBackOff".to_string());
        assert!(d.has_root_cause());
        assert!(d.is_crash_loop());
        assert!(
            !d.is_starting_up(),
            "CrashLoop 不应算启动中(不值得等 ready)"
        );
    }

    #[test]
    fn not_exists_is_root_cause() {
        let d = AgentPodDiagnostic {
            exists: false,
            ..healthy()
        };
        assert!(d.has_root_cause(), "容器缺失本身就是根因");
    }

    #[test]
    fn starting_up_when_exists_not_ready_no_crashloop() {
        let mut d = healthy();
        d.ready = false;
        // 存在、未 ready、非 CrashLoop → 启动中(智能等待应介入)
        assert!(d.is_starting_up());
        // 启动中(无 OOM/无 CrashLoop/容器在)不算 has_root_cause → 走"保留原文"或 starting 文案
        assert!(!d.has_root_cause());
    }

    #[test]
    fn container_creating_is_not_root_cause_but_is_starting() {
        let mut d = healthy();
        d.ready = false;
        d.waiting_reason = Some("ContainerCreating".to_string());
        // ContainerCreating 是正常拉起中间态,不计为根因
        assert!(!d.has_root_cause());
        assert!(d.is_starting_up());
    }
}

/// Container runtime status
#[derive(Debug, Clone, PartialEq)]
pub enum ContainerRuntimeStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    Unknown(String),
}

/// Read-only Computer workload observation for interactive resource queries.
///
/// `Starting` is evidence of live creation/reconciliation, not readiness and not
/// permission to dispatch. Callers must re-observe before using any identity.
#[derive(Debug, Clone)]
pub enum AgentWorkloadObservation {
    Absent,
    Starting { workload_uid: Option<String> },
    Running(RuntimeContainerInfo),
    Terminal(RuntimeContainerInfo),
}

/// Basic container info returned by runtime
#[derive(Debug, Clone)]
pub struct RuntimeContainerInfo {
    pub container_id: String,
    pub container_name: String,
    pub container_ip: String,
    pub status: ContainerRuntimeStatus,
    pub created_at: DateTime<Utc>,
    /// 容器环境变量（可选，用于获取 project_id 等信息）
    pub env_vars: Option<HashMap<String, String>>,
    /// 容器服务类型（结构化身份，消费方不再从 container_name 反解）：
    /// K8s 恒 `Some`（pod 标签 `rcoder.io/service-type` 直读）；Docker 为内存
    /// 缓存值（rcoder 生命周期内 `Some`，重启窗口 `None` 由名字反解兜底）。
    pub service_type: Option<ServiceType>,
    /// 身份槽位（与创建入参一一对应，**语义单一不兼任**——派生定位键走
    /// [`RuntimeContainerInfo::identity_key`] 的官方优先级，消费方不自行猜测）：
    pub project_id: Option<String>,
    /// computer 族用户标识
    pub user_id: Option<String>,
    /// 共享子 pod 标识（定位优先级最高）
    pub pod_id: Option<String>,
    /// userapp / userapp-builder 的 app 标识
    pub app_id: Option<String>,
    /// K8s workload 身份（STS `metadata.uid`，ownerReference 一跳权威派生；
    /// 注册表零包袱方案 §1.1）：与 Pod UID（container_id）一同捕获。
    /// Docker 恒 None；Deployment 族（owner 是 ReplicaSet）不在热路径两跳
    /// 解析——其绑定身份由部署捕获侧写入 userapp 生命周期表。
    pub workload_uid: Option<String>,
}

/// 身份槽位组（填充侧的中间结构；单值标识按 [`slots_from_identifier`] 还原）。
#[derive(Debug, Clone, Default)]
pub struct ContainerIdentitySlots {
    pub project_id: Option<String>,
    pub user_id: Option<String>,
    pub pod_id: Option<String>,
    pub app_id: Option<String>,
}

/// 单值标识按服务类型还原到语义槽位。
///
/// 两个"身份坍缩为单值"的来源共用：K8s 标签 `rcoder.io/identifier`（写入侧
/// 即 container_identifier 派生值）与 Docker 缓存主键（ContainerConfigBuilder
/// 的 project_id 槽存的就是派生 identifier）。computer 场景下独立容器（user_id
/// 派生）与共享 pod（pod_id 派生）在单值上不可分，归 user_id 槽——键值恒与
/// 创建时命名一致（identity_key 语义正确），槽位语义在该场景有损（注释声明）。
pub fn slots_from_identifier(
    service_type: &ServiceType,
    identifier: &str,
) -> ContainerIdentitySlots {
    let mut slots = ContainerIdentitySlots::default();
    match service_type {
        ServiceType::WebAgentRunner => slots.project_id = Some(identifier.to_string()),
        // Computer 族共享 per-user 容器：identifier 恒为 user_id 派生
        ServiceType::ComputerAgentRunner | ServiceType::ComputerNormalProject => {
            slots.user_id = Some(identifier.to_string())
        }
        ServiceType::Userapp | ServiceType::UserappBuilder => {
            slots.app_id = Some(identifier.to_string())
        }
    }
    slots
}

impl RuntimeContainerInfo {
    /// 结构化身份 → 定位键（复用 `ServiceType::container_identifier` 官方优先级：
    /// pod_id > 类型槽位）。`service_type` 或槽位缺失（Docker 重启窗口）返回
    /// None，调用方落名字反解兜底。
    pub fn identity_key(&self) -> Option<&str> {
        let service_type = self.service_type.as_ref()?;
        // app_id 槽映射到 container_identifier 的 project_id 参数位
        //（userapp 族的标识语义经该参数承载，见其文档）
        service_type
            .container_identifier(
                self.pod_id.as_deref(),
                self.user_id.as_deref(),
                self.project_id.as_deref().or(self.app_id.as_deref()),
            )
            .ok()
    }
}

/// 已被移除的容器信息（用于清理关联资源）
#[derive(Debug, Clone)]
pub struct RemovedContainerInfo {
    /// 容器名称（稳定标识符）
    pub container_name: String,
    /// 容器 IP
    pub container_ip: String,
    /// 容器标识符（project_id 或 user_id）
    pub identifier: String,
    /// 服务类型
    pub service_type: ServiceType,
}

impl From<ContainerRuntimeStatus> for String {
    fn from(status: ContainerRuntimeStatus) -> Self {
        match status {
            ContainerRuntimeStatus::Pending => "pending".to_string(),
            ContainerRuntimeStatus::Running => "running".to_string(),
            ContainerRuntimeStatus::Succeeded => "succeeded".to_string(),
            ContainerRuntimeStatus::Failed => "failed".to_string(),
            ContainerRuntimeStatus::Unknown(s) => s,
        }
    }
}

// ============================================================================
// 应用（Userapp）相关类型
// ============================================================================

/// 应用端口暴露类型（只描述协议；对外暴露机制由 [`HttpExpose`] 决定）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ExposeType {
    /// HTTP 服务
    Http,
    /// TCP 服务（初期仅集群内访问，不对外）
    Tcp,
}

/// 应用 HTTP 服务的对外暴露模式（全局配置 `http_expose`，默认 [`HttpExpose::Pingora`]）。
///
/// 决定 HTTP 端口走 RCoder 内置 Pingora 代理还是外部 Gateway HTTPRoute。
/// TCP 端口初期不对外（不论此值），只给 internal ClusterIP FQDN。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum HttpExpose {
    /// 走 RCoder 内置 Pingora 代理（`/proxy/{port}`）—— K8s/Docker 两后端统一，默认。
    #[default]
    Pingora,
    /// 走外部 Gateway HTTPRoute（`/apps/{app_id}`）—— 仅 K8s 可选；Docker 无此模式（始终 Pingora）。
    Gateway,
}

/// 应用端口规格（创建时由调用方提供）
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
pub struct AppPortSpec {
    /// 端口名称
    pub name: String,
    /// 容器端口
    pub port: u16,
    /// 暴露类型
    pub expose_type: ExposeType,
    /// HTTP 端口：是否 strip 前缀（EG URLRewrite ReplacePrefixMatch /apps/{id} → /）。
    /// None/true=strip 前缀（默认，与 Docker Pingora 一致）；false=保留完整路径。
    /// 仅对 expose_type=Http 生效；TCP 忽略。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strip_prefix: Option<bool>,
}

/// 健康检查类型
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
pub enum HealthCheckType {
    Http,
    Tcp,
    Exec,
    None,
}

/// 应用健康检查配置
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
pub struct AppHealthCheck {
    pub check_type: HealthCheckType,
    /// readiness 探针路径(Http 类型时)。
    pub path: Option<String>,
    /// liveness 探针路径(Http 类型时);None = 复用 `path`(向后兼容,两探针同路径)。
    /// 设了不同值时,K8s liveness 用本字段、readiness 用 `path`,从而可拆成两个语义不同的探针。
    #[serde(default)]
    pub liveness_path: Option<String>,
    pub port: Option<u16>,
    pub initial_delay_seconds: Option<u32>,
    pub period_seconds: Option<u32>,
}

/// 应用资源需求（字符串格式：cpu="1"/"500m"，memory="512Mi"/"1Gi"，storage="10Gi"）
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
pub struct AppResourceRequirements {
    pub cpu: Option<String>,
    pub memory: Option<String>,
    pub storage: Option<String>,
    /// 临时存储限制（overlay 可写层，K8s ephemeral-storage）
    /// 与 storage 解耦；未指定时不设置（Userapp 默认 50Gi 由 app_manager 填充）
    pub ephemeral_storage: Option<String>,
}

/// PVC 容量调整结果（`resize_app_storage` 返回；仅日志/域层决策用，不进 HTTP 响应）。
///
/// K8s PVC 只扩不能缩（API server 硬限制），缩容请求以 [`Self::ShrinkRejected`]
/// 事实形态上抛，由调用方（app_manager）转语义错误——K8s 层不做错误决策。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageResizeOutcome {
    /// 已提交扩容 patch（external-resizer 异步生效，秒~分钟级；kubelet 在线
    /// 扩展文件系统，不重建 Pod）。from/to 为 quantity 原始字符串。
    Resized { from: String, to: String },
    /// 请求值与当前值等量（quantity 归一比较，如 "100Gi" == "102400Mi"），no-op。
    AlreadyEqual,
    /// 该 runtime 无 PVC 容量语义（Docker bind 目录等），no-op。
    Noop,
    /// 请求值小于当前值——K8s PVC 不支持缩容。
    ShrinkRejected { current: String, requested: String },
}

/// 应用端口运行时状态（含实际分配的对外端口）
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AppPortStatus {
    /// 端口名
    pub name: String,
    /// 容器端口
    pub port: u16,
    /// 暴露类型（枚举：`http` HTTP 访问 / `tcp` TCP 直连）
    pub expose_type: ExposeType,
    /// K8s: NodePort；Docker: host_port；未暴露则为 None
    pub external_port: Option<u16>,
}

/// 容器失败原因（诊断分类封闭集）。来源是运行时结构化字段——K8s container status
/// 的 `waiting.reason`/`terminated.reason`；K8s API 把 reason 定义为开放字符串
/// （k8s-openapi 仅 `Option<String>`，生态无现成枚举），本枚举是边界收口：
/// [`parse`][Self::parse] 一次，下游只消费类型，不再对 message 做子串回扫。
///
/// 变体顺序 = 诊断优先序（[`Self::ALL`]）；字符串值 = K8s 原始 token。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
pub enum ContainerFailureReason {
    CrashLoopBackOff,
    ImagePullBackOff,
    ErrImagePull,
    CreateContainerConfigError,
    CreateContainerError,
    InvalidImageName,
    RunContainerError,
    StartError,
    OOMKilled,
}

impl ContainerFailureReason {
    /// 全部变体（按诊断优先序）。新增变体须同步本数组——[`Self::as_str`] 的
    /// 穷尽 match 会先强制更新字符串映射。
    pub const ALL: [Self; 9] = [
        Self::CrashLoopBackOff,
        Self::ImagePullBackOff,
        Self::ErrImagePull,
        Self::CreateContainerConfigError,
        Self::CreateContainerError,
        Self::InvalidImageName,
        Self::RunContainerError,
        Self::StartError,
        Self::OOMKilled,
    ];

    /// K8s 原始 token（穷尽 match：新增变体时编译器强制同步）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CrashLoopBackOff => "CrashLoopBackOff",
            Self::ImagePullBackOff => "ImagePullBackOff",
            Self::ErrImagePull => "ErrImagePull",
            Self::CreateContainerConfigError => "CreateContainerConfigError",
            Self::CreateContainerError => "CreateContainerError",
            Self::InvalidImageName => "InvalidImageName",
            Self::RunContainerError => "RunContainerError",
            Self::StartError => "StartError",
            Self::OOMKilled => "OOMKilled",
        }
    }

    /// 边界解析：K8s reason 字符串 → 枚举（整值等值匹配；未知 reason → None）。
    pub fn parse(reason: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == reason)
    }
}

impl std::fmt::Display for ContainerFailureReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Deployment 运行时状态（供 app_manager 实时查询，rcoder 无状态化读路径的数据载体）
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct DeploymentStatus {
    /// 应用 ID（app_id）
    pub app_id: String,
    /// Docker owner label, used when restoring in-memory routes after a
    /// controller restart. Older/unlabelled containers remain untrusted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_id: Option<String>,
    /// 期望副本数
    pub replicas: i32,
    /// 就绪副本数
    pub ready_replicas: i32,
    /// 阶段：Running/Stopped/Starting/Error 等
    pub phase: String,
    /// 阶段附加信息（如失败原因：CrashLoopBackOff / ImagePullBackOff / 容器退出码等）。
    /// phase=Error 时必填，便于调用方定位"服务为啥没起来"。
    pub message: Option<String>,
    /// 机器可读失败原因（[`ContainerFailureReason`]），来自运行时结构化字段
    /// （K8s container status 的 waiting.reason / terminated.reason）。
    /// 诊断分类优先消费本字段，[`Self::message`] 仅作兜底——不得对 message
    /// 做子串回扫当主判据。
    pub reason: Option<ContainerFailureReason>,
    /// Pod IP（K8s）/ 容器 IP（Docker）
    pub pod_ip: Option<String>,
    /// 所在节点（K8s）
    pub node: Option<String>,
    /// 重启次数
    pub restart_count: u32,
    /// 启动时间（RFC3339）
    pub started_at: Option<String>,
    /// 端口状态
    pub ports: Vec<AppPortStatus>,
    /// K8s Deployment.resourceVersion（乐观锁用，update/delete 校验 expected_resource_version）。
    /// Docker 无此概念，填 None（开发环境不校验乐观锁）。
    pub resource_version: Option<String>,
    /// 是否参与闲置自动回收（None=注解缺失/旧 app=按免费默认可回收；Some(false)=付费永不回收）。
    /// 由 `rcoder.io/recycle-enabled` 注解读回。
    pub recycle_enabled: Option<bool>,
    /// 闲置回收阈值秒数（per-app 覆盖；None=用全局配置）。由 `rcoder.io/idle-timeout-seconds` 注解读回。
    pub idle_timeout_seconds: Option<u64>,
    /// replicas=0 时是否允许 HTTP 流量自动唤醒；K8s 由 Deployment 注解持久化。
    pub wake_on_traffic: Option<bool>,
    /// Deployment 创建时间（RFC3339，来自 metadata.creationTimestamp；回收扫描器做 protection 龄期判断）。
    pub created_at: Option<String>,
    /// K8s Deployment UID（部署故障观察的身份锚点：pod owner 链归属核验）。
    /// Docker 无此概念，填 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_uid: Option<String>,
}

impl DeploymentStatus {
    /// A requested workload has not reached its desired ready replica count.
    /// An explicit runtime error remains a separate, non-wakeable phase.
    pub fn is_starting(&self) -> bool {
        self.replicas > 0 && self.ready_replicas < self.replicas && self.phase != "Error"
    }
}

#[cfg(test)]
mod deployment_status_tests {
    use super::DeploymentStatus;

    #[test]
    fn starting_requires_desired_replicas_without_runtime_error() {
        for (phase, replicas, ready, expected) in [
            ("Stopped", 0, 0, false),
            ("Starting", 1, 0, true),
            ("Starting", 2, 1, true),
            ("Running", 1, 1, false),
            ("Running", 1, 2, false),
            ("Error", 1, 0, false),
        ] {
            let status = DeploymentStatus {
                phase: phase.into(),
                replicas,
                ready_replicas: ready,
                ..Default::default()
            };
            assert_eq!(status.is_starting(), expected, "{phase}/{replicas}/{ready}");
        }
    }
}

/// 部署故障观察的目标身份（本次操作实际写入的模板归属）。
///
/// `template_token` = 写入 pod template annotations 的 `rcoder.io/deploy-template-token`
/// （rcoder 在 create/SSA patch 时写入，取值 = 本次操作的 operation_id——每次变更的
/// 写入者身份，确定性比较，不使用 generation/revision/pod-template-hash 互比）。
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AppDeployTarget {
    /// 目标 Deployment UID（与 pod owner 链解析结果比对）
    pub deployment_uid: String,
    /// 本次写入的模板令牌（operation_id）
    pub template_token: String,
}

/// 容器最近一次退出的结构化身份（区别于自由文本 message）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct ContainerExit {
    /// 退出码
    pub code: i32,
    /// K8s 终止原因（OOMKilled / Error / Completed…）
    pub reason: Option<String>,
}

/// 单个应用 Pod 的结构化故障观察（K8s 原生字段，非文本解析）。
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PodFailureObservation {
    /// 完整 owner 链解析出的 Deployment UID（pod --controller=true--> RS --controller=true--> Deployment）
    pub deployment_uid: String,
    /// owner 链 → 目标 Deployment UID ∧ pod template 携带目标令牌（身份匹配才可参与故障分类）
    pub matches_target_template: bool,
    pub pod_uid: String,
    /// Pod phase：Pending/Running/Succeeded/Failed/Unknown
    pub pod_phase: String,
    /// PodScheduled condition（None = 缺失）
    pub scheduled: Option<bool>,
    /// 调度拒绝原因（Unschedulable 等；scheduled=false 时有意义）
    pub scheduling_reason: Option<String>,
    /// app 容器 waiting reason（K8s 原生：CrashLoopBackOff/ImagePullBackOff/ContainerCreating…）
    pub container_waiting_reason: Option<String>,
    /// waiting 诊断文本（镜像永久失败分类仍需匹配：NotFound/Unauthorized/denied）
    pub container_waiting_message: Option<String>,
    /// app 容器最近一次退出（含 OOMKilled）
    pub container_last_exit: Option<ContainerExit>,
    pub restart_count: u32,
    pub ready: bool,
}

/// 应用 Pod 观察结果三态。
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub enum PodObservation {
    /// 观察到一个 Pod
    Observed(PodFailureObservation),
    /// 无 Pod（合法状态：尚未调度/已删除——与观察失败严格区分）
    NoPod,
    /// 身份不确定（owner 链不完整/多候选无法归因）——只诊断，不参与故障分类
    UncertainIdentity(String),
}

/// app 容器当前 `command`/`env` 快照（`update` 部分更新回退用）。
///
/// rcoder 无状态、不存业务元数据（name/image/command/env 由调用方持久化）。
/// `update` 请求若漏字段，从 live 容器读当前值回退——与 `ports` 从运行时状态
/// 回退一致，避免部分更新静默清空（`command` 丢 → 镜像无 ENTRYPOINT 时 CrashLoop；
/// `env` 丢 → K8s `cleanup_orphan_port_resources` 删 ConfigMap → 容器丢环境变量）。
///
/// 注：env 仅回退**字面值**（K8s ConfigMap.data / Docker Config.env）；
/// `valueFrom`（secret/configmap 引用）无字面值，读不回，需调用方 update 时重发 `secrets`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContainerSpecSnapshot {
    /// 启动命令（K8s Userapp 存于 `container.args`，Docker 存于 `Config.cmd`）
    pub command: Option<Vec<String>>,
    /// 字面值环境变量
    pub env: Option<HashMap<String, String>>,
    /// 敏感环境变量（K8s 从 `{app}-secret` 读回 base64 解码；
    /// Docker 与 env 合并存储不可分，恒 None——但 env 回退已含其值，容器行为不丢）
    pub secrets: Option<HashMap<String, String>>,
    /// 资源限制（K8s 从 pod template `resources.limits` 原样还原 Quantity 字符串；
    /// Docker 从 inspect HostConfig 换算；storage 是 per-app PVC 配额不在容器层，恒 None）
    pub resources: Option<AppResourceRequirements>,
    /// 健康检查（K8s 从 liveness/readiness probe 反推 `build_probe` 的逆映射；
    /// Docker 无探针概念，恒 None）
    pub health_check: Option<AppHealthCheck>,
    /// 端口配置（K8s 从 pod template container.ports + `rcoder.io/port-expose` 注解还原
    /// name/port/expose_type——strip_prefix 未持久化，读回 None（显式 false 的用户部分
    /// 更新后 HTTPRoute 回默认剥前缀行为）；Docker 从 Config.ExposedPorts 还原端口列表
    /// （name 空串、expose_type 恒 Http、strip_prefix None——单机模式尽力回退，
    /// 保住端口号不丢是主要目标）。
    pub ports: Option<Vec<AppPortSpec>>,
}

/// 应用资源用量（运行时层；K8s 来自 metrics.k8s.io PodMetrics，Docker 可来自 bollard stats）。
/// 仅含运行时可观测的用量 + 限额；百分比由 app_manager 层算（usage/limit）。
/// network（rx/tx）metrics.k8s.io 不提供，故不在此（app_manager 层留 0）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResourceUsage {
    /// CPU 已用核数（各容器求和）
    pub cpu_usage_cores: f64,
    /// 内存已用字节（各容器求和）
    pub mem_usage_bytes: u64,
    /// CPU 限额核数（pod resources.limits.cpu 求和；无 limit 则 0 → 百分比为 0）
    pub cpu_limit_cores: f64,
    /// 内存限额字节（pod resources.limits.memory 求和；无 limit 则 0）
    pub mem_limit_bytes: u64,
}

/// 容器日志条目（运行时层；app_manager 层另映射为带 ToSchema 的 LogEntry 暴露给 API）
#[derive(Debug, Clone)]
pub struct ContainerLogEntry {
    /// 时间戳（RFC3339；关闭 timestamps 时为 None）
    pub timestamp: Option<String>,
    /// 流：stdout / stderr
    pub stream: String,
    /// 日志内容（不含末尾换行）
    pub message: String,
}

/// K8s Event 信息（来自 events API，供 app 诊断）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, utoipa::ToSchema)]
pub struct AppEventInfo {
    /// 事件类型：Normal / Warning
    #[serde(rename = "type")]
    pub event_type: String,
    /// 原因简码：Pulled / Created / Started / Failed / BackOff / FailedScheduling ...
    pub reason: String,
    /// 人读描述
    pub message: String,
    /// 最近发生时间（RFC3339）
    pub timestamp: String,
    /// 关联对象名（如 pod 名）
    pub object: String,
    /// 发生次数
    pub count: i32,
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    /// 单值标识按类型还原槽位：语义单一不兼任——web→project_id、
    /// computer→user_id、userapp 两族→app_id；pod_id 不由单值产生。
    #[test]
    fn slots_from_identifier_routes_by_service_type() {
        let s = slots_from_identifier(&ServiceType::WebAgentRunner, "proj-1");
        assert_eq!(s.project_id.as_deref(), Some("proj-1"));
        assert!(s.user_id.is_none() && s.app_id.is_none() && s.pod_id.is_none());

        let s = slots_from_identifier(&ServiceType::ComputerAgentRunner, "user-6");
        assert_eq!(s.user_id.as_deref(), Some("user-6"));
        assert!(s.project_id.is_none() && s.app_id.is_none());

        for st in [ServiceType::Userapp, ServiceType::UserappBuilder] {
            let s = slots_from_identifier(&st, "39");
            assert_eq!(s.app_id.as_deref(), Some("39"), "{st}");
            assert!(s.project_id.is_none() && s.user_id.is_none(), "{st}");
        }
    }

    /// identity_key 复用 container_identifier 官方优先级：pod_id 最高，
    /// userapp 族经 app_id 槽（映射 project_id 参数位）。
    #[test]
    fn identity_key_uses_official_priority() {
        let mut info = RuntimeContainerInfo {
            container_id: "c".into(),
            container_name: "n".into(),
            container_ip: "127.0.0.1".into(),
            status: ContainerRuntimeStatus::Running,
            created_at: DateTime::<Utc>::UNIX_EPOCH,
            env_vars: None,
            service_type: Some(ServiceType::UserappBuilder),
            project_id: None,
            user_id: None,
            pod_id: None,
            workload_uid: None,
            app_id: Some("app-23".into()),
        };
        assert_eq!(info.identity_key(), Some("app-23"));

        // pod_id 槽优先于类型槽位
        info.pod_id = Some("pod-9".into());
        info.user_id = Some("user-6".into());
        assert_eq!(info.identity_key(), Some("pod-9"));

        // service_type 缺失（Docker 重启窗口）→ None（消费方落反解兜底）
        info.service_type = None;
        assert_eq!(info.identity_key(), None);
    }
}
