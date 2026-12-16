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
    ERR_RUNTIME_CONFIGURATION, ERR_RUNTIME_TIMEOUT, ERR_RUNTIME_UNAVAILABLE, ERR_VALIDATION,
    FileServerRequestCredentials, PgCommandDiagnostic, PgCommandError, PgCommandEvidence,
    PgCommandMode,
};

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
        let mode: PgCommandMode = command.mode();
        let request = self
            .client
            .post(format!("{}/api/v1/userapp/pg-command", self.base))
            .json(&serde_json::json!({
                "app_id": self.app_id,
                "timeout_secs": self
                    .command_timeout
                    .as_secs()
                    .clamp(1, PG_COMMAND_MAX_TIMEOUT_SECS),
                "command": command,
            }))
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
                    return Err(PgCommandError::new(
                        ERR_CONTAINER_EXEC_FAILED,
                        format!("PostgreSQL command rejected: HTTP {status}, non-JSON response"),
                        PgCommandEvidence::DefinitivelyRejected,
                    ));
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
impl crate::PgCommandRunner for PgHttpChannel<'_> {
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
}
