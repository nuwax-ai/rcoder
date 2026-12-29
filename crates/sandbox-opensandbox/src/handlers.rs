//! 控制面 handler。wire DTO 与映射在 [`crate::wire`]，请求体的解码与校验在 [`crate::validation`]。
//!
//! 响应的字段名、状态码、错误体与钉版 release-1.2.1 一致；有意不同的地方写在对应的 handler 上。
//! handler 只经门面契约（`shared_types::sandbox` 的窄 trait）接触核心；鉴权在 [`crate::routes`]。
//! 诊断三个接口在 [`crate::diagnostics`]。

use std::collections::BTreeMap;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use shared_types::sandbox::{OpensandboxListQuery, SECURE_ACCESS_HEADER, SandboxPrincipal, codes};
use utoipa::ToSchema;

use crate::error::{
    ErrorBody, Issues, ValidationBody, core_error, error, json_body, not_implemented, unsupported,
};
use crate::routes::OpensandboxDeps;
use crate::validation::{parse_create, parse_metadata_patch, parse_renew};
use crate::wire::{
    CreateResponseWire, CreateSandboxBody, EndpointWire, ListResponseWire, PaginationWire,
    PlatformWire, RenewResponseWire, SandboxWire, metadata_filter, pagination, query_bool,
    query_pairs, rfc3339, sandbox_wire, status_wire,
};

// ---------------------------------------------------------------- handlers

#[utoipa::path(
    post,
    path = "/v1/sandboxes",
    tag = "opensandbox-sandbox",
    operation_id = "opensandbox_create_sandbox",
    params(("OPEN-SANDBOX-API-KEY" = String, Header, description = "平台签发的 API key")),
    request_body = CreateSandboxBody,
    responses(
        (status = 202, description = "创建成功，返回时实例已经 Running。响应头 Location 指向 /v1/sandboxes/{id}", body = CreateResponseWire),
        (status = 400, description = "模板不存在、无法兑现的字段（快照 / 卷 / 网络策略 / 自定义 entrypoint…）、元数据或资源规格不合法，或 timeout 超过模板上限", body = ErrorBody),
        (status = 401, description = "缺少或无效的 API key", body = ErrorBody),
        (status = 403, description = "调度器持续放不下（KUBERNETES::QUOTA_EXCEEDED）", body = ErrorBody),
        (status = 422, description = "请求体不是合法 JSON，或字段不满足 schema（FastAPI 同款的 detail 数组）", body = ValidationBody),
        (status = 500, description = "建 Pod 失败、Pod 启动失败等；内部细节不外泄", body = ErrorBody),
        (status = 501, description = "templateId（fsb 模板）不支持", body = ErrorBody),
        (status = 504, description = "创建预算内没有就绪（KUBERNETES::POD_READY_TIMEOUT）", body = ErrorBody),
    )
)]
/// 上游在实例就绪之后才回 202，这里一样。
pub async fn create_sandbox(
    State(deps): State<OpensandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    body: Bytes,
) -> Response {
    let value = match json_body(&body) {
        Ok(value) => value,
        Err(rejected) => return rejected.into_response(),
    };
    let fields = match parse_create(&value) {
        Ok(fields) => fields,
        Err(rejected) => return rejected.into_response(),
    };
    let echoed_metadata = fields
        .metadata_present
        .then(|| fields.request.metadata.clone());
    match deps.core.control.create(&principal, fields.request).await {
        Ok(view) => {
            let response = CreateResponseWire {
                id: view.id.clone(),
                status: status_wire(&view),
                metadata: echoed_metadata,
                platform: PlatformWire::current(),
                entrypoint: fields.entrypoint,
                expires_at: view.expires_at.map(rfc3339),
                created_at: rfc3339(view.created_at),
            };
            (
                StatusCode::ACCEPTED,
                [(header::LOCATION, format!("/v1/sandboxes/{}", view.id))],
                Json(response),
            )
                .into_response()
        }
        Err(error) => core_error(error),
    }
}

