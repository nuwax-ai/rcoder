//! wire DTO 与映射：字段名、时间格式都与钉版 release-1.2.1 一致（诊断三个接口对照的是
//! rc.4 的 `specs/diagnostic-api.yml`，SDK 1.2.1 的诊断客户端就是按它生成的）。
//!
//! 上游的路由开了 `response_model_exclude_none`：值为 null 的字段不出现在响应里。

use std::collections::BTreeMap;

use chrono::{DateTime, SecondsFormat, Utc};
use percent_encoding::percent_decode_str;
use shared_types::sandbox::{OpensandboxInstanceState, OpensandboxSandboxView};
use utoipa::ToSchema;

use crate::error::Issues;
use crate::validation::{DEFAULT_ENTRYPOINT, PLATFORM_ARCH, PLATFORM_OS};

/// 上游 `SandboxStatus`。本平台不会返回 `reason` / `message`，所以不出现。
#[derive(Debug, Clone, serde::Serialize, ToSchema)]
pub struct StatusWire {
    /// `Pending` / `Running` / `Stopping` / `Terminated` / `Failed`。
    pub state: String,
    /// 最近一次状态迁移的时刻（RFC3339）。
    #[serde(rename = "lastTransitionAt", skip_serializing_if = "Option::is_none")]
    pub last_transition_at: Option<String>,
}

/// 上游 `ImageSpec`：回的是实际使用的容器镜像。
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct ImageWire {
    pub uri: String,
}

/// 上游 `PlatformSpec`：沙箱实际运行的平台。
#[derive(Debug, Clone, serde::Serialize, ToSchema)]
pub struct PlatformWire {
    /// 恒为 `linux`。
    pub os: &'static str,
    /// 恒为 `amd64`。
    pub arch: &'static str,
}

impl PlatformWire {
    /// 上游回显的是"请求或工作负载模板的平台约束"。本平台只有 linux/amd64，写别的值在校验时
    /// 就被拒了，所以 create 的回显与查询、列表项一样，都取它（请求里写的是 `Linux` / `AMD64`
    /// 也归一成小写）。
    pub(crate) fn current() -> Self {
        Self {
            os: PLATFORM_OS,
            arch: PLATFORM_ARCH,
        }
    }
}

/// 上游 `Sandbox`（查询与列表项）。
#[derive(Debug, serde::Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SandboxWire {
    pub id: String,
    pub image: ImageWire,
    pub platform: PlatformWire,
    pub status: StatusWire,
    /// 没有元数据时不出现。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BTreeMap<String, String>>,
    pub entrypoint: Vec<String>,
    /// RFC3339；已撤销的实例没有。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    pub created_at: String,
}

/// 上游 `CreateSandboxResponse`。`entrypoint` 是钉版 SDK 1.2.1 的必填字段，必须带。
#[derive(Debug, serde::Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateResponseWire {
    pub id: String,
    pub status: StatusWire,
    /// 请求里带了 `metadata` 就原样回显（哪怕是空对象），没带就不出现。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BTreeMap<String, String>>,
    pub platform: PlatformWire,
    pub entrypoint: Vec<String>,
    /// RFC3339。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    pub created_at: String,
}

#[derive(Debug, serde::Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PaginationWire {
    pub page: u32,
    pub page_size: u32,
    pub total_items: u64,
    pub total_pages: u64,
    pub has_next_page: bool,
}

/// 上游 `ListSandboxesResponse`。
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct ListResponseWire {
    pub items: Vec<SandboxWire>,
    pub pagination: PaginationWire,
}

#[derive(Debug, serde::Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RenewResponseWire {
    pub expires_at: String,
}

/// 上游 `Endpoint`。
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct EndpointWire {
    /// 不带 scheme：`<authority>/sandboxes/{id}/port/{port}`。
    pub endpoint: String,
    /// 访问该端点必须带的头：`OpenSandbox-Secure-Access` = 代理凭据。
    pub headers: BTreeMap<String, String>,
}

