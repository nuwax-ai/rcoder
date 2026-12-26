//! `POST /api/v1/userapp/db/{dev|prod}/reset-password|create-database`：
//! Userapp PG 账号/库管理。
//!
//! 统一前缀 `/api/v1/userapp/db/*`（路径段区分环境，可滤镜、可扩展）：
//! - `dev` → 该 app 的 UserappBuilder 开发容器（容器内 file-server 的类型化 PG 命令
//!   接口 `pg-command`，不经 shell；含 PG 就绪等待）
//! - `prod` → Userapp 运行容器（同一类型化 `pg-command` 接口；容器在跑直接定位其
//!   file-server 入口，已停止才唤醒——改密、建库同一口径；唤醒没等到就绪而容器已经在时
//!   照常执行。入口地址按运行形态解析：deploy-host 经 published 注册表，容器/K8s 直拨
//!   容器 IP）
//!
//! 流程单头 [`shared_types::upsert_pg_user`]/[`create_pg_database`]；密码不落日志。
//! （PG 凭据对齐不在此面——start 部署链内嵌（请求 `pg.username`/`pg.password`
//! → 响应 `pg_aligned`），流程单头 `shared_types::align_pg_credentials`
//! 供 app_manager 函数级消费，独立 HTTP 入口已下线。）

use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::extract::{Path, Query, State};
use tracing::info;

use shared_types::UserappStage;
// 测试里按方法语法调用 `run_pg`（trait 本体经 shared_types 全路径引用）
#[cfg(test)]
use shared_types::PgCommandRunner as _;

use crate::app_state::AppState;
use crate::userapp_builder::ensure_userapp_builder_probed;
use crate::{AppError, HttpResult};

/// Userapp 双态数据库族共用的可选 query 参数。
///
/// `user_id` 当前不参与定位（按 app_id 定位 dev builder / prod 运行容器），
/// 作为 Docker Compose 宿主目录分区与后续场景的预留入参；给出即过标识符白名单，
/// 缺失或空白按未指定处理（向后兼容存量调用方）。
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
pub(crate) struct DbAccessQuery {
    pub user_id: Option<String>,
}

impl DbAccessQuery {
    pub(crate) fn validate(&self) -> Result<(), AppError> {
        if let Some(user_id) = self
            .user_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            shared_types::validate_identifier(user_id, "user_id")
                .map_err(|error| AppError::bad_request(&error))?;
        }
        Ok(())
    }
}

/// rcoder 侧 PG 命令执行通道：dev / prod 都走目标容器内常驻 file-server 的类型化
/// `pg-command` 接口（HTTP，容器间网络；载荷走请求体，容器侧不经 shell）。
///
/// - dev：开发容器（UserappBuilder）——`ContainerRuntime::exec` 是 **Userapp 运行容器**的
///   app_id 语义，不能用于 dev；
/// - prod：运行容器（容器在跑直接定位其 file-server 入口，已停止才唤醒；入口地址按
///   运行形态解析：deploy-host 走 published 注册表，容器/K8s 直拨容器 IP）。
///
/// 请求/证据逻辑在 [`shared_types::PgHttpChannel`]（与 app_manager 的 prod 部署链共用）。
pub(super) struct ExecChannel {
    client: &'static reqwest::Client,
    base: String,
    app_id: String,
    credentials: shared_types::FileServerRequestCredentials,
    command_timeout: std::time::Duration,
}

impl ExecChannel {
    fn http(&self) -> shared_types::PgHttpChannel<'_> {
        shared_types::PgHttpChannel {
            client: self.client,
            base: &self.base,
            app_id: &self.app_id,
            credentials: &self.credentials,
            command_timeout: self.command_timeout,
        }
    }
}

#[async_trait]
impl shared_types::PgCommandRunner for ExecChannel {
    async fn run(
        &self,
        _command: &str,
        _mode: shared_types::PgCommandMode,
    ) -> Result<shared_types::CommandOutcome, shared_types::PgCommandError> {
        // 通道不接受 shell 文本：任意字符串命令都在派发前拒绝（Fail Fast），
        // 不让"任意命令过网络"的入口以任何形式回来。
        Err(shared_types::PgCommandError::new(
            shared_types::ERR_RUNTIME_CONFIGURATION,
            "Shell commands cannot be dispatched over the container HTTP channel; use a typed PgCommand",
            shared_types::PgCommandEvidence::NotDispatched,
        ))
    }