#[utoipa::path(
    get,
    path = "/v1/sandboxes",
    tag = "opensandbox-sandbox",
    operation_id = "opensandbox_list_sandboxes",
    params(
        ("OPEN-SANDBOX-API-KEY" = String, Header, description = "平台签发的 API key"),
        ("state" = Option<String>, Query, description = "按状态过滤，可重复（或）；大小写不敏感"),
        ("metadata" = Option<String>, Query, description = "按元数据过滤（且），形如 team=core&env=prod"),
        ("page" = Option<u32>, Query, description = "页码，从 1 开始"),
        ("pageSize" = Option<u32>, Query, description = "每页条数，1–200，默认 20"),
    ),
    responses(
        (status = 200, description = "当前租户还在的实例，按创建时间倒序", body = ListResponseWire),
        (status = 400, description = "metadata 过滤条件解析不了", body = ErrorBody),
        (status = 401, description = "缺少或无效的 API key", body = ErrorBody),
        (status = 422, description = "分页参数不合法", body = ValidationBody),
    )
)]
/// 只列还没终结的实例；已销毁、已到期的都不在（上游的 workload 删掉之后也是这样）。
pub async fn list_sandboxes(
    State(deps): State<OpensandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    uri: Uri,
) -> Response {
    let pairs = query_pairs(uri.query());
    let mut issues = Issues::default();
    let states = pairs
        .iter()
        .filter(|(name, _)| name == "state")
        .map(|(_, value)| value.clone())
        .collect();
    let page = pagination(&pairs, "page", 1, u32::MAX, &mut issues);
    let page_size = pagination(&pairs, "pageSize", 20, 200, &mut issues);
    let metadata = match metadata_filter(&pairs) {
        Ok(filters) => filters,
        Err(bad) => {
            return error(
                StatusCode::BAD_REQUEST,
                "INVALID_METADATA_FORMAT",
                format!("Invalid metadata format: bad query field: '{bad}'"),
            );
        }
    };
    if !issues.is_empty() {
        return issues.into_response();
    }
    match deps
        .core
        .control
        .list(
            &principal,
            OpensandboxListQuery {
                states,
                metadata,
                page,
                page_size,
            },
        )
        .await
    {
        Ok(page) => Json(ListResponseWire {
            items: page.items.iter().map(sandbox_wire).collect(),
            pagination: PaginationWire {
                page: page.page,
                page_size: page.page_size,
                total_items: page.total_items,
                total_pages: page.total_pages,
                has_next_page: page.has_next_page,
            },
        })
        .into_response(),
        Err(error) => core_error(error),
    }
}

#[utoipa::path(
    get,
    path = "/v1/sandboxes/{sandbox_id}",
    tag = "opensandbox-sandbox",
    operation_id = "opensandbox_get_sandbox",
    params(
        ("sandbox_id" = String, Path, description = "沙箱 id"),
        ("OPEN-SANDBOX-API-KEY" = String, Header, description = "平台签发的 API key"),
    ),
    responses(
        (status = 200, description = "沙箱详情", body = SandboxWire),
        (status = 401, description = "缺少或无效的 API key", body = ErrorBody),
        (status = 404, description = "沙箱不存在、已终结，或不属于当前 key 的租户", body = ErrorBody),
    )
)]
/// 已终结的实例按不存在回（上游的 workload 删掉之后同样 404）。
pub async fn get_sandbox(
    State(deps): State<OpensandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    Path(sandbox_id): Path<String>,
) -> Response {
    match deps.core.control.get(&principal, &sandbox_id).await {
        Ok(view) => Json(sandbox_wire(&view)).into_response(),
        Err(error) => core_error(error),
    }
}

#[utoipa::path(
    delete,
    path = "/v1/sandboxes/{sandbox_id}",
    tag = "opensandbox-sandbox",
    operation_id = "opensandbox_kill_sandbox",
    params(
        ("sandbox_id" = String, Path, description = "沙箱 id"),
        ("OPEN-SANDBOX-API-KEY" = String, Header, description = "平台签发的 API key"),
    ),
    responses(
        (status = 204, description = "销毁已受理：代理凭据此刻已失效，Pod 随后删除"),
        (status = 401, description = "缺少或无效的 API key", body = ErrorBody),
        (status = 404, description = "沙箱不存在或已终结；重复销毁回 404（上游同样不是幂等的）", body = ErrorBody),
        (status = 409, description = "实例正在变更状态，稍后重试", body = ErrorBody),
    )
)]
pub async fn kill_sandbox(
    State(deps): State<OpensandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    Path(sandbox_id): Path<String>,
) -> Response {
    match deps.core.control.kill(&principal, &sandbox_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => core_error(error),
    }
}

