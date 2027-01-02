//! 工作区路径解析 (阶段 1/2 桥梁抽象)。
//!
//! - 阶段 1 [`LocalWorkspaceResolver`]: 读环境变量, 等价 nuwax-file-server 现状
//!   (本地 fs 直读; rcoder 与 file-server 同 pod 挂共享 PVC subPath)。
//! - 阶段 2 [`SubvolumeWorkspaceResolver`]: 经 rcoder 注入的 [`WorkspacePathResolver`]
//!   拿 per-agent PVC 的 subvolume 聚合路径 → `{cephfs-root}/{subvolumePath}/{leaf}`。
//!
//! 路径规则对齐 nuwax `projectPathUtils.js`:
//! - web/page: tenant+space+isolationType 均非空 → 三级, 否则单级
//!   (对齐 `shouldUseIsolationPath`: 三者都非空才启用; `isolationType` 仅作开关不进路径)
//! - computer/task: 固定二级 (userId/cId)
//!
//! 阶段 2 (Subvolume) 数据布局: per-agent PVC (CephFS subvolume) 吸收多租户层级 ——
//! project leaf={projectId} (tenant/space 进 PVC 身份), computer leaf={cid} (user_id 进 PVC 身份)。

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use shared_types::ServiceType;
use shared_types::paths::{COMPUTER_WORKSPACE_ROOT, WORKSPACE_ROOT};
use tracing::warn;

use crate::error::{AppError, AppResult};

/// env: web/page 工作区根目录 (对齐 nuwax `PROJECT_SOURCE_DIR`)。
const ENV_PROJECT_SOURCE_DIR: &str = "PROJECT_SOURCE_DIR";
/// env: computer/task 工作区根目录 (对齐 nuwax `COMPUTER_WORKSPACE_DIR`)。
const ENV_COMPUTER_WORKSPACE_DIR: &str = "COMPUTER_WORKSPACE_DIR";

/// web/page 工作区定位上下文 (从 HTTP body/query 反序列化)。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectContext {
    /// 项目 ID (必填)。
    pub project_id: String,
    /// 租户 ID (多租户三级目录; 留空走单级)。
    #[serde(default)]
    pub tenant_id: Option<String>,
    /// 空间 ID (多租户三级目录; 留空走单级)。
    #[serde(default)]
    pub space_id: Option<String>,
    /// 隔离类型 (多租户开关; 对齐 nuwax `isolationType`, 仅 `tenant+space+isolationType`
    /// 均非空才启用三级, 但自身不进入路径)。
    #[serde(default)]
    pub isolation_type: Option<String>,
}

/// computer/task 工作区定位上下文。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComputerContext {
    /// 用户 ID。
    pub user_id: String,
    /// 会话/容器 ID (nuwax `cId`)。
    pub cid: String,
}

/// 工作区路径解析抽象 (阶段 1 本地 / 阶段 2 subvolume 聚合)。
///
/// 实现需 `Send + Sync` 以便经 `Arc<dyn WorkspaceResolver>` 注入 axum `AppState`。
/// 方法为 `async` (阶段 2 Subvolume 要 async 调 rcoder 经 K8s API 读 PV subvolumePath)。
#[async_trait]
pub trait WorkspaceResolver: Send + Sync {
    /// 解析 web/page 项目工作区绝对路径。
    async fn resolve_project(&self, ctx: &ProjectContext) -> AppResult<PathBuf>;

    /// 解析 computer/task 工作区绝对路径。
    async fn resolve_computer(&self, ctx: &ComputerContext) -> AppResult<PathBuf>;
}

/// 阶段 1 实现: 读环境变量的本地路径解析, 等价 nuwax-file-server 现状。
#[derive(Clone)]
pub struct LocalWorkspaceResolver {
    project_root: PathBuf,
    computer_root: PathBuf,
    /// 单用户卷视角（终审 F2）: Some(bound_user_id) 时 computer 解析为
    /// `{root}/{cid}`（跳过 user_id 段）——per-agent RBD 卷根即该用户家
    /// 目录（agent 工作目录 /home/user/{cid}），共享卷的 {root}/{uid}/{cid}
    /// 双层布局不再适用。同时做归属校验：请求 user_id ≠ 绑定 user_id 时
    /// 拒绝解析（validation 错误而非 403——转发层定位错误属于请求不合法，
    /// 不是已鉴权但无权限）。
    single_user_computer: Option<String>,
}

