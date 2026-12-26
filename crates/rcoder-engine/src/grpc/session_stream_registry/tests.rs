//! per-client 转发架构下的注册表测试（去 ring 重构后）：
//! 首连资格语义、活跃流登记与按 addr/session 关闭、合成事件 payload 合法性。

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use super::*;
use tonic::Code;

fn registry() -> Arc<SessionStreamRegistry> {
    Arc::new(SessionStreamRegistry::new())
}

#[test]
fn registry_default_is_empty() {
    let reg = SessionStreamRegistry::default();
    assert!(reg.is_empty());
    assert_eq!(reg.len(), 0);
}

#[tokio::test]
async fn sse_shutdown_drain_waits_for_task_exit_after_registration_removed() {
    let reg = registry();
    let guard = reg.admit_stream("addr", "original-session").unwrap();
    assert_eq!(reg.shutdown_streams_by_addr("addr"), 1);
    assert!(reg.is_empty(), "discovery map was removed");
    let result = reg
        .drain(tokio::time::Instant::now() + std::time::Duration::from_millis(20))
        .await;
    assert!(
        result.is_err(),
        "cancelled registration does not prove task exit"
    );
    assert!(guard.token().is_cancelled());
    assert!(
        reg.admit_stream("addr", "late-session").is_none(),
        "shutdown must close admission"
    );
    drop(guard);
    reg.drain(tokio::time::Instant::now() + std::time::Duration::from_secs(1))
        .await
        .unwrap();
}

#[test]
fn sse_shutdown_close_cancels_all_existing_streams_and_late_registration() {
    let reg = registry();
    let (before, after) = token_pair();
    reg.register_stream("addr", "old", &before);
    reg.close();
    reg.register_stream("addr", "late", &after);
    assert!(before.is_cancelled());
    assert!(after.is_cancelled());
    assert!(reg.admit_stream("addr", "new").is_none());
}

/// 首连资格：首次 claim true（from_seq=0 兜时间差），后续 false（live-only
/// 不重放——防重复红线），turn 终态归还后新一轮首连重新 true。
#[tokio::test]
async fn first_client_claim_semantics() {
    let reg = registry();
    assert!(reg.claim_first_client("s1"), "first client claims");
    assert!(!reg.claim_first_client("s1"), "second client is live-only");
    assert!(!reg.claim_first_client("s1"), "reconnect stays live-only");
    // turn 终态归还 → 新一轮 turn 的首连重新获得资格
    reg.release_first_client_claim("s1");
    assert!(
        reg.claim_first_client("s1"),
        "claim restored after turn terminal"
    );
    // 连续 double release（release 幂等）后：资格恰好可再授予一次，且只授予一次
    reg.release_first_client_claim("s1");
    reg.release_first_client_claim("s1");
    assert!(
        reg.claim_first_client("s1"),
        "claim available after double release"
    );
    assert!(
        !reg.claim_first_client("s1"),
        "second claim still live-only"
    );
}

#[tokio::test]
async fn captured_stop_claim_only_releases_the_same_claim_incarnation() {
    let reg = registry();
    assert!(reg.claim_first_client("same-sid"));
    let stopped = reg.capture_first_client_claim("same-sid").unwrap();
    assert!(!reg.claim_first_client("same-sid"));
    assert!(!reg.release_first_client_claim_if_current("same-sid", &stopped));
    assert!(!reg.claim_first_client("same-sid"));
    let current = reg.capture_first_client_claim("same-sid").unwrap();
    assert!(reg.release_first_client_claim_if_current("same-sid", &current));
    assert!(!reg.release_first_client_claim_if_current("same-sid", &current));
    assert!(reg.claim_first_client("same-sid"));
}

/// 跨 session 隔离：s1 的资格状态不影响 s2
#[tokio::test]
async fn claim_is_per_session() {
    let reg = registry();
    assert!(reg.claim_first_client("s1"));
    assert!(
        reg.claim_first_client("s2"),
        "independent sessions claim independently"
    );
}

