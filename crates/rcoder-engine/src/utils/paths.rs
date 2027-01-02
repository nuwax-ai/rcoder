//! Computer Use 模式的路径常量和辅助函数
//!
//! 统一管理容器内的项目工作空间路径，避免硬编码分散在各处。
//! 所有标识符（user_id, project_id, tenant_id, space_id）在使用前必须通过验证，
//! 防止路径穿越和注入攻击。

use std::path::PathBuf;

use container_runtime_api::{ContainerRuntime, ContainerRuntimeError};
use shared_types::{ServiceType, WorkspaceMigrationState};

// 路径常量已下沉到 shared_types::paths (单一事实源, 所有 crate 共用)。
// 这里 re-export 保持本模块 API (paths::WORKSPACE_ROOT / paths::COMPUTER_WORKSPACE_ROOT) 不破坏。
// 文档与目录结构见 crates/shared_types/src/paths.rs。
pub use shared_types::paths::{COMPUTER_WORKSPACE_ROOT, WORKSPACE_ROOT};

/// workspace 根出口：deploy-host 下经 host_map 同步映射到宿主机真实路径
/// （`~/.rcoder/workspace/...`），容器/K8s 形态返回容器常量。所有 build_* 路径
/// 构造必须经此 helper——直拼常量会在宿主机撞只读根（os error 30 实测）。
pub fn workspace_root_path(container_root: &str) -> PathBuf {
    #[cfg(feature = "deploy-host")]
    if shared_types::is_deploy_host()
        && let Ok(map) = docker_manager::path::host_map::resolve_map()
        && let Some(host) = docker_manager::path::host_map::resolve_host_path(
            &map,
            std::path::Path::new(container_root),
        )
    {
        return host;
    }
    PathBuf::from(container_root)
}

/// 是否处于 per-agent 卷模式：K8s 形态（编译期 feature 与运行时 `CONTAINER_RUNTIME`
/// 双判定，与 `computer_forward::intercept` 同口径）+ per-agent PVC/RBD 开关任一开启。
///
/// 该模式下 computer 族的 agent 容器挂独占卷（挂载点 `/home/user`），主容器侧的
/// 共享卷路径 `{COMPUTER_WORKSPACE_ROOT}/{user_id}` 不是该用户的数据面。
/// 开关未设/未知值解析为 false（fail-open：保持共享卷旧行为）。
pub fn is_per_agent_volume_mode() -> bool {
    is_per_agent_volume_mode_for(
        is_kubernetes_deployment(),
        shared_types::per_agent_pvc_enabled(),
        shared_types::per_agent_rbd_enabled(),
    )
}

/// [`is_per_agent_volume_mode`] 的前半判据：K8s 部署形态（编译期 feature + 运行时
/// `CONTAINER_RUNTIME` 都认 K8s；进程内只判定一次，避免每次调用重复读 env + 打日志）。
pub fn is_kubernetes_deployment() -> bool {
    crate::service::workspace_disk::deployment_form()
        == crate::service::workspace_disk::DeploymentForm::Kubernetes
}

/// [`is_per_agent_volume_mode`] 的纯判定（K8s 形态与开关由调用方传入，便于单测）。
pub fn is_per_agent_volume_mode_for(
    kubernetes_deployment: bool,
    per_agent_pvc: bool,
    per_agent_rbd: bool,
) -> bool {
    kubernetes_deployment && (per_agent_pvc || per_agent_rbd)
}

/// 主容器侧共享卷 computer 用户路径（`{COMPUTER_WORKSPACE_ROOT}/{user_id}`）是否
/// 仍是该用户 agent 的实际数据面（per-agent 卷模式收口判据，单一事实源）。
///
/// 返回 `false` 仅当同时满足：per-agent 卷模式 + Computer 族 `service_type` +
/// 非 pod_id 共享容器（pod_id 容器恒挂共享卷）。此时 agent 容器挂独占卷，主容器
/// 不得在共享卷用户路径下预创建、写入或读取（只会留孤儿目录、写进旧副本或读到
/// 旧数据）：应跳过、转给 agent 容器（gRPC/转发层）或由容器内自理。
/// `true` 时沿用共享卷旧行为。
pub fn shared_computer_workspace_is_live(
    per_agent_volume_mode: bool,
    service_type: &ServiceType,
    pod_id_scoped: bool,
) -> bool {
    !(per_agent_volume_mode
        && !pod_id_scoped
        && matches!(
            service_type,
            ServiceType::ComputerAgentRunner | ServiceType::ComputerNormalProject
        ))
}

/// 请求对应用户的 Computer 工作区**实际卷归属**（不是全局开关的别名）。
///
/// 全局开关只决定“这种运行时可能用哪种卷”，具体用户是共享卷还是独占卷要看
/// 运行时迁移状态与 pod_id：RBD 未迁移/预同步/回滚用户仍挂共享卷，已迁移用户
/// 与 PVC-only 用户挂独占卷。无法确认时必须是 [`Self::Unknown`]，调用方不得
/// 按共享卷授权写入（fail-closed，返回可重试错误）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComputerVolumeOwnership {
    /// 主容器 `{COMPUTER_WORKSPACE_ROOT}/{user_id}` 仍是该用户的数据面（与 agent
    /// `/home/user` 同源）。
    Shared,
    /// 独占卷（per-agent PVC 或已迁移 RBD）：只有该用户的 agent 容器挂载。
    PerAgent,
    /// 无法确认（缺迁移状态、运行时查询失败或输入不足以定位用户）。
    Unknown,
}

impl ComputerVolumeOwnership {
    pub const fn is_shared(self) -> bool {
        matches!(self, Self::Shared)
    }

    pub const fn is_per_agent(self) -> bool {
        matches!(self, Self::PerAgent)
    }

    pub const fn is_unknown(self) -> bool {
        matches!(self, Self::Unknown)
    }
}