impl LocalWorkspaceResolver {
    /// 从环境变量构造, 缺省回退到 `shared_types::paths` 常量。
    /// `RCODER_AGENT_BOUND_USER_ID` 非空 → 单用户卷视角（agent 容器内嵌
    /// 形态经此启用; rcoder 主进程不设该 env, 保持共享双层布局）。
    pub fn from_env() -> Self {
        let project_root = std::env::var(ENV_PROJECT_SOURCE_DIR)
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(WORKSPACE_ROOT));
        let computer_root = std::env::var(ENV_COMPUTER_WORKSPACE_DIR)
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(COMPUTER_WORKSPACE_ROOT));
        let single_user_computer = shared_types::agent_bound_user_id();
        Self {
            project_root,
            computer_root,
            single_user_computer,
        }
    }

    /// 显式指定根目录；供配置文件启动和嵌入式 lib 调用（共享双层布局）。
    pub fn new(project_root: PathBuf, computer_root: PathBuf) -> Self {
        Self {
            project_root,
            computer_root,
            single_user_computer: None,
        }
    }

    /// 显式单用户卷视角构造（bound_user_id 做归属校验锚）。
    pub fn new_single_user(
        project_root: PathBuf,
        computer_root: PathBuf,
        bound_user_id: String,
    ) -> Self {
        Self {
            project_root,
            computer_root,
            single_user_computer: Some(bound_user_id),
        }
    }
}

/// 取 trim 后非空的字符串; 空白视为未设置 (对齐 nuwax `normalizeValue`)。
fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn validated_identifier<'a>(value: &'a str, field: &str) -> AppResult<&'a str> {
    let value = value.trim();
    shared_types::validate_identifier(value, field).map_err(AppError::validation)?;
    Ok(value)
}

/// Userapp 开发卷定位: `{config.userapp_workspace_dir}/{app_id}`。
///
/// 不走 [`WorkspaceResolver`] trait——开发卷是容器挂载事实 (env `USERAPP_WORKSPACE_DIR`
/// 指向各自视角的挂载点), 沙箱与 builder 共享同一块卷同构目录, 与拓扑无关。
/// `custom_target_dir` trim 非空则直接信任 (与 computer 域 `resolve_computer_target`
/// 对称, 由调用方 Java 负责合法性)。
///
/// **单 app 模式**（`config.userapp_single_app_id` = Some，生产运行容器形态）：
/// 卷根即 app 根——路径直接返回 `userapp_workspace_dir`（不 join app_id），
/// appId 必须与本容器归属一致（防跨 app 误操作），`custom_target_dir` 信任
/// 覆盖一并收紧（fail-closed）。
pub fn resolve_userapp_dev(
    app_id: &str,
    custom_target_dir: Option<&str>,
    config: &crate::Config,
) -> AppResult<PathBuf> {
    // identifier 校验先于 override（与 computer 域 resolve_computer_target 对称:
    // 总是先校验定位字段, 再应用 customTargetDir 信任覆盖）
    let app_id = validated_identifier(app_id, "appId")?;
    if let Some(single) = config
        .userapp_single_app_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if app_id != single {
            return Err(AppError::validation(format!(
                "appId '{app_id}' does not match this single-app file-server (owns '{single}')"
            )));
        }
        if non_empty(custom_target_dir).is_some() {
            return Err(AppError::validation(
                "customTargetDir is not allowed in single-app mode",
            ));
        }
        return Ok(config.userapp_workspace_dir.clone());
    }
    if let Some(ct) = non_empty(custom_target_dir) {
        return Ok(PathBuf::from(ct));
    }
    Ok(config.userapp_workspace_dir.join(app_id))
}

// ── 用户维度工作目录 (workspacePath, 对齐 TS nuwax-file-server 1.4.5) ──────────────

