//! Userapp workspace HTTP handlers（独立 `/api/v1/userapp`，workspace 定位统一走 Userapp 开发卷）。
//!
//! 响应格式：JSON 接口统一 `shared_types::HttpResult`（`{code, message, data, tid, success}`）；
//! SSE（logs/stream）与静态文件（static）为特殊通道，不包 HttpResult。
//!
//! 异步编译/发布（task 10-12）：
//! - `POST /build`：workspace 多项目打包（异步：返 task_id，进度经 task 流出）。
//! - `GET  /tasks/{task_id}`：查任务状态快照（轮询通道）。
//! - `GET  /tasks/{task_id}/logs/stream`：任务进度 SSE（实时通道：进度事件 + 构建日志行 `log` 事件）。
//! - `POST /tasks/{task_id}/cancel`：取消进行中的编译任务（软取消 + kill 进程组）。
//! - `GET  /static/{app_id}`：按 app 直下构建整体包（缺省最新；`?release_id=` 指定版本）。
//!
//! 详见 `docs/application-management-service-v2-design.md` §5。

use std::convert::Infallible;
use std::time::Duration;

use async_stream::stream;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use garde::Validate;
use serde::Serialize;
use shared_types::HttpResult;

use crate::UserAppState;
use crate::extract::{AppJson, AppPath, AppQuery};
use crate::models::{
    BuildAdmissionData, BuildCreatedData, BuildTaskKind, BuildTaskSnapshot, BuildTaskStatus,
    BuildUserAppBody, CancelData, ConfirmData, DetectData, ProjectChainBody, StreamQuery,
    UserappOptionalUserQuery, UserappTaskScopeQuery,
};
use crate::service::userapp;
use crate::service::userapp::tasks::BuildProgressEvent;
use file_server::error::{AppError, AppResult};

// ── HttpResult 转换层 ──────────────────────────────────────────────────────────

/// Userapp JSON 接口的统一响应：HTTP 200 + HttpResult，失败由 success=false/code 判断。
///
/// file-server 全局 AppError shape（`{success, code:"UNKNOWN_ERROR", error:{...}}`）服务于
/// TS 对齐路由不能全局改；Userapp 是 Rust 独有新业务（TS 无此路由），此处将 AppError
/// 映射为 HTTP 200 的 HttpResult 错误（success=false + code/message）。
pub(crate) enum UserAppReply<T> {
    Ok(T),
    Err(AppError),
    /// 专用错误码错误：code 显式指定（如 `ERR_WORKSPACE_EMPTY`），HTTP 200。
    /// 用于调用方（Java/前端）需要程序化区分的受理拒绝，AppError 类型映射
    /// 覆盖不到的细分语义。
    ErrData(
        String,
        String,
        shared_types::UserAppTaskFailureData,
        Option<Box<shared_types::AppError>>,
    ),
}

impl<T: Serialize> IntoResponse for UserAppReply<T> {
    fn into_response(self) -> Response {
        match self {
            UserAppReply::Ok(data) => Json(HttpResult::success(data)).into_response(),
            UserAppReply::ErrData(code, message, data, origin) => {
                let mut value = match data.recovery.as_ref() {
                    Some(serde_json::Value::Object(details)) => details.clone(),
                    _ => serde_json::Map::new(),
                };
                // Preserve recovery identity fields at their established top level.
                value.insert("task_id".into(), serde_json::json!(data.task_id));
                value.insert("status".into(), serde_json::json!(data.status));
                value.insert("diagnostics".into(), serde_json::json!(data.diagnostics));
                if let Some(recovery) = data.recovery {
                    value.insert("recovery".into(), recovery);
                }
                let mut result = match origin {
                    Some(origin) => origin.into_http_result::<serde_json::Value>(
                        shared_types::current_request_locale(),
                    ),
                    None => HttpResult::error(&code, &message),
                };
                result.message = message;
                result.data = Some(serde_json::Value::Object(value));
                Json(result).into_response()
            }
            UserAppReply::Err(e) => crate::UserAppError::from(e).into_response(),
        }
    }
}

/// 便捷转换：`AppResult<T>` → `UserAppReply<T>`（userapp_dev* 新契约接口复用）。
pub(crate) fn reply<T>(r: AppResult<T>) -> UserAppReply<T> {
    match r {
        Ok(data) => UserAppReply::Ok(data),
        Err(e) => UserAppReply::Err(e),
    }
}

/// 解析 SSE 续传游标：`Last-Event-ID` 头优先，`?from_seq=` query 兜底。
///
/// SSE 规范（WHATWG）语义：断线重连时 `Last-Event-ID` 头的值是客户端最后收到
/// 事件的 `id:`，服务端应回放该 id **之后**的事件；而 `from_seq` 是"从哪个 seq
/// 开始（含）"，故头值需 +1 换算。头存在但非数字时忽略头回退 query
///（EventSource 不会发非数字 id，此分支只有手写客户端会触发，info 留痕）。
/// tasks 族作用域校验：app_id/user_id 必填白名单（app_id 原是 rcoder 转发层
/// 单方消费的隐式必填，本批下沉容器侧；user_id 为挂载分区组成段）。
fn validate_task_scope(scope: &UserappTaskScopeQuery, task_id: &str) -> Result<(), AppError> {
    shared_types::validate_identifier(&scope.app_id, "app_id")
        .map_err(|e| AppError::validation(e.to_string()))?;
    tracing::debug!(app_id = %scope.app_id, %task_id, "task scope access");
    Ok(())
}

