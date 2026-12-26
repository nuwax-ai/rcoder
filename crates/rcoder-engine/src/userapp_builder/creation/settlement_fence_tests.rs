//! 创建阶段收束的围栏与回执（围栏 RecoveryRequired 与陈旧 Running 两条路径）：
//! 原生互斥对象缺席时由恢复器以原执行身份登记围栏；观察到的回执先落库，
//! 收束之后按同一身份释放，释放失败留给终态租约扫描器重试。

use super::fence::reconcile_fenced_ensure;
use super::fence_settler_tests::{
    FenceRuntime, runtime_for_authority, settled, stale_running_state,
    stale_storage_captured_state, timed_out_captured_fence_with,
};
use super::stale_running::reconcile_stale_running_creation;
use crate::app_state::AppState;
use container_runtime_api::UnboundBuilderCreationAuthority;
use shared_types::{
    ComputeControlAction, ComputeControlRequest, ComputeExecutorIdentity, ServiceType,
    UserAppAdmission, UserAppAdmissionOutcome, UserAppOperationKind, UserAppOperationLeaseReceipt,
    UserAppOperationScope, UserAppOperationState,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

const EXECUTOR: &str = "executor-fenced";
/// `timed_out_captured_fence_with` 固定使用的操作号。
const TIMED_OUT: &str = "op-timeout-captured";

/// K8s 上 EnsureBuilder 创建执行者持有的租约回执：持有者 `executor:operation`，
/// token 即 operation_id；UID 标识那一个 Lease 对象。
fn original_receipt(operation_id: &str, uid: &str) -> UserAppOperationLeaseReceipt {
    UserAppOperationLeaseReceipt::Kubernetes {
        service_type: ServiceType::UserappBuilder,
        namespace: "isolated-test".into(),
        name: "rcoder-operation-fenced-userapp-builder".into(),
        uid: uid.into(),
        resource_version: "1".into(),
        token: operation_id.into(),
    }
}

fn expired(uid: &str) -> UnboundBuilderCreationAuthority {
    UnboundBuilderCreationAuthority::ExpiredOriginal {
        holder: format!("{EXECUTOR}:{TIMED_OUT}"),
        receipt: original_receipt(TIMED_OUT, uid),
    }
}

fn authority(runtime: &FenceRuntime, value: UnboundBuilderCreationAuthority) {
    *runtime.unbound_creation_authority.lock().expect("lock") = Some(value);
}

async fn await_fence_release(runtime: &FenceRuntime) -> bool {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !runtime.compute_fence_released.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok()
}

/// 用户点了重启：Dev scope 的 Restart 把该业务操作记入 interrupted_operations。
async fn admit_restart(
    state: &Arc<AppState>,
    lifecycle_id: &str,
    key: &str,
) -> ComputeExecutorIdentity {
    let admitted = state
        .userapp_store
        .admit_compute_control(&ComputeControlRequest {
            app_id: "fenced".into(),
            lifecycle_id: lifecycle_id.into(),
            scope: UserAppOperationScope::Dev,
            operation_id: format!("restart-{key}"),
            request_id: format!("restart-{key}-request"),
            request_fingerprint: "ce".repeat(32),
            action: ComputeControlAction::Restart,
            restart_image_roll: true,
            builder_startup_mode: Default::default(),
        })
        .await
        .expect("admit restart");
    let identity = ComputeExecutorIdentity {
        app_id: "fenced".into(),
        lifecycle_id: lifecycle_id.into(),
        scope: admitted.scope,
        operation_id: admitted.operation_id.clone(),
        generation: admitted.generation,
        executor_id: "restart-executor".into(),
    };
    state
        .userapp_store
        .claim_compute_control(&identity, admitted.revision)
        .await
        .expect("claim restart");
    identity
}

async fn drains(state: &Arc<AppState>, identity: &ComputeExecutorIdentity) -> bool {
    let control = state
        .userapp_store
        .get_compute_control("fenced", &identity.operation_id)
        .await
        .expect("read restart record")
        .expect("restart record");
    crate::userapp_builder::compute_control::drain_previous_once(state, &control, identity)
        .await
        .expect("drain observation")
}

// ---------------------------------------------------------------------------
// 陈旧 Running
// ---------------------------------------------------------------------------

/// 生产 app 54 的另一种前提（2026-12-02 独立评审）：孤儿 EnsureBuilder 停在
/// `creation_storage_captured`，而集群里的 Lease 对象已经不在（执行者先释放
/// 后落库时中断、对象被外部清掉）。K8s 只能观察到缺席、没有可续约的围栏，
/// 修复前它永远不收束，这个 builder 的每次 Restart 都卡在 draining_previous。
/// 修复后恢复器以原执行身份登记一个围栏，持到 CAS，然后释放。
#[tokio::test]
async fn storage_captured_with_absent_lease_settles_under_a_registered_fence() {
    let operation_id = "op-storage-absent";
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.builder_workload.lock().expect("lock") = Some("rcoder-app-builder-fenced".into());
    runtime.compute_handoff_vacant.store(true, Ordering::SeqCst);
    runtime
        .compute_fence_available
        .store(true, Ordering::SeqCst);
    authority(&runtime, UnboundBuilderCreationAuthority::Absent);
    let (state, _dir) = stale_storage_captured_state(runtime.clone(), operation_id, 1).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let snapshot = settled(&state, operation_id).await;
    assert_eq!(snapshot.step, "creation_storage_captured");
    assert_eq!(snapshot.state, UserAppOperationState::Running);
    let identity = admit_restart(&state, &snapshot.lifecycle_id, operation_id).await;
    assert!(
        !drains(&state, &identity).await,
        "the orphan operation must block the restart drain before settlement"
    );

    reconcile_stale_running_creation(&state, &snapshot)
        .await
        .expect("settle");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, UserAppOperationState::Failed);
    let evidence = &record.checkpoint["fence_released_evidence"];
    assert_eq!(evidence["authority"]["state"], "absent");
    assert_eq!(
        evidence["fence"], "registered_absent",
        "the settlement must record which fence it held: {evidence}"
    );
    assert_eq!(evidence["builder"]["state"], "live");
    assert_eq!(runtime.compute_fences_registered.load(Ordering::SeqCst), 1);
    assert!(
        await_fence_release(&runtime).await,
        "the registered fence is released once the CAS has returned"
    );
    assert!(
        state
            .userapp_store
            .get_operation_lease("fenced", operation_id)
            .await
            .unwrap()
            .is_none(),
        "an absent mutex leaves no receipt to release"
    );
    assert!(
        drains(&state, &identity).await,
        "the restart must drain once the orphan is settled"
    );
}