/// 校验并归一化用户维度工作目录：薄封装 [`shared_types::normalize_absolute_dir`]
/// （规则自本文件提取至 shared_types 单一事实源，行为与 TS
/// `normalizeWorkspacePath` + `canonicalizeDir` 同构不变），错误类型转换为
/// 带 `field: workspacePath` 的 `AppError`。
///
/// 绝对路径判断是**跨平台字符串规则**（任意宿主平台上 POSIX 与 Windows 两种
/// 形态都接受，对齐 TS 平台无关校验）；只做格式校验，不限制目录范围
/// （信任模型与 customTargetDir 一致：产品运行于容器/用户沙箱，可绑定任意
/// 绝对路径）。
///
/// # 为什么不用 `std::path::Component`
///
/// `components()` 是宿主平台语义：Linux/mac 上 `C:/x` 被解析为两个普通段
/// （非绝对路径，会误拒）、`//server/share` 的 UNC 前导被折叠丢失；且它把
/// `.` 段**静默规范化掉**（std 文档明示 CurDir 被 normalize away），与"含点段
/// 须拒绝"的 fail-fast 语义冲突。灰度切流期间同一请求须在 TS/Rust 两上游
/// 行为同构（TS 校验刻意平台无关），故 shared_types 侧为纯字符串实现。宿主
/// 语义的 `Path::is_absolute()` 仅用于 `/fs/children`（TS 该处用的正是宿主
/// 语义 `path.isAbsolute`，两侧恰好同构）。
pub fn normalize_workspace_path(raw: &str) -> AppResult<String> {
    shared_types::normalize_absolute_dir(raw, "workspacePath").map_err(|message| {
        AppError::validation_with(&message, serde_json::json!({ "field": "workspacePath" }))
    })
}

#[async_trait]
impl WorkspaceResolver for LocalWorkspaceResolver {
    async fn resolve_project(&self, ctx: &ProjectContext) -> AppResult<PathBuf> {
        let project_id = validated_identifier(&ctx.project_id, "projectId")?;
        // 对齐 nuwax `shouldUseIsolationPath`: tenant+space+isolationType 均非空才三级
        let path = match (
            non_empty(ctx.tenant_id.as_deref()),
            non_empty(ctx.space_id.as_deref()),
            non_empty(ctx.isolation_type.as_deref()),
        ) {
            (Some(tenant), Some(space), Some(_)) => self
                .project_root
                .join(validated_identifier(tenant, "tenantId")?)
                .join(validated_identifier(space, "spaceId")?)
                .join(project_id),
            // 单级: {root}/{project}
            _ => self.project_root.join(project_id),
        };
        Ok(path)
    }

    async fn resolve_computer(&self, ctx: &ComputerContext) -> AppResult<PathBuf> {
        let cid = validated_identifier(&ctx.cid, "cId")?;
        if let Some(bound) = &self.single_user_computer {
            // 单用户卷视角（per-agent RBD 容器内嵌形态）: 卷根即用户家目录,
            // {root}/{cid}; 请求 user_id 必须与卷绑定用户一致（防转发层
            // 定位错乱时跨用户读写）。
            if &ctx.user_id != bound {
                return Err(AppError::validation(format!(
                    "userId '{}' does not match the volume owner",
                    ctx.user_id
                )));
            }
            return Ok(self.computer_root.join(cid));
        }
        // 二级: {root}/{user}/{cid} (对齐 nuwax gitService.js, 共享卷布局)
        Ok(self
            .computer_root
            .join(validated_identifier(&ctx.user_id, "userId")?)
            .join(cid))
    }
}