fn resolve_from_seq(last_event_id: Option<&str>, query_from_seq: u64) -> u64 {
    match last_event_id {
        Some(raw) => match raw.trim().parse::<u64>() {
            Ok(id) => id.saturating_add(1),
            Err(_) => {
                tracing::info!(
                    raw,
                    "Last-Event-ID header not numeric, fall back to from_seq query"
                );
                query_from_seq
            }
        },
        None => query_from_seq,
    }
}

/// 发起 workspace 打包
///
/// 异步任务：编译在后台 spawn 执行（`start_build_task`），受理即返 task_id；进度经 task 流出（轮询 `/tasks/{id}` +
/// SSE `/tasks/{id}/logs/stream`）。同 app_id 已有在途构建时**自动接替**：旧任务立即转 cancelled，
/// 本任务等构建锁释放后开始（见 `start_build_task` 文档）。
#[utoipa::path(
    post,
    path = "/build",
    request_body = BuildUserAppBody,
    params(UserappOptionalUserQuery),
    responses(
        (status = 200, body = HttpResult<BuildAdmissionData>, description = "构建任务已受理（异步执行）。data 立即返回 task_id（轮询/SSE 用）与 artifact_path（受理时即确定：builds/workspace-package-{release_id}.zip，release_id 预生成）+ status=pending。同 app_id 已有在途构建任务时自动接替：旧构建任务立即转 cancelled（其 SSE 流收到 cancelled 终态事件），本任务等待构建锁释放后开始——最新构建请求胜出；构建锁被 dev 启动/重启占用时，等待其编译与启动交接完成，不取消 dev 任务。执行容量暂满同样等待；等待可取消，独立预算由 USERAPP_BUILD_WAIT_TIMEOUT_SECS 配置（默认 3600 秒），不保证整个任务在此时间内完成。等待快照为 pending、stage=waiting_for_build_slot；调用方须分别处理排队和执行预算。预检或受理失败仍为 HTTP 200、success=false，保留原 code/message；data 为 UserAppTaskFailureData，含 status=failed、diagnostics 和可 GET/SSE 回查的 task_id。任务保留容量耗尽时 task_id=null，并返回容量诊断；不创建虚假任务。后续状态：轮询 GET /tasks/{task_id} 或订阅 GET /tasks/{task_id}/logs/stream（SSE，构建日志行以 log 事件实时推送）。"),
    ),
    tag = "Userapp · dev · 构建任务"
)]
pub(crate) async fn build_workspace(
    State(state): State<UserAppState>,
    AppQuery(query): AppQuery<UserappOptionalUserQuery>,
    AppJson(body): AppJson<BuildUserAppBody>,
) -> UserAppReply<BuildCreatedData> {
    if let Err(e) = query.validate() {
        return reply(Err(AppError::validation(e)));
    }
    // 参数校验最先：非法入参不触发 workspace IO（precheck 含目录扫描/discover）。
    if let Err(e) = body.validate() {
        return reply(Err(file_server::error::from_garde(e)));
    }
    // 保留同步失败信封；预检错误另有终态任务供 GET/SSE 诊断回查。
    let precheck = match userapp::precheck_dev_workspace(&body.app_id, &state.fs.config).await {
        Ok(p) => p,
        Err(e) => return dev_precheck_reply(&state, &body.app_id, BuildTaskKind::Build, e).await,
    };
    let app_id = body.app_id.clone();
    let result = async {
        let (task_id, artifact_path) = userapp::start_build_task(
            &state.build_tasks,
            &state.fs.config,
            state.fs.build_manager.clone(),
            precheck.ws.clone(),
            body.app_id.clone(),
            state.fs.config.dev_command_timeout_secs,
        )
        .await?;

        tracing::info!(app_id = %body.app_id, %task_id, %artifact_path, "userapp build task started");
        Ok(BuildCreatedData {
            task_id,
            status: BuildTaskStatus::Pending,
            artifact_path,
        })
    };
    match result.await {
        Ok(data) => UserAppReply::Ok(data),
        Err(error) => submission_failure_reply(&state, &app_id, BuildTaskKind::Build, error).await,
    }
}

