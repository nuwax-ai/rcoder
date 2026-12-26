//! `/computer/pod/restart-all`：把镜像落后于当前配置的沙箱追平到当前镜像。
//!
//! 给运维在大版本升级之后、或者很久没追平的时候，在夜间手动调用一次。
//!
//! - 哪些要追平：镜像落后且在运行的（computer-agent-runner、web-agent-runner、
//!   userapp-builder 和 UserApp 生产实例四类）。镜像一致的不动。默认只演练。
//! - 跳过谁：只跳过任务在跑的。页面开着、有保活、连着终端或桌面的照样重启。
//!   创建未满保护期的、未就绪的、另一个操作正持有准入的也跳过。
//! - 怎么做：逐个追平，上一个就绪并核对通过才开始下一个。有失败即停。
//!   重启复用 `/computer/pod/restart` 的同一段逻辑，limits 原样保留，数据卷不动。
//! - 结果：调用立即返回操作 ID，按 ID 查询，任何副本都能查到。记录落存储后端，
//!   保留 30 天。
//!
//! 两种部署形态都支持。K8s 上的工作负载是 StatefulSet 和 Deployment，数据卷是 PVC；
//! Docker Compose 上是 rcoder 直接创建的容器，数据在主机目录和 Docker 卷里。
//!
//! 重启会打断沙箱里正在进行的会话；生产实例重启期间短暂不可用（Deployment 是 Recreate，
//! Docker 是停掉再建）。必须等 rcoder 的全部副本升级完成之后再调用：旧副本按旧配置判断。

mod env_hints;
mod execute;
mod operation;
mod plan;
mod review;
mod types;

#[cfg(all(test, feature = "userapp-turso"))]
mod tests;

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::response::IntoResponse;
use chrono::Utc;
use shared_types::{AppError, HttpResult, ReconcileOperationKind, ReconcileOperationStatus};
use tracing::{info, instrument, warn};

use crate::router::AppState;
use plan::Options;

pub use types::*;

/// 请求体上限：这个接口的请求只有几个标量和两份短清单。
const MAX_REQUEST_BYTES: usize = 64 * 1024;
const OPERATION_PATH: &str = "/computer/pod/restart-all/operations/";