/// 判定卷归属所需的全局形态/开关输入（运行期读取或测试注入）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeModeInputs {
    /// K8s 部署形态（编译期 feature 与运行时 `CONTAINER_RUNTIME` 双判定）。
    pub kubernetes_deployment: bool,
    /// per-agent PVC (subvolume) 开关。
    pub per_agent_pvc: bool,
    /// per-agent RBD 开关。
    pub per_agent_rbd: bool,
}

impl VolumeModeInputs {
    /// 当前进程生效的全局形态/开关。
    pub fn current() -> Self {
        Self {
            kubernetes_deployment: is_kubernetes_deployment(),
            per_agent_pvc: shared_types::per_agent_pvc_enabled(),
            per_agent_rbd: shared_types::per_agent_rbd_enabled(),
        }
    }
}

fn is_computer_agent_family(service_type: &ServiceType) -> bool {
    match service_type {
        ServiceType::ComputerAgentRunner | ServiceType::ComputerNormalProject => true,
        ServiceType::WebAgentRunner | ServiceType::Userapp | ServiceType::UserappBuilder => false,
    }
}

/// 该判定是否需要查询用户迁移状态（K8s + RBD 开关 + Computer 族 + 非 pod_id 共享容器
/// + 非 PVC-only）。不需要时 `migration_state` 传 None 也足够得出明确归属。
pub fn computer_volume_ownership_needs_migration_state(
    inputs: VolumeModeInputs,
    service_type: &ServiceType,
    pod_id_scoped: bool,
) -> bool {
    inputs.kubernetes_deployment
        && inputs.per_agent_rbd
        && !inputs.per_agent_pvc
        && !pod_id_scoped
        && is_computer_agent_family(service_type)
}

/// 纯判定：全局形态/开关 + 用户实际迁移状态 → 实际卷归属。
///
/// - Web 域、pod_id 共享容器、非 K8s：保持共享卷旧分派（`Shared`）。
/// - PVC-only（K8s + `per_agent_pvc`）：按该模式的实际选卷规则为 `PerAgent`。
/// - RBD：`Migrated` → `PerAgent`；`NotMigrated`（未迁移/预同步中/已回滚）→
///   `Shared`；状态缺失 → `Unknown`（不得默认共享）。
/// - 两个开关都关：按当前运行时创建规则仍挂共享卷 → `Shared`。
///
/// 已缓存布局 hint 只供观察分类，不在本判定的输入里，不能单独授权共享卷写入。
pub fn computer_volume_ownership_for(
    inputs: VolumeModeInputs,
    service_type: &ServiceType,
    pod_id_scoped: bool,
    migration_state: Option<WorkspaceMigrationState>,
) -> ComputerVolumeOwnership {
    if !is_computer_agent_family(service_type) {
        return ComputerVolumeOwnership::Shared;
    }
    if pod_id_scoped || !inputs.kubernetes_deployment {
        return ComputerVolumeOwnership::Shared;
    }
    if inputs.per_agent_pvc {
        return ComputerVolumeOwnership::PerAgent;
    }
    if inputs.per_agent_rbd {
        return match migration_state {
            Some(WorkspaceMigrationState::Migrated) => ComputerVolumeOwnership::PerAgent,
            Some(WorkspaceMigrationState::NotMigrated) => ComputerVolumeOwnership::Shared,
            None => ComputerVolumeOwnership::Unknown,
        };
    }
    ComputerVolumeOwnership::Shared
}

/// 共享卷归属的用户是否需要主容器侧预创建用户目录。
///
/// 存量共享卷用户（目录已存在，`create_dir_all` 幂等）与 pod_id 共享容器沿用旧行为。
/// RBD 模式下"归属为共享但目录尚不存在"只可能是还没做首次启动决策的全新用户——
/// 运行时会直接把它初始化到独占卷，此时在共享卷上建目录只会留下孤儿空目录，跳过
/// （空目录本就不改变 fresh-init 判定，不建更干净）。非 RBD 形态保持原有的预创建。
pub fn should_precreate_shared_user_dir(
    ownership: ComputerVolumeOwnership,
    per_agent_rbd_enabled: bool,
    pod_id_scoped: bool,
    user_dir_exists: bool,
) -> bool {
    match ownership {
        ComputerVolumeOwnership::Shared => {
            user_dir_exists || pod_id_scoped || !per_agent_rbd_enabled
        }
        ComputerVolumeOwnership::PerAgent | ComputerVolumeOwnership::Unknown => false,
    }
}

/// 读取实际卷归属：需要时向运行时查询该用户的迁移状态（真实运行时对象，不读
/// 只供观察的布局 hint）。运行时读失败原样返回错误，调用方映射为有上下文的可重试
/// 错误；缺 user_id 而仍需要迁移状态时返回 `Unknown`。
pub async fn resolve_computer_volume_ownership(
    runtime: &dyn ContainerRuntime,
    user_id: Option<&str>,
    service_type: &ServiceType,
    pod_id_scoped: bool,
) -> Result<ComputerVolumeOwnership, ContainerRuntimeError> {
    let inputs = VolumeModeInputs::current();
    let migration_state =
        if computer_volume_ownership_needs_migration_state(inputs, service_type, pod_id_scoped) {
            let Some(user_id) = user_id.map(str::trim).filter(|value| !value.is_empty()) else {
                return Ok(ComputerVolumeOwnership::Unknown);
            };
            Some(
                runtime
                    .workspace_migration_state(user_id, service_type)
                    .await?,
            )
        } else {
            None
        };
    Ok(computer_volume_ownership_for(
        inputs,
        service_type,
        pod_id_scoped,
        migration_state,
    ))
}

/// 路径标识符验证错误
#[derive(Debug, thiserror::Error)]
pub enum PathValidationError {
    #[error("{field} 不能为空")]
    Empty { field: String },
    #[error("{field} 包含非法字符: '{value}'，仅允许字母、数字、下划线和连字符，长度 1-64")]
    Invalid { field: String, value: String },
}

