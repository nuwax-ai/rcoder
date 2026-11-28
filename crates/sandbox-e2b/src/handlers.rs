//! E2B 兼容沙箱门面的控制面 handler 与 wire DTO。
//!
//! wire DTO 的字段名与 E2B SDK 期望严格一致（camelCase + ID 大写，如
//! `sandboxID/envdVersion`）；鉴权由 [`crate::routes`] 的 e2b key 中间件
//! 完成（`Extension<SandboxPrincipal>`），数据面在 [`crate::guard`]。
//! handler 只经门面契约（`shared_types::sandbox` 的窄 trait）接触核心。
use axum::Extension;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use shared_types::request_locale::from_headers;
use shared_types::sandbox::{SandboxApiError, SandboxInstanceState, SandboxPrincipal, SandboxView};
use utoipa::ToSchema;

use crate::routes::SandboxDeps;

fn wire_error(error: SandboxApiError, locale: &str) -> Response {
    let status = match &error {
        SandboxApiError::Unauthorized => StatusCode::UNAUTHORIZED,
        SandboxApiError::NotFound(_) => StatusCode::NOT_FOUND,
        SandboxApiError::Invalid(_) | SandboxApiError::InvalidCode(_) => StatusCode::BAD_REQUEST,
        SandboxApiError::Conflict(_) | SandboxApiError::ConflictCode(_) => StatusCode::CONFLICT,
        SandboxApiError::NotSupported(_) => StatusCode::NOT_IMPLEMENTED,
        SandboxApiError::Unavailable(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    // 5xx 的内部细节（k8s/PG 错误原文，含 pod 名等）只进日志，不进响应体。
    let message = match &error {
        SandboxApiError::Unavailable(reason) => {
            tracing::warn!(error = %reason, "e2b sandbox 5xx（细节已隐藏）");
            shared_types::error_codes::get_error_message(
                shared_types::error_codes::ERR_SERVICE_UNAVAILABLE,
                locale,
            )
        }
        SandboxApiError::InvalidCode(code) | SandboxApiError::ConflictCode(code) => {
            shared_types::error_codes::get_error_message(code, locale)
        }
        other => other.to_string(),
    };
    (
        status,
        axum::Json(ErrorBody {
            code: status.as_u16(),
            message,
        }),
    )
        .into_response()
}

fn rfc3339(micros: i64) -> String {
    chrono::DateTime::from_timestamp_micros(micros)
        .map(|time| time.to_rfc3339())
        .unwrap_or_default()
}

/// 门面的错误体。
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct ErrorBody {
    /// HTTP 状态码。
    pub code: u16,
    /// 按错误码与 `Accept-Language` 解析的说明；不带错误码的错误是英文原文。
    pub message: String,
}

// E2B 兼容线格式：字段名与官方 API 的 camelCase 保持一致，不做 snake_case 改写。
/// 创建沙箱的请求体。
#[allow(non_snake_case)]
#[derive(Debug, serde::Deserialize, ToSchema)]
pub struct CreateSandboxBody {
    /// 模板 id；缺省为 `base`。也接受别名 `template` / `templateId`。
    #[serde(rename = "templateID", alias = "template", alias = "templateId")]
    pub template: Option<String>,
    /// 存活 TTL（秒）；缺省用模板默认值，上限取模板与配置中较小者。
    pub timeout: Option<i64>,
    /// 注入沙箱的环境变量；非字符串的值按 JSON 文本作为变量值。
    #[serde(default)]
    #[schema(value_type = Object)]
    pub envVars: Option<serde_json::Map<String, serde_json::Value>>,
    /// 原样保存、查询时回显的元数据。
    #[schema(value_type = Object)]
    pub metadata: Option<serde_json::Value>,
    /// 卷挂载，两种形态都接受：`[{"name": "<卷名>", "path": "<挂载点>"}]` 或 `{"<挂载点>": "<卷名>" | {"name": "<卷名>"}}`。
    /// 形态不对直接报 400，不会静默丢弃。
    #[serde(default)]
    #[schema(value_type = Object)]
    pub volumeMounts: Option<serde_json::Value>,
}

// E2B 兼容线格式：字段名与官方 API 的 camelCase 保持一致，不做 snake_case 改写。
/// 沙箱的线格式。
#[allow(non_snake_case)]
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct SandboxWire {
    pub sandboxID: String,
    pub templateID: String,
    /// 创建响应里是沙箱 id 的前 8 位，其余响应里是 `query`。
    pub clientID: String,
    pub envdVersion: String,
    /// 明文 envd 访问令牌；列表里为空串。
    pub envdAccessToken: String,
    /// 官方 wire 里是独立签发的令牌；本实现没有等价物，恒为空串。
    pub trafficAccessToken: String,
    /// 数据面的对外地址（配置里的 `public_domain`）。
    pub domain: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Object)]
    pub metadata: Option<serde_json::Value>,
    /// RFC3339。
    pub startedAt: String,
    /// 当前到期时刻（RFC3339）；尚未设置时省略。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endAt: Option<String>,
    /// CPU 核数；创建响应里省略。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpuCount: Option<i64>,
    /// 内存（MiB）；创建响应里省略。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memoryMB: Option<i64>,
    /// `running` 或内部状态名；创建响应里省略。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
}

