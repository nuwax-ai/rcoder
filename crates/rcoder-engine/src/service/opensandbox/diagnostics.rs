//! 诊断接口：定位信息、主容器日志、运行平台（K8s）事件。
//!
//! 对照上游 rc.4 的 `api/diagnostics.py` 与 `services/k8s/k8s_diagnostics.py`：
//! - scope 先归一化（去首尾空白、转小写）再判定支不支持；不支持回 400，且不碰存储与集群。
//! - 正文有行数上限：多取一行用来判断有没有被截断；日志留最新的，事件留最早的。
//! - `all` 带一条"当前后端只贡献这一类内容"的说明。
//! - Pod 已经不在时回 404。
//!
//! 与上游不同的一处：读 K8s 失败（含 RBAC 拒绝）一律 500，文案不带 API server 的原文
//! （本门面 5xx 不外泄内部细节），原文进日志。

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::Write;

use docker_manager::runtime::k8s_sandbox_diagnostics::SandboxPodEvent;
use shared_types::sandbox::{
    OpensandboxDiagnosticContent, OpensandboxDiagnosticContext, OpensandboxDiagnosticKind,
    OpensandboxError, SandboxPrincipal, codes,
};

use super::{OpensandboxManager, lifecycle, log_internal};

/// 日志正文最多 100 行。
const LOG_LINES: usize = 100;
/// 事件正文最多 50 行。
const EVENT_LINES: usize = 50;
const LOG_SCOPES: [&str; 2] = ["container", "all"];
const EVENT_SCOPES: [&str; 2] = ["runtime", "all"];

/// 定位信息：只读登记的行，不碰集群。实例处于任何状态都查得到——事后排查正是它的用途。
pub(super) async fn context(
    manager: &OpensandboxManager,
    principal: &SandboxPrincipal,
    sandbox_id: &str,
) -> Result<OpensandboxDiagnosticContext, OpensandboxError> {
    let record = lifecycle::tenant_record(manager, principal, sandbox_id).await?;
    let mut backend_identifiers = BTreeMap::from([
        ("namespace".to_string(), manager.namespace.clone()),
        ("podName".to_string(), record.pod_name.clone()),
    ]);
    if let Some(pod_uid) = record.pod_uid {
        backend_identifiers.insert("podUid".to_string(), pod_uid);
    }
    Ok(OpensandboxDiagnosticContext {
        sandbox_id: record.sandbox_id,
        state: record.desired_state,
        backend_identifiers,
    })
}

pub(super) async fn content(
    manager: &OpensandboxManager,
    principal: &SandboxPrincipal,
    sandbox_id: &str,
    kind: OpensandboxDiagnosticKind,
    scope: &str,
) -> Result<OpensandboxDiagnosticContent, OpensandboxError> {
    let normalized = scope.trim().to_lowercase();
    if !supported_scopes(kind).contains(&normalized.as_str()) {
        return Err(OpensandboxError::new(
            400,
            codes::DIAGNOSTICS_SCOPE_UNSUPPORTED,
            format!(
                "Unsupported {} diagnostics scope {}. Supported scopes: {}.",
                kind.as_str(),
                python_repr(scope),
                supported_scopes(kind).join(", ")
            ),
        ));
    }
    let record = lifecycle::tenant_record(manager, principal, sandbox_id).await?;
    let fetched = line_limit(kind) + 1;
    let (raw, keep_tail) = match kind {
        OpensandboxDiagnosticKind::Logs => {
            let logs = manager
                .runtime
                .pod_logs(&record.pod_name, fetched as i64)
                .await
                .map_err(|error| backend_failure("read logs of", sandbox_id, &error))?;
            (logs.ok_or_else(|| no_pod(sandbox_id))?, true)
        }
        OpensandboxDiagnosticKind::Events => {
            // 先确认 Pod 还在：事件在 Pod 删除之后还能存在一段时间，不能据此认为沙箱还在。
            let present = manager
                .runtime
                .pod_status(&record.pod_name)
                .await
                .map_err(|error| backend_failure("find the pod of", sandbox_id, &error))?
                .is_some();
            if !present {
                return Err(no_pod(sandbox_id));
            }
            let lines = manager
                .runtime
                .pod_events(&record.pod_name, fetched as u32)
                .await
                .map_err(|error| backend_failure("read events of", sandbox_id, &error))?;
            (lines.join("\n"), false)
        }
    };
    let placeholder = match kind {
        OpensandboxDiagnosticKind::Logs => "(no logs)",
        OpensandboxDiagnosticKind::Events => "(no events)",
    };
    let raw = if raw.is_empty() {
        placeholder
    } else {
        raw.as_str()
    };
    let (content, truncated) = limit_lines(raw, line_limit(kind), keep_tail);
    let warnings = (normalized == "all")
        .then(|| all_scope_warning(kind).to_string())
        .into_iter()
        .collect();
    Ok(OpensandboxDiagnosticContent {
        sandbox_id: record.sandbox_id,
        kind,
        scope: normalized,
        content: content.into_owned(),
        truncated,
        warnings,
    })
}