    async fn run_pg(
        &self,
        command: &shared_types::PgCommand,
    ) -> Result<shared_types::CommandOutcome, shared_types::PgCommandError> {
        self.http().dispatch(command).await
    }
}

/// 解析 PG 命令通道目标并做存在性/就绪校验：
/// - dev：`ensure_userapp_builder_probed`（幂等 + 探活自愈——注册缓存指向
///   stopped/exited 的 Docker builder 时自动重建；pod ensure dev 同款）
/// - prod：不存在的 app 直接 ERR_APP_NOT_FOUND（入口定位的前置 `get_app` 保留权威存在性
///   检查，不被唤醒吞成 AlreadyRunning）；容器在跑（未就绪/启动中/已失败都算）直接
///   定位并刷新最近访问时间，与文件转发同一口径；只有已停止或尚未拿到 IP 才唤醒
///   （single-flight scale-up，hold-and-wait ≤ wake_timeout 默认 60s）。唤醒没等到就绪
///   而运行容器已经在时照常提供入口；唤醒被挡或失败且容器不在，交回唤醒的失败
pub(super) async fn resolve_exec_target(
    state: &AppState,
    app_stage: UserappStage,
    app_id: &str,
) -> Result<ExecChannel, AppError> {
    resolve_exec_target_with_timeout(state, app_stage, app_id, std::time::Duration::from_secs(90))
        .await
}

/// 同 [`resolve_exec_target`]，命令超时可配（库表结构对齐执行可能远超默认 90s）。
pub(super) async fn resolve_exec_target_with_timeout(
    state: &AppState,
    app_stage: UserappStage,
    app_id: &str,
    command_timeout: std::time::Duration,
) -> Result<ExecChannel, AppError> {
    use shared_types::AppWakeControl as _;

    let port = shared_types::AGENT_FILE_SERVER_PORT;
    let base = match app_stage {
        UserappStage::Dev => {
            let (info, _recreated) = ensure_userapp_builder_probed(state, app_id)
                .await
                .map_err(|error| crate::userapp_builder::control_error(&error))?;
            crate::userapp_builder::dev_file_server_addr(state, &info)?
        }
        UserappStage::Prod => {
            if let Some(base) = state
                .app_service
                .prod_direct_entry(app_id, port)
                .await
                .map_err(AppError::from)?
            {
                state.activity.seed_accessed(app_id);
                base
            } else {
                match state
                    .app_service
                    .wake_prod_entry(app_id, port, "PostgreSQL commands")
                    .await
                    .map_err(AppError::from)?
                {
                    app_manager::ProdEntryWake::Running(base) => base,
                    app_manager::ProdEntryWake::Setback(setback) => {
                        return Err(setback.into_app_error());
                    }
                }
            }
        }
    };
    let channel = ExecChannel {
        client: crate::http_client::forward_client(),
        base,
        app_id: app_id.to_string(),
        credentials: super::file_credentials::credentials(
            state,
            app_stage,
            app_id,
            tokio::time::Instant::now() + command_timeout + std::time::Duration::from_secs(30),
        )
        .await
        .map_err(shared_types::WakeFailure::into_app_error)?,
        command_timeout,
    };
    // 容器内 PG 可能刚启动（builder 刚 initdb / 运行容器启动后的启动窗口）：等就绪
    // 再交还通道。入口晚于容器 Running 才监听时，沿用唤醒预算等它监听。
    let wait = shared_types::wait_entry_ready(
        &channel,
        tokio::time::Instant::now() + state.activity.wake_timeout(),
    )
    .await
    .map_err(|error| {
        // 老镜像的入口没有 pg-command：报"不支持"，不按"未就绪"报，也不进重试
        shared_types::unsupported_pg_channel(&error, "database_readiness").map_or_else(
            || error.into_app_error("database_readiness"),
            shared_types::WakeFailure::into_app_error,
        )
    })?;
    if wait.exit_code != 0 {
        let message = match app_stage {
            UserappStage::Dev => "Development PostgreSQL is not ready after container preparation",
            UserappStage::Prod => "Production PostgreSQL is not ready in the application container",
        };
        return Err(AppError::with_message(
            shared_types::ERR_DATABASE_NOT_READY,
            message,
        ));
    }
    Ok(channel)
}