/// 模板的线格式。
#[allow(non_snake_case)]
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct TemplateWire {
    pub templateID: String,
    /// 显示名；未设置时为空串。
    pub name: String,
    /// 恒为空数组（未实现公开配置）。
    pub publicConfigs: Vec<serde_json::Value>,
}

fn wire_from_view(
    sandbox: &SandboxView,
    token: String,
    client_id: String,
    domain: &str,
) -> SandboxWire {
    SandboxWire {
        sandboxID: sandbox.sandbox_id.clone(),
        templateID: sandbox.template_id.clone(),
        clientID: client_id,
        envdVersion: sandbox.daemon_version.clone(),
        envdAccessToken: token,
        // 官方 wire 的 trafficAccessToken 是独立签发的令牌；我们没有等价物，
        // 也不得把存储的 token_hash 前缀当令牌回传（哈希片段泄露）。
        trafficAccessToken: String::new(),
        domain: domain.to_string(),
        metadata: sandbox
            .metadata
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok()),
        startedAt: rfc3339(sandbox.created_at_us),
        endAt: sandbox.expires_at_us.map(rfc3339),
        cpuCount: None,
        memoryMB: None,
        state: None,
    }
}

fn detail_wire(sandbox: &SandboxView, token: String, domain: &str) -> SandboxWire {
    let mut wire = wire_from_view(sandbox, token, "query".to_string(), domain);
    wire.cpuCount = Some((sandbox.cpu_millicores / 1000).max(1));
    wire.memoryMB = Some(sandbox.memory_mib);
    wire.state = Some(if sandbox.state == SandboxInstanceState::Ready {
        "running".to_string()
    } else {
        sandbox.state.as_str().to_string()
    });
    wire
}

/// 门面未启用（kubernetes feature 关闭，或 e2b_sandbox.enabled=false）时的统一响应。
fn not_enabled(locale: &str) -> Response {
    wire_error(
        SandboxApiError::Unavailable(shared_types::error_codes::get_error_message(
            shared_types::error_codes::ERR_E2B_NOT_ENABLED,
            locale,
        )),
        locale,
    )
}

/// 解析 `volumeMounts`（两种 wire 形态）→ 挂载清单。Err 载荷是错误码。
///
/// 形态不对一律报错，不再静默丢弃：丢弃会让沙箱创建成功却没挂卷，调用方
/// 拿到一个"看起来正常"的沙箱，直到在里面找不到数据才发觉。
fn parse_volume_mounts(
    mounts: &serde_json::Value,
) -> Result<Vec<shared_types::sandbox::VolumeMountRequest>, &'static str> {
    const INVALID: &str = shared_types::error_codes::ERR_E2B_VOLUME_MOUNTS_INVALID;
    let mut volume_mounts = Vec::new();
    match mounts {
        // 官方 REST wire 格式：数组 [{name: "vol-name", path: "/mount/path"}]
        serde_json::Value::Array(items) => {
            for item in items {
                let Some(obj) = item.as_object() else {
                    return Err(INVALID);
                };
                // name / path 必须存在且是字符串：缺字段或类型错都说明调用方
                // 按错了契约，猜一个默认值只会把错误推后。
                let (Some(name), Some(path)) = (
                    obj.get("name").and_then(|v| v.as_str()),
                    obj.get("path").and_then(|v| v.as_str()),
                ) else {
                    return Err(INVALID);
                };
                if name.is_empty() || path.is_empty() {
                    return Err(INVALID);
                }
                volume_mounts.push(shared_types::sandbox::VolumeMountRequest {
                    volume_name: name.to_string(),
                    mount_path: path.to_string(),
                });
            }
        }
        // SDK 客户端形态：map {mountPath: volumeName 或 {name: volumeName}}
        serde_json::Value::Object(map) => {
            for (mount_path, vol_ref) in map {
                let volume_name = match vol_ref {
                    serde_json::Value::String(name) => name.clone(),
                    serde_json::Value::Object(obj) => obj
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    // 值既不是字符串也不是 {name: ...}：契约不对
                    _ => return Err(INVALID),
                };
                if volume_name.is_empty() || mount_path.is_empty() {
                    return Err(INVALID);
                }
                volume_mounts.push(shared_types::sandbox::VolumeMountRequest {
                    volume_name,
                    mount_path: mount_path.clone(),
                });
            }
        }
        // 字符串/数字/布尔：整体形态就不对。（JSON `null` 走不到这里：
        // `volumeMounts` 是 `Option<Value>`，serde 把 null 反序列化成 None。）
        _ => return Err(INVALID),
    }
    Ok(volume_mounts)
}

