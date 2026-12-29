//! 诊断接口的核心逻辑：定位信息、日志与事件的截断、scope 判定、Pod 不在、读 K8s 失败。
//!
//! 数值与文案对照上游 rc.4 的 `services/k8s/k8s_diagnostics.py` 与它的用例
//! （`server/tests/k8s/test_k8s_diagnostics.py`、`server/tests/test_diagnostics.py`）。

use docker_manager::runtime::k8s_sandbox_diagnostics::SandboxPodEvent;
use shared_types::sandbox::{
    OpensandboxControl, OpensandboxDiagnosticKind, OpensandboxError, OpensandboxInstanceState,
    codes,
};

use super::super::diagnostics::{event_line, limit_lines, python_repr, split_lines_keep_ends};
use super::Harness;

const LOGS: OpensandboxDiagnosticKind = OpensandboxDiagnosticKind::Logs;
const EVENTS: OpensandboxDiagnosticKind = OpensandboxDiagnosticKind::Events;

fn lines(count: usize) -> String {
    (0..count).map(|index| format!("line {index}\n")).collect()
}

#[tokio::test]
async fn context_says_where_the_sandbox_lives_whatever_its_state() {
    let h = Harness::new(5, 1).await;
    let id = "sbx-ctx";
    h.running(id, "tenant-a", "key-1").await;

    let context = h
        .manager
        .diagnostic_context(&h.principal, id)
        .await
        .expect("context");
    assert_eq!(context.sandbox_id, id);
    assert_eq!(context.state, OpensandboxInstanceState::Running);
    assert_eq!(
        context.backend_identifiers,
        [
            ("namespace".to_string(), "nuwax-e2b".to_string()),
            ("podName".to_string(), "osb-sbx-ctx".to_string()),
            ("podUid".to_string(), "uid-1".to_string()),
        ]
        .into_iter()
        .collect(),
        "后端固定是 K8s：namespace、Pod 名，拿到 uid 之后还有 uid"
    );

    // 创建中：还没有 uid，其余照给
    h.pending("sbx-new").await;
    let pending = h
        .manager
        .diagnostic_context(&h.principal, "sbx-new")
        .await
        .expect("pending context");
    assert_eq!(pending.state, OpensandboxInstanceState::Pending);
    assert!(!pending.backend_identifiers.contains_key("podUid"));
    assert_eq!(
        pending.backend_identifiers["podName"], "osb-sbx-new",
        "Pod 名在建 Pod 之前就定了"
    );

    // 已终结的实例也查得到：事后排查正是它的用途
    for state in [
        OpensandboxInstanceState::Terminated,
        OpensandboxInstanceState::Failed,
    ] {
        h.store.edit_row(id, |row| row.desired_state = state);
        let context = h
            .manager
            .diagnostic_context(&h.principal, id)
            .await
            .expect("terminal context");
        assert_eq!(context.state, state);
    }

    // 别的租户的、不存在的：同一个 404
    for principal in [&h.principal, &h.stranger] {
        let error = h
            .manager
            .diagnostic_context(principal, "no-such")
            .await
            .expect_err("missing");
        assert_eq!((error.status, error.code), (404, codes::SANDBOX_NOT_FOUND));
    }
    let foreign = h
        .manager
        .diagnostic_context(&h.stranger, id)
        .await
        .expect_err("not ours");
    assert_eq!(foreign.code, codes::SANDBOX_NOT_FOUND);
}

/// 多取一行判断有没有被截断；日志留最新的 100 行。数值对照上游
/// `test_stable_log_diagnostics_policy_is_owned_by_kubernetes_service`。
#[tokio::test]
async fn logs_keep_the_newest_hundred_lines_and_say_so_when_cut() {
    let h = Harness::new(5, 1).await;
    let id = "sbx-logs";
    h.running(id, "tenant-a", "key-1").await;

    let expected: Vec<String> = (150..250).map(|index| format!("line {index}\n")).collect();
    h.runtime.pod_logs(id, &lines(250));
    let content = h
        .manager
        .diagnostics(&h.principal, id, LOGS, "container")
        .await
        .expect("logs");
    assert_eq!(content.sandbox_id, id);
    assert_eq!(content.kind, LOGS);
    assert_eq!(content.scope, "container");
    assert!(content.truncated);
    assert_eq!(
        content.content,
        expected.concat(),
        "kubelet 给最后 101 行，这里再留最后 100 行"
    );
    assert!(content.warnings.is_empty(), "container 不带说明");
    assert_eq!(
        h.runtime.log_requests(),
        [(format!("osb-{id}"), 101)],
        "向上多取一行"
    );

    // 正好 100 行：不截断，原样返回（行尾的换行留着）
    h.runtime.pod_logs(id, &lines(100));
    let content = h
        .manager
        .diagnostics(&h.principal, id, LOGS, "container")
        .await
        .expect("logs");
    assert_eq!((content.truncated, content.content), (false, lines(100)));

    // 没有日志
    h.runtime.pod_logs(id, "");
    let content = h
        .manager
        .diagnostics(&h.principal, id, LOGS, "container")
        .await
        .expect("logs");
    assert_eq!(
        (content.truncated, content.content.as_str()),
        (false, "(no logs)")
    );
}

