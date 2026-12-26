//! 请求体的解码与校验：语法层面仿 FastAPI / pydantic（一次报全，422 detail 数组），
//! 语义层面沿用上游的服务端校验（400 + 上游错误码）。
//!
//! create 只解码用得到的那部分字段。上游 `CreateSandboxRequest` 没开 `extra="forbid"`，
//! 不认识的字段照上游忽略；无法兑现的字段（快照、卷、网络策略…）不忽略，显式拒绝——
//! 静默丢掉会让调用方以为生效了。
//!
//! 与上游有意不同、且更宽松的三处：`resourceLimits` 与 `entrypoint` 可以省略（取模板默认规格、
//! 默认 entrypoint），`timeout` 省略时取模板上限而不是"不自动终止"（沙箱必须有硬顶）。

use std::collections::BTreeMap;

use axum::http::StatusCode;
use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::{Map, Value};
use shared_types::sandbox::{OpensandboxCreateRequest, codes};

use crate::error::{Issues, Rejected, error, not_implemented, unsupported};
use crate::labels::{check_metadata, check_metadata_patch};
use crate::quantity::{cpu_millicores, memory_mib};

/// 本平台只跑这一个 entrypoint：沙箱里不由镜像启动业务进程，业务都经 execd 的接口执行。
pub(crate) const DEFAULT_ENTRYPOINT: &[&str] = &["tail", "-f", "/dev/null"];

/// 本平台的节点与镜像只有这一种平台。create 请求里写了别的值会被拒；回给客户端的 `platform`
/// （上游回显的是"请求或工作负载模板的平台约束"）也取它。
pub(crate) const PLATFORM_OS: &str = "linux";
pub(crate) const PLATFORM_ARCH: &str = "amd64";
/// 钉版 spec：`timeout` 的下限（`ge=60`）。
const MIN_TIMEOUT_SECONDS: i64 = 60;

type Object = Map<String, Value>;

/// create 请求解码后的结果。
pub(crate) struct CreateFields {
    pub request: OpensandboxCreateRequest,
    /// 回显给调用方的 entrypoint：请求里的，或缺省值。
    pub entrypoint: Vec<String>,
    /// 请求里带没带 `metadata`：带了就原样回显，哪怕是空对象。
    pub metadata_present: bool,
}

/// 取一个对象字段；缺失或 null 视为没有，类型不对记一笔。
fn dictionary<'a>(
    issues: &mut Issues,
    field: Option<&'a Value>,
    loc: &[&str],
) -> Option<&'a Object> {
    match field {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => Some(map),
        Some(_) => {
            issues.push(loc, "Input should be a valid dictionary");
            None
        }
    }
}

fn text<'a>(issues: &mut Issues, field: Option<&'a Value>, loc: &[&str]) -> Option<&'a str> {
    match field {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text),
        Some(_) => {
            issues.push(loc, "Input should be a valid string");
            None
        }
    }
}

fn integer(issues: &mut Issues, field: Option<&Value>, loc: &[&str]) -> Option<i64> {
    match field {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => number.as_i64().or_else(|| {
            issues.push(loc, "Input should be a valid integer");
            None
        }),
        Some(_) => {
            issues.push(loc, "Input should be a valid integer");
            None
        }
    }
}

fn boolean(issues: &mut Issues, field: Option<&Value>, loc: &[&str]) -> Option<bool> {
    match field {
        None | Some(Value::Null) => None,
        Some(Value::Bool(value)) => Some(*value),
        Some(_) => {
            issues.push(loc, "Input should be a valid boolean");
            None
        }
    }
}

fn string_list(issues: &mut Issues, field: Option<&Value>, loc: &[&str]) -> Option<Vec<String>> {
    let Value::Array(items) = field? else {
        issues.push(loc, "Input should be a valid list");
        return None;
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Value::String(text) => out.push(text.clone()),
            _ => issues.push(loc, "Input should be a valid string"),
        }
    }
    Some(out)
}

fn string_map(
    issues: &mut Issues,
    field: Option<&Value>,
    loc: &[&str],
) -> Option<BTreeMap<String, String>> {
    let map = dictionary(issues, field, loc)?;
    let mut out = BTreeMap::new();
    for (key, value) in map {
        match value {
            Value::String(text) => {
                out.insert(key.clone(), text.clone());
            }
            _ => issues.push(loc, "Input should be a valid string"),
        }
    }
    Some(out)
}

