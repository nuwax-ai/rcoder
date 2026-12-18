//! 诊断接口的 handler：定位信息、主容器日志、运行平台事件。
//!
//! 对照 rc.4 的 `specs/diagnostic-api.yml` 与 `api/diagnostics.py`（SDK 1.2.1 的诊断客户端
//! 按它生成）。正文一律内联；`scope` 必填，支不支持由核心判定（400 `DIAGNOSTICS_SCOPE_UNSUPPORTED`）。
//! 与上游不同的一处写在核心里：读 K8s 失败一律 500，文案不带 API server 的原文。

use axum::Extension;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use shared_types::sandbox::{OpensandboxDiagnosticKind, SandboxPrincipal};

use crate::error::{ErrorBody, Issues, ValidationBody, core_error};
use crate::routes::OpensandboxDeps;
use crate::wire::{
    DiagnosticContentWire, DiagnosticContextWire, query_pairs, required_query, wire_state,
};

/// 上游诊断 API 里给沙箱定位用的后端名。
const BACKEND_TYPE: &str = "kubernetes";

#[utoipa::path(
    get,
    path = "/v1/sandboxes/{sandbox_id}/diagnostics/context",
    tag = "opensandbox-sandbox",
    operation_id = "opensandbox_get_diagnostic_context",
    params(
        ("sandbox_id" = String, Path, description = "沙箱 id"),
        ("OPEN-SANDBOX-API-KEY" = String, Header, description = "平台签发的 API key"),
    ),
    responses(
        (status = 200, description = "沙箱所在的运行后端与定位标识。只读登记信息，已终结的实例也查得到", body = DiagnosticContextWire),
        (status = 401, description = "缺少或无效的 API key", body = ErrorBody),
        (status = 404, description = "沙箱不存在，或不属于当前 key 的租户", body = ErrorBody),
    )
)]
pub async fn context(
    State(deps): State<OpensandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    Path(sandbox_id): Path<String>,
) -> Response {
    match deps
        .core
        .control
        .diagnostic_context(&principal, &sandbox_id)
        .await
    {
        Ok(context) => Json(DiagnosticContextWire {
            sandbox_id: context.sandbox_id,
            state: Some(wire_state(context.state).to_string()),
            backend_type: BACKEND_TYPE.to_string(),
            backend_identifiers: context.backend_identifiers,
        })
        .into_response(),
        Err(error) => core_error(error),
    }
}

#[utoipa::path(
    get,
    path = "/v1/sandboxes/{sandbox_id}/diagnostics/logs",
    tag = "opensandbox-sandbox",
    operation_id = "opensandbox_get_diagnostic_logs",
    params(
        ("sandbox_id" = String, Path, description = "沙箱 id"),
        ("scope" = String, Query, description = "必填；只认 container 与 all（不分大小写、忽略首尾空白）"),
        ("OPEN-SANDBOX-API-KEY" = String, Header, description = "平台签发的 API key"),
    ),
    responses(
        (status = 200, description = "主容器日志的最后 100 行（带时间戳）的内联描述；没有日志时正文是 (no logs)", body = DiagnosticContentWire),
        (status = 400, description = "scope 不受支持（DIAGNOSTICS_SCOPE_UNSUPPORTED）", body = ErrorBody),
        (status = 401, description = "缺少或无效的 API key", body = ErrorBody),
        (status = 404, description = "沙箱不存在、不属于当前租户，或它的 Pod 已经不在", body = ErrorBody),
        (status = 422, description = "没带 scope", body = ValidationBody),
    )
)]
pub async fn logs(
    State(deps): State<OpensandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    Path(sandbox_id): Path<String>,
    uri: Uri,
) -> Response {
    serve(
        deps,
        principal,
        sandbox_id,
        uri,
        OpensandboxDiagnosticKind::Logs,
    )
    .await
}

#[utoipa::path(
    get,
    path = "/v1/sandboxes/{sandbox_id}/diagnostics/events",
    tag = "opensandbox-sandbox",
    operation_id = "opensandbox_get_diagnostic_events",
    params(
        ("sandbox_id" = String, Path, description = "沙箱 id"),
        ("scope" = String, Query, description = "必填；只认 runtime 与 all（不分大小写、忽略首尾空白）"),
        ("OPEN-SANDBOX-API-KEY" = String, Header, description = "平台签发的 API key"),
    ),
    responses(
        (status = 200, description = "与 Pod 相关的 K8s 事件的前 50 条的内联描述；没有事件时正文是 (no events)", body = DiagnosticContentWire),
        (status = 400, description = "scope 不受支持（DIAGNOSTICS_SCOPE_UNSUPPORTED）", body = ErrorBody),
        (status = 401, description = "缺少或无效的 API key", body = ErrorBody),
        (status = 404, description = "沙箱不存在、不属于当前租户，或它的 Pod 已经不在", body = ErrorBody),
        (status = 422, description = "没带 scope", body = ValidationBody),
    )
)]
pub async fn events(
    State(deps): State<OpensandboxDeps>,
    Extension(principal): Extension<SandboxPrincipal>,
    Path(sandbox_id): Path<String>,
    uri: Uri,
) -> Response {
    serve(
        deps,
        principal,
        sandbox_id,
        uri,
        OpensandboxDiagnosticKind::Events,
    )
    .await
}

async fn serve(
    deps: OpensandboxDeps,
    principal: SandboxPrincipal,
    sandbox_id: String,
    uri: Uri,
    kind: OpensandboxDiagnosticKind,
) -> Response {
    let mut issues = Issues::default();
    let Some(scope) = required_query(&query_pairs(uri.query()), "scope", &mut issues) else {
        return issues.into_response();
    };
    match deps
        .core
        .control
        .diagnostics(&principal, &sandbox_id, kind, &scope)
        .await
    {
        Ok(content) => Json(DiagnosticContentWire {
            sandbox_id: content.sandbox_id,
            kind: kind.as_str().to_string(),
            scope: content.scope,
            delivery: "inline",
            content_type: "text/plain; charset=utf-8",
            content_length: content.content.len(),
            content: content.content,
            truncated: content.truncated,
            warnings: content.warnings,
        })
        .into_response(),
        Err(error) => core_error(error),
    }
}
