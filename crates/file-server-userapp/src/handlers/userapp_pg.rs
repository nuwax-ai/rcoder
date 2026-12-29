//! 容器内类型化 PostgreSQL 命令（rcoder 的 dev/prod 通道共用，取代已下线的 `execute-command`）。
//!
//! 请求体只有命令类型与参数（[`shared_types::PgCommand`]），执行在
//! [`file_server::ops::pg_command`]（显式 argv 起 `psql`/`pg_dump`，不经 shell）。
//! 响应用 `HttpResult` 信封（本域约定：失败也是 HTTP 200，由 code 区分）：命令已派发并
//! 结束即 `0000`，结果由 `data.exit_code` 表达；输入不合法（未知字段/op、非法标识符、
//! 预算越界）是 `ERR_VALIDATION` 的明确拒绝——rcoder 侧据此区分"未派发"与"结果未知"。

use axum::extract::{Path, State};
use file_server::error::AppError;
use file_server::ops::pg_command::{
    CapturingProcessRunner, PgCommandExecutionError, PgContainerEnv, ReqwestSnapshotFetcher,
    execute_pg_command_until,
};
use garde::Validate;
use process_utils::command_context::WorkIdentity;
use shared_types::HttpResult;
use shared_types::pg_command::{
    PG_COMMAND_CLOCK_SKEW_MS, PG_COMMAND_PROTOCOL_VERSION, PgCommandCapabilities, PgCommandReceipt,
    PgCommandReceiptState,
};

use super::userapp::UserAppReply;
use super::userapp::reply;
use crate::UserAppState;
use crate::extract::AppJson as Json;
use crate::models::{UserappPgCommandBody, UserappPgCommandData};

/// 回执只保留有界诊断，避免把大量 psql 输出常驻内存。
fn receipt_stderr(stderr: &str) -> Option<String> {
    if stderr.is_empty() {
        None
    } else {
        Some(stderr.chars().take(8 * 1024).collect())
    }
}

/// 容器写命令协议能力。旧镜像没有此路由，rcoder 会在写入前失败。
#[utoipa::path(
    get,
    path = "/api/v1/userapp/pg-command/instance",
    responses((status = 200, description = "容器实例与写命令协议版本", body = HttpResult<PgCommandCapabilities>)),
    tag = "Userapp · dev · 数据库"
)]
pub(crate) async fn pg_command_instance(
    State(state): State<UserAppState>,
) -> UserAppReply<PgCommandCapabilities> {
    reply(Ok(PgCommandCapabilities {
        instance_id: state.pg_command_receipts.instance_id().to_owned(),
        protocol_version: PG_COMMAND_PROTOCOL_VERSION,
    }))
}

/// 查询 command-id 的执行回执。`data: null` 表示当前实例没有该记录。
#[utoipa::path(
    get,
    path = "/api/v1/userapp/pg-command/receipt/{command_id}",
    params(("command_id" = String, Path, description = "写命令 command-id")),
    responses((status = 200, description = "命令回执；不存在时 data 为 null", body = HttpResult<Option<PgCommandReceipt>>)),
    tag = "Userapp · dev · 数据库"
)]
pub(crate) async fn pg_command_receipt(
    State(state): State<UserAppState>,
    Path(command_id): Path<String>,
) -> UserAppReply<Option<PgCommandReceipt>> {
    if command_id.is_empty()
        || command_id.len() > 128
        || !command_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return reply(Err(AppError::validation("invalid command_id")));
    }
    reply(Ok(state.pg_command_receipts.get(&command_id)))
}