/// 批量重启 rcoder 创建的沙箱并把镜像对齐到当前配置
///
/// 不带任何参数调用等于只看盘点和计划（`dry_run=true`）。参数可以放 JSON body，也可以放
/// query string。只演练返回 200 和计划；`dry_run=false` 立即返回 202 和操作 ID，
/// 结果按 `/computer/pod/restart-all/operations/{operation_id}` 查询。
///
/// 执行时每个沙箱在动手之前都会复核现场：轮到它时读不到、和计划对不上（已被别的操作重建、
/// 换了身份、改了 limits、停止或删掉）、任务在跑或任务状态判断不了，都不动它，结果里写明原因。
/// 默认有失败即停，后面的沙箱记为待处理；重跑一次会按当时的状态重新计划。
#[utoipa::path(
    post,
    path = "/computer/pod/restart-all",
    request_body(content = RestartAllPodsRequest, description = "批量追平请求；全部字段可省略"),
    params(
        ("dry_run" = Option<bool>, Query, description = "只盘点和计划、不重启任何沙箱；默认 true。接受 JSON 布尔、true/false、整数（非零为真）；其它值（如 0.5）返回 400"),
        ("only_drifted" = Option<bool>, Query, description = "只处理镜像落后的沙箱；默认 true。取值规则同 dry_run"),
        ("include_env_drift" = Option<bool>, Query, description = "把平台环境变量的差异也算作需要追平；默认 false。只对三类 agent 沙箱有意义"),
        ("skip_busy" = Option<bool>, Query, description = "跳过任务在跑的沙箱；默认 true。false 时全部追平，供人工点名使用"),
        ("continue_on_failure" = Option<bool>, Query, description = "某个沙箱追平失败后继续处理其余的；默认 false（有失败即停）"),
        ("service_types" = Option<Vec<String>>, Query, description = "处理范围（服务类型名），可重复或逗号分隔；空表示 rcoder 创建的全部沙箱。给了值却全是空白返回 400"),
        ("limit" = Option<usize>, Query, description = "本次最多追平几个沙箱；0 表示不限"),
        ("identifiers" = Option<Vec<String>>, Query, description = "只处理这些标识（computer 族为 user_id，web-agent-runner 为 project_id，userapp 两类为 app_id），可重复或逗号分隔；空表示不过滤。给了值却全是空白返回 400，不当成不过滤")
    ),
    responses(
        (status = 200, description = "只演练：盘点和计划", body = HttpResult<RestartAllPodsResponse>),
        (status = 202, description = "执行已受理，按操作 ID 查询结果", body = HttpResult<RestartAllAccepted>),
        (status = 400, description = "请求参数无效", body = HttpResult<String>),
        (status = 401, description = "API Key 鉴权失败", body = HttpResult<String>),
        (status = 409, description = "另一个追平正在执行", body = HttpResult<String>),
        (status = 503, description = "运行时不提供沙箱清单，或工作负载清单读取失败", body = HttpResult<String>),
        (status = 500, description = "服务器内部错误", body = HttpResult<String>)
    ),
    tag = "pod",
    operation_id = "pod_restart_all"
)]
#[instrument(skip_all)]
pub async fn pod_restart_all(
    State(state): State<Arc<AppState>>,
    request: Request,
) -> Result<axum::response::Response, AppError> {
    let request = read_request(request).await?;
    let options =
        Options::from_request(&request).map_err(|message| AppError::bad_request(&message))?;
    let Some(store) = state.reconcile_store().cloned() else {
        return Err(store_unsupported());
    };
    let probe = execute::production_probe(&state);
    let (entries, items, target_images) = execute::make_plan(&state, &probe, &options).await?;
    rcoder_telemetry::prometheus::set_sandbox_reconcile_stale(
        items
            .iter()
            .filter(|item| item.state == shared_types::ReconcileWorkloadState::Stale)
            .count() as u64,
    );
    let params = serde_json::to_value(&request).unwrap_or(serde_json::Value::Null);
    let summary = shared_types::ReconcileSummary::of(&items);
    if request.dry_run {
        let mut record = operation::new_record(
            ReconcileOperationKind::DryRun,
            params,
            target_images,
            items.clone(),
        );
        record.status = ReconcileOperationStatus::Planned;
        record.finished_at = Some(Utc::now());
        store
            .insert(&record)
            .await
            .map_err(|error| execute::store_unavailable(&error))?;
        state.projects.prune_reconcile_operations().await;
        info!(operation_id = %record.operation_id, stale = summary.stale, "[POD_RESTART_ALL] dry run planned");
        return Ok((
            axum::http::StatusCode::OK,
            HttpResult::success(RestartAllPodsResponse {
                operation_id: record.operation_id,
                mode: "dry_run".to_string(),
                target_images: record.target_images.clone(),
                items: record.items.clone(),
                summary,
            }),
        )
            .into_response());
    }

    // 互斥：整个集群同一时刻只有一个追平在执行。
    let admission = match state.acquire_reconcile_admission().await {
        Ok(admission) => admission,
        Err(reason) => {
            // 锁被别人拿着：有还在刷新的 running 记录就是它在跑；没有就是准入自己出了问题。
            let running = store.running().await;
            let running = match running {
                Ok(running) => running
                    .into_iter()
                    .find(|record| !record.is_stale_running(Utc::now())),
                Err(error) => {
                    // 读不到记录分不清有没有人在跑。带着两处原因报不可用，不说有人在跑。
                    return Err(admission_unavailable(&format!(
                        "{reason}; running operations could not be read: {error}"
                    )));
                }
            };
            return Err(match running {
                Some(record) => AppError::conflict(&format!(
                    "another image reconcile is running (operation {}); query it or retry after it finishes",
                    record.operation_id
                )),
                None => admission_unavailable(&reason),
            });
        }
    };
    // 锁是空闲的：还留在 running 的记录，持有它的进程已经不在。
    let leftovers = store.running().await;
    match leftovers {
        Ok(leftovers) => {
            for mut stale in leftovers {
                info!(operation_id = %stale.operation_id, "[POD_RESTART_ALL] a run left without an owner is marked interrupted");
                stale.status = ReconcileOperationStatus::Interrupted;
                stale.finished_at = Some(Utc::now());
                operation::persist(store.as_ref(), &mut stale).await;
            }
        }
        Err(error) => warn!(
            %error,
            "[POD_RESTART_ALL] leftover running records could not be read; they stay as they are"
        ),
    }
    // 先确认服务还在接单，再落记录：关机中途被拒的话，不会留下一条没有主人的 running 记录，
    // 准入也随守卫一起放开。
    let flight = crate::handler::utils::owned_operation_flight(&state)?;
    let mut record = operation::new_record(
        ReconcileOperationKind::Execute,
        params,
        target_images,
        items,
    );
    record.started_at = Some(Utc::now());
    store
        .insert(&record)
        .await
        .map_err(|error| execute::store_unavailable(&error))?;
    state.projects.prune_reconcile_operations().await;
    let operation_id = record.operation_id.clone();
    info!(operation_id = %operation_id, restarted_planned = summary.pending, skipped = summary.skipped, "[POD_RESTART_ALL] execution accepted");

    let readiness =
        tokio::time::Duration::from_secs(state.config.sandbox_reconcile.readiness_timeout_seconds);
    let ctx = execute::RunContext {
        state: state.clone(),
        options,
        restarter: Arc::new(execute::LiveRestarter),
        probe,
        store: store.clone(),
        entries,
        readiness_timeout: readiness,
        poll_interval: execute::READY_POLL_INTERVAL,
    };
    crate::handler::utils::spawn_owned_operation(flight, async move {
        execute::execute_run(ctx, record, admission).await;
    });
    Ok((
        axum::http::StatusCode::ACCEPTED,
        HttpResult::success(RestartAllAccepted {
            operation_id: operation_id.clone(),
            status_url: format!("{OPERATION_PATH}{operation_id}"),
            summary,
        }),
    )
        .into_response())
}