/// 判断标识符是否"已知"（非空且非 "unknown" 哨兵）。
///
/// 容器查询/销毁路径用 "unknown" 作为"标识未知"的哨兵；用此 helper 统一判断，避免散落的
/// 字面量。合法标识符不会是 "unknown"（validate_identifier 不允许也不生成该值），故对真实
/// project_id / container_name 安全。
pub fn is_known_identifier(s: &str) -> bool {
    !s.is_empty() && s != "unknown"
}

/// 验证路径标识符（user_id, project_id, tenant_id, space_id 等）
///
/// # 规则
/// - 仅允许 `[a-zA-Z0-9_-]`
/// - 长度 1-64 字符
/// - 不允许 `.`（防止路径穿越）
/// - 不允许 `/`（防止路径注入）
/// - 不允许空字符串
///
/// # 错误
/// 返回 `PathValidationError` 包含中文错误描述
pub fn validate_identifier(value: &str, field_name: &str) -> Result<(), PathValidationError> {
    if value.is_empty() {
        return Err(PathValidationError::Empty {
            field: field_name.to_string(),
        });
    }
    if value.len() > 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(PathValidationError::Invalid {
            field: field_name.to_string(),
            value: value.to_string(),
        });
    }
    Ok(())
}

/// 构建用户目录路径（Computer Use 模式）
///
/// # 示例
/// ```ignore
/// let path = user_dir("user123").unwrap();
/// assert_eq!(path, "/app/computer-project-workspace/user123");
/// ```
///
/// # 错误
/// 当 `user_id` 包含非法字符时返回 `PathValidationError`
pub fn user_dir(user_id: &str) -> Result<String, PathValidationError> {
    validate_identifier(user_id, "user_id")?;
    Ok(workspace_root_path(COMPUTER_WORKSPACE_ROOT)
        .join(user_id)
        .to_string_lossy()
        .into_owned())
}

/// computer 用户请求的数据面归属（转发层 `computer_rbd_intercept` 的决策结果）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DataPlane {
    /// 请求应转发到用户 agent 容器（它挂着 per-agent 卷）。
    /// `fresh_init_pending == true`：真新用户，或首建中断（卷已建、迁移标记未落）
    /// 的用户——转发前的唤醒 ensure 会完成/续接 fresh-init（直接初始化到 RBD），
    /// 请求内容随转发写进 per-agent 卷，共享目录不会被创建。
    PerAgent { fresh_init_pending: bool },
    /// 存量共享卷用户（迁移前）：放行主实例本地 file-server（共享卷是其数据面）。
    LegacyShared,
    /// 任一输入不可得且结论随之不同：fail-closed（503），不放行本地写——猜测会把
    /// RBD 用户的写落到旧共享卷。
    Unknown,
}

// 共享卷用户目录探测的唯一实现（ensure 的 fresh-init 判定读同一实现）。
pub(crate) use shared_types::legacy_workspace::{
    LegacyWorkspaceClass, SharedUserDirProbe, WorkspaceVolumeOrigin, classify_legacy_workspace,
    probe_shared_user_dir,
};

/// computer 用户请求的数据面归属决策（纯函数，供单测）。
///
/// 判据表只有一张：`shared_types::legacy_workspace::classify_legacy_workspace`（ensure
/// 的 fresh-init 判定读同一张表，两处不得各自展开）。开关开启时，"已迁移"的用户
/// 数据面在 per-agent 卷；未迁移用户按该表归类——真新用户/首建中断 → 转发给 agent，
/// 共享存量 → 放行本地。开关关闭恒共享。
///
/// 输入不可得（`None`：卷存在性或卷来历读失败）时，对它的所有取值分别归类，
/// **结论一致才采纳**，否则 [`DataPlane::Unknown`]（调用方 503）：共享目录非空时
/// 无论卷是否可读都是存量共享（PVC 读失败不该把存量用户的请求变成 503）；而
/// "有卷、目录不存在"时来历读失败无法区分首建中断与应留共享的卷 → 503。
pub(crate) fn decide_data_plane(
    per_agent_rbd_enabled: bool,
    migration_state: Option<WorkspaceMigrationState>,
    pvc_exists: Option<bool>,
    volume_origin: Option<WorkspaceVolumeOrigin>,
    shared_dir: SharedUserDirProbe,
) -> DataPlane {
    if !per_agent_rbd_enabled {
        return DataPlane::LegacyShared;
    }
    match migration_state {
        Some(WorkspaceMigrationState::Migrated) => DataPlane::PerAgent {
            fresh_init_pending: false,
        },
        Some(WorkspaceMigrationState::NotMigrated) => {
            match classify_unanimously(pvc_exists, volume_origin, shared_dir) {
                Some(
                    LegacyWorkspaceClass::NewUser | LegacyWorkspaceClass::InterruptedFreshInit,
                ) => DataPlane::PerAgent {
                    fresh_init_pending: true,
                },
                Some(LegacyWorkspaceClass::SharedVolume) => DataPlane::LegacyShared,
                Some(LegacyWorkspaceClass::ProbeUntrusted) | None => DataPlane::Unknown,
            }
        }
        None => DataPlane::Unknown,
    }
}

/// 对"不可得输入"的所有取值分别套用判据表，结论一致才返回该结论（`None` = 有
/// 分歧，调用方 fail-closed）。重复值不影响一致性判断。
fn classify_unanimously(
    pvc_exists: Option<bool>,
    volume_origin: Option<WorkspaceVolumeOrigin>,
    shared_dir: SharedUserDirProbe,
) -> Option<LegacyWorkspaceClass> {
    let pvc_values = match pvc_exists {
        Some(value) => [value, value],
        None => [true, false],
    };
    let origin_values = match volume_origin {
        Some(origin) => [origin; 4],
        None => WorkspaceVolumeOrigin::ALL,
    };
    let mut classes = pvc_values.iter().flat_map(|pvc| {
        origin_values
            .iter()
            .map(move |origin| classify_legacy_workspace(*pvc, *origin, shared_dir))
    });
    let first = classes.next()?;
    classes.all(|class| class == first).then_some(first)
}

