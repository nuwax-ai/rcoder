//! Storage contract of a lifecycle deletion's automatic retry boundary: a
//! lease-bound claim, a requeue that keeps the first authorized identities, a
//! capture that cannot leave that boundary, and the explicit terminal exit.
use super::*;
use shared_types::{
    USERAPP_DELETION_RESUME_LIMIT, UserAppAdmission, UserAppAdmissionOutcome as Outcome,
    UserAppDeletionCheckpoint, UserAppDeletionResume, UserAppDeletionStage,
    UserAppExecutionContext, UserAppOperationKind as Kind, UserAppOperationLeaseReceipt,
    UserAppOperationProgress, UserAppOperationRecord, UserAppOperationState as State,
    UserAppStoreError as Error,
};

use shared_types::UserAppLifecycleStore as _;

const FIRST: &str = "first-executor";
const SECOND: &str = "second-executor";

async fn database() -> (tempfile::TempDir, TursoUserAppStore) {
    let directory = tempfile::tempdir().unwrap();
    let path = std::path::absolute(directory.path().join("userapp.turso.db")).unwrap();
    let store = TursoUserAppStore::open_exclusive(&path).await.unwrap();
    (directory, store)
}

fn full_delete(app_id: &str) -> UserAppAdmission {
    UserAppAdmission {
        runtime_policy_on_success: None,
        command: Some(shared_types::UserAppControlCommand::DeleteApplication),
        metadata: None,
        app_id: app_id.into(),
        lifecycle_id: None,
        operation_id: uuid::Uuid::new_v4().to_string(),
        request_id: Some(uuid::Uuid::new_v4().to_string()),
        request_fingerprint: "a".repeat(64),
        kind: Kind::DeleteApplication,
    }
}

fn receipt(token: &str) -> UserAppOperationLeaseReceipt {
    UserAppOperationLeaseReceipt::Docker {
        service_type: shared_types::ServiceType::Userapp,
        device: 1,
        inode: 42,
        token: token.into(),
    }
}

fn context(record: &UserAppOperationRecord, executor: &str) -> UserAppExecutionContext {
    UserAppExecutionContext {
        app_id: record.app_id.clone(),
        lifecycle_id: record.lifecycle_id.clone(),
        operation_id: record.operation_id.clone(),
        executor_id: executor.into(),
        request_fingerprint: record.request_fingerprint.clone(),
    }
}