fn token_pair() -> (Arc<CancellationToken>, Arc<CancellationToken>) {
    (
        Arc::new(CancellationToken::new()),
        Arc::new(CancellationToken::new()),
    )
}

/// 按 addr 关闭：只取消匹配地址的登记流，失效 Weak 一并回收
#[tokio::test]
async fn shutdown_streams_by_addr_cancels_only_matching() {
    let reg = registry();
    let (t1, t2) = token_pair();
    reg.register_stream("10.0.0.1:50051", "s1", &t1);
    reg.register_stream("10.0.0.2:50051", "s2", &t2);

    let closed = reg.shutdown_streams_by_addr("10.0.0.1:50051");
    assert_eq!(closed, 1);
    assert!(t1.is_cancelled(), "matching stream cancelled");
    assert!(!t2.is_cancelled(), "other addr untouched");
    // 幂等
    assert_eq!(reg.shutdown_streams_by_addr("10.0.0.1:50051"), 0);
}

/// 按 session 关闭：全表扫描匹配 session 的登记流
#[tokio::test]
async fn shutdown_session_cancels_matching_sessions() {
    let reg = registry();
    let (t1, t2) = token_pair();
    reg.register_stream("10.0.0.1:50051", "s1", &t1);
    reg.register_stream("10.0.0.1:50051", "s2", &t2);

    assert!(reg.shutdown_session("s1"));
    assert!(t1.is_cancelled());
    assert!(!t2.is_cancelled(), "other session untouched");
}

/// task 自然结束（token drop）后 Weak 失效：下次登记懒惰回收，不泄漏计数
#[tokio::test]
async fn dead_registrations_are_lazily_collected() {
    let reg = registry();
    let (t1, t2) = token_pair();
    reg.register_stream("addr", "s1", &t1);
    drop(t1);
    reg.register_stream("addr", "s2", &t2);
    assert_eq!(reg.len(), 1, "dead Weak entry collected on next register");
    // 关闭时失效条目计入 matched 但无法 cancel（已死），活条目正常取消
    let closed = reg.shutdown_streams_by_addr("addr");
    assert_eq!(closed, 1);
    assert!(t2.is_cancelled());
}

#[tokio::test]
async fn shutdown_streams_by_addr_returns_zero_for_unknown_addr() {
    let reg = registry();
    assert_eq!(reg.shutdown_streams_by_addr("unknown:1"), 0);
}

/// 终态错误事件 payload 必须是合法 JSON（前端解析依赖）
#[tokio::test]
async fn terminal_error_event_payload_is_valid_json() {
    let ev = make_terminal_error_event(
        None,
        "en",
        Code::Unavailable,
        "original connect failure",
        "grpc_connect",
        None,
        FailureWindow {
            started_at: None,
            failed_at: chrono::Utc::now(),
        },
    )
    .await
    .unwrap();
    assert_eq!(ev.message_type, "SessionPromptEnd");
    assert_eq!(ev.sub_type, "error");
    assert!(serde_json::from_str::<serde_json::Value>(&ev.payload).is_ok());
}

#[test]
fn stream_error_payload_is_valid_json() {
    let ev = make_stream_error_event(Code::Unavailable, "boom").unwrap();
    assert_eq!(ev.sub_type, "error");
    assert!(serde_json::from_str::<serde_json::Value>(&ev.payload).is_ok());
}

#[test]
fn sse_error_retains_original_transport_cause() {
    let event =
        make_stream_error_event(Code::Unavailable, "subscription_original_failure").unwrap();
    let payload: serde_json::Value = serde_json::from_str(&event.payload).unwrap();
    assert!(
        payload["error_detail"]["detail"]
            .as_str()
            .unwrap()
            .contains("subscription_original_failure")
    );
    assert_eq!(
        payload["message"],
        shared_types::get_error_message(shared_types::ERR_AGENT_CONTAINER_UNAVAILABLE, "en-US")
    );
    assert_eq!(payload["error_detail"]["retryable"], false);
}

