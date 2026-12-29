//! Automatic retry boundary of an interrupted lifecycle deletion: a requeue
//! keeps the first authorized identities, retries are bounded, and the Deleting
//! tombstone is withdrawn only through the explicit exit.
use super::*;
use crate::test_support::{MockRuntime, StubDevCleanup, dev_deletion_receipt, test_service};
use container_runtime_api::UserAppDeploymentRuntime as _;
use shared_types::{
    UserAppAdmission, UserAppAdmissionOutcome, UserAppDeletionStage, UserAppOperationProgress,
};
use std::sync::{Arc, atomic::Ordering};

const APP: &str = "resumefulldelete";
const OPERATION: &str = "resume-full-delete-operation";
const ORIGINAL: &str = "first-executor";

struct FirstExecution {
    service: AppService,
    _directory: tempfile::TempDir,
    _lease: Box<dyn shared_types::AppOperationLease>,
    captured: UserAppOperationRecord,
}

fn progress(
    record: &UserAppOperationRecord,
    executor: &str,
    state: UserAppOperationState,
    step: &str,
    checkpoint: serde_json::Value,
) -> UserAppOperationProgress {
    UserAppOperationProgress {
        app_id: record.app_id.clone(),
        lifecycle_id: record.lifecycle_id.clone(),
        operation_id: record.operation_id.clone(),
        expected_revision: record.revision,
        executor_id: executor.into(),
        state,
        step: step.into(),
        checkpoint,
        error_code: None,
        error_message: None,
    }
}

fn volume(uid: &str) -> shared_types::AppResourceIdentity {
    shared_types::AppResourceIdentity {
        kind: shared_types::AppResourceKind::PersistentVolumeClaim,
        name: "data".into(),
        uid: uid.into(),
        resource_version: Some("1".into()),
    }
}

fn snapshot(
    resources: Vec<shared_types::AppResourceIdentity>,
) -> shared_types::AppDeletionSnapshot {
    shared_types::AppDeletionSnapshot {
        app_id: APP.into(),
        operation_id: "runtime-capture".into(),
        resources,
        directories: None,
    }
}

fn quiescent(runtime: &MockRuntime, remaining: Vec<shared_types::AppResourceIdentity>) {
    *runtime.deletion_inspection.lock().unwrap() = Some(DeletionInspection::ConfirmedQuiescent {
        remaining_resources: remaining,
    });
}

fn boundary(record: &UserAppOperationRecord) -> UserAppDeletionResume {
    UserAppDeletionResume::parse(&record.checkpoint).expect("retry boundary")
}

