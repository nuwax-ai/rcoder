//! Inspection, requeue and settlement fixtures for interrupted deletions.
use super::*;
use crate::test_support::{MockRuntime, test_service};
use container_runtime_api::UserAppDeploymentRuntime as _;
use shared_types::{UserAppAdmission, UserAppAdmissionOutcome};
use std::sync::{Arc, atomic::Ordering};

#[tokio::test]
async fn interrupted_deletion_requires_all_evidence_then_releases_without_replaying_purge() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = &service.metadata.store;
    let admission = UserAppAdmission {
        app_id: "interrupteddelete".into(),
        lifecycle_id: None,
        operation_id: "interrupted-delete-operation".into(),
        request_id: Some("original-request".into()),
        request_fingerprint: "a".repeat(64),
        kind: UserAppOperationKind::DeleteCompute,
        command: Some(shared_types::UserAppControlCommand::DeleteResources {
            purge: false,
            expected_resource_version: None,
        }),
        metadata: None,
        runtime_policy_on_success: None,
    };
    let pending = match store.admit(&admission).await.unwrap() {
        UserAppAdmissionOutcome::Accepted(operation) => operation,
        UserAppAdmissionOutcome::Existing(_) => panic!("new operation expected"),
    };
    let running = store
        .advance(&shared_types::UserAppOperationProgress {
            app_id: pending.app_id.clone(),
            lifecycle_id: pending.lifecycle_id.clone(),
            operation_id: pending.operation_id.clone(),
            expected_revision: pending.revision,
            executor_id: "original-executor".into(),
            state: UserAppOperationState::Running,
            step: "claimed".into(),
            checkpoint: serde_json::Value::Null,
            error_code: None,
            error_message: None,
        })
        .await
        .unwrap();
    let context = UserAppExecutionContext {
        app_id: running.app_id.clone(),
        lifecycle_id: running.lifecycle_id.clone(),
        operation_id: running.operation_id.clone(),
        executor_id: running.executor_id.clone().unwrap(),
        request_fingerprint: running.request_fingerprint.clone(),
    };
    let lease = runtime
        .acquire_app_operation(&running.app_id)
        .await
        .unwrap()
        .unwrap();
    store
        .bind_operation_lease(&context, &lease.receipt().unwrap())
        .await
        .unwrap();
    let checkpoint = UserAppDeletionCheckpoint {
        stage: shared_types::UserAppDeletionStage::Captured,
        schema_version: 1,
        kind: running.kind,
        context: context.clone(),
        production: shared_types::AppDeletionSnapshot {
            app_id: running.app_id.clone(),
            operation_id: "captured-runtime-operation".into(),
            resources: vec![],
            directories: None,
        },
        development: None,
        resume: None,
    };
    let captured = store
        .advance(&shared_types::UserAppOperationProgress {
            app_id: running.app_id.clone(),
            lifecycle_id: running.lifecycle_id.clone(),
            operation_id: running.operation_id.clone(),
            expected_revision: running.revision,
            executor_id: context.executor_id.clone(),
            state: UserAppOperationState::Running,
            step: "deleting_resources".into(),
            checkpoint: serde_json::to_value(checkpoint).unwrap(),
            error_code: None,
            error_message: None,
        })
        .await
        .unwrap();
    assert!(
        !service
            .reconcile_interrupted_deletion(&captured)
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .get_operation(&captured.app_id, &captured.operation_id)
            .await
            .unwrap(),
        Some(captured.clone()),
        "an active user's deletion must not be interrupted by the scanner"
    );
    assert_eq!(runtime.deletion_inspection_calls.load(Ordering::SeqCst), 0);
    // A dead mutex holder alone does not prove its submitted DELETE ended.
    runtime.lease_held.store(false, Ordering::SeqCst);
    *runtime.deletion_inspection.lock().unwrap() = Some(DeletionInspection::Unknown(
        "DELETE reply lost; resource is terminating".into(),
    ));
    assert!(
        service
            .reconcile_interrupted_deletion(&captured)
            .await
            .unwrap()
    );
    let recovery = store
        .get_operation(&captured.app_id, &captured.operation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovery.state, UserAppOperationState::RecoveryRequired);
    assert_eq!(recovery.checkpoint, captured.checkpoint);
    assert!(
        recovery
            .error_message
            .as_deref()
            .unwrap()
            .contains("terminating")
    );
    assert!(store.check_business_execution(&context).await.is_err());
    let mut successor = admission.clone();
    successor.kind = UserAppOperationKind::Start;
    successor.command = None;
    successor.operation_id = "successor-start".into();
    successor.request_id = Some("successor-request".into());
    assert!(store.admit(&successor).await.is_err());
    *runtime.deletion_inspection.lock().unwrap() = Some(DeletionInspection::ConfirmedQuiescent {
        remaining_resources: vec![],
    });
    assert!(
        service
            .reconcile_interrupted_deletion(&recovery)
            .await
            .unwrap()
    );
    let terminal = store
        .get_operation(&captured.app_id, &captured.operation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(terminal.state, UserAppOperationState::Failed);
    assert_eq!(terminal.checkpoint["stage"], captured.checkpoint["stage"]);
    assert!(
        store
            .get_operation_lease(&captured.app_id, &captured.operation_id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(store.admit(&successor).await.is_ok());
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        runtime.destroy_pvc_calls.load(Ordering::SeqCst),
        0,
        "recovery may retire writes but cannot execute the unknown purge"
    );
    drop(lease);
}

#[tokio::test]
async fn interrupted_full_delete_is_requeued_then_resumed_by_pending_recovery() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let dev = Arc::new(crate::test_support::StubDevCleanup::default());
    service.set_dev_cleanup(dev.clone()).expect("dev cleanup");
    let store = &service.metadata.store;
    let app_id = "interruptedfulldelete";
    let admission = UserAppAdmission {
        app_id: app_id.into(),
        lifecycle_id: None,
        operation_id: "full-delete-operation".into(),
        request_id: Some("original-full-delete-request".into()),
        request_fingerprint: "a".repeat(64),
        kind: UserAppOperationKind::DeleteApplication,
        command: Some(shared_types::UserAppControlCommand::DeleteApplication),
        metadata: None,
        runtime_policy_on_success: None,
    };
    let pending = match store.admit(&admission).await.unwrap() {
        UserAppAdmissionOutcome::Accepted(operation) => operation,
        UserAppAdmissionOutcome::Existing(_) => panic!("new operation expected"),
    };
    let running = store
        .advance(&shared_types::UserAppOperationProgress {
            app_id: pending.app_id.clone(),
            lifecycle_id: pending.lifecycle_id.clone(),
            operation_id: pending.operation_id.clone(),
            expected_revision: pending.revision,
            executor_id: "original-executor".into(),
            state: UserAppOperationState::Running,
            step: "claimed".into(),
            checkpoint: serde_json::Value::Null,
            error_code: None,
            error_message: None,
        })
        .await
        .unwrap();
    let context = UserAppExecutionContext {
        app_id: running.app_id.clone(),
        lifecycle_id: running.lifecycle_id.clone(),
        operation_id: running.operation_id.clone(),
        executor_id: running.executor_id.clone().unwrap(),
        request_fingerprint: running.request_fingerprint.clone(),
    };
    let lease = runtime
        .acquire_app_operation(&running.app_id)
        .await
        .unwrap()
        .unwrap();
    store
        .bind_operation_lease(&context, &lease.receipt().unwrap())
        .await
        .unwrap();
    let checkpoint = UserAppDeletionCheckpoint {
        stage: shared_types::UserAppDeletionStage::Captured,
        schema_version: 1,
        kind: running.kind,
        context: context.clone(),
        production: shared_types::AppDeletionSnapshot {
            app_id: app_id.into(),
            operation_id: "captured-runtime-operation".into(),
            resources: vec![],
            directories: None,
        },
        development: Some(crate::test_support::dev_deletion_receipt(app_id)),
        resume: None,
    };
    let captured = store
        .advance(&shared_types::UserAppOperationProgress {
            app_id: running.app_id.clone(),
            lifecycle_id: running.lifecycle_id.clone(),
            operation_id: running.operation_id.clone(),
            expected_revision: running.revision,
            executor_id: context.executor_id.clone(),
            state: UserAppOperationState::Running,
            step: "deleting_resources".into(),
            checkpoint: serde_json::to_value(&checkpoint).unwrap(),
            error_code: None,
            error_message: None,
        })
        .await
        .unwrap();
    runtime.deployments.insert(
        app_id.into(),
        container_runtime_api::DeploymentStatus {
            app_id: app_id.into(),
            replicas: 1,
            ready_replicas: 1,
            phase: "Running".into(),
            ..Default::default()
        },
    );
    // 写者未静止（仍有 terminating）时只记录问题、保持 RecoveryRequired，不重新入队。
    *runtime.deletion_inspection.lock().unwrap() =
        Some(DeletionInspection::Unknown("still terminating".into()));
    runtime.lease_held.store(false, Ordering::SeqCst);
    assert!(
        service
            .reconcile_interrupted_deletion(&captured)
            .await
            .unwrap()
    );
    let fenced = store
        .get_operation(app_id, "full-delete-operation")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fenced.state, UserAppOperationState::RecoveryRequired);
    assert!(
        fenced
            .error_message
            .as_deref()
            .unwrap()
            .contains("still terminating")
    );
    // Reinspecting the same problem leaves the fenced operation untouched:
    // repeated scans must not rewrite its revision or captured evidence.
    assert!(
        service
            .reconcile_interrupted_deletion(&fenced)
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .get_operation(app_id, "full-delete-operation")
            .await
            .unwrap()
            .unwrap(),
        fenced
    );
    // 原执行者已死且只读取证确认生产与开发写者都静止后，整删操作重新排成
    // Pending（清执行者/checkpoint/错误），Deleting 墓碑与 Application 槽不变。
    *runtime.deletion_inspection.lock().unwrap() = Some(DeletionInspection::ConfirmedQuiescent {
        remaining_resources: vec![],
    });
    assert!(
        service
            .reconcile_interrupted_deletion(&fenced)
            .await
            .unwrap()
    );
    let requeued = store
        .get_operation(app_id, "full-delete-operation")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(requeued.state, UserAppOperationState::Pending);
    assert_eq!(requeued.step, "admitted");
    assert_eq!(requeued.executor_id, None);
    let boundary = UserAppDeletionResume::parse(&requeued.checkpoint)
        .expect("requeued deletion carries its retry boundary");
    assert_eq!(boundary.attempts, 1);
    assert_eq!(boundary.production, checkpoint.production);
    assert_eq!(boundary.development, checkpoint.development);
    assert_eq!(requeued.error_code, None);
    assert_eq!(requeued.error_message, None);
    assert_eq!(requeued.revision, fenced.revision + 1);
    assert!(
        store
            .get_operation_lease(app_id, "full-delete-operation")
            .await
            .unwrap()
            .is_none()
    );
    let deleting = store.get_application(app_id).await.unwrap().unwrap();
    assert_eq!(
        deleting.state,
        shared_types::UserAppLifecycleState::Deleting
    );
    assert_eq!(
        deleting.active_operations.application.as_deref(),
        Some("full-delete-operation")
    );
    // 扫描器的 Pending 续跑路径（resume_pending_control）用新执行者重跑整删：
    // 重新捕获 → 拆计算 → 清理开发资源 → Succeeded + Deleted；认领的同时绑好租约。
    assert!(service.resume_pending_control(&requeued).await.unwrap());
    let done = store
        .get_operation(app_id, "full-delete-operation")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.state, UserAppOperationState::Succeeded);
    let binding = store
        .get_operation_lease(app_id, "full-delete-operation")
        .await
        .unwrap()
        .expect("the resumed claim bound its lease");
    assert_eq!(binding.context.executor_id, done.executor_id.unwrap());
    assert_ne!(binding.context.executor_id, context.executor_id);
    let deleted = store.get_application(app_id).await.unwrap().unwrap();
    assert_eq!(deleted.state, shared_types::UserAppLifecycleState::Deleted);
    assert!(deleted.active_operations.is_empty());
    assert_eq!(dev.calls.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 1);
    drop(lease);
}

