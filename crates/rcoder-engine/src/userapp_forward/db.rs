//! `POST /api/v1/userapp/db/{dev|prod}/reset-password|create-database`：
//! Userapp PG 账号/库管理。
//!
//! 统一前缀 `/api/v1/userapp/db/*`（路径段区分环境，可滤镜、可扩展）：
//! - `dev` → 该 app 的 UserappBuilder 开发容器（容器内 file-server 的类型化 PG 命令
//!   接口 `pg-command`，不经 shell；含 PG 就绪等待）
//! - `prod` → Userapp 运行容器（app_manager runtime exec 通道）；改密不自动唤醒。
//!
//! 流程单头 [`shared_types::upsert_pg_user`]/[`create_pg_database`]；密码不落日志。
//! （PG 凭据对齐不在此面——start 部署链内嵌（请求 `pg.username`/`pg.password`
//! → 响应 `pg_aligned`），流程单头 `shared_types::align_pg_credentials`
//! 供 app_manager 函数级消费，独立 HTTP 入口已下线。）

use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::extract::{Path, State};
use tracing::info;

// ExecRunner 方法语法调用所需（trait 本体经 shared_types 全路径引用）
use shared_types::PgCommandRunner as _;
use shared_types::UserappStage;

use crate::app_state::AppState;
use crate::userapp_builder::ensure_userapp_builder_probed;
use crate::{AppError, HttpResult};

/// rcoder 侧 PG 命令执行通道（对齐 shared_types::db_align 模块契约注释）：
/// - dev：开发容器内 file-server 的类型化 PG 命令接口
///   `POST /api/v1/userapp/pg-command`（HTTP，只收 [`shared_types::PgCommand`]，
///   容器侧不经 shell）——`ContainerRuntime::exec` 是 **Userapp 运行容器**的 app_id
///   语义（目标拼 `rcoder-app-{id}`），传 builder 完整容器名会被再拼一层前缀
///   致 404，不能用于 dev。该通道对 shell 字符串 Fail Fast（已下线的
///   `execute-command` 不再有等价入口）。
/// - prod：`ContainerRuntime::exec`（app_id → Userapp 运行容器，与 app_manager 的
///   RuntimeExecRunner 同款；类型化命令渲染为 shell 脚本）
pub(super) enum ExecChannel<'a> {
    DevHttp {
        /// dev 容器 file-server 基址（`dev_file_server_addr` 产出）
        base: String,
        app_id: String,
        credentials: shared_types::FileServerRequestCredentials,
        command_timeout: std::time::Duration,
    },
    ProdRuntime {
        runtime: &'a Arc<dyn container_runtime_api::ContainerRuntime>,
        app_id: String,
    },
}

/// 容器侧 pg-command 接口的单命令预算上限（与 file-server-userapp 请求校验一致）。
const PG_COMMAND_MAX_TIMEOUT_SECS: u64 = 7200;

