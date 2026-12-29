//! 类型化 PG 命令的 HTTP 通道（rcoder/app_manager → 容器内常驻 file-server 的
//! `POST /api/v1/userapp/pg-command`）。
//!
//! dev 与 prod 两条通道共用这一份请求/证据逻辑：dev 指向开发容器，prod 指向运行容器，
//! 都是容器间网络（信任边界相同）。载荷走请求体（不受 exec argv 128KB 限制），容器侧不经
//! shell。本模块只做传输与证据分类，不认识容器定位（基址与凭据由调用方解析）。

use std::time::Duration;

use serde_json::Value;

use crate::error_codes::SUCCESS;
use crate::pg_command::{PG_COMMAND_MAX_TIMEOUT_SECS, PgCommand};
use crate::{
    CommandOutcome, ERR_CONTAINER_EXEC_FAILED, ERR_OPERATION_OUTCOME_UNKNOWN,
    ERR_PROTOCOL_UNSUPPORTED, ERR_RUNTIME_CONFIGURATION, ERR_RUNTIME_TIMEOUT,
    ERR_RUNTIME_UNAVAILABLE, ERR_VALIDATION, FileServerRequestCredentials, PgCommandDiagnostic,
    PgCommandError, PgCommandEvidence, PgCommandMode, PgCommandRunner,
};

/// 容器侧 pg-command 的路径：命令派发、写命令前的能力查询、结果未知时的回执查询。
///
/// 容器入口（file-server-proxy）先按 [`crate::file_entry_policy`] 放行，再转给内嵌的
/// file-server。这里新增路由时必须同步登记进那份白名单，否则入口回 404，本模块会把
/// 404 判成“运行镜像不支持”，所有 PG 写命令在任何写入之前失败。
pub(crate) const PG_COMMAND_PATH: &str = "/api/v1/userapp/pg-command";
pub(crate) const PG_COMMAND_INSTANCE_PATH: &str = "/api/v1/userapp/pg-command/instance";
/// 回执路由的固定前缀，后面直接拼 command-id。
pub(crate) const PG_COMMAND_RECEIPT_PATH_PREFIX: &str = "/api/v1/userapp/pg-command/receipt/";

/// 容器间 PG 命令 HTTP 通道。
pub struct PgHttpChannel<'a> {
    pub client: &'a reqwest::Client,
    /// 目标容器 file-server 基址（`http://{host}:{port}`）
    pub base: &'a str,
    pub app_id: &'a str,
    pub credentials: &'a FileServerRequestCredentials,
    /// 单条命令预算；容器侧预算与本地等待同源，本地多留 10s 让容器侧的超时结果能传回
    pub command_timeout: Duration,
}