/// 事件留最早的 50 条。数值对照上游 `test_stable_event_diagnostics_policy_is_owned_by_kubernetes_service`。
#[tokio::test]
async fn events_keep_the_oldest_fifty_and_say_so_when_cut() {
    let h = Harness::new(5, 1).await;
    let id = "sbx-events";
    h.running(id, "tenant-a", "key-1").await;
    let sixty: Vec<String> = (0..60).map(|index| format!("event {index}")).collect();
    let borrowed: Vec<&str> = sixty.iter().map(String::as_str).collect();
    h.runtime.pod_events(id, &borrowed);
    // 留下的每一行带着自己的换行，所以第 50 行后面还有一个（Python 的 splitlines(keepends=True) 同样如此）
    let first_fifty = format!("{}\n", sixty[..50].join("\n"));

    let content = h
        .manager
        .diagnostics(&h.principal, id, EVENTS, "runtime")
        .await
        .expect("events");
    assert_eq!(content.kind, EVENTS);
    assert_eq!(content.scope, "runtime");
    assert!(content.truncated);
    assert_eq!(
        content.content, first_fifty,
        "API 给前 51 条，这里再留前 50 条，每行一条"
    );
    assert!(content.warnings.is_empty());
    assert_eq!(h.runtime.event_requests(), [(format!("osb-{id}"), 51)]);

    // 正好 50 条不截断；没有事件是占位文本
    h.runtime.pod_events(id, &borrowed[..50]);
    let content = h
        .manager
        .diagnostics(&h.principal, id, EVENTS, "runtime")
        .await
        .expect("events");
    // 正好 50 条：不截断，原样返回，末尾自然没有换行
    assert_eq!(
        (content.truncated, content.content.as_str()),
        (false, sixty[..50].join("\n").as_str())
    );
    h.runtime.pod_events(id, &[]);
    let content = h
        .manager
        .diagnostics(&h.principal, id, EVENTS, "runtime")
        .await
        .expect("events");
    assert_eq!(
        (content.truncated, content.content.as_str()),
        (false, "(no events)")
    );
}

#[tokio::test]
async fn scope_is_normalized_and_all_carries_the_backend_limitation() {
    let h = Harness::new(5, 1).await;
    let id = "sbx-scope";
    h.running(id, "tenant-a", "key-1").await;
    h.runtime.pod_logs(id, "a log line\n");
    h.runtime.pod_events(id, &["an event"]);

    for (kind, scope, expected, warning) in [
        (
            LOGS,
            "ALL",
            "all",
            "The current backend only contributes sandbox container logs to the all scope.",
        ),
        (LOGS, " Container ", "container", ""),
        (
            EVENTS,
            "All",
            "all",
            "The current backend only contributes runtime events to the all scope.",
        ),
        (EVENTS, "RUNTIME", "runtime", ""),
    ] {
        let content = h
            .manager
            .diagnostics(&h.principal, id, kind, scope)
            .await
            .expect("content");
        assert_eq!(content.scope, expected, "{scope}");
        assert_eq!(
            content.warnings,
            (!warning.is_empty())
                .then(|| warning.to_string())
                .into_iter()
                .collect::<Vec<_>>(),
            "{scope}"
        );
    }
}

