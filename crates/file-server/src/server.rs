//! 可嵌入的 file-server 组装与服务入口。

use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Router;
use axum::extract::{DefaultBodyLimit, Request};
use axum::http::HeaderValue;
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Response};
use tower_http::trace::TraceLayer;

use crate::error::{AppError, REQUEST_ID, generate_request_id};
use crate::{
    AppState, BuildManager, Config, DevServerManager, LocalWorkspaceResolver, LogCacheManager,
    SkillDownloader, WorkspaceResolver,
};

pub struct FileServerBuilder {
    config: Config,
    resolver: Option<Arc<dyn WorkspaceResolver>>,
    dev_server: Option<Arc<DevServerManager>>,
    preview: Option<Arc<dyn shared_types::PreviewCoordination>>,
}

impl FileServerBuilder {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            resolver: None,
            dev_server: None,
            preview: None,
        }
    }

    pub fn with_workspace_resolver(mut self, resolver: Arc<dyn WorkspaceResolver>) -> Self {
        self.resolver = Some(resolver);
        self
    }

    /// 外部注入 DevServerManager（预览协调装配用：协调器执行器需先持本管理器，
    /// 再随协调器一同回注 AppState——打破「协调器↔DevServerManager」构造环）。
    pub fn with_dev_server(mut self, dev_server: Arc<DevServerManager>) -> Self {
        self.dev_server = Some(dev_server);
        self
    }

    /// 注入预览协调器（None/不调=现状本机行为）。
    pub fn with_preview_coordination(
        mut self,
        preview: Option<Arc<dyn shared_types::PreviewCoordination>>,
    ) -> Self {
        self.preview = preview;
        self
    }

    pub fn build(self) -> Result<FileServer> {
        self.config
            .validate()
            .context("validate file-server config")?;
        let config = Arc::new(self.config);
        let resolver = self.resolver.unwrap_or_else(|| {
            // 默认 resolver 保留配置根目录，但尊重容器注入的单用户卷视角：
            // `RCODER_AGENT_BOUND_USER_ID` 非空（RBD 独占卷形态的 agent 容器）
            // 必须走 {root}/{cid} 单层布局 + 归属校验——否则共享双层布局会把
            // 读写分裂到第二棵目录树（下载 404 / 更新写错位置，复审 P1）。
            // rcoder 主进程不设该 env，行为保持共享双层布局不变。
            let bound_user = shared_types::agent_bound_user_id();
            match bound_user {
                Some(bound_user) => Arc::new(LocalWorkspaceResolver::new_single_user(
                    config.project_source_dir.clone(),
                    config.computer_workspace_dir.clone(),
                    bound_user,
                )),
                None => Arc::new(LocalWorkspaceResolver::new(
                    config.project_source_dir.clone(),
                    config.computer_workspace_dir.clone(),
                )),
            }
        });
        let skill_downloader = Arc::new(
            SkillDownloader::new(&config)
                .map_err(|error| anyhow::anyhow!("initialize secure skill downloader: {error}"))?,
        );
        let state = AppState {
            resolver,
            dev_server: self
                .dev_server
                .unwrap_or_else(|| Arc::new(DevServerManager::new(config.clone()))),
            build_manager: Arc::new(BuildManager::new(config.max_build_concurrency)),
            log_cache: Arc::new(LogCacheManager::new(&config)),
            skill_downloader,
            preview: self.preview,
            config,
            started_at: std::time::Instant::now(),
        };
        Ok(FileServer { state })
    }
}

#[derive(Clone)]
pub struct FileServer {
    state: AppState,
}

impl FileServer {
    pub fn builder(config: Config) -> FileServerBuilder {
        FileServerBuilder::new(config)
    }

    pub fn config(&self) -> &Config {
        &self.state.config
    }

    pub fn dev_server_manager(&self) -> Arc<DevServerManager> {
        self.state.dev_server.clone()
    }

    /// 共享状态句柄（file-server-userapp 组装 full/container Router 用：
    /// 其 UserAppState 持本 state 的 Arc 引用共享单例设施）。
    pub fn state(&self) -> AppState {
        self.state.clone()
    }