/// Precheck rejection stays HTTP 200/success=false and gains a real terminal task.
pub(crate) async fn dev_precheck_reply<T: Serialize>(
    state: &UserAppState,
    app_id: &str,
    kind: BuildTaskKind,
    error: userapp::DevPrecheckError,
) -> UserAppReply<T> {
    use shared_types::{
        UserAppDiagnosticCode as Code, UserAppDiagnosticPhase as Phase,
        UserAppRepairTarget as Target, error_codes as ec,
    };
    let (code, message, diagnostics, origin) = match error {
        userapp::DevPrecheckError::Resolve(
            error @ (AppError::Validation(..)
            | AppError::ValidationI18n(..)
            | AppError::Permission(_)),
        ) => {
            // No authorized/queryable application scope exists yet. Preserve the
            // original rejection instead of registering an inaccessible task ID.
            return UserAppReply::Err(error);
        }
        userapp::DevPrecheckError::Resolve(error) => {
            let code = crate::error::app_error_code(&error).to_owned();
            let message = error.to_string();
            let ws =
                file_server::workspace::resolve_userapp_dev(app_id, None, &state.fs.config).ok();
            let item = userapp::diagnostics::diagnostic(
                Code::WorkspaceIo,
                Phase::Precheck,
                Target::Platform,
                ws.as_deref(),
                &message,
                "检查源码根路径、文件类型及读取权限后重试。",
            );
            let origin = match error {
                AppError::RuntimeDiagnostic(origin) => Some(origin),
                _ => None,
            };
            (code, message, vec![item], origin)
        }
        userapp::DevPrecheckError::WorkspaceEmpty(problem) => (
            ec::ERR_WORKSPACE_EMPTY.to_owned(),
            problem.message,
            problem.diagnostics,
            None,
        ),
        userapp::DevPrecheckError::NoServices(problem) => (
            ec::ERR_WORKSPACE_NO_SERVICES.to_owned(),
            problem.message,
            problem.diagnostics,
            None,
        ),
    };
    failed_task_reply(
        state,
        app_id,
        kind,
        &code,
        message,
        None,
        diagnostics,
        None,
        origin,
    )
    .await
}

pub(crate) async fn submission_failure_reply<T: Serialize>(
    state: &UserAppState,
    app_id: &str,
    kind: BuildTaskKind,
    error: userapp::diagnostics::TaskSubmissionError,
) -> UserAppReply<T> {
    use shared_types::{
        UserAppDiagnosticCode as Code, UserAppDiagnosticPhase as Phase,
        UserAppRepairTarget as Target,
    };
    let recovery = match error.error.as_ref() {
        AppError::RuntimeRecovery(_, data) => Some(data.clone()),
        _ => None,
    };
    let code = crate::error::app_error_code(error.error.as_ref()).to_owned();
    let message = error.error.to_string();
    let origin = match *error.error {
        AppError::RuntimeDiagnostic(origin) => Some(origin),
        _ => None,
    };
    let diagnostics = if error.diagnostics.is_empty() {
        let ws = file_server::workspace::resolve_userapp_dev(app_id, None, &state.fs.config).ok();
        vec![userapp::diagnostics::diagnostic(
            Code::OwnerPreflight,
            Phase::OwnerPreflight,
            Target::Platform,
            ws.as_deref(),
            &message,
            "检查运行所有者和管理通道状态；有原恢复操作时按其身份继续恢复。",
        )]
    } else {
        error.diagnostics
    };
    failed_task_reply(
        state,
        app_id,
        kind,
        &code,
        message,
        error.task_id,
        diagnostics,
        recovery,
        origin,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn failed_task_reply<T: Serialize>(
    state: &UserAppState,
    app_id: &str,
    kind: BuildTaskKind,
    code: &str,
    mut message: String,
    mut task_id: Option<String>,
    mut diagnostics: Vec<shared_types::UserAppDiagnostic>,
    recovery: Option<serde_json::Value>,
    origin: Option<Box<shared_types::AppError>>,
) -> UserAppReply<T> {
    if task_id.is_none()
        && !diagnostics
            .iter()
            .any(|item| item.code == shared_types::UserAppDiagnosticCode::TaskCapacity)
    {
        match state
            .build_tasks
            .create_failed_diagnostic(
                app_id.to_owned(),
                kind,
                message.clone(),
                diagnostics.clone(),
            )
            .await
        {
            Ok(task) => task_id = Some(task.id.clone()),
            Err(error) => {
                use shared_types::{
                    UserAppDiagnosticCode as Code, UserAppDiagnosticPhase as Phase,
                    UserAppRepairTarget as Target,
                };
                diagnostics.truncate(userapp::diagnostics::MAX_DIAGNOSTICS - 1);
                diagnostics.push(userapp::diagnostics::diagnostic(
                    Code::TaskCapacity,
                    Phase::Admission,
                    Target::Platform,
                    None,
                    error.to_string(),
                    "等待现有任务结束后重试；本次未注册可查询的任务。",
                ));
                message = format!("{message}; diagnostic task not retained: {error}");
            }
        }
    }
    let status = if let Some(id) = task_id.as_deref()
        && let Some(task) = state.build_tasks.get(id).await
        && task.status().await == BuildTaskStatus::Cancelled
    {
        shared_types::UserAppDiagnosticTaskStatus::Cancelled
    } else {
        shared_types::UserAppDiagnosticTaskStatus::Failed
    };
    UserAppReply::ErrData(
        code.to_owned(),
        message,
        shared_types::UserAppTaskFailureData {
            task_id,
            status,
            diagnostics,
            recovery,
        },
        origin,
    )
}

/// 获取构建任务状态快照
///
/// 构建进度的**轮询通道**（与 SSE 订阅二选一或互补）：受理 build 后拿 taskId
/// 周期拉取（建议 2-3s 间隔），快照含当前编译到哪个服务、进度日志摘要与产物
/// 信息——200 响应 schema 内有逐字段说明。
#[utoipa::path(
    get,
    path = "/tasks/{task_id}",
    params(
        UserappTaskScopeQuery,
        ("task_id" = String, Path, description = "任务ID"),
    ),
    description = r#"
返回构建任务的完整状态机快照。典型用法：

1. `POST /build` 受理 → 得 `task_id`；
2. 轮询本接口（2-3s）观察 `status`：`pending → running → completed|failed|cancelled`
   （后三个为终态，到达即停）；`current_service` 指示正在编译的子服务；
3. `completed` 后从 `release_id / artifact_path / size_bytes / file_name` 取产物摘要，
   直接接 `GET /static/{app_id}`（按 releaseId 回源取包）；
4. 需要实时滚动日志时改订阅 `GET /tasks/{task_id}/logs/stream`（SSE），
   `seq` 字段用于轮询→SSE 无缝续传（详见响应内说明）。

终态快照保留 24h 供回查；不存在/已清理 → 404。
"#,
    responses((status = 200, body = HttpResult<BuildTaskSnapshot>, description = "任务状态快照（轮询通道，建议 2-3s 间隔）。关键字段：status（pending/running/completed/failed/cancelled——后三者为终态，到终态即可停止轮询）、current_service（正在编译的服务）、release_id/sha256/size_bytes/file_name/artifact_path（completed 时有值：产物摘要）、error（failed 时有值）、seq（事件游标 = 已推送事件数，恰为下一条事件的 seq；从轮询切 SSE 续传时可直接作 from_seq 传，但勿直接作 Last-Event-ID 头——头语义是最后收到事件的 id，比本值小 1，直接用会漏一条事件）。终态快照保留 24h 供回查。")),
    tag = "Userapp · dev · 构建任务"
)]
pub(crate) async fn get_task(
    State(state): State<UserAppState>,
    AppPath(task_id): AppPath<String>,
    AppQuery(scope): AppQuery<UserappTaskScopeQuery>,
) -> UserAppReply<BuildTaskSnapshot> {
    let result = async {
        validate_task_scope(&scope, &task_id)?;
        let task = match state.build_tasks.get_scoped(&scope.app_id, &task_id).await {
            Some(task) => task,
            None => {
                if let Some(operation) = state.fs.dev_server.external_operation_for_task(
                    &super::userapp_dev_server::dev_key(&scope.app_id),
                    &task_id,
                )? {
                    return Err(AppError::resource(format!(
                        "build task {task_id} is not retained; original runtime operation {operation} can be recovered through POST /api/v1/userapp/dev/operations/{operation}/recover with the same app_id"
                    )));
                }
                return Err(AppError::resource(format!(
                    "build task not found: {task_id}"
                )));
            }
        };
        Ok(task.snapshot().await)
    };
    reply(result.await)
}