/// 阶段 2: identifier+service_type → rcoder 可访问 workspace 聚合路径的窄解析器。
///
/// file-server 不依赖 container-runtime-api; 由 rcoder 实现此 trait (内部包
/// `ContainerRuntime::resolve_workspace_path`, 返回 `{cephfs_root}/{subvolumePath}`
/// 完整聚合路径), 经 [`SubvolumeWorkspaceResolver`] 注入。返回 `None` 表示该 runtime
/// 不提供聚合视角 (Docker 模式), 调用方降级到 Local。
#[async_trait]
pub trait WorkspacePathResolver: Send + Sync {
    async fn resolve(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> AppResult<Option<PathBuf>>;

    /// 主动 ensure per-agent PVC + resolve + 检查迁移老数据。
    ///
    /// default: 调 resolve (不 ensure, Docker 模式 / 兼容)。
    /// rcoder ContainerRuntimePathResolver 重写: ensure PVC + resolve + lazy_migrate。
    /// 供 SubvolumeWorkspaceResolver 调用 (替代被动 fallback)。
    async fn ensure_and_resolve(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> AppResult<Option<PathBuf>> {
        self.resolve(identifier, service_type).await
    }
}

/// 阶段 2 实现: 经 rcoder 注入的 [`WorkspacePathResolver`] 拿 per-agent PVC 的 subvolume
/// 聚合路径, 拼上 leaf → `{cephfs-root}/{subvolumePath}/{leaf}`。
///
/// 多租户 tenant/space 被 per-project PVC 吸收 (PVC 身份=project), leaf 不含 tenant/space;
/// computer PVC per-user, leaf 不含 user_id。运行时明确返回 None (Docker 无聚合视角)
/// 时使用内置 [`LocalWorkspaceResolver`]；查询失败传播，不改变源码权威。
pub struct SubvolumeWorkspaceResolver {
    path_resolver: Arc<dyn WorkspacePathResolver>,
    fallback: LocalWorkspaceResolver,
}

impl SubvolumeWorkspaceResolver {
    /// `path_resolver` 由 rcoder 注入 (包 `ContainerRuntime::resolve_workspace_path`)。
    /// `fallback` 用 [`LocalWorkspaceResolver::from_env`] (Local 语义)。
    pub fn new(path_resolver: Arc<dyn WorkspacePathResolver>) -> Self {
        Self {
            path_resolver,
            fallback: LocalWorkspaceResolver::from_env(),
        }
    }
}

#[async_trait]
impl WorkspaceResolver for SubvolumeWorkspaceResolver {
    async fn resolve_project(&self, ctx: &ProjectContext) -> AppResult<PathBuf> {
        let project_id = validated_identifier(&ctx.project_id, "projectId")?;
        // 回滚开关 false → 直接 fallback Local (共享 PVC, 生产行为)
        // 注: per_agent_rbd 下这里仍走 Local —— 混住期存量共享用户靠此回落;
        // RBD 用户的拦截/判据在转发层 (computer_forward, 按用户粒度), 不在此。
        if !shared_types::per_agent_pvc_enabled() {
            return self.fallback.resolve_project(ctx).await;
        }
        // 主动 ensure per-agent PVC + 迁移；错误传播，只有明确 None 才用 Local。
        match self
            .path_resolver
            .ensure_and_resolve(project_id, &ServiceType::WebAgentRunner)
            .await?
        {
            Some(subvolume_base) => Ok(subvolume_base.join(project_id)),
            None => {
                warn!(
                    "SubvolumeWorkspaceResolver: ensure_and_resolve returned None for project {}, \
                     falling back to LocalWorkspaceResolver",
                    project_id
                );
                self.fallback.resolve_project(ctx).await
            }
        }
    }

    async fn resolve_computer(&self, ctx: &ComputerContext) -> AppResult<PathBuf> {
        let user_id = validated_identifier(&ctx.user_id, "userId")?;
        let cid = validated_identifier(&ctx.cid, "cId")?;
        // 回滚开关 false → 直接 fallback Local (per_agent_rbd 语义同上, 见 resolve_project 注)
        if !shared_types::per_agent_pvc_enabled() {
            return self.fallback.resolve_computer(ctx).await;
        }
        match self
            .path_resolver
            .ensure_and_resolve(user_id, &ServiceType::ComputerAgentRunner)
            .await?
        {
            // {cephfs-root}/{subvolumePath}/{cid} (user_id 被 per-user PVC 吸收)
            Some(subvolume_base) => Ok(subvolume_base.join(cid)),
            None => {
                warn!(
                    "SubvolumeWorkspaceResolver: runtime returned None for user {}, \
                     falling back to LocalWorkspaceResolver",
                    user_id
                );
                self.fallback.resolve_computer(ctx).await
            }
        }
    }
}

/// 主容器形态下，是否允许在共享卷上为该 computer 用户创建工作区（纯决策，供单测）。
///
/// 2026-01-01 批量开户 17 人落共享卷的根因：开户先调 `/init-project-template`，
/// 请求被放行到主实例本地 file-server，`create_dir_all(共享根/{userId}/...)` 让用户
/// 家目录变成"非空"，随后首次 ensure 的 fresh-init 判据（目录不存在才直上 RBD）失效。
/// 转发层已把这类用户改为转发进 agent（唤醒 ensure 完成 fresh-init）；这里是其
/// 纵深防御——请求若仍落到本地（转发层被绕过/回归/新调用方），**拒绝**而不是静默
/// 在共享卷建目录。
///
/// 放行条件（任一成立）：开关关闭；agent 容器形态（`PROJECT_SOURCE_DIR` 显式注入，
/// 转发过去的请求在这里落盘到 per-agent 卷）；目标路径不在共享 computer 根下
/// （Userapp 开发卷等）；**本次请求经转发层判定数据面在共享卷**（`decided_shared`，
/// 见 `shared_types::data_plane_decision`）；用户目录已存在（存量共享用户，迁移前
/// 共享卷是其数据面）。
/// 目标在共享根下但用户目录不存在、且没有转发层结论 → 拒绝；目录存在性探测失败
/// 且没有转发层结论 → 拒绝（fail-closed）。
///
/// 转发层结论优先（codex 复核 P2，2026-01-02）：回滚到共享卷的 fresh-init 用户本就
/// 没有共享目录，转发层按判据表正确判为共享卷并放行；守卫若再按"目录不存在"拒绝，
/// 该用户在 agent 重建之前一直 400。数据面结论只由转发层给出一次，这里只拦
/// **没有经过转发层判定**就落到本地的请求。
pub fn refuse_fresh_computer_user_decision(
    per_agent_rbd_enabled: bool,
    main_instance: bool,
    user_under_shared_root: Option<&str>,
    user_dir_exists: Option<bool>,
    decided_shared: bool,
) -> AppResult<()> {
    if !per_agent_rbd_enabled || !main_instance || decided_shared {
        return Ok(());
    }
    let Some(user_id) = user_under_shared_root else {
        return Ok(());
    };
    match user_dir_exists {
        Some(true) => Ok(()),
        Some(false) => {
            warn!(
                user_id,
                "[FILE_SERVER] refusing to create workspace on the shared volume for a \
                 brand-new computer user (per-agent RBD enabled): the request bypassed the \
                 forward layer"
            );
            Err(AppError::business(format!(
                "new computer user '{user_id}' must be initialized on its per-agent volume: \
                 send the request through the user's agent (rcoder forward layer), not the main \
                 instance shared volume"
            )))
        }
        None => Err(AppError::system(format!(
            "cannot probe the shared workspace for user '{user_id}': refusing to create it"
        ))),
    }
}

/// [`refuse_fresh_computer_user_decision`] 的运行时形态：从 `ws` 推导共享根下的
/// 用户段并探测其目录是否存在。
///
/// 短路先于共享卷 IO（codex 复核 P2）：开关关闭、agent 容器形态、目标不在共享
/// computer 根下、转发层已判定**该用户**的共享卷——这些情形直接放行，不做 `try_exists`。
pub async fn refuse_fresh_computer_user(
    config: &crate::Config,
    ws: &std::path::Path,
) -> AppResult<()> {
    let per_agent_rbd_enabled = shared_types::per_agent_rbd_enabled();
    let main_instance = !config.project_source_dir_explicit;
    if !per_agent_rbd_enabled || !main_instance {
        return Ok(());
    }
    let user_id = ws
        .strip_prefix(&config.computer_workspace_dir)
        .ok()
        .and_then(|relative| relative.components().next())
        .and_then(|component| match component {
            std::path::Component::Normal(segment) => segment.to_str().map(str::to_owned),
            _ => None,
        });
    let Some(user_id) = user_id else {
        return Ok(());
    };
    // 转发层结论**绑定用户**（codex 复核 P2）：只有被判定的是这个用户时才放行；
    // 路由身份与最终路径归属不一致时，回到目录检查。
    let decided_shared = shared_types::data_plane_decision::decided_shared_for(&user_id);
    if decided_shared {
        return Ok(());
    }
    let user_dir_exists =
        match tokio::fs::try_exists(config.computer_workspace_dir.join(&user_id)).await {
            Ok(exists) => Some(exists),
            Err(error) => {
                warn!(
                    user_id,
                    %error,
                    "[FILE_SERVER] shared workspace probe failed, fail-closed"
                );
                None
            }
        };
    refuse_fresh_computer_user_decision(
        per_agent_rbd_enabled,
        main_instance,
        Some(user_id.as_str()),
        user_dir_exists,
        decided_shared,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 纵深防御：开关开启 + 主实例 + 共享根下 + 用户目录不存在 → 拒绝（根因反例）。
    #[test]
    fn fresh_computer_user_is_refused_on_the_shared_volume() {
        let error =
            refuse_fresh_computer_user_decision(true, true, Some("1798814361"), Some(false), false)
                .expect_err("brand-new user must not be created on the shared volume");
        assert!(error.to_string().contains("per-agent volume"), "{error}");
    }

    /// 回滚到共享卷的 fresh-init 用户本就没有共享目录：转发层已判定共享卷并放行，
    /// 守卫不得再按"目录不存在"拒绝（codex 复核 P2）。
    #[test]
    fn a_request_the_forward_layer_decided_shared_is_allowed_without_a_shared_dir() {
        assert!(
            refuse_fresh_computer_user_decision(true, true, Some("1798814361"), Some(false), true)
                .is_ok()
        );
        // 探测失败同理：结论由转发层负责。
        assert!(
            refuse_fresh_computer_user_decision(true, true, Some("1798814361"), None, true).is_ok()
        );
    }

    #[test]
    fn existing_shared_user_agent_form_and_other_roots_are_allowed() {
        assert!(
            refuse_fresh_computer_user_decision(true, true, Some("u1"), Some(true), false).is_ok()
        );
        // agent 容器形态（转发过去的请求在 per-agent 卷落盘）
        assert!(
            refuse_fresh_computer_user_decision(true, false, Some("u1"), Some(false), false)
                .is_ok()
        );
        // 开关关闭
        assert!(
            refuse_fresh_computer_user_decision(false, true, Some("u1"), Some(false), false)
                .is_ok()
        );
        // 目标不在共享 computer 根下（Userapp 开发卷等）
        assert!(refuse_fresh_computer_user_decision(true, true, None, None, false).is_ok());
    }

    /// 探测失败不得当成"目录不存在"放行，也不得当成"存在"——按拒绝处理。
    #[test]
    fn probe_failure_is_fail_closed() {
        assert!(refuse_fresh_computer_user_decision(true, true, Some("u1"), None, false).is_err());
    }
    /// FS-01 消费层验收: 单 app 归属（文件声明、env 未清除）必须实际生效——
    /// 不匹配 appId 拒绝、customTargetDir 拒绝、匹配 appId 返回卷根。
    #[test]
    fn single_app_mode_enforces_ownership_and_rejects_custom_target() {
        let config = crate::Config {
            userapp_workspace_dir: PathBuf::from("/data/userapp"),
            userapp_single_app_id: Some("app-9".to_string()),
            ..crate::Config::default()
        };
        assert_eq!(
            resolve_userapp_dev("app-9", None, &config).expect("own app resolves"),
            PathBuf::from("/data/userapp")
        );
        let mismatch =
            resolve_userapp_dev("app-8", None, &config).expect_err("foreign app must be rejected");
        assert!(matches!(mismatch, AppError::Validation(..)), "{mismatch:?}");
        let custom = resolve_userapp_dev("app-9", Some("/elsewhere"), &config)
            .expect_err("customTargetDir must be rejected in single-app mode");
        assert!(matches!(custom, AppError::Validation(..)), "{custom:?}");
    }

    fn resolver() -> LocalWorkspaceResolver {
        LocalWorkspaceResolver::new(
            PathBuf::from(WORKSPACE_ROOT),
            PathBuf::from(COMPUTER_WORKSPACE_ROOT),
        )
    }

    #[tokio::test]
    async fn resolve_project_single_level_when_no_isolation() {
        let r = resolver();
        let ctx = ProjectContext {
            project_id: "proj-1".into(),
            tenant_id: None,
            space_id: None,
            isolation_type: None,
        };
        assert_eq!(
            r.resolve_project(&ctx).await.expect("resolve project"),
            PathBuf::from("/app/project_workspace/proj-1")
        );
    }

    #[tokio::test]
    async fn resolve_project_three_level_when_all_isolation_fields_present() {
        let r = resolver();
        let ctx = ProjectContext {
            project_id: "proj-1".into(),
            tenant_id: Some("tenant-a".into()),
            space_id: Some("space-b".into()),
            isolation_type: Some("tenant".into()),
        };
        assert_eq!(
            r.resolve_project(&ctx).await.expect("resolve project"),
            PathBuf::from("/app/project_workspace/tenant-a/space-b/proj-1")
        );
    }

    #[tokio::test]
    async fn resolve_project_falls_back_single_when_only_tenant() {
        let r = resolver();
        let ctx = ProjectContext {
            project_id: "proj-1".into(),
            tenant_id: Some("tenant-a".into()),
            space_id: None,
            isolation_type: Some("tenant".into()),
        };
        assert_eq!(
            r.resolve_project(&ctx).await.expect("resolve project"),
            PathBuf::from("/app/project_workspace/proj-1")
        );
    }

    #[tokio::test]
    async fn resolve_project_falls_back_single_when_isolation_type_missing() {
        // 对齐 nuwax: tenant+space 非空但 isolationType 空 → 仍单级
        let r = resolver();
        let ctx = ProjectContext {
            project_id: "proj-1".into(),
            tenant_id: Some("tenant-a".into()),
            space_id: Some("space-b".into()),
            isolation_type: None,
        };
        assert_eq!(
            r.resolve_project(&ctx).await.expect("resolve project"),
            PathBuf::from("/app/project_workspace/proj-1")
        );
    }

    #[tokio::test]
    async fn resolve_project_falls_back_single_when_blank_isolation() {
        // 空白字符串视为未设置
        let r = resolver();
        let ctx = ProjectContext {
            project_id: "proj-1".into(),
            tenant_id: Some("  ".into()),
            space_id: Some("".into()),
            isolation_type: Some("".into()),
        };
        assert_eq!(
            r.resolve_project(&ctx).await.expect("resolve project"),
            PathBuf::from("/app/project_workspace/proj-1")
        );
    }

    #[tokio::test]
    async fn resolve_computer_two_level() {
        let r = resolver();
        let ctx = ComputerContext {
            user_id: "user-1".into(),
            cid: "cid-1".into(),
        };
        assert_eq!(
            r.resolve_computer(&ctx).await.expect("resolve computer"),
            PathBuf::from("/app/computer-project-workspace/user-1/cid-1")
        );
    }

    #[tokio::test]
    async fn resolver_rejects_path_traversal_identifiers() {
        let resolver = resolver();
        let project = ProjectContext {
            project_id: "../outside".into(),
            tenant_id: None,
            space_id: None,
            isolation_type: None,
        };
        assert!(resolver.resolve_project(&project).await.is_err());

        let tenant = ProjectContext {
            project_id: "project".into(),
            tenant_id: Some("../tenant".into()),
            space_id: Some("space".into()),
            isolation_type: Some("tenant".into()),
        };
        assert!(resolver.resolve_project(&tenant).await.is_err());

        let computer = ComputerContext {
            user_id: "user".into(),
            cid: "../../outside".into(),
        };
        assert!(resolver.resolve_computer(&computer).await.is_err());
    }

    // ── 单 app 模式（生产运行容器形态）──────────────────────────────────────

    fn dev_config(single: Option<&str>) -> crate::Config {
        crate::Config {
            userapp_workspace_dir: PathBuf::from("/app"),
            userapp_single_app_id: single.map(str::to_string),
            ..crate::Config::default()
        }
    }

    #[test]
    fn single_app_mode_returns_root_without_app_id_join() {
        let config = dev_config(Some("app-abc123"));
        let path = resolve_userapp_dev("app-abc123", None, &config).expect("resolve");
        // 卷根即 app 根：不 join app_id（生产运行容器 /app = code/data/logs）
        assert_eq!(path, PathBuf::from("/app"));
    }

    #[test]
    fn single_app_mode_rejects_mismatched_app_id() {
        let config = dev_config(Some("app-abc123"));
        let err = resolve_userapp_dev("app-other", None, &config)
            .expect_err("mismatched appId must be rejected");
        assert!(err.to_string().contains("single-app"));
    }

    #[test]
    fn single_app_mode_rejects_custom_target_dir() {
        let config = dev_config(Some("app-abc123"));
        let err = resolve_userapp_dev("app-abc123", Some("/etc"), &config)
            .expect_err("customTargetDir must be rejected in single-app mode");
        assert!(err.to_string().contains("customTargetDir"));
    }

    #[test]
    fn blank_single_app_id_falls_back_to_dev_semantics() {
        // trim 为空 = 未启用单 app 模式（显式置空关闭），走开发容器 join 语义
        let config = dev_config(Some("   "));
        let path = resolve_userapp_dev("app-abc123", None, &config).expect("resolve");
        assert_eq!(path, PathBuf::from("/app/app-abc123"));
    }

    #[test]
    fn dev_mode_still_joins_app_id() {
        let config = dev_config(None);
        let path = resolve_userapp_dev("app-abc123", None, &config).expect("resolve");
        assert_eq!(path, PathBuf::from("/app/app-abc123"));
    }

    // ── 用户维度工作目录校验 (对齐 TS 1.4.5 normalizeWorkspacePath) ────────────────

    #[test]
    fn normalize_workspace_path_accepts_posix_absolute() {
        assert_eq!(normalize_workspace_path("/a/b").expect("posix"), "/a/b");
        assert_eq!(normalize_workspace_path("  /a/b  ").expect("trim"), "/a/b");
        // 任何 // 开头的输入 TS 都按 UNC 处理：折叠中间重复分隔符、保留前导 //
        assert_eq!(
            normalize_workspace_path("//a//b").expect("unc lead"),
            "//a/b"
        );
        assert_eq!(normalize_workspace_path("/").expect("bare root"), "/");
        // 裸 UNC 前导保留（与 TS 逐位一致：折叠成 / 后 unc 补回 //）
        assert_eq!(normalize_workspace_path("//").expect("bare unc"), "//");
    }

    #[test]
    fn normalize_workspace_path_normalizes_windows_forms() {
        // 平台无关规则：Windows 形态在任意宿主平台上都接受（macOS 上可全量测试）
        assert_eq!(
            normalize_workspace_path("c:/x").expect("drive upper"),
            "C:/x"
        );
        assert_eq!(
            normalize_workspace_path("C:\\a\\b").expect("backslash"),
            "C:/a/b"
        );
        assert_eq!(
            normalize_workspace_path("\\\\srv\\share\\a").expect("unc backslash"),
            "//srv/share/a"
        );
        assert_eq!(
            normalize_workspace_path("//srv/share/a").expect("unc slash"),
            "//srv/share/a"
        );
        assert_eq!(
            normalize_workspace_path("C:/").expect("minimal drive"),
            "C:/"
        );
    }

    #[test]
    fn normalize_workspace_path_de_verbatims_windows_extended_length() {
        // Windows verbatim（\\?\ 扩展长度路径）de-verbatim：剥前缀产出可用路径
        // （Electron 客户端长路径场景）；消费方拿到的归一化值在 Windows fs 可用
        assert_eq!(
            normalize_workspace_path(r"\\?\C:\Users\dev\proj").expect("verbatim drive"),
            "C:/Users/dev/proj"
        );
        assert_eq!(
            normalize_workspace_path(r"\\?\UNC\server\share\p").expect("verbatim unc"),
            "//server/share/p"
        );
        // 非法 verbatim / 设备命名空间显式拒绝
        assert!(normalize_workspace_path(r"\\?\foo\bar").is_err());
        assert!(normalize_workspace_path(r"\\.\PhysicalDrive0").is_err());
    }

    #[test]
    fn normalize_workspace_path_rejects_invalid() {
        // 相对路径 / 裸盘符（无斜杠）
        assert!(normalize_workspace_path("a/b").is_err());
        assert!(normalize_workspace_path("./a").is_err());
        assert!(normalize_workspace_path("C:").is_err());
        // 点段拒绝（fail-fast，不静默归一）
        assert!(normalize_workspace_path("/a/./b").is_err());
        assert!(normalize_workspace_path("/a/../b").is_err());
        assert!(normalize_workspace_path("C:/a/..").is_err());
        // 超长（trim 后计；512 边界通过、513 拒绝）
        assert!(normalize_workspace_path(&format!("/{}", "a".repeat(511))).is_ok());
        assert!(normalize_workspace_path(&format!("/{}", "a".repeat(512))).is_err());
        // 控制字符（\x01 / \x7f / \0）
        assert!(normalize_workspace_path("/a\u{1}b").is_err());
        assert!(normalize_workspace_path("/a\u{7f}b").is_err());
        assert!(normalize_workspace_path("/a\0b").is_err());
    }
}