fn supported_scopes(kind: OpensandboxDiagnosticKind) -> &'static [&'static str] {
    match kind {
        OpensandboxDiagnosticKind::Logs => &LOG_SCOPES,
        OpensandboxDiagnosticKind::Events => &EVENT_SCOPES,
    }
}

fn line_limit(kind: OpensandboxDiagnosticKind) -> usize {
    match kind {
        OpensandboxDiagnosticKind::Logs => LOG_LINES,
        OpensandboxDiagnosticKind::Events => EVENT_LINES,
    }
}

fn all_scope_warning(kind: OpensandboxDiagnosticKind) -> &'static str {
    match kind {
        OpensandboxDiagnosticKind::Logs => {
            "The current backend only contributes sandbox container logs to the all scope."
        }
        OpensandboxDiagnosticKind::Events => {
            "The current backend only contributes runtime events to the all scope."
        }
    }
}

fn no_pod(sandbox_id: &str) -> OpensandboxError {
    OpensandboxError::new(
        404,
        codes::SANDBOX_NOT_FOUND,
        format!("No pod found for sandbox '{sandbox_id}'"),
    )
}

fn backend_failure(what: &str, sandbox_id: &str, error: &str) -> OpensandboxError {
    log_internal(&format!(
        "opensandbox diagnostics: failed to {what} sandbox {sandbox_id}: {error}"
    ));
    OpensandboxError::new(
        500,
        codes::API_ERROR,
        format!("Failed to {what} sandbox '{sandbox_id}'"),
    )
}

/// 上游的事件行：`f"[{ts}] {type:8s} {reason or 'N/A':20s} {message or ''}"`。
pub(super) fn event_line(event: &SandboxPodEvent) -> String {
    format!(
        "[{}] {:<8} {:<20} {}",
        event.timestamp.as_deref().unwrap_or("N/A"),
        event.kind.as_deref().unwrap_or_default(),
        event.reason.as_deref().unwrap_or("N/A"),
        event.message.as_deref().unwrap_or_default(),
    )
}

/// Python `str.splitlines(keepends=True)`：在 `\n`、`\r\n`、`\r`、`\v`、`\f`、`\x1c`–`\x1e`、
/// `\u{85}`、`\u{2028}`、`\u{2029}` 处切分，行尾符留在前一段里；末尾没有行尾符的残段也算一行。
pub(super) fn split_lines_keep_ends(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        let is_boundary = matches!(
            ch,
            '\n' | '\r'
                | '\u{0b}'
                | '\u{0c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if !is_boundary {
            continue;
        }
        let mut end = index + ch.len_utf8();
        if ch == '\r' && chars.peek().is_some_and(|(_, next)| *next == '\n') {
            chars.next();
            end += 1;
        }
        lines.push(&text[start..end]);
        start = end;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// 上游 `limit_diagnostic_lines`：行数不超过上限时原样返回；超了留最新的（`keep_tail`）
/// 或最早的 `limit` 行，并标记截断。
pub(super) fn limit_lines(content: &str, limit: usize, keep_tail: bool) -> (Cow<'_, str>, bool) {
    let lines = split_lines_keep_ends(content);
    if lines.len() <= limit {
        return (Cow::Borrowed(content), false);
    }
    let kept = if keep_tail {
        &lines[lines.len() - limit..]
    } else {
        &lines[..limit]
    };
    (Cow::Owned(kept.concat()), true)
}

/// Python `repr` 对字符串的写法（上游报错文案里的 `{scope!r}`）：默认单引号；含单引号且不含
/// 双引号时用双引号；反斜杠、引号、换行等转义，其余不可打印字符写成 `\xNN` / `\uNNNN`。
/// 非 ASCII 的可打印性按 `is_control` / `is_whitespace` 近似。
pub(super) fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch == quote => {
                out.push('\\');
                out.push(ch);
            }
            ch if ch.is_ascii_graphic() || ch == ' ' => out.push(ch),
            ch if !ch.is_ascii() && !ch.is_control() && !ch.is_whitespace() => out.push(ch),
            ch if (ch as u32) < 0x100 => {
                let _ = write!(out, "\\x{:02x}", ch as u32);
            }
            ch if (ch as u32) < 0x10000 => {
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            ch => {
                let _ = write!(out, "\\U{:08x}", ch as u32);
            }
        }
    }
    out.push(quote);
    out
}