#[async_trait]
impl shared_types::PgCommandRunner for ExecChannel<'_> {
    async fn run(
        &self,
        command: &str,
        mode: shared_types::PgCommandMode,
    ) -> Result<shared_types::CommandOutcome, shared_types::PgCommandError> {
        match self {
            // 容器 HTTP 通道不接受 shell 文本：任意字符串命令都在派发前拒绝（Fail Fast），
            // 不让"任意命令过网络"的入口以任何形式回来。
            Self::DevHttp { .. } => Err(shared_types::PgCommandError::new(
                shared_types::ERR_RUNTIME_CONFIGURATION,
                "Shell commands cannot be dispatched over the dev container HTTP channel; use a typed PgCommand",
                shared_types::PgCommandEvidence::NotDispatched,
            )),
            Self::ProdRuntime { runtime, app_id } => {
                let result = runtime
                    .exec(app_id, vec!["sh".into(), "-c".into(), command.into()])
                    .await
                    .map_err(|error| {
                        container_runtime_api::runtime_pg_command_error(&error, mode)
                    })?;
                Ok(shared_types::CommandOutcome {
                    exit_code: result.exit_code,
                    stdout: result.stdout,
                    stderr: result.stderr,
                })
            }
        }
    }

    async fn run_pg(
        &self,
        command: &shared_types::PgCommand,
    ) -> Result<shared_types::CommandOutcome, shared_types::PgCommandError> {
        let mode = command.mode();
        match self {
            Self::DevHttp {
                base,
                app_id,
                credentials,
                command_timeout,
            } => {
                use shared_types::{PgCommandError, PgCommandEvidence};
                // 容器侧预算与本地等待同源；本地多留 10s，让容器侧的超时结果能传回，
                // 而不是本地先超时把已派发的写入变成"结果未知"。
                let request = crate::http_client::shared_client()
                    .post(format!("{base}/api/v1/userapp/pg-command"))
                    .json(&serde_json::json!({
                        "app_id": app_id,
                        "timeout_secs": command_timeout.as_secs().clamp(1, PG_COMMAND_MAX_TIMEOUT_SECS),
                        "command": command,
                    }))
                    .timeout(*command_timeout + std::time::Duration::from_secs(10));
                let request = credentials.apply(request);
                let resp = request.send().await.map_err(|error| {
                    let code = if error.is_builder() {
                        shared_types::ERR_RUNTIME_CONFIGURATION
                    } else if error.is_timeout() {
                        shared_types::ERR_RUNTIME_TIMEOUT
                    } else {
                        shared_types::ERR_RUNTIME_UNAVAILABLE
                    };
                    if error.is_connect() || error.is_builder() {
                        PgCommandError::new(
                            code,
                            "PostgreSQL command was not dispatched",
                            PgCommandEvidence::NotDispatched,
                        )
                    } else {
                        PgCommandError::transport(mode, code, "PostgreSQL command transport failed")
                    }
                })?;
                let status = resp.status();
                let body: serde_json::Value = resp.json().await.map_err(|error| {
                    PgCommandError::transport(
                        mode,
                        if error.is_timeout() {
                            shared_types::ERR_RUNTIME_TIMEOUT
                        } else {
                            shared_types::ERR_CONTAINER_EXEC_FAILED
                        },
                        if error.is_timeout() {
                            "PostgreSQL command response body exceeded the request deadline"
                        } else {
                            "PostgreSQL command response was incomplete"
                        },
                    )
                })?;
                let code = body["code"].as_str().unwrap_or_default();
                let succeeded = status.is_success()
                    && body["success"].as_bool() == Some(true)
                    && code == shared_types::error_codes::SUCCESS;
                if !succeeded {
                    // 明确拒绝只有两种证据：4xx（408/499 除外），或 HTTP 200 + ERR_VALIDATION
                    // 信封——容器域失败也是 200 + success=false，其中只有输入校验失败
                    // 能证明命令未派发；其余（执行器故障等）一律按结果未知处理。
                    let definitive = (status.is_client_error()
                        && !matches!(status.as_u16(), 408 | 499))
                        || (status.is_success() && code == shared_types::ERR_VALIDATION);
                    let diagnostic = command_response_diagnostic(&body, None);
                    let error = PgCommandError::new(
                        if mode == shared_types::PgCommandMode::Write && !definitive {
                            shared_types::ERR_OPERATION_OUTCOME_UNKNOWN
                        } else {
                            shared_types::ERR_CONTAINER_EXEC_FAILED
                        },
                        format!("PostgreSQL command rejected: HTTP {status}, code={code}"),
                        if definitive {
                            PgCommandEvidence::DefinitivelyRejected
                        } else {
                            PgCommandEvidence::OutcomeUnknown
                        },
                    );
                    return Err(match diagnostic {
                        Some(diagnostic) => error.with_diagnostic(diagnostic),
                        None => error,
                    });
                }
                let data = &body["data"];
                let exit_code = data["exit_code"].as_i64().ok_or_else(|| {
                    PgCommandError::transport(
                        mode,
                        shared_types::ERR_CONTAINER_EXEC_FAILED,
                        "PostgreSQL command response has no exit status",
                    )
                })?;
                Ok(shared_types::CommandOutcome {
                    exit_code,
                    stdout: data["stdout"].as_str().unwrap_or_default().into(),
                    stderr: data["stderr"].as_str().unwrap_or_default().into(),
                })
            }
            Self::ProdRuntime { .. } => self.run(&command.shell(), mode).await,
        }
    }
}