/// 账号/库管理流程错误的错误码映射（类型化 variant 匹配，与 db_align 的
/// 对齐错误映射同构）。
fn db_admin_error_code(err: &shared_types::DbAdminError) -> &'static str {
    use shared_types::DbAdminError as E;
    match err {
        E::InvalidInput(_) => shared_types::error_codes::ERR_VALIDATION,
        E::AlreadyExists(_) => shared_types::error_codes::ERR_CONFLICT,
        E::Command { code, .. } => code,
    }
}

fn db_admin_app_error(error: shared_types::DbAdminError) -> AppError {
    let code = db_admin_error_code(&error);
    let message = error.to_string();
    if let shared_types::DbAdminError::Command {
        stage,
        detail,
        evidence,
        cause_code,
        diagnostic,
        ..
    } = error
    {
        let retryable = evidence == shared_types::PgCommandEvidence::NotDispatched
            && matches!(
                code,
                shared_types::ERR_RUNTIME_UNAVAILABLE | shared_types::ERR_RUNTIME_TIMEOUT
            );
        if let Some(diagnostic) = diagnostic {
            return diagnostic.into_app_error(code, cause_code, stage, &detail, retryable);
        }
        return AppError::with_message(code, message).with_error_detail(
            shared_types::ErrorDetail::new(cause_code, stage, detail).with_retryable(retryable),
        );
    }
    AppError::with_message(code, message)
}

/// `POST /api/v1/userapp/db/{app_stage}/reset-password`
#[utoipa::path(
    post,
    path = "/api/v1/userapp/db/{app_stage}/reset-password",
    request_body = shared_types::UserappDbResetPasswordRequest,
    params(
        ("app_stage" = String, Path, description = "目标环境：`dev`=开发容器（UserappBuilder）内的 PG；`prod`=运行容器（Userapp）内的 PG"),
        ("user_id" = Option<String>, Query, description = "可选归属用户 ID（白名单校验；宿主树 `dev/{user_id}/{app_id}` 分区预留，当前不参与定位）")
    ),
    responses(
        (status = 200, description = "HttpResult：成功表示密码已设置且 TCP 验证成功；失败检查 code/message/operation_id，非法输入 ERR_VALIDATION、身份或操作冲突 ERR_CONFLICT、后端失败 ERR_BACKEND_ERROR。未知结果保持保护", body = HttpResult<String>)
    ),
    tag = "Userapp · 双态 · 数据库",
    operation_id = "userapp_db_reset_password",
    summary = "重置/创建 PG 账号密码",
    description = r#"
设置目标容器内 PG 的账号密码，两种语义：

- **不带 username**：目标为 PGDATA 中持久化的初始化管理员；
- **带 username**：账号 upsert——角色存在则 ALTER USER 改密，不存在则 CREATE ROLE
  建号后再设密。

dbx 预置连接为容器内 local-pg socket 免密（与改密链解耦——改密不影响 dbx 访问）。
prod 环境：运行容器在跑时直连；已停止时自动唤醒并等待 PG 就绪；唤醒没有等到就绪而运行容器已经在时照常执行。

运行账号也可直接改密。此接口不重启应用或容器，不主动断开现有数据库会话。
已认证会话继续使用；后续采用密码认证的新连接必须使用新密码。应用连接配置更新及重启由用户决定。
request_id 用于原请求重放，lifecycle_id 用于拒绝已换代应用；建议调用方始终传入两者。
受理后的协调任务不会因 HTTP 断连而取消。写结果未知时保留操作与租约，不能换 request_id 重试绕过。
成功表示数据库已确认写入且 TCP 凭据验证通过；密码不进入操作记录或错误响应。
"#,
)]
pub(crate) async fn reset_password(
    State(state): State<Arc<AppState>>,
    Path(app_stage): Path<String>,
    Query(query): Query<DbAccessQuery>,
    Json(body): Json<shared_types::UserappDbResetPasswordRequest>,
) -> Result<HttpResult<String>, AppError> {
    query.validate()?;
    let app_stage = UserappStage::parse(&app_stage)
        .ok_or_else(|| AppError::bad_request(&shared_types::invalid_app_stage_error(&app_stage)))?;
    body.validate().map_err(|e| AppError::bad_request(&e))?;

    super::db_password::execute(state, app_stage, body)
        .await
        .map(HttpResult::success)
}

