//! userApp 文件域转发层（rcoder 侧编排，实际处理在 per-app 开发容器内 file-server）。
//!
//! - `forward`：`/api/v1/userapp` 显式透传清单（见
//!   `CONTAINER_PASS_THROUGH_PATHS`），并承接 `/api/computer/*` 拦截层
//!   （`X-Service-Type: userapp` 分流时反向代理转来的 TS 老路径原样透传）
//! - `workspace`：`POST /api/v1/userapp/workspace` 创建项目显式入口
//! - `db`：`POST /api/v1/userapp/db/{app_stage}/reset-password|create-database`
//! - `db_schema`：`POST /api/v1/userapp/db/{app_stage}/schema/export|apply`、`POST /api/v1/userapp/db/schema/diff`
//!   PG 账号/库管理（凭据对齐已内嵌 start 部署链，独立接口下线）
//! - 本模块：路由聚合 + 开发容器 ensure-workspace 公共调用
//!
//! 容器定位/创建复用 `crate::userapp_builder::ensure_userapp_builder`
//! （幂等；注册 state.projects 防孤立清理）。

pub mod db;
#[cfg(test)]
mod db_entry_wait_tests;
mod db_password;
pub mod db_schema;
#[cfg(test)]
mod dev_access_route_tests;
mod dev_request;
mod error_body;
pub(crate) mod file_credentials;
pub mod forward;
pub(crate) mod semantics;
pub(crate) mod upstream;
pub(crate) mod workspace;

use std::sync::Arc;

use axum::routing::{Router, any, post};

use crate::app_state::AppState;

// 分流 header 常量（X-Service-Type / X-App-Id）定义在 shared_types（与容器内
// file-server 共用单一事实源）；本模块转发 computer_intercept 拦截层给主 Router
// 装配。chat body 的 service_type 词表由容器族 shared_types::ServiceType 承载
// （与 pod 族接口单一词表；userapp 业务域在受理层结合 app_stage 推导容器形态）。
pub use forward::computer_intercept;
pub(crate) use upstream::invalidate_probe_cache;

/// Resolve the existing file-peer token from platform and target configuration.
/// This performs configuration reads only and does not require AppService.
pub use file_credentials::credentials as file_server_request_credentials;

/// 容器 file-server 对外接口的**显式透传清单**（全路径；handler 统一复用
/// [`forward::forward_userapp`]，method/path/query/body 原样流式转发，容器侧
/// 自答 405/404）。
///
/// 早先是单条 `{*rest}` catch-all 兜底：分派语义只在源码可见（OpenAPI 文档由
/// 注解静态聚合、路由真值却靠兜底）、未声明路径误差传到容器错误形态漂移，
/// 且与 app_manager 的 `{app_id}` 参数路由进入同一棵 matchit 树后结构性冲突
/// （同段 param 与 catch-all 不共存）启动即 panic——故逐条显式枚举。其中 12 条
/// TS 同名老路径族虽已从主文档剔除（分流代理内部面），仍可能有残留调用方经
/// rcoder 访问，照常登记保持可达。
///
/// 单一事实源供路由生成本处消费；与容器侧/主文档的一致性由守卫测试锁定
/// （`pass_through_paths_all_exist_in_container_doc` 防死链、
/// `primary_userapp_paths_are_fully_handled_by_route_tables` 双向闭包）——
/// 容器新增对外接口须同步登记此表，契约变更当场报红，不再依赖人肉对齐。
pub const CONTAINER_PASS_THROUGH_PATHS: &[&str] = &[
    // 构建链（builder 编排：构建/任务流转/项目探测确认）
    "/api/v1/userapp/build",
    "/api/v1/userapp/tasks/{task_id}",
    "/api/v1/userapp/tasks/{task_id}/logs/stream",
    "/api/v1/userapp/tasks/{task_id}/cancel",
    // projects/detect|confirm、install-project 已上收 `{app_id}/{app_stage}` 门面路由
    // （见 routes_for_env_flattened：dev-only，app_stage 折叠后仍以容器平铺契约转发）
    // 文件镜像（TS nuwax-file-server 同名老接口族）
    "/api/v1/userapp/get-file-list",
    "/api/v1/userapp/get-file-meta",
    "/api/v1/userapp/resolve-file",
    "/api/v1/userapp/search-files",
    "/api/v1/userapp/files-update",
    "/api/v1/userapp/upload-file",
    "/api/v1/userapp/upload-files",
    "/api/v1/userapp/generate-file",
    "/api/v1/userapp/import-project",
    // 容器文件操作（新形态 app-files 族）——对外经 `{app_id}/{app_stage}/upload 族`
    // 与 dev storage/clear 面（容器契约端点保留，对外平铺不再注册）
    // 开发工具链
    "/api/v1/userapp/ensure-workspace",
    // "/api/v1/userapp/execute-command", // 对外已下线（仅保留容器侧内部供 userapp_forward::db 调用）
    "/api/v1/userapp/get-logs",
    "/api/v1/userapp/zip-workspace",
    "/api/v1/userapp/download-all-files",
    "/api/v1/userapp/init-project-template",
    "/api/v1/userapp/push-skills-to-workspace",
    // dev server 进程管理
    "/api/v1/userapp/dev/start",
    "/api/v1/userapp/dev/stop",
    "/api/v1/userapp/dev/restart",
    "/api/v1/userapp/dev/operations/{operation_id}/recover",
    "/api/v1/userapp/dev/list",
    "/api/v1/userapp/dev/framework-info",
    // 静态资源（按 releaseId 取包；注解侧另挂 OPTIONS，any 已覆盖）
    "/api/v1/userapp/static/{app_id}",
    // 静态资源元数据（下载前预检：size_bytes 判下载阈值；回传解析出的
    // release_id 供调用方钉版本——与下载接口同参同源定位）
    "/api/v1/userapp/static/{app_id}/meta",
];

