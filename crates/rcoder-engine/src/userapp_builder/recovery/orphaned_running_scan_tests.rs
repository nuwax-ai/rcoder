//! 扫描器分发的反例：执行者已消失的 `Running` 操作（没有任何 step 级恢复器认领、
//! 也没有终局证据）此前在 `discover()` 的尾部被静默跳过——连同受理槽位永久围栏该
//! app（生产 app 521/414，2026-12-29/30 起各卡 3–4 天）。

use super::*;
use crate::userapp_builder::creation::fence_settler_tests::{
    FenceRuntime, claimed_state, orphaned_running_state, settled,
};
use shared_types::UserAppOperationKind as Kind;
use shared_types::UserAppOperationState as State;

async fn drain(tasks: &mut RecoveryTasks) -> Vec<(String, anyhow::Result<()>)> {
    let mut results = Vec::new();
    while let Some(result) = tasks.next().await {
        results.push(result);
    }
    results
}

/// 超过收束宽限、没有任何租约回执的 Running Start：一轮扫描即收束为 Failed，
/// 释放 prod 槽位；任务以成功结束（不进入失败告警计数）。
#[tokio::test]
async fn scanner_settles_an_orphaned_running_operation_beyond_the_grace() {
    let runtime = FenceRuntime::scenario(None, None);
    let (state, _dir) =
        orphaned_running_state(runtime, Kind::Start, "op-scan-orphan", Some(0), None).await;
    assert_eq!(
        settled(&state, "op-scan-orphan").await.state,
        State::Running
    );

    let mut tasks = RecoveryTasks::default();
    discover(&state, &mut tasks, &mut None).await.unwrap();
    let results = drain(&mut tasks).await;
    assert_eq!(results.len(), 1, "exactly one recovery task is dispatched");
    assert_eq!(results[0].0, "op-scan-orphan");
    results[0]
        .1
        .as_ref()
        .expect("settlement is a successful recovery task");

    let record = settled(&state, "op-scan-orphan").await;
    assert_eq!(record.state, State::Failed, "never manufacture success");
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["kind"],
        "no_receipt_beyond_grace"
    );
    assert!(
        state
            .userapp_store
            .get_application("fenced")
            .await
            .unwrap()
            .unwrap()
            .active_operations
            .prod
            .is_none(),
        "the admission slot is released with the terminal write"
    );
    assert_eq!(tasks.outcomes.failing_count(), 0);
}

/// 宽限内（执行者可能仍在绑定租约）：扫描器保持记录原样。
#[tokio::test]
async fn scanner_keeps_an_orphaned_running_operation_within_the_grace() {
    let runtime = FenceRuntime::scenario(None, None);
    let (state, _dir) =
        orphaned_running_state(runtime, Kind::Start, "op-scan-fresh", Some(3600), None).await;
    let mut tasks = RecoveryTasks::default();
    discover(&state, &mut tasks, &mut None).await.unwrap();
    let results = drain(&mut tasks).await;
    assert_eq!(results.len(), 1);
    results[0].1.as_ref().expect("kept is not a failure");
    assert_eq!(settled(&state, "op-scan-fresh").await.state, State::Running);
}

/// 租约仍被持有者续期：扫描器不收束。
#[tokio::test]
async fn scanner_keeps_a_running_operation_whose_lease_is_still_held() {
    use crate::userapp_builder::creation::fence_settler_tests::ReceiptVerdict;
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.receipt_verdict.lock().expect("lock") = ReceiptVerdict::Held;
    let receipt = shared_types::UserAppOperationLeaseReceipt::Kubernetes {
        service_type: shared_types::ServiceType::Userapp,
        namespace: "test-ns".into(),
        name: "rcoder-operation-prod-op-scan-held".into(),
        uid: "lease-uid".into(),
        resource_version: "1".into(),
        token: "lease-token".into(),
    };
    let (state, _dir) =
        orphaned_running_state(runtime, Kind::Start, "op-scan-held", Some(0), Some(receipt)).await;
    let mut tasks = RecoveryTasks::default();
    discover(&state, &mut tasks, &mut None).await.unwrap();
    let results = drain(&mut tasks).await;
    assert_eq!(results.len(), 1);
    results[0]
        .1
        .as_ref()
        .expect("a live holder is not a failure");
    assert_eq!(settled(&state, "op-scan-held").await.state, State::Running);
}

/// 探针传输失败：任务以错误结束（交给去重告警），记录保持，下轮再看。
#[tokio::test]
async fn scanner_reports_a_failed_death_probe_without_settling() {
    use crate::userapp_builder::creation::fence_settler_tests::ReceiptVerdict;
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.receipt_verdict.lock().expect("lock") = ReceiptVerdict::Transport;
    let receipt = shared_types::UserAppOperationLeaseReceipt::Kubernetes {
        service_type: shared_types::ServiceType::Userapp,
        namespace: "test-ns".into(),
        name: "rcoder-operation-prod-op-scan-transport".into(),
        uid: "lease-uid".into(),
        resource_version: "1".into(),
        token: "lease-token".into(),
    };
    let (state, _dir) = orphaned_running_state(
        runtime,
        Kind::Start,
        "op-scan-transport",
        Some(0),
        Some(receipt),
    )
    .await;
    let mut tasks = RecoveryTasks::default();
    discover(&state, &mut tasks, &mut None).await.unwrap();
    let results = drain(&mut tasks).await;
    assert_eq!(results.len(), 1);
    assert!(
        results[0].1.is_err(),
        "an unavailable probe is an error, never a settlement"
    );
    assert_eq!(
        settled(&state, "op-scan-transport").await.state,
        State::Running
    );
}

/// 流量唤醒死在 `claimed`（从未派发）：serving 侧恢复遇到非空的 prod 槽位一律拒绝，
/// 应用会被自己的死唤醒记录堵死——扫描器必须在一轮内收束并释放槽位。
#[tokio::test]
async fn scanner_settles_a_claimed_traffic_wake_whose_executor_vanished() {
    let runtime = FenceRuntime::scenario(None, None);
    runtime
        .compute_release_succeeds
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (state, _store) = claimed_state(
        runtime,
        Kind::Start,
        Some(shared_types::UserAppControlCommand::Start { traffic: true }),
        "op-scan-wake-claimed",
        Some(3600),
        true,
    )
    .await;
    assert!(
        settled(&state, "op-scan-wake-claimed")
            .await
            .never_dispatched()
    );

    let mut tasks = RecoveryTasks::default();
    discover(&state, &mut tasks, &mut None).await.unwrap();
    let results = drain(&mut tasks).await;
    assert_eq!(
        results.len(),
        1,
        "the undispatched wake is dispatched to the settler"
    );
    results[0]
        .1
        .as_ref()
        .expect("settlement is a successful recovery task");
    assert_eq!(
        settled(&state, "op-scan-wake-claimed").await.state,
        State::Failed
    );
    assert!(tasks.outcomes.failing_count() == 0);
}