#[utoipa::path(
    post,
    path = "/v1/sandboxes/{sandbox_id}/renew-expiration",
    tag = "opensandbox-sandbox",
    operation_id = "opensandbox_renew_expiration",
    params(
        ("sandbox_id" = String, Path, description = "沙箱 id"),
        ("OPEN-SANDBOX-API-KEY" = String, Header, description = "平台签发的 API key"),
    ),
    request_body = RenewRequestBody,
    responses(
        (status = 200, description = "新的到期时刻", body = RenewResponseWire),
        (status = 400, description = "时刻不在将来，或越过实例的 hard deadline（创建时刻 + 模板存活上限）", body = ErrorBody),
        (status = 401, description = "缺少或无效的 API key", body = ErrorBody),
        (status = 404, description = "沙箱不存在或已终结", body = ErrorBody),
        (status = 409, description = "实例不在 Running", body = ErrorBody),
        (status = 422, description = "请求体不合法（多了字段、缺 expiresAt、不是时间）", body = ValidationBody),
    )
)]
/// 与上游的一处不同：到期时刻不能越过实例的 hard deadline。上游没有这个上限；
/// 这里代理凭据的有效期取的就是它。
pub async fn renew_expiration(
    State(deps): State<OpensandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    Path(sandbox_id): Path<String>,
    body: Bytes,
) -> Response {
    let value = match json_body(&body) {
        Ok(value) => value,
        Err(rejected) => return rejected.into_response(),
    };
    let expires_at = match parse_renew(&value) {
        Ok(at) => at,
        Err(rejected) => return rejected.into_response(),
    };
    match deps
        .core
        .control
        .renew_expiration(&principal, &sandbox_id, expires_at)
        .await
    {
        Ok(effective) => Json(RenewResponseWire {
            expires_at: rfc3339(effective),
        })
        .into_response(),
        Err(error) => core_error(error),
    }
}

#[utoipa::path(
    patch,
    path = "/v1/sandboxes/{sandbox_id}/metadata",
    tag = "opensandbox-sandbox",
    operation_id = "opensandbox_patch_metadata",
    params(
        ("sandbox_id" = String, Path, description = "沙箱 id"),
        ("OPEN-SANDBOX-API-KEY" = String, Header, description = "平台签发的 API key"),
    ),
    request_body = std::collections::BTreeMap<String, Option<String>>,
    responses(
        (status = 200, description = "合并之后的沙箱", body = SandboxWire),
        (status = 400, description = "键在保留前缀之下（值为 null 也要拒），或要写入的键值不满足 Kubernetes label 规则", body = ErrorBody),
        (status = 401, description = "缺少或无效的 API key", body = ErrorBody),
        (status = 404, description = "沙箱不存在、已终结，或不属于当前 key 的租户", body = ErrorBody),
        (status = 409, description = "实例不在 Running（创建中、撤销中），或并发写一直抢不到；稍后重试", body = ErrorBody),
        (status = 422, description = "请求体不是 JSON 对象，或值不是字符串 / null", body = ValidationBody),
    )
)]
/// RFC 7396 合并：非 null 增加 / 覆盖，null 删除（键不存在时静默），缺省不动。
///
/// 与上游的两处不同：只对 Running 的实例生效（上游不看状态）；并发写有 CAS 保护，
/// 不会像上游的 K8s 后端那样把另一个 PATCH 刚改的值盖回去。
pub async fn patch_metadata(
    State(deps): State<OpensandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    Path(sandbox_id): Path<String>,
    body: Bytes,
) -> Response {
    let value = match json_body(&body) {
        Ok(value) => value,
        Err(rejected) => return rejected.into_response(),
    };
    let patch = match parse_metadata_patch(&value) {
        Ok(patch) => patch,
        Err(rejected) => return rejected.into_response(),
    };
    match deps
        .core
        .control
        .patch_metadata(&principal, &sandbox_id, &patch)
        .await
    {
        Ok(view) => Json(sandbox_wire(&view)).into_response(),
        Err(error) => core_error(error),
    }
}

/// renew-expiration 的请求体。
#[derive(Debug, serde::Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RenewRequestBody {
    /// 新的到期时刻，RFC3339（任意时区偏移）；必须是将来。
    pub expires_at: String,
}