/// `Idempotency-Key` 请求头 → 幂等键。Err 载荷是错误码。
///
/// 长度上限与官方契约一致（1-255 个字符；存储是 TEXT，没有更紧的限制——
/// 此前把上限误写成 128，129-255 的合法键被静默丢弃）。头存在但不合规时
/// **报 400**，不静默当作没带：那会让调用方以为有去重保护，网络重试时多建
/// 一个沙箱。字符集不额外限制（任意字符串都能去重）。
fn parse_idempotency_key(headers: &axum::http::HeaderMap) -> Result<Option<String>, &'static str> {
    const INVALID: &str = shared_types::error_codes::ERR_E2B_IDEMPOTENCY_KEY_INVALID;
    // 官方契约：`Idempotency-Key` 为 1-255 个字符。
    const MAX_LEN: usize = 255;
    let Some(value) = headers.get("Idempotency-Key") else {
        return Ok(None);
    };
    // 头存在但不是可见 ASCII（无法按文本解读）同样是不合规，而不是"没带"。
    let Ok(value) = value.to_str() else {
        return Err(INVALID);
    };
    if value.is_empty() || value.len() > MAX_LEN {
        return Err(INVALID);
    }
    Ok(Some(value.to_string()))
}

/// 创建沙箱
///
/// 同步等到 Pod 就绪、envd 初始化完成后才返回；带同一个 `Idempotency-Key` 的重试返回已有实例。
/// `POST /sandboxes` 是同一路由的别名。
#[utoipa::path(
    post,
    path = "/v2/sandboxes",
    tag = "e2b-sandbox",
    operation_id = "e2b_create_sandbox",
    params(
        ("X-API-Key" = String, Header, description = "e2b API key（与 rcoder 服务级 key 不混用）"),
        ("Idempotency-Key" = Option<String>, Header, description = "幂等键，1–255 字符；头存在但不合规时回 400"),
    ),
    request_body = CreateSandboxBody,
    responses(
        (status = 200, description = "创建成功，或幂等命中已有实例", body = SandboxWire),
        (status = 400, description = "模板名为空、volumeMounts 形态不对、Idempotency-Key 不合规，或 TTL 不合法 / 超过上限 / 模板不存在", body = ErrorBody),
        (status = 401, description = "缺少或无效的 X-API-Key，或门面未启用", body = ErrorBody),
        (status = 409, description = "同一幂等键的创建还在进行中，稍后重试", body = ErrorBody),
        (status = 415, description = "Content-Type 不是 application/json（纯文本）", body = String),
        (status = 422, description = "请求体不是合法的 JSON，或字段类型对不上（纯文本）", body = String),
        (status = 500, description = "创建失败（调度、拉镜像、envd 初始化、存储）；内部细节不外泄", body = ErrorBody),
    )
)]
pub async fn create_sandbox(
    State(deps): State<SandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
    axum::Json(body): axum::Json<CreateSandboxBody>,
) -> Response {
    let locale = from_headers(&headers);
    let Some(e2b) = deps.e2b() else {
        return not_enabled(locale);
    };
    let template = match body.template.clone().or_else(|| Some("base".to_string())) {
        Some(template) if !template.is_empty() => template,
        _ => {
            let locale = from_headers(&headers);
            return wire_error(
                SandboxApiError::InvalidCode(shared_types::error_codes::ERR_E2B_TEMPLATE_REQUIRED),
                locale,
            );
        }
    };
    let mut env = Vec::new();
    if let Some(map) = &body.envVars {
        for (name, value) in map {
            let value = match value {
                serde_json::Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            env.push((name.clone(), value));
        }
    }
    let mut volume_mounts = Vec::new();
    if let Some(mounts) = &body.volumeMounts {
        match parse_volume_mounts(mounts) {
            Ok(parsed) => volume_mounts = parsed,
            // InvalidCode 载荷是 &'static str：错误码本身就是静态常量，
            // 包装成 String 只会多一次分配（编译期就会被类型系统挡住）。
            Err(code) => return wire_error(SandboxApiError::InvalidCode(code), locale),
        }
    }
    let idempotency_key = match parse_idempotency_key(&headers) {
        Ok(key) => key,
        Err(code) => return wire_error(SandboxApiError::InvalidCode(code), locale),
    };
    let params = shared_types::sandbox::CreateSandboxParams {
        template_id: template,
        timeout_seconds: body.timeout,
        env,
        metadata: body.metadata.as_ref().map(|value| value.to_string()),
        volume_mounts,
        idempotency_key,
    };
    match e2b.create(&principal, &params).await {
        Ok(detail) => {
            let wire = wire_from_view(
                &detail.sandbox,
                detail.envd_access_token,
                detail.sandbox.sandbox_id[..8].to_string(),
                &deps.public_domain,
            );
            (StatusCode::OK, axum::Json(wire)).into_response()
        }
        Err(error) => {
            let locale = from_headers(&headers);
            wire_error(error, locale)
        }
    }
}

/// 查询沙箱详情
///
/// 响应带明文 envd 访问令牌。已终态的实例按不存在处理。
#[utoipa::path(
    get,
    path = "/sandboxes/{sandbox_id}",
    tag = "e2b-sandbox",
    operation_id = "e2b_get_sandbox",
    params(("sandbox_id" = String, Path, description = "沙箱 id"), ("X-API-Key" = String, Header, description = "e2b API key（与 rcoder 服务级 key 不混用）"),),
    responses(
        (status = 200, description = "沙箱详情", body = SandboxWire),
        (status = 401, description = "缺少或无效的 X-API-Key，或门面未启用", body = ErrorBody),
        (status = 404, description = "沙箱不存在、已销毁，或不属于当前 key 的租户", body = ErrorBody),
        (status = 500, description = "核心或运行时不可用；内部细节不外泄", body = ErrorBody),
    )
)]
pub async fn get_sandbox(
    State(deps): State<SandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
    Path(sandbox_id): Path<String>,
) -> Response {
    let locale = from_headers(&headers);
    let Some(e2b) = deps.e2b() else {
        return not_enabled(locale);
    };
    match e2b.get(&principal, &sandbox_id).await {
        Ok(detail) => {
            let wire = detail_wire(
                &detail.sandbox,
                detail.envd_access_token,
                &deps.public_domain,
            );
            (StatusCode::OK, axum::Json(wire)).into_response()
        }
        Err(error) => {
            let locale = from_headers(&headers);
            wire_error(error, locale)
        }
    }
}