/// 任务进度 SSE（实时通道）
///
/// 推送 `BuildProgressEvent`（event 名 = 事件类型，data = JSON 全量）；
/// 先回放 ring 里 `seq >= from_seq` 的历史，再实时跟随 broadcast，终态事件后关闭流。
#[utoipa::path(
    get,
    path = "/tasks/{task_id}/logs/stream",
    params(
        ("task_id" = String, Path, description = "任务ID"),
        ("Last-Event-ID" = Option<String>, Header, description = "SSE 规范续传头（优先）：断线重连时填最后收到事件的 id（即上一条消息的 seq），服务端从该 id 之后回放。浏览器 EventSource 自动重连会自动携带，无需手动处理。与 from_seq 同时存在时以本头为准。"),
        StreamQuery,
    ),
    responses(
        (
            status = 200,
            description = "SSE 任务进度流。每条消息 `id:<seq>` + `event:<事件名>` + `data:<JSON>`；seq 从 0 递增（首条事件 id:0）。断线续传两种方式（二选一）：① 请求带 `Last-Event-ID: <最后收到的seq>` 头（SSE 规范标准方式，浏览器 EventSource 自动重连自动携带，服务端从该 seq 之后回放）；② query `?from_seq=<最后seq+1>`（从该 seq 开始含本身回放；头存在时被忽略）。\n\n事件清单（event 名 → data 载荷）：\n- `building` → `{'event':'building','service':'<服务ID>'}`（开始构建某服务）\n- `log` → `{'event':'log','service':'<服务ID>','line':'一行构建输出'}`（构建日志行，实时逐行推送；出现在该服务的 building 与 build_ok/build_fail 之间，行序即进程输出顺序）\n- `build_ok` → `{'event':'build_ok','service':'...'}`（服务构建成功）\n- `build_fail` → `{'event':'build_fail','service':'...','error':'...'}`\n- `completed`（终态）→ `{'event':'completed','release_id':'...','sha256':'...','size_bytes':N,'file_name':'...','artifact_path':'builds/workspace-package-{release_id}.zip'}`\n- `failed`（终态）→ `{'event':'failed','error':'...'}`\n- `cancelled`（终态）→ `{'event':'cancelled'}`\n- `stream_lagged`（协议事件）→ `{'event':'stream_lagged','skipped':N}`——消费端落后超 broadcast 容量，服务端关流，客户端按上述任一方式带游标重连续传\n\n说明：构建日志以本流 `log` 事件实时推送（前端单流订阅即可）；断线按上述续传协议补齐——回放环有界（超环容量的早期行不可回补），长任务/超大输出建议任务创建后尽早订阅。构建串行执行（按 service_id 字母序逐服务构建），日志行按服务分段有序、不交错。`stage` 事件类型为协议预留，当前任务流不发送。终态事件（completed/failed/cancelled）后服务端关闭流；续传游标已越过终态事件（客户端早已收到终态）时订阅即刻关闭、不再等待。每 15s 发 `: keep-alive` 注释行保活。task 不存在时非 SSE：HttpResult JSON + 404。",
            content_type = "text/event-stream",
        ),
    ),
    tag = "Userapp · dev · 构建任务"
)]
pub(crate) async fn stream_task_logs(
    State(state): State<UserAppState>,
    AppPath(task_id): AppPath<String>,
    AppQuery(q): AppQuery<StreamQuery>,
    headers: HeaderMap,
) -> Response {
    // 错误路径 (校验失败/task 不存在) 也走 HttpResult shape, 与同组 JSON 接口一致
    // (成功路径是 SSE 流, 豁免 HttpResult)
    if let Err(e) = validate_task_scope(
        &UserappTaskScopeQuery {
            app_id: q.app_id.clone(),
        },
        &task_id,
    ) {
        return UserAppReply::<()>::Err(e).into_response();
    }
    let Some(task) = state.build_tasks.get_scoped(&q.app_id, &task_id).await else {
        return UserAppReply::<()>::Err(AppError::resource(format!(
            "build task not found: {task_id}"
        )))
        .into_response();
    };
    let from_seq = resolve_from_seq(
        headers.get("last-event-id").and_then(|v| v.to_str().ok()),
        q.from_seq,
    );
    let (replay, mut rx, terminal_seq) = task.subscribe_snapshot(from_seq).await;

    let progress = stream! {
        // 回放历史事件（seq >= from_seq）
        for (seq, ev) in replay {
            let terminal = is_terminal_event(&ev);
            yield Ok::<_, Infallible>(event_from_progress(seq, &ev));
            if terminal {
                return;
            }
        }
        // Only the subscription snapshot can prove that the cursor passed terminal.
        if terminal_seq.is_some_and(|seq| from_seq > seq) {
            return;
        }
        // 实时跟随 broadcast
        loop {
            match rx.recv().await {
                Ok((seq, ev)) => {
                    let terminal = is_terminal_event(&ev);
                    yield Ok::<_, Infallible>(event_from_progress(seq, &ev));
                    if terminal {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    let data = serde_json::json!({"event":"stream_lagged","skipped":skipped});
                    yield Ok::<_, Infallible>(Event::default().event("stream_lagged").data(data.to_string()));
                    break;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    };

    Sse::new(Box::pin(progress))
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("keep-alive"),
        )
        .into_response()
}

/// 取消进行中的编译任务
///
/// 双重取消：① 软取消（置 flag，build 循环服务间检查主动退出）；
/// ② 硬取消（kill 当前 build 子进程组，即时中断）。build 循环/错误分支随后 emit `Cancelled`。
#[utoipa::path(
    post,
    path = "/tasks/{task_id}/cancel",
    params(
        UserappTaskScopeQuery,
        ("task_id" = String, Path, description = "任务ID"),
    ),
    responses((status = 200, body = HttpResult<CancelData>, description = "取消结果。双重取消：软取消（置 flag）+ kill 编译进程组；已到终态的任务返回 already_terminal=true 幂等成功。取消成功后任务流发 cancelled 终态事件（SSE）")),
    tag = "Userapp · dev · 构建任务"
)]
pub(crate) async fn cancel_task(
    State(state): State<UserAppState>,
    AppPath(task_id): AppPath<String>,
    AppQuery(scope): AppQuery<UserappTaskScopeQuery>,
) -> UserAppReply<CancelData> {
    let result = async {
        validate_task_scope(&scope, &task_id)?;
        let task = state
            .build_tasks
            .get_scoped(&scope.app_id, &task_id)
            .await
            .ok_or_else(|| AppError::resource(format!("build task not found: {task_id}")))?;
        if task.is_terminal().await {
            return Ok(CancelData {
                task_id,
                status: None,
                already_terminal: Some(true),
            });
        }
        task.request_cancel().await;
        Ok(CancelData {
            task_id,
            status: Some(BuildTaskStatus::Cancelled),
            already_terminal: None,
        })
    };
    reply(result.await)
}

/// 检测项目类型
///
/// 分析 workspace 内 `project_dir` 的文件结构（manifest/配置文件特征），
/// 推断 language/framework/build tool，作为 confirm 的输入。`app_id` 由
/// path 承载定位 workspace，body 仅需 `user_id` 与 `project_dir`。
#[utoipa::path(
    post,
    path = "/{app_id}/{app_stage}/projects/detect",
    params(
        ("app_id" = String, Path, description = "应用 ID"),
        ("app_stage" = String, Path, description = "目标环境：`dev`=开发容器（UserappBuilder）")
    ),
    request_body = ProjectChainBody,
    responses((status = 200, body = HttpResult<DetectData>, description = "项目探测结果")),
    tag = "Userapp · dev · 工作区与工具链"
)]
pub(crate) async fn detect_project(
    State(state): State<UserAppState>,
    Path((app_id, _app_stage)): Path<(String, String)>,
    AppJson(body): AppJson<ProjectChainBody>,
) -> UserAppReply<DetectData> {
    let result = async {
        body.validate().map_err(file_server::error::from_garde)?;
        let workspace =
            file_server::workspace::resolve_userapp_dev(&app_id, None, &state.fs.config)?;
        let detection = userapp::import::detect_project(&workspace, &body.project_dir).await?;
        Ok(DetectData { detection })
    };
    reply(result.await)
}