#[tokio::test]
async fn unstarted_delete_before_capture_settles_failed_after_holder_dead() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = &service.metadata.store;
    let app_id = "unstartedfulldelete";
    let admission = UserAppAdmission {
        app_id: app_id.into(),
        lifecycle_id: None,
        operation_id: "unstarted-delete-operation".into(),
        request_id: Some("unstarted-delete-request".into()),
        request_fingerprint: "a".repeat(64),
        kind: UserAppOperationKind::DeleteApplication,
        command: Some(shared_types::UserAppControlCommand::DeleteApplication),
        metadata: None,
        runtime_policy_on_success: None,
    };
    let pending = match store.admit(&admission).await.unwrap() {
        UserAppAdmissionOutcome::Accepted(operation) => operation,
        UserAppAdmissionOutcome::Existing(_) => panic!("new operation expected"),
    };
    let running = store
        .advance(&shared_types::UserAppOperationProgress {
            app_id: pending.app_id.clone(),
            lifecycle_id: pending.lifecycle_id.clone(),
            operation_id: pending.operation_id.clone(),
            expected_revision: pending.revision,
            executor_id: "original-executor".into(),
            state: UserAppOperationState::Running,
            step: "claimed".into(),
            checkpoint: serde_json::Value::Null,
            error_code: None,
            error_message: None,
        })
        .await
        .unwrap();
    let context = UserAppExecutionContext {
        app_id: running.app_id.clone(),
        lifecycle_id: running.lifecycle_id.clone(),
        operation_id: running.operation_id.clone(),
        executor_id: running.executor_id.clone().unwrap(),
        request_fingerprint: running.request_fingerprint.clone(),
    };
    let lease = runtime
        .acquire_app_operation(&running.app_id)
        .await
        .unwrap()
        .unwrap();
    store
        .bind_operation_lease(&context, &lease.receipt().unwrap())
        .await
        .unwrap();
    // 持有者还活着：不打断。
    assert!(
        !service
            .reconcile_interrupted_deletion(&running)
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .get_operation(app_id, "unstarted-delete-operation")
            .await
            .unwrap()
            .unwrap()
            .state,
        UserAppOperationState::Running
    );
    // 持有者已死（租约过期）：捕获检查点之前中断 = 没 authorize 过任何写 → 落 Failed 还槽，
    // Deleting 墓碑撤回 Active（与进程内同阶段失败一致）。
    runtime.lease_held.store(false, Ordering::SeqCst);
    assert!(
        service
            .reconcile_interrupted_deletion(&running)
            .await
            .unwrap()
    );
    let settled = store
        .get_operation(app_id, "unstarted-delete-operation")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled.state, UserAppOperationState::Failed);
    assert_eq!(settled.step, "failed");
    assert!(settled.checkpoint.is_null());
    assert_eq!(
        settled.error_code.as_deref(),
        Some("ERR_DELETION_INSPECTION")
    );
    assert!(
        settled
            .error_message
            .as_deref()
            .unwrap()
            .contains("before its capture checkpoint")
    );
    assert_eq!(settled.revision, running.revision + 1);
    let identity = store.get_application(app_id).await.unwrap().unwrap();
    assert_eq!(identity.state, shared_types::UserAppLifecycleState::Active);
    assert!(identity.active_operations.is_empty());
    drop(lease);
}

