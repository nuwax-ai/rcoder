//! Computer Use 模式的路径常量和辅助函数
//!
//! 统一管理容器内的项目工作空间路径，避免硬编码分散在各处。
//! 所有标识符（user_id, project_id, tenant_id, space_id）在使用前必须通过验证，
//! 防止路径穿越和注入攻击。

use std::path::PathBuf;

use shared_types::ServiceType;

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
}