/// A first execution that captured `production`, confirmed `stage` and then
/// lost its executor. Its lease stays held until the test declares it dead.
async fn interrupted_first_execution(
    runtime: Arc<MockRuntime>,
    stage: UserAppDeletionStage,
    production: shared_types::AppDeletionSnapshot,
) -> FirstExecution {
    let directory = tempfile::tempdir().unwrap();
    let service = test_service(directory.path(), runtime.clone()).await;
    service
        .set_dev_cleanup(Arc::new(StubDevCleanup::default()))
        .expect("dev cleanup");
    let store = &service.metadata.store;
    let pending = match store
        .admit(&UserAppAdmission {
            app_id: APP.into(),
            lifecycle_id: None,
            operation_id: OPERATION.into(),
            request_id: Some("resume-full-delete-request".into()),
            request_fingerprint: "a".repeat(64),
            kind: UserAppOperationKind::DeleteApplication,
            command: Some(shared_types::UserAppControlCommand::DeleteApplication),
            metadata: None,
            runtime_policy_on_success: None,
        })
        .await
        .unwrap()
    {
        UserAppAdmissionOutcome::Accepted(operation) => operation,
        UserAppAdmissionOutcome::Existing(_) => panic!("new operation expected"),
    };
    let lease = runtime.acquire_app_operation(APP).await.unwrap().unwrap();
    let claimed = store
        .claim_with_lease(
            &progress(
                &pending,
                ORIGINAL,
                UserAppOperationState::Running,
                "claimed",
                serde_json::Value::Null,
            ),
            &lease.receipt().unwrap(),
        )
        .await
        .unwrap();
    let mut checkpoint = UserAppDeletionCheckpoint {
        stage: UserAppDeletionStage::Captured,
        schema_version: 1,
        context: UserAppExecutionContext {
            app_id: APP.into(),
            lifecycle_id: claimed.lifecycle_id.clone(),
            operation_id: OPERATION.into(),
            executor_id: ORIGINAL.into(),
            request_fingerprint: claimed.request_fingerprint.clone(),
        },
        kind: UserAppOperationKind::DeleteApplication,
        production,
        development: Some(dev_deletion_receipt(APP)),
        resume: None,
    };
    let mut captured = store
        .advance(&progress(
            &claimed,
            ORIGINAL,
            UserAppOperationState::Running,
            "deleting_resources",
            serde_json::to_value(&checkpoint).unwrap(),
        ))
        .await
        .unwrap();
    while checkpoint.stage != stage {
        checkpoint.stage = match checkpoint.stage {
            UserAppDeletionStage::Captured => UserAppDeletionStage::ComputeRemoved,
            UserAppDeletionStage::ComputeRemoved => UserAppDeletionStage::ProductionStorageRemoved,
            _ => UserAppDeletionStage::DevelopmentRemoved,
        };
        captured = store
            .advance(&progress(
                &captured,
                ORIGINAL,
                UserAppOperationState::Running,
                "deletion_progress",
                serde_json::to_value(&checkpoint).unwrap(),
            ))
            .await
            .unwrap();
    }
    FirstExecution {
        service,
        _directory: directory,
        _lease: lease,
        captured,
    }
}

async fn current(service: &AppService) -> UserAppOperationRecord {
    service
        .metadata
        .store
        .get_operation(APP, OPERATION)
        .await
        .unwrap()
        .expect("operation")
}

/// The executor dies and the scanner finds every writer quiescent.
async fn executor_dies(
    service: &AppService,
    runtime: &MockRuntime,
    snapshot: &UserAppOperationRecord,
) -> bool {
    quiescent(runtime, Vec::new());
    runtime.lease_held.store(false, Ordering::SeqCst);
    service
        .reconcile_interrupted_deletion(snapshot)
        .await
        .unwrap()
}

async fn claim_resumed(
    runtime: &MockRuntime,
    service: &AppService,
    requeued: &UserAppOperationRecord,
    executor: &str,
) -> (
    Box<dyn shared_types::AppOperationLease>,
    UserAppOperationRecord,
) {
    let lease = runtime.acquire_app_operation(APP).await.unwrap().unwrap();
    let claimed = service
        .metadata
        .store
        .claim_with_lease(
            &progress(
                requeued,
                executor,
                UserAppOperationState::Running,
                "claimed",
                requeued.checkpoint.clone(),
            ),
            &lease.receipt().unwrap(),
        )
        .await
        .unwrap();
    (lease, claimed)
}

async fn assert_still_deleting(service: &AppService) {
    let app = service
        .metadata
        .store
        .get_application(APP)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(app.state, shared_types::UserAppLifecycleState::Deleting);
    assert_eq!(
        app.active_operations.application.as_deref(),
        Some(OPERATION)
    );
}