#[tokio::test]
async fn unstarted_recovery_required_delete_without_binding_settles() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = &service.metadata.store;
    let app_id = "unstarteddeletecompute";
    let admission = UserAppAdmission {
        app_id: app_id.into(),
        lifecycle_id: None,
        operation_id: "unstarted-compute-delete".into(),
        request_id: Some("unstarted-compute-request".into()),
        request_fingerprint: "a".repeat(64),
        kind: UserAppOperationKind::DeleteCompute,
        command: Some(shared_types::UserAppControlCommand::DeleteResources {
            purge: false,
            expected_resource_version: None,
        }),
        metadata: None,
        runtime_policy_on_success: None,
    };
    let pending = match store.admit(&admission).await.unwrap() {
        UserAppAdmissionOutcome::Accepted(operation) => operation,
        UserAppAdmissionOutcome::Existing(_) => panic!("new operation expected"),
    };
    let running = store
        .advance(&shared_types::UserAppOperationProgress {
            app_id: pending.app_id.clone(),
            lifecycle_id: pending.lifecycle_id.clone(),
            operation_id: pending.operation_id.clone(),
            expected_revision: pending.revision,
            executor_id: "original-executor".into(),
            state: UserAppOperationState::Running,
            step: "claimed".into(),
            checkpoint: serde_json::Value::Null,
            error_code: None,
            error_message: None,
        })
        .await
        .unwrap();
    // 捕获前的未知结果（如捕获调用超时）落 RecoveryRequired，且从没绑定过租约。
    let fenced = store
        .advance(&shared_types::UserAppOperationProgress {
            app_id: running.app_id.clone(),
            lifecycle_id: running.lifecycle_id.clone(),
            operation_id: running.operation_id.clone(),
            expected_revision: running.revision,
            executor_id: "original-executor".into(),
            state: UserAppOperationState::RecoveryRequired,
            step: "claimed".into(),
            checkpoint: serde_json::Value::Null,
            error_code: Some("ERR_OPERATION_OUTCOME_UNKNOWN".into()),
            error_message: Some("capture timed out".into()),
        })
        .await
        .unwrap();
    // 无绑定的记录可能属于 claim 与绑定之间的活请求：准入后满一个租约周期之前不收束。
    assert!(
        !service
            .reconcile_interrupted_deletion(&fenced)
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .get_operation(app_id, "unstarted-compute-delete")
            .await
            .unwrap()
            .unwrap()
            .state,
        UserAppOperationState::RecoveryRequired
    );
    let later = fenced.created_at + chrono::Duration::seconds(61);
    assert!(
        service
            .reconcile_interrupted_deletion_at(&fenced, later)
            .await
            .unwrap()
    );
    let settled = store
        .get_operation(app_id, "unstarted-compute-delete")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled.state, UserAppOperationState::Failed);
    assert!(
        settled
            .error_message
            .as_deref()
            .unwrap()
            .contains("RecoveryRequired")
    );
    let identity = store.get_application(app_id).await.unwrap().unwrap();
    assert_eq!(identity.state, shared_types::UserAppLifecycleState::Active);
    assert!(identity.active_operations.is_empty());
}