/// Reconcile or cancel the original uncertain password write on its captured target.
#[utoipa::path(
    post,
    path = "/api/v1/userapp/db/{app_stage}/reset-password/recover",
    request_body = shared_types::UserappDbPasswordRecoveryRequest,
    params(
        ("app_stage" = String, Path, description = "Original environment: dev or prod"),
        ("user_id" = Option<String>, Query, description = "可选归属用户 ID（白名单校验；宿主树 `dev/{user_id}/{app_id}` 分区预留，当前不参与定位）")
    ),
    responses(
        (status = 200, description = "HttpResult：成功时检查 data.state 和 lease_cleanup_pending；失败时检查 ERR_VALIDATION、ERR_CONFLICT 或 ERR_BACKEND_ERROR。身份、回执或 TCP 验证未确认时保持保护", body = HttpResult<shared_types::UserappDbPasswordRecoveryResponse>)
    ),
    tag = "Userapp · 双态 · 数据库",
    operation_id = "userapp_db_recover_password",
    summary = "确认或取消原改密操作",
    description = "显式恢复：携带原请求（包括原 request_id 和密码）、lifecycle_id、operation_id、expected_revision。已提交的 PG 事务经 TCP 验证后记 Succeeded；未提交的请求通过事务墓碑阻止迟到写入，记 Failed。不会重新改密、启动或替换容器。旧版本无事务回执协议的操作拒绝自动恢复。终态重放返回同一结果；lease_cleanup_pending 表示仅原租约清理待完成。"
)]
pub(crate) async fn recover_password(
    State(state): State<Arc<AppState>>,
    Path(app_stage): Path<String>,
    Query(query): Query<DbAccessQuery>,
    Json(body): Json<shared_types::UserappDbPasswordRecoveryRequest>,
) -> Result<HttpResult<shared_types::UserappDbPasswordRecoveryResponse>, AppError> {
    query.validate()?;
    let stage = UserappStage::parse(&app_stage)
        .ok_or_else(|| AppError::bad_request(&shared_types::invalid_app_stage_error(&app_stage)))?;
    super::db_password::recover(state, stage, body)
        .await
        .map(HttpResult::success)
}

/// Reconcile an uncertain explicit deployment password write under its original operation.
#[utoipa::path(
    post,
    path = "/api/v1/userapp/deploy-pg/recover",
    request_body = shared_types::UserappDeployPgRecoveryRequest,
    params(
        ("user_id" = Option<String>, Query, description = "可选归属用户 ID（白名单校验；宿主树 `dev/{user_id}/{app_id}` 分区预留，当前不参与定位）")
    ),
    responses(
        (status = 200, description = "HttpResult：成功时检查 data.state/data.stage；失败时检查 ERR_VALIDATION、ERR_CONFLICT 或 ERR_BACKEND_ERROR。回执未确认、物理目标被替换或 TCP 验证失败时保持保护", body = HttpResult<shared_types::UserappDeployPgRecoveryResponse>)
    ),
    tag = "Userapp · 双态 · 数据库",
    operation_id = "userapp_deploy_pg_recover",
    summary = "确认或取消原显式部署改密写入",
    description = "仅当原操作已进入 RecoveryRequired，沿原部署操作身份恢复；Running 操作仍可能执行后续步骤，拒绝取消回执和释放租约。显式部署携带 `pg` 输入的改密写结果未知（断连/协调器中断/checkpoint 提交失败）时：携带 app_id/lifecycle_id/operation_id/expected_revision 与原 pg 的 username/password。已提交的事务经回执+TCP 验证确认；未提交的通过取消墓碑阻止迟到写入。两种结果都终局为 Failed——部署本身未记录完成证据，需重发部署（已确认的密码不会再次改写）。不会重新执行密码写、重新部署、启动或替换容器；旧版本无事务回执协议的操作拒绝自动恢复。终态重放返回同一结果；lease_cleanup_pending 表示仅原租约清理待完成。"
)]
pub(crate) async fn recover_deploy_pg(
    State(state): State<Arc<AppState>>,
    Query(query): Query<DbAccessQuery>,
    Json(body): Json<shared_types::UserappDeployPgRecoveryRequest>,
) -> Result<HttpResult<shared_types::UserappDeployPgRecoveryResponse>, AppError> {
    query.validate()?;
    super::db_password::recover_deploy_pg(state, body)
        .await
        .map(HttpResult::success)
}