/// 列出当前租户的沙箱
///
/// 返回数组。不读 `state` / `limit` 等查询参数，固定最多 100 条非终态实例，条目不带访问令牌。
#[utoipa::path(
    get,
    path = "/v2/sandboxes",
    tag = "e2b-sandbox",
    operation_id = "e2b_list_sandboxes",
    params(("X-API-Key" = String, Header, description = "e2b API key（与 rcoder 服务级 key 不混用）"),),
    responses(
        (status = 200, description = "非终态实例，按创建时间倒序；条目的 envdAccessToken 为空串", body = Vec<SandboxWire>),
        (status = 401, description = "缺少或无效的 X-API-Key，或门面未启用", body = ErrorBody),
        (status = 500, description = "核心或运行时不可用；内部细节不外泄", body = ErrorBody),
    )
)]
pub async fn list_sandboxes(
    State(deps): State<SandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Response {
    let locale = from_headers(&headers);
    let Some(e2b) = deps.e2b() else {
        return not_enabled(locale);
    };
    // M1: 无过滤参数；游标经 x-next-token 请求头（edvabe 同款）。
    let views = match e2b.list(&principal).await {
        Ok(views) => views,
        Err(error) => {
            let locale = from_headers(&headers);
            return wire_error(error, locale);
        }
    };
    // 列表不下发 token：投影本身不带，这里给空串。
    let items: Vec<serde_json::Value> = views
        .iter()
        .map(|view| {
            let wire = detail_wire(view, String::new(), &deps.public_domain);
            serde_json::to_value(&wire).unwrap_or_default()
        })
        .collect();
    let _unused = query;
    (StatusCode::OK, axum::Json(serde_json::Value::Array(items))).into_response()
}

/// 销毁沙箱
///
/// 幂等：对已销毁的沙箱重复调用仍返回 204。
#[utoipa::path(
    delete,
    path = "/sandboxes/{sandbox_id}",
    tag = "e2b-sandbox",
    operation_id = "e2b_kill_sandbox",
    params(("sandbox_id" = String, Path, description = "沙箱 id"), ("X-API-Key" = String, Header, description = "e2b API key（与 rcoder 服务级 key 不混用）"),),
    responses(
        (status = 204, description = "已销毁（或此前已销毁）"),
        (status = 401, description = "缺少或无效的 X-API-Key，或门面未启用", body = ErrorBody),
        (status = 404, description = "沙箱不存在，或不属于当前 key 的租户", body = ErrorBody),
        (status = 500, description = "核心或运行时不可用；内部细节不外泄", body = ErrorBody),
    )
)]
pub async fn kill_sandbox(
    State(deps): State<SandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
    Path(sandbox_id): Path<String>,
) -> Response {
    let locale = from_headers(&headers);
    let Some(control) = deps.control() else {
        return not_enabled(locale);
    };
    match control.kill(&principal, &sandbox_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            let locale = from_headers(&headers);
            wire_error(error, locale)
        }
    }
}

