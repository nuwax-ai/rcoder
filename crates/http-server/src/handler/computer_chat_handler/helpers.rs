use super::*;
use rcoder_engine::utils::PathValidationError;

/// 主容器侧预创建决策
#[derive(Debug, PartialEq, Eq)]
enum HostPrecreatePlan {
    /// 在主容器侧 `create_dir_all` 该路径
    Create(std::path::PathBuf),
    /// per-agent 卷模式：跳过主容器侧预创建（agent_runner 容器内创建）
    SkipPerAgentVolume,
    /// 卷归属无法确认：保持写端保护，不预创建
    SkipUnknownOwnership,
    /// 非 `/home/user` 前缀的绝对路径：主容器无对应挂载点，跳过预创建
    SkipUnmappedAbsolute,
}

/// 解析主容器侧应预创建的工作目录（纯函数）。
///
/// - 绝对路径 work_dir_id（常规项目场景，子容器视角 `/home/user/{projectType}/{projectId}`）：
///   仅确定的共享卷用户映射回主容器挂载卷创建；per-agent 卷模式跳过；归属无法确认
///   也跳过；其余前缀跳过（agent_runner 容器内 create_dir_all 兜底）。
/// - 单段 work_dir_id（普通 chat，缺省 = project_id）：仅确定的共享卷用户在主容器侧
///   预创建（`/app/computer-project-workspace/{user_id}/{work_dir_id}`，tenant/space
///   隔离时为 `{tenant}/{space}/{work_dir_id}`）；per-agent 与无法确认的归属跳过。
///   跳过前仍完成标识符校验，非法输入照旧报错。
fn resolve_host_precreate_plan(
    ownership: rcoder_engine::utils::ComputerVolumeOwnership,
    isolation_type: Option<&str>,
    tenant_id: Option<&str>,
    space_id: Option<&str>,
    user_id: &str,
    work_dir_id: &str,
) -> Result<HostPrecreatePlan, PathValidationError> {
    if shared_types::is_absolute_path_like(work_dir_id) {
        if ownership.is_per_agent() {
            return Ok(HostPrecreatePlan::SkipPerAgentVolume);
        }
        if ownership.is_unknown() {
            return Ok(HostPrecreatePlan::SkipUnknownOwnership);
        }
        return Ok(
            match map_container_work_dir_to_host(work_dir_id, user_id)? {
                Some(path) => HostPrecreatePlan::Create(path),
                None => HostPrecreatePlan::SkipUnmappedAbsolute,
            },
        );
    }
    // 单段 id：先校验并构造共享卷路径（非共享归属也校验，非法输入不因跳过而放行）
    let path =
        build_computer_workspace_path(isolation_type, tenant_id, space_id, user_id, work_dir_id)?;
    if ownership.is_per_agent() {
        return Ok(HostPrecreatePlan::SkipPerAgentVolume);
    }
    if ownership.is_unknown() {
        return Ok(HostPrecreatePlan::SkipUnknownOwnership);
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
/// 容器内 create_dir_all 兜底）；独占卷/无法确认归属同样跳过。
///
/// 卷归属按该用户的实际运行时迁移状态判定（见
/// `rcoder_engine::utils::resolve_computer_volume_ownership`），不再用全局开关代替。
/// 本函数在容器 ensure 完成后调用，首次启动（fresh-init）的卷归属已由运行时决定并
/// 反映到迁移状态，目录准备不会改变该判定。仅确定的共享卷用户在主容器侧创建；写前
/// 取得写准入并复核归属仍为共享（与切卷/回滚排空边界对齐）。归属无法确认时返回
/// 带上下文的可重试错误。
///
/// 注意：这个目录已经在 docker-compose.yml 中挂载，可以直接在 rcoder 容器内创建
///
/// # 参数
/// - `state`: 应用状态（取运行时）
/// - `service_type`: Computer 族服务类型
/// - `pod_id`: 共享容器标识（pod_id 容器恒共享卷）
/// - `isolation_type`: 隔离类型（可选；绝对路径形态仅默认用户维度，入口已校验）
/// - `tenant_id`: 租户 ID（可选）
/// - `space_id`: 空间 ID（可选）
/// - `user_id`: 用户 ID
/// - `work_dir_id`: 工作目录标识符（单段目录名，或绝对路径形态）
#[allow(clippy::too_many_arguments)]
#[instrument(skip_all, fields(user_id = %user_id, work_dir_id = %work_dir_id))]
pub(super) async fn ensure_project_workspace_exists(
    state: &Arc<AppState>,
    service_type: &shared_types::ServiceType,
    pod_id: Option<&str>,
    isolation_type: Option<&str>,
    tenant_id: Option<&str>,
    space_id: Option<&str>,
    user_id: &str,
    work_dir_id: &str,
) -> Result<(), AppError> {
    let ownership = crate::handler::utils::resolve_request_volume_ownership(
        state,
        Some(user_id),
        service_type,
        pod_id.is_some(),
        &format!("computer chat workspace precreate user_id={user_id}"),
    )
    .await?;
    // 解析主容器侧应创建的路径（Skip = 跳过预创建）
    let project_workspace_path = match resolve_host_precreate_plan(
        ownership,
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
                "📁 [COMPUTER_CHAT] per-agent volume ownership, skip host-side pre-create (agent_runner will create): work_dir_id={work_dir_id}"
            );
            return Ok(());
        }
        HostPrecreatePlan::SkipUnknownOwnership => {
            debug!(
                "📁 [COMPUTER_CHAT] unknown volume ownership, skip host-side pre-create: work_dir_id={work_dir_id}"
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

    // 共享卷写入：取写准入后复核归属仍为共享（防止与切卷/回滚交错）。Web / pod_id
    // 共享容器保持原有分派；Computer 非 pod_id 共享用户走同一门禁。
    let _shared_write_guard = if matches!(
        service_type,
        shared_types::ServiceType::ComputerAgentRunner
            | shared_types::ServiceType::ComputerNormalProject
    ) && pod_id.is_none()
    {
        let guard = crate::handler::utils::admit_shared_workspace_write(
            user_id,
            "computer chat workspace precreate",
        )?;
        crate::handler::utils::confirm_shared_ownership_after_admission(
            state,
            user_id,
            service_type,
            false,
            "computer chat workspace precreate",
        )
        .await?;
        Some(guard)
    } else {
        None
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