/// 上游 `env` 的值允许是 null（等于不设）。
fn optional_string_map(
    issues: &mut Issues,
    field: Option<&Value>,
    loc: &[&str],
) -> Option<BTreeMap<String, String>> {
    let map = dictionary(issues, field, loc)?;
    let mut out = BTreeMap::new();
    for (key, value) in map {
        match value {
            Value::String(text) => {
                out.insert(key.clone(), text.clone());
            }
            Value::Null => {}
            _ => issues.push(loc, "Input should be a valid string"),
        }
    }
    Some(out)
}

fn reject(status: StatusCode, code: &str, message: impl Into<String>) -> Rejected {
    error(status, code, message).into()
}

fn reject_unsupported(what: impl std::fmt::Display) -> Rejected {
    unsupported(what).into()
}

fn reject_not_implemented(what: impl std::fmt::Display) -> Rejected {
    not_implemented(what).into()
}

/// create 的请求体：语法问题 → 422；语义问题 → 400。
pub(crate) fn parse_create(body: &Value) -> Result<CreateFields, Rejected> {
    let mut issues = Issues::default();
    let Value::Object(body) = body else {
        issues.push_typed(
            &["body"],
            "model_attributes_type",
            "Input should be a valid dictionary or object to extract fields from",
        );
        return Err(issues.rejected());
    };

    let image = dictionary(&mut issues, body.get("image"), &["body", "image"]);
    let image_uri =
        image.and_then(|image| text(&mut issues, image.get("uri"), &["body", "image", "uri"]));
    let image_auth = image
        .and_then(|image| dictionary(&mut issues, image.get("auth"), &["body", "image", "auth"]));
    let snapshot_id = text(&mut issues, body.get("snapshotId"), &["body", "snapshotId"]);
    let template_id = text(&mut issues, body.get("templateId"), &["body", "templateId"]);
    let platform = dictionary(&mut issues, body.get("platform"), &["body", "platform"]);
    let platform_os = platform
        .and_then(|platform| text(&mut issues, platform.get("os"), &["body", "platform", "os"]));
    let platform_arch = platform.and_then(|platform| {
        text(
            &mut issues,
            platform.get("arch"),
            &["body", "platform", "arch"],
        )
    });
    let timeout = integer(&mut issues, body.get("timeout"), &["body", "timeout"]);
    let resource_limits = dictionary(
        &mut issues,
        body.get("resourceLimits"),
        &["body", "resourceLimits"],
    );
    let env = optional_string_map(&mut issues, body.get("env"), &["body", "env"]);
    let metadata_present = !matches!(body.get("metadata"), None | Some(Value::Null));
    let metadata = string_map(&mut issues, body.get("metadata"), &["body", "metadata"]);
    let entrypoint = string_list(&mut issues, body.get("entrypoint"), &["body", "entrypoint"]);
    let secure_access = boolean(
        &mut issues,
        body.get("secureAccess"),
        &["body", "secureAccess"],
    );
    let extensions = dictionary(&mut issues, body.get("extensions"), &["body", "extensions"]);

    // ---- 字段层（422）：类型、必填、取值约束。有错就到此为止——pydantic 的模型级校验
    // 只在字段都合法时才跑。
    let image_uri_absent =
        image.is_some_and(|image| matches!(image.get("uri"), None | Some(Value::Null)));
    if image_uri_absent {
        issues.push_typed(&["body", "image", "uri"], "missing", "Field required");
    }
    if platform.is_some() {
        for (field, present) in [
            ("os", platform_os.is_some()),
            ("arch", platform_arch.is_some()),
        ] {
            if !present {
                issues.push_typed(&["body", "platform", field], "missing", "Field required");
            }
        }
    }
    if let Some(timeout) = timeout
        && timeout < MIN_TIMEOUT_SECONDS
    {
        issues.push_typed(
            &["body", "timeout"],
            "greater_than_or_equal",
            format!("Input should be greater than or equal to {MIN_TIMEOUT_SECONDS}"),
        );
    }
    if entrypoint.as_ref().is_some_and(Vec::is_empty) {
        issues.push_typed(
            &["body", "entrypoint"],
            "too_short",
            "List should have at least 1 item after validation, not 0",
        );
    }
    if let Some(limits) = resource_limits {
        for (key, value) in limits {
            if !matches!(value, Value::String(_)) {
                issues.push(
                    &["body", "resourceLimits", key.as_str()],
                    "Input should be a valid string",
                );
            }
        }
    }
    if !issues.is_empty() {
        return Err(issues.rejected());
    }

    // ---- 模型层（422）：跨字段的约束，与上游 `model_validator` 同文案
    let has_image = image_uri.is_some_and(|uri| !uri.trim().is_empty());
    let has_snapshot = snapshot_id.is_some_and(|id| !id.trim().is_empty());
    let carries = |field: &str| body.get(field).is_some_and(|value| !value.is_null());
    // 模板模式先判、判完就结束（上游 `return self`）：后面的"image 与 snapshotId 二选一"不再看。
    let template_mode = template_id.is_some_and(|id| !id.trim().is_empty());
    if template_mode {
        let mut combined: Vec<&str> = Vec::new();
        for (field, present) in [
            ("image", image.is_some()),
            ("snapshotId", has_snapshot),
            ("entrypoint", entrypoint.is_some()),
            ("env", env.is_some()),
            ("resourceLimits", resource_limits.is_some()),
            ("resourceRequests", carries("resourceRequests")),
            ("volumes", carries("volumes")),
            ("platform", platform.is_some()),
            ("credentialProxy", carries("credentialProxy")),
            ("secureAccess", secure_access == Some(true)),
            ("lifecycle", carries("lifecycle")),
        ] {
            if present {
                combined.push(field);
            }
        }
        combined.sort_unstable();
        if combined.is_empty() {
            if timeout.is_none() {
                issues.push(
                    &["body"],
                    "Value error, timeout is required when templateId is provided.",
                );
            }
        } else {
            issues.push(
                &["body"],
                format!(
                    "Value error, templateId cannot be combined with: {}; the workload shape is fixed by the template's golden image.",
                    combined.join(", ")
                ),
            );
        }
    }
    if env
        .as_ref()
        .is_some_and(|env| env.contains_key("OPENSANDBOX_LIFECYCLE"))
    {
        issues.push(
            &["body"],
            "Value error, Environment variable 'OPENSANDBOX_LIFECYCLE' is reserved. Use the lifecycle request field instead.",
        );
    }
    if !template_mode && has_image == has_snapshot {
        issues.push(
            &["body"],
            "Value error, Exactly one of image or snapshotId must be provided.",
        );
    }
    if !issues.is_empty() {
        return Err(issues.rejected());
    }

    // ---- 语义层（400）：与上游同一类错误、同一套文案
    if template_id.is_some() {
        return Err(reject_not_implemented("templateId (fsb templates)"));
    }
    if has_snapshot {
        return Err(reject_unsupported("snapshotId"));
    }
    if image_auth.is_some() {
        return Err(reject(
            StatusCode::BAD_REQUEST,
            codes::INVALID_PARAMETER,
            "image.auth is not supported: images are registered as templates by the operator",
        ));
    }
    let entrypoint = match entrypoint {
        None => DEFAULT_ENTRYPOINT
            .iter()
            .map(|part| part.to_string())
            .collect(),
        Some(entrypoint) if entrypoint == DEFAULT_ENTRYPOINT => entrypoint,
        Some(_) => return Err(reject_unsupported("custom entrypoint")),
    };
    if let Some(metadata) = &metadata {
        check_metadata(metadata)?;
    }
    // 上游 `ensure_platform_valid`：不分大小写；本平台只有 [`PLATFORM_OS`] / [`PLATFORM_ARCH`]。
    for (field, raw, supported) in [
        ("os", platform_os, PLATFORM_OS),
        ("arch", platform_arch, PLATFORM_ARCH),
    ] {
        let Some(raw) = raw else {
            continue;
        };
        if raw.trim().to_ascii_lowercase() != supported {
            return Err(reject(
                StatusCode::BAD_REQUEST,
                codes::INVALID_PARAMETER,
                format!("Unsupported platform.{field} '{raw}'. Supported values: ['{supported}']."),
            ));
        }
    }
    for field in [
        "resourceRequests",
        "lifecycle",
        "networkPolicy",
        "credentialProxy",
        "volumes",
    ] {
        if carries(field) {
            return Err(reject_unsupported(if field == "resourceRequests" {
                "resourceRequests (sandboxes are Guaranteed: requests equal limits)"
            } else {
                field
            }));
        }
    }
    if secure_access == Some(true) {
        return Err(reject_unsupported("secureAccess"));
    }
    if extensions
        .as_ref()
        .is_some_and(|extensions| !extensions.is_empty())
    {
        return Err(reject_unsupported("extensions"));
    }
    let (cpu_millicores, memory_mib) = match resource_limits {
        None => (None, None),
        Some(limits) => {
            let limit = |name: &str, value: Option<&Value>| -> Result<Option<i64>, Rejected> {
                let Some(value) = value else {
                    return Ok(None);
                };
                let Value::String(quantity) = value else {
                    return Ok(None);
                };
                let parsed = if name == "cpu" {
                    cpu_millicores(quantity)
                } else {
                    memory_mib(quantity)
                };
                parsed.map(Some).ok_or_else(|| {
                    reject(
                        StatusCode::BAD_REQUEST,
                        codes::INVALID_PARAMETER,
                        format!("resourceLimits.{name} is not a valid Kubernetes quantity"),
                    )
                })
            };
            for key in limits.keys() {
                if key != "cpu" && key != "memory" {
                    return Err(reject_unsupported(format!("resourceLimits.{key}")));
                }
            }
            (
                limit("cpu", limits.get("cpu"))?,
                limit("memory", limits.get("memory"))?,
            )
        }
    };

    Ok(CreateFields {
        request: OpensandboxCreateRequest {
            template_id: image_uri.unwrap_or_default().trim().to_string(),
            timeout_seconds: timeout,
            cpu_millicores,
            memory_mib,
            env: env.unwrap_or_default(),
            metadata: metadata.unwrap_or_default(),
        },
        entrypoint,
        metadata_present,
    })
}