#[tokio::test]
async fn interrupted_resume_is_requeued_again_instead_of_being_settled() {
    let runtime = Arc::new(MockRuntime::default());
    let data = tempfile::tempdir().unwrap();
    runtime.recovered_pvc_volumes.insert(
        APP.into(),
        vec![(volume("pvc-1"), data.path().to_path_buf())],
    );
    runtime
        .physical_pvc_uids
        .insert("data".into(), "pvc-1".into());
    let first = interrupted_first_execution(
        runtime.clone(),
        UserAppDeletionStage::ComputeRemoved,
        snapshot(vec![volume("pvc-1")]),
    )
    .await;
    let service = first.service;
    assert!(executor_dies(&service, &runtime, &first.captured).await);
    let requeued = current(&service).await;
    assert_eq!(boundary(&requeued).attempts, 1);
    assert_eq!(
        boundary(&requeued).reached,
        UserAppDeletionStage::ComputeRemoved
    );

    let (_second_lease, claimed) =
        claim_resumed(&runtime, &service, &requeued, "second-executor").await;
    assert_eq!(claimed.checkpoint, requeued.checkpoint);
    let binding = service
        .metadata
        .store
        .get_operation_lease(APP, OPERATION)
        .await
        .unwrap()
        .expect("a resumed claim binds its lease immediately");
    assert_eq!(binding.context.executor_id, "second-executor");
    // A resumed execution that is still working is never touched.
    assert!(
        !service
            .reconcile_interrupted_deletion(&claimed)
            .await
            .unwrap()
    );
    assert_eq!(current(&service).await, claimed);

    // It dies before re-capturing: an earlier execution already removed
    // resources, so this is requeued, never settled like a claim that never ran.
    assert!(executor_dies(&service, &runtime, &claimed).await);
    let again = current(&service).await;
    assert_eq!(again.state, UserAppOperationState::Pending);
    assert_eq!(again.step, "admitted");
    assert_eq!(again.executor_id, None);
    assert_eq!(boundary(&again).attempts, 2);
    assert_eq!(boundary(&again).production, snapshot(vec![volume("pvc-1")]));
    assert_still_deleting(&service).await;

    assert!(service.resume_pending_control(&again).await.unwrap());
    let done = current(&service).await;
    assert_eq!(done.state, UserAppOperationState::Succeeded);
    let deleted = service
        .metadata
        .store
        .get_application(APP)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(deleted.state, shared_types::UserAppLifecycleState::Deleted);
    assert!(deleted.active_operations.is_empty());
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 1);
    assert!(
        !data.path().exists(),
        "the authorized volume is removed by the resumed execution"
    );
}

