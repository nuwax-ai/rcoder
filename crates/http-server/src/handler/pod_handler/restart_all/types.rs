//! `/computer/pod/restart-all` 的请求与响应类型。条目和汇总的形状来自
//! `shared_types::reconcile`，接口直接把它序列化出去。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use shared_types::{
    ReconcileItemRecord, ReconcileOperationKind, ReconcileOperationRecord,
    ReconcileOperationStatus, ReconcileSummary,
};
use utoipa::ToSchema;

/// JSON 布尔、`true`/`false`、整数（非零为真）都接受；空值按默认的 `true`。
///
/// 数字只认整数：`0.5`、`1.0` 这类读不出真假的值一律拒绝，不当成 `false`——对 `dry_run` 来说那就是执行。
fn flexible_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    match value {
        None | Some(serde_json::Value::Null) => Ok(true),
        Some(serde_json::Value::Bool(value)) => Ok(value),
        Some(serde_json::Value::Number(number)) => {
            // 非负整数按 u64 存，负数按 i64 存；浮点两种都取不出来。
            number
                .as_u64()
                .map(|number| number != 0)
                .or_else(|| number.as_i64().map(|number| number != 0))
                .ok_or_else(|| {
                    serde::de::Error::custom(format!("expected true or false, got {number}"))
                })
        }
        Some(serde_json::Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "" | "true" | "1" | "yes" => Ok(true),
            "false" | "0" | "no" => Ok(false),
            other => Err(serde::de::Error::custom(format!(
                "expected true or false, got {other:?}"
            ))),
        },
        Some(_) => Err(serde::de::Error::custom("expected true or false")),
    }
}

/// 字符串数组；单个字符串按逗号拆开（query 里只能传字符串）。空串等于没有给值。
///
/// 拆出来的空白项原样留着：给了值却一个非空项都没有，要由 [`Options::from_request`](super::Options::from_request)
/// 拒绝——在这里悄悄丢掉的话，一个筛选条件会变成"不限制"。
fn flexible_string_list<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    let items = match value {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(serde_json::Value::Array(items)) => items
            .into_iter()
            .map(|item| match item {
                serde_json::Value::String(text) => Ok(text),
                other => Err(serde::de::Error::custom(format!(
                    "expected a string, got {other}"
                ))),
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(serde_json::Value::String(text)) if text.is_empty() => Vec::new(),
        Some(serde_json::Value::String(text)) => text
            .split(',')
            .map(str::trim)
            .map(ToOwned::to_owned)
            .collect(),
        Some(_) => return Err(serde::de::Error::custom("expected a list of strings")),
    };
    Ok(items)
}

/// 非负整数；数字或数字字符串都接受（query 里只能传字符串）。
fn flexible_usize<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;

    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    match value {
        None | Some(serde_json::Value::Null) => Ok(0),
        Some(serde_json::Value::Number(number)) => number
            .as_u64()
            .and_then(|number| usize::try_from(number).ok())
            .ok_or_else(|| D::Error::custom("expected a non-negative integer")),
        Some(serde_json::Value::String(text)) => text.trim().parse::<usize>().map_err(|_| {
            D::Error::custom(format!("expected a non-negative integer, got {text:?}"))
        }),
        Some(_) => Err(D::Error::custom("expected a non-negative integer")),
    }
}