/// `POST /api/v1/userapp/db/{app_stage}/create-database`
#[utoipa::path(
    post,
    path = "/api/v1/userapp/db/{app_stage}/create-database",
    request_body = shared_types::UserappDbCreateDatabaseRequest,
    params(
        ("app_stage" = String, Path, description = "目标环境：`dev`=开发容器（UserappBuilder）内的 PG；`prod`=运行容器（Userapp）内的 PG"),
        ("user_id" = Option<String>, Query, description = "可选归属用户 ID（白名单校验；宿主树 `dev/{user_id}/{app_id}` 分区预留，当前不参与定位）")
    ),
    responses(
        (status = 200, description = "HttpResult：成功表示数据库已创建；非法输入 ERR_VALIDATION、已有数据库 ERR_CONFLICT、执行失败 ERR_DATABASE_COMMAND_FAILED，未知写入 ERR_OPERATION_OUTCOME_UNKNOWN。错误通过 code/message 返回", body = HttpResult<String>)
    ),
    tag = "Userapp · 双态 · 数据库",
    operation_id = "userapp_db_create_database",
    summary = "新建 PG 数据库",
    description = r#"
在目标容器的 PG 里建库（API 化建库，Java/CI 自动化场景免手工 psql）：

- 先查 `pg_database` 再 CREATE（check-then-act；409 已存在含并发竞态复检，
  不靠 stderr 文本判定）；
- `owner` 可选：库属主账号（须已存在）；缺省 = 执行者 superuser；
- 标识符白名单校验 `[A-Za-z0-9_]`（app_id/database/owner 全过，防注入）；
- prod 环境 stopped 自动唤醒并等待 PG 就绪。

普通数据操作建议走 dbx 控制台 / 业务迁移脚本，本接口面向"建库"这一步编排。
"#,
)]
pub(crate) async fn create_database(
    State(state): State<Arc<AppState>>,
    Path(app_stage): Path<String>,
    Query(query): Query<DbAccessQuery>,
    Json(body): Json<shared_types::UserappDbCreateDatabaseRequest>,
) -> Result<HttpResult<String>, AppError> {
    query.validate()?;
    let app_stage = UserappStage::parse(&app_stage)
        .ok_or_else(|| AppError::bad_request(&shared_types::invalid_app_stage_error(&app_stage)))?;
    body.validate().map_err(|e| AppError::bad_request(&e))?;

    let runner = resolve_exec_target(&state, app_stage, &body.app_id).await?;
    shared_types::create_pg_database(&runner, &body.database, body.owner.as_deref())
        .await
        .map_err(db_admin_app_error)?;
    info!(
        "[USERAPP_DB_ADMIN] database created: app_stage={}, app_id={}, database={}, owner={:?}",
        app_stage.as_str(),
        body.app_id,
        body.database,
        body.owner
    );
    Ok(HttpResult::success("Database created".to_string()))
}

#[cfg(test)]
mod execution_key_tests {
    use super::*;
    use shared_types::PgCommand;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn dev_channel(base: String, token: Option<&str>, timeout: std::time::Duration) -> ExecChannel {
        ExecChannel {
            client: crate::http_client::forward_client(),
            base,
            app_id: "business".into(),
            credentials: shared_types::FileServerRequestCredentials {
                proxy_token: token.map(str::to_owned),
            },
            command_timeout: timeout,
        }
    }