/// 确认项目检测结果
///
/// 用户选择/修正 detect 推断的项目类型后提交（幂等）。附带 workspace 级
/// git init 双开关：`git_enabled` 开启时初始化本地仓库（失败仅告警不阻断
/// 确认），为 publish 快照 commit 的前提。
#[utoipa::path(
    post,
    path = "/{app_id}/{app_stage}/projects/confirm",
    params(
        ("app_id" = String, Path, description = "应用 ID"),
        ("app_stage" = String, Path, description = "目标环境：`dev`=开发容器（UserappBuilder）")
    ),
    request_body = ProjectChainBody,
    responses((status = 200, body = HttpResult<ConfirmData>, description = "项目确认结果")),
    tag = "Userapp · dev · 工作区与工具链"
)]
pub(crate) async fn confirm_project(
    State(state): State<UserAppState>,
    Path((app_id, _app_stage)): Path<(String, String)>,
    AppJson(body): AppJson<ProjectChainBody>,
) -> UserAppReply<ConfirmData> {
    let result = async {
        body.validate().map_err(file_server::error::from_garde)?;
        let _workspace_activity = state
            .build_tasks
            .workspace_activity(&app_id)
            .await
            .read_owned()
            .await;
        let workspace =
            file_server::workspace::resolve_userapp_dev(&app_id, None, &state.fs.config)?;
        let path = userapp::import::confirm_project(&workspace, &body.project_dir).await?;
        // workspace 级 git init（幂等）：本地版本管理 + publish snapshot commit 的前提。
        // 放 handler 层（持有 config.git_enabled / author）；失败仅告警，不阻断 manifest 确认。
        if state.fs.config.git_enabled
            && let Err(e) = file_server::service::git::write::init_repo_offloaded(
                workspace.clone(),
                state.fs.config.git_default_author_name.clone(),
                state.fs.config.git_default_author_email.clone(),
            )
            .await
        {
            tracing::warn!(%app_id, error = %e, "workspace git init failed (non-blocking)");
        }
        Ok(ConfirmData { path })
    };
    reply(result.await)
}