/// 批量追平请求。全部字段可省略；不带任何参数调用等于只看盘点和计划。
///
/// 不认识的键一律拒绝：拼写错误的筛选条件（`identifier` 而不是 `identifiers`）如果被悄悄丢掉，
/// 点名几个工作负载的请求就成了全部。
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RestartAllPodsRequest {
    /// 只盘点和计划、不重启任何容器；默认 true。接受 JSON 布尔、`true`/`false`、整数（非零为真），
    /// 其它值（如 `0.5`）按 400 拒绝
    #[serde(default = "default_true", deserialize_with = "flexible_bool")]
    pub dry_run: bool,
    /// 只处理镜像落后的沙箱；默认 true。取值规则同 `dry_run`。
    /// false 时范围内在运行的沙箱全部重启（判断不了的和已缩容到 0 的仍然不动）
    #[serde(default = "default_true", deserialize_with = "flexible_bool")]
    pub only_drifted: bool,
    /// 把平台环境变量的差异也算作需要追平；默认 false。只对三类 StatefulSet 沙箱有意义，
    /// UserApp 生产实例不做环境变量比较。取值规则同 `dry_run`
    #[serde(default, deserialize_with = "flexible_bool")]
    pub include_env_drift: bool,
    /// 跳过任务在跑的沙箱；默认 true。false 时不查任务状态，全部追平，供人工点名使用。
    /// 取值规则同 `dry_run`
    #[serde(default = "default_true", deserialize_with = "flexible_bool")]
    pub skip_busy: bool,
    /// 某个沙箱追平失败后继续处理其余的；默认 false（有失败即停）。取值规则同 `dry_run`
    #[serde(default, deserialize_with = "flexible_bool")]
    pub continue_on_failure: bool,
    /// 处理范围（服务类型名），可重复或逗号分隔；空表示 rcoder 创建的全部沙箱：
    /// computer-agent-runner、web-agent-runner、userapp-builder 和 userapp（生产实例）。
    /// 给了值却全是空白返回 400
    #[serde(default, deserialize_with = "flexible_string_list")]
    pub service_types: Vec<String>,
    /// 本次最多追平几个工作负载；0 表示不限
    #[serde(default, deserialize_with = "flexible_usize")]
    pub limit: usize,
    /// 只处理这些标识（computer 族为 user_id，web-agent-runner 为 project_id，
    /// userapp-builder 和生产实例为 app_id），可重复或逗号分隔；空表示不过滤。
    /// 给了值却全是空白按 400 拒绝——空集合等于不限制，不能让一次点名变成全部
    #[serde(default, deserialize_with = "flexible_string_list")]
    pub identifiers: Vec<String>,
}

impl Default for RestartAllPodsRequest {
    fn default() -> Self {
        Self {
            dry_run: true,
            only_drifted: true,
            include_env_drift: false,
            skip_busy: true,
            continue_on_failure: false,
            service_types: Vec::new(),
            limit: 0,
            identifiers: Vec::new(),
        }
    }
}

fn default_true() -> bool {
    true
}

/// 盘点和计划（只演练的响应，也是执行请求开始前算出的计划）
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RestartAllPodsResponse {
    /// 这次调用的操作 ID，结果可以按它查询
    pub operation_id: String,
    /// 恒为 "dry_run"
    pub mode: String,
    /// 范围内各服务类型当前配置的镜像，也就是追平后的镜像
    pub target_images: BTreeMap<String, String>,
    /// 范围内每个沙箱一项：分类、会不会追平、不追平的原因、环境变量差异提示
    pub items: Vec<ReconcileItemRecord>,
    pub summary: ReconcileSummary,
}

/// 执行已受理。结果按操作 ID 查询。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RestartAllAccepted {
    pub operation_id: String,
    /// 结果查询地址
    pub status_url: String,
    /// 受理时的计划汇总：将追平几个、跳过几个
    pub summary: ReconcileSummary,
}

/// 一次操作的情况。`running` 且持有它的 rcoder 已经不在的记录，`status` 报 `interrupted`，
/// `recorded_status` 保留记录里存的值。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RestartAllOperation {
    pub operation_id: String,
    /// `dry_run` 或 `execute`
    pub kind: ReconcileOperationKind,
    /// 查询时报的状态：`planned` / `running` / `succeeded` / `failed` / `incomplete` / `interrupted`
    pub status: ReconcileOperationStatus,
    /// 记录里存的状态：`planned` / `running` / `succeeded` / `failed` / `incomplete` / `interrupted`
    pub recorded_status: ReconcileOperationStatus,
    /// 记录是 `running`，但已超过心跳时限没有更新
    pub stale_running: bool,
    /// 调用时的参数
    pub params: serde_json::Value,
    pub requested_at: chrono::DateTime<chrono::Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub target_images: BTreeMap<String, String>,
    pub items: Vec<ReconcileItemRecord>,
    pub summary: ReconcileSummary,
}

impl RestartAllOperation {
    pub fn view(record: &ReconcileOperationRecord, now: chrono::DateTime<chrono::Utc>) -> Self {
        let stale_running = record.is_stale_running(now);
        let status = if stale_running {
            ReconcileOperationStatus::Interrupted
        } else {
            record.status
        };
        Self {
            operation_id: record.operation_id.clone(),
            kind: record.kind,
            status,
            recorded_status: record.status,
            stale_running,
            params: record.params.clone(),
            requested_at: record.requested_at,
            started_at: record.started_at,
            finished_at: record.finished_at,
            updated_at: record.updated_at,
            target_images: record.target_images.clone(),
            summary: record.summary(),
            items: record.items.clone(),
        }
    }
}