/// 构建项目目录路径（Computer Use 模式，project 隔离）
///
/// # 示例
/// ```ignore
/// let path = project_dir("user123", "project456").unwrap();
/// assert_eq!(path, "/app/computer-project-workspace/user123/project456");
/// ```
///
/// # 错误
/// 当 `user_id` 或 `project_id` 包含非法字符时返回 `PathValidationError`
pub fn project_dir(user_id: &str, project_id: &str) -> Result<String, PathValidationError> {
    validate_identifier(user_id, "user_id")?;
    validate_identifier(project_id, "project_id")?;
    Ok(workspace_root_path(COMPUTER_WORKSPACE_ROOT)
        .join(user_id)
        .join(project_id)
        .to_string_lossy()
        .into_owned())
}

/// 根据隔离类型构建 RCoder 工作空间路径
///
/// # 参数
/// - `isolation_type`: 隔离类型，可选值为 "tenant"、"space"、"project"
/// - `tenant_id`: 租户 ID（当 isolation_type 为 tenant 或 space 时必需）
/// - `space_id`: 空间 ID（当 isolation_type 为 tenant 或 space 时必需）
/// - `project_id`: 项目 ID（必需）
///
/// # 返回
/// 拼接后的容器内路径
///
/// # 示例
/// ```ignore
/// // project 隔离（默认）
/// build_workspace_path(Some("project"), None, None, "proj_123").unwrap()
/// // 返回: format!("{}/proj_123", expect_root(WORKSPACE_ROOT))
///
/// // tenant 隔离
/// build_workspace_path(Some("tenant"), Some("t1"), Some("s1"), "proj_123").unwrap()
/// // 返回: format!("{}/t1/s1/proj_123", expect_root(WORKSPACE_ROOT))
/// ```
///
/// # 错误
/// 当任何标识符包含非法字符时返回 `PathValidationError`
pub fn build_workspace_path(
    isolation_type: Option<&str>,
    tenant_id: Option<&str>,
    space_id: Option<&str>,
    project_id: &str,
) -> Result<String, PathValidationError> {
    validate_identifier(project_id, "project_id")?;

    // 大小写不敏感：统一转小写后匹配
    let normalized = isolation_type.map(|s| s.to_lowercase());
    match normalized.as_deref() {
        Some("tenant") | Some("space") => {
            // tenant/space: /app/project_workspace/{tenant_id}/{space_id}/{project_id}
            let tid = tenant_id.unwrap_or("default");
            let sid = space_id.unwrap_or("default");
            validate_identifier(tid, "tenant_id")?;
            validate_identifier(sid, "space_id")?;
            Ok(workspace_root_path(WORKSPACE_ROOT)
                .join(tid)
                .join(sid)
                .join(project_id)
                .to_string_lossy()
                .into_owned())
        }
        _ => {
            // project (默认): /app/project_workspace/{project_id}
            Ok(workspace_root_path(WORKSPACE_ROOT)
                .join(project_id)
                .to_string_lossy()
                .into_owned())
        }
    }
}

/// 根据隔离类型构建 Computer 工作空间路径
///
/// # 参数
/// - `isolation_type`: 隔离类型，可选值为 "tenant"、"space"、"project"
/// - `tenant_id`: 租户 ID（当 isolation_type 为 tenant 或 space 时必需）
/// - `space_id`: 空间 ID（当 isolation_type 为 tenant 或 space 时必需）
/// - `user_id`: 用户 ID（当 isolation_type 为 project 时使用）
/// - `project_id`: 项目 ID（必需）
///
/// # 返回
/// 拼接后的容器内路径
///
/// # 示例
/// ```ignore
/// // project 隔离（默认）
/// build_computer_workspace_path(Some("project"), None, None, "user_123", "proj_456").unwrap()
/// // 返回: format!("{}/user_123/proj_456", expect_root(COMPUTER_WORKSPACE_ROOT))
///
/// // tenant 隔离
/// build_computer_workspace_path(Some("tenant"), Some("t1"), Some("s1"), "user_123", "proj_456").unwrap()
/// // 返回: format!("{}/t1/s1/proj_456", expect_root(COMPUTER_WORKSPACE_ROOT))
/// ```
///
/// # 错误
/// 当任何标识符包含非法字符时返回 `PathValidationError`
pub fn build_computer_workspace_path(
    isolation_type: Option<&str>,
    tenant_id: Option<&str>,
    space_id: Option<&str>,
    user_id: &str,
    project_id: &str,
) -> Result<String, PathValidationError> {
    validate_identifier(project_id, "project_id")?;

    // 大小写不敏感：统一转小写后匹配
    let normalized = isolation_type.map(|s| s.to_lowercase());
    match normalized.as_deref() {
        Some("tenant") | Some("space") => {
            // tenant/space: /app/computer-project-workspace/{tenant_id}/{space_id}/{project_id}
            let tid = tenant_id.unwrap_or("default");
            let sid = space_id.unwrap_or("default");
            validate_identifier(tid, "tenant_id")?;
            validate_identifier(sid, "space_id")?;
            Ok(workspace_root_path(COMPUTER_WORKSPACE_ROOT)
                .join(tid)
                .join(sid)
                .join(project_id)
                .to_string_lossy()
                .into_owned())
        }
        _ => {
            // project (默认): /app/computer-project-workspace/{user_id}/{project_id}
            validate_identifier(user_id, "user_id")?;
            Ok(workspace_root_path(COMPUTER_WORKSPACE_ROOT)
                .join(user_id)
                .join(project_id)
                .to_string_lossy()
                .into_owned())
        }
    }
}