/// 不支持的 scope：400，文案用调用方给的原值（引号写法照 Python repr）；并且先于一切——
/// 存储与集群都不碰，所以沙箱不存在时报的也是 400（上游 `list_pods.assert_not_called()`）。
#[tokio::test]
async fn an_unsupported_scope_is_rejected_before_the_store_or_the_cluster() {
    let h = Harness::new(5, 1).await;
    let message = |word: &str, scope: &str, supported: &str| {
        format!("Unsupported {word} diagnostics scope {scope}. Supported scopes: {supported}.")
    };
    for (kind, scope, expected) in [
        (
            LOGS,
            "lifecycle",
            message("logs", "'lifecycle'", "container, all"),
        ),
        (
            LOGS,
            "runtime",
            message("logs", "'runtime'", "container, all"),
        ),
        (
            EVENTS,
            "network",
            message("events", "'network'", "runtime, all"),
        ),
        (
            EVENTS,
            "container",
            message("events", "'container'", "runtime, all"),
        ),
        (
            LOGS,
            " Life'Cycle ",
            // 含单引号、不含双引号：Python repr 改用双引号
            message("logs", "\" Life'Cycle \"", "container, all"),
        ),
        (LOGS, "", message("logs", "''", "container, all")),
    ] {
        let error: OpensandboxError = h
            .manager
            .diagnostics(&h.principal, "no-such-sandbox", kind, scope)
            .await
            .expect_err("unsupported scope");
        assert_eq!(error.status, 400, "{scope:?}");
        assert_eq!(error.code, codes::DIAGNOSTICS_SCOPE_UNSUPPORTED);
        assert_eq!(error.message, expected, "{scope:?}");
    }
    assert!(h.runtime.log_requests().is_empty());
    assert!(h.runtime.event_requests().is_empty());
}

#[tokio::test]
async fn a_sandbox_whose_pod_is_gone_is_404_even_if_events_linger() {
    let h = Harness::new(5, 1).await;
    let id = "sbx-gone";
    h.running(id, "tenant-a", "key-1").await;
    // Pod 对象没了，但（模拟）事件列表里还有它的记录
    h.runtime.forget_pod(id);
    h.runtime.pod_events(id, &["stale event"]);

    for (kind, scope) in [(LOGS, "container"), (EVENTS, "runtime")] {
        let error = h
            .manager
            .diagnostics(&h.principal, id, kind, scope)
            .await
            .expect_err("pod is gone");
        assert_eq!((error.status, error.code), (404, codes::SANDBOX_NOT_FOUND));
        assert_eq!(
            error.message,
            format!("No pod found for sandbox '{id}'"),
            "{kind:?}"
        );
    }
    // 定位信息只读登记的行：Pod 没了照样给
    assert!(h.manager.diagnostic_context(&h.principal, id).await.is_ok());

    // 别的租户问同一个沙箱：先被租户检查拦下，也是 404
    let foreign = h
        .manager
        .diagnostics(&h.stranger, id, LOGS, "container")
        .await
        .expect_err("not ours");
    assert_eq!(foreign.code, codes::SANDBOX_NOT_FOUND);
}

/// 读 K8s 失败：500 `KUBERNETES::API_ERROR`，文案里不带 API server 的原文（进日志）。
#[tokio::test]
async fn a_failed_kubernetes_read_is_a_500_without_the_api_server_text() {
    let h = Harness::new(5, 1).await;
    let id = "sbx-api";
    h.running(id, "tenant-a", "key-1").await;

    for (kind, scope, what) in [
        // 日志只有一次读取
        (LOGS, "container", "read logs of"),
        // 事件先查 Pod 再列事件：哪一步失败，文案就指向哪一步
        (EVENTS, "runtime", "read events of"),
    ] {
        h.runtime.api_errors(1);
        let error = h
            .manager
            .diagnostics(&h.principal, id, kind, scope)
            .await
            .expect_err("api error");
        assert_eq!((error.status, error.code), (500, codes::API_ERROR));
        assert_eq!(error.message, format!("Failed to {what} sandbox '{id}'"));
        assert!(
            !error.message.contains("unable to handle"),
            "API server 的原文不外泄：{}",
            error.message
        );
    }

    h.runtime.status_errors(1);
    let error = h
        .manager
        .diagnostics(&h.principal, id, EVENTS, "runtime")
        .await
        .expect_err("pod lookup failed");
    assert_eq!((error.status, error.code), (500, codes::API_ERROR));
    assert_eq!(
        error.message,
        format!("Failed to find the pod of sandbox '{id}'")
    );
}

// ---------------------------------------------------------------- 纯函数

