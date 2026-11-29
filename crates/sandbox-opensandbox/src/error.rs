//! 错误体。业务错误是上游同款的 `{code, message}`；请求校验失败是 FastAPI 同款的 422 detail 数组。
//!
//! 状态码与错误码的对应关系沿用上游（`services/constants.py` 的 `SandboxErrorCodes` 与各处
//! `HTTPException`）。核心给出的错误原样带出：核心已经保证 5xx 的 message 不含内部细节。

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use shared_types::sandbox::{OpensandboxError, codes};
use utoipa::ToSchema;

/// 上游 `ErrorResponse`。
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct ErrorBody {
    /// 上游的稳定错误码，如 `KUBERNETES::SANDBOX_NOT_FOUND`、`SANDBOX::INVALID_PARAMETER`。
    pub code: String,
    pub message: String,
}

pub(crate) fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(ErrorBody {
            code: code.to_string(),
            message: message.into(),
        }),
    )
        .into_response()
}

/// 核心给出的错误。状态码超出 HTTP 的范围时按 500 处理，不让一个坏状态码变成 panic。
pub(crate) fn core_error(failure: OpensandboxError) -> Response {
    let status = StatusCode::from_u16(failure.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    error(status, failure.code, failure.message)
}

/// 400 `SANDBOX::API_NOT_SUPPORTED`：请求里带了本平台兑现不了的能力。
pub(crate) fn unsupported(what: impl std::fmt::Display) -> Response {
    error(
        StatusCode::BAD_REQUEST,
        codes::API_NOT_SUPPORTED,
        format!("{what} is not supported by this platform"),
    )
}

/// 501 `SANDBOX::API_NOT_SUPPORTED`：上游有这条路径，但背后是另一套运行时，本平台没有等价物。
pub(crate) fn not_implemented(what: impl std::fmt::Display) -> Response {
    error(
        StatusCode::NOT_IMPLEMENTED,
        codes::API_NOT_SUPPORTED,
        format!("{what} is not supported by this platform"),
    )
}

/// FastAPI / pydantic 校验错误的一项（取用到的字段子集）。
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct ValidationItem {
    /// 出错位置：`["body", "<字段>", …]` 或 `["query", "<参数>"]`。
    pub loc: Vec<String>,
    pub msg: String,
    /// 类别：`value_error`、`missing`、`json_invalid` 等 pydantic 的错误类型。
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, serde::Serialize, ToSchema)]
pub struct ValidationBody {
    pub detail: Vec<ValidationItem>,
}

/// 收集校验问题：一次把所有问题回给调用方（FastAPI 的行为），而不是碰到第一个就停。
#[derive(Debug, Default)]
pub(crate) struct Issues(Vec<ValidationItem>);

impl Issues {
    /// `value_error`：值不满足约束。
    pub fn push(&mut self, loc: &[&str], message: impl Into<String>) {
        self.push_typed(loc, "value_error", message);
    }

    pub fn push_typed(&mut self, loc: &[&str], kind: &str, message: impl Into<String>) {
        self.0.push(ValidationItem {
            loc: loc.iter().map(|part| part.to_string()).collect(),
            msg: message.into(),
            kind: kind.to_string(),
        });
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 422 + `{"detail": […]}`。
    pub fn into_response(self) -> Response {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(ValidationBody { detail: self.0 }),
        )
            .into_response()
    }

    pub fn rejected(self) -> Rejected {
        self.into_response().into()
    }
}

/// 请求被拒时带出的应答。`Response` 很大，装进 `Box` 再放进 `Result`
/// （`clippy::result_large_err`）；到了 handler 里再拆出来直接返回。
pub(crate) struct Rejected(Box<Response>);

impl Rejected {
    pub fn into_response(self) -> Response {
        *self.0
    }
}

impl From<Response> for Rejected {
    fn from(response: Response) -> Self {
        Self(Box::new(response))
    }
}

/// 必填的请求体（FastAPI 的 `Body(...)`）：没带或就是 `null` → `missing`；不是合法 JSON → `json_invalid`。
/// 有意近似的一处：`json_invalid` 的位置不带出错字符的下标（pydantic 给的是 `["body", <下标>]`）。
pub(crate) fn json_body(body: &[u8]) -> Result<serde_json::Value, Rejected> {
    if body.is_empty() {
        return Err(missing_body());
    }
    match serde_json::from_slice(body) {
        Ok(serde_json::Value::Null) => Err(missing_body()),
        Ok(value) => Ok(value),
        Err(_) => {
            let mut issues = Issues::default();
            issues.push_typed(&["body"], "json_invalid", "JSON decode error");
            Err(issues.rejected())
        }
    }
}

fn missing_body() -> Rejected {
    let mut issues = Issues::default();
    issues.push_typed(&["body"], "missing", "Field required");
    issues.rejected()
}