/// 子容器工作目录 → 主容器挂载卷路径的视角映射（`/computer/chat` 绝对路径
/// `agent_work_dir` 场景，常规项目 `/home/user/{projectType}/{projectId}`）。
///
/// 挂载关系（Docker 默认模式与 K8s 共享 PVC subPath=user_id 拓扑一致）：
/// 主容器 `{COMPUTER_WORKSPACE_ROOT}/{user_id}` ⇔ 子容器 `/home/user`
/// （见 shared_types::paths 文档与 docker_manager 挂载构造）。
///
/// - `Ok(Some(path))`：`/home/user` 前缀（含裸 `/home/user`=用户根）→ 映射出
///   主容器侧路径，调用方 `create_dir_all` 预创建（chat 发起时目录即存在）
/// - `Ok(None)`：非 `/home/user` 前缀（容器本地路径 / Windows 盘符形态）——
///   主容器无从映射，跳过预创建，由 agent_runner 容器内 create_dir_all 兜底
/// - `Err`：user_id 非法
///
/// work_dir_id 须已通过 `validate_agent_work_dir`（无 `.`/`..` 段），此处不
/// 重复校验路径段；per-agent PVC 模式下主容器不挂 agent PVC，由调用方先行
/// 短路（本函数不感知部署拓扑）。
pub fn map_container_work_dir_to_host(
    work_dir_id: &str,
    user_id: &str,
) -> Result<Option<PathBuf>, PathValidationError> {
    let suffix = if work_dir_id == shared_types::paths::COMPUTER_AGENT_MOUNT_ROOT {
        ""
    } else {
        // 精确到 `/` 边界：`/home/userX` 不视为用户根内路径（容器内是另一目录）
        let Some(rest) = work_dir_id.strip_prefix("/home/user/") else {
            return Ok(None);
        };
        rest
    };
    let user_root = PathBuf::from(user_dir(user_id)?);
    if suffix.is_empty() {
        return Ok(Some(user_root));
    }
    Ok(Some(user_root.join(suffix)))
}

#[cfg(test)]
mod tests {
    use super::*;

    use SharedUserDirProbe::{Absent, NonEmpty, ProbeFailed};
    use WorkspaceVolumeOrigin as Origin;

    const MIGRATED: Option<WorkspaceMigrationState> = Some(WorkspaceMigrationState::Migrated);
    const NOT_MIGRATED: Option<WorkspaceMigrationState> =
        Some(WorkspaceMigrationState::NotMigrated);
    const FRESH: DataPlane = DataPlane::PerAgent {
        fresh_init_pending: true,
    };
    const PER_AGENT: DataPlane = DataPlane::PerAgent {
        fresh_init_pending: false,
    };

    #[test]
    fn migrated_user_is_per_agent_regardless_of_other_inputs() {
        for probe in [Absent, NonEmpty, ProbeFailed] {
            for pvc in [None, Some(true), Some(false)] {
                for origin in [None, Some(Origin::FreshInit), Some(Origin::Unlabeled)] {
                    assert_eq!(
                        decide_data_plane(true, MIGRATED, pvc, origin, probe),
                        PER_AGENT,
                        "probe={probe:?} pvc={pvc:?} origin={origin:?}"
                    );
                }
            }
        }
    }

    /// 开关打开时新用户跟随开关：无卷且共享目录不存在/为空 → 数据面在 per-agent 卷，
    /// 由转发前的唤醒 ensure 完成 fresh-init（2026-01-01 批量开户落共享卷的反例）。
    #[test]
    fn brand_new_user_follows_the_per_agent_switch() {
        for origin in Origin::ALL {
            assert_eq!(
                decide_data_plane(true, NOT_MIGRATED, Some(false), Some(origin), Absent),
                FRESH,
                "{origin:?}"
            );
        }
    }

    /// 首建中断（卷已建、标记未落，例如首次唤醒被客户端超时取消）：重试的请求仍
    /// 转发给 agent，由唤醒 ensure 重放标记完成初始化。若判成共享卷，重试会被放行
    /// 到本地、再被 file-server 的纵深防御拒绝，用户卡在"无 agent、无目录"。
    #[test]
    fn an_interrupted_first_init_is_still_forwarded_for_resume() {
        assert_eq!(
            decide_data_plane(
                true,
                NOT_MIGRATED,
                Some(true),
                Some(Origin::FreshInit),
                Absent
            ),
            FRESH
        );
    }

    /// 共享目录已有内容（存量用户，或 ensure 之前被别的写入者建过目录）：维持共享，
    /// 不得当成新用户——那会让存量数据"消失"。卷是否可读、来历如何都不改变结论。
    #[test]
    fn user_with_shared_data_stays_on_shared_volume() {
        for pvc in [None, Some(false), Some(true)] {
            for origin in [None, Some(Origin::FreshInit), Some(Origin::Unlabeled)] {
                assert_eq!(
                    decide_data_plane(true, NOT_MIGRATED, pvc, origin, NonEmpty),
                    DataPlane::LegacyShared,
                    "pvc={pvc:?} origin={origin:?}"
                );
            }
        }
    }

    /// 有卷但未迁移（phase-a 预同步中/回滚后）：共享卷仍是数据面；只有带 fresh-init
    /// 来源标的卷才会被续接（与 ensure 的判据表一致）。
    #[test]
    fn pvc_without_migration_marker_stays_on_shared_volume() {
        for origin in [Origin::RolledBack, Origin::Unlabeled, Origin::Other] {
            assert_eq!(
                decide_data_plane(true, NOT_MIGRATED, Some(true), Some(origin), Absent),
                DataPlane::LegacyShared,
                "{origin:?}"
            );
        }
        // 有卷 + 探测失败：phase-a / 存量 / 回滚卷保守共享；fresh-init 卷去向只能是 RBD，
        // 探测不可信时不得猜共享 → Unknown（调用方 503，等重试）。
        for origin in [Origin::RolledBack, Origin::Unlabeled, Origin::Other] {
            assert_eq!(
                decide_data_plane(true, NOT_MIGRATED, Some(true), Some(origin), ProbeFailed),
                DataPlane::LegacyShared,
                "{origin:?}"
            );
        }
        assert_eq!(
            decide_data_plane(
                true,
                NOT_MIGRATED,
                Some(true),
                Some(Origin::FreshInit),
                ProbeFailed
            ),
            DataPlane::Unknown,
            "首建中断 + 探测超时：不得放行共享卷"
        );
        // 来历未知时结论随来历而异 → 运行时形态必须先读新鲜来历；纯函数按未知处理。
        assert_eq!(
            decide_data_plane(true, NOT_MIGRATED, Some(true), None, ProbeFailed),
            DataPlane::Unknown
        );
    }