// ── SSE helper ──────────────────────────────────────────────────────────────────

/// `BuildProgressEvent` → SSE `Event`（event 名 = 事件类型，data = JSON 全量）。
fn event_from_progress(seq: u64, ev: &BuildProgressEvent) -> Event {
    let name = match ev {
        BuildProgressEvent::Stage { .. } => "stage",
        BuildProgressEvent::Building { .. } => "building",
        BuildProgressEvent::BuildOk { .. } => "build_ok",
        BuildProgressEvent::BuildFail { .. } => "build_fail",
        BuildProgressEvent::Log { .. } => "log",
        BuildProgressEvent::ServiceStarting { .. } => "service_starting",
        BuildProgressEvent::ServiceStartOk { .. } => "service_start_ok",
        BuildProgressEvent::ServiceStartFail { .. } => "service_start_fail",
        BuildProgressEvent::Completed { .. } => "completed",
        BuildProgressEvent::Failed { .. } => "failed",
        BuildProgressEvent::Cancelled => "cancelled",
    };
    let data = serde_json::to_string(ev).unwrap_or_else(|_| "{}".to_string());
    Event::default().id(seq.to_string()).event(name).data(data)
}

/// 是否终态事件（SSE 收到后关闭流）。
fn is_terminal_event(ev: &BuildProgressEvent) -> bool {
    matches!(
        ev,
        BuildProgressEvent::Completed { .. }
            | BuildProgressEvent::Failed { .. }
            | BuildProgressEvent::Cancelled
    )
}

#[cfg(test)]
mod tests {
    use super::resolve_from_seq;

    /// UA-04 反例: 快照/SSE/取消必须核对不可变 task.app_id——格式合法的
    /// task_id 配上别的 app_id 不得访问到该任务。修复前 validate_task_scope
    /// 只做格式校验, app B 可直接读/取消 app A 的任务。
    #[tokio::test]
    async fn task_endpoints_reject_cross_app_task_ids() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt as _;

        let directory = tempfile::tempdir().expect("fixture");
        let state = super::super::userapp_files::tests_support::make_state(directory.path().into());
        let task = state
            .build_tasks
            .create_failed_diagnostic(
                "app-a".to_string(),
                crate::models::task::BuildTaskKind::Build,
                "boom".to_string(),
                Vec::new(),
            )
            .await
            .expect("terminal diagnostic task");
        let (router, _) = crate::routes::userapp_top_router().split_for_parts();
        let router = router.with_state(state);