#[tokio::test]
async fn resumes_are_bounded_and_the_deletion_is_closed_once_exhausted() {
    let runtime = Arc::new(MockRuntime::default());
    let first = interrupted_first_execution(
        runtime.clone(),
        UserAppDeletionStage::Captured,
        snapshot(vec![]),
    )
    .await;
    let service = first.service;
    assert!(executor_dies(&service, &runtime, &first.captured).await);
    for attempt in 1..USERAPP_DELETION_RESUME_LIMIT {
        let requeued = current(&service).await;
        assert_eq!(boundary(&requeued).attempts, attempt);
        let (_lease, claimed) = claim_resumed(
            &runtime,
            &service,
            &requeued,
            &format!("executor-{attempt}"),
        )
        .await;
        assert!(executor_dies(&service, &runtime, &claimed).await);
        let again = current(&service).await;
        assert_eq!(
            again.state,
            UserAppOperationState::Pending,
            "attempt {attempt}"
        );
    }
    let last = current(&service).await;
    assert_eq!(boundary(&last).attempts, USERAPP_DELETION_RESUME_LIMIT);
    let (_lease, claimed) = claim_resumed(&runtime, &service, &last, "final-executor").await;
    // The last permitted resume is interrupted too: the tombstone is withdrawn
    // explicitly, with the reason recorded, instead of retrying forever.
    assert!(executor_dies(&service, &runtime, &claimed).await);
    let closed = current(&service).await;
    assert_eq!(closed.state, UserAppOperationState::Failed);
    assert_eq!(closed.step, "failed");
    assert_eq!(
        closed.error_code.as_deref(),
        Some("ERR_DELETION_RESUME_EXHAUSTED")
    );
    let reason = closed.error_message.as_deref().unwrap();
    assert!(
        reason.contains("exhausted (3 of 3)") && reason.contains("Delete the application again"),
        "{reason}"
    );
    let app = service
        .metadata
        .store
        .get_application(APP)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(app.state, shared_types::UserAppLifecycleState::Active);
    assert!(app.active_operations.is_empty());
    assert!(
        service
            .metadata
            .store
            .get_operation_lease(APP, OPERATION)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn resumes_interrupted_after_recapturing_count_toward_the_same_limit() {
    let runtime = Arc::new(MockRuntime::default());
    let first = interrupted_first_execution(
        runtime.clone(),
        UserAppDeletionStage::Captured,
        snapshot(vec![]),
    )
    .await;
    let service = first.service;
    assert!(executor_dies(&service, &runtime, &first.captured).await);
    for attempt in 1..=USERAPP_DELETION_RESUME_LIMIT {
        let requeued = current(&service).await;
        let executor = format!("recapturing-executor-{attempt}");
        let (_lease, claimed) = claim_resumed(&runtime, &service, &requeued, &executor).await;
        let recaptured = UserAppDeletionCheckpoint {
            stage: UserAppDeletionStage::Captured,
            schema_version: 1,
            context: UserAppExecutionContext {
                app_id: APP.into(),
                lifecycle_id: claimed.lifecycle_id.clone(),
                operation_id: OPERATION.into(),
                executor_id: executor.clone(),
                request_fingerprint: claimed.request_fingerprint.clone(),
            },
            kind: UserAppOperationKind::DeleteApplication,
            production: snapshot(vec![]),
            development: Some(dev_deletion_receipt(APP)),
            resume: Some(boundary(&claimed)),
        };
        let captured = service
            .metadata
            .store
            .advance(&progress(
                &claimed,
                &executor,
                UserAppOperationState::Running,
                "deleting_resources",
                serde_json::to_value(&recaptured).unwrap(),
            ))
            .await
            .unwrap();
        assert!(executor_dies(&service, &runtime, &captured).await);
        let after = current(&service).await;
        if attempt < USERAPP_DELETION_RESUME_LIMIT {
            assert_eq!(
                after.state,
                UserAppOperationState::Pending,
                "attempt {attempt}"
            );
            assert_eq!(boundary(&after).attempts, attempt + 1);
        } else {
            assert_eq!(
                after.state,
                UserAppOperationState::Failed,
                "attempt {attempt}"
            );
            assert_eq!(
                after.error_code.as_deref(),
                Some("ERR_DELETION_RESUME_EXHAUSTED")
            );
        }
    }
    let app = service
        .metadata
        .store
        .get_application(APP)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(app.state, shared_types::UserAppLifecycleState::Active);
    assert!(app.active_operations.is_empty());
}

#[tokio::test]
async fn recapture_outside_the_original_scope_stops_before_any_write() {
    let runtime = Arc::new(MockRuntime::default());
    let data = tempfile::tempdir().unwrap();
    let sentinel = data.path().join("replacement-sentinel");
    std::fs::write(&sentinel, b"replacement data").unwrap();
    runtime.recovered_pvc_volumes.insert(
        APP.into(),
        vec![(volume("before"), data.path().to_path_buf())],
    );
    runtime
        .physical_pvc_uids
        .insert("data".into(), "before".into());
    let first = interrupted_first_execution(
        runtime.clone(),
        UserAppDeletionStage::Captured,
        snapshot(vec![volume("before")]),
    )
    .await;
    let service = first.service;
    // The authorized volume is replaced under the same name while the first
    // executor lies interrupted; the inspection reports the replacement.
    quiescent(&runtime, vec![volume("after")]);
    runtime.recovered_pvc_volumes.insert(
        APP.into(),
        vec![(volume("after"), data.path().to_path_buf())],
    );
    runtime
        .physical_pvc_uids
        .insert("data".into(), "after".into());
    runtime.lease_held.store(false, Ordering::SeqCst);
    assert!(
        service
            .reconcile_interrupted_deletion(&first.captured)
            .await
            .unwrap()
    );
    let requeued = current(&service).await;
    assert_eq!(
        boundary(&requeued).production,
        snapshot(vec![volume("before")])
    );

    let error = service.resume_pending_control(&requeued).await.unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("outside the original deletion scope") && message.contains("uid after"),
        "{message}"
    );
    assert!(sentinel.exists(), "the replacement is preserved");
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
    let blocked = current(&service).await;
    assert_eq!(blocked.state, UserAppOperationState::RecoveryRequired);
    assert_still_deleting(&service).await;

    // A blocked retry is requeued while resumes remain and closed once they
    // are exhausted, without ever touching the replacement.
    for attempt in 2..=USERAPP_DELETION_RESUME_LIMIT {
        assert!(
            service
                .reconcile_interrupted_deletion(&current(&service).await)
                .await
                .unwrap()
        );
        let pending = current(&service).await;
        assert_eq!(
            pending.state,
            UserAppOperationState::Pending,
            "attempt {attempt}"
        );
        assert!(service.resume_pending_control(&pending).await.is_err());
    }
    assert!(
        service
            .reconcile_interrupted_deletion(&current(&service).await)
            .await
            .unwrap()
    );
    let closed = current(&service).await;
    assert_eq!(closed.state, UserAppOperationState::Failed);
    let reason = closed.error_message.as_deref().unwrap();
    assert!(
        reason.contains("exhausted (3 of 3)")
            && reason.contains("outside the original deletion scope"),
        "{reason}"
    );
    let app = service
        .metadata
        .store
        .get_application(APP)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(app.state, shared_types::UserAppLifecycleState::Active);
    assert!(app.active_operations.is_empty());
    assert!(sentinel.exists());
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn recapture_inside_the_original_scope_removes_only_what_was_authorized() {
    let runtime = Arc::new(MockRuntime::default());
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join("app-data"), b"data").unwrap();
    let workspace = shared_types::AppResourceIdentity {
        kind: shared_types::AppResourceKind::PersistentVolumeClaim,
        name: "workspace".into(),
        uid: "workspace-1".into(),
        resource_version: Some("1".into()),
    };
    runtime.recovered_pvc_volumes.insert(
        APP.into(),
        vec![
            (volume("pvc-1"), data.path().to_path_buf()),
            (
                workspace.clone(),
                tempfile::tempdir().unwrap().path().to_path_buf(),
            ),
        ],
    );
    runtime
        .physical_pvc_uids
        .insert("data".into(), "pvc-1".into());
    runtime
        .physical_pvc_uids
        .insert("workspace".into(), "workspace-1".into());
    let first = interrupted_first_execution(
        runtime.clone(),
        UserAppDeletionStage::ProductionStorageRemoved,
        snapshot(vec![volume("pvc-1"), workspace.clone()]),
    )
    .await;
    let service = first.service;
    // The first execution already removed the workspace volume before it died.
    runtime.physical_pvc_uids.remove("workspace");
    runtime.recovered_pvc_volumes.insert(
        APP.into(),
        vec![(volume("pvc-1"), data.path().to_path_buf())],
    );
    assert!(executor_dies(&service, &runtime, &first.captured).await);
    let requeued = current(&service).await;
    assert!(service.resume_pending_control(&requeued).await.unwrap());
    assert_eq!(
        current(&service).await.state,
        UserAppOperationState::Succeeded
    );
    assert!(
        !data.path().exists(),
        "the remaining authorized volume is removed"
    );
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_running_claim_without_binding_waits_out_the_lease_lifetime() {
    let runtime = Arc::new(MockRuntime::default());
    let directory = tempfile::tempdir().unwrap();
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = &service.metadata.store;
    let pending = match store
        .admit(&UserAppAdmission {
            app_id: "unboundclaim".into(),
            lifecycle_id: None,
            operation_id: "unbound-claim-operation".into(),
            request_id: Some("unbound-claim-request".into()),
            request_fingerprint: "a".repeat(64),
            kind: UserAppOperationKind::DeleteCompute,
            command: Some(shared_types::UserAppControlCommand::DeleteResources {
                purge: false,
                expected_resource_version: None,
            }),
            metadata: None,
            runtime_policy_on_success: None,
        })
        .await
        .unwrap()
    {
        UserAppAdmissionOutcome::Accepted(operation) => operation,
        UserAppAdmissionOutcome::Existing(_) => panic!("new operation expected"),
    };
    // The pre-rule claim shape: Running and not bound yet. A live request can
    // still be between claim and bind, so only an old claim is settled.
    let running = store
        .advance(&progress(
            &pending,
            ORIGINAL,
            UserAppOperationState::Running,
            "claimed",
            serde_json::Value::Null,
        ))
        .await
        .unwrap();
    assert!(
        !service
            .reconcile_interrupted_deletion(&running)
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .get_operation("unboundclaim", "unbound-claim-operation")
            .await
            .unwrap()
            .unwrap(),
        running
    );
    let later = running.created_at + chrono::Duration::seconds(61);
    assert!(
        service
            .reconcile_interrupted_deletion_at(&running, later)
            .await
            .unwrap()
    );
    let settled = store
        .get_operation("unboundclaim", "unbound-claim-operation")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled.state, UserAppOperationState::Failed);
    let app = store
        .get_application("unboundclaim")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(app.state, shared_types::UserAppLifecycleState::Active);
    assert!(app.active_operations.is_empty());
}

#[tokio::test]
async fn settlement_refuses_a_claim_whose_binding_landed_after_the_scan() {
    let runtime = Arc::new(MockRuntime::default());
    let directory = tempfile::tempdir().unwrap();
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = &service.metadata.store;
    let pending = match store
        .admit(&UserAppAdmission {
            app_id: "latebinding".into(),
            lifecycle_id: None,
            operation_id: "late-binding-operation".into(),
            request_id: Some("late-binding-request".into()),
            request_fingerprint: "a".repeat(64),
            kind: UserAppOperationKind::DeleteCompute,
            command: Some(shared_types::UserAppControlCommand::DeleteResources {
                purge: false,
                expected_resource_version: None,
            }),
            metadata: None,
            runtime_policy_on_success: None,
        })
        .await
        .unwrap()
    {
        UserAppAdmissionOutcome::Accepted(operation) => operation,
        UserAppAdmissionOutcome::Existing(_) => panic!("new operation expected"),
    };
    // The pre-rule claim shape: Running with no binding yet.
    let running = store
        .advance(&progress(
            &pending,
            ORIGINAL,
            UserAppOperationState::Running,
            "claimed",
            serde_json::Value::Null,
        ))
        .await
        .unwrap();
    let context = UserAppExecutionContext {
        app_id: running.app_id.clone(),
        lifecycle_id: running.lifecycle_id.clone(),
        operation_id: running.operation_id.clone(),
        executor_id: ORIGINAL.into(),
        request_fingerprint: running.request_fingerprint.clone(),
    };
    let evidence = serde_json::json!({
        "context": context,
        "holder_dead": true,
        "observed_state": UserAppOperationState::Running,
        "lease_binding": serde_json::Value::Null,
    });
    let lease = runtime
        .acquire_app_operation("latebinding")
        .await
        .unwrap()
        .unwrap();
    store
        .bind_operation_lease(&context, &lease.receipt().unwrap())
        .await
        .unwrap();
    assert!(
        matches!(
            store.settle_unstarted_deletion(&running, &evidence).await,
            Err(UserAppStoreError::VersionConflict)
        ),
        "a binding invisible to the operation snapshot must still block settlement"
    );
    assert_eq!(
        store
            .get_operation("latebinding", "late-binding-operation")
            .await
            .unwrap()
            .unwrap()
            .state,
        UserAppOperationState::Running
    );
}

#[tokio::test]
async fn deletion_claims_bind_their_lease_in_the_same_transaction() {
    let runtime = Arc::new(MockRuntime::default());
    let directory = tempfile::tempdir().unwrap();
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = &service.metadata.store;
    let guard = service
        .try_acquire_process_release_lock("boundclaim")
        .await
        .unwrap();
    let operation = crate::service::OwnedOperation::admit_with_lease(
        store.clone(),
        UserAppAdmission {
            app_id: "boundclaim".into(),
            lifecycle_id: None,
            operation_id: "bound-claim-operation".into(),
            request_id: Some("bound-claim-request".into()),
            request_fingerprint: "a".repeat(64),
            kind: UserAppOperationKind::DeleteApplication,
            command: Some(shared_types::UserAppControlCommand::DeleteApplication),
            metadata: None,
            runtime_policy_on_success: None,
        },
        &guard,
    )
    .await
    .unwrap();
    let binding = store
        .get_operation_lease("boundclaim", "bound-claim-operation")
        .await
        .unwrap()
        .expect("the claim is bound as soon as it is durable");
    assert_eq!(
        binding.context.executor_id,
        operation.execution_context().executor_id
    );
    assert_eq!(binding.receipt, guard.lease_receipt().unwrap());
}
