//! `/computer/pod/restart-all`：批量重启 rcoder 创建的容器，把镜像对齐到当前配置。
//!
//! 给发版后手动调用。默认只出计划；确认后按计划逐个重启，单个失败不影响其余。
//! 重启逻辑与 `/computer/pod/restart` 共用（见 [`super::restart`]）。
//!
//! - 哪些要重启：模板镜像与运行时当前配置不一致的工作负载，按创建时间从旧到新。
//! - 规格不变：普通 agent 的 limits 从现有容器反推并预演，对不上就不动它；requests
//!   按平台当前策略重算。userApp 开发容器的重启路径自己原样保留 `resources`。
//! - 动手之前复核：清单是开头读的一次快照，轮到某个工作负载时重读一遍（普通 agent 在独占准入
//!   之下，userApp 开发容器在提交之前）；现场和计划对不上（被别的操作重建、换了身份、改了 limits、
//!   缩容或删掉）就不动它，报告里写明原因，再调一次会按新状态处理。计划之后被停掉的开发容器
//!   不会被这次批量重启重新拉起。
//! - 可重入：已对齐的会被跳过，中途断开后重跑即可续上。
//! - 同步分批：`limit` 限制单次数量，循环调用到 `summary.remaining` 为 0。
//!
//! 重启会打断该容器里正在进行的会话。

mod execute;
mod plan;
#[cfg(test)]
mod plan_tests;
mod review;
#[cfg(test)]
mod review_tests;
#[cfg(test)]
mod tests;
mod types;

use std::sync::Arc;

use axum::extract::{Request, State};
use tracing::instrument;

use crate::AppError;
use crate::router::AppState;
use plan::Options;
use shared_types::HttpResult;

pub use types::*;

/// 请求体上限：这个接口的请求只有几个标量。
const MAX_REQUEST_BYTES: usize = 64 * 1024;

/// 批量重启 rcoder 创建的容器并对齐镜像
///
/// 不带任何参数调用等于只看计划（`dry_run=true`）。参数可以放 JSON body，也可以放
/// query string。
///
/// 执行时每个工作负载在动手之前都会复核现场（普通 agent 在独占准入之下、停旧实例之前重读；
/// userApp 开发容器在提交重启之前重读）：与计划对不上的（已被别的操作重建、换了身份、改了 limits、
/// 缩容到 0 或已删除）不动它，报告为 `skip_aligned` / `skip_changed` / `skip_stopped` / `skip_gone`，
/// 再调一次会按新状态处理。
#[utoipa::path(
    post,
    path = "/computer/pod/restart-all",
    request_body(content = RestartAllPodsRequest, description = "批量重启请求；全部字段可省略"),
    params(
        ("dry_run" = Option<bool>, Query, description = "只出计划、不重启任何容器；默认 true。接受 JSON 布尔、true/false、整数（非零为真）；其它值（如 0.5）返回 400"),
        ("only_drifted" = Option<bool>, Query, description = "只处理镜像与当前配置不一致的工作负载；默认 true。取值规则同 dry_run"),
        ("service_types" = Option<Vec<String>>, Query, description = "处理范围（服务类型名），可重复或逗号分隔；空表示 computer-agent-runner 与 userapp-builder。给了值却全是空白返回 400"),
        ("limit" = Option<usize>, Query, description = "本次最多重启几个工作负载；0 表示不限"),
        ("identifiers" = Option<Vec<String>>, Query, description = "只处理这些标识（computer 族为 user_id，userapp-builder 为 app_id），可重复或逗号分隔；空表示不过滤。给了值却全是空白返回 400，不当成不过滤")
    ),
    responses(
        (status = 200, description = "计划（dry_run）或执行结果", body = HttpResult<RestartAllPodsResponse>),
        (status = 400, description = "请求参数无效", body = HttpResult<String>),
        (status = 401, description = "API Key 鉴权失败", body = HttpResult<String>),
        (status = 503, description = "运行时不支持（如 Docker 模式）或工作负载清单读取失败", body = HttpResult<String>),
        (status = 500, description = "服务器内部错误", body = HttpResult<String>)
    ),
    tag = "pod",
    operation_id = "pod_restart_all"
)]
#[instrument(skip_all)]
pub async fn pod_restart_all(
    State(state): State<Arc<AppState>>,
    request: Request,
) -> Result<HttpResult<RestartAllPodsResponse>, AppError> {
    let request = read_request(request).await?;
    let options =
        Options::from_request(&request).map_err(|message| AppError::bad_request(&message))?;
    execute::run(
        state,
        request.dry_run,
        &options,
        &execute::LiveRestarter::new(options.only_drifted),
    )
    .await
}

/// 请求参数可来自 query string、JSON body 或两者（body 优先），都没有时取默认值。
async fn read_request(request: Request) -> Result<RestartAllPodsRequest, AppError> {
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_REQUEST_BYTES)
        .await
        .map_err(|error| AppError::bad_request(&format!("read request body: {error}")))?;
    let mut fields = serde_json::Map::new();
    if let Some(query) = parts.uri.query() {
        for (key, value) in serde_urlencoded::from_bytes::<Vec<(String, String)>>(query.as_bytes())
            .map_err(|error| AppError::bad_request(&format!("invalid query string: {error}")))?
        {
            let value = serde_json::Value::String(value);
            match fields.get_mut(&key) {
                // 同名参数出现多次：收集成数组（identifiers=a&identifiers=b）。
                Some(serde_json::Value::Array(values)) => values.push(value),
                Some(existing) => {
                    *existing = serde_json::Value::Array(vec![existing.take(), value])
                }
                None => {
                    fields.insert(key, value);
                }
            }
        }
    }
    if !bytes.is_empty() {
        let body: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
            AppError::bad_request(&format!("request body is not JSON: {error}"))
        })?;
        let serde_json::Value::Object(object) = body else {
            return Err(AppError::bad_request("request body must be a JSON object"));
        };
        fields.extend(object);
    }
    serde_json::from_value(serde_json::Value::Object(fields))
        .map_err(|error| AppError::bad_request(&format!("invalid request: {error}")))
}
