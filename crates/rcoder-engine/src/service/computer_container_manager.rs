//! Computer Agent Runner 容器管理服务
//!
//! 提供用户级容器的创建和管理逻辑。
//! 与 RCoder 的 project_id 容器模式不同，ComputerAgentRunner 使用 user_id 作为容器标识。
//!
//! ## 与 RCoder ContainerManager 的区别
//!
//! | 维度 | RCoder | ComputerAgentRunner |
//! |------|--------|---------------------|
//! | 容器标识 | `project_id` | `user_id` |
//! | 容器命名 | `rcoder-agent-{project_id}` | `computer-agent-runner-{user_id}` |
//! | 工作目录 | `/app/project_workspace/{project_id}` | `/home/user` (通过 mounts 配置挂载) |
//! | 挂载配置 | 硬编码 | config.yml mounts (配置化) |
//! | Agent 实例 | 1 个 | 多个（按 project_id 区分） |

use crate::AppError;
use crate::utils::{
    COMPUTER_WORKSPACE_ROOT, resolve_computer_volume_ownership, should_precreate_shared_user_dir,
    user_dir,
};
use container_runtime_api::{
    ContainerCreateParams, ContainerRuntime, ContainerRuntimeStatus, RuntimeErrorContext,
    runtime_app_error,
};
use docker_manager::ContainerBasicInfo;
use shared_types::error_codes::ERR_WORKSPACE_ERROR;
use shared_types::{ServiceResourceLimits, ServiceType};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tracing::{debug, error, info};

mod creation;

/// Shared wait budget for creation and cross-replica workload admission.
pub const WORKLOAD_ADMISSION_WAIT: std::time::Duration = creation::WAITER_BUDGET;
#[cfg(test)]
mod tests;

/// 容器创建参数
///
/// 封装容器创建所需的所有参数，避免函数参数过多
#[derive(Debug, Clone)]
pub struct ContainerCreateOptions {
    /// 用户唯一标识符
    pub user_id: String,
    /// 项目唯一标识符（WebAgentRunner 使用 project_id 作为容器标识）
    pub project_id: String,
    /// 可选的资源限额配置
    pub resource_limits: Option<ServiceResourceLimits>,
    /// 可选的容器唯一标识，若提供则使用此 ID 作为容器标识（实现容器复用）
    pub pod_id: Option<String>,
    /// 隔离类型
    pub isolation_type: Option<String>,
    /// 租户 ID
    pub tenant_id: Option<String>,
    /// 空间 ID
    pub space_id: Option<String>,
    /// 服务类型，决定创建哪种类型的容器
    pub service_type: ServiceType,
}

/// Computer Agent Runner 容器管理服务
///
/// 负责根据 `user_id` 获取或创建容器。
/// 一个用户对应一个容器，容器内可以运行多个 project_id 的 Agent 实例。
///
/// 支持两种 ServiceType：
/// - `ComputerAgentRunner`: 使用 user_id 作为容器标识
/// - `WebAgentRunner`: 使用 project_id 作为容器标识
pub struct ComputerContainerManager;

impl ComputerContainerManager {
    /// 迁移编排互斥锁（与 ensure/chat 共用同一 per-workload 锁）。
    ///
    /// cutover/phase_a 全程持锁封死并发编排的竞态（并发终审 B/D）:
    /// 双 cutover 的 Job 同名互删 + 同节点双挂 mirror 删数据 + 编排期间
    /// chat/ensure 穿透重建共享形态 agent。第二个编排请求在 WAITER_BUDGET
    /// 内排队, 拿到锁后由入口校验（持锁后重读）拒绝。
    /// ⚠️ 编排内调 ensure 前必须 drop 返回的 guard——ensure 内部 acquire
    /// 同一 key, tokio Mutex 不可重入, 持锁调用死锁。
    pub async fn acquire_migration_lock(
        user_id: &str,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, AppError> {
        let deadline = tokio::time::Instant::now() + creation::WAITER_BUDGET;
        creation::acquire(&ServiceType::ComputerAgentRunner, user_id, deadline).await
    }

    /// Read-side hint for resource queries: a local ensure/chat creation flight
    /// is live. It never authorizes creation, dispatch or replacement.
    pub async fn is_creation_active(service_type: &ServiceType, identifier: &str) -> bool {
        creation::is_active(service_type, identifier).await
    }
}

impl ComputerContainerManager {
    /// 根据 user_id 或 pod_id 获取或创建容器（支持指定 ServiceType）
    ///
    /// 容器命名规则:
    /// - ComputerAgentRunner: `computer-agent-runner-{pod_id}` 或 `computer-agent-runner-{user_id}`
    /// - WebAgentRunner: `web-agent-runner-{project_id}`
    ///
    /// # 参数
    /// - `options`: 容器创建选项
    /// - `runtime`: 容器运行时
    ///
    /// # 返回
    /// 容器基本信息，包含容器 ID、IP 地址等
    pub async fn get_or_create_container_for_user_with_type(
        options: &ContainerCreateOptions,
        runtime: &Arc<dyn ContainerRuntime>,
    ) -> Result<ContainerBasicInfo, AppError> {
        Self::ensure_container_for_user_with_type(options, runtime)
            .await
            .map(|(info, _created)| info)
    }

