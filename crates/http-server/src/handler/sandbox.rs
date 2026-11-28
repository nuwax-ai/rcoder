//! E2B 兼容沙箱门面 handler（feature `kubernetes`）。
//!
//! wire DTO 的字段名与 E2B SDK 期望严格一致（camelCase + ID 大写，如
//! `sandboxID/envdVersion`）；鉴权由 router/sandbox.rs 的 e2b key 中间件
//! 完成（`Extension<SandboxPrincipal>`），数据面走 middleware/sandbox_guard。
//! handler 只经门面契约（`shared_types::sandbox` 的窄 trait）接触核心。
use axum::Extension;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use shared_types::sandbox::{SandboxApiError, SandboxInstanceState, SandboxPrincipal, SandboxView};

use crate::router::sandbox::SandboxDeps;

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
    let body = serde_json::json!({
        "code": status.as_u16(),
        "message": message,
    });
    (status, axum::Json(body)).into_response()
}

fn rfc3339(micros: i64) -> String {
    chrono::DateTime::from_timestamp_micros(micros)
        .map(|time| time.to_rfc3339())
        .unwrap_or_default()
}

// E2B 兼容线格式：字段名与官方 API 的 camelCase 保持一致，不做 snake_case 改写。
#[allow(non_snake_case)]
#[derive(Debug, serde::Deserialize)]
pub struct CreateSandboxBody {
    #[serde(rename = "templateID", alias = "template", alias = "templateId")]
    pub template: Option<String>,
    pub timeout: Option<i64>,
    #[serde(default)]
    pub envVars: Option<serde_json::Map<String, serde_json::Value>>,
    pub metadata: Option<serde_json::Value>,
    #[serde(default)]
    pub volumeMounts: Option<serde_json::Value>,
}

// E2B 兼容线格式：字段名与官方 API 的 camelCase 保持一致，不做 snake_case 改写。
#[allow(non_snake_case)]
#[derive(Debug, serde::Serialize)]
pub struct SandboxWire {
    pub sandboxID: String,
    pub templateID: String,
    pub clientID: String,
    pub envdVersion: String,
    pub envdAccessToken: String,
    pub trafficAccessToken: String,
    pub domain: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    pub startedAt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endAt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpuCount: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memoryMB: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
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

pub async fn create_sandbox(
    State(deps): State<SandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
    axum::Json(body): axum::Json<CreateSandboxBody>,
) -> Response {
    let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
    let Some(e2b) = deps.e2b() else {
        return not_enabled(locale);
    };
    let template = match body.template.clone().or_else(|| Some("base".to_string())) {
        Some(template) if !template.is_empty() => template,
        _ => {
            let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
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
            let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
            wire_error(error, locale)
        }
    }
}

pub async fn get_sandbox(
    State(deps): State<SandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
    Path(sandbox_id): Path<String>,
) -> Response {
    let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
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
            let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
            wire_error(error, locale)
        }
    }
}

pub async fn list_sandboxes(
    State(deps): State<SandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Response {
    let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
    let Some(e2b) = deps.e2b() else {
        return not_enabled(locale);
    };
    // M1: 无过滤参数；游标经 x-next-token 请求头（edvabe 同款）。
    let views = match e2b.list(&principal).await {
        Ok(views) => views,
        Err(error) => {
            let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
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

pub async fn kill_sandbox(
    State(deps): State<SandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
    Path(sandbox_id): Path<String>,
) -> Response {
    let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
    let Some(control) = deps.control() else {
        return not_enabled(locale);
    };
    match control.kill(&principal, &sandbox_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
            wire_error(error, locale)
        }
    }
}

#[derive(Debug, serde::Deserialize)]
pub struct TimeoutBody {
    pub timeout: i64,
}

pub async fn set_timeout(
    State(deps): State<SandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
    Path(sandbox_id): Path<String>,
    axum::Json(body): axum::Json<TimeoutBody>,
) -> Response {
    let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
    let Some(e2b) = deps.e2b() else {
        return not_enabled(locale);
    };
    match e2b.set_timeout(&principal, &sandbox_id, body.timeout).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
            wire_error(error, locale)
        }
    }
}

pub async fn connect_sandbox(
    State(deps): State<SandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
    Path(sandbox_id): Path<String>,
) -> Response {
    let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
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
            let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
            wire_error(error, locale)
        }
    }
}

pub async fn list_templates(
    State(deps): State<SandboxDeps>,
    Extension(_principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
) -> Response {
    let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
    let Some(control) = deps.control() else {
        return not_enabled(locale);
    };
    match control.list_templates().await {
        Ok(templates) => (
            StatusCode::OK,
            axum::Json(serde_json::json!(
                templates
                    .into_iter()
                    .map(|summary| serde_json::json!({
                        "templateID": summary.template_id,
                        "name": summary.display_name.unwrap_or_default(),
                        "publicConfigs": [],
                    }))
                    .collect::<Vec<_>>()
            )),
        )
            .into_response(),
        Err(error) => {
            let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
            wire_error(error, locale)
        }
    }
}

pub async fn not_supported(
    Extension(_principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
) -> Response {
    let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
    wire_error(
        SandboxApiError::NotSupported("e2b sandbox M1 does not support this capability"),
        locale,
    )
}

// ---------- Volume handlers（M5） ----------

// E2B 兼容线格式：字段名与官方 API 的 camelCase 保持一致，不做 snake_case 改写。
#[allow(non_snake_case)]
#[derive(Debug, serde::Deserialize)]
pub struct CreateVolumeBody {
    pub name: String,
    #[serde(default = "default_volume_size")]
    pub size: i32,
}

fn default_volume_size() -> i32 {
    1
}

// E2B 兼容线格式：字段名与官方 API 的 camelCase 保持一致，不做 snake_case 改写。
#[allow(non_snake_case)]
#[derive(Debug, serde::Serialize)]
pub struct VolumeWire {
    pub volumeID: String,
    pub name: String,
    pub sizeGiB: i32,
    pub createdAt: String,
}

pub async fn create_volume(
    State(deps): State<SandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
    axum::Json(body): axum::Json<CreateVolumeBody>,
) -> Response {
    let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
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
            let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
            wire_error(error, locale)
        }
    }
}

pub async fn list_volumes(
    State(deps): State<SandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    headers: axum::http::HeaderMap,
) -> Response {
    let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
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
            let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
            wire_error(error, locale)
        }
    }
}

pub async fn delete_volume(
    State(deps): State<SandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    Path(volume_id): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
    let Some(volumes) = deps.volumes() else {
        return not_enabled(locale);
    };
    match volumes.delete(&principal, &volume_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            let locale = crate::handler::utils::locale::get_locale_from_headers(&headers);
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