/// userapp 路径快照等守卫夹具（openapi 守卫测试消费——引擎拆分后跨 crate
/// 可见，去掉 cfg(test) 门控；内容为常量表，运行时零成本）。
pub mod guard_tables {
    /// rcoder 本地实现的 userapp 路径快照（`routes()` 显式入口部分；
    /// 守卫闭包比对用——改动路由须同步）。
    pub const LOCAL_USERAPP_PATHS: [&str; 22] = [
        "/api/v1/userapp/{app_id}/builder/adopt",
        "/api/v1/userapp/{app_id}/prod/adopt",
        "/api/v1/userapp/workspace",
        "/api/v1/userapp/db/{app_stage}/reset-password",
        "/api/v1/userapp/db/{app_stage}/reset-password/recover",
        "/api/v1/userapp/deploy-pg/recover",
        "/api/v1/userapp/db/{app_stage}/create-database",
        "/api/v1/userapp/db/{app_stage}/schema/export",
        "/api/v1/userapp/db/schema/diff",
        "/api/v1/userapp/db/{app_stage}/schema/apply",
        // `{app_stage}` 门面折叠路由（dev-only 构建链；URI 还原容器平铺契约转发）
        "/api/v1/userapp/{app_id}/{app_stage}/projects/detect",
        "/api/v1/userapp/{app_id}/{app_stage}/projects/confirm",
        "/api/v1/userapp/{app_id}/{app_stage}/install-project",
        // 307 代理文档族（userapp_proxy.rs 挂载；路径与 Pingora 真实路由同形态）
        "/api/v1/userapp/proxy/app/prod/{user_id}/{app_id}/{*path}",
        "/api/v1/userapp/proxy/app/dev/{user_id}/{app_id}/{*path}",
        "/api/v1/userapp/proxy/ttyd/dev/{user_id}/{app_id}/{*path}",
        "/api/v1/userapp/proxy/vnc/dev/{user_id}/{app_id}/{*path}",
        "/api/v1/userapp/proxy/audio/dev/{user_id}/{app_id}/{*path}",
        "/api/v1/userapp/proxy/ime/dev/{user_id}/{app_id}/{*path}",
        "/api/v1/userapp/proxy/dbx/dev/{user_id}/{app_id}/{*path}",
        "/api/v1/userapp/proxy/ttyd/prod/{user_id}/{app_id}/{*path}",
        "/api/v1/userapp/proxy/dbx/prod/{user_id}/{app_id}/{*path}",
    ];