/// 执行类型化 PostgreSQL 命令
///
/// 容器网络内由 rcoder 调用（dev 构建容器与 prod 运行容器都提供）；不经 shell，请求无法携带任意命令文本。
#[utoipa::path(
    post,
    path = "/api/v1/userapp/pg-command",
    request_body = UserappPgCommandBody,
    responses((status = 200, description = "HttpResult：命令已派发并结束，结果由 data.exit_code 表达；输入不合法（未知字段/op、非法标识符、预算越界）为 ERR_VALIDATION，容器缺少 PG 身份或执行器故障为 ERR_INTERNAL_SERVER_ERROR", body = HttpResult<UserappPgCommandData>)),
    tag = "Userapp · dev · 数据库"
)]
pub(crate) async fn pg_command(
    State(state): State<UserAppState>,
    Json(body): Json<UserappPgCommandBody>,
) -> UserAppReply<UserappPgCommandData> {
    let result = async {
        body.validate().map_err(file_server::error::from_garde)?;
        // 不信任请求内容：标识符与 apply 输入约束在容器侧再校验一次
        body.command.validate().map_err(AppError::validation)?;
        let env = PgContainerEnv::from_process_env().map_err(AppError::system)?;
        let timeout_secs = body.timeout_secs;
        let receipts = state.pg_command_receipts.clone();
        let monotonic_deadline = match (
            body.command_id.as_deref(),
            body.deadline_unix_ms,
            body.instance_id.as_deref(),
        ) {
            (None, None, None) => {
                tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs)
            }
            (Some(command_id), Some(deadline_unix_ms), Some(expected_instance)) => {
                if command_id.is_empty()
                    || command_id.len() > 128
                    || !command_id
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
                {
                    return Err(AppError::validation("invalid command_id"));
                }
                if expected_instance != receipts.instance_id() {
                    return Err(AppError::validation(
                        "container instance changed before write dispatch",
                    ));
                }
                let now_unix_ms = chrono::Utc::now().timestamp_millis();
                let remaining_ms = deadline_unix_ms - now_unix_ms;
                if remaining_ms <= PG_COMMAND_CLOCK_SKEW_MS {
                    return Err(AppError::validation(
                        "write deadline expired before dispatch",
                    ));
                }
                if remaining_ms
                    > timeout_secs.saturating_mul(1000) as i64 + PG_COMMAND_CLOCK_SKEW_MS
                {
                    return Err(AppError::validation(
                        "write deadline exceeds the command budget",
                    ));
                }
                // 收到请求时把墙钟绝对期限转成单调期限；worker 排队/调度不会重新计时。
                // 提前一个时钟偏差余量停止，覆盖容器与 rcoder 的墙钟差异。
                tokio::time::Instant::now()
                    + std::time::Duration::from_millis(
                        (remaining_ms - PG_COMMAND_CLOCK_SKEW_MS).max(0) as u64,
                    )
            }
            _ => {
                return Err(AppError::validation(
                    "command_id, deadline_unix_ms and instance_id must be provided together",
                ));
            }
        };
        let command = body.command;
        let command_id = body.command_id;
        if let Some(command_id) = &command_id {
            receipts.begin(command_id.clone());
        }
        let workers = state.build_tasks.workers.clone();
        let identity = WorkIdentity {
            task_id: None,
            app_id: body.app_id,
        };
        let worker_receipts = receipts.clone();
        let worker_command_id = command_id.clone();
        let worker = match workers.spawn_identified(identity, async move {
            let result = execute_pg_command_until(
                &command,
                &env,
                timeout_secs,
                monotonic_deadline,
                &CapturingProcessRunner,
                &ReqwestSnapshotFetcher,
            )
            .await;
            if let Some(command_id) = worker_command_id {
                let (state, exit_code, stderr) = match &result {
                    Ok(outcome) if outcome.exit_code == 0 => {
                        (PgCommandReceiptState::Succeeded, Some(0), None)
                    }
                    Ok(outcome) => (
                        PgCommandReceiptState::Failed,
                        Some(outcome.exit_code),
                        receipt_stderr(&outcome.stderr),
                    ),
                    Err(PgCommandExecutionError::Validation(message))
                    | Err(PgCommandExecutionError::NotDispatched(message)) => (
                        PgCommandReceiptState::NotDispatched,
                        None,
                        Some(message.clone()),
                    ),
                    Err(PgCommandExecutionError::OutcomeUnknown(message)) => (
                        PgCommandReceiptState::OutcomeUnknown,
                        None,
                        Some(message.clone()),
                    ),
                    Err(PgCommandExecutionError::ExitUnconfirmed(message)) => (
                        PgCommandReceiptState::ExitUnconfirmed,
                        None,
                        Some(message.clone()),
                    ),
                };
                worker_receipts.finish(&command_id, state, exit_code, stderr);
            }
            result
        }) {
            Ok(worker) => worker,
            Err(error) => {
                if let Some(command_id) = &command_id {
                    receipts.finish(
                        command_id,
                        PgCommandReceiptState::NotDispatched,
                        None,
                        Some(error.clone()),
                    );
                }
                return Err(AppError::system(error));
            }
        };
        let outcome = worker
            .await
            .map_err(|error| {
                AppError::system(format!("PostgreSQL command worker interrupted: {error}"))
            })?
            .map_err(AppError::system)?;
        let outcome = outcome
            // 只有输入/派发前失败才是明确拒绝；进程已启动但退出未确认必须保留
            // OutcomeUnknown，HTTP 200 + ERR_INTERNAL_SERVER_ERROR 会让 rcoder 停止
            // 后续写入并保留围栏。
            .map_err(|error| match error {
                PgCommandExecutionError::Validation(message)
                | PgCommandExecutionError::NotDispatched(message) => AppError::validation(message),
                PgCommandExecutionError::OutcomeUnknown(message)
                | PgCommandExecutionError::ExitUnconfirmed(message) => AppError::system(message),
            })?;
        Ok(UserappPgCommandData {
            exit_code: outcome.exit_code,
            stdout: outcome.stdout,
            stderr: outcome.stderr,
        })
    };
    reply(result.await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::Value;
    use tower::ServiceExt;

    fn server(directory: &std::path::Path) -> file_server::FileServer {
        file_server::FileServer::builder(file_server::Config {
            userapp_workspace_dir: directory.into(),
            log_base_dir: directory.join("logs"),
            upload_project_dir: directory.join("archives"),
            ..file_server::Config::default()
        })
        .build()
        .unwrap()
    }

    fn post(path: &str, body: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_owned()))
            .unwrap()
    }

    async fn envelope(response: axum::response::Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// 路由装配边界：container_router（dev 构建容器）与 full router（prod 运行容器）都提供
    /// pg-command（同一容器间网络信任边界）；已下线的 execute-command 在两种形态下都不复存在。
    #[tokio::test]
    async fn pg_command_is_served_by_both_router_forms_and_execute_command_stays_gone() {
        let directory = tempfile::tempdir().unwrap();
        let server = server(directory.path());
        let container = crate::container_router(&server).unwrap();
        let full = crate::full_router(&server).unwrap();
        let invalid = r#"{"timeout_secs":5,"command":{"op":"shell","command":"id"}}"#;

        // 本域约定：失败也是 HTTP 200 + HttpResult（success=false/code），由 code 区分
        for (router, name) in [(container.clone(), "container"), (full.clone(), "full")] {
            let (status, body) = envelope(
                router
                    .oneshot(post("/api/v1/userapp/pg-command", invalid))
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{name}: {body}");
            assert_eq!(body["code"], "ERR_VALIDATION", "{name}: {body}");
            assert_eq!(body["success"], false, "{name}: {body}");
            assert_eq!(body["data"], Value::Null, "{name}: {body}");
        }
        // execute-command：原生 404/405，或没有任何 data 的校验信封（本域 nest 的 envelope_errors
        // 会把"正式路径"的 404 归一成 200 + ERR_VALIDATION）
        let (status, body) = envelope(
            container
                .oneshot(post("/api/v1/userapp/execute-command", invalid))
                .await
                .unwrap(),
        )
        .await;
        assert!(
            matches!(
                status,
                StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
            ) || (status == StatusCode::OK
                && body["code"] == "ERR_VALIDATION"
                && body["data"].is_null()),
            "execute-command must stay disabled: {status} {body}"
        );
    }

    /// 输入校验先于任何派发：非法标识符、预算越界、未知字段都是明确拒绝；
    /// 容器缺少 PG 身份时不猜测默认值。
    #[tokio::test]
    async fn rejects_invalid_input_before_dispatch() {
        let directory = tempfile::tempdir().unwrap();
        let state = crate::handlers::userapp_files::tests_support::make_state(
            directory.path().to_path_buf(),
        );
        let injection = UserappPgCommandBody {
            app_id: None,
            timeout_secs: 30,
            command_id: None,
            deadline_unix_ms: None,
            instance_id: None,
            command: shared_types::PgCommand::CreateDatabase {
                database: "db'; DROP TABLE t;--".into(),
                owner: None,
            },
        };
        let reply = pg_command(State(state.clone()), Json(injection)).await;
        let UserAppReply::Err(error) = reply else {
            panic!("injection must be rejected");
        };
        assert!(
            error.to_string().contains("PG identifier"),
            "unexpected error: {error}"
        );

        if PgContainerEnv::from_process_env().is_err() {
            let reply = pg_command(
                State(state),
                Json(UserappPgCommandBody {
                    app_id: Some("app".into()),
                    timeout_secs: 30,
                    command_id: None,
                    deadline_unix_ms: None,
                    instance_id: None,
                    command: shared_types::PgCommand::CurrentDatabase,
                }),
            )
            .await;
            let UserAppReply::Err(error) = reply else {
                panic!("missing PG identity must fail fast");
            };
            assert!(
                error.to_string().contains("POSTGRES_USER")
                    || error.to_string().contains("POSTGRES_DB"),
                "unexpected error: {error}"
            );
        }

        let parse = |timeout_secs: u64| -> UserappPgCommandBody {
            serde_json::from_value(serde_json::json!({
                "timeout_secs": timeout_secs,
                "command": {"op": "current_database"}
            }))
            .expect("fixture body")
        };
        assert!(parse(0).validate().is_err(), "zero budget is invalid");
        // 请求级预算的 garde 上限必须与契约常量一致（契约常量参与容器侧日期运算）
        let max = shared_types::PG_COMMAND_MAX_TIMEOUT_SECS;
        assert!(parse(max).validate().is_ok(), "max budget is valid");
        assert!(
            parse(max + 1).validate().is_err(),
            "budget above the contract maximum is rejected before dispatch"
        );
    }

    /// 能力与回执路由在 dev/prod 两种 router 中都存在。
    #[tokio::test]
    async fn instance_and_receipt_routes_are_available() {
        let directory = tempfile::tempdir().unwrap();
        let router = crate::container_router(&server(directory.path())).unwrap();
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/userapp/pg-command/instance")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, body) = envelope(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["protocol_version"], 2);
        assert!(!body["data"]["instance_id"].as_str().unwrap().is_empty());

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/api/v1/userapp/pg-command/receipt/missing")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, body) = envelope(response).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["data"].is_null());
    }

    /// 过期绝对期限和错误实例都在 worker 启动前拒绝。
    #[tokio::test]
    async fn expired_deadline_and_instance_mismatch_are_rejected_before_dispatch() {
        #[allow(unsafe_code)]
        unsafe {
            std::env::set_var("POSTGRES_USER", "rcoder");
            std::env::set_var("POSTGRES_DB", "rcoder");
        }
        let directory = tempfile::tempdir().unwrap();
        let state = UserAppState::new(server(directory.path()).state());
        let instance_id = state.pg_command_receipts.instance_id().to_owned();
        for (deadline, instance, expected) in [
            (
                chrono::Utc::now().timestamp_millis() - 1_000,
                instance_id.clone(),
                "deadline expired",
            ),
            (
                chrono::Utc::now().timestamp_millis() + 60_000,
                "another-instance".to_owned(),
                "instance changed",
            ),
        ] {
            let body = UserappPgCommandBody {
                app_id: Some("app".into()),
                timeout_secs: 30,
                command_id: Some("cmd-expired".into()),
                deadline_unix_ms: Some(deadline),
                instance_id: Some(instance),
                command: shared_types::PgCommand::CurrentDatabase,
            };
            let reply = pg_command(State(state.clone()), Json(body)).await;
            let UserAppReply::Err(error) = reply else {
                panic!("invalid deadline/instance must fail");
            };
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    /// worker 创建失败不能留下假 Running 回执。
    #[tokio::test]
    async fn worker_spawn_failure_marks_the_receipt_not_dispatched() {
        #[allow(unsafe_code)]
        unsafe {
            std::env::set_var("POSTGRES_USER", "rcoder");
            std::env::set_var("POSTGRES_DB", "rcoder");
        }
        let directory = tempfile::tempdir().unwrap();
        let state = UserAppState::new(server(directory.path()).state());
        let instance_id = state.pg_command_receipts.instance_id().to_owned();
        state.build_tasks.workers.close().unwrap();
        let body = UserappPgCommandBody {
            app_id: Some("app".into()),
            timeout_secs: 30,
            command_id: Some("cmd-spawn-failed".into()),
            deadline_unix_ms: Some(chrono::Utc::now().timestamp_millis() + 60_000),
            instance_id: Some(instance_id),
            command: shared_types::PgCommand::CurrentDatabase,
        };
        let reply = pg_command(State(state.clone()), Json(body)).await;
        assert!(matches!(reply, UserAppReply::Err(_)));
        let receipt = state
            .pg_command_receipts
            .get("cmd-spawn-failed")
            .expect("receipt");
        assert_eq!(receipt.state, PgCommandReceiptState::NotDispatched);
    }
}