/// cursor-reset 哨兵：非终态（不关流），seq=0（不污染游标）
#[test]
fn cursor_reset_event_is_non_terminal_zero_seq() {
    let ev = make_cursor_reset_event().unwrap();
    assert_eq!(ev.message_type, "StreamReset");
    assert_eq!(ev.seq, 0);
    assert!(!is_stream_closing(&ev.message_type, &ev.sub_type));
    assert!(!is_turn_terminal(&ev.message_type, &ev.sub_type));
}

/// 终端判定分档：end_turn/error 是 turn 边界 + 关流；stream_ended 仅关流；
/// cancelled 两档都不触发（用户连发消息自动取消的常态事件）
#[test]
fn terminal_classification_semantics() {
    assert!(is_turn_terminal("SessionPromptEnd", "end_turn"));
    assert!(is_turn_terminal("SessionPromptEnd", "error"));
    assert!(!is_turn_terminal("SessionPromptEnd", "cancelled"));
    assert!(is_stream_closing("SessionPromptEnd", "stream_ended"));
    assert!(!is_stream_closing("SessionPromptEnd", "cancelled"));
    assert!(!is_stream_closing(
        "AgentSessionUpdate",
        "agent_message_chunk"
    ));
}

/// R06 反例: 真实 notifier 会产生 max_tokens/max_turn_requests/refusal 终态,
/// 终端判定不得只认 end_turn/error——否则真实 Prompt 已结束、状态 Idle,
/// SSE 流仍保持到 NoActiveTask 兜底, 且末事件被替换成合成 end_turn。
/// 未知停止原因("unknown")不得伪造成终态。
#[test]
fn quota_and_refusal_stop_reasons_are_terminal() {
    for sub in ["max_tokens", "max_turn_requests", "refusal"] {
        assert!(is_turn_terminal("SessionPromptEnd", sub), "{sub}");
        assert!(is_stream_closing("SessionPromptEnd", sub), "{sub}");
    }
    assert!(!is_turn_terminal("SessionPromptEnd", "unknown"));
    assert!(!is_stream_closing("SessionPromptEnd", "unknown"));
}
#[tokio::test]
async fn delayed_retirement_closes_only_captured_connections_with_reused_sid_and_address() {
    let registry = Arc::new(SessionStreamRegistry::new());
    let original = registry.admit_stream("same-endpoint", "same-sid").unwrap();
    let old_token = original.token();
    let captured = registry.capture_session_streams("same-sid");
    // Establish a later real forwarding registration after the old retirement
    // took its snapshot, including the same address and same session ID.
    let newer = registry.admit_stream("same-endpoint", "same-sid").unwrap();
    let newer_token = newer.token();
    let unrelated = registry
        .admit_stream("same-endpoint", "different-sid")
        .unwrap();
    let unrelated_token = unrelated.token();
    registry.shutdown_captured_streams(captured);
    assert!(old_token.is_cancelled());
    assert!(!newer_token.is_cancelled());
    assert!(!unrelated_token.is_cancelled());
    drop(original);
    assert!(
        !newer_token.is_cancelled(),
        "old task Drop must preserve the successor registration"
    );
    drop(newer);
    drop(unrelated);
    registry
        .drain(tokio::time::Instant::now() + std::time::Duration::from_secs(1))
        .await
        .unwrap();
}

#[test]
fn synchronous_transport_fallback_is_friendly_without_losing_h2_cause() {
    let event = make_stream_error_event(tonic::Code::Internal, "h2 stream reset").unwrap();
    let p: serde_json::Value = serde_json::from_str(&event.payload).unwrap();
    assert_eq!(
        p["message"],
        shared_types::get_error_message(shared_types::ERR_AGENT_CONTAINER_UNAVAILABLE, "en-US")
    );
    assert_eq!(p["code"], "GRPC_INTERNAL");
    assert!(
        p["error_detail"]["detail"]
            .as_str()
            .unwrap()
            .contains("h2 stream reset")
    );
}