    #[test]
    fn switch_off_keeps_shared_volume_for_everyone() {
        for state in [MIGRATED, NOT_MIGRATED, None] {
            for pvc in [None, Some(true), Some(false)] {
                for origin in [None, Some(Origin::FreshInit)] {
                    for probe in [Absent, NonEmpty, ProbeFailed] {
                        assert_eq!(
                            decide_data_plane(false, state, pvc, origin, probe),
                            DataPlane::LegacyShared
                        );
                    }
                }
            }
        }
    }

    /// 输入不可得且结论随取值变化 → Unknown（调用方 fail-closed 503）：迁移状态读
    /// 失败、无卷用户的目录探测失败、卷读不到、来历读不到的分歧行。
    #[test]
    fn unknown_inputs_are_fail_closed() {
        assert_eq!(
            decide_data_plane(true, None, Some(false), None, Absent),
            DataPlane::Unknown
        );
        assert_eq!(
            decide_data_plane(true, NOT_MIGRATED, None, None, Absent),
            DataPlane::Unknown,
            "卷读不到：可能是新用户也可能是应留共享的卷"
        );
        assert_eq!(
            decide_data_plane(true, NOT_MIGRATED, Some(false), None, ProbeFailed),
            DataPlane::Unknown,
            "无卷 + 探测不可信：拒绝"
        );
        assert_eq!(
            decide_data_plane(true, NOT_MIGRATED, Some(true), None, Absent),
            DataPlane::Unknown,
            "有卷 + 目录不存在 + 来历读不到：无法区分首建中断与应留共享"
        );
        assert_eq!(
            decide_data_plane(true, NOT_MIGRATED, None, None, ProbeFailed),
            DataPlane::Unknown
        );
    }

    /// 输入不可得但结论不随取值变化 → 照常决策：共享目录非空时卷读不到也是存量
    /// 共享，不能把存量用户的请求变成 503。
    #[test]
    fn unanimous_conclusion_survives_an_unreadable_input() {
        assert_eq!(
            decide_data_plane(true, NOT_MIGRATED, None, None, NonEmpty),
            DataPlane::LegacyShared
        );
        assert_eq!(
            decide_data_plane(true, NOT_MIGRATED, Some(false), None, Absent),
            FRESH,
            "无卷时判据表不读来历"
        );
    }

    /// 测试期望的 workspace 根：deploy-host 编译下 build_* 经映射产生
    /// ~/.rcoder 路径（HOME 存在时），否则容器常量——与生产出口同一分叉。
    fn expect_root(container_root: &str) -> String {
        workspace_root_path(container_root)
            .to_string_lossy()
            .into_owned()
    }

    // === validate_identifier 测试 ===

    #[test]
    fn test_validate_identifier_accepts_valid() {
        assert!(validate_identifier("user123", "user_id").is_ok());
        assert!(validate_identifier("my-project_01", "project_id").is_ok());
        assert!(validate_identifier("a", "id").is_ok());
        assert!(validate_identifier("A-B_C", "id").is_ok());
        assert!(validate_identifier("12345", "id").is_ok());
    }

    #[test]
    fn test_validate_identifier_rejects_traversal() {
        assert!(validate_identifier("../etc", "user_id").is_err());
        assert!(validate_identifier("..\\etc", "user_id").is_err());
        assert!(validate_identifier("foo/bar", "user_id").is_err());
        assert!(validate_identifier("..", "user_id").is_err());
        assert!(validate_identifier(".", "user_id").is_err());
    }

    #[test]
    fn test_validate_identifier_rejects_special_chars() {
        assert!(validate_identifier("user id", "user_id").is_err());
        assert!(validate_identifier("user;rm", "user_id").is_err());
        assert!(validate_identifier("user$id", "user_id").is_err());
        assert!(validate_identifier("user@id", "user_id").is_err());
        assert!(validate_identifier("user\nid", "user_id").is_err());
    }

    #[test]
    fn test_validate_identifier_rejects_empty() {
        assert!(validate_identifier("", "user_id").is_err());
    }

    #[test]
    fn test_validate_identifier_rejects_too_long() {
        let long_id = "a".repeat(65);
        assert!(validate_identifier(&long_id, "user_id").is_err());
        // 64 chars should be ok
        let ok_id = "a".repeat(64);
        assert!(validate_identifier(&ok_id, "user_id").is_ok());
    }

    // === 路径构建函数测试 ===

    #[test]
    fn test_user_dir() {
        assert_eq!(
            user_dir("user123").unwrap(),
            format!("{}/user123", expect_root(COMPUTER_WORKSPACE_ROOT))
        );
    }

    #[test]
    fn test_user_dir_rejects_traversal() {
        assert!(user_dir("../../etc").is_err());
    }

    #[test]
    fn test_project_dir() {
        assert_eq!(
            project_dir("user123", "project456").unwrap(),
            format!(
                "{}/user123/project456",
                expect_root(COMPUTER_WORKSPACE_ROOT)
            )
        );
    }

    #[test]
    fn test_project_dir_rejects_traversal() {
        assert!(project_dir("user123", "../../etc").is_err());
        assert!(project_dir("../../etc", "project456").is_err());
    }

    #[test]
    fn test_build_workspace_path_project() {
        // project 隔离（默认）
        assert_eq!(
            build_workspace_path(None, None, None, "proj_123").unwrap(),
            format!("{}/proj_123", expect_root(WORKSPACE_ROOT))
        );
        assert_eq!(
            build_workspace_path(Some("project"), None, None, "proj_123").unwrap(),
            format!("{}/proj_123", expect_root(WORKSPACE_ROOT))
        );
    }

    #[test]
    fn test_build_workspace_path_tenant() {
        // tenant 隔离
        assert_eq!(
            build_workspace_path(Some("tenant"), Some("t1"), Some("s1"), "proj_123").unwrap(),
            format!("{}/t1/s1/proj_123", expect_root(WORKSPACE_ROOT))
        );
    }