    /// app_manager 具体路由路径快照（crates/app_manager/src/routes.rs；同样供
    /// 守卫闭包比对——该清单增删须同步。原 `{app_id}/db/*` 两路已下线，数据库
    /// 管理统一走转发层 `/api/v1/userapp/db/{app_stage}/*`；文件/存储八接口已加
    /// `{app_stage}` 段显式分派 dev/prod）。
    pub const APP_MANAGER_PATHS: [&str; 32] = [
        "/api/v1/userapp/{app_id}/lifecycle",
        "/api/v1/userapp/{app_id}/operations/current",
        "/api/v1/userapp/{app_id}/operations/by-request",
        "/api/v1/userapp/{app_id}/operations/{operation_id}",
        "/api/v1/userapp/{app_id}/operations/{operation_id}/retry",
        "/api/v1/userapp/{app_id}/recreate",
        "/api/v1/userapp/query",
        "/api/v1/userapp/runtime",
        "/api/v1/userapp/{app_id}",
        "/api/v1/userapp/{app_id}/update",
        "/api/v1/userapp/{app_id}/{app_stage}/delete",
        "/api/v1/userapp/{app_id}/delete/app",
        "/api/v1/userapp/{app_id}/start",
        "/api/v1/userapp/{app_id}/stop",
        "/api/v1/userapp/{app_id}/restart",
        "/api/v1/userapp/{app_id}/{app_stage}/recycle-policy",
        "/api/v1/userapp/{app_id}/{app_stage}/logs/sources/query",
        "/api/v1/userapp/{app_id}/{app_stage}/logs/query",
        "/api/v1/userapp/{app_id}/{app_stage}/logs/stream",
        "/api/v1/userapp/{app_id}/{app_stage}/health",
        "/api/v1/userapp/{app_id}/{app_stage}/readiness",
        "/api/v1/userapp/{app_id}/{app_stage}/dbx/readiness",
        "/api/v1/userapp/{app_id}/{app_stage}/stats",
        "/api/v1/userapp/{app_id}/{app_stage}/events",
        "/api/v1/userapp/{app_id}/{app_stage}/upload",
        "/api/v1/userapp/{app_id}/{app_stage}/upload-from-url",
        "/api/v1/userapp/{app_id}/{app_stage}/files",
        "/api/v1/userapp/{app_id}/{app_stage}/files/delete",
        "/api/v1/userapp/{app_id}/{app_stage}/storage",
        "/api/v1/userapp/{app_id}/{app_stage}/storage/clear",
        "/api/v1/userapp/{app_id}/{app_stage}/storage/destroy",
        "/api/v1/userapp/storage/{app_stage}/query",
    ];
}

/// userApp 域路由（挂 rcoder 主 Router）：本地实现入口 + 显式透传清单
/// ＋ `{app_stage}` 门面折叠路由。
///
/// `/api/v1/userapp` 族不再来自 file-server 本地路由——聚合文档时已剔除。
pub fn routes() -> Router<Arc<AppState>> {
    let mut router = Router::new()
        // `{app_stage}` 门面（dev-only 构建链；URI 折叠回容器平铺契约后定向转发：
        // detect/confirm=项目类型探测确认、install-project=模板安装）
        .route(
            "/api/v1/userapp/{app_id}/{app_stage}/projects/detect",
            post(forward::flat_dev_projects_detect),
        )
        .route(
            "/api/v1/userapp/{app_id}/{app_stage}/projects/confirm",
            post(forward::flat_dev_projects_confirm),
        )
        .route(
            "/api/v1/userapp/{app_id}/{app_stage}/install-project",
            post(forward::flat_dev_install_project),
        )
        .route(
            "/api/v1/userapp/workspace",
            post(workspace::create_workspace),
        )
        .route(
            "/api/v1/userapp/db/{app_stage}/reset-password",
            post(db::reset_password),
        )
        .route(
            "/api/v1/userapp/db/{app_stage}/reset-password/recover",
            post(db::recover_password),
        )
        .route(
            "/api/v1/userapp/deploy-pg/recover",
            post(db::recover_deploy_pg),
        )
        .route(
            "/api/v1/userapp/db/{app_stage}/create-database",
            post(db::create_database),
        )
        .route(
            "/api/v1/userapp/db/{app_stage}/schema/export",
            post(db_schema::export_schema),
        )
        .route(
            "/api/v1/userapp/db/schema/diff",
            post(db_schema::diff_schema),
        )
        .route(
            "/api/v1/userapp/db/{app_stage}/schema/apply",
            post(db_schema::apply_schema),
        );
    for path in CONTAINER_PASS_THROUGH_PATHS {
        router = router.route(path, any(forward::forward_userapp));
    }
    router.layer(axum::middleware::from_fn(
        shared_types::userapp_http::envelope_errors,
    ))
}