        let call = |method: &str, uri: String| {
            let router = router.clone();
            let request = Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .expect("request");
            async move {
                let response = router.oneshot(request).await.expect("response");
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                    .await
                    .expect("body");
                (status, bytes)
            }
        };

        // 跨 app 访问: 三入口均按"不存在"拒绝（本域错误协议 = HTTP 200 +
        // ERR_NOT_FOUND 信封, 与 app-files 的 400 不同——按路径保留）, 不泄露任务存在性
        for (method, uri) in [
            (
                "GET",
                format!("/api/v1/userapp/tasks/{}?app_id=app-b", task.id),
            ),
            (
                "GET",
                format!("/api/v1/userapp/tasks/{}/logs/stream?app_id=app-b", task.id),
            ),
            (
                "POST",
                format!("/api/v1/userapp/tasks/{}/cancel?app_id=app-b", task.id),
            ),
        ] {
            let (status, body) = call(method, uri).await;
            assert_eq!(
                status,
                axum::http::StatusCode::OK,
                "{method} userapp envelope is HTTP 200"
            );
            let envelope: serde_json::Value = serde_json::from_slice(&body).expect("envelope");
            assert_eq!(
                envelope["code"], "ERR_NOT_FOUND",
                "{method} cross-app must be not-found: {envelope}"
            );
        }

        // 归属正确: 快照可读（终态诊断任务）
        let (status, body) = call(
            "GET",
            format!("/api/v1/userapp/tasks/{}?app_id=app-a", task.id),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "owning app reads its task"
        );
        let envelope: serde_json::Value = serde_json::from_slice(&body).expect("envelope");
        assert_eq!(envelope["code"], "0000", "{envelope}");
    }

    #[test]
    fn resolve_from_seq_prefers_last_event_id_header_with_plus_one() {
        // SSE 规范：头值是最后收到的 id，回放其后 → +1
        assert_eq!(resolve_from_seq(Some("7"), 0), 8);
        assert_eq!(resolve_from_seq(Some(" 7 "), 3), 8); // 容忍空白
        assert_eq!(resolve_from_seq(Some("0"), 0), 1);
        assert_eq!(resolve_from_seq(Some(&u64::MAX.to_string()), 0), u64::MAX);
    }

    #[test]
    fn resolve_from_seq_falls_back_to_query_when_header_absent_or_invalid() {
        assert_eq!(resolve_from_seq(None, 5), 5);
        assert_eq!(resolve_from_seq(None, 0), 0);
        // 非数字头（EventSource 不会发，仅手写客户端触发）→ 忽略头用 query
        assert_eq!(resolve_from_seq(Some("abc"), 5), 5);
        assert_eq!(resolve_from_seq(Some(""), 9), 9);
    }
}

#[cfg(test)]
mod stream_close_tests {
    use super::*;
    use crate::extract::{AppPath, AppQuery};
    use crate::models::BuildTaskKind;

    use super::super::userapp_files::tests_support::make_state;