/// renew-expiration 的请求体：`{"expiresAt": <datetime>}`，不许多余字段（上游 `extra="forbid"`）。
pub(crate) fn parse_renew(body: &Value) -> Result<DateTime<Utc>, Rejected> {
    let mut issues = Issues::default();
    let Value::Object(body) = body else {
        issues.push_typed(
            &["body"],
            "model_attributes_type",
            "Input should be a valid dictionary or object to extract fields from",
        );
        return Err(issues.rejected());
    };
    let expires_at = text(&mut issues, body.get("expiresAt"), &["body", "expiresAt"]);
    for key in body.keys() {
        if key != "expiresAt" {
            issues.push_typed(
                &["body", key.as_str()],
                "extra_forbidden",
                "Extra inputs are not permitted",
            );
        }
    }
    let Some(expires_at) = expires_at else {
        if body.get("expiresAt").is_none() {
            issues.push_typed(&["body", "expiresAt"], "missing", "Field required");
        }
        return Err(issues.rejected());
    };
    match parse_datetime(expires_at) {
        Some(at) if issues.is_empty() => Ok(at),
        Some(_) => Err(issues.rejected()),
        None => {
            issues.push_typed(
                &["body", "expiresAt"],
                "datetime_from_date_parsing_invalid",
                "Input should be a valid datetime, string doesn't match the expected format",
            );
            Err(issues.rejected())
        }
    }
}