/// 容器内 file-server 幂等建 workspace 目录（execute-command 等接口的 cwd 前置；
/// create-workspace / chat 开发对话 / db 对齐共用的公共调用）。
///
/// 全新容器的 file-server 有启动窗口（镜像全套 agent_runner+PG+file-server），
/// 连接类失败按 5s/10s/15s 退避重试（HTTP 4xx/5xx 业务错误不重试，直接上抛）。
/// 错误返回面向日志的描述串（调用方各自映射响应类型）。
pub async fn ensure_workspace_via_dev(
    addr: &str,
    app_id: &str,
    credentials: &shared_types::FileServerRequestCredentials,
) -> Result<(), shared_types::AppError> {
    // 五档退避最坏 120s：agent_runner(file-server 60000) 在宿主高负载（多 builder 并发
    // 构建/对话）下启动可超 30s——原三档 30s 上限在 e2e 六场景并行时实测不够
    // （后发容器被先发容器负载拖慢 → 60000 连接失败）。
    // 总预算 150s 封顶：无封顶时五档 sleep(120s)+六次 timeout(最坏 180s)≈300s，
    // 而上游客户端（浏览器/网关 60-120s）必然先超时，服务端剩余退避全部白跑、
    // 还占用 axum 连接与 tokio task。
    const BACKOFF_SECS: [u64; 5] = [5, 10, 15, 30, 60];
    const TOTAL_BUDGET_SECS: u64 = 150;
    let deadline =
        tokio::time::Instant::now() + tokio::time::Duration::from_secs(TOTAL_BUDGET_SECS);
    let mut last_err = shared_types::AppError::with_message(
        shared_types::ERR_RUNTIME_TIMEOUT,
        "Workspace preparation deadline exceeded",
    );
    for (attempt, delay) in std::iter::once(0u64)
        .chain(BACKOFF_SECS.iter().copied())
        .enumerate()
    {
        if attempt > 0 {
            let sleep = std::time::Duration::from_secs(delay);
            if tokio::time::Instant::now() + sleep >= deadline {
                tracing::warn!(
                    "[USERAPP_FORWARD] ensure-workspace budget {TOTAL_BUDGET_SECS}s exhausted, stop retrying: app_id={app_id}"
                );
                break;
            }
            tracing::info!(
                "[USERAPP_FORWARD] ensure-workspace retry {}/5 after {delay}s (dev container starting): app_id={app_id}",
                attempt
            );
            tokio::time::sleep(sleep).await;
        }
        let resp = credentials
            .apply(
                crate::http_client::shared_client()
                    .post(format!("{addr}/api/v1/userapp/ensure-workspace"))
                    .timeout(
                        std::time::Duration::from_secs(30)
                            .min(deadline.saturating_duration_since(tokio::time::Instant::now())),
                    )
                    .json(&serde_json::json!({"app_id": app_id})),
            )
            .send()
            .await;
        match resp {
            Ok(resp) => {
                let status = resp.status();
                let body = resp.json::<serde_json::Value>().await.map_err(|_| {
                    shared_types::AppError::with_message(
                        shared_types::ERR_CONTAINER_EXEC_FAILED,
                        "Workspace preparation returned an invalid response",
                    )
                    .with_error_detail(shared_types::ErrorDetail::new(
                        shared_types::ERR_CONTAINER_EXEC_FAILED,
                        "ensure_workspace_response",
                        format!("HTTP {status}: invalid JSON response"),
                    ))
                })?;
                return workspace_response_result(status, body);
            }
            Err(error) => {
                let code = if error.is_timeout() {
                    shared_types::ERR_RUNTIME_TIMEOUT
                } else {
                    shared_types::ERR_RUNTIME_UNAVAILABLE
                };
                last_err = shared_types::AppError::with_message(
                    code,
                    format!("Workspace preparation request failed: {error}"),
                )
                .with_error_detail(
                    shared_types::ErrorDetail::new(
                        code,
                        "ensure_workspace_transport",
                        error.to_string(),
                    )
                    .with_retryable(true),
                );
            }
        }
    }
    Err(last_err)
}

