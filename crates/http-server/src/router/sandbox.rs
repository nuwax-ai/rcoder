//! E2B 兼容门面路由（feature `kubernetes`）。
//!
//! 独立鉴权链：控制面用 e2b API key（`X-API-Key` → PG 哈希校验），
//! 不与 rcoder 服务级 key 混用——对应路径已在 ApiKeyValidator 前缀豁免。
//! 数据面不在此路由：请求带 `E2b-Sandbox-Id` 头时由最外层守卫
//! （middleware/sandbox_guard）短路进流式代理，路径与 rcoder 自有路由
//! 天然解耦（/health、/files 同名冲突即由此消解）。
use std::sync::Arc;

use axum::Router;

use shared_types::sandbox::{SandboxControl, SandboxDataPlane, SandboxE2b, SandboxVolumes};

#[cfg(feature = "kubernetes")]
use axum::Json;
#[cfg(feature = "kubernetes")]
use axum::extract::State;
#[cfg(feature = "kubernetes")]
use axum::http::{Request, StatusCode};
#[cfg(feature = "kubernetes")]
use axum::middleware::Next;
#[cfg(feature = "kubernetes")]
use axum::response::{IntoResponse, Response};
#[cfg(feature = "kubernetes")]
use axum::routing::{delete, get, post, put};

#[cfg(feature = "kubernetes")]
use crate::handler::sandbox as sbx_handler;

/// 门面依赖的核心能力，装配时成组注入：同一个实现同时提供四类操作。
/// 门面只经这组 trait 对象接触核心，不持有具体的管理器类型。
#[derive(Clone)]
pub struct SandboxCore {
    pub control: Arc<dyn SandboxControl>,
    pub e2b: Arc<dyn SandboxE2b>,
    pub volumes: Arc<dyn SandboxVolumes>,
    pub data_plane: Arc<dyn SandboxDataPlane>,
}

impl SandboxCore {
    pub fn new<T>(core: Arc<T>) -> Self
    where
        T: SandboxControl + SandboxE2b + SandboxVolumes + SandboxDataPlane + 'static,
    {
        let control: Arc<dyn SandboxControl> = core.clone();
        let e2b: Arc<dyn SandboxE2b> = core.clone();
        let volumes: Arc<dyn SandboxVolumes> = core.clone();
        let data_plane: Arc<dyn SandboxDataPlane> = core;
        Self {
            control,
            e2b,
            volumes,
            data_plane,
        }
    }
}

/// 门面依赖容器（http-server 侧的注入边界；kubernetes feature 关闭时恒为空）。
#[derive(Clone, Default)]
pub struct SandboxDeps {
    /// `None` = e2b_sandbox.enabled=false。字段随 kubernetes feature 编译：
    /// 该 feature 关闭时没有任何取用点。
    #[cfg(feature = "kubernetes")]
    core: Option<SandboxCore>,
    /// 数据面端口白名单（M1.5）；空 = 不放行任何端口。
    pub allowed_ports: Vec<i32>,
    /// create / get / connect 响应里的 domain 字段。
    pub public_domain: String,
}

impl SandboxDeps {
    #[cfg(feature = "kubernetes")]
    pub fn new(core: SandboxCore, allowed_ports: Vec<i32>, public_domain: String) -> Self {
        Self {
            core: Some(core),
            allowed_ports,
            public_domain,
        }
    }

    // 取用点只存在于随 kubernetes feature 一起编译的门面代码里，故同门控。
    #[cfg(feature = "kubernetes")]
    pub(crate) fn control(&self) -> Option<Arc<dyn SandboxControl>> {
        self.core.as_ref().map(|core| core.control.clone())
    }
    #[cfg(feature = "kubernetes")]
    pub(crate) fn e2b(&self) -> Option<Arc<dyn SandboxE2b>> {
        self.core.as_ref().map(|core| core.e2b.clone())
    }
    #[cfg(feature = "kubernetes")]
    pub(crate) fn volumes(&self) -> Option<Arc<dyn SandboxVolumes>> {
        self.core.as_ref().map(|core| core.volumes.clone())
    }
    #[cfg(feature = "kubernetes")]
    pub(crate) fn data_plane(&self) -> Option<Arc<dyn SandboxDataPlane>> {
        self.core.as_ref().map(|core| core.data_plane.clone())
    }
}

/// 控制面 e2b key 鉴权中间件：校验通过注入 `Extension<SandboxPrincipal>`。
#[cfg(feature = "kubernetes")]
pub(crate) async fn e2b_auth(
    State(deps): State<SandboxDeps>,
    mut request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let locale = crate::handler::utils::locale::get_locale_from_headers(request.headers());
    let unauthorized = |code: &str| {
        let message = shared_types::error_codes::get_error_message(code, locale);
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "code": 401, "message": message })),
        )
            .into_response()
    };
    let Some(control) = deps.control() else {
        return unauthorized(shared_types::error_codes::ERR_E2B_NOT_ENABLED);
    };
    let key = request
        .headers()
        .get("X-API-Key")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if key.is_empty() {
        return unauthorized(shared_types::error_codes::ERR_E2B_API_KEY_MISSING);
    }
    match control.authenticate(key).await {
        Ok(principal) => {
            request.extensions_mut().insert(principal);
            next.run(request).await
        }
        Err(_) => unauthorized(shared_types::error_codes::ERR_E2B_API_KEY_INVALID),
    }
}

#[cfg(feature = "kubernetes")]
pub fn sandbox_routes(deps: SandboxDeps) -> Router {
    Router::new()
        .route("/sandboxes", post(sbx_handler::create_sandbox))
        .route("/v2/sandboxes", post(sbx_handler::create_sandbox))
        .route("/v2/sandboxes", get(sbx_handler::list_sandboxes))
        .route("/sandboxes/{sandbox_id}", get(sbx_handler::get_sandbox))
        .route("/sandboxes/{sandbox_id}", delete(sbx_handler::kill_sandbox))
        .route(
            "/sandboxes/{sandbox_id}/timeout",
            post(sbx_handler::set_timeout),
        )
        .route(
            "/sandboxes/{sandbox_id}/connect",
            post(sbx_handler::connect_sandbox),
        )
        .route(
            "/v2/sandboxes/{sandbox_id}/connect",
            post(sbx_handler::connect_sandbox),
        )
        .route("/templates", get(sbx_handler::list_templates))
        .route("/volumes", post(sbx_handler::create_volume))
        .route("/volumes", get(sbx_handler::list_volumes))
        .route("/volumes/{volume_id}", delete(sbx_handler::delete_volume))
        .route(
            "/sandboxes/{sandbox_id}/pause",
            post(sbx_handler::not_supported),
        )
        .route(
            "/sandboxes/{sandbox_id}/resume",
            post(sbx_handler::not_supported),
        )
        .route(
            "/sandboxes/{sandbox_id}/snapshots",
            post(sbx_handler::not_supported),
        )
        .route(
            "/sandboxes/{sandbox_id}/metrics",
            get(sbx_handler::not_supported),
        )
        .route(
            "/sandboxes/{sandbox_id}/network",
            put(sbx_handler::not_supported),
        )
        .layer(axum::middleware::from_fn_with_state(deps.clone(), e2b_auth))
        .with_state(deps)
}

#[cfg(not(feature = "kubernetes"))]
pub fn sandbox_routes(_deps: SandboxDeps) -> Router {
    Router::new()
}