    #[tokio::test]
    async fn database_http_execution_uses_optional_file_token_peer() {
        use axum::http::{HeaderMap, StatusCode};
        use axum::routing::post;
        use axum::{Json, Router};
        for (required, configured, success) in [
            (false, None, true),
            (true, Some("fixture-file-token"), true),
            (true, None, false),
            (true, Some("wrong-token"), false),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("fixture");
            let base = format!("http://{}", listener.local_addr().expect("address"));
            let router = Router::new().route(
                "/api/v1/userapp/pg-command",
                post(
                    move |headers: HeaderMap, Json(body): Json<serde_json::Value>| async move {
                        assert!(!headers.contains_key("x-api-key"));
                        // 线上传输的是类型化命令，不再是 shell 文本
                        assert_eq!(body["command"]["op"], "database_exists");
                        assert_eq!(body["command"]["database"], "fixturedb");
                        assert_eq!(body["timeout_secs"], 5);
                        if required
                            && headers
                                .get("x-proxy-token")
                                .and_then(|value| value.to_str().ok())
                                != Some("fixture-file-token")
                        {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(serde_json::json!({"success":false})),
                            );
                        }
                        (
                            StatusCode::OK,
                            Json(serde_json::json!({
                                "success":true, "code": shared_types::error_codes::SUCCESS,
                                "data": {"exit_code":0, "stdout":"1", "stderr":""}
                            })),
                        )
                    },
                ),
            );
            let server = tokio::spawn(async move {
                axum::serve(listener, router).await.expect("fixture server");
            });
            let result = dev_channel(base, configured, std::time::Duration::from_secs(5))
                .run_pg(&PgCommand::DatabaseExists {
                    database: "fixturedb".into(),
                })
                .await;
            assert_eq!(
                result.is_ok(),
                success,
                "actual optional-token peer: {result:?}"
            );
            if success {
                assert_eq!(result.unwrap().stdout, "1");
            } else {
                assert_eq!(
                    result.unwrap_err().evidence,
                    shared_types::PgCommandEvidence::DefinitivelyRejected
                );
            }
            server.abort();
            drop(server.await);
        }
    }

    #[tokio::test]
    async fn database_http_body_timeout_preserves_cause_and_unknown_write() {
        for (command, op) in [
            (
                PgCommand::DatabaseExists {
                    database: "fixturedb".into(),
                },
                "database_exists",
            ),
            (
                PgCommand::CreateDatabase {
                    database: "fixturedb".into(),
                    owner: None,
                },
                "create_database",
            ),
        ] {
            let mode = command.mode();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("fixture");
            let base = format!("http://{}", listener.local_addr().expect("address"));
            async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
                let mut input = Vec::new();
                loop {
                    let mut bytes = [0; 4096];
                    let length = socket.read(&mut bytes).await.expect("request");
                    input.extend_from_slice(&bytes[..length]);
                    if length == 0 {
                        break;
                    }
                    if let Some(end) = input.windows(4).position(|part| part == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&input[..end]);
                        let body_length = headers
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if input.len() >= end + 4 + body_length {
                            break;
                        }
                    }
                }
                String::from_utf8_lossy(&input).into_owned()
            }

            let (stop, stopped) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                if mode == shared_types::PgCommandMode::Write {
                    // 写命令先查询容器能力；返回完整实例身份后再进入真正的命令超时用例。
                    let (mut capability_socket, _) =
                        listener.accept().await.expect("capability accept");
                    let capability_request = read_request(&mut capability_socket).await;
                    assert!(
                        capability_request.starts_with("GET /api/v1/userapp/pg-command/instance"),
                        "capability request: {capability_request}"
                    );
                    let capability_body = serde_json::json!({
                        "success": true,
                        "code": shared_types::error_codes::SUCCESS,
                        "data": {"instance_id": "fixture-instance", "protocol_version": 2}
                    })
                    .to_string();
                    let capability_response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        capability_body.len(),
                        capability_body
                    );
                    capability_socket
                        .write_all(capability_response.as_bytes())
                        .await
                        .expect("capability response");
                    drop(capability_socket);
                }
                let (mut socket, _) = listener.accept().await.expect("accept");
                let request = read_request(&mut socket).await;
                assert!(request.contains("\"op\""), "typed command body: {request}");
                assert!(request.contains(op), "typed command body: {request}");
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n{\"success\":true,").await.expect("partial response");
                stopped.await.expect("release fixture");
            });
            let channel = dev_channel(base, None, std::time::Duration::from_millis(100));
            let error = channel
                .run_pg(&command)
                .await
                .expect_err("missing response body");
            stop.send(()).expect("stop fixture");
            server.await.expect("join fixture");
            assert_eq!(error.cause_code, shared_types::ERR_RUNTIME_TIMEOUT);
            assert_eq!(
                error.code,
                if mode == shared_types::PgCommandMode::Write {
                    shared_types::ERR_OPERATION_OUTCOME_UNKNOWN
                } else {
                    shared_types::ERR_RUNTIME_TIMEOUT
                }
            );
            assert_eq!(
                error.evidence,
                shared_types::PgCommandEvidence::OutcomeUnknown
            );
            let response = error
                .into_app_error("database_exec_response")
                .into_http_result::<()>("en-US");
            assert_eq!(
                response.error_detail.expect("detail").retryable,
                mode == shared_types::PgCommandMode::ReadOnly
            );
        }
    }
}
#[cfg(test)]
mod command_diagnostic_tests {
    use super::*;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use shared_types::{PgCommand, PgCommandEvidence, PgCommandMode};