/// metadata 合并补丁的请求体（上游 `Dict[str, Optional[str]]`）：值是字符串或 null。
/// 语法问题 → 422；保留前缀的键、不合法的键值 → 400（与 create 的 metadata 同一套规则）。
/// 与 FastAPI 的一处差异：类型错误的报告顺序是按键排序，不是请求体里的出现顺序。
pub(crate) fn parse_metadata_patch(
    body: &Value,
) -> Result<BTreeMap<String, Option<String>>, Rejected> {
    let mut issues = Issues::default();
    let Value::Object(map) = body else {
        issues.push_typed(&["body"], "dict_type", "Input should be a valid dictionary");
        return Err(issues.rejected());
    };
    let mut patch = BTreeMap::new();
    for (key, value) in map {
        match value {
            Value::String(text) => {
                patch.insert(key.clone(), Some(text.clone()));
            }
            Value::Null => {
                patch.insert(key.clone(), None);
            }
            _ => issues.push_typed(
                &["body", key],
                "string_type",
                "Input should be a valid string",
            ),
        }
    }
    if !issues.is_empty() {
        return Err(issues.rejected());
    }
    check_metadata_patch(&patch)?;
    Ok(patch)
}

/// RFC 3339（任意时区偏移、任意小数精度）；不带偏移的按 UTC（pydantic 的做法）。
pub(crate) fn parse_datetime(value: &str) -> Option<DateTime<Utc>> {
    if let Ok(at) = DateTime::parse_from_rfc3339(value) {
        return Some(at.with_timezone(&Utc));
    }
    NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S"))
        .or_else(|_| NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f"))
        .or_else(|_| NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S"))
        .ok()
        .map(|naive| naive.and_utc())
}