    /// The same workload admission covers ensure and chat. `created` means
    /// this request created/replaced compute, not that a Pending waiter did.
    pub async fn ensure_container_for_user_with_type(
        options: &ContainerCreateOptions,
        runtime: &Arc<dyn ContainerRuntime>,
    ) -> Result<(ContainerBasicInfo, bool), AppError> {
        let identifier = options
            .service_type
            .container_identifier(
                options.pod_id.as_deref(),
                Some(&options.user_id),
                Some(&options.project_id),
            )
            .map_err(|error| AppError::validation_error(&error.to_string()))?;
        let deadline = tokio::time::Instant::now() + creation::WAITER_BUDGET;
        let _creation = creation::acquire(&options.service_type, identifier, deadline).await?;
        let mut waiting_existing = false;
        loop {
            let observed = tokio::time::timeout_at(
                deadline,
                runtime.find_container_for_ensure(identifier, &options.service_type),
            )
            .await
            .map_err(|_| creation::not_ready("Container startup observation timed out"))?
            .map_err(|error| {
                runtime_app_error(&error, "container.query", RuntimeErrorContext::ReadOnly)
            })?;
            match observed {
                Some(observed) if observed.status == ContainerRuntimeStatus::Running => {
                    let info = tokio::time::timeout_at(
                        deadline,
                        Self::running_info(
                            runtime,
                            identifier,
                            options.service_type,
                            &observed.container_id,
                        ),
                    )
                    .await
                    .map_err(|_| {
                        creation::not_ready("Container address observation timed out")
                    })??;
                    if let Some(info) = info {
                        return Ok((info, false));
                    }
                }
                Some(observed) if observed.status == ContainerRuntimeStatus::Pending => {}
                Some(observed)
                    if matches!(
                        observed.status,
                        ContainerRuntimeStatus::Succeeded | ContainerRuntimeStatus::Failed
                    ) =>
                {
                    if waiting_existing {
                        return Err(creation::not_ready(
                            "Container startup changed before readiness; retry to observe its current state",
                        ));
                    }
                    runtime
                        .stop_agent_container_if_matches(
                            identifier,
                            &options.service_type,
                            &observed.container_id,
                        )
                        .await
                        .map_err(|error| {
                            runtime_app_error(
                                &error,
                                "container.stop",
                                RuntimeErrorContext::Mutation,
                            )
                        })?;
                    return Self::create_container_for_user(options, runtime)
                        .await
                        .map(|info| (info, true));
                }
                Some(_) => {
                    return Err(creation::not_ready(
                        "Container state is unknown; retained until its execution state can be observed",
                    ));
                }
                None if !waiting_existing => {
                    return Self::create_container_for_user(options, runtime)
                        .await
                        .map(|info| (info, true));
                }
                None => {}
            }
            // A fresh discovery can race the following address projection. Stay
            // in this admitted request and its original budget, never dispatch
            // the stale UID or require a new chat prompt to make progress.
            waiting_existing = true;
            tokio::time::timeout_at(
                deadline,
                tokio::time::sleep(std::time::Duration::from_millis(250)),
            )
            .await
            .map_err(|_| creation::not_ready("Existing container is still starting"))?;
        }
    }