/// 上游 `DiagnosticContextResponse`：定位沙箱所在的运行后端，不碰集群。
#[derive(Debug, serde::Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticContextWire {
    pub sandbox_id: String,
    /// 上游的生命周期状态名；不可用时省略。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// 本平台恒为 `kubernetes`。
    pub backend_type: String,
    /// 后端自定义的标识：`namespace`、`podName`，拿到 uid 之后还有 `podUid`。
    pub backend_identifiers: BTreeMap<String, String>,
}

/// 上游 `DiagnosticContentResponse`：诊断正文的描述。本平台一律内联（`delivery: inline`）。
#[derive(Debug, serde::Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticContentWire {
    pub sandbox_id: String,
    /// `logs` 或 `events`。
    pub kind: String,
    /// 归一化之后的 scope（去首尾空白、小写）。
    pub scope: String,
    /// 恒为 `inline`。
    pub delivery: &'static str,
    /// 恒为 `text/plain; charset=utf-8`。
    pub content_type: &'static str,
    /// 纯文本正文。行数有上限（日志 100 行、事件 50 行），不是完整内容。
    pub content: String,
    /// 正文的 UTF-8 字节数。
    pub content_length: usize,
    /// 正文是否被截断。
    pub truncated: bool,
    /// 关于完整性的非致命提示；没有时不出现。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// create 请求体里用得到的部分（只作文档；解码与校验在 `validation` 里手工做）。
#[derive(Debug, serde::Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateSandboxBody {
    /// 容器镜像规格。`uri` 填平台登记的模板 id（如 `osb-base`）；`auth` 不支持。
    pub image: ImageSpecBody,
    /// 存活秒数，下限 60、上限取模板；省略时取模板上限。
    pub timeout: Option<i64>,
    /// Kubernetes 数量：`cpu` 如 `1` / `500m`，`memory` 如 `2Gi` / `512Mi`；省略时取模板默认规格。
    pub resource_limits: Option<BTreeMap<String, String>>,
    /// 注入沙箱的环境变量；值为 null 表示不设。
    #[schema(value_type = Option<BTreeMap<String, Option<String>>>)]
    pub env: Option<BTreeMap<String, Option<String>>>,
    /// 元数据：按 Kubernetes label 的规则校验键值。
    pub metadata: Option<BTreeMap<String, String>>,
    /// 只接受 `["tail","-f","/dev/null"]`；省略时同此。
    pub entrypoint: Option<Vec<String>>,
    /// 平台：`{"os":"linux","arch":"amd64"}`，或省略。响应里回显沙箱实际运行的平台。
    #[schema(value_type = Option<BTreeMap<String, String>>)]
    pub platform: Option<serde_json::Value>,
}

/// `image` 字段。
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct ImageSpecBody {
    pub uri: String,
    /// 不支持私有仓库凭据：镜像由运维登记成模板。
    #[schema(value_type = Option<BTreeMap<String, String>>)]
    pub auth: Option<serde_json::Value>,
}

/// pydantic 的写法：UTC、`Z` 结尾；微秒为 0 时不带小数部分。
pub(crate) fn rfc3339(at: DateTime<Utc>) -> String {
    let seconds_format = if at.timestamp_subsec_nanos() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    at.to_rfc3339_opts(seconds_format, true)
}

pub(crate) fn wire_state(state: OpensandboxInstanceState) -> &'static str {
    match state {
        OpensandboxInstanceState::Pending => "Pending",
        OpensandboxInstanceState::Running => "Running",
        // 还没被认领的保温实例到不了门面（核心按"不存在"处理）。上游没有这个状态名；
        // 真到了也不杜撰一个，按"还没就绪"回。
        OpensandboxInstanceState::WarmReady => "Pending",
        OpensandboxInstanceState::Stopping => "Stopping",
        OpensandboxInstanceState::Terminated => "Terminated",
        OpensandboxInstanceState::Failed => "Failed",
    }
}

pub(crate) fn status_wire(view: &OpensandboxSandboxView) -> StatusWire {
    StatusWire {
        state: wire_state(view.state).to_string(),
        last_transition_at: view.ready_at.or(Some(view.created_at)).map(rfc3339),
    }
}

fn default_entrypoint() -> Vec<String> {
    DEFAULT_ENTRYPOINT
        .iter()
        .map(|part| part.to_string())
        .collect()
}