/// `creation_storage_captured` 之前的步骤还没有物理写要隔离：原生互斥对象
#[tokio::test]
async fn claimed_creation_with_absent_lease_settles_only_under_registered_fence() {
    let operation_id = "op-claimed-absent";
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.builder_workload.lock().expect("lock") = Some("rcoder-app-builder-fenced".into());
    runtime.compute_handoff_vacant.store(true, Ordering::SeqCst);
    authority(&runtime, UnboundBuilderCreationAuthority::Absent);
    let (state, _dir) = stale_running_state(runtime.clone(), operation_id, 1).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let snapshot = settled(&state, operation_id).await;
    assert_eq!(snapshot.step, "claimed");
    reconcile_stale_running_creation(&state, &snapshot)
        .await
        .expect("scan");
    assert_eq!(
        settled(&state, operation_id).await.state,
        UserAppOperationState::Running
    );
    runtime
        .compute_fence_available
        .store(true, Ordering::SeqCst);
    reconcile_stale_running_creation(&state, &snapshot)
        .await
        .expect("settle");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, UserAppOperationState::Failed);
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["fence"],
        "registered_absent"
    );
    assert_eq!(runtime.compute_fences_registered.load(Ordering::SeqCst), 1);
}

/// 原租约还在（只是过期）：由运行时续约保留，不另登记。
#[tokio::test]
async fn storage_captured_with_expired_original_retains_it_without_registering() {
    let operation_id = "op-storage-retained";
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.builder_workload.lock().expect("lock") = Some("rcoder-app-builder-fenced".into());
    runtime
        .compute_fence_available
        .store(true, Ordering::SeqCst);
    authority(
        &runtime,
        UnboundBuilderCreationAuthority::ExpiredOriginal {
            holder: format!("{EXECUTOR}:{operation_id}"),
            receipt: original_receipt(operation_id, "original-uid"),
        },
    );
    let (state, _dir) = stale_storage_captured_state(runtime.clone(), operation_id, 1).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_stale_running_creation(&state, &snapshot)
        .await
        .expect("settle");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, UserAppOperationState::Failed);
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["fence"],
        "retained_original"
    );
    assert_eq!(runtime.compute_fences_registered.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.compute_releases.load(Ordering::SeqCst), 1);
    assert_eq!(
        runtime.released_receipts.lock().unwrap().as_slice(),
        &[original_receipt(operation_id, "original-uid")],
        "the retained original is released under its persisted receipt"
    );
}

