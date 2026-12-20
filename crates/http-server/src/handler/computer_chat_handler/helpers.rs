use super::*;
use rcoder_engine::utils::PathValidationError;

/// 主容器侧预创建工作目录的模式判据。
///
/// 运行期判据（K8s 部署形态 / per-agent 开关）由调用方传入，纯数据便于单测覆盖
/// 各模式组合（全局 `FeatureFlags` 为 `OnceLock` 单例，测试内无法安全改 env）。
#[derive(Debug, Clone, Copy)]
struct HostPrecreateMode {
    /// K8s 部署形态（编译期 feature 与运行时 `CONTAINER_RUNTIME` 双判定，见
    /// `rcoder_engine::utils::is_kubernetes_deployment`）
    kubernetes_deployment: bool,
    /// per-agent PVC (subvolume) 开关
    per_agent_pvc: bool,
    /// per-agent RBD 开关
    per_agent_rbd: bool,
}

impl HostPrecreateMode {
    /// 当前进程生效的模式
    fn current() -> Self {
        Self {
            kubernetes_deployment: rcoder_engine::utils::is_kubernetes_deployment(),
            per_agent_pvc: shared_types::per_agent_pvc_enabled(),
            per_agent_rbd: shared_types::per_agent_rbd_enabled(),
        }
    }

    /// per-agent 卷模式（subvolume/RBD 同）：主容器不挂 agent 卷，预创建只会产生
    /// 主视角孤儿目录，目录应由 agent_runner 在容器内创建。
    /// 开关未设/未知值解析为 false（fail-open：保持旧行为，照常预创建）。
    fn is_per_agent_volume(self) -> bool {
        rcoder_engine::utils::is_per_agent_volume_mode_for(
            self.kubernetes_deployment,
            self.per_agent_pvc,
            self.per_agent_rbd,
        )
    }
}

/// 主容器侧预创建决策
#[derive(Debug, PartialEq, Eq)]
enum HostPrecreatePlan {
    /// 在主容器侧 `create_dir_all` 该路径
    Create(std::path::PathBuf),
    /// per-agent 卷模式：跳过主容器侧预创建（agent_runner 容器内创建）
    SkipPerAgentVolume,
    /// 非 `/home/user` 前缀的绝对路径：主容器无对应挂载点，跳过预创建
    SkipUnmappedAbsolute,
}

/// 解析主容器侧应预创建的工作目录（纯函数）。
///
/// - 绝对路径 work_dir_id（常规项目场景，子容器视角 `/home/user/{projectType}/{projectId}`）：
///   per-agent 卷模式跳过；`/home/user` 前缀映射回主容器挂载卷创建；其余前缀跳过
///   （agent_runner 容器内 create_dir_all 兜底）。
/// - 单段 work_dir_id（普通 chat，缺省 = project_id）：per-agent 卷模式跳过（主容器
///   不挂 agent 卷，预创建只会留下共享卷上的空孤儿目录）；共享卷模式保持
///   `/app/computer-project-workspace/{user_id}/{work_dir_id}`（tenant/space 隔离时为
///   `{tenant}/{space}/{work_dir_id}`）。跳过前仍完成标识符校验，非法输入照旧报错。
fn resolve_host_precreate_plan(
    mode: HostPrecreateMode,
    isolation_type: Option<&str>,
    tenant_id: Option<&str>,
    space_id: Option<&str>,
    user_id: &str,
    work_dir_id: &str,
) -> Result<HostPrecreatePlan, PathValidationError> {
    if shared_types::is_absolute_path_like(work_dir_id) {
        if mode.is_per_agent_volume() {
            return Ok(HostPrecreatePlan::SkipPerAgentVolume);
        }
        return Ok(
            match map_container_work_dir_to_host(work_dir_id, user_id)? {
                Some(path) => HostPrecreatePlan::Create(path),
                None => HostPrecreatePlan::SkipUnmappedAbsolute,
            },
        );
    }
    // 单段 id：先校验并构造共享卷路径（per-agent 模式也校验，非法输入不因跳过而放行）
    let path =
        build_computer_workspace_path(isolation_type, tenant_id, space_id, user_id, work_dir_id)?;
    if mode.is_per_agent_volume() {
        return Ok(HostPrecreatePlan::SkipPerAgentVolume);
    }
    Ok(HostPrecreatePlan::Create(std::path::PathBuf::from(path)))
}