    async fn server(status: axum::http::StatusCode) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture listener");
        let base = format!("http://{}", listener.local_addr().expect("fixture address"));
        let app = Router::new()
            .route(
                "/api/v1/userapp/pg-command/instance",
                get(|| async {
                    Json(serde_json::json!({
                        "success": true,
                        "code": shared_types::error_codes::SUCCESS,
                        "data": {"instance_id": "fixture-instance", "protocol_version": 2}
                    }))
                }),
            )
            .route(
                "/api/v1/userapp/pg-command",
                post(move || async move {
                    (
                        status,
                        Json(serde_json::json!({
                            "success": false, "code": shared_types::ERR_DATABASE_NOT_READY,
                            "operation_id": "original-db-operation",
                            "blocker": { "scope":"Prod", "operation_id":"blocking-stop", "kind":"Stop", "state":"Running", "step":"stop" },
                            "error_detail": { "reason_code":shared_types::ERR_DATABASE_NOT_READY,
                                "stage":"database_readiness", "detail":"Database startup has not completed; password=private_response_marker",
                                "hint":"Wait for the original operation", "retryable":true,
                                "task_id":"original-database-task", "service_id":"postgres" }
                        })),
                    )
                }),
            );
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("fixture server");
        });
        (base, task)
    }

    fn dev_channel(base: String) -> ExecChannel {
        ExecChannel {
            client: crate::http_client::forward_client(),
            base,
            app_id: "fixtureapp".into(),
            credentials: shared_types::FileServerRequestCredentials::default(),
            command_timeout: std::time::Duration::from_secs(5),
        }
    }

    #[tokio::test]
    async fn devhttp_json_failure_preserves_original_error_and_operation() {
        let (base, server) = server(axum::http::StatusCode::OK).await;
        let channel = dev_channel(base);
        let error = shared_types::create_pg_database(&channel, "fixturedb", None)
            .await
            .expect_err("read rejected");
        let response = db_admin_app_error(error).into_http_result::<()>("en-US");
        assert_eq!(response.code, shared_types::ERR_DATABASE_NOT_READY);
        assert_eq!(
            response.operation_id.as_deref(),
            Some("original-db-operation")
        );
        assert_eq!(
            response.blocker.expect("original blocker").operation_id,
            "blocking-stop"
        );
        let detail = response.error_detail.expect("original diagnostic");
        assert_eq!(detail.stage, "database_readiness");
        assert_eq!(detail.task_id.as_deref(), Some("original-database-task"));
        assert_eq!(detail.service_id.as_deref(), Some("postgres"));
        assert!(detail.detail.contains("Database startup has not completed"));
        // 脱敏已移除：诊断结构里的原始文本必须保留。
        assert!(
            format!("{detail:?}").contains("private_response_marker"),
            "diagnostic must keep the original text: {detail:?}"
        );
        assert!(detail.retryable);
        server.abort();
        drop(server.await);
    }

    #[tokio::test]
    async fn devhttp_json_diagnostic_cannot_claim_an_unknown_write_is_retryable() {
        for (status, unknown) in [
            (axum::http::StatusCode::OK, true),
            (axum::http::StatusCode::UNAUTHORIZED, false),
        ] {
            let (base, server) = server(status).await;
            let channel = dev_channel(base);
            let error = channel
                .run_pg(&PgCommand::CreateDatabase {
                    database: "fixturedb".into(),
                    owner: None,
                })
                .await
                .expect_err("write failed");
            assert_eq!(
                error.evidence,
                if unknown {
                    PgCommandEvidence::OutcomeUnknown
                } else {
                    PgCommandEvidence::DefinitivelyRejected
                }
            );
            let response = error
                .into_app_error("database_write")
                .into_http_result::<()>("en-US");
            assert_eq!(
                response.code,
                if unknown {
                    shared_types::ERR_OPERATION_OUTCOME_UNKNOWN
                } else {
                    shared_types::ERR_DATABASE_NOT_READY
                }
            );
            assert_eq!(
                response.operation_id.as_deref(),
                Some("original-db-operation")
            );
            let detail = response.error_detail.expect("original cause");
            assert_eq!(detail.reason_code, shared_types::ERR_DATABASE_NOT_READY);
            assert_eq!(detail.stage, "database_readiness");
            assert_eq!(detail.retryable, !unknown);
            server.abort();
            drop(server.await);
        }
    }

    /// 容器域的输入校验失败是 HTTP 200 + `ERR_VALIDATION` 信封：命令未派发，是明确拒绝
    /// （不是结果未知）；其余 200 + 失败信封（执行器故障等）保持结果未知。
    #[tokio::test]
    async fn devhttp_validation_envelope_is_a_definitive_rejection() {
        for (code, definitive) in [
            (shared_types::ERR_VALIDATION, true),
            (shared_types::ERR_INTERNAL_SERVER_ERROR, false),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("fixture listener");
            let base = format!("http://{}", listener.local_addr().expect("fixture address"));
            let app = Router::new()
                .route(
                    "/api/v1/userapp/pg-command/instance",
                    get(|| async {
                        Json(serde_json::json!({
                            "success": true,
                            "code": shared_types::error_codes::SUCCESS,
                            "data": {"instance_id": "fixture-instance", "protocol_version": 2}
                        }))
                    }),
                )
                .route(
                    "/api/v1/userapp/pg-command",
                    post(move || async move {
                        (
                            axum::http::StatusCode::OK,
                            Json(serde_json::json!({
                                "success": false, "code": code, "message": "pg command rejected"
                            })),
                        )
                    }),
                );
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.expect("fixture server");
            });
            let error = dev_channel(base)
                .run_pg(&PgCommand::CreateDatabase {
                    database: "fixturedb".into(),
                    owner: None,
                })
                .await
                .expect_err("rejected");
            assert_eq!(
                error.evidence,
                if definitive {
                    PgCommandEvidence::DefinitivelyRejected
                } else {
                    PgCommandEvidence::OutcomeUnknown
                },
                "code={code}"
            );
            assert_eq!(
                error.code,
                if definitive {
                    shared_types::ERR_CONTAINER_EXEC_FAILED
                } else {
                    shared_types::ERR_OPERATION_OUTCOME_UNKNOWN
                },
                "code={code}"
            );
            server.abort();
            drop(server.await);
        }
    }

    /// 已下线的 execute-command 没有等价入口：dev HTTP 通道对任何 shell 文本都在派发前
    /// 拒绝，连请求都不会发出——带密码的命令串不可能再经这条通道过网络。
    #[tokio::test]
    async fn dev_channel_refuses_shell_commands_before_dispatch() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture listener");
        let base = format!("http://{}", listener.local_addr().expect("fixture address"));
        let channel = dev_channel(base);
        let error = channel
            .run(
                "psql -c \"ALTER USER biz WITH PASSWORD 'peer-se'cret'\"",
                PgCommandMode::Write,
            )
            .await
            .expect_err("shell text must be refused");
        assert_eq!(error.evidence, PgCommandEvidence::NotDispatched);
        assert_eq!(error.code, shared_types::ERR_RUNTIME_CONFIGURATION);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), listener.accept())
                .await
                .is_err(),
            "no request may be dispatched"
        );
    }
}

#[cfg(test)]
mod db_access_query_tests {
    use super::*;

    #[test]
    fn optional_user_id_is_whitelisted_when_present() {
        assert!(DbAccessQuery::default().validate().is_ok());
        assert!(
            DbAccessQuery {
                user_id: Some("u-1".into()),
            }
            .validate()
            .is_ok()
        );
        assert!(
            DbAccessQuery {
                user_id: Some("   ".into()),
            }
            .validate()
            .is_ok()
        );
        let bad_ids = [
            "../evil".to_owned(),
            "u/1".to_owned(),
            "u 1".to_owned(),
            "a;b".to_owned(),
            "u".repeat(65),
        ];
        for bad in bad_ids {
            assert!(
                DbAccessQuery {
                    user_id: Some(bad.clone()),
                }
                .validate()
                .is_err(),
                "user_id should be rejected: {bad}"
            );
        }
    }
}
