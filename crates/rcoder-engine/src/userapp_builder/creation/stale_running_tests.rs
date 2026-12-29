// ============================================================================
// 陈旧 Running EnsureBuilder 证据化收束测试（生产 app 50/128 形态）
// ============================================================================

use super::fence_settler_tests::{
    FenceRuntime, fence_state, runtime_state_with_config, settled, stale_running_state,
    stale_storage_captured_state,
};
use crate::app_state::AppState;
use crate::userapp_builder::compute_control;
use container_runtime_api::UnboundBuilderCreationAuthority;
use shared_types::{UserAppAdmission, UserAppAdmissionOutcome, UserAppOperationKind};
use std::sync::Arc;

use super::stale_running::reconcile_stale_running_creation;

fn authority(runtime: &FenceRuntime, value: UnboundBuilderCreationAuthority) {
    *runtime.unbound_creation_authority.lock().expect("lock") = Some(value);
}

/// 正向（生产事故形态）：权威过期 + 同生命周期存活 builder → Failed 收束、
/// slot 释放、原入口可再受理。
#[tokio::test]
async fn stale_running_settles_with_expired_authority_and_live_builder() {
    let operation_id = "op-stale-live";
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.builder_workload.lock().expect("lock") = Some("rcoder-app-builder-fenced".into());
    authority(
        &runtime,
        UnboundBuilderCreationAuthority::ExpiredOriginal {
            holder: "executor-fenced:op-stale-live".into(),
            receipt: shared_types::UserAppOperationLeaseReceipt::Docker {
                service_type: shared_types::ServiceType::UserappBuilder,
                device: 1,
                inode: 1,
                token: "executor-fenced".into(),
            },
        },
    );
    let (state, _dir) = stale_running_state(runtime, operation_id, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_stale_running_creation(&state, &snapshot)
        .await
        .expect("settle");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, shared_types::UserAppOperationState::Failed);
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["kind"],
        "stale_running_authority_lost"
    );
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["authority"]["state"],
        "expired_original"
    );
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["builder"]["state"],
        "live"
    );
    assert!(
        record
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("stale running released")),
        "{:?}",
        record.error_message
    );
    // dev slot 已释放：同 scope 新受理 Accepted。
    let admitted = state
        .userapp_store
        .admit_with_input(
            &UserAppAdmission {
                app_id: "fenced".into(),
                lifecycle_id: Some(record.lifecycle_id.clone()),
                operation_id: format!("{operation_id}-retry"),
                request_id: Some(format!("req-{operation_id}-retry")),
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

/// 权威缺席 + builder 后端正向证实缺席 → 同样收束（后续走正常 ensure 或
/// retained-storage 恢复，不在观察阶段重放创建）。
#[tokio::test]
async fn stale_running_settles_when_authority_absent_and_builder_proven_absent() {
    let operation_id = "op-stale-absent";
    let runtime = FenceRuntime::scenario(None, None);
    runtime
        .builder_absent_proven
        .store(true, std::sync::atomic::Ordering::SeqCst);
    authority(&runtime, UnboundBuilderCreationAuthority::Absent);
    let (state, _dir) = stale_running_state(runtime, operation_id, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_stale_running_creation(&state, &snapshot)
        .await
        .expect("settle");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, shared_types::UserAppOperationState::Failed);
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["authority"]["state"],
        "absent"
    );
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["builder"]["state"],
        "absent_proven"
    );
}

/// 活权威（原生互斥仍被本执行身份续约）：恢复线程不得抢占，保持 Running。
#[tokio::test]
async fn stale_running_kept_while_original_authority_active() {
    let operation_id = "op-stale-active";
    let runtime = FenceRuntime::scenario(None, None);
    authority(&runtime, UnboundBuilderCreationAuthority::ActiveOriginal);
    let (state, _dir) = stale_running_state(runtime, operation_id, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_stale_running_creation(&state, &snapshot)
        .await
        .expect("scan");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, shared_types::UserAppOperationState::Running);
    assert!(record.checkpoint.get("fence_released_evidence").is_none());
}