/// `POST /sandboxes/{id}/timeout` 的请求体。
#[derive(Debug, serde::Deserialize, ToSchema)]
pub struct TimeoutBody {
    /// 从当前时刻起的存活秒数。
    pub timeout: i64,
}

/// 设置沙箱的存活时长
///
/// `timeout` 是从当前时刻起的秒数，只对 Ready 的实例有效；不能越过创建时定下的硬顶。
#[utoipa::path(
    post,
    path = "/sandboxes/{sandbox_id}/timeout",
    tag = "e2b-sandbox",
    operation_id = "e2b_set_sandbox_timeout",
    params(("sandbox_id" = String, Path, description = "沙箱 id"), ("X-API-Key" = String, Header, description = "e2b API key（与 rcoder 服务级 key 不混用）"),),
    request_body = TimeoutBody,
    responses(
        (status = 204, description = "已更新到期时刻"),
        (status = 400, description = "实例不是 Ready、秒数不合法、超过模板上限，或越过硬顶", body = ErrorBody),
        (status = 401, description = "缺少或无效的 X-API-Key，或门面未启用", body = ErrorBody),
        (status = 404, description = "沙箱不存在、已销毁，或不属于当前 key 的租户", body = ErrorBody),
        (status = 409, description = "续期与回收 / 销毁反复冲突，稍后重试", body = ErrorBody),
        (status = 422, description = "请求体不是合法的 JSON，或字段类型对不上（纯文本）", body = String),
        (status = 500, description = "核心或运行时不可用；内部细节不外泄", body = ErrorBody),
    )
)]
pub async fn set_timeout(
    State(deps): State<SandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
    Path(sandbox_id): Path<String>,
    axum::Json(body): axum::Json<TimeoutBody>,
) -> Response {
    let locale = from_headers(&headers);
    let Some(e2b) = deps.e2b() else {
        return not_enabled(locale);
    };
    match e2b.set_timeout(&principal, &sandbox_id, body.timeout).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            let locale = from_headers(&headers);
            wire_error(error, locale)
        }
    }
}

/// 连接沙箱
///
/// 只对 Ready 的实例成功，响应与详情相同。`POST /sandboxes/{id}/connect` 是同一路由的别名。
#[utoipa::path(
    post,
    path = "/v2/sandboxes/{sandbox_id}/connect",
    tag = "e2b-sandbox",
    operation_id = "e2b_connect_sandbox",
    params(("sandbox_id" = String, Path, description = "沙箱 id"), ("X-API-Key" = String, Header, description = "e2b API key（与 rcoder 服务级 key 不混用）"),),
    responses(
        (status = 200, description = "沙箱详情，带明文 envd 访问令牌", body = SandboxWire),
        (status = 400, description = "实例尚未 Ready", body = ErrorBody),
        (status = 401, description = "缺少或无效的 X-API-Key，或门面未启用", body = ErrorBody),
        (status = 404, description = "沙箱不存在、已销毁，或不属于当前 key 的租户", body = ErrorBody),
        (status = 500, description = "核心或运行时不可用；内部细节不外泄", body = ErrorBody),
    )
)]
pub async fn connect_sandbox(
    State(deps): State<SandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
    Path(sandbox_id): Path<String>,
) -> Response {
    let locale = from_headers(&headers);
    let Some(e2b) = deps.e2b() else {
        return not_enabled(locale);
    };
    match e2b.connect(&principal, &sandbox_id).await {
        Ok(detail) => {
            let wire = detail_wire(
                &detail.sandbox,
                detail.envd_access_token,
                &deps.public_domain,
            );
            (StatusCode::OK, axum::Json(wire)).into_response()
        }
        Err(error) => {
            let locale = from_headers(&headers);
            wire_error(error, locale)
        }
    }
}