/// 确保 work_dir_id 对应的工作目录存在
///
/// Computer Agent Runner 的目录结构（单段 work_dir_id）：
/// /app/computer-project-workspace/{user_id}/{work_dir_id}/
///
/// 绝对路径 work_dir_id（常规项目场景，子容器视角 /home/user/{projectType}/{projectId}）：
/// /home/user 前缀映射回主容器挂载卷路径创建；其余前缀跳过预创建（agent_runner
/// 容器内 create_dir_all 兜底）；per-agent PVC/RBD 模式主容器不挂 agent PVC，同样跳过。
///
/// 单段 work_dir_id 在 per-agent PVC/RBD 模式（K8s）下同样跳过主容器预创建——主容器
/// 不挂 agent 卷，预创建只会留下共享卷上的空孤儿目录；agent_runner 容器内 dispatch
/// 有 create_dir_all 兜底，卷由容器挂载决定。共享卷模式保持原行为。
///
/// 注意：这个目录已经在 docker-compose.yml 中挂载，可以直接在 rcoder 容器内创建
///
/// # 参数
/// - `isolation_type`: 隔离类型（可选；绝对路径形态仅默认用户维度，入口已校验）
/// - `tenant_id`: 租户 ID（可选）
/// - `space_id`: 空间 ID（可选）
/// - `user_id`: 用户 ID（当 isolation_type 为 project 时使用）
/// - `work_dir_id`: 工作目录标识符（单段目录名，或绝对路径形态）
#[instrument(skip_all, fields(user_id = %user_id, work_dir_id = %work_dir_id))]
pub(super) async fn ensure_project_workspace_exists(
    isolation_type: Option<&str>,
    tenant_id: Option<&str>,
    space_id: Option<&str>,
    user_id: &str,
    work_dir_id: &str,
) -> Result<(), AppError> {
    // 解析主容器侧应创建的路径（Skip = 跳过预创建）
    let project_workspace_path = match resolve_host_precreate_plan(
        HostPrecreateMode::current(),
        isolation_type,
        tenant_id,
        space_id,
        user_id,
        work_dir_id,
    )
    .map_err(|e| AppError::validation_error(&e.to_string()))?
    {
        HostPrecreatePlan::Create(path) => path,
        HostPrecreatePlan::SkipPerAgentVolume => {
            debug!(
                "📁 [COMPUTER_CHAT] per-agent volume mode, skip host-side pre-create (agent_runner will create): work_dir_id={work_dir_id}"
            );
            return Ok(());
        }
        HostPrecreatePlan::SkipUnmappedAbsolute => {
            debug!(
                "📁 [COMPUTER_CHAT] non-/home/user absolute work_dir, skip host-side pre-create (agent_runner will create): work_dir_id={work_dir_id}"
            );
            return Ok(());
        }
    };

    debug!(
        "📁 [COMPUTER_CHAT] Ensuring project workspace directory exists: {:?}",
        project_workspace_path
    );

    // 直接在 rcoder 容器内创建目录
    tokio::fs::create_dir_all(&project_workspace_path)
        .await
        .map_err(|e| {
            error!(
                "❌ [COMPUTER_CHAT] Failed to create project workspace: path={:?}, error={}",
                project_workspace_path, e
            );
            AppError::internal_server_error(&format!("Failed to create project workspace: {}", e))
        })?;

    debug!(
        "✅ [COMPUTER_CHAT] Project workspace directory created: user_id={}, work_dir_id={}, isolation_type={:?}, path={:?}",
        user_id, work_dir_id, isolation_type, project_workspace_path
    );

    Ok(())
}

/// 确保 存储 中存在 project_id 到容器的映射
///
/// 🛡️ 关键修复：容器创建成功后立即插入 存储 记录
///
/// 这样可以防止孤立容器清理器误判并清理刚创建的容器，因为：
/// 1. 孤立容器清理器会检查 存储 中是否存在该 user_id 关联的记录
/// 2. 如果记录不存在，容器会被判定为孤立并清理
/// 3. gRPC 请求是异步的，可能需要较长时间才能返回
///
/// # Arguments
/// * `state` - 应用状态
/// * `user_id` - 用户 ID
/// * `project_id` - 项目 ID
/// * `container_info` - 容器信息
/// * `request` - 聊天请求
pub(super) async fn ensure_project_mapping_in_state(
    state: &Arc<AppState>,
    user_id: &str,
    project_id: &str,
    container_info: &ContainerBasicInfo,
    request: &ComputerChatRequest,
    options: &crate::service::computer_container_manager::ContainerCreateOptions,
) -> Result<Arc<shared_types::ProjectAndContainerInfo>, AppError> {
    let mut incoming = shared_types::ProjectAndContainerInfo::new(project_id.to_owned());
    incoming.set_user_id(Some(user_id.to_owned()));
    incoming.set_pod_id(request.pod_id.clone());
    incoming.update_extended_from_request(
        Some(container_info.clone()),
        request.model_provider.clone(),
        request.request_id.clone(),
        Some(options.service_type),
    );
    incoming.set_scope(
        request.tenant_id.clone(),
        request.space_id.clone(),
        request.isolation_type.clone(),
    );
    let params = crate::service::ComputerContainerManager::creation_params(options)?;
    state
        .ensure_computer_project_mapping(
            &params,
            Arc::new(incoming),
            crate::app_state::RegistrationMetadata::UpdateChatMetadata,
        )
        .await
        .map_err(|error| {
            error!(
                project_id,
                "[STORAGE] Computer registration failed before dispatch: {error:#}"
            );
            shared_types::computer_registration_app_error(error)
        })
}

#[cfg(test)]
mod tests;