    async fn running_info(
        runtime: &Arc<dyn ContainerRuntime>,
        identifier: &str,
        service_type: ServiceType,
        observed_container_id: &str,
    ) -> Result<Option<ContainerBasicInfo>, AppError> {
        let info = runtime
            .get_container_info_by_identifier(identifier, &service_type)
            .await
            .map_err(|error| {
                runtime_app_error(&error, "container.query", RuntimeErrorContext::ReadOnly)
            })?;
        Ok(info.filter(|info| {
            info.container_id == observed_container_id
                && docker_manager::types::ContainerStatus::from(info.status.clone()).is_running()
                && !info.container_ip.trim().is_empty()
        }))
    }

    /// 根据 user_id 或 pod_id 获取或创建容器（向后兼容，默认使用 ComputerAgentRunner）
    ///
    /// 容器命名规则: `computer-agent-runner-{pod_id}` 或 `computer-agent-runner-{user_id}`
    /// 工作区路径: `/app/computer-project-workspace/{user_id}` 或基于 isolation 的路径
    ///
    /// # 参数
    /// - `user_id`: 用户唯一标识符
    /// - `resource_limits`: 可选的资源限额配置
    /// - `pod_id`: 可选的容器唯一标识，若提供则使用此 ID 作为容器标识（实现容器复用）
    /// - `isolation_type`: 隔离类型
    /// - `tenant_id`: 租户 ID
    /// - `space_id`: 空间 ID
    ///
    /// # 返回
    /// 容器基本信息，包含容器 ID、IP 地址等
    pub async fn get_or_create_container_for_user(
        options: &ContainerCreateOptions,
        runtime: &Arc<dyn ContainerRuntime>,
    ) -> Result<ContainerBasicInfo, AppError> {
        Self::get_or_create_container_for_user_with_type(options, runtime).await
    }

    /// 强制为用户创建新容器（跳过检查）
    ///
    /// 直接调用内部创建逻辑，用于重启等需要强制重建的场景。
    /// 调用前应确保旧容器已被移除。
    pub async fn force_create_container_for_user(
        options: &ContainerCreateOptions,
        runtime: &Arc<dyn ContainerRuntime>,
    ) -> Result<ContainerBasicInfo, AppError> {
        // 确定容器标识符：
        // - WebAgentRunner: 使用 project_id
        // - ComputerAgentRunner: 使用 user_id
        // - 如果有 pod_id，优先使用 pod_id（共享容器场景）
        let container_identifier = match options.service_type {
            ServiceType::WebAgentRunner | ServiceType::Userapp | ServiceType::UserappBuilder => {
                options.pod_id.as_deref().unwrap_or(&options.project_id)
            }
            ServiceType::ComputerAgentRunner | ServiceType::ComputerNormalProject => {
                options.pod_id.as_deref().unwrap_or(&options.user_id)
            }
        };
        let _creation = creation::acquire(
            &options.service_type,
            container_identifier,
            tokio::time::Instant::now() + creation::WAITER_BUDGET,
        )
        .await?;
        info!(
            "🏗️ [COMPUTER_CONTAINER] Force creating new user container: container_identifier={}, service_type={}",
            container_identifier, options.service_type
        );

        Self::create_container_for_user(options, runtime).await
    }