/// 列出模板
#[utoipa::path(
    get,
    path = "/templates",
    tag = "e2b-template",
    operation_id = "e2b_list_templates",
    params(("X-API-Key" = String, Header, description = "e2b API key（与 rcoder 服务级 key 不混用）"),),
    responses(
        (status = 200, description = "已启用的模板", body = Vec<TemplateWire>),
        (status = 401, description = "缺少或无效的 X-API-Key，或门面未启用", body = ErrorBody),
        (status = 500, description = "核心或运行时不可用；内部细节不外泄", body = ErrorBody),
    )
)]
pub async fn list_templates(
    State(deps): State<SandboxDeps>,
    Extension(_principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
) -> Response {
    let locale = from_headers(&headers);
    let Some(control) = deps.control() else {
        return not_enabled(locale);
    };
    match control.list_templates().await {
        Ok(templates) => (
            StatusCode::OK,
            axum::Json(
                templates
                    .into_iter()
                    .map(|summary| TemplateWire {
                        templateID: summary.template_id,
                        name: summary.display_name.unwrap_or_default(),
                        publicConfigs: Vec::new(),
                    })
                    .collect::<Vec<_>>(),
            ),
        )
            .into_response(),
        Err(error) => {
            let locale = from_headers(&headers);
            wire_error(error, locale)
        }
    }
}

pub async fn not_supported(
    Extension(_principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
) -> Response {
    let locale = from_headers(&headers);
    wire_error(
        SandboxApiError::NotSupported("e2b sandbox M1 does not support this capability"),
        locale,
    )
}

// ---------- Volume handlers（M5） ----------

/// 创建卷的请求体。
// E2B 兼容线格式：字段名与官方 API 的 camelCase 保持一致，不做 snake_case 改写。
#[allow(non_snake_case)]
#[derive(Debug, serde::Deserialize, ToSchema)]
pub struct CreateVolumeBody {
    /// 卷名，租户内唯一，1–64 字符。
    pub name: String,
    /// 容量（GiB），缺省 1；上限见配置。
    #[serde(default = "default_volume_size")]
    pub size: i32,
}

fn default_volume_size() -> i32 {
    1
}

/// 卷的线格式。
// E2B 兼容线格式：字段名与官方 API 的 camelCase 保持一致，不做 snake_case 改写。
#[allow(non_snake_case)]
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct VolumeWire {
    pub volumeID: String,
    pub name: String,
    pub sizeGiB: i32,
    /// RFC3339。
    pub createdAt: String,
}

/// 创建卷
///
/// 先落库再建 PVC，两者之间失败会回滚。
#[utoipa::path(
    post,
    path = "/volumes",
    tag = "e2b-volume",
    operation_id = "e2b_create_volume",
    params(("X-API-Key" = String, Header, description = "e2b API key（与 rcoder 服务级 key 不混用）"),),
    request_body = CreateVolumeBody,
    responses(
        (status = 201, description = "卷已创建", body = VolumeWire),
        (status = 400, description = "卷名为空或超过 64 字符，或容量不在允许范围内", body = ErrorBody),
        (status = 401, description = "缺少或无效的 X-API-Key，或门面未启用", body = ErrorBody),
        (status = 409, description = "同名卷已存在", body = ErrorBody),
        (status = 422, description = "请求体不是合法的 JSON，或字段类型对不上（纯文本）", body = String),
        (status = 500, description = "核心或运行时不可用；内部细节不外泄", body = ErrorBody),
    )
)]
pub async fn create_volume(
    State(deps): State<SandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
    axum::Json(body): axum::Json<CreateVolumeBody>,
) -> Response {
    let locale = from_headers(&headers);
    let Some(volumes) = deps.volumes() else {
        return not_enabled(locale);
    };
    match volumes.create(&principal, &body.name, body.size).await {
        Ok(view) => {
            let wire = VolumeWire {
                volumeID: view.volume_id,
                name: view.name,
                sizeGiB: view.size_gib,
                createdAt: rfc3339(view.created_at_us),
            };
            (StatusCode::CREATED, axum::Json(wire)).into_response()
        }
        Err(error) => {
            let locale = from_headers(&headers);
            wire_error(error, locale)
        }
    }
}