/// 登记围栏本身失败（传输未知）：不收束，下一轮再看。
#[tokio::test]
async fn storage_captured_kept_when_registering_the_absent_lease_fails() {
    let operation_id = "op-storage-register-fails";
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.builder_workload.lock().expect("lock") = Some("rcoder-app-builder-fenced".into());
    runtime.compute_handoff_vacant.store(true, Ordering::SeqCst);
    runtime
        .compute_fence_available
        .store(true, Ordering::SeqCst);
    runtime.compute_fence_fails.store(true, Ordering::SeqCst);
    authority(&runtime, UnboundBuilderCreationAuthority::Absent);
    let (state, _dir) = stale_storage_captured_state(runtime, operation_id, 1).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_stale_running_creation(&state, &snapshot)
        .await
        .expect("scan");
    assert_eq!(
        settled(&state, operation_id).await,
        snapshot,
        "an unknown registration result writes nothing"
    );
}

// ---------------------------------------------------------------------------
// 围栏 RecoveryRequired
// ---------------------------------------------------------------------------

/// 超时后的创建同样可能在 Lease 对象缺席时取证：登记围栏后收束。
#[tokio::test]
async fn timed_out_creation_with_absent_lease_settles_under_a_registered_fence() {
    let runtime = runtime_for_authority(UnboundBuilderCreationAuthority::Absent);
    runtime.compute_handoff_vacant.store(true, Ordering::SeqCst);
    runtime
        .compute_fence_available
        .store(true, Ordering::SeqCst);
    let (state, record) = timed_out_captured_fence_with(runtime.clone(), None).await;
    assert_eq!(record.state, UserAppOperationState::RecoveryRequired);
    reconcile_fenced_ensure(&state, &record)
        .await
        .expect("settle");
    let settled_record = settled(&state, TIMED_OUT).await;
    assert_eq!(settled_record.state, UserAppOperationState::Failed);
    assert_eq!(
        settled_record.checkpoint["fence_released_evidence"]["fence"],
        "registered_absent"
    );
    assert_eq!(runtime.compute_fences_registered.load(Ordering::SeqCst), 1);
    assert!(await_fence_release(&runtime).await);
    assert!(
        state
            .userapp_store
            .get_operation_lease("fenced", TIMED_OUT)
            .await
            .unwrap()
            .is_none()
    );
    // dev 槽已释放：同 scope 新受理 Accepted。
    let admitted = state
        .userapp_store
        .admit_with_input(
            &UserAppAdmission {
                app_id: "fenced".into(),
                lifecycle_id: Some(settled_record.lifecycle_id.clone()),
                operation_id: "op-timeout-retry".into(),
                request_id: Some("req-op-timeout-retry".into()),
                request_fingerprint: "cd".repeat(32),
                kind: UserAppOperationKind::EnsureBuilder,
                command: None,
                metadata: None,
                runtime_policy_on_success: None,
            },
            None,
        )
        .await
        .expect("admit after settle");
    assert!(matches!(admitted, UserAppAdmissionOutcome::Accepted(_)));
}

