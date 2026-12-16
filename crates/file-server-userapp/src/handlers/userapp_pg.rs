//! 容器内类型化 PostgreSQL 命令（rcoder dev 通道专用，取代已下线的 `execute-command`）。
//!
//! 请求体只有命令类型与参数（[`shared_types::PgCommand`]），执行在
//! [`file_server::ops::pg_command`]（显式 argv 起 `psql`/`pg_dump`，不经 shell）。
//! 响应用 `HttpResult` 信封（本域约定：失败也是 HTTP 200，由 code 区分）：命令已派发并
//! 结束即 `0000`，结果由 `data.exit_code` 表达；输入不合法（未知字段/op、非法标识符、
//! 预算越界）是 `ERR_VALIDATION` 的明确拒绝——rcoder 侧据此区分"未派发"与"结果未知"。

use axum::extract::State;
use file_server::error::AppError;
use file_server::ops::pg_command::{
    CapturingProcessRunner, PgContainerEnv, ReqwestSnapshotFetcher, execute_pg_command,
};
use garde::Validate;
use process_utils::command_context::WorkIdentity;
use shared_types::HttpResult;

use super::userapp::UserAppReply;
use super::userapp::reply;
use crate::UserAppState;
use crate::extract::AppJson as Json;
use crate::models::{UserappPgCommandBody, UserappPgCommandData};

/// 执行类型化 PostgreSQL 命令
///
/// 容器网络内由 rcoder 调用；不经 shell，请求无法携带任意命令文本。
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
        let command = body.command;
        let timeout_secs = body.timeout_secs;
        let workers = state.build_tasks.workers.clone();
        let identity = WorkIdentity {
            task_id: None,
            app_id: body.app_id,
        };
        let outcome = workers
            .spawn_identified(identity, async move {
                execute_pg_command(
                    &command,
                    &env,
                    timeout_secs,
                    &CapturingProcessRunner,
                    &ReqwestSnapshotFetcher,
                )
                .await
            })
            .map_err(AppError::system)?
            .await
            .map_err(|error| {
                AppError::system(format!("PostgreSQL command worker interrupted: {error}"))
            })?
            .map_err(AppError::system)?
            // 执行器的 Err 只会是执行前校验（命令未派发），因此按"明确拒绝"归类；
            // 派发后的失败一律以退出码体现在 data 里。
            .map_err(AppError::validation)?;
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

    /// 路由装配边界：pg-command 只在 container_router（dev 构建容器形态）提供，prod 的
    /// 全量 router 不提供；已下线的 execute-command 在两种形态下都不复存在。
    #[tokio::test]
    async fn pg_command_is_only_served_by_the_container_router() {
        let directory = tempfile::tempdir().unwrap();
        let server = server(directory.path());
        let container = crate::container_router(&server).unwrap();
        let full = crate::full_router(&server).unwrap();
        let invalid = r#"{"timeout_secs":5,"command":{"op":"shell","command":"id"}}"#;

        let (status, body) = envelope(
            container
                .clone()
                .oneshot(post("/api/v1/userapp/pg-command", invalid))
                .await
                .unwrap(),
        )
        .await;
        // 本域约定：失败也是 HTTP 200 + HttpResult（success=false/code），由 code 区分
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["code"], "ERR_VALIDATION", "{body}");
        assert_eq!(body["success"], false, "{body}");

        // 本域 nest 的 envelope_errors 会把"正式路径"的 404 也归一成 200 + ERR_VALIDATION；
        // 判定"未提供"要看两种形态：原生 404/405，或没有任何 data 的校验信封。
        fn assert_not_served(status: StatusCode, body: Value, router: &str, path: &str) {
            let native = matches!(
                status,
                StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
            );
            let enveloped = status == StatusCode::OK
                && body["code"] == "ERR_VALIDATION"
                && body["data"].is_null();
            assert!(
                native || enveloped,
                "{router} must not serve {path}: {status} {body}"
            );
        }
        for path in [
            "/api/v1/userapp/pg-command",
            "/api/v1/userapp/execute-command",
        ] {
            let (status, body) =
                envelope(full.clone().oneshot(post(path, invalid)).await.unwrap()).await;
            assert_not_served(status, body, "full router", path);
        }
        let (status, body) = envelope(
            container
                .oneshot(post("/api/v1/userapp/execute-command", invalid))
                .await
                .unwrap(),
        )
        .await;
        assert_not_served(
            status,
            body,
            "container router",
            "/api/v1/userapp/execute-command",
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
}