/// 查询一次追平操作的结果
///
/// `running` 的记录如果超过 3 分钟没有更新，按 `interrupted` 报告，`recorded_status`
/// 仍是记录里存的值。
#[utoipa::path(
    get,
    path = "/computer/pod/restart-all/operations/{operation_id}",
    params(("operation_id" = String, Path, description = "操作 ID")),
    responses(
        (status = 200, description = "操作记录", body = HttpResult<RestartAllOperation>),
        (status = 401, description = "API Key 鉴权失败", body = HttpResult<String>),
        (status = 404, description = "操作 ID 不存在", body = HttpResult<String>),
        (status = 503, description = "存储读取失败", body = HttpResult<String>)
    ),
    tag = "pod",
    operation_id = "pod_restart_all_operation"
)]
#[instrument(skip_all)]
pub async fn pod_restart_all_operation(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(operation_id): axum::extract::Path<String>,
) -> Result<HttpResult<RestartAllOperation>, AppError> {
    let Some(store) = state.reconcile_store() else {
        return Err(store_unsupported());
    };
    let record = store
        .get(&operation_id)
        .await
        .map_err(|error| execute::store_unavailable(&error))?
        .ok_or_else(|| {
            AppError::not_found(&format!("reconcile operation {operation_id} is not found"))
        })?;
    Ok(HttpResult::success(RestartAllOperation::view(
        &record,
        Utc::now(),
    )))
}

fn admission_unavailable(reason: &str) -> AppError {
    let code = shared_types::error_codes::ERR_SERVICE_UNAVAILABLE;
    AppError::from_code(code).with_error_detail(shared_types::ErrorDetail::new(
        code,
        "pod.restart_all.admission",
        format!("the image reconcile admission could not be acquired: {reason}"),
    ))
}

fn store_unsupported() -> AppError {
    let code = shared_types::error_codes::ERR_SERVICE_UNAVAILABLE;
    AppError::from_code(code).with_error_detail(shared_types::ErrorDetail::new(
        code,
        "pod.restart_all.store",
        "this storage backend keeps no image reconcile operation records",
    ))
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