/// 解析 exec 目标并做存在性/就绪校验（"有请求即唤醒"平台语义）：
/// - dev：`ensure_userapp_builder_probed`（幂等 + 探活自愈——注册缓存指向
///   stopped/exited 的 Docker builder 时自动重建；pod ensure dev 同款）
/// - prod：`get_app` 前置（防 ensure_running 对不存在 app 的 AlreadyRunning
///   幻报）→ `activity.ensure_running` 自动唤醒（single-flight scale-up，
///   hold-and-wait ≤ wake_timeout 默认 60s；与文件透传/pod ensure prod 同款）
pub(super) async fn resolve_exec_target<'a>(
    state: &'a AppState,
    app_stage: UserappStage,
    app_id: &str,
) -> Result<ExecChannel<'a>, AppError> {
    resolve_exec_target_with_timeout(state, app_stage, app_id, std::time::Duration::from_secs(90))
        .await
}

/// 同 [`resolve_exec_target`]，dev 通道的命令超时可配（库表结构对齐执行可能远超
/// 默认 90s；prod 通道的预算由 runtime exec 决定，调用方另用 tokio 超时兜底）。
pub(super) async fn resolve_exec_target_with_timeout<'a>(
    state: &'a AppState,
    app_stage: UserappStage,
    app_id: &str,
    command_timeout: std::time::Duration,
) -> Result<ExecChannel<'a>, AppError> {
    match app_stage {
        UserappStage::Dev => {
            let (info, _recreated) = ensure_userapp_builder_probed(state, app_id)
                .await
                .map_err(|error| crate::userapp_builder::control_error(&error))?;
            // dev 通道：dev 容器 file-server 的类型化 pg-command 接口（契约见 ExecChannel）
            let channel = ExecChannel::DevHttp {
                base: crate::userapp_builder::dev_file_server_addr(state, &info)?,
                app_id: app_id.to_string(),
                credentials: super::file_credentials::credentials(
                    state,
                    UserappStage::Dev,
                    app_id,
                    tokio::time::Instant::now()
                        + command_timeout
                        + std::time::Duration::from_secs(30),
                )
                .await
                .map_err(shared_types::WakeFailure::into_app_error)?,
                command_timeout,
            };
            // builder 内 PG 可能刚 initdb（新容器/重建后），等就绪再执行改密命令
            let wait = channel
                .run_pg(&shared_types::PgCommand::WaitReady { timeout_secs: 60 })
                .await
                .map_err(|error| error.into_app_error("database_readiness"))?;
            if wait.exit_code != 0 {
                return Err(AppError::with_message(
                    shared_types::ERR_DATABASE_NOT_READY,
                    "Development PostgreSQL is not ready after container preparation",
                ));
            }
            Ok(channel)
        }
        UserappStage::Prod => {
            state
                .app_service
                .get_app(app_id)
                .await
                .map_err(AppError::from)?;
            use shared_types::AppWakeControl;
            match state.activity.ensure_running(app_id).await {
                shared_types::WakeOutcome::Ready | shared_types::WakeOutcome::AlreadyRunning => {}
                shared_types::WakeOutcome::Blocked { message, blocker } => {
                    return Err(AppError::conflict(&message).with_blocker(blocker));
                }
                shared_types::WakeOutcome::Timeout(failure)
                | shared_types::WakeOutcome::Failed(failure) => {
                    return Err(failure.into_app_error());
                }
            }
            // 唤醒后容器内 PG 启动窗口：等就绪再交还 exec 通道
            let channel = ExecChannel::ProdRuntime {
                runtime: state.runtime(),
                app_id: app_id.to_string(),
            };
            let wait = channel
                .run_pg(&shared_types::PgCommand::WaitReady { timeout_secs: 60 })
                .await
                .map_err(|error| error.into_app_error("database_readiness"))?;
            if wait.exit_code != 0 {
                return Err(AppError::with_message(
                    shared_types::ERR_DATABASE_NOT_READY,
                    "Production PostgreSQL is not ready after wake",
                ));
            }
            Ok(ExecChannel::ProdRuntime {
                runtime: state.runtime(),
                app_id: app_id.to_string(),
            })
        }
    }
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