/// 与 Python `str.splitlines(keepends=True)` 逐例一致：行边界的全集、`\r\n` 算一个、
/// 末尾没有行尾符的残段也算一行、空串没有行。
#[test]
fn line_splitting_follows_python() {
    let split = |text: &str| split_lines_keep_ends(text).join("|");
    for (text, expected) in [
        ("a\nb\n", "a\n|b\n"),
        ("a\r\nb\rc\n", "a\r\n|b\r|c\n"),
        ("x\r\n\r\ny", "x\r\n|\r\n|y"),
        ("a\n\n", "a\n|\n"),
        ("\n", "\n"),
        ("a\r", "a\r"),
        ("abc", "abc"),
        ("", ""),
        (
            "a\u{0b}b\u{0c}\x1c\x1d\x1ec",
            "a\x0b|b\x0c|\x1c|\x1d|\x1e|c",
        ),
        ("a\u{85}b\u{2028}c\u{2029}", "a\u{85}|b\u{2028}|c\u{2029}"),
        // \x1b 不是行边界：终端转义序列留在同一行
        ("a\x1b[31mb\nc", "a\x1b[31mb\n|c"),
    ] {
        assert_eq!(split(text), expected, "{text:?}");
    }
    assert!(split_lines_keep_ends("").is_empty());
}

#[test]
fn the_line_limit_keeps_the_tail_or_the_head_and_marks_the_cut() {
    let (content, truncated) = limit_lines("a\nb\nc", 2, true);
    assert_eq!((content.as_ref(), truncated), ("b\nc", true));
    let (content, truncated) = limit_lines("a\nb\nc", 2, false);
    assert_eq!((content.as_ref(), truncated), ("a\nb\n", true));
    let (content, truncated) = limit_lines("a\nb\n", 2, true);
    assert_eq!((content.as_ref(), truncated), ("a\nb\n", false));
    let (content, truncated) = limit_lines("(no logs)", 100, true);
    assert_eq!((content.as_ref(), truncated), ("(no logs)", false));
}

/// 与 Python `repr` 逐例一致（报错文案里的 `{scope!r}`）。
#[test]
fn quoting_follows_python_repr() {
    for (text, expected) in [
        ("lifecycle", "'lifecycle'"),
        ("", "''"),
        ("it's", "\"it's\""),
        ("it\"s", "'it\"s'"),
        ("it's \"both\"", "'it\\'s \"both\"'"),
        ("a\\b", "'a\\\\b'"),
        ("a\nb\r c\td", "'a\\nb\\r c\\td'"),
        ("\0\x7f", "'\\x00\\x7f'"),
        ("\x1b[31m", "'\\x1b[31m'"),
        ("é 漢字 😀", "'é 漢字 😀'"),
        ("\u{a0}\u{2028}", "'\\xa0\\u2028'"),
        ("\u{85}", "'\\x85'"),
    ] {
        assert_eq!(python_repr(text), expected, "{text:?}");
    }
}

/// 事件行：`[ts] 类型(8) 原因(20) 消息`，列宽只补不截；缺的给 N/A 或空。期望值取自 Python 的同一个格式串。
#[test]
fn events_are_rendered_one_per_line_like_upstream() {
    let event = |timestamp: Option<&str>,
                 kind: Option<&str>,
                 reason: Option<&str>,
                 message: Option<&str>| SandboxPodEvent {
        timestamp: timestamp.map(str::to_string),
        kind: kind.map(str::to_string),
        reason: reason.map(str::to_string),
        message: message.map(str::to_string),
    };
    let rendered = [
        event(
            Some("2026-01-01T00:00:00Z"),
            Some("Warning"),
            Some("Failed"),
            Some("container failed"),
        ),
        event(
            Some("2026-01-01T00:00:01.000000Z"),
            Some("Normal"),
            None,
            None,
        ),
        event(None, None, None, None),
        event(
            None,
            Some("Info"),
            Some("ReasonNameLongerThanTwenty"),
            Some("a  b"),
        ),
    ]
    .each_ref()
    .map(event_line);
    assert_eq!(
        rendered,
        [
            "[2026-01-01T00:00:00Z] Warning  Failed               container failed",
            "[2026-01-01T00:00:01.000000Z] Normal   N/A                  ",
            "[N/A]          N/A                  ",
            "[N/A] Info     ReasonNameLongerThanTwenty a  b",
        ]
    );
}