impl PgHttpChannel<'_> {
    /// 派发一条类型化命令。证据语义：
    /// - 连接失败/请求构造失败 → 未派发（`NotDispatched`）；
    /// - 4xx（408/499 除外）或 `200 + ERR_VALIDATION` 信封 → 明确拒绝（命令未执行）；
    /// - 其余失败、响应体不完整 → 结果未知（写命令 → `ERR_OPERATION_OUTCOME_UNKNOWN`）。
    pub async fn dispatch(&self, command: &PgCommand) -> Result<CommandOutcome, PgCommandError> {
        if command.mode() == PgCommandMode::Write {
            // 所有写命令都走绝对期限协议；需要持久化身份的部署链使用 dispatch_tracked，
            // 其它调用方在这里自动生成身份，避免任何写路径退回相对预算。
            let capabilities = self.capabilities().await?;
            let tracking = crate::pg_command::PgCommandTracking {
                command_id: uuid::Uuid::new_v4().to_string(),
                deadline_unix_ms: chrono::Utc::now().timestamp_millis()
                    + i64::try_from(self.command_timeout.as_secs())
                        .unwrap_or(i64::MAX)
                        .saturating_mul(1000),
                instance_id: capabilities.instance_id,
            };
            self.dispatch_tracked(command, &tracking).await
        } else {
            self.dispatch_inner(command, None).await
        }
    }

    /// 写命令的绝对期限 + command-id 派发。`tracking` 由调用方在 checkpoint 前生成并持久化。
    pub async fn dispatch_tracked(
        &self,
        command: &PgCommand,
        tracking: &crate::pg_command::PgCommandTracking,
    ) -> Result<CommandOutcome, PgCommandError> {
        self.dispatch_inner(command, Some(tracking)).await
    }

    async fn dispatch_inner(
        &self,
        command: &PgCommand,
        tracking: Option<&crate::pg_command::PgCommandTracking>,
    ) -> Result<CommandOutcome, PgCommandError> {
        let mode: PgCommandMode = command.mode();
        let mut payload = serde_json::json!({
            "app_id": self.app_id,
            "timeout_secs": self
                .command_timeout
                .as_secs()
                .clamp(1, PG_COMMAND_MAX_TIMEOUT_SECS),
            "command": command,
        });
        if let Some(tracking) = tracking {
            payload["command_id"] = serde_json::json!(tracking.command_id);
            payload["deadline_unix_ms"] = serde_json::json!(tracking.deadline_unix_ms);
            payload["instance_id"] = serde_json::json!(tracking.instance_id);
        }
        let request = self
            .client
            .post(format!("{}{PG_COMMAND_PATH}", self.base))
            .json(&payload)
            .timeout(self.command_timeout + Duration::from_secs(10));
        let request = self.credentials.apply(request);
        let resp = request.send().await.map_err(|error| {
            let code = if error.is_builder() {
                ERR_RUNTIME_CONFIGURATION
            } else if error.is_timeout() {
                ERR_RUNTIME_TIMEOUT
            } else {
                ERR_RUNTIME_UNAVAILABLE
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
        let body: Value = match resp.json().await {
            Ok(body) => body,
            Err(error) => {
                // 4xx（408/499 除外）的响应体不是 JSON 时也属明确拒绝：请求被拒、未执行
                //（如网关/旧镜像对未知路由返回文本 404）——写命令不得按"结果未知"处理
                if status.is_client_error() && !matches!(status.as_u16(), 408 | 499) {
                    let error = PgCommandError::new(
                        ERR_CONTAINER_EXEC_FAILED,
                        format!("PostgreSQL command rejected: HTTP {status}, non-JSON response"),
                        PgCommandEvidence::DefinitivelyRejected,
                    );
                    return Err(mark_route_missing(error, status.as_u16(), true, command));
                }
                return Err(PgCommandError::transport(
                    mode,
                    if error.is_timeout() {
                        ERR_RUNTIME_TIMEOUT
                    } else {
                        ERR_CONTAINER_EXEC_FAILED
                    },
                    if error.is_timeout() {
                        "PostgreSQL command response body exceeded the request deadline"
                    } else {
                        "PostgreSQL command response was incomplete"
                    },
                ));
            }
        };
        let code = body["code"].as_str().unwrap_or_default();
        let succeeded =
            status.is_success() && body["success"].as_bool() == Some(true) && code == SUCCESS;
        if !succeeded {
            // 明确拒绝只有两种证据：4xx（408/499 除外），或 HTTP 200 + ERR_VALIDATION
            // 信封——容器域失败也是 200 + success=false，其中只有输入校验失败
            // 能证明命令未派发；其余（执行器故障等）一律按结果未知处理。
            // 老镜像没有这条路由：返回 404（或被信封层归一成 200 + 校验信封且无 data），
            // 同样是"未派发"的明确拒绝。
            let definitive = (status.is_client_error() && !matches!(status.as_u16(), 408 | 499))
                || (status.is_success() && code == ERR_VALIDATION && body["data"].is_null());
            let diagnostic = pg_command_diagnostic(&body, None);
            let error = PgCommandError::new(
                if mode == PgCommandMode::Write && !definitive {
                    ERR_OPERATION_OUTCOME_UNKNOWN
                } else {
                    ERR_CONTAINER_EXEC_FAILED
                },
                format!("PostgreSQL command rejected: HTTP {status}, code={code}"),
                if definitive {
                    PgCommandEvidence::DefinitivelyRejected
                } else {
                    PgCommandEvidence::OutcomeUnknown
                },
            );
            let error = mark_route_missing(error, status.as_u16(), definitive, command);
            return Err(match diagnostic {
                Some(diagnostic) => error.with_diagnostic(diagnostic),
                None => error,
            });
        }
        let data = &body["data"];
        let exit_code = data["exit_code"].as_i64().ok_or_else(|| {
            PgCommandError::transport(
                mode,
                ERR_CONTAINER_EXEC_FAILED,
                "PostgreSQL command response has no exit status",
            )
        })?;
        Ok(CommandOutcome {
            exit_code,
            stdout: data["stdout"].as_str().unwrap_or_default().into(),
            stderr: data["stderr"].as_str().unwrap_or_default().into(),
        })
    }
    /// 查询容器写命令协议能力。旧镜像没有该路由时返回 NotDispatched + route_missing，
    /// 调用方会在任何写入之前失败，不会静默退回只有相对预算的协议。
    pub async fn capabilities(
        &self,
    ) -> Result<crate::pg_command::PgCommandCapabilities, PgCommandError> {
        let request = self.credentials.apply(
            self.client
                .get(format!("{}{PG_COMMAND_INSTANCE_PATH}", self.base))
                .timeout(Duration::from_secs(10)),
        );
        let response = request.send().await.map_err(|error| {
            PgCommandError::new(
                ERR_RUNTIME_UNAVAILABLE,
                format!("PostgreSQL command capability query failed: {error}"),
                PgCommandEvidence::NotDispatched,
            )
        })?;
        let status = response.status();
        if matches!(status.as_u16(), 404 | 405) {
            return Err(PgCommandError::new(
                ERR_PROTOCOL_UNSUPPORTED,
                "the application runtime image does not support absolute-deadline PostgreSQL writes",
                PgCommandEvidence::NotDispatched,
            )
            .with_route_missing());
        }
        let body: Value = response.json().await.map_err(|error| {
            PgCommandError::new(
                ERR_RUNTIME_UNAVAILABLE,
                format!("PostgreSQL command capability response is invalid: {error}"),
                PgCommandEvidence::NotDispatched,
            )
        })?;
        if !status.is_success() || body["success"].as_bool() != Some(true) {
            return Err(PgCommandError::new(
                ERR_RUNTIME_UNAVAILABLE,
                format!("PostgreSQL command capability query failed: HTTP {status}"),
                PgCommandEvidence::NotDispatched,
            ));
        }
        serde_json::from_value(body["data"].clone()).map_err(|error| {
            PgCommandError::new(
                ERR_RUNTIME_UNAVAILABLE,
                format!("PostgreSQL command capability response is invalid: {error}"),
                PgCommandEvidence::NotDispatched,
            )
        })
    }

    /// 查询原命令回执。`Ok(None)` 只表示当前实例没有这条记录，不能单独证明命令已结束。
    pub async fn receipt(
        &self,
        command_id: &str,
    ) -> Result<Option<crate::pg_command::PgCommandReceipt>, PgCommandError> {
        let request = self.credentials.apply(
            self.client
                .get(format!(
                    "{}{PG_COMMAND_RECEIPT_PATH_PREFIX}{command_id}",
                    self.base
                ))
                .timeout(Duration::from_secs(10)),
        );
        let response = request.send().await.map_err(|error| {
            PgCommandError::new(
                ERR_RUNTIME_UNAVAILABLE,
                format!("PostgreSQL command receipt query failed: {error}"),
                PgCommandEvidence::OutcomeUnknown,
            )
        })?;
        let status = response.status();
        if matches!(status.as_u16(), 404 | 405) {
            return Ok(None);
        }
        let body: Value = response.json().await.map_err(|error| {
            PgCommandError::new(
                ERR_RUNTIME_UNAVAILABLE,
                format!("PostgreSQL command receipt response is invalid: {error}"),
                PgCommandEvidence::OutcomeUnknown,
            )
        })?;
        if !status.is_success() || body["success"].as_bool() != Some(true) {
            return Err(PgCommandError::new(
                ERR_RUNTIME_UNAVAILABLE,
                format!("PostgreSQL command receipt query failed: HTTP {status}"),
                PgCommandEvidence::OutcomeUnknown,
            ));
        }
        if body["data"].is_null() {
            return Ok(None);
        }
        serde_json::from_value(body["data"].clone())
            .map(Some)
            .map_err(|error| {
                PgCommandError::new(
                    ERR_RUNTIME_UNAVAILABLE,
                    format!("PostgreSQL command receipt response is invalid: {error}"),
                    PgCommandEvidence::OutcomeUnknown,
                )
            })
    }
}

/// 入口是否明确表示"没有这条路由"：显式的 404/405，或者就绪探测——一条永远合法的
/// 只读命令——被当作无效输入明确拒绝。其它命令的校验失败是调用方的问题，不算路由缺失。
fn route_missing(status: u16, definitive: bool, command: &PgCommand) -> bool {
    matches!(status, 404 | 405)
        || (definitive
            && (200..=299).contains(&status)
            && matches!(command, PgCommand::WaitReady { .. }))
}

fn mark_route_missing(
    error: PgCommandError,
    status: u16,
    definitive: bool,
    command: &PgCommand,
) -> PgCommandError {
    if route_missing(status, definitive, command) {
        error.with_route_missing()
    } else {
        error
    }
}

/// 入口就绪探测发现运行时镜像没有 pg-command 路由（老镜像）时给出的诊断。
/// 其它错误返回 `None`，由调用方按各自的方式映射。
pub fn unsupported_pg_channel(
    error: &PgCommandError,
    stage: &'static str,
) -> Option<crate::WakeFailure> {
    if !error.route_missing() {
        return None;
    }
    Some(crate::WakeFailure::new(
        ERR_PROTOCOL_UNSUPPORTED,
        stage,
        format!(
            "the application runtime image does not support typed PostgreSQL commands ({}); \
             upgrade the application runtime image and retry",
            error.detail
        ),
    ))
}

/// 入口等待里两轮就绪探测的间隔（容器入口通常在容器 Running 后数秒内监听）。
const ENTRY_RETRY_DELAY: Duration = Duration::from_secs(1);

/// 单轮就绪探测在容器内的等待上限（秒）：PostgreSQL 刚启动时容器侧按它轮询。
const ENTRY_READY_TIMEOUT_SECS: usize = 60;

/// 等容器入口后的 PostgreSQL 就绪：一轮轮派发只读的 [`PgCommand::WaitReady`]，直到探测
/// 成功、失败不可能自愈，或 `entry_deadline` 用完。
///
/// 容器入口（file-server）可能晚于容器 Running 才监听，启动窗口内连接会被拒；宿主机
/// 形态下 docker-proxy 先接受连接、容器进程尚未监听时得到的是传输失败（连接重置、
/// 响应不完整）。这两类都在预算内重试——探测只读，重试没有副作用。不重试的只有
/// 对端明确拒绝（4xx、输入校验失败）和请求构造失败（重试不会自愈，早暴露）。容器侧
/// 回了失败信封的按结果未知同样重试，容器里固定的故障要到预算用完才报出。
///
/// `entry_deadline` 只决定还开不开下一轮：到期前发出的那一轮会跑完——容器内最多再等
/// 60 秒；入口接受连接后不回应时，到这一轮自己的命令超时为止。
pub async fn wait_entry_ready(
    runner: &dyn PgCommandRunner,
    entry_deadline: tokio::time::Instant,
) -> Result<CommandOutcome, PgCommandError> {
    loop {
        match runner
            .run_pg(&PgCommand::WaitReady {
                timeout_secs: ENTRY_READY_TIMEOUT_SECS,
            })
            .await
        {
            Ok(wait) => return Ok(wait),
            Err(error)
                if retryable_at_entry(&error)
                    && tokio::time::Instant::now() + ENTRY_RETRY_DELAY <= entry_deadline =>
            {
                tokio::time::sleep(ENTRY_RETRY_DELAY).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// 入口等待里重试有可能等来结果的失败。
fn retryable_at_entry(error: &PgCommandError) -> bool {
    match error.evidence {
        PgCommandEvidence::NotDispatched => error.code != ERR_RUNTIME_CONFIGURATION,
        PgCommandEvidence::DefinitivelyRejected => false,
        PgCommandEvidence::OutcomeUnknown => true,
    }
}

/// 对端失败信封里的诊断（错误码、操作身份、阻塞项、结构化 error_detail）。
///
/// `secret`：需要在对端诊断文本里脱敏的请求片段；类型化请求不携带 shell 命令，常规调用传
/// `None`（保留钩子以防将来有需要脱敏的请求内容）。
pub fn pg_command_diagnostic(body: &Value, secret: Option<&str>) -> Option<PgCommandDiagnostic> {
    let code = body
        .get("code")
        .and_then(Value::as_str)
        .filter(|code| !code.is_empty() && *code != "UNKNOWN_ERROR")
        .unwrap_or_default()
        .to_owned();
    let operation_id = body
        .get("operation_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let blocker = body
        .get("blocker")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok());
    let mut error_detail: Option<crate::ErrorDetail> = body
        .get("error_detail")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok());
    if let Some(detail) = &mut error_detail {
        if let Some(secret) = secret.filter(|secret| !secret.is_empty()) {
            detail.detail = detail.detail.replace(secret, "[REDACTED COMMAND]");
            detail.hint = detail.hint.replace(secret, "[REDACTED COMMAND]");
        }
        *detail = detail.localized(crate::current_request_locale());
    }
    if code.is_empty() && operation_id.is_none() && blocker.is_none() && error_detail.is_none() {
        return None;
    }
    Some(PgCommandDiagnostic {
        code,
        operation_id,
        blocker,
        error_detail,
    })
}

#[async_trait::async_trait]
impl PgCommandRunner for PgHttpChannel<'_> {
    async fn run(
        &self,
        _command: &str,
        _mode: PgCommandMode,
    ) -> Result<CommandOutcome, PgCommandError> {
        // 通道不接受 shell 文本：任意字符串命令都在派发前拒绝（Fail Fast）
        Err(PgCommandError::new(
            ERR_RUNTIME_CONFIGURATION,
            "Shell commands cannot be dispatched over the container HTTP channel; use a typed PgCommand",
            PgCommandEvidence::NotDispatched,
        ))
    }

    async fn run_pg(&self, command: &PgCommand) -> Result<CommandOutcome, PgCommandError> {
        self.dispatch(command).await
    }

    async fn run_pg_tracked(
        &self,
        command: &PgCommand,
        tracking: &crate::pg_command::PgCommandTracking,
    ) -> Result<CommandOutcome, PgCommandError> {
        self.dispatch_tracked(command, tracking).await
    }
}

#[cfg(test)]
#[path = "pg_command_http_tests.rs"]
mod tests;