    /// 为用户创建容器
    ///
    /// 内部方法，负责实际的容器创建逻辑。
    async fn create_container_for_user(
        options: &ContainerCreateOptions,
        runtime: &Arc<dyn ContainerRuntime>,
    ) -> Result<ContainerBasicInfo, AppError> {
        // 确定容器标识符：
        // - WebAgentRunner: 使用 project_id（一个项目对应一个容器）
        // - ComputerAgentRunner: 使用 user_id（一个用户对应一个容器）
        // - 如果有 pod_id，优先使用 pod_id（共享容器场景）
        let container_identifier = match options.service_type {
            ServiceType::WebAgentRunner | ServiceType::Userapp | ServiceType::UserappBuilder => {
                options.pod_id.as_deref().unwrap_or(&options.project_id)
            }
            ServiceType::ComputerAgentRunner | ServiceType::ComputerNormalProject => {
                options.pod_id.as_deref().unwrap_or(&options.user_id)
            }
        };

        // 1. 准备用户级工作目录（仅实际共享卷用户）：在 rcoder 容器内创建，绑定挂载
        //    会自动同步到宿主机。
        //    实际卷归属按运行时迁移判据（见 `ComputerVolumeOwnership`）：独占卷用户
        //    （per-agent PVC / 已迁移 RBD）的主容器路径不是其数据面，跳过；归属无法确认
        //    也按写端保护跳过预创建（后续 create 会按真实运行时决策/报错）。pod_id 共享
        //    容器恒为共享卷，保持原样。
        //
        //    RBD fresh-init 新用户此刻迁移状态为 NotMigrated（决策尚未发生）：其共享目录
        //    尚不存在时不再预创建（运行时会把它直接初始化到独占卷，建了只会留下孤儿空
        //    目录）；存量共享用户目录已存在，`create_dir_all` 幂等。
        let ownership = match resolve_computer_volume_ownership(
            runtime.as_ref(),
            Some(&options.user_id),
            &options.service_type,
            options.pod_id.is_some(),
        )
        .await
        {
            Ok(ownership) => ownership,
            Err(error) => {
                return Err(runtime_app_error(
                    &error,
                    "workspace.ownership",
                    RuntimeErrorContext::ReadOnly,
                ));
            }
        };
        let user_dir_exists = match user_dir(&options.user_id) {
            Ok(path) => tokio::fs::try_exists(&path).await.unwrap_or(false),
            // 非法标识符交给紧随其后的 creation_params 统一报错，这里只按"不存在"判定。
            Err(_) => false,
        };
        if should_precreate_shared_user_dir(
            ownership,
            shared_types::per_agent_rbd_enabled(),
            options.pod_id.is_some(),
            user_dir_exists,
        ) {
            Self::create_user_workspace(&options.user_id).await?;
            info!(
                "📁 [COMPUTER_CONTAINER] User workspace prepared: /app/computer-project-workspace/{}",
                options.user_id
            );
        } else {
            debug!(
                "[COMPUTER_CONTAINER] skip shared user workspace pre-create: user_id={}, ownership={ownership:?}, user_dir_exists={user_dir_exists}",
                options.user_id
            );
        }

        let params = Self::creation_params(options)?;

        let create_started = Instant::now();
        info!(
            "⏳ [COMPUTER_CONTAINER] runtime.create_container started: container_identifier={}, user_id={}, service_type={}",
            container_identifier, options.user_id, options.service_type
        );
        debug!(
            "🔧 [COMPUTER_CONTAINER] create_container params: container_identifier={}, pod_id={:?}, isolation_type={:?}, has_resource_limits={}",
            container_identifier,
            options.pod_id,
            options.isolation_type,
            options.resource_limits.is_some()
        );

        let container_info = runtime.create_container(params).await.map_err(|e| {
            let error_msg = e.to_string();
            error!(
                "[COMPUTER_CONTAINER] runtime.create_container failed after {:?}: {}",
                create_started.elapsed(),
                error_msg
            );

            runtime_app_error(&e, "container.create", RuntimeErrorContext::Mutation)
        })?;

        info!(
            "🚀 [COMPUTER_CONTAINER] runtime.create_container finished in {:?}: user_id={}, container_id={}, ip={}",
            create_started.elapsed(),
            options.user_id,
            container_info.container_id,
            container_info.container_ip
        );

        // lazy mv (双重保险): 覆盖"先调 rcoder (/computer/pod/ensure) 不经 file-server"场景。
        // file-server ensure_and_resolve 也会做 (幂等), 两者不冲突。仅 pod_id=None (隔离)。
        if options.pod_id.is_none() {
            // lazy_migrate 取 Arc<dyn WorkspaceRuntime> by-value; 用 method clone() 让 T 从 receiver 推导
            // (dyn ContainerRuntime), 经 let 标注 upcast 到 dyn WorkspaceRuntime (Rust 1.86+ 原生 trait upcasting)。
            let ws_runtime: Arc<dyn container_runtime_api::WorkspaceRuntime> = runtime.clone();
            crate::workspace_migrate::lazy_migrate(
                ws_runtime,
                "RCODER_COMPUTER_WORKSPACE_PVC_NAME",
                &[],
                &options.user_id,
                &ServiceType::ComputerAgentRunner,
                &options.user_id,
                true,
            )
            .await;
        }

        Ok(container_info)
    }