/// 列出当前租户的卷
#[utoipa::path(
    get,
    path = "/volumes",
    tag = "e2b-volume",
    operation_id = "e2b_list_volumes",
    params(("X-API-Key" = String, Header, description = "e2b API key（与 rcoder 服务级 key 不混用）"),),
    responses(
        (status = 200, description = "未删除的卷", body = Vec<VolumeWire>),
        (status = 401, description = "缺少或无效的 X-API-Key，或门面未启用", body = ErrorBody),
        (status = 500, description = "核心或运行时不可用；内部细节不外泄", body = ErrorBody),
    )
)]
pub async fn list_volumes(
    State(deps): State<SandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
) -> Response {
    let locale = from_headers(&headers);
    let Some(volumes) = deps.volumes() else {
        return not_enabled(locale);
    };
    match volumes.list(&principal).await {
        Ok(views) => {
            let items: Vec<VolumeWire> = views
                .into_iter()
                .map(|view| VolumeWire {
                    volumeID: view.volume_id,
                    name: view.name,
                    sizeGiB: view.size_gib,
                    createdAt: rfc3339(view.created_at_us),
                })
                .collect();
            (StatusCode::OK, axum::Json(items)).into_response()
        }
        Err(error) => {
            let locale = from_headers(&headers);
            wire_error(error, locale)
        }
    }
}

/// 删除卷
///
/// 幂等：对已删除的卷重复调用仍返回 204。PVC 删除失败不阻塞，由回收器兜底。
#[utoipa::path(
    delete,
    path = "/volumes/{volume_id}",
    tag = "e2b-volume",
    operation_id = "e2b_delete_volume",
    params(("volume_id" = String, Path, description = "卷 id"), ("X-API-Key" = String, Header, description = "e2b API key（与 rcoder 服务级 key 不混用）"),),
    responses(
        (status = 204, description = "已删除（或此前已删除）"),
        (status = 401, description = "缺少或无效的 X-API-Key，或门面未启用", body = ErrorBody),
        (status = 404, description = "卷不存在，或不属于当前 key 的租户", body = ErrorBody),
        (status = 500, description = "核心或运行时不可用；内部细节不外泄", body = ErrorBody),
    )
)]
pub async fn delete_volume(
    State(deps): State<SandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    Path(volume_id): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    let locale = from_headers(&headers);
    let Some(volumes) = deps.volumes() else {
        return not_enabled(locale);
    };
    match volumes.delete(&principal, &volume_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            let locale = from_headers(&headers);
            wire_error(error, locale)
        }
    }
}

#[cfg(test)]
mod volume_mounts_tests {
    use super::parse_volume_mounts;
    use shared_types::error_codes::ERR_E2B_VOLUME_MOUNTS_INVALID;

    fn json(value: serde_json::Value) -> serde_json::Value {
        value
    }

    #[test]
    fn array_wire_form_parses_name_and_path() {
        let mounts = parse_volume_mounts(&json(serde_json::json!([
            {"name": "vol-a", "path": "/data"},
            {"name": "vol-b", "path": "/mnt/b"},
        ])))
        .unwrap();
        assert_eq!(mounts.len(), 2);
        assert_eq!(mounts[0].volume_name, "vol-a");
        assert_eq!(mounts[0].mount_path, "/data");
    }

    #[test]
    fn sdk_object_form_accepts_string_and_object_refs() {
        let mounts = parse_volume_mounts(&json(serde_json::json!({
            "/data": "vol-a",
            "/mnt/b": {"name": "vol-b"},
        })))
        .unwrap();
        assert_eq!(mounts.len(), 2);
        assert!(
            mounts
                .iter()
                .any(|m| m.mount_path == "/data" && m.volume_name == "vol-a")
        );
        assert!(
            mounts
                .iter()
                .any(|m| m.mount_path == "/mnt/b" && m.volume_name == "vol-b")
        );
    }

    #[test]
    fn absent_mounts_key_is_not_an_error() {
        // None 由调用方分流（不进本函数）；空数组 = 合法地不挂卷
        let mounts = parse_volume_mounts(&json(serde_json::json!([]))).unwrap();
        assert!(mounts.is_empty());
    }