/// 查询与列表项的 `Sandbox`。
pub(crate) fn sandbox_wire(view: &OpensandboxSandboxView) -> SandboxWire {
    SandboxWire {
        id: view.id.clone(),
        image: ImageWire {
            uri: view.image.clone(),
        },
        platform: PlatformWire::current(),
        status: status_wire(view),
        metadata: (!view.metadata.is_empty()).then(|| view.metadata.clone()),
        entrypoint: default_entrypoint(),
        expires_at: view.expires_at.map(rfc3339),
        created_at: rfc3339(view.created_at),
    }
}

/// 查询串拆成解码后的键值对（`+` 当空格，与 Starlette 一致）；没有 `=` 的段值按空串。
pub(crate) fn query_pairs(query: Option<&str>) -> Vec<(String, String)> {
    query
        .unwrap_or_default()
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (form_decode(name), form_decode(value))
        })
        .collect()
}

/// `application/x-www-form-urlencoded` 的解码：只解百分号、`+` 作空格；解不出 UTF-8 就原样返回。
pub(crate) fn form_decode(value: &str) -> String {
    percent_decode_str(&value.replace('+', " "))
        .decode_utf8()
        .map(|decoded| decoded.into_owned())
        .unwrap_or_else(|_| value.to_string())
}

/// 分页参数（上游 `page: int = Query(1, ge=1)`、`pageSize: int = Query(20, ge=1, le=200)`）。
/// 不合法时记一笔并返回缺省值：调用方见到问题就不会再往下走。
/// 重复出现时取最后一个（Starlette 对标量查询参数的取法）。
pub(crate) fn pagination(
    pairs: &[(String, String)],
    name: &str,
    default: u32,
    maximum: u32,
    issues: &mut Issues,
) -> u32 {
    let Some((_, raw)) = pairs.iter().rev().find(|(key, _)| key == name) else {
        return default;
    };
    match raw.parse::<i64>() {
        Ok(value) if value >= 1 && value <= i64::from(maximum) => value as u32,
        Ok(value) => {
            issues.push_typed(
                &["query", name],
                "greater_than_or_equal",
                format!(
                    "Input should be greater than or equal to 1 and less than or equal to {maximum}, got {value}"
                ),
            );
            default
        }
        Err(_) => {
            issues.push_typed(
                &["query", name],
                "int_parsing",
                "Input should be a valid integer, unable to parse input as an integer",
            );
            default
        }
    }
}

/// FastAPI 的布尔查询参数。
pub(crate) fn query_bool(raw: &str, name: &str, issues: &mut Issues) -> Option<bool> {
    match raw.to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" | "" => Some(false),
        _ => {
            issues.push_typed(
                &["query", name],
                "bool_parsing",
                "Input should be a valid boolean, unable to parse input as a boolean",
            );
            None
        }
    }
}

/// 必填的字符串查询参数（上游 `scope: str = Query(...)`）：没带 → 422 `missing`；
/// 重复出现时取最后一个（与标量查询参数的取法一致）。
pub(crate) fn required_query(
    pairs: &[(String, String)],
    name: &str,
    issues: &mut Issues,
) -> Option<String> {
    match pairs.iter().rev().find(|(key, _)| key == name) {
        Some((_, value)) => Some(value.clone()),
        None => {
            issues.push_typed(&["query", name], "missing", "Field required");
            None
        }
    }
}

/// 上游：`metadata` 是一段 `k=v&k2=v2`；有解析不了的段（没有 `=`）回 400。
/// `Err` 里是解析不了的那一段。
pub(crate) fn metadata_filter(pairs: &[(String, String)]) -> Result<Vec<(String, String)>, String> {
    let Some((_, raw)) = pairs.iter().rev().find(|(key, _)| key == "metadata") else {
        return Ok(Vec::new());
    };
    let mut filters = Vec::new();
    for pair in raw.split('&').filter(|pair| !pair.is_empty()) {
        match pair.split_once('=') {
            Some((key, value)) => filters.push((form_decode(key), form_decode(value))),
            None => return Err(pair.to_string()),
        }
    }
    Ok(filters)
}