/// 独立评审 P2（2026-12-02）：通用超时收束拿到 ExpiredOriginal 的回执后只带
/// 证据和 guard，终态 CAS 之后只 drop guard——没有释放调用，终态租约扫描也
/// 找不到绑定。修复后：回执在 CAS 之前落库，CAS 之后按同一身份释放并清掉绑定。
#[tokio::test]
async fn timed_out_creation_binds_the_observed_receipt_and_releases_it_after_settling() {
    let runtime = runtime_for_authority(expired("original-uid"));
    runtime
        .compute_release_succeeds
        .store(true, Ordering::SeqCst);
    let (state, record) = timed_out_captured_fence_with(runtime.clone(), None).await;
    assert!(
        state
            .userapp_store
            .get_operation_lease("fenced", TIMED_OUT)
            .await
            .unwrap()
            .is_none(),
        "the fixture starts without a persisted receipt"
    );
    reconcile_fenced_ensure(&state, &record)
        .await
        .expect("settle");
    let settled_record = settled(&state, TIMED_OUT).await;
    assert_eq!(settled_record.state, UserAppOperationState::Failed);
    assert_eq!(
        settled_record.checkpoint["fence_released_evidence"]["fence"],
        "retained_original"
    );
    assert_eq!(runtime.compute_fences_registered.load(Ordering::SeqCst), 0);
    assert_eq!(
        runtime.released_receipts.lock().unwrap().as_slice(),
        &[original_receipt(TIMED_OUT, "original-uid")],
        "the exact observed receipt is released once"
    );
    assert!(
        state
            .userapp_store
            .get_operation_lease("fenced", TIMED_OUT)
            .await
            .unwrap()
            .is_none(),
        "a successful release forgets the binding"
    );
}

/// 释放失败不回滚收束：记录已是终态，绑定保留给终态租约扫描器重试。
#[tokio::test]
async fn timed_out_creation_keeps_the_bound_receipt_for_terminal_cleanup_when_release_fails() {
    let runtime = runtime_for_authority(expired("original-uid"));
    let (state, record) = timed_out_captured_fence_with(runtime, None).await;
    reconcile_fenced_ensure(&state, &record)
        .await
        .expect("a failed release is not a failed settlement");
    assert_eq!(
        settled(&state, TIMED_OUT).await.state,
        UserAppOperationState::Failed
    );
    let binding = state
        .userapp_store
        .get_operation_lease("fenced", TIMED_OUT)
        .await
        .unwrap()
        .expect("the binding outlives a failed release");
    assert_eq!(binding.receipt, original_receipt(TIMED_OUT, "original-uid"));
    let scanned = state
        .userapp_store
        .scan_terminal_operation_leases(None, 16)
        .await
        .unwrap();
    assert!(
        scanned
            .records
            .iter()
            .any(|candidate| candidate == &binding),
        "the terminal lease scanner must find the binding to retry: {:?}",
        scanned.records
    );
}

/// 缺席且登记不到围栏（名字又被占用、后端不支持）：保持围栏。
#[tokio::test]
async fn timed_out_creation_kept_when_the_absent_lease_cannot_be_registered() {
    let runtime = runtime_for_authority(UnboundBuilderCreationAuthority::Absent);
    runtime.compute_handoff_vacant.store(true, Ordering::SeqCst);
    let (state, record) = timed_out_captured_fence_with(runtime, None).await;
    reconcile_fenced_ensure(&state, &record)
        .await
        .expect("scan");
    assert_eq!(
        settled(&state, TIMED_OUT).await,
        record,
        "without a held fence nothing may change"
    );
}