    #[test]
    fn test_build_workspace_path_space() {
        // space 隔离
        assert_eq!(
            build_workspace_path(Some("space"), Some("t1"), Some("s1"), "proj_123").unwrap(),
            format!("{}/t1/s1/proj_123", expect_root(WORKSPACE_ROOT))
        );
    }

    #[test]
    fn test_build_workspace_path_defaults() {
        // tenant/space 模式下使用默认值
        assert_eq!(
            build_workspace_path(Some("tenant"), None, None, "proj_123").unwrap(),
            format!("{}/default/default/proj_123", expect_root(WORKSPACE_ROOT))
        );
    }

    #[test]
    fn test_build_workspace_path_rejects_traversal() {
        assert!(build_workspace_path(None, None, None, "../../etc").is_err());
        assert!(build_workspace_path(Some("tenant"), Some("../bad"), Some("s1"), "proj").is_err());
    }

    #[test]
    fn test_build_computer_workspace_path_project() {
        // project 隔离（默认）
        assert_eq!(
            build_computer_workspace_path(None, None, None, "user_123", "proj_456").unwrap(),
            format!("{}/user_123/proj_456", expect_root(COMPUTER_WORKSPACE_ROOT))
        );
        assert_eq!(
            build_computer_workspace_path(Some("project"), None, None, "user_123", "proj_456")
                .unwrap(),
            format!("{}/user_123/proj_456", expect_root(COMPUTER_WORKSPACE_ROOT))
        );
    }

    #[test]
    fn test_build_computer_workspace_path_tenant() {
        // tenant 隔离
        assert_eq!(
            build_computer_workspace_path(
                Some("tenant"),
                Some("t1"),
                Some("s1"),
                "user_123",
                "proj_456"
            )
            .unwrap(),
            format!("{}/t1/s1/proj_456", expect_root(COMPUTER_WORKSPACE_ROOT))
        );
    }

    #[test]
    fn test_build_computer_workspace_path_space() {
        // space 隔离
        assert_eq!(
            build_computer_workspace_path(
                Some("space"),
                Some("t1"),
                Some("s1"),
                "user_123",
                "proj_456"
            )
            .unwrap(),
            format!("{}/t1/s1/proj_456", expect_root(COMPUTER_WORKSPACE_ROOT))
        );
    }

    #[test]
    fn test_build_computer_workspace_path_rejects_traversal() {
        assert!(build_computer_workspace_path(None, None, None, "../../etc", "proj").is_err());
        assert!(build_computer_workspace_path(None, None, None, "user", "../../etc").is_err());
    }

    // ── map_container_work_dir_to_host（绝对路径 agent_work_dir 视角映射）──

    #[test]
    fn test_map_container_work_dir_maps_home_user_prefix() {
        // 常规项目主场景：/home/user/{projectType}/{projectId}
        assert_eq!(
            map_container_work_dir_to_host("/home/user/web/proj_1", "user_123").unwrap(),
            Some(PathBuf::from(format!(
                "{}/user_123/web/proj_1",
                expect_root(COMPUTER_WORKSPACE_ROOT)
            )))
        );
        // 裸 /home/user = 用户根
        assert_eq!(
            map_container_work_dir_to_host("/home/user", "user_123").unwrap(),
            Some(PathBuf::from(format!(
                "{}/user_123",
                expect_root(COMPUTER_WORKSPACE_ROOT)
            )))
        );
        assert!(map_container_work_dir_to_host("/home/user/web/p1", "../../etc").is_err());
    }

    #[test]
    fn test_map_container_work_dir_returns_none_for_other_prefixes() {
        // 非 /home/user 前缀（容器本地 / Windows 盘符 / UNC）→ 主容器不预创建
        assert_eq!(
            map_container_work_dir_to_host("/srv/data/p1", "user_123").unwrap(),
            None
        );
        assert_eq!(
            map_container_work_dir_to_host("C:/Users/dev/proj", "user_123").unwrap(),
            None
        );
        assert_eq!(
            map_container_work_dir_to_host("//srv/share/p1", "user_123").unwrap(),
            None
        );
        // 前缀边界：/home/userX 不是用户根内路径
        assert_eq!(
            map_container_work_dir_to_host("/home/userX", "user_123").unwrap(),
            None
        );
        assert_eq!(
            map_container_work_dir_to_host("/home/userspace/p1", "user_123").unwrap(),
            None
        );
    }

    // ── per-agent 卷模式收口判据 ──