/// `secret`：需要在对端诊断文本里脱敏的请求片段；类型化请求不携带 shell 命令，
/// 常规调用传 `None`（保留钩子以防将来有需要脱敏的请求内容）。
fn command_response_diagnostic(
    body: &serde_json::Value,
    secret: Option<&str>,
) -> Option<shared_types::PgCommandDiagnostic> {
    let code = body
        .get("code")
        .and_then(serde_json::Value::as_str)
        .filter(|code| !code.is_empty() && *code != "UNKNOWN_ERROR")
        .unwrap_or_default()
        .to_owned();
    let operation_id = body
        .get("operation_id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let blocker = body
        .get("blocker")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok());
    let mut error_detail: Option<shared_types::ErrorDetail> = body
        .get("error_detail")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok());
    if let Some(detail) = &mut error_detail {
        if let Some(secret) = secret.filter(|secret| !secret.is_empty()) {
            detail.detail = detail.detail.replace(secret, "[REDACTED COMMAND]");
            detail.hint = detail.hint.replace(secret, "[REDACTED COMMAND]");
        }
        *detail = detail.localized(shared_types::current_request_locale());
    }
    if code.is_empty() && operation_id.is_none() && blocker.is_none() && error_detail.is_none() {
        return None;
    }
    Some(shared_types::PgCommandDiagnostic {
        code,
        operation_id,
        blocker,
        error_detail,
    })
}

/// `POST /api/v1/userapp/db/{app_stage}/reset-password`
#[utoipa::path(
    post,
    path = "/api/v1/userapp/db/{app_stage}/reset-password",
    request_body = shared_types::UserappDbResetPasswordRequest,
    params(
        ("app_stage" = String, Path, description = "目标环境：`dev`=开发容器（UserappBuilder）内的 PG；`prod`=运行容器（Userapp）内的 PG")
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
prod 环境需要目标容器已运行；未运行时明确返回错误，由用户先启动容器。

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
    Json(body): Json<shared_types::UserappDbResetPasswordRequest>,
) -> Result<HttpResult<String>, AppError> {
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
    params(("app_stage" = String, Path, description = "Original environment: dev or prod")),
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
    Json(body): Json<shared_types::UserappDbPasswordRecoveryRequest>,
) -> Result<HttpResult<shared_types::UserappDbPasswordRecoveryResponse>, AppError> {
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
    Json(body): Json<shared_types::UserappDeployPgRecoveryRequest>,
) -> Result<HttpResult<shared_types::UserappDeployPgRecoveryResponse>, AppError> {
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
        ("app_stage" = String, Path, description = "目标环境：`dev`=开发容器（UserappBuilder）内的 PG；`prod`=运行容器（Userapp）内的 PG")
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
    Json(body): Json<shared_types::UserappDbCreateDatabaseRequest>,
) -> Result<HttpResult<String>, AppError> {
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

    fn dev_channel(
        base: String,
        token: Option<&str>,
        timeout: std::time::Duration,
    ) -> ExecChannel<'static> {
        ExecChannel::DevHttp {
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
            let (stop, stopped) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.expect("accept");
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
                let request = String::from_utf8_lossy(&input);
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
    use axum::routing::post;
    use axum::{Json, Router};
    use shared_types::{PgCommand, PgCommandEvidence, PgCommandMode};

    async fn server(status: axum::http::StatusCode) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture listener");
        let base = format!("http://{}", listener.local_addr().expect("fixture address"));
        let app = Router::new().route(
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

    fn dev_channel(base: String) -> ExecChannel<'static> {
        ExecChannel::DevHttp {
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
            let app = Router::new().route(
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
