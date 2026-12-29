//! OpenSandbox 门面的控制面路由与依赖容器。
//!
//! 独立鉴权链：`OPEN-SANDBOX-API-KEY` → 核心按摘要查 key、映射到租户。数据面不在这棵
//! 路由树里：`/sandboxes/{id}/port/{port}/…` 由最外层的守卫（[`crate::data_plane_guard`]）
//! 授权后转发。
//!
//! 这棵路由树挂在 OpenSandbox 的专用监听上，不与 rcoder 主服务共用端口。

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use shared_types::sandbox::{API_KEY_HEADER, OpensandboxControl, OpensandboxDataPlane, codes};
use utoipa::ToSchema;

use crate::diagnostics as diag;
use crate::error::{core_error, error};
use crate::handlers as osb;

/// 门面依赖的核心能力，装配时成组注入：同一个实现同时提供两类操作。
#[derive(Clone)]
pub struct OpensandboxCore {
    pub control: Arc<dyn OpensandboxControl>,
    pub data_plane: Arc<dyn OpensandboxDataPlane>,
}

impl OpensandboxCore {
    pub fn new<T>(core: Arc<T>) -> Self
    where
        T: OpensandboxControl + OpensandboxDataPlane + 'static,
    {
        let control: Arc<dyn OpensandboxControl> = core.clone();
        let data_plane: Arc<dyn OpensandboxDataPlane> = core;
        Self {
            control,
            data_plane,
        }
    }
}

/// 门面依赖容器（宿主侧的注入边界）。
#[derive(Clone)]
pub struct OpensandboxDeps {
    pub core: OpensandboxCore,
}

impl OpensandboxDeps {
    pub fn new(core: OpensandboxCore) -> Self {
        Self { core }
    }
}

/// 控制面 API key 鉴权：头缺失与 key 无效是两个不同的错误码（上游同款文案）。
async fn api_key_auth(
    State(deps): State<OpensandboxDeps>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(api_key) = request
        .headers()
        .get(API_KEY_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
    else {
        return error(
            StatusCode::UNAUTHORIZED,
            codes::MISSING_API_KEY,
            format!(
                "Authentication credentials are missing. Provide API key via {API_KEY_HEADER} header."
            ),
        );
    };
    match deps.core.control.authenticate(api_key).await {
        Ok(principal) => {
            request.extensions_mut().insert(principal);
            next.run(request).await
        }
        Err(error) => core_error(error),
    }
}

const X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");

/// 调用方带了 `X-Request-ID` 就原样带回：SDK 会把它放进异常里，出问题时好对日志。
async fn echo_request_id(request: Request, next: Next) -> Response {
    let request_id = request
        .headers()
        .get(X_REQUEST_ID)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let mut response = next.run(request).await;
    if let Some(request_id) = request_id
        && let Ok(value) = HeaderValue::from_str(&request_id)
    {
        response.headers_mut().insert(X_REQUEST_ID, value);
    }
    response
}

/// 这些路由的 OpenAPI 文档（JSON）。上游的 `/openapi.json` 与 `/health` 一样免鉴权。
async fn openapi_document() -> Response {
    Json(crate::openapi::document()).into_response()
}

/// 上游 `/health` 的应答。
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct HealthWire {
    /// 恒为 `healthy`：进程在应答就算活着，不检查核心与集群。
    pub status: &'static str,
}

#[utoipa::path(
    get,
    path = "/health",
    tag = "opensandbox-sandbox",
    operation_id = "opensandbox_health",
    responses((status = 200, description = "进程在应答。不检查核心与集群，不代表能建出沙箱。", body = HealthWire)),
)]
/// 存活探针，与上游同款：不做任何检查。
pub async fn health() -> Json<HealthWire> {
    Json(HealthWire { status: "healthy" })
}

/// 控制面路由：`/v1/…` 全部挂在同一鉴权中间件之后，其余路径落到 `not_supported`；
/// `/openapi.json` 与 `/health` 在鉴权之外。
pub fn routes(deps: OpensandboxDeps) -> Router {
    let control = Router::new()
        .route(
            "/v1/sandboxes",
            post(osb::create_sandbox).get(osb::list_sandboxes),
        )
        .route(
            "/v1/sandboxes/{sandbox_id}",
            get(osb::get_sandbox).delete(osb::kill_sandbox),
        )
        .route(
            "/v1/sandboxes/{sandbox_id}/renew-expiration",
            post(osb::renew_expiration),
        )
        .route(
            "/v1/sandboxes/{sandbox_id}/endpoints/{port}",
            get(osb::get_endpoint),
        )
        .route("/v1/metrics/events", post(osb::metrics_events))
        .route(
            "/v1/sandboxes/{sandbox_id}/metadata",
            patch(osb::patch_metadata),
        )
        .route(
            "/v1/sandboxes/{sandbox_id}/diagnostics/context",
            get(diag::context),
        )
        .route(
            "/v1/sandboxes/{sandbox_id}/diagnostics/logs",
            get(diag::logs),
        )
        .route(
            "/v1/sandboxes/{sandbox_id}/diagnostics/events",
            get(diag::events),
        )
        .fallback(osb::not_supported)
        .layer(axum::middleware::from_fn(echo_request_id))
        .layer(axum::middleware::from_fn_with_state(
            deps.clone(),
            api_key_auth,
        ))
        .with_state(deps);
    Router::new()
        .route("/openapi.json", get(openapi_document))
        .route("/health", get(health))
        .merge(control)
}
