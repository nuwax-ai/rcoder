//! `/computer/pod/restart-all` 的请求与响应类型。

use std::collections::BTreeMap;

use container_runtime_api::ManagedWorkload;
use serde::{Deserialize, Serialize};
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

/// 批量重启请求。全部字段可省略；不带任何参数调用等于只看计划。
///
/// 不认识的键一律拒绝：拼写错误的筛选条件（`identifier` 而不是 `identifiers`）如果被悄悄丢掉，
/// 点名几个工作负载的请求就成了全部。
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RestartAllPodsRequest {
    /// 只出计划、不重启任何容器；默认 true。接受 JSON 布尔、`true`/`false`、整数（非零为真），
    /// 其它值（如 `0.5`）按 400 拒绝
    #[serde(default = "default_true", deserialize_with = "flexible_bool")]
    pub dry_run: bool,
    /// 只处理镜像与当前配置不一致的工作负载；默认 true。取值规则同 `dry_run`
    #[serde(default = "default_true", deserialize_with = "flexible_bool")]
    pub only_drifted: bool,
    /// 处理范围（服务类型名）；空表示 computer-agent-runner 与 userapp-builder。给了值却全是空白按 400 拒绝
    #[serde(default, deserialize_with = "flexible_string_list")]
    pub service_types: Vec<String>,
    /// 本次最多重启几个工作负载；0 表示不限
    #[serde(default, deserialize_with = "flexible_usize")]
    pub limit: usize,
    /// 只处理这些标识（computer 族为 user_id，userapp-builder 为 app_id）；空表示不过滤。
    /// 给了值却全是空白按 400 拒绝——空集合等于不限制，不能让一次点名变成全部
    #[serde(default, deserialize_with = "flexible_string_list")]
    pub identifiers: Vec<String>,
}

impl Default for RestartAllPodsRequest {
    fn default() -> Self {
        Self {
            dry_run: true,
            only_drifted: true,
            service_types: Vec::new(),
            limit: 0,
            identifiers: Vec::new(),
        }
    }
}

fn default_true() -> bool {
    true
}

/// 批量重启响应
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RestartAllPodsResponse {
    /// "dry_run"：只出了计划；"execute"：已按计划重启
    pub mode: String,
    /// 范围内各服务类型当前配置的镜像，也就是重启后的镜像
    pub target_images: BTreeMap<String, String>,
    /// 范围内每个工作负载一项
    pub items: Vec<RestartAllPodsItem>,
    pub summary: RestartAllPodsSummary,
}

/// 单个工作负载的处理情况
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RestartAllPodsItem {
    /// 工作负载名（StatefulSet 名）
    pub name: String,
    /// 服务类型
    pub service_type: String,
    /// 标识：computer 族为 user_id（共享容器为 pod_id），userapp-builder 为 app_id
    pub identifier: String,
    /// 重启前是否有副本在跑
    pub running: bool,
    /// 重启前的镜像
    pub current_image: String,
    /// 当前配置的镜像
    pub target_image: String,
    /// 镜像是否与当前配置不一致
    pub drifted: bool,
    /// 重启前的 limits
    pub limits: BTreeMap<String, String>,
    /// 对这个工作负载做了什么：restart（已重启或计划重启）、skip_aligned（镜像已一致）、
    /// skip_not_selected（不在 identifiers 里）、skip_stopped（已缩容到 0）、
    /// skip_spec_unverifiable（无法保证 limits 不变）、skip_limit（超出本次数量）、
    /// skip_invalid（身份信息不完整）、skip_gone（动手之前复核时工作负载已经不在）、
    /// skip_changed（动手之前复核时现场与计划对不上：换了身份、改了 limits，或者被删掉重建过）。
    /// skip_aligned / skip_stopped 也可能出自动手之前的复核，原因写在 `reason` 里；
    /// 因复核被叫停的条目，`running` / `current_image` / `drifted` / `limits` 写的是复核时的现场
    pub action: String,
    /// 被跳过的原因；只有 skip_* 时有
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// 重启结果；execute 模式下 action=restart 时有
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<RestartAllPodsResult>,
}

impl RestartAllPodsItem {
    pub(super) fn described(workload: &ManagedWorkload) -> Self {
        Self {
            name: workload.name.clone(),
            service_type: workload.service_type.to_string(),
            identifier: workload.identifier.clone(),
            running: workload.running(),
            current_image: workload.image.clone(),
            target_image: workload.desired_image.clone(),
            drifted: workload.drifted(),
            limits: workload.limits.clone(),
            action: String::new(),
            reason: None,
            result: None,
        }
    }

    /// 按重读到的现场改写"现状"四项（是否在跑、镜像、是否漂移、limits）。
    ///
    /// 计划之后现场变了的那个，报告里写此刻的样子，不写计划时的快照：否则会出现
    /// `drifted: true` 配 `skip_aligned` 这种自相矛盾的条目，`summary.drifted` 也跟着数错。
    /// 工作负载已经不在了就是没在跑。
    pub(super) fn showing(mut self, current: Option<&ManagedWorkload>) -> Self {
        match current {
            Some(current) => {
                self.running = current.running();
                self.current_image = current.image.clone();
                self.drifted = current.drifted();
                self.limits = current.limits.clone();
            }
            None => self.running = false,
        }
        self
    }

    pub(super) fn skipped(mut self, action: &str, reason: impl Into<String>) -> Self {
        self.action = action.to_string();
        self.reason = Some(reason.into());
        self
    }

    pub(super) fn planned(mut self) -> Self {
        self.action = super::execute::ACTION_RESTART.to_string();
        self
    }
}

/// 重启结果
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RestartAllPodsResult {
    /// "ok"：重启成功且回读核对通过；"failed"：重启报错，或回读核对不通过
    pub status: String,
    pub message: String,
    /// 回读核对：镜像已是目标镜像，且 limits 与重启前逐项相等
    pub spec_preserved: bool,
    /// 重启前后数值有变化的 requests，写成 `<旧> -> <新>`。requests 按平台当前策略重算，
    /// 不算规格变化
    pub requests_changed: BTreeMap<String, String>,
}

/// 汇总
#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct RestartAllPodsSummary {
    /// 范围内的工作负载数
    pub total: usize,
    /// 其中镜像与当前配置不一致的
    pub drifted: usize,
    /// 重启成功且回读核对通过的
    pub restarted: usize,
    /// 重启报错或回读核对不通过的
    pub failed: usize,
    /// 因其它原因没有重启的（已一致、不在范围内、已停止、规格无法保证、身份不完整、
    /// 动手之前复核时现场已变）
    pub skipped: usize,
    /// 仅因超出本次数量而没有重启的；再调一次会处理它们
    pub remaining: usize,
}