#[utoipa::path(
    get,
    path = "/v1/sandboxes/{sandbox_id}/endpoints/{port}",
    tag = "opensandbox-sandbox",
    operation_id = "opensandbox_get_endpoint",
    params(
        ("sandbox_id" = String, Path, description = "沙箱 id"),
        ("port" = i32, Path, description = "沙箱内端口"),
        ("OPEN-SANDBOX-API-KEY" = String, Header, description = "平台签发的 API key"),
        ("use_server_proxy" = Option<bool>, Query, description = "只能省略或为 false；true 回 400"),
        ("expires" = Option<i64>, Query, description = "不支持签名端点：带了回 400"),
    ),
    responses(
        (status = 200, description = "访问端点与必须带的头", body = EndpointWire),
        (status = 400, description = "端口不在 1–65535、不是本平台开放的端口，或带了不支持的参数", body = ErrorBody),
        (status = 401, description = "缺少或无效的 API key", body = ErrorBody),
        (status = 404, description = "沙箱不存在或已终结", body = ErrorBody),
        (status = 409, description = "实例不在 Running", body = ErrorBody),
    )
)]
pub async fn get_endpoint(
    State(deps): State<OpensandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    Path((sandbox_id, port)): Path<(String, String)>,
    uri: Uri,
) -> Response {
    let mut issues = Issues::default();
    let Ok(port) = port.parse::<i64>() else {
        issues.push_typed(
            &["path", "port"],
            "int_parsing",
            "Input should be a valid integer, unable to parse string as an integer",
        );
        return issues.into_response();
    };
    let pairs = query_pairs(uri.query());
    let mut use_server_proxy = false;
    let mut signed = false;
    for (name, value) in &pairs {
        match name.as_str() {
            "use_server_proxy" => {
                use_server_proxy = query_bool(value, name, &mut issues) == Some(true)
            }
            "expires" => {
                if value.parse::<i64>().is_err() {
                    issues.push_typed(
                        &["query", name],
                        "int_parsing",
                        "Input should be a valid integer, unable to parse input as an integer",
                    );
                } else {
                    signed = true;
                }
            }
            _ => {}
        }
    }
    if !issues.is_empty() {
        return issues.into_response();
    }
    if use_server_proxy && signed {
        return error(
            StatusCode::BAD_REQUEST,
            codes::INVALID_PARAMETER,
            "use_server_proxy cannot be combined with expires; signed endpoints require the gateway route.",
        );
    }
    // 上游的通用校验器把这两个码写死成 DOCKER:: 前缀，K8s 后端也一样。
    if !(1..=65535).contains(&port) {
        return error(
            StatusCode::BAD_REQUEST,
            codes::INVALID_PORT,
            "Port must be between 1 and 65535.",
        );
    }
    if use_server_proxy {
        return unsupported("use_server_proxy");
    }
    if signed {
        return unsupported("signed endpoints (expires)");
    }
    match deps
        .core
        .control
        .endpoint(&principal, &sandbox_id, port as u16)
        .await
    {
        Ok(endpoint) => Json(EndpointWire {
            endpoint: endpoint.endpoint,
            headers: BTreeMap::from([(SECURE_ACCESS_HEADER.to_string(), endpoint.credential)]),
        })
        .into_response(),
        Err(error) => core_error(error),
    }
}

#[utoipa::path(
    post,
    path = "/v1/metrics/events",
    tag = "opensandbox-sandbox",
    operation_id = "opensandbox_metrics_events",
    params(("OPEN-SANDBOX-API-KEY" = String, Header, description = "平台签发的 API key")),
    responses(
        (status = 204, description = "已受理。事件不落库，请求体也不校验"),
        (status = 401, description = "缺少或无效的 API key", body = ErrorBody),
    )
)]
/// SDK 创建沙箱后会自发上报一条生命周期事件。上游回 204；这里同样 204，但不解析请求体。
pub async fn metrics_events() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

/// 其余路径：`/v1` 之下的一律是不支持的能力（鉴权之后回 400，模板一族回 501），别处 404。
pub async fn not_supported(request: axum::extract::Request) -> Response {
    let path = request.uri().path();
    if path == "/v1/templates" || path.starts_with("/v1/templates/") {
        return not_implemented("templates");
    }
    if path == "/v1" || path.starts_with("/v1/") {
        return unsupported(format!("{} {path}", request.method()));
    }
    error(StatusCode::NOT_FOUND, codes::NOT_FOUND, "Not Found")
}