    pub fn router(&self) -> Result<Router> {
        let (api_router, openapi) = crate::routes::api_router().split_for_parts();
        let routed = api_router
            .merge(crate::openapi::swagger_ui(openapi))
            .fallback(not_found);
        // userApp 分流标记（X-Service-Type=userapp → task-local；computer 域
        // workspace 定位据此切开发卷）——容器内主场景层，含于公共栈
        Ok(apply_common_layers(routed, self.body_limits()?).with_state(self.state.clone()))
    }

    /// 合并进 rcoder 主服务用的基础路由（[`crate::routes::api_router_base`]）。
    ///
    /// 与 [`Self::router`] 的差异：不含 swagger UI、不设 fallback（axum 不允许
    /// 双 fallback merge 进主 Router）、不含 `/`、`/health`、`/api/v1/userapp`
    /// （排除原因见 `routes::api_router_base` 文档）。中间件层（body limit/
    /// request_id/locale/请求日志/TraceLayer）随子路由生效于本子树。
    /// agent-runner 开发容器内嵌形态（[`crate::routes::api_router_container`]）：
    /// 全量业务路由**含 `/api/v1/userapp`**（容器是 userApp 域本地实现的宿主），
    /// 不含 swagger/fallback/`/`/`/health`（与宿主 agent_runner 冲突）。
    /// 中间件栈与 [`Self::router_base`] 一致（含 scope_service_context——容器内
    /// X-Service-Type 切开发卷的主场景层）。
    pub fn router_container(&self) -> Result<Router> {
        let (api_router, _openapi) = crate::routes::api_router_container().split_for_parts();
        Ok(apply_common_layers(api_router, self.body_limits()?).with_state(self.state.clone()))
    }

    pub fn router_base(&self) -> Result<Router> {
        let (api_router, _openapi) = crate::routes::api_router_base().split_for_parts();
        // userApp 分流标记含于公共栈（防御性）：内嵌模式下带 X-Service-Type
        // 的请求按约定被 rcoder 拦截层短路，不会进入本地 handler——但这是
        // 跨 crate 的隐式顺序约定，无编译器保证；带上此层后即使约定被打破，
        // 分流也只是 no-op（is_userapp_request 恒 false）而非行为漂移。
        Ok(apply_common_layers(api_router, self.body_limits()?).with_state(self.state.clone()))
    }

    /// 本次配置对应的两种请求体上限（见 [`BodyLimits`]）。
    pub fn body_limits(&self) -> Result<BodyLimits> {
        let config = &self.state.config;
        Ok(BodyLimits {
            in_memory: usize::try_from(config.in_memory_body_max_bytes())
                .context("in-memory request body limit exceeds platform usize")?,
            multipart: usize::try_from(config.request_body_max_bytes)
                .context("REQUEST_BODY_MAX_BYTES exceeds platform usize")?,
        })
    }

    // serve/serve_with_shutdown 已随独立 bin 删除（npm 分发统一走
    // file-server-proxy 的全量组装形态，见 file_server_userapp::full_router）。
}

/// 两种请求体上限，按处理器是否缓冲请求体分档（见 [`apply_common_layers`]）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BodyLimits {
    /// 需要整体读进内存的请求体：`Json` 等提取器。
    pub in_memory: usize,
    /// 流式落盘的 multipart 上传请求体。
    pub multipart: usize,
}