    #[tokio::test]
    async fn terminal_after_subscription_is_delivered() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = make_state(tmp.path().to_path_buf());
        let task = state
            .build_tasks
            .create("app-1".into(), BuildTaskKind::DevStart)
            .await
            .expect("create task");
        let response = stream_task_logs(
            State(state),
            AppPath(task.id.clone()),
            AppQuery(StreamQuery {
                app_id: "app-1".into(),
                from_seq: 0,
            }),
            HeaderMap::new(),
        )
        .await;
        task.emit(BuildProgressEvent::Failed {
            error: "after subscribe".into(),
        })
        .await;
        let bytes = tokio::time::timeout(
            Duration::from_secs(2),
            axum::body::to_bytes(response.into_body(), 65536),
        )
        .await
        .expect("stream closes")
        .expect("body");
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("event: failed"),
            "terminal must be delivered: {text}"
        );
        assert!(
            text.contains("id: 1\nevent: failed"),
            "terminal cursor must follow the failure log: {text}"
        );
    }

    #[tokio::test]
    async fn slow_consumer_gets_explicit_lag_and_reconnect_replays_in_order() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = make_state(tmp.path().to_path_buf());
        let task = state
            .build_tasks
            .create("app-1".into(), BuildTaskKind::Build)
            .await
            .expect("task");
        let scope = || {
            AppQuery(StreamQuery {
                app_id: "app-1".into(),
                from_seq: 0,
            })
        };
        let response = stream_task_logs(
            State(state.clone()),
            AppPath(task.id.clone()),
            scope(),
            HeaderMap::new(),
        )
        .await;
        for index in 0..2100 {
            task.emit(BuildProgressEvent::Log {
                service: "web".into(),
                line: index.to_string(),
            })
            .await;
        }
        task.emit(BuildProgressEvent::Failed {
            error: "terminal after lag".into(),
        })
        .await;
        let bytes = tokio::time::timeout(
            Duration::from_secs(2),
            axum::body::to_bytes(response.into_body(), 65536),
        )
        .await
        .expect("lag closes")
        .expect("body");
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("event: stream_lagged"));
        assert!(!text.contains("event: completed"));
        let response = stream_task_logs(
            State(state),
            AppPath(task.id.clone()),
            scope(),
            HeaderMap::new(),
        )
        .await;
        let bytes = tokio::time::timeout(
            Duration::from_secs(2),
            axum::body::to_bytes(response.into_body(), 1024 * 1024),
        )
        .await
        .expect("replay closes")
        .expect("body");
        let text = String::from_utf8_lossy(&bytes);
        let ids: Vec<u64> = text
            .lines()
            .filter_map(|line| {
                line.strip_prefix("id: ")
                    .map(|id| id.parse().expect("sequence"))
            })
            .collect();
        assert_eq!(ids, (0..=2101).collect::<Vec<_>>());
        assert!(text.contains("id: 2100\nevent: log"));
        assert!(text.contains("id: 2101\nevent: failed"));
        assert!(text.contains("event: failed"));
    }

    #[tokio::test]
    async fn terminal_emitted_during_replay_follows_snapshot_events() {
        use futures_util::StreamExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = make_state(tmp.path().to_path_buf());
        let task = state
            .build_tasks
            .create("app-1".into(), BuildTaskKind::Build)
            .await
            .expect("task");
        for index in 0..2 {
            task.emit(BuildProgressEvent::Log {
                service: "web".into(),
                line: index.to_string(),
            })
            .await;
        }
        let response = stream_task_logs(
            State(state),
            AppPath(task.id.clone()),
            AppQuery(StreamQuery {
                app_id: "app-1".into(),
                from_seq: 0,
            }),
            HeaderMap::new(),
        )
        .await;
        let mut stream = response.into_body().into_data_stream();
        let first = stream
            .next()
            .await
            .expect("first replay frame")
            .expect("frame");
        task.emit(BuildProgressEvent::Failed {
            error: "during replay".into(),
        })
        .await;
        let mut all = first.to_vec();
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(frame) = stream.next().await {
                all.extend_from_slice(&frame.expect("frame"));
            }
        })
        .await
        .expect("terminal delivered");
        let text = String::from_utf8_lossy(&all);
        let ids: Vec<u64> = text
            .lines()
            .filter_map(|line| {
                line.strip_prefix("id: ")
                    .map(|id| id.parse().expect("sequence"))
            })
            .collect();
        assert_eq!(ids, vec![0, 1, 2, 3]);
        assert!(text.contains("id: 2\nevent: log"));
        assert!(text.contains("id: 3\nevent: failed"));
        assert!(text.contains("event: failed"));
    }

    /// 终态任务 + 续传游标越过终态事件 → 流即刻关闭。
    /// 回归锁：修复前此场景 replay 为空、broadcast 存活期内 recv 永远 pending，
    /// 流只剩 15s keep-alive 悬挂不关闭（客户端 EventSource 无限重连）。
    #[tokio::test]
    async fn stream_closes_when_cursor_past_terminal_event() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = make_state(tmp.path().to_path_buf());
        let task = state
            .build_tasks
            .create("app-1".into(), BuildTaskKind::DevStart)
            .await
            .expect("create task");
        task.emit(BuildProgressEvent::Failed {
            error: "boom".into(),
        })
        .await;

        // from_seq=999 越过终态事件（seq=1）：replay 为空 + 任务已终态 → 直接关流
        let resp = stream_task_logs(
            State(state),
            AppPath(task.id.clone()),
            AppQuery(StreamQuery {
                app_id: "app-1".into(),
                from_seq: 999,
            }),
            HeaderMap::new(),
        )
        .await;
        let body = resp.into_body();
        // 若回归（悬挂），to_bytes 永不完成——超时兜底让测试失败而非挂死
        let bytes = tokio::time::timeout(
            Duration::from_secs(3),
            axum::body::to_bytes(body, 64 * 1024),
        )
        .await
        .expect("stream must terminate (regression: keep-alive-only hang)")
        .expect("read body");
        assert!(
            bytes.is_empty(),
            "no events expected past terminal, got: {}",
            String::from_utf8_lossy(&bytes)
        );
    }

    /// 对照：正常游标（from_seq=0）回放终态事件后关流（既有行为锁定）。
    #[tokio::test]
    async fn stream_replays_terminal_event_then_closes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = make_state(tmp.path().to_path_buf());
        let task = state
            .build_tasks
            .create("app-1".into(), BuildTaskKind::DevStart)
            .await
            .expect("create task");
        task.emit(BuildProgressEvent::Failed {
            error: "boom".into(),
        })
        .await;

        let resp = stream_task_logs(
            State(state),
            AppPath(task.id.clone()),
            AppQuery(StreamQuery {
                app_id: "app-1".into(),
                from_seq: 0,
            }),
            HeaderMap::new(),
        )
        .await;
        let body = resp.into_body();
        let bytes = tokio::time::timeout(
            Duration::from_secs(3),
            axum::body::to_bytes(body, 64 * 1024),
        )
        .await
        .expect("stream must terminate after terminal event")
        .expect("read body");
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("event: failed"), "body={text}");
    }
}