    #[test]
    fn array_item_that_is_not_an_object_is_rejected() {
        let error = parse_volume_mounts(&json(serde_json::json!(["vol-a"]))).unwrap_err();
        assert_eq!(error, ERR_E2B_VOLUME_MOUNTS_INVALID);
    }

    #[test]
    fn array_item_missing_or_non_string_field_is_rejected() {
        // 缺 name
        assert_eq!(
            parse_volume_mounts(&json(serde_json::json!([{"path": "/data"}]))).unwrap_err(),
            ERR_E2B_VOLUME_MOUNTS_INVALID
        );
        // 缺 path
        assert_eq!(
            parse_volume_mounts(&json(serde_json::json!([{"name": "vol-a"}]))).unwrap_err(),
            ERR_E2B_VOLUME_MOUNTS_INVALID
        );
        // path 是数字（类型错，不是空串）
        assert_eq!(
            parse_volume_mounts(&json(serde_json::json!([{"name": "vol-a", "path": 7}])))
                .unwrap_err(),
            ERR_E2B_VOLUME_MOUNTS_INVALID
        );
    }

    #[test]
    fn empty_name_or_path_is_rejected() {
        assert_eq!(
            parse_volume_mounts(&json(serde_json::json!([{"name": "", "path": "/data"}])))
                .unwrap_err(),
            ERR_E2B_VOLUME_MOUNTS_INVALID
        );
        assert_eq!(
            parse_volume_mounts(&json(serde_json::json!([{"name": "vol-a", "path": ""}])))
                .unwrap_err(),
            ERR_E2B_VOLUME_MOUNTS_INVALID
        );
    }

    #[test]
    fn object_form_value_of_wrong_type_is_rejected() {
        // 值既不是字符串也不是 {name: ...}
        let error = parse_volume_mounts(&json(serde_json::json!({"/data": 42}))).unwrap_err();
        assert_eq!(error, ERR_E2B_VOLUME_MOUNTS_INVALID);
        // {name: 7} 同样拿不到字符串
        let error =
            parse_volume_mounts(&json(serde_json::json!({"/data": {"name": 7}}))).unwrap_err();
        assert_eq!(error, ERR_E2B_VOLUME_MOUNTS_INVALID);
    }

    #[test]
    fn scalar_top_level_is_rejected() {
        for value in [
            serde_json::json!("vol-a"),
            serde_json::json!(7),
            serde_json::json!(true),
            serde_json::json!(null),
        ] {
            assert_eq!(
                parse_volume_mounts(&json(value)).unwrap_err(),
                ERR_E2B_VOLUME_MOUNTS_INVALID,
                "标量形态必须报错而不是被静默忽略"
            );
        }
    }
}

#[cfg(test)]
mod idempotency_key_tests {
    use super::parse_idempotency_key;
    use axum::http::{HeaderMap, HeaderValue};
    use shared_types::error_codes::ERR_E2B_IDEMPOTENCY_KEY_INVALID;

    fn headers(value: Option<&str>) -> HeaderMap {
        let mut map = HeaderMap::new();
        if let Some(value) = value {
            map.insert("Idempotency-Key", HeaderValue::from_str(value).unwrap());
        }
        map
    }

    #[test]
    fn absent_header_means_no_idempotency() {
        assert_eq!(parse_idempotency_key(&headers(None)), Ok(None));
    }

    #[test]
    fn key_within_the_official_limit_is_honoured() {
        let key = "6f1c0b0e-3b7c-4b1e-9d4e-0f3f8f2c1a2b";
        assert_eq!(
            parse_idempotency_key(&headers(Some(key))),
            Ok(Some(key.to_string()))
        );
        // 官方契约的上限是 255 个字符。129-255 此前被静默丢弃（上限误写成
        // 128）——调用方带了合法的键，却得不到去重保护。
        let longest = "k".repeat(255);
        assert_eq!(
            parse_idempotency_key(&headers(Some(&longest))),
            Ok(Some(longest))
        );
    }

    /// 反例：头存在但不合规时曾被静默当作没带——调用方以为有去重保护，
    /// 网络重试会多建一个沙箱。必须报错。
    #[test]
    fn present_but_invalid_key_is_rejected_not_silently_dropped() {
        assert_eq!(
            parse_idempotency_key(&headers(Some(""))),
            Err(ERR_E2B_IDEMPOTENCY_KEY_INVALID)
        );
        assert_eq!(
            parse_idempotency_key(&headers(Some(&"k".repeat(256)))),
            Err(ERR_E2B_IDEMPOTENCY_KEY_INVALID)
        );
    }
}