/// 公共中间件栈（body limit → request_id → locale → userApp 分流标记 → 绑定目录
/// → 请求日志 → TraceLayer；后添加的层在最外层）。
///
/// `router()`/`router_container()`/`router_base()` 三形态与 file-server-userapp
/// 组装的 userapp 子树共用本函数——**单一事实源**，中间件演进只改这里。
/// 泛型于 state 类型（from_fn 中间件不依赖 state），调用方各自 `with_state`。
/// `scope_service_context` / `scope_workspace_path` 对 userapp 子树是 no-op
/// （其 handler 不读这两个 task-local），包含无行为差异。
pub fn apply_common_layers<S: Clone + Send + Sync + 'static>(
    router: Router<S>,
    limits: BodyLimits,
) -> Router<S> {
    router
        .layer(from_fn(move |req, next| {
            body_limit_by_content_type(req, next, limits)
        }))
        .layer(from_fn(request_id_layer))
        .layer(from_fn(locale_layer))
        .layer(from_fn(crate::extract::scope_service_context))
        .layer(from_fn(crate::extract::scope_workspace_path))
        .layer(from_fn(request_log_layer))
        .layer(
            TraceLayer::new_for_http().make_span_with(|req: &axum::http::Request<_>| {
                tracing::info_span!(
                    target: "file_server::http",
                    "http_request",
                    method = %req.method(),
                    uri = %req.uri(),
                )
            }),
        )
}

/// 请求体上限按内容类型分两档（取值见 [`BodyLimits`]）：
/// - `multipart/form-data`（上传接口）：处理器经 [`crate::ops::multipart::file_field`]
///   逐块写临时文件，请求体不进内存，用 `multipart`；
/// - 其余：`Json` 等提取器先把整个请求体读进内存，用 `in_memory`。
///
/// `Json` 提取器遇到非 JSON 内容类型会直接拒绝、不读请求体，所以带 multipart
/// 内容类型的请求到不了 JSON 接口的缓冲路径。新增把 multipart 字段整体留在
/// 内存里的处理器时，不能沿用这条规则。
async fn body_limit_by_content_type(mut req: Request, next: Next, limits: BodyLimits) -> Response {
    let multipart = req
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media_type| {
            media_type
                .trim()
                .eq_ignore_ascii_case("multipart/form-data")
        });
    let limit = if multipart {
        limits.multipart
    } else {
        limits.in_memory
    };
    DefaultBodyLimit::max(limit).apply(&mut req);
    next.run(req).await
}

async fn request_id_layer(req: Request, next: Next) -> Response {
    let id = generate_request_id();
    let response = REQUEST_ID.scope(id.clone(), next.run(req)).await;
    let mut response = response;
    if let Ok(value) = HeaderValue::from_str(&id) {
        response.headers_mut().insert("x-request-id", value);
    }
    response
}

/// 解析 `Accept-Language` 头 → 注入请求级 locale task-local, 供 AppError i18n 翻译。
/// 放在最外层 (在 request_id_layer 之外), 确保所有错误响应都能拿到 locale。
async fn locale_layer(req: Request, next: Next) -> Response {
    let accept_lang = req
        .headers()
        .get("accept-language")
        .and_then(|v| v.to_str().ok());
    let locale = shared_types::parse_accept_language(accept_lang);
    shared_types::scope_request_locale(locale, next.run(req)).await
}

/// 请求日志中间件: 记录每个请求的 method/uri/status/latency。
/// 用 `file_server` target 确保写入文件日志 (file_layer 只收集 file_server target)。
/// X-Service-Type / X-App-Id: userApp 分流 header（反代/Java 注入），排障关键信息。
async fn request_log_layer(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let uri = req.uri().to_string();
    let service_type = header_str(&req, "x-service-type");
    let app_id = header_str(&req, "x-app-id");
    let start = std::time::Instant::now();
    let response = next.run(req).await;
    tracing::info!(
        method = %method,
        uri = %uri,
        service_type = service_type.as_deref(),
        app_id = app_id.as_deref(),
        status = response.status().as_u16(),
        latency_ms = start.elapsed().as_millis(),
        "request completed"
    );
    response
}

fn header_str(req: &Request, name: &str) -> Option<String> {
    req.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

async fn not_found(req: Request) -> Response {
    AppError::resource(format!("Path not found: {}", req.uri().path())).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_builder_exposes_router_without_process_globals() {
        let server = FileServer::builder(Config::default())
            .build()
            .expect("build embedded file-server");
        let _router = server.router().expect("build embedded router");
    }
}

#[cfg(test)]
mod body_limit_tests;
