//! 预检日志。沿用仓库的 `[DIAG]` 诊断前缀：成功记 INFO，失败记 WARN 并附排查提示。
//!
//! 每条日志都带 project_id、已有的 session_id 和 agent pid。任务挂在预检自己的根 span 下，
//! 那个 span 记下了发起这次启动的请求的 trace_id，日志据此归到请求的 trace 上。
//! 密钥不会出现在任何一行里。

use std::fmt;

use tracing::{info, warn};

use super::cooldown::ProbeSource;
use super::inotify::InotifyOutcome;
use super::model_probe::{ModelFailure, ModelProbeReport, redact};
use super::target::{ModelProbeSkip, ModelProbeTarget, ProbeProtocol, anthropic_path_rule_hint};

/// 让每条预检日志都能归到这次请求和这个 agent 进程上
pub(super) struct LogScope<'a> {
    pub(super) project_id: &'a str,
    /// 续聊时待恢复的会话；新会话在预检阶段还没有 session_id
    pub(super) session_id: Option<&'a str>,
    pub(super) agent_pid: u32,
}

impl fmt::Display for LogScope<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "project_id={}, session_id={}, agent_pid={}",
            self.project_id,
            self.session_id.unwrap_or("-"),
            self.agent_pid
        )
    }
}

pub(super) fn inotify(scope: &LogScope<'_>, outcome: &InotifyOutcome) {
    match outcome {
        InotifyOutcome::Ok { uid } => {
            info!("[DIAG] agent startup precheck: inotify=ok, uid={uid}, {scope}");
        }
        InotifyOutcome::Failed {
            uid,
            errno,
            raw,
            kind,
        } => {
            warn!(
                "[DIAG] agent startup precheck: inotify=failed({errno}, os_error={raw}), uid={uid}, {scope}。提示：{}",
                kind.hint()
            );
        }
        InotifyOutcome::Skipped => {
            info!("[DIAG] agent startup precheck: inotify=skipped(non-linux), {scope}");
        }
    }
}

pub(super) fn model(
    scope: &LogScope<'_>,
    target: &ModelProbeTarget,
    source: ProbeSource,
    report: &ModelProbeReport,
) {
    let protocol = target.protocol.as_str();
    let elapsed = report.elapsed.as_millis();
    let source = describe_source(source);
    // 请求发到了哪里：与实际发出的请求出自同一份计算。地址里有查询串或 fragment 时，
    // 它和 base_url 的对应关系并不直观，单靠 base_url 看不出来
    let request = target.request_target().ok();
    let sent = request
        .as_ref()
        .map_or("unbuildable", |request| request.path_and_query.as_str());
    // 地址本身无法解析时不再回显原文：userinfo 或查询串里可能带着凭据，解析错误已经记在 detail
    let base_url = if request.is_some() {
        target.base_url.as_str()
    } else {
        "(unparseable base URL)"
    };
    let endpoint = format!(
        "protocol={protocol}, base_url={}, model={}, request={}",
        redact(base_url, &target.api_key),
        redact(&target.model, &target.api_key),
        redact(sent, &target.api_key)
    );
    match &report.failure {
        None => {
            info!(
                "[DIAG] agent startup precheck: model_probe=ok, {endpoint}, elapsed={elapsed}ms, {source}, {scope}"
            );
        }
        Some(failure) => {
            // “地址原样使用”的 `anthropic` provider 拿不到 Messages 应答时，先把两条路径规则讲清楚
            let hint = match (target.protocol, failure.kind) {
                (
                    ProbeProtocol::Anthropic,
                    ModelFailure::NotFound | ModelFailure::UnexpectedResponse,
                ) => {
                    let agent_url = request.as_ref().map_or_else(
                        || target.base_url.clone(),
                        |request| format!("{}{}", request.origin, request.path_and_query),
                    );
                    format!(
                        "{}{}",
                        failure.kind.hint(),
                        anthropic_path_rule_hint(&redact(&agent_url, &target.api_key))
                    )
                }
                (
                    ProbeProtocol::OpenAiCompatible
                    | ProbeProtocol::OpenAiResponses
                    | ProbeProtocol::AnthropicCompatible,
                    _,
                )
                | (ProbeProtocol::Anthropic, _) => failure.kind.hint().to_owned(),
            };
            warn!(
                "[DIAG] agent startup precheck: model_probe=failed({}), {endpoint}, elapsed={elapsed}ms, {source}, detail=\"{}\", {scope}。提示：{hint}",
                failure.kind.code(),
                failure.detail
            );
        }
    }
}

pub(super) fn model_skipped(scope: &LogScope<'_>, reason: ModelProbeSkip) {
    info!(
        "[DIAG] agent startup precheck: model_probe=skipped({}), {scope}",
        reason.as_str()
    );
}

pub(super) fn model_unavailable(scope: &LogScope<'_>, reason: &str) {
    warn!(
        "[DIAG] agent startup precheck: model_probe=failed({}), detail=\"{reason}\", {scope}。提示：{}",
        ModelFailure::ProbeUnavailable.code(),
        ModelFailure::ProbeUnavailable.hint()
    );
}

fn describe_source(source: ProbeSource) -> String {
    match source {
        ProbeSource::Fresh => "source=probe".to_owned(),
        ProbeSource::Shared => "source=shared(与同时启动的 agent 共用了一次探测)".to_owned(),
        ProbeSource::Cooldown { age } => {
            format!("source=cooldown(复用 {} 秒前的探测结果)", age.as_secs())
        }
    }
}