fn workspace_response_result(
    status: axum::http::StatusCode,
    body: serde_json::Value,
) -> Result<(), shared_types::AppError> {
    if status.is_success() && body.get("success").and_then(serde_json::Value::as_bool) == Some(true)
    {
        return Ok(());
    }
    let code = body
        .get("code")
        .and_then(serde_json::Value::as_str)
        .filter(|code| code.starts_with("ERR_"))
        .unwrap_or(if status == axum::http::StatusCode::SERVICE_UNAVAILABLE {
            shared_types::ERR_RUNTIME_UNAVAILABLE
        } else if status == axum::http::StatusCode::GATEWAY_TIMEOUT {
            shared_types::ERR_RUNTIME_TIMEOUT
        } else {
            shared_types::ERR_CONTAINER_EXEC_FAILED
        });
    let message = body
        .get("message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("Workspace preparation was rejected");
    let detail = body
        .get("error_detail")
        .cloned()
        .and_then(|value| serde_json::from_value::<shared_types::ErrorDetail>(value).ok())
        .unwrap_or_else(|| {
            shared_types::ErrorDetail::new(
                code,
                "ensure_workspace_response",
                format!("HTTP {status}: {message}"),
            )
        });
    let mut error = shared_types::AppError::with_message(code, message).with_error_detail(detail);
    if let Some(operation_id) = body.get("operation_id").and_then(serde_json::Value::as_str) {
        error = error.with_operation_id(operation_id.into());
    }
    if let Some(blocker) = body
        .get("blocker")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
    {
        error = error.with_blocker(blocker);
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::workspace::CreateWorkspaceBody;
    use super::*;

    #[tokio::test]
    async fn ensure_workspace_rejects_http_200_business_failure() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture bind");
        let address = listener.local_addr().expect("fixture addr");
        let router = Router::new().route("/api/v1/userapp/ensure-workspace", post(|| async {
            axum::Json(serde_json::json!({"success": false, "code": "ERR_VALIDATION", "message": "Invalid workspace root"}))
        }));
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.expect("fixture serve");
        });
        let result = ensure_workspace_via_dev(
            &format!("http://{address}"),
            "fixtureapp",
            &shared_types::FileServerRequestCredentials::default(),
        )
        .await;
        server.abort();
        drop(server.await);
        assert!(
            result.is_err(),
            "HTTP 200 success=false must not be reported as workspace ready: {result:?}"
        );
    }
    #[test]
    fn workspace_business_failure_preserves_original_diagnostic_and_operation() {
        let error = workspace_response_result(axum::http::StatusCode::OK, serde_json::json!({
            "success": false, "code": shared_types::ERR_VALIDATION, "message": "Invalid project root",
            "operation_id": "original-workspace", "error_detail": {
                "reason_code": shared_types::ERR_VALIDATION, "stage": "workspace_preflight", "detail": "Missing directory", "hint": "Fix directory", "retryable": false
            }
        })).unwrap_err().into_http_result::<()>("en-US");
        assert_eq!(error.code, shared_types::ERR_VALIDATION);
        assert_eq!(error.operation_id.as_deref(), Some("original-workspace"));
        assert_eq!(error.error_detail.unwrap().stage, "workspace_preflight");
    }

    #[test]
    fn create_workspace_body_is_snake_case() {
        let raw = serde_json::json!({"app_id": "app1"});
        let body: CreateWorkspaceBody = serde_json::from_value(raw).expect("deserialize");
        assert_eq!(body.app_id, "app1");
        // 旧 camel wire 已废弃：未知键被忽略后必填字段缺失即拒
        let legacy = serde_json::json!({"appId": "app1"});
        assert!(serde_json::from_value::<CreateWorkspaceBody>(legacy).is_err());
        // 多余 user_id 按未知值忽略（用户绑定已移除）
        let legacy_user = serde_json::json!({"app_id": "app2", "user_id": "u1"});
        let body: CreateWorkspaceBody =
            serde_json::from_value(legacy_user).expect("unknown fields ignored");
        assert_eq!(body.app_id, "app2");
    }

    #[test]
    fn container_pass_through_paths_are_unique() {
        let unique: std::collections::HashSet<_> = CONTAINER_PASS_THROUGH_PATHS.iter().collect();
        assert_eq!(
            unique.len(),
            CONTAINER_PASS_THROUGH_PATHS.len(),
            "duplicate pass-through path registered"
        );
    }

    /// 启动 panic 回归锚：userapp 域全部 pattern 平铺注册必须成功。此前
    /// `{*rest}` catch-all 与 `{app_id}` 参数段同树时 matchit 直接 panic，
    /// 且该炸点只有起服务才暴露（单测不构建整棵 router）——以同等 pattern
    /// 集合在此固化为快门；今后再往本域引入 catch-all 形态路径即红。
    #[test]
    fn merged_userapp_route_table_builds_without_matchit_conflict() {
        async fn ok() -> &'static str {
            "ok"
        }
        let mut table = Router::<()>::new();
        for path in guard_tables::LOCAL_USERAPP_PATHS
            .iter()
            .chain(guard_tables::APP_MANAGER_PATHS.iter())
            .chain(CONTAINER_PASS_THROUGH_PATHS.iter())
        {
            table = table.route(path, any(ok));
        }
        // 构建即完成 matchit 插入校验，结果无需保留
        drop(table);
    }

    /// 防死链：每条透传路由必须仍存在于容器侧对外文档——容器已删除接口仍在
    /// 此登记的话，请求会一路 404 到容器才暴露，链路不可见。
    #[test]
    fn pass_through_paths_all_exist_in_container_doc() {
        let document = file_server_userapp::document();
        for path in CONTAINER_PASS_THROUGH_PATHS {
            assert!(
                document.paths.paths.contains_key(*path),
                "pass-through path missing in container doc: {path}"
            );
        }
    }

    /// 新接口族（body/query 自定位）防死链：清单路径必须存在于容器侧对外文档。
    #[test]
    fn new_endpoint_paths_exist_in_container_doc() {
        let document = file_server_userapp::document();
        for path in forward::NEW_ENDPOINT_BODY_PATHS
            .iter()
            .chain(forward::NEW_ENDPOINT_QUERY_PATHS.iter())
        {
            assert!(
                document.paths.paths.contains_key(*path),
                "new-endpoint path missing in container doc: {path}"
            );
        }
    }

    /// 新接口族路由可达性：locator 清单必须是透传清单子集——不在
    /// CONTAINER_PASS_THROUGH_PATHS 里登记的路径根本进不了 forward_userapp，
    /// locator 匹配形同虚设（新族接口漏登记即在此报红，而非退回 header 必填）。
    #[test]
    fn new_endpoint_paths_are_pass_through_subset() {
        for path in forward::NEW_ENDPOINT_BODY_PATHS
            .iter()
            .chain(forward::NEW_ENDPOINT_QUERY_PATHS.iter())
        {
            assert!(
                CONTAINER_PASS_THROUGH_PATHS.contains(path),
                "new-endpoint path not in pass-through table (unroutable): {path}"
            );
        }
    }
}

#[cfg(test)]
mod implementation_http_credential_baseline_tests {
    use super::*;
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode},
        routing::post,
    };
    #[tokio::test]
    async fn workspace_call_reaches_target_requiring_configured_credentials() {
        // Explicit configured file-peer credentials: the existing FILE_SERVER_PROXY_TOKEN channel
        // configures the real file peer. The approved fix passes its resolved
        // value explicitly at the internal call boundary. This file peer does
        // not implement RCoder's independent x-api-key control-plane protocol.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new().route("/api/v1/userapp/ensure-workspace", post(|headers: HeaderMap| async move {
            if headers.get("x-proxy-token").and_then(|v| v.to_str().ok()) == Some("fixture-file-token") {
                (StatusCode::OK, Json(serde_json::json!({"success":true})))
            } else {
                (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"success":false,"code":"4010","message":"missing configured credentials"})))
            }
        }));
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let result = ensure_workspace_via_dev(
            &format!("http://{address}"),
            "fixtureapp",
            &shared_types::FileServerRequestCredentials {
                proxy_token: Some("fixture-file-token".into()),
            },
        )
        .await;
        server.abort();
        assert!(
            result.is_ok(),
            "the production workspace request must carry the explicitly configured file token: {result:?}"
        );
    }
}