/// 外来权威（互斥对象属其他执行）：不可判断、不可释放，保持。
#[tokio::test]
async fn stale_running_kept_for_foreign_authority() {
    let operation_id = "op-stale-foreign";
    let runtime = FenceRuntime::scenario(None, None);
    authority(
        &runtime,
        UnboundBuilderCreationAuthority::Foreign {
            holder: Some("other-executor:other-op".into()),
        },
    );
    let (state, _dir) = stale_running_state(runtime, operation_id, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_stale_running_creation(&state, &snapshot)
        .await
        .expect("scan");
    assert_eq!(
        settled(&state, operation_id).await.state,
        shared_types::UserAppOperationState::Running
    );
}

/// 后端不支持免回执观测（默认）：保守保持，不空转放行。
#[tokio::test]
async fn stale_running_kept_when_authority_observation_unsupported() {
    let operation_id = "op-stale-unsupported";
    let runtime = FenceRuntime::scenario(None, None);
    let (state, _dir) = stale_running_state(runtime, operation_id, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_stale_running_creation(&state, &snapshot)
        .await
        .expect("scan");
    assert_eq!(
        settled(&state, operation_id).await.state,
        shared_types::UserAppOperationState::Running
    );
}

/// 权威观测传输失败：未知 ≠ 死亡，保持。
#[tokio::test]
async fn stale_running_kept_when_authority_observation_fails() {
    let operation_id = "op-stale-transport";
    let runtime = FenceRuntime::scenario(None, None);
    runtime
        .unbound_authority_transport_fails
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (state, _dir) = stale_running_state(runtime, operation_id, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_stale_running_creation(&state, &snapshot)
        .await
        .expect("scan");
    assert_eq!(
        settled(&state, operation_id).await.state,
        shared_types::UserAppOperationState::Running
    );
}

/// 副作用不确定（builder 非活体且缺席未被证实）：保持。
#[tokio::test]
async fn stale_running_kept_when_builder_state_indefinite() {
    let operation_id = "op-stale-indefinite";
    let runtime = FenceRuntime::scenario(None, None);
    authority(&runtime, UnboundBuilderCreationAuthority::Absent);
    // builder_absent_proven=false 且无 workload → 非活体、未证实缺席。
    let (state, _dir) = stale_running_state(runtime, operation_id, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_stale_running_creation(&state, &snapshot)
        .await
        .expect("scan");
    assert_eq!(
        settled(&state, operation_id).await.state,
        shared_types::UserAppOperationState::Running
    );
}

/// 合法确认窗口内（claimed revision 年龄 < ensure_timeout）：不进入取证，
/// 保持 Running——活跃执行者不被恢复线程抢占。
#[tokio::test]
async fn stale_running_kept_within_confirmation_window() {
    let operation_id = "op-stale-fresh";
    let runtime = FenceRuntime::scenario(None, None);
    authority(
        &runtime,
        UnboundBuilderCreationAuthority::ExpiredOriginal {
            holder: "executor-fenced:op-stale-fresh".into(),
            receipt: shared_types::UserAppOperationLeaseReceipt::Docker {
                service_type: shared_types::ServiceType::UserappBuilder,
                device: 1,
                inode: 1,
                token: "executor-fenced".into(),
            },
        },
    );
    // ensure_timeout=90s，记录刚 claim（年龄 ~0）→ 窗口内。
    let (state, _dir) = stale_running_state(runtime, operation_id, 90).await;
    let snapshot = settled(&state, operation_id).await;
    reconcile_stale_running_creation(&state, &snapshot)
        .await
        .expect("scan");
    assert_eq!(
        settled(&state, operation_id).await.state,
        shared_types::UserAppOperationState::Running
    );
}

/// 窄门锁：RecoveryRequired 记录不经陈旧 Running 路径（围栏 settler 保有
/// 原语义）。调用后状态不变。
#[tokio::test]
async fn stale_running_path_ignores_recovery_required_records() {
    let operation_id = "op-stale-fenced";
    let runtime = FenceRuntime::scenario(None, None);
    authority(
        &runtime,
        UnboundBuilderCreationAuthority::ExpiredOriginal {
            holder: "executor-fenced:op-stale-fenced".into(),
            receipt: shared_types::UserAppOperationLeaseReceipt::Docker {
                service_type: shared_types::ServiceType::UserappBuilder,
                device: 1,
                inode: 1,
                token: "executor-fenced".into(),
            },
        },
    );
    let (state, _dir) =
        fence_state(runtime, UserAppOperationKind::EnsureBuilder, operation_id).await;
    let snapshot = settled(&state, operation_id).await;
    assert_eq!(
        snapshot.state,
        shared_types::UserAppOperationState::RecoveryRequired
    );
    reconcile_stale_running_creation(&state, &snapshot)
        .await
        .expect("no-op");
    assert_eq!(
        settled(&state, operation_id).await.state,
        shared_types::UserAppOperationState::RecoveryRequired
    );
}

/// 快照过期（并发推进）：锁下重读不等即放弃，不触碰新状态。
#[tokio::test]
async fn stale_running_settle_skipped_when_record_advanced_concurrently() {
    let operation_id = "op-stale-advanced";
    let runtime = FenceRuntime::scenario(None, None);
    authority(
        &runtime,
        UnboundBuilderCreationAuthority::ExpiredOriginal {
            holder: "executor-fenced:op-stale-advanced".into(),
            receipt: shared_types::UserAppOperationLeaseReceipt::Docker {
                service_type: shared_types::ServiceType::UserappBuilder,
                device: 1,
                inode: 1,
                token: "executor-fenced".into(),
            },
        },
    );
    let (state, _dir) = stale_running_state(runtime, operation_id, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let mut stale_snapshot = settled(&state, operation_id).await;
    // 并发推进：另一个进度把 step 推到 creation_source_captured。
    let advanced = state
        .userapp_store
        .advance(&shared_types::UserAppOperationProgress {
            app_id: stale_snapshot.app_id.clone(),
            lifecycle_id: stale_snapshot.lifecycle_id.clone(),
            operation_id: stale_snapshot.operation_id.clone(),
            expected_revision: stale_snapshot.revision,
            executor_id: "executor-fenced".into(),
            state: shared_types::UserAppOperationState::Running,
            step: "creation_source_captured".into(),
            checkpoint: stale_snapshot.checkpoint.clone(),
            error_code: None,
            error_message: None,
        })
        .await
        .expect("advance");
    stale_snapshot.revision = advanced.revision; // 过期快照模拟扫描竞态
    let snapshot = shared_types::UserAppOperationRecord {
        step: "claimed".into(), // 仍带旧 step，与库内不等
        ..stale_snapshot.clone()
    };
    reconcile_stale_running_creation(&state, &snapshot)
        .await
        .expect("skip");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, shared_types::UserAppOperationState::Running);
    assert_eq!(record.step, "creation_source_captured");
}

/// AppState 构建必须仍通过带配置入口（覆盖 ensure_timeout）——锁：默认
/// 配置路径不可回归为私有构造。
#[tokio::test]
async fn runtime_state_with_config_allows_ensure_timeout_override() {
    let runtime = FenceRuntime::scenario(None, None);
    let dir = tempfile::tempdir().expect("dir");
    let store = Arc::new(
        rcoder_storage::userapp_lifecycle::TursoUserAppStore::open_exclusive(
            &dir.path().join("cfg.db"),
        )
        .await
        .expect("store"),
    );
    let mut config = crate::config::AppConfig::default();
    config.userapp_storage.ensure_timeout_seconds = 7;
    let state: Arc<AppState> = runtime_state_with_config(
        runtime,
        store,
        config,
        app_manager::config::AppAccessMode::Docker,
    )
    .await;
    assert_eq!(state.config.userapp_storage.ensure_timeout_seconds, 7);
}

/// Authority may renew or be replaced AFTER the first read. Native handoff
/// must recheck it before any terminal CAS, even with definite builder state.
#[tokio::test]
async fn stale_running_preserves_slot_when_holder_reactivates_before_handoff() {
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.builder_workload.lock().unwrap() = Some("builder".into());
    authority(
        &runtime,
        UnboundBuilderCreationAuthority::ExpiredOriginal {
            holder: "executor-fenced:op-reactivated".into(),
            receipt: shared_types::UserAppOperationLeaseReceipt::Docker {
                service_type: shared_types::ServiceType::UserappBuilder,
                device: 1,
                inode: 1,
                token: "executor-fenced".into(),
            },
        },
    );
    *runtime.compute_inspection.lock().unwrap() = Some(shared_types::ComputeLeaseInspection::Held);
    let (state, _dir) = stale_running_state(runtime, "op-reactivated", 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let before = settled(&state, "op-reactivated").await;
    reconcile_stale_running_creation(&state, &before)
        .await
        .unwrap();
    assert_eq!(settled(&state, "op-reactivated").await, before);
    assert_eq!(
        state
            .userapp_store
            .get_application("fenced")
            .await
            .unwrap()
            .unwrap()
            .active_operations
            .dev
            .as_deref(),
        Some("op-reactivated")
    );
}

/// A first scan can bind the original native identity then defer on uncertain
/// builder state. K8s handoff renewals advance RV; this must not poison retries.
#[tokio::test]
async fn stale_running_retry_keeps_native_identity_across_renewal_versions() {
    for replaced in [false, true] {
        let runtime = FenceRuntime::scenario(None, None);
        let receipt = shared_types::UserAppOperationLeaseReceipt::Kubernetes {
            service_type: shared_types::ServiceType::UserappBuilder,
            namespace: "isolated-test".into(),
            name: "original-builder-lease".into(),
            uid: "original-uid".into(),
            resource_version: "1".into(),
            token: "executor-fenced".into(),
        };
        authority(
            &runtime,
            UnboundBuilderCreationAuthority::ExpiredOriginal {
                holder: "executor-fenced:op-renewal-retry".into(),
                receipt: receipt.clone(),
            },
        );
        let (state, _dir) = stale_running_state(runtime.clone(), "op-renewal-retry", 1).await;
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        let snapshot = settled(&state, "op-renewal-retry").await;
        reconcile_stale_running_creation(&state, &snapshot)
            .await
            .unwrap();
        assert_eq!(settled(&state, "op-renewal-retry").await, snapshot);
        assert_eq!(
            state
                .userapp_store
                .get_operation_lease("fenced", "op-renewal-retry")
                .await
                .unwrap()
                .unwrap()
                .receipt,
            receipt
        );
        let mut renewed = receipt;
        if let shared_types::UserAppOperationLeaseReceipt::Kubernetes {
            resource_version, ..
        } = &mut renewed
        {
            *resource_version = "2".into();
        }
        if replaced
            && let shared_types::UserAppOperationLeaseReceipt::Kubernetes { uid, .. } = &mut renewed
        {
            *uid = "successor-uid".into();
        }
        authority(
            &runtime,
            UnboundBuilderCreationAuthority::ExpiredOriginal {
                holder: "executor-fenced:op-renewal-retry".into(),
                receipt: renewed,
            },
        );
        *runtime.builder_workload.lock().unwrap() = Some("builder".into());
        reconcile_stale_running_creation(&state, &snapshot)
            .await
            .unwrap();
        assert_eq!(
            settled(&state, "op-renewal-retry").await.state,
            if replaced {
                shared_types::UserAppOperationState::Running
            } else {
                shared_types::UserAppOperationState::Failed
            }
        );
    }
}

/// 生产 app 54 形态（2026-12-02）：EnsureBuilder 停在 `creation_storage_captured`
/// 后执行者消失——无回执、无租约、无 deadline。修复前它不在恢复谓词里，
/// 扫描不收口；builder Restart 的中断排干永远拿不到终态证据，操作卡在
/// `recovery_required / draining_previous`。修复后：证据化收口为 Failed，
/// 同一 Restart 的 `drain_previous_once` 从 false 变为 true（幂等）。
#[tokio::test]
async fn storage_captured_orphan_settles_and_unblocks_builder_restart_drain() {
    let operation_id = "op-storage-captured";
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.builder_workload.lock().expect("lock") = Some("rcoder-app-builder-fenced".into());
    authority(
        &runtime,
        UnboundBuilderCreationAuthority::ExpiredOriginal {
            holder: "executor-fenced:op-storage-captured".into(),
            receipt: shared_types::UserAppOperationLeaseReceipt::Docker {
                service_type: shared_types::ServiceType::UserappBuilder,
                device: 1,
                inode: 1,
                token: "executor-fenced".into(),
            },
        },
    );
    let (state, _dir) = stale_storage_captured_state(runtime, operation_id, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let snapshot = settled(&state, operation_id).await;
    assert_eq!(snapshot.step, "creation_storage_captured");
    assert_eq!(snapshot.state, shared_types::UserAppOperationState::Running);
    let lifecycle_id = snapshot.lifecycle_id.clone();
    // 用户点重启：Dev scope 的 Restart 把该业务操作记入 interrupted_operations。
    let admitted = state
        .userapp_store
        .admit_compute_control(&shared_types::ComputeControlRequest {
            app_id: "fenced".into(),
            lifecycle_id: lifecycle_id.clone(),
            scope: shared_types::UserAppOperationScope::Dev,
            operation_id: "restart-storage-captured".into(),
            request_id: "restart-storage-captured-request".into(),
            request_fingerprint: "cd".repeat(32),
            action: shared_types::ComputeControlAction::Restart,
            restart_image_roll: true,
            builder_startup_mode: Default::default(),
        })
        .await
        .expect("admit restart");
    let identity = shared_types::ComputeExecutorIdentity {
        app_id: "fenced".into(),
        lifecycle_id,
        scope: admitted.scope,
        operation_id: admitted.operation_id.clone(),
        generation: admitted.generation,
        executor_id: "restart-executor".into(),
    };
    let claimed = state
        .userapp_store
        .claim_compute_control(&identity, admitted.revision)
        .await
        .expect("claim restart");
    assert!(
        !compute_control::drain_previous_once(&state, &claimed, &identity)
            .await
            .unwrap(),
        "the orphan operation must block the restart drain before settlement"
    );
    assert!(
        shared_types::userapp_builder_creation_needs_runtime_receipt(&snapshot),
        "fixture must be in the recovery predicate: step={} checkpoint={}",
        snapshot.step,
        snapshot.checkpoint
    );
    assert!(
        super::spawn::running_confirmation_may_be_recovered(&state, &snapshot)
            .await
            .unwrap(),
        "fixture must have aged past the confirmation window"
    );
    reconcile_stale_running_creation(&state, &snapshot)
        .await
        .expect("settle");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, shared_types::UserAppOperationState::Failed);
    assert_eq!(record.step, "creation_storage_captured");
    assert_eq!(
        record.checkpoint["fence_released_evidence"]["builder"]["state"],
        "live"
    );
    assert!(
        compute_control::drain_previous_once(&state, &claimed, &identity)
            .await
            .unwrap(),
        "the restart must be able to drain once the orphan is settled"
    );
    assert!(
        compute_control::drain_previous_once(&state, &claimed, &identity)
            .await
            .unwrap(),
        "repeat observation is idempotent"
    );
}

/// 独立评审 P1：Vacant 交接没有物理 guard，原执行者可能在探测与 CAS 之间
/// 重新取得租约。`creation_storage_captured` 只在围栏被持有时收束；原生互斥
/// 对象缺席、而又登记不到围栏（名字又被占用、后端不支持）时保持。登记得到
/// 围栏的形态见 `settlement_fence_tests`。
#[tokio::test]
async fn storage_captured_settlement_requires_a_held_physical_fence() {
    let operation_id = "op-storage-vacant";
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.builder_workload.lock().expect("lock") = Some("rcoder-app-builder-fenced".into());
    runtime
        .compute_handoff_vacant
        .store(true, std::sync::atomic::Ordering::SeqCst);
    authority(&runtime, UnboundBuilderCreationAuthority::Absent);
    let (state, _dir) = stale_storage_captured_state(runtime, operation_id, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let snapshot = settled(&state, operation_id).await;
    assert!(shared_types::userapp_builder_creation_needs_runtime_receipt(&snapshot));
    reconcile_stale_running_creation(&state, &snapshot)
        .await
        .expect("scan");
    assert_eq!(
        settled(&state, operation_id).await.state,
        shared_types::UserAppOperationState::Running,
        "a vacant handoff holds no fence across the CAS"
    );
}

/// 独立评审：`VersionConflict` 不足以证明后继撤权。持久绑定属于别的回执时，
/// 收束必须报错并保持原状，而不是覆盖或忽略。
#[tokio::test]
async fn storage_captured_with_competing_binding_is_kept() {
    let operation_id = "op-storage-competing";
    let runtime = FenceRuntime::scenario(None, None);
    *runtime.builder_workload.lock().expect("lock") = Some("rcoder-app-builder-fenced".into());
    authority(
        &runtime,
        UnboundBuilderCreationAuthority::ExpiredOriginal {
            holder: "executor-fenced:op-storage-competing".into(),
            receipt: shared_types::UserAppOperationLeaseReceipt::Docker {
                service_type: shared_types::ServiceType::UserappBuilder,
                device: 1,
                inode: 1,
                token: "executor-fenced".into(),
            },
        },
    );
    let (state, _dir) = stale_storage_captured_state(runtime, operation_id, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let snapshot = settled(&state, operation_id).await;
    let context = shared_types::UserAppExecutionContext {
        app_id: snapshot.app_id.clone(),
        lifecycle_id: snapshot.lifecycle_id.clone(),
        operation_id: snapshot.operation_id.clone(),
        executor_id: snapshot.executor_id.clone().expect("executor"),
        request_fingerprint: snapshot.request_fingerprint.clone(),
    };
    state
        .userapp_store
        .bind_operation_lease(
            &context,
            &shared_types::UserAppOperationLeaseReceipt::Docker {
                service_type: shared_types::ServiceType::UserappBuilder,
                device: 2,
                inode: 2,
                token: "another-executor".into(),
            },
        )
        .await
        .expect("pre-bind competing receipt");
    reconcile_stale_running_creation(&state, &snapshot)
        .await
        .expect("scan");
    assert_eq!(
        settled(&state, operation_id).await.state,
        shared_types::UserAppOperationState::Running,
        "a competing persisted binding must keep the record unsettled"
    );
    let binding = state
        .userapp_store
        .get_operation_lease(&snapshot.app_id, &snapshot.operation_id)
        .await
        .expect("read binding")
        .expect("binding kept");
    assert_eq!(
        binding.receipt.service_type(),
        &shared_types::ServiceType::UserappBuilder
    );
    assert!(
        !crate::userapp_builder::compute_drain_recovery::same_lease_identity(
            &binding.receipt,
            &shared_types::UserAppOperationLeaseReceipt::Docker {
                service_type: shared_types::ServiceType::UserappBuilder,
                device: 1,
                inode: 1,
                token: "executor-fenced".into(),
            }
        ),
        "the competing binding is never overwritten"
    );
}

/// 独立评审 P1：运行时确认创建已取消（CreationCancelled）时，带捕获存储的
/// 记录也必须能以 Failed 收束，保留历史并解除重启排干。
#[tokio::test]
async fn confirmed_cancellation_settles_storage_captured_and_unblocks_restart() {
    let operation_id = "op-storage-cancelled";
    let runtime = FenceRuntime::scenario(None, None);
    runtime
        .builder_creation_cancelled
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (state, _dir) = stale_storage_captured_state(runtime, operation_id, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let snapshot = settled(&state, operation_id).await;
    let lifecycle_id = snapshot.lifecycle_id.clone();
    let admitted = state
        .userapp_store
        .admit_compute_control(&shared_types::ComputeControlRequest {
            app_id: "fenced".into(),
            lifecycle_id,
            scope: shared_types::UserAppOperationScope::Dev,
            operation_id: "restart-storage-cancelled".into(),
            request_id: "restart-storage-cancelled-request".into(),
            request_fingerprint: "ef".repeat(32),
            action: shared_types::ComputeControlAction::Restart,
            restart_image_roll: true,
            builder_startup_mode: Default::default(),
        })
        .await
        .expect("admit restart");
    let identity = shared_types::ComputeExecutorIdentity {
        app_id: "fenced".into(),
        lifecycle_id: snapshot.lifecycle_id.clone(),
        scope: admitted.scope,
        operation_id: admitted.operation_id.clone(),
        generation: admitted.generation,
        executor_id: "restart-executor".into(),
    };
    let claimed = state
        .userapp_store
        .claim_compute_control(&identity, admitted.revision)
        .await
        .expect("claim restart");
    assert!(
        !compute_control::drain_previous_once(&state, &claimed, &identity)
            .await
            .unwrap(),
        "the cancellation orphan must block the restart drain first"
    );
    let settled_now = super::spawn::reconcile_runtime_receipt(&state, &snapshot)
        .await
        .expect("cancellation reconciliation");
    assert!(settled_now, "confirmed cancellation must settle");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, shared_types::UserAppOperationState::Failed);
    assert_eq!(record.step, "creation_result");
    assert_eq!(record.checkpoint["creation_cancelled"], true);
    assert!(
        record.checkpoint.get("retained_storage").is_some(),
        "captured storage stays as history: {}",
        record.checkpoint
    );
    assert!(
        compute_control::drain_previous_once(&state, &claimed, &identity)
            .await
            .unwrap(),
        "the restart must drain after the confirmed cancellation settles"
    );
}

/// 独立评审 P2：超时后收到已确认取消时，回执恢复必须先消费该结果——
/// 记录以 Failed 收束、保留捕获历史，并且不再被通用围栏误判。
#[tokio::test]
async fn confirmed_cancellation_after_timeout_settles_and_preserves_history() {
    let operation_id = "op-timeout-cancelled";
    let runtime = FenceRuntime::scenario(None, None);
    runtime
        .builder_creation_cancelled
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (state, _dir) =
        super::fence_settler_tests::fenced_storage_timeout_state(runtime, operation_id).await;
    let snapshot = settled(&state, operation_id).await;
    assert_eq!(
        snapshot.state,
        shared_types::UserAppOperationState::RecoveryRequired
    );
    assert_eq!(snapshot.step, "creation_confirmation_timed_out");
    assert!(
        shared_types::userapp_builder_creation_needs_runtime_receipt(&snapshot),
        "a timed-out creation with captured storage enters receipt recovery"
    );
    let handled = super::spawn::reconcile_runtime_receipt(&state, &snapshot)
        .await
        .expect("cancellation reconciliation");
    assert!(handled, "confirmed cancellation must settle");
    let record = settled(&state, operation_id).await;
    assert_eq!(record.state, shared_types::UserAppOperationState::Failed);
    assert_eq!(record.step, "creation_result");
    assert_eq!(record.checkpoint["creation_cancelled"], true);
    assert!(
        record.checkpoint.get("retained_storage").is_some(),
        "captured storage stays as history: {}",
        record.checkpoint
    );
}