    #[test]
    fn per_agent_volume_mode_requires_kubernetes_and_a_flag() {
        assert!(is_per_agent_volume_mode_for(true, true, false));
        assert!(is_per_agent_volume_mode_for(true, false, true));
        // 开关未设/未知（false）或非 K8s 形态（Compose/Docker runtime）→ 关闭（fail-open）
        for (kubernetes, pvc, rbd) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
            (false, true, true),
        ] {
            assert!(
                !is_per_agent_volume_mode_for(kubernetes, pvc, rbd),
                "kubernetes={kubernetes} pvc={pvc} rbd={rbd} must not be per-agent volume mode"
            );
        }
    }

    #[test]
    fn shared_computer_workspace_is_not_live_in_per_agent_volume_mode() {
        // 反例（修复前）：per-agent 卷模式下主容器仍读写共享卷用户路径
        for service_type in [
            ServiceType::ComputerAgentRunner,
            ServiceType::ComputerNormalProject,
        ] {
            assert!(
                !shared_computer_workspace_is_live(true, &service_type, false),
                "{service_type:?}: per-agent volume container must not use the shared user path"
            );
        }
    }

    #[test]
    fn shared_computer_workspace_stays_live_outside_per_agent_volume_mode() {
        // 共享卷模式（开关关/非 K8s）→ 旧行为
        assert!(shared_computer_workspace_is_live(
            false,
            &ServiceType::ComputerAgentRunner,
            false
        ));
        // pod_id 共享容器恒挂共享卷
        assert!(shared_computer_workspace_is_live(
            true,
            &ServiceType::ComputerAgentRunner,
            true
        ));
        // Web 域不走 per-agent 卷
        assert!(shared_computer_workspace_is_live(
            true,
            &ServiceType::WebAgentRunner,
            false
        ));
    }

    // ── 实际卷归属判定（Shared / PerAgent / Unknown） ──

    fn mode(kubernetes: bool, pvc: bool, rbd: bool) -> VolumeModeInputs {
        VolumeModeInputs {
            kubernetes_deployment: kubernetes,
            per_agent_pvc: pvc,
            per_agent_rbd: rbd,
        }
    }

    #[test]
    fn ownership_follows_actual_migration_state_not_the_global_switch() {
        // RBD 开关开启但用户未迁移/预同步/已回滚：实际仍挂共享卷 →
        // 反例（修复前）：全局开关把未迁移用户当独占卷，主容器离线能力退化
        assert_eq!(
            computer_volume_ownership_for(
                mode(true, false, true),
                &ServiceType::ComputerAgentRunner,
                false,
                Some(WorkspaceMigrationState::NotMigrated),
            ),
            ComputerVolumeOwnership::Shared
        );
        assert_eq!(
            computer_volume_ownership_for(
                mode(true, false, true),
                &ServiceType::ComputerNormalProject,
                false,
                Some(WorkspaceMigrationState::NotMigrated),
            ),
            ComputerVolumeOwnership::Shared
        );
        // 已迁移用户：独占卷
        assert_eq!(
            computer_volume_ownership_for(
                mode(true, false, true),
                &ServiceType::ComputerAgentRunner,
                false,
                Some(WorkspaceMigrationState::Migrated),
            ),
            ComputerVolumeOwnership::PerAgent
        );
    }

    #[test]
    fn ownership_handles_pod_id_pvc_only_non_k8s_and_web() {
        // pod_id 共享容器恒共享（即使开关+RBD 状态为 Migrated）
        assert_eq!(
            computer_volume_ownership_for(
                mode(true, false, true),
                &ServiceType::ComputerAgentRunner,
                true,
                Some(WorkspaceMigrationState::Migrated),
            ),
            ComputerVolumeOwnership::Shared
        );
        // PVC-only 按该模式实际选卷规则：K8s + per_agent_pvc → 独占；非 K8s → 共享
        assert_eq!(
            computer_volume_ownership_for(
                mode(true, true, false),
                &ServiceType::ComputerAgentRunner,
                false,
                None,
            ),
            ComputerVolumeOwnership::PerAgent
        );
        assert_eq!(
            computer_volume_ownership_for(
                mode(false, true, true),
                &ServiceType::ComputerAgentRunner,
                false,
                Some(WorkspaceMigrationState::Migrated),
            ),
            ComputerVolumeOwnership::Shared
        );
        // 两个开关都关 → 共享（即使旧 PVC 注解仍是 migrated，创建规则挂共享）
        assert_eq!(
            computer_volume_ownership_for(
                mode(true, false, false),
                &ServiceType::ComputerAgentRunner,
                false,
                Some(WorkspaceMigrationState::Migrated),
            ),
            ComputerVolumeOwnership::Shared
        );
        // Web 域沿原有共享分派
        assert_eq!(
            computer_volume_ownership_for(
                mode(true, false, true),
                &ServiceType::WebAgentRunner,
                false,
                Some(WorkspaceMigrationState::Migrated),
            ),
            ComputerVolumeOwnership::Shared
        );
    }

    /// K8s fresh-init 实测：RBD 开启后全新用户会被直接初始化到独占卷，此前主容器仍按
    /// "NotMigrated=共享"为其在共享卷上预创建了一个空的孤儿目录。目录尚不存在的用户
    /// 不再预创建；存量共享用户与 pod_id 共享容器不受影响。
    #[test]
    fn shared_dir_precreate_skips_brand_new_users_under_rbd() {
        use ComputerVolumeOwnership::{PerAgent, Shared, Unknown};
        // RBD 关闭：沿用旧的预创建（目录是否存在都幂等）
        assert!(should_precreate_shared_user_dir(
            Shared, false, false, false
        ));
        assert!(should_precreate_shared_user_dir(Shared, false, false, true));
        // RBD 开启：目录尚不存在的用户即将 fresh-init 到独占卷，不在共享卷留孤儿目录
        assert!(!should_precreate_shared_user_dir(
            Shared, true, false, false
        ));
        // RBD 开启：存量共享用户（目录已存在）与 pod_id 共享容器照旧
        assert!(should_precreate_shared_user_dir(Shared, true, false, true));
        assert!(should_precreate_shared_user_dir(Shared, true, true, false));
        // 独占/未知归属从不预创建
        assert!(!should_precreate_shared_user_dir(
            PerAgent, true, false, true
        ));
        assert!(!should_precreate_shared_user_dir(
            Unknown, true, false, true
        ));
    }

    #[test]
    fn ownership_is_unknown_without_a_migration_state_when_rbd_needs_one() {
        // 无法确认归属时不得默认共享（fail-closed）
        assert_eq!(
            computer_volume_ownership_for(
                mode(true, false, true),
                &ServiceType::ComputerAgentRunner,
                false,
                None,
            ),
            ComputerVolumeOwnership::Unknown
        );
        assert!(computer_volume_ownership_needs_migration_state(
            mode(true, false, true),
            &ServiceType::ComputerAgentRunner,
            false
        ));
        // 不需要查询迁移状态的形态（共享/独占已确定）不视为 Unknown
        assert!(!computer_volume_ownership_needs_migration_state(
            mode(true, true, false),
            &ServiceType::ComputerAgentRunner,
            false
        ));
        assert!(!computer_volume_ownership_needs_migration_state(
            mode(true, false, true),
            &ServiceType::ComputerAgentRunner,
            true
        ));
        assert!(
            !computer_volume_ownership_for(
                mode(true, false, true),
                &ServiceType::ComputerAgentRunner,
                false,
                None,
            )
            .is_shared()
        );
    }
}