fn step(
    record: &UserAppOperationRecord,
    executor: &str,
    state: State,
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

fn volume(uid: &str, version: &str) -> shared_types::AppResourceIdentity {
    shared_types::AppResourceIdentity {
        kind: shared_types::AppResourceKind::PersistentVolumeClaim,
        name: "data".into(),
        uid: uid.into(),
        resource_version: Some(version.into()),
    }
}

fn capture(
    record: &UserAppOperationRecord,
    executor: &str,
    volumes: Vec<shared_types::AppResourceIdentity>,
    resume: Option<UserAppDeletionResume>,
) -> UserAppDeletionCheckpoint {
    UserAppDeletionCheckpoint {
        schema_version: 1,
        stage: UserAppDeletionStage::Captured,
        context: context(record, executor),
        kind: Kind::DeleteApplication,
        production: shared_types::AppDeletionSnapshot {
            app_id: record.app_id.clone(),
            operation_id: "captured-production".into(),
            resources: volumes,
            directories: None,
        },
        development: Some(shared_types::UserappDevDeletionReceipt {
            runtime: shared_types::BuilderDeletionSnapshot {
                app_id: record.app_id.clone(),
                operation_id: "captured-development".into(),
                resources: vec![],
                docker_bind_cleanup: false,
                resource_binding: None,
            },
            registry: None,
            lease: None,
            collaborators: vec![],
            directories: None,
        }),
        resume,
    }
}

#[tokio::test]
async fn turso_lifecycle_deletion_retry_boundary_contract() {
    let (_directory, store) = database().await;
    let app_id = format!("resume-boundary-{}", uuid::Uuid::new_v4().simple());
    let pending = match store.admit(&full_delete(&app_id)).await.unwrap() {
        Outcome::Accepted(operation) => operation,
        Outcome::Existing(_) => panic!("new operation expected"),
    };
    let operation_id = pending.operation_id.clone();
    let current = || async {
        store
            .get_operation(&app_id, &operation_id)
            .await
            .unwrap()
            .expect("operation")
    };
    let lease_row = || async {
        store
            .get_operation_lease(&app_id, &operation_id)
            .await
            .unwrap()
    };

    // A lease-bound claim either records both writes or neither.
    let claimed_step = step(
        &pending,
        FIRST,
        State::Running,
        "claimed",
        pending.checkpoint.clone(),
    );
    let builder_lease = UserAppOperationLeaseReceipt::Docker {
        service_type: shared_types::ServiceType::UserappBuilder,
        device: 1,
        inode: 42,
        token: "builder".into(),
    };
    assert!(
        store
            .claim_with_lease(&claimed_step, &builder_lease)
            .await
            .is_err(),
        "a builder-family receipt does not match an application-scoped operation"
    );
    assert_eq!(current().await, pending);
    assert!(lease_row().await.is_none());
    let claimed = store
        .claim_with_lease(&claimed_step, &receipt("first"))
        .await
        .unwrap();
    assert_eq!(claimed.state, State::Running);
    let binding = lease_row().await.expect("claim bound its lease");
    assert_eq!(binding.context, context(&claimed, FIRST));
    assert_eq!(binding.receipt, receipt("first"));
    assert!(
        store
            .advance(&step(
                &pending,
                "late-executor",
                State::Running,
                "claimed",
                serde_json::Value::Null
            ))
            .await
            .is_err(),
        "a stale admission receipt cannot claim again"
    );

    let checkpoint = capture(&claimed, FIRST, vec![volume("pvc-1", "1")], None);
    let captured = store
        .advance(&step(
            &claimed,
            FIRST,
            State::Running,
            "deleting_resources",
            serde_json::to_value(&checkpoint).unwrap(),
        ))
        .await
        .unwrap();
    let reserved = store.reserve_interrupted_deletion(&captured).await.unwrap();
    let evidence = serde_json::json!({
        "execution_quiescent": true,
        "context": context(&captured, FIRST),
        "captured_checkpoint": reserved.checkpoint,
        "production_remaining": [],
        "development_remaining": [],
    });
    assert!(
        matches!(
            store
                .abandon_interrupted_deletion(&reserved, &evidence, "not exhausted")
                .await,
            Err(Error::VersionConflict)
        ),
        "a deletion that can still be resumed is never closed"
    );
    assert_eq!(current().await, reserved);

    // The requeue keeps the first authorized identities as its boundary.
    let requeued = store
        .requeue_interrupted_deletion(&reserved, &evidence)
        .await
        .unwrap();
    assert_eq!(requeued.state, State::Pending);
    assert_eq!(requeued.executor_id, None);
    let boundary = UserAppDeletionResume::parse(&requeued.checkpoint).unwrap();
    assert_eq!(boundary.attempts, 1);
    assert_eq!(boundary.production, checkpoint.production);
    assert!(lease_row().await.is_none());
    assert!(
        store
            .advance(&step(
                &requeued,
                SECOND,
                State::Running,
                "claimed",
                serde_json::Value::Null
            ))
            .await
            .is_err(),
        "a claim cannot drop the retry boundary"
    );
    assert_eq!(current().await, requeued);
    let resumed = store
        .claim_with_lease(
            &step(
                &requeued,
                SECOND,
                State::Running,
                "claimed",
                requeued.checkpoint.clone(),
            ),
            &receipt("second"),
        )
        .await
        .unwrap();
    assert_eq!(resumed.checkpoint, requeued.checkpoint);

    // The next capture has to stay inside the boundary and carry it forward.
    let record = |volumes, resume| {
        step(
            &resumed,
            SECOND,
            State::Running,
            "resources_captured",
            serde_json::to_value(capture(&resumed, SECOND, volumes, resume)).unwrap(),
        )
    };
    for (label, attempt) in [
        (
            "a replaced volume",
            record(vec![volume("pvc-9", "1")], Some(boundary.clone())),
        ),
        (
            "a capture that omits the boundary",
            record(vec![volume("pvc-1", "2")], None),
        ),
        (
            "a foreign boundary",
            record(
                vec![volume("pvc-1", "2")],
                Some(UserAppDeletionResume {
                    attempts: 2,
                    ..boundary.clone()
                }),
            ),
        ),
    ] {
        assert!(
            store.advance(&attempt).await.is_err(),
            "{label} must not be recorded"
        );
    }
    assert_eq!(current().await, resumed);
    let recaptured = store
        .advance(&record(vec![volume("pvc-1", "2")], Some(boundary.clone())))
        .await
        .unwrap();
    let typed: UserAppDeletionCheckpoint =
        serde_json::from_value(recaptured.checkpoint.clone()).unwrap();
    assert_eq!(typed.resume, Some(boundary.clone()));
    assert_eq!(
        UserAppDeletionResume::recorded_attempts(&recaptured.checkpoint),
        Some(1)
    );

    // Interrupted again after re-capturing: same boundary, one more resume.
    let reserved_again = store
        .reserve_interrupted_deletion(&recaptured)
        .await
        .unwrap();
    let evidence_again = serde_json::json!({
        "execution_quiescent": true,
        "context": context(&recaptured, SECOND),
        "captured_checkpoint": reserved_again.checkpoint,
        "production_remaining": [],
        "development_remaining": [],
    });
    let requeued_again = store
        .requeue_interrupted_deletion(&reserved_again, &evidence_again)
        .await
        .unwrap();
    assert_eq!(
        UserAppDeletionResume::parse(&requeued_again.checkpoint)
            .unwrap()
            .attempts,
        2
    );
    assert_eq!(
        UserAppDeletionResume::parse(&requeued_again.checkpoint)
            .unwrap()
            .production,
        checkpoint.production
    );

    // Interrupted before re-capturing: revoked with the boundary kept, then
    // requeued once more; the limit closes it instead of a fourth resume.
    let last = store
        .claim_with_lease(
            &step(
                &requeued_again,
                SECOND,
                State::Running,
                "claimed",
                requeued_again.checkpoint.clone(),
            ),
            &receipt("third"),
        )
        .await
        .unwrap();
    let revoked = store
        .reserve_interrupted_deletion_resume(&last)
        .await
        .unwrap();
    assert_eq!(revoked.state, State::RecoveryRequired);
    assert_eq!(revoked.checkpoint, requeued_again.checkpoint);
    let uncaptured = serde_json::json!({
        "execution_quiescent": true,
        "context": context(&revoked, SECOND),
        "holder_dead": true,
        "resume": revoked.checkpoint,
    });
    let mut foreign = uncaptured.clone();
    foreign["holder_dead"] = serde_json::json!(false);
    assert!(
        store
            .requeue_uncaptured_resume_deletion(&revoked, &foreign)
            .await
            .is_err()
    );
    let final_pending = store
        .requeue_uncaptured_resume_deletion(&revoked, &uncaptured)
        .await
        .unwrap();
    assert_eq!(final_pending.state, State::Pending);
    assert_eq!(
        UserAppDeletionResume::parse(&final_pending.checkpoint)
            .unwrap()
            .attempts,
        USERAPP_DELETION_RESUME_LIMIT
    );
    let final_claim = store
        .claim_with_lease(
            &step(
                &final_pending,
                SECOND,
                State::Running,
                "claimed",
                final_pending.checkpoint.clone(),
            ),
            &receipt("last"),
        )
        .await
        .unwrap();
    let final_revoked = store
        .reserve_interrupted_deletion_resume(&final_claim)
        .await
        .unwrap();
    let binding = lease_row().await.unwrap();
    let final_evidence = serde_json::json!({
        "execution_quiescent": true,
        "context": context(&final_revoked, SECOND),
        "holder_dead": true,
        "resume": final_revoked.checkpoint,
        "lease_binding": binding,
    });
    assert!(
        store
            .requeue_uncaptured_resume_deletion(&final_revoked, &final_evidence)
            .await
            .is_err(),
        "the resume limit is enforced by the transaction itself"
    );
    assert_eq!(current().await, final_revoked);
    let mut unseen_binding = final_evidence.clone();
    unseen_binding["lease_binding"] = serde_json::Value::Null;
    assert!(
        matches!(
            store
                .abandon_interrupted_deletion(&final_revoked, &unseen_binding, "exhausted")
                .await,
            Err(Error::VersionConflict)
        ),
        "the lease observation must still hold under the application lock"
    );
    assert_eq!(current().await, final_revoked);
    let closed = store
        .abandon_interrupted_deletion(&final_revoked, &final_evidence, "resumes exhausted")
        .await
        .unwrap();
    assert_eq!(closed.state, State::Failed);
    assert_eq!(closed.step, "failed");
    assert!(closed.checkpoint.is_null());
    assert_eq!(
        closed.error_code.as_deref(),
        Some("ERR_DELETION_RESUME_EXHAUSTED")
    );
    assert_eq!(closed.error_message.as_deref(), Some("resumes exhausted"));
    let app = store.get_application(&app_id).await.unwrap().unwrap();
    assert_eq!(app.state, shared_types::UserAppLifecycleState::Active);
    assert!(app.active_operations.is_empty());
    store.forget_operation_lease(&binding).await.unwrap();
    assert!(lease_row().await.is_none());
    assert!(
        store
            .requeue_uncaptured_resume_deletion(&closed, &final_evidence)
            .await
            .is_err(),
        "a closed deletion cannot be resurrected"
    );
}