/// 持久绑定属于另一个回执时不可覆盖：保持围栏、原绑定不动。
#[tokio::test]
async fn timed_out_creation_never_replaces_a_different_persisted_binding() {
    let runtime = runtime_for_authority(expired("observed-uid"));
    let (state, record) = timed_out_captured_fence_with(runtime, None).await;
    let competing = original_receipt(TIMED_OUT, "competing-uid");
    state
        .userapp_store
        .bind_fenced_operation_lease(&record, &competing)
        .await
        .expect("pre-bind a competing receipt");
    reconcile_fenced_ensure(&state, &record)
        .await
        .expect("scan");
    assert_eq!(
        settled(&state, TIMED_OUT).await,
        record,
        "a competing persisted binding keeps the record unsettled"
    );
    assert_eq!(
        state
            .userapp_store
            .get_operation_lease("fenced", TIMED_OUT)
            .await
            .unwrap()
            .expect("binding kept")
            .receipt,
        competing
    );
}

/// 持久绑定就是观察到的那个回执：沿用，收束后只释放这一条。
#[tokio::test]
async fn timed_out_creation_releases_an_identical_persisted_binding_once() {
    let runtime = runtime_for_authority(expired("original-uid"));
    runtime
        .compute_release_succeeds
        .store(true, Ordering::SeqCst);
    let (state, record) = timed_out_captured_fence_with(runtime.clone(), None).await;
    state
        .userapp_store
        .bind_fenced_operation_lease(&record, &original_receipt(TIMED_OUT, "original-uid"))
        .await
        .expect("pre-bind the identical receipt");
    reconcile_fenced_ensure(&state, &record)
        .await
        .expect("settle");
    assert_eq!(
        settled(&state, TIMED_OUT).await.state,
        UserAppOperationState::Failed
    );
    assert_eq!(
        runtime.released_receipts.lock().unwrap().as_slice(),
        &[original_receipt(TIMED_OUT, "original-uid")],
        "the persisted receipt is released exactly once"
    );
    assert!(
        state
            .userapp_store
            .get_operation_lease("fenced", TIMED_OUT)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn timed_out_creation_recovers_expired_registered_fence_with_an_old_binding() {
    let runtime = runtime_for_authority(expired("registered-after-deletion-uid"));
    *runtime.expired_registered_creation_fence.lock().unwrap() =
        Some(original_receipt(TIMED_OUT, "registered-after-deletion-uid"));
    runtime.compute_handoff_vacant.store(true, Ordering::SeqCst);
    runtime
        .compute_fence_available
        .store(true, Ordering::SeqCst);
    runtime
        .compute_release_succeeds
        .store(true, Ordering::SeqCst);
    let (state, record) = timed_out_captured_fence_with(runtime.clone(), None).await;
    let old = original_receipt(TIMED_OUT, "deleted-original-uid");
    state
        .userapp_store
        .bind_fenced_operation_lease(&record, &old)
        .await
        .unwrap();
    reconcile_fenced_ensure(&state, &record).await.unwrap();
    assert_eq!(settled(&state, TIMED_OUT).await, record);
    assert!(
        runtime
            .expired_registered_creation_fence
            .lock()
            .unwrap()
            .is_none()
    );
    assert_eq!(
        state
            .userapp_store
            .get_operation_lease("fenced", TIMED_OUT)
            .await
            .unwrap()
            .unwrap()
            .receipt,
        old
    );
    reconcile_fenced_ensure(&state, &record).await.unwrap();
    assert_eq!(
        settled(&state, TIMED_OUT).await.state,
        UserAppOperationState::Failed
    );
    assert!(await_fence_release(&runtime).await);
}