    /// Pure request-to-runtime mapping shared by creation and replacement
    /// verification. Workspace topology remains owned by the runtime.
    pub fn creation_params(
        options: &ContainerCreateOptions,
    ) -> Result<ContainerCreateParams, AppError> {
        let container_identifier = options
            .service_type
            .container_identifier(
                options.pod_id.as_deref(),
                Some(&options.user_id),
                Some(&options.project_id),
            )
            .map_err(|error| AppError::validation_error(&error.to_string()))?;
        let mut params_builder = ContainerCreateParams::builder()
            .project_id(container_identifier) // 用于容器名称生成和查找
            .user_id(&options.user_id) // user_id 用于容器内配置
            .service_type(options.service_type);

        // 只有在有资源限制时才设置
        if let Some(ref limits) = options.resource_limits {
            // 提取 storage_size 用于 K8s PVC 创建
            if let Some(ref storage_size) = limits.storage_size {
                params_builder = params_builder.storage_size(storage_size.clone());
            }
            params_builder = params_builder.resource_limits(limits.clone());
        }

        // 设置可选的隔离参数
        if let Some(ref pid) = options.pod_id {
            params_builder = params_builder.pod_id(pid);
        }
        if let Some(ref it) = options.isolation_type {
            params_builder = params_builder.isolation_type(it);
        }
        if let Some(ref tid) = options.tenant_id {
            params_builder = params_builder.tenant_id(tid);
        }
        if let Some(ref sid) = options.space_id {
            params_builder = params_builder.space_id(sid);
        }

        Ok(params_builder.build())
    }

    /// 创建用户工作区目录
    ///
    /// 创建 `/app/computer-project-workspace/{user_id}` 目录
    pub async fn create_user_workspace(user_id: &str) -> Result<PathBuf, AppError> {
        let workspace_root = crate::utils::workspace_root_path(COMPUTER_WORKSPACE_ROOT);

        // 确保根目录存在
        tokio::fs::create_dir_all(&workspace_root)
            .await
            .map_err(|e| {
                error!(
                    "[COMPUTER_CONTAINER] Failed to create workspace directory: {:?}",
                    e
                );
                AppError::with_message(
                    ERR_WORKSPACE_ERROR,
                    format!("Failed to create workspace directory: {}", e),
                )
            })?;

        // 创建用户目录
        let user_workspace = PathBuf::from(
            user_dir(user_id).map_err(|e| AppError::validation_error(&e.to_string()))?,
        );
        tokio::fs::create_dir_all(&user_workspace)
            .await
            .map_err(|e| {
                error!(
                    "[COMPUTER_CONTAINER] Failed to create user directory: {:?}",
                    e
                );
                AppError::with_message(
                    ERR_WORKSPACE_ERROR,
                    format!("Failed to create user directory: {}", e),
                )
            })?;

        debug!(
            "📁 [COMPUTER_CONTAINER] User workspace created successfully: {:?}",
            user_workspace
        );

        Ok(user_workspace)
    }

    /// 获取容器信息（支持指定 ServiceType）
    ///
    /// 通过 identifier 查询容器是否存在
    pub async fn get_container_info_with_type(
        identifier: &str,
        runtime: &Arc<dyn ContainerRuntime>,
        service_type: &ServiceType,
    ) -> Result<Option<ContainerBasicInfo>, AppError> {
        debug!(
            "[COMPUTER_CONTAINER] get container: identifier={}, service_type={}",
            identifier, service_type
        );

        runtime
            .get_container_info_by_identifier(identifier, service_type)
            .await
            .map_err(|e| {
                error!("[COMPUTER_CONTAINER] Failed to query container info: {}", e);
                runtime_app_error(&e, "container.query", RuntimeErrorContext::ReadOnly)
            })
    }

    /// 获取容器信息（向后兼容，默认使用 ComputerAgentRunner）
    ///
    /// 通过 user_id 查询容器是否存在
    pub async fn get_container_info(
        user_id: &str,
        runtime: &Arc<dyn ContainerRuntime>,
    ) -> Result<Option<ContainerBasicInfo>, AppError> {
        Self::get_container_info_with_type(user_id, runtime, &ServiceType::ComputerAgentRunner)
            .await
    }
}