#[test]
fn typed_sse_error_payload_preserves_wire_shape_and_keeps_full_detail() {
    let payload = StreamErrorPayload::new(
        Code::Unavailable,
        "original \"cause\"\npassword=hidden-marker",
        "en-US",
        "grpc_stream",
    );
    let encoded = serde_json::to_string(&payload).unwrap();
    let wire: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(
        wire.as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>(),
        ["code", "message", "error_detail"].into_iter().collect()
    );
    assert_eq!(wire["code"], "GRPC_SERVICE_UNAVAILABLE");
    assert_eq!(wire["error_detail"]["stage"], "grpc_stream");
    assert_eq!(
        wire["error_detail"]["reason_code"],
        "GRPC_SERVICE_UNAVAILABLE"
    );
    assert!(wire["error_detail"].get("task_id").is_none());
    assert!(wire["error_detail"].get("service_id").is_none());
    assert!(wire.get("observed_container_state").is_none());
    // 脱敏已移除：错误详情原样透传，便于部署方直接看到失败原因。
    assert!(
        encoded.contains("hidden-marker"),
        "error detail must keep the original text: {encoded}"
    );
    assert!(
        wire["error_detail"]["detail"]
            .as_str()
            .unwrap()
            .contains("\"cause\"\n")
    );
}

#[test]
fn typed_sse_observation_preserves_original_error_fields() {
    let mut payload = StreamErrorPayload::new(
        Code::Internal,
        "original h2 \"failure\"\napi_key=hidden-marker",
        "en-US",
        "grpc_connect",
    );
    payload.error_detail.task_id = Some("captured-task".into());
    payload.error_detail.service_id = Some("captured-service".into());
    payload.observed_container_state =
        Some("existing OOM observation \"quoted\"\nsecond line".into());
    let normal: serde_json::Value = serde_json::to_value(&payload).unwrap();
    assert_eq!(
        normal["observed_container_state"],
        "existing OOM observation \"quoted\"\nsecond line"
    );
    assert_eq!(normal["error_detail"]["task_id"], "captured-task");
    assert_eq!(normal["error_detail"]["service_id"], "captured-service");
    let event = payload
        .into_event(Some("original-request".into()), 1234)
        .unwrap();
    assert_eq!(event.message_type, "SessionPromptEnd");
    assert_eq!(event.sub_type, "error");
    assert_eq!(event.seq, 0);
    assert_eq!(event.request_id.as_deref(), Some("original-request"));
    assert_eq!(event.timestamp, 1234);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&event.payload).unwrap(),
        normal
    );
    // 脱敏已移除：payload 保留原始错误文本。
    assert!(
        event.payload.contains("hidden-marker"),
        "payload must keep the original text: {}",
        event.payload
    );
}

#[test]
fn typed_synthetic_status_messages_keep_existing_wire_contract() {
    for (event, message_type, sub_type, reason, description) in [
        (
            make_prompt_end_event().unwrap(),
            "SessionPromptEnd",
            "end_turn",
            "EndTurn",
            "Agent has no task in execution",
        ),
        (
            make_cursor_reset_event().unwrap(),
            "StreamReset",
            "epoch_changed",
            "EpochChanged",
            "Agent stream epoch changed; reset your dedup cursor",
        ),
    ] {
        assert_eq!(event.message_type, message_type);
        assert_eq!(event.sub_type, sub_type);
        assert_eq!(event.seq, 0);
        assert!(event.request_id.is_none());
        let wire: serde_json::Value = serde_json::from_str(&event.payload).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"reason":reason,"description":description})
        );
    }
}
