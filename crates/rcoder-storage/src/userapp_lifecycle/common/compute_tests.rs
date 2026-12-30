use super::ToastyUserAppStore;
use shared_types::*;
fn request(
    app: &UserAppLifecycleRecord,
    id: &str,
    action: ComputeControlAction,
) -> ComputeControlRequest {
    ComputeControlRequest {
        builder_startup_mode: Default::default(),
        app_id: app.app_id.clone(),
        lifecycle_id: app.lifecycle_id.clone(),
        scope: UserAppOperationScope::Dev,
        operation_id: id.into(),
        request_id: id.into(),
        request_fingerprint: "a".repeat(64),
        action,
        restart_image_roll: false,
    }
}

async fn compute_status_scope_contract(store: &ToastyUserAppStore) {
    let app_id = format!("readstatus{}", uuid::Uuid::new_v4().simple());
    let app = store.ensure_identity(&app_id).await.unwrap();
    let dev_request = request(&app, &format!("dev{app_id}"), ComputeControlAction::Stop);
    let dev = store.admit_compute_control(&dev_request).await.unwrap();
    let mut prod_request = request(
        &app,
        &format!("prod{app_id}"),
        ComputeControlAction::Restart,
    );
    prod_request.scope = UserAppOperationScope::Prod;
    let prod = store.admit_compute_control(&prod_request).await.unwrap();
    let before = store.get_application(&app_id).await.unwrap();
    assert_eq!(
        store
            .read_compute_status(&app_id, &app.lifecycle_id, UserAppOperationScope::Dev)
            .await
            .unwrap()
            .operation,
        Some(dev)
    );
    assert_eq!(
        store
            .read_compute_status(&app_id, &app.lifecycle_id, UserAppOperationScope::Prod)
            .await
            .unwrap()
            .operation,
        Some(prod.clone())
    );
    assert_eq!(store.get_application(&app_id).await.unwrap(), before);
    assert!(
        store
            .read_compute_status(
                &app_id,
                &app.lifecycle_id,
                UserAppOperationScope::Application
            )
            .await
            .is_err()
    );
    // A valid operation ID belonging to another scope must not be followed.
    // Deliberately corrupt only this fixture's head, not production state.
    let id = app_id.clone();
    let operation_id = prod.operation_id.clone();
    store.run(false, move |tx, backend| {
        let id = id.clone();
        let operation_id = operation_id.clone();
        Box::pin(async move {
            toasty::sql::statement(super::repo::sql(backend,
                "UPDATE userapp_compute_intents SET control_operation_id=$2 WHERE app_id=$1 AND scope='dev'"))
                .bind(id).bind(operation_id).exec(tx).await.map_err(super::storage)?;
            Ok(())
        })
    }).await.unwrap();
    assert!(matches!(
        store
            .read_compute_status(&app_id, &app.lifecycle_id, UserAppOperationScope::Dev)
            .await,
        Err(UserAppStoreError::InvalidOperation(_))
    ));
    assert_eq!(
        store
            .read_compute_status(&app_id, &app.lifecycle_id, UserAppOperationScope::Prod)
            .await
            .unwrap()
            .operation,
        Some(prod)
    );
}

#[tokio::test]
async fn compute_status_is_read_only_and_rejects_cross_scope_references() {
    let root = tempfile::tempdir().unwrap();
    let store = ToastyUserAppStore::open_exclusive(&root.path().join("status.db"))
        .await
        .unwrap();
    compute_status_scope_contract(&store).await;
    store.shutdown().await.unwrap();
}

#[cfg(feature = "pg")]
#[tokio::test]
#[ignore = "requires explicit disposable PostgreSQL database"]
async fn compute_status_pg_is_read_only_and_rejects_cross_scope_references() {
    let config = crate::config::PostgresConfig {
        url: Some(std::env::var("RCODER_USERAPP_PG_TEST_DSN").expect("disposable PG required")),
        max_connections: Some(1),
        min_connections: Some(1),
        statement_timeout_secs: Some(5),
        ..Default::default()
    };
    let store = ToastyUserAppStore::connect(&config).await.unwrap();
    compute_status_scope_contract(&store).await;
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn automatic_repair_only_claims_idle_scope_and_explicit_restart_supersedes_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = ToastyUserAppStore::open_exclusive(&dir.path().join("auto-repair.db"))
        .await
        .unwrap();
    let app = store.ensure_identity("autorepairapp").await.unwrap();
    let ordinary = store
        .admit(&UserAppAdmission {
            app_id: app.app_id.clone(),
            lifecycle_id: Some(app.lifecycle_id.clone()),
            operation_id: "buildone".into(),
            request_id: Some("buildrequest".into()),
            request_fingerprint: "b".repeat(64),
            kind: UserAppOperationKind::EnsureBuilder,
            command: None,
            metadata: None,
            runtime_policy_on_success: None,
        })
        .await
        .unwrap();
    assert!(matches!(ordinary, UserAppAdmissionOutcome::Accepted(_)));
    let mut auto = request(&app, "autorepairone", ComputeControlAction::Restart);
    auto.request_id = "auto-repair-physicalone".into();
    assert!(matches!(
        store.admit_idle_compute_repair(&auto).await,
        Err(UserAppStoreError::VersionConflict)
    ));
    assert!(
        store
            .get_compute_control(&app.app_id, &auto.operation_id)
            .await
            .unwrap()
            .is_none()
    );
    store.shutdown().await.unwrap();

    let dir = tempfile::tempdir().unwrap();
    let store = ToastyUserAppStore::open_exclusive(&dir.path().join("idle-repair.db"))
        .await
        .unwrap();
    let app = store.ensure_identity("idleautorepairapp").await.unwrap();
    let mut auto = request(&app, "autorepairtwo", ComputeControlAction::Restart);
    auto.request_id = "auto-repair-physicaltwo".into();
    let admitted = store.admit_idle_compute_repair(&auto).await.unwrap();
    let executor = ComputeExecutorIdentity {
        app_id: app.app_id.clone(),
        lifecycle_id: app.lifecycle_id.clone(),
        scope: UserAppOperationScope::Dev,
        operation_id: admitted.operation_id.clone(),
        generation: admitted.generation,
        executor_id: "repairworker".into(),
    };
    store
        .claim_compute_control(&executor, admitted.revision)
        .await
        .unwrap();
    let explicit = store
        .admit_compute_control(&request(
            &app,
            "manualrestart",
            ComputeControlAction::Restart,
        ))
        .await
        .unwrap();
    assert!(
        explicit
            .interrupted_operations
            .contains(&admitted.operation_id)
    );
    assert!(matches!(
        store.check_compute_executor(&executor).await,
        Err(UserAppStoreError::VersionConflict)
    ));
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn compute_priority_rejects_new_busy_requests_without_releasing_business_slot() {
    let dir = tempfile::tempdir().unwrap();
    let store = ToastyUserAppStore::open_exclusive(&dir.path().join("compute.db"))
        .await
        .unwrap();
    let app = store.ensure_identity("computeapp").await.unwrap();
    let ordinary = store
        .admit(&UserAppAdmission {
            app_id: app.app_id.clone(),
            lifecycle_id: Some(app.lifecycle_id.clone()),
            operation_id: "oldbusiness".into(),
            request_id: Some("businessrequest".into()),
            request_fingerprint: "b".repeat(64),
            kind: UserAppOperationKind::EnsureBuilder,
            command: None,
            metadata: None,
            runtime_policy_on_success: None,
        })
        .await
        .unwrap();
    assert!(matches!(ordinary, UserAppAdmissionOutcome::Accepted(_)));
    let restart = store
        .admit_compute_control(&request(&app, "restartone", ComputeControlAction::Restart))
        .await
        .unwrap();
    assert_eq!(restart.interrupted_operations, vec!["oldbusiness"]);
    let repeated = store
        .admit_compute_control(&request(&app, "restarttwo", ComputeControlAction::Restart))
        .await
        .unwrap_err();
    assert!(matches!(
        repeated,
        UserAppStoreError::OperationInProgress(_)
    ));
    let stop = store
        .admit_compute_control(&request(&app, "stopone", ComputeControlAction::Stop))
        .await
        .unwrap();
    assert_eq!(stop.generation, restart.generation + 1);
    assert!(stop.interrupted_operations.contains(&restart.operation_id));
    assert_eq!(
        store
            .get_compute_control(&app.app_id, &restart.operation_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        ComputeControlState::Superseded
    );
    let blocked_restart = store
        .admit_compute_control(&request(
            &app,
            "restartthree",
            ComputeControlAction::Restart,
        ))
        .await
        .unwrap_err();
    let UserAppStoreError::OperationInProgress(blocker) = blocked_restart else {
        panic!("expected conflict")
    };
    assert_eq!(blocker.operation_id, stop.operation_id);
    assert!(
        store
            .get_compute_control(&app.app_id, "restartthree")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .get_application(&app.app_id)
            .await
            .unwrap()
            .unwrap()
            .active_operations
            .dev
            .as_deref(),
        Some("oldbusiness")
    );
    // Only the operation-originating request is durably replayable.
    let replay = store
        .admit_compute_control(&request(&app, "restartone", ComputeControlAction::Restart))
        .await
        .unwrap();
    assert_eq!(replay.operation_id, restart.operation_id);
    assert_eq!(replay.state, ComputeControlState::Superseded);
    let mut changed = request(&app, "restartone", ComputeControlAction::Restart);
    changed.request_fingerprint = "c".repeat(64);
    let original_application =
        serde_json::to_value(store.get_application(&app.app_id).await.unwrap()).unwrap();
    assert!(matches!(
        store.admit_compute_control(&changed).await.unwrap_err(),
        UserAppStoreError::RequestReplayConflict(_)
    ));
    assert_eq!(
        serde_json::to_value(
            store
                .get_compute_control(&app.app_id, &replay.operation_id)
                .await
                .unwrap()
                .unwrap()
        )
        .unwrap(),
        serde_json::to_value(&replay).unwrap()
    );
    assert_eq!(
        serde_json::to_value(store.get_application(&app.app_id).await.unwrap()).unwrap(),
        original_application
    );
    let mut prod = request(&app, "prodrestart", ComputeControlAction::Restart);
    prod.scope = UserAppOperationScope::Prod;
    let prod = store.admit_compute_control(&prod).await.unwrap();
    assert_eq!(prod.generation, 1);
    assert!(prod.interrupted_operations.is_empty());
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn compute_claim_retires_only_never_claimed_business_without_faking_execution() {
    for previously_running in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store = ToastyUserAppStore::open_exclusive(&dir.path().join("pending.db"))
            .await
            .unwrap();
        let app = store.ensure_identity("pendingapp").await.unwrap();
        let UserAppAdmissionOutcome::Accepted(mut old) = store
            .admit(&UserAppAdmission {
                app_id: app.app_id.clone(),
                lifecycle_id: Some(app.lifecycle_id.clone()),
                operation_id: "oldpending".into(),
                request_id: Some("originalrequest".into()),
                request_fingerprint: "a".repeat(64),
                kind: UserAppOperationKind::EnsureBuilder,
                command: None,
                metadata: None,
                runtime_policy_on_success: None,
            })
            .await
            .unwrap()
        else {
            panic!("accepted")
        };
        let progress = UserAppOperationProgress {
            app_id: app.app_id.clone(),
            lifecycle_id: app.lifecycle_id.clone(),
            operation_id: old.operation_id.clone(),
            expected_revision: old.revision,
            executor_id: "businessworker".into(),
            state: UserAppOperationState::Running,
            step: "claimed".into(),
            checkpoint: serde_json::Value::Null,
            error_code: None,
            error_message: None,
        };
        if previously_running {
            old = store.advance(&progress).await.unwrap();
        }
        let stop = store
            .admit_compute_control(&request(&app, "stop", ComputeControlAction::Stop))
            .await
            .unwrap();
        let identity = ComputeExecutorIdentity {
            app_id: app.app_id.clone(),
            lifecycle_id: app.lifecycle_id.clone(),
            scope: UserAppOperationScope::Dev,
            operation_id: stop.operation_id.clone(),
            generation: stop.generation,
            executor_id: "controlworker".into(),
        };
        store
            .claim_compute_control(&identity, stop.revision)
            .await
            .unwrap();
        let observed = store
            .get_operation(&app.app_id, &old.operation_id)
            .await
            .unwrap()
            .unwrap();
        let current = store.get_application(&app.app_id).await.unwrap().unwrap();
        if previously_running {
            assert_eq!(observed, old, "claim must not invent a runtime drain proof");
            assert_eq!(
                current.active_operations.slot(UserAppOperationScope::Dev),
                Some(&old.operation_id)
            );
        } else {
            assert_eq!(observed.state, UserAppOperationState::Failed);
            assert_eq!(observed.step, "cancelled_before_execution");
            assert_eq!(observed.executor_id, None, "do not invent an executor");
            assert_eq!(observed.request_id, old.request_id, "keep original history");
            assert_eq!(
                observed.checkpoint["compute_operation_id"],
                stop.operation_id
            );
            assert!(
                current
                    .active_operations
                    .slot(UserAppOperationScope::Dev)
                    .is_none()
            );
            assert!(
                store.advance(&progress).await.is_err(),
                "old worker cannot claim after cancellation"
            );
        }
        store.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn compute_executor_is_single_winner_and_stop_fences_previous_generation() {
    let dir = tempfile::tempdir().unwrap();
    let store = ToastyUserAppStore::open_exclusive(&dir.path().join("claim.db"))
        .await
        .unwrap();
    let app = store.ensure_identity("claimapp").await.unwrap();
    let restart = store
        .admit_compute_control(&request(&app, "restart", ComputeControlAction::Restart))
        .await
        .unwrap();
    let identity = ComputeExecutorIdentity {
        app_id: app.app_id.clone(),
        lifecycle_id: app.lifecycle_id.clone(),
        scope: UserAppOperationScope::Dev,
        operation_id: restart.operation_id.clone(),
        generation: restart.generation,
        executor_id: "firstworker".into(),
    };
    let mut contender = identity.clone();
    contender.executor_id = "secondworker".into();
    let (first, second) = tokio::join!(
        store.claim_compute_control(&identity, 1),
        store.claim_compute_control(&contender, 1)
    );
    assert_ne!(first.is_ok(), second.is_ok());
    let winner = if first.is_ok() { &identity } else { &contender };
    store.check_compute_executor(winner).await.unwrap();
    store
        .admit_compute_control(&request(&app, "stop", ComputeControlAction::Stop))
        .await
        .unwrap();
    assert!(matches!(
        store.check_compute_executor(winner).await,
        Err(UserAppStoreError::VersionConflict)
    ));
    assert!(store.claim_compute_control(winner, 2).await.is_err());
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn compute_stop_rejects_late_business_success_and_preserves_recovery_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let store = ToastyUserAppStore::open_exclusive(&dir.path().join("late.db"))
        .await
        .unwrap();
    let app = store.ensure_identity("lateapp").await.unwrap();
    let outcome = store
        .admit(&UserAppAdmission {
            app_id: app.app_id.clone(),
            lifecycle_id: Some(app.lifecycle_id.clone()),
            operation_id: "oldop".into(),
            request_id: Some("oldreq".into()),
            request_fingerprint: "a".repeat(64),
            kind: UserAppOperationKind::EnsureBuilder,
            command: None,
            metadata: None,
            runtime_policy_on_success: None,
        })
        .await
        .unwrap();
    let UserAppAdmissionOutcome::Accepted(op) = outcome else {
        panic!("expected new operation")
    };
    let mut progress = UserAppOperationProgress {
        app_id: app.app_id.clone(),
        lifecycle_id: app.lifecycle_id.clone(),
        operation_id: op.operation_id,
        expected_revision: op.revision,
        executor_id: "worker".into(),
        state: UserAppOperationState::Running,
        step: "creating".into(),
        checkpoint: serde_json::json!({"write":"submitted"}),
        error_code: None,
        error_message: None,
    };
    let running = store.advance(&progress).await.unwrap();
    progress.expected_revision = running.revision;
    let context = UserAppExecutionContext {
        app_id: app.app_id.clone(),
        lifecycle_id: app.lifecycle_id.clone(),
        operation_id: running.operation_id.clone(),
        executor_id: "worker".into(),
        request_fingerprint: "a".repeat(64),
    };
    store.check_business_execution(&context).await.unwrap();
    store
        .admit_compute_control(&request(&app, "stop", ComputeControlAction::Stop))
        .await
        .unwrap();
    assert!(matches!(
        store.check_business_execution(&context).await,
        Err(UserAppStoreError::VersionConflict)
    ));
    progress.state = UserAppOperationState::Succeeded;
    assert!(matches!(
        store.advance(&progress).await,
        Err(UserAppStoreError::VersionConflict)
    ));
    progress.state = UserAppOperationState::Running;
    let checkpoint = store.advance(&progress).await.unwrap();
    progress.expected_revision = checkpoint.revision;
    progress.state = UserAppOperationState::RecoveryRequired;
    let uncertain = store.advance(&progress).await.unwrap();
    assert_eq!(
        uncertain.checkpoint,
        serde_json::json!({"write":"submitted"})
    );
    assert_eq!(
        store
            .get_application(&app.app_id)
            .await
            .unwrap()
            .unwrap()
            .active_operations
            .dev
            .as_deref(),
        Some("oldop")
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn compute_intent_blocks_new_same_scope_work_but_not_other_scope() {
    let dir = tempfile::tempdir().unwrap();
    let store = ToastyUserAppStore::open_exclusive(&dir.path().join("intent.db"))
        .await
        .unwrap();
    let app = store.ensure_identity("intentapp").await.unwrap();
    let stop = store
        .admit_compute_control(&request(&app, "stop", ComputeControlAction::Stop))
        .await
        .unwrap();
    assert!(
        store
            .compute_desired_stopped(&app.app_id, &app.lifecycle_id, UserAppOperationScope::Dev)
            .await
            .unwrap()
    );
    let mut normal = UserAppAdmission {
        app_id: app.app_id.clone(),
        lifecycle_id: Some(app.lifecycle_id.clone()),
        operation_id: "ensure".into(),
        request_id: Some("ensure".into()),
        request_fingerprint: "a".repeat(64),
        kind: UserAppOperationKind::EnsureBuilder,
        command: None,
        metadata: None,
        runtime_policy_on_success: None,
    };
    let error = store.admit(&normal).await.unwrap_err();
    let UserAppStoreError::OperationInProgress(blocker) = error else {
        panic!("expected structured blocker")
    };
    assert_eq!(blocker.operation_id, stop.operation_id);
    normal.kind = UserAppOperationKind::Start;
    assert!(store.admit(&normal).await.is_ok());
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn compute_restart_rejected_during_stop_can_be_resubmitted_after_completion() {
    let dir = tempfile::tempdir().unwrap();
    let store = ToastyUserAppStore::open_exclusive(&dir.path().join("sequence.db"))
        .await
        .unwrap();
    let app = store.ensure_identity("sequenceapp").await.unwrap();
    let stop = store
        .admit_compute_control(&request(&app, "stop", ComputeControlAction::Stop))
        .await
        .unwrap();
    let restart_request = request(&app, "restart", ComputeControlAction::Restart);
    assert!(matches!(
        store.admit_compute_control(&restart_request).await,
        Err(UserAppStoreError::OperationInProgress(_))
    ));
    assert!(
        store
            .get_compute_control(&app.app_id, "restart")
            .await
            .unwrap()
            .is_none()
    );
    // Storage contract only; runtime exit proof is supplied by the coordinator.
    let identity = compute_identity(&stop);
    store
        .claim_compute_control(&identity, stop.revision)
        .await
        .unwrap();
    let mut stopped = store
        .bind_compute_lease(&identity, &compute_receipt())
        .await
        .unwrap();
    for stage in [ComputeControlStage::Stopping, ComputeControlStage::Stopped] {
        stopped = store
            .advance_compute_control(&compute_progress(&stopped, stage))
            .await
            .unwrap();
    }
    let mut finish = compute_progress(&stopped, ComputeControlStage::Completed);
    finish.state = ComputeControlState::Succeeded;
    store.advance_compute_control(&finish).await.unwrap();
    store
        .forget_compute_lease(&identity, &compute_receipt())
        .await
        .unwrap();
    // Failed admission creates no queue. An explicit retry now creates the operation.
    let restart = store.admit_compute_control(&restart_request).await.unwrap();
    let identity = ComputeExecutorIdentity {
        app_id: app.app_id.clone(),
        lifecycle_id: app.lifecycle_id.clone(),
        scope: UserAppOperationScope::Dev,
        operation_id: restart.operation_id.clone(),
        generation: restart.generation,
        executor_id: "worker".into(),
    };
    store.claim_compute_control(&identity, 1).await.unwrap();
    store.check_compute_executor(&identity).await.unwrap();
    let newer_stop = store
        .admit_compute_control(&request(&app, "newstop", ComputeControlAction::Stop))
        .await
        .unwrap();
    assert!(newer_stop.generation > restart.generation);
    assert!(store.check_compute_executor(&identity).await.is_err());
    store.shutdown().await.unwrap();
}

#[cfg(feature = "pg")]
#[tokio::test]
#[ignore = "requires explicit disposable PostgreSQL database"]
async fn compute_pg_independent_connections_preserve_stop_priority() {
    let config = crate::config::PostgresConfig {
        url: Some(std::env::var("RCODER_USERAPP_PG_TEST_DSN").expect("disposable PG required")),
        max_connections: Some(1),
        min_connections: Some(1),
        statement_timeout_secs: Some(5),
        ..Default::default()
    };
    let first = ToastyUserAppStore::connect(&config).await.unwrap();
    let second = ToastyUserAppStore::connect(&config).await.unwrap();
    for _ in 0..12 {
        let app = first
            .ensure_identity(&format!("priority{}", uuid::Uuid::new_v4().simple()))
            .await
            .unwrap();
        let stop_request = request(
            &app,
            &format!("stop{}", uuid::Uuid::new_v4().simple()),
            ComputeControlAction::Stop,
        );
        let old_id = format!("pending{}", uuid::Uuid::new_v4().simple());
        first
            .admit(&UserAppAdmission {
                app_id: app.app_id.clone(),
                lifecycle_id: Some(app.lifecycle_id.clone()),
                operation_id: old_id.clone(),
                request_id: None,
                request_fingerprint: "c".repeat(64),
                kind: UserAppOperationKind::EnsureBuilder,
                command: None,
                metadata: None,
                runtime_policy_on_success: None,
            })
            .await
            .unwrap();
        let restart_request = request(
            &app,
            &format!("restart{}", uuid::Uuid::new_v4().simple()),
            ComputeControlAction::Restart,
        );
        let (stop, restart) = tokio::join!(
            first.admit_compute_control(&stop_request),
            second.admit_compute_control(&restart_request)
        );
        let stop = stop.expect("Stop wins either ordering");
        match restart {
            Ok(restart) => {
                let old = second
                    .get_compute_control(&app.app_id, &restart.operation_id)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(old.state, ComputeControlState::Superseded);
                assert!(stop.generation > restart.generation);
            }
            Err(UserAppStoreError::OperationInProgress(blocker)) => {
                assert_eq!(blocker.operation_id, stop.operation_id)
            }
            Err(error) => panic!("unexpected race error: {error}"),
        }
        let identity = ComputeExecutorIdentity {
            app_id: app.app_id.clone(),
            lifecycle_id: app.lifecycle_id.clone(),
            scope: UserAppOperationScope::Dev,
            operation_id: stop.operation_id.clone(),
            generation: stop.generation,
            executor_id: "workerone".into(),
        };
        let mut other = identity.clone();
        other.executor_id = "workertwo".into();
        let (a, b) = tokio::join!(
            first.claim_compute_control(&identity, stop.revision),
            second.claim_compute_control(&other, stop.revision)
        );
        assert_ne!(a.is_ok(), b.is_ok());
        let retired = second
            .get_operation(&app.app_id, &old_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retired.state, UserAppOperationState::Failed);
        assert_eq!(retired.executor_id, None);
        assert_eq!(
            retired.checkpoint["compute_operation_id"],
            stop.operation_id
        );
        let winner = if a.is_ok() {
            identity.clone()
        } else {
            other.clone()
        };
        let loser = match (a, b) {
            (Ok(_), Err(error)) | (Err(error), Ok(_)) => error,
            _ => panic!("exactly one executor must win"),
        };
        assert!(matches!(loser, UserAppStoreError::VersionConflict));
        let receipt = compute_receipt();
        let mut record = first.bind_compute_lease(&winner, &receipt).await.unwrap();
        for stage in [
            ComputeControlStage::Stopping,
            ComputeControlStage::Stopped,
            ComputeControlStage::Completed,
        ] {
            let mut progress = compute_progress(&record, stage);
            progress.identity = winner.clone();
            if stage == ComputeControlStage::Completed {
                progress.state = ComputeControlState::Succeeded;
            }
            record = second.advance_compute_control(&progress).await.unwrap();
            assert!(first.advance_compute_control(&progress).await.is_err());
        }
        first.forget_compute_lease(&winner, &receipt).await.unwrap();
        assert!(
            second
                .get_compute_control(&app.app_id, &stop.operation_id)
                .await
                .unwrap()
                .unwrap()
                .lease
                .is_none()
        );
    }
    first.shutdown().await.unwrap();
    second.shutdown().await.unwrap();
}

fn compute_identity(record: &ComputeControlRecord) -> ComputeExecutorIdentity {
    ComputeExecutorIdentity {
        app_id: record.app_id.clone(),
        lifecycle_id: record.lifecycle_id.clone(),
        scope: record.scope,
        operation_id: record.operation_id.clone(),
        generation: record.generation,
        executor_id: "controlworker".into(),
    }
}
fn compute_receipt() -> UserAppOperationLeaseReceipt {
    UserAppOperationLeaseReceipt::Kubernetes {
        service_type: ServiceType::UserappBuilder,
        namespace: "test".into(),
        name: "builderlease".into(),
        uid: "leaseuid".into(),
        resource_version: "123".into(),
        token: "leasetoken".into(),
    }
}
fn compute_progress(
    record: &ComputeControlRecord,
    stage: ComputeControlStage,
) -> ComputeControlProgress {
    ComputeControlProgress {
        identity: compute_identity(record),
        expected_revision: record.revision,
        state: ComputeControlState::Running,
        stage,
        checkpoint: serde_json::json!({"fixture":"storage contract only"}),
        error_code: None,
        error_message: None,
    }
}

#[tokio::test]
async fn compute_completion_requires_ordered_progress_and_exact_receipt_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let store = ToastyUserAppStore::open_exclusive(&dir.path().join("completion.db"))
        .await
        .unwrap();
    let app = store.ensure_identity("completionapp").await.unwrap();
    let pending = store
        .admit_compute_control(&request(&app, "stop", ComputeControlAction::Stop))
        .await
        .unwrap();
    let identity = compute_identity(&pending);
    let mut record = store
        .claim_compute_control(&identity, pending.revision)
        .await
        .unwrap();
    let mut premature = compute_progress(&record, ComputeControlStage::Completed);
    premature.state = ComputeControlState::Succeeded;
    assert!(store.advance_compute_control(&premature).await.is_err());
    let receipt = compute_receipt();
    record = store.bind_compute_lease(&identity, &receipt).await.unwrap();
    assert_eq!(
        store.bind_compute_lease(&identity, &receipt).await.unwrap(),
        record
    );
    let mut wrong = receipt.clone();
    if let UserAppOperationLeaseReceipt::Kubernetes { uid, .. } = &mut wrong {
        *uid = "foreignuid".into();
    }
    assert!(store.bind_compute_lease(&identity, &wrong).await.is_err());
    assert!(
        store
            .forget_compute_lease(&identity, &receipt)
            .await
            .is_err()
    );
    for stage in [ComputeControlStage::Stopping, ComputeControlStage::Stopped] {
        let progress = compute_progress(&record, stage);
        record = store.advance_compute_control(&progress).await.unwrap();
        assert!(
            store.advance_compute_control(&progress).await.is_err(),
            "stale CAS must fail"
        );
    }
    let mut finish = compute_progress(&record, ComputeControlStage::Completed);
    finish.state = ComputeControlState::Succeeded;
    let completed = store.advance_compute_control(&finish).await.unwrap();
    assert_eq!(completed.lease, Some(receipt.clone()));
    let status = store
        .read_compute_status(&app.app_id, &app.lifecycle_id, UserAppOperationScope::Dev)
        .await
        .unwrap();
    assert!(status.desired_stopped);
    assert_eq!(status.operation, Some(completed.clone()));
    assert_eq!(
        store
            .read_compute_status(&app.app_id, &app.lifecycle_id, UserAppOperationScope::Dev)
            .await
            .unwrap(),
        status,
        "readiness must not advance the intent or hide terminal results"
    );
    assert_eq!(
        store
            .read_compute_status(&app.app_id, &app.lifecycle_id, UserAppOperationScope::Prod)
            .await
            .unwrap(),
        UserAppComputeStatus::default()
    );
    assert!(matches!(
        store
            .read_compute_status(&app.app_id, "foreignlife", UserAppOperationScope::Dev)
            .await,
        Err(UserAppStoreError::LifecycleConflict)
    ));
    assert!(
        !serde_json::to_string(&completed)
            .unwrap()
            .contains("leasetoken")
    );
    // A new request can proceed after completion; old receipt cleanup must not alter it.
    let restart = store
        .admit_compute_control(&request(&app, "restart", ComputeControlAction::Restart))
        .await
        .unwrap();
    assert_eq!(
        store
            .read_compute_status(&app.app_id, &app.lifecycle_id, UserAppOperationScope::Dev)
            .await
            .unwrap()
            .operation,
        Some(restart.clone()),
        "the current head must replace the old result with the exact new operation"
    );
    assert!(store.forget_compute_lease(&identity, &wrong).await.is_err());
    store
        .forget_compute_lease(&identity, &receipt)
        .await
        .unwrap();
    store
        .forget_compute_lease(&identity, &receipt)
        .await
        .unwrap();
    assert_eq!(
        store
            .get_compute_control(&app.app_id, &restart.operation_id)
            .await
            .unwrap()
            .unwrap(),
        restart
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn compute_superseded_executor_cannot_commit_or_forget_runtime_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let store = ToastyUserAppStore::open_exclusive(&dir.path().join("superseded.db"))
        .await
        .unwrap();
    let app = store.ensure_identity("supersededapp").await.unwrap();
    let pending = store
        .admit_compute_control(&request(&app, "restart", ComputeControlAction::Restart))
        .await
        .unwrap();
    let identity = compute_identity(&pending);
    store
        .claim_compute_control(&identity, pending.revision)
        .await
        .unwrap();
    let record = store
        .bind_compute_lease(&identity, &compute_receipt())
        .await
        .unwrap();
    let stop = store
        .admit_compute_control(&request(&app, "stop", ComputeControlAction::Stop))
        .await
        .unwrap();
    assert!(
        store
            .advance_compute_control(&compute_progress(&record, ComputeControlStage::Stopping))
            .await
            .is_err()
    );
    assert!(
        store
            .forget_compute_lease(&identity, &compute_receipt())
            .await
            .is_err()
    );
    let stop_identity = compute_identity(&stop);
    store
        .claim_compute_control(&stop_identity, stop.revision)
        .await
        .unwrap();
    let stop = store
        .bind_compute_lease(&stop_identity, &compute_receipt())
        .await
        .unwrap();
    assert!(
        store
            .advance_compute_control(&compute_progress(&stop, ComputeControlStage::Stopping))
            .await
            .is_err(),
        "superseded is not drained"
    );
    assert_eq!(
        store
            .get_compute_control(&app.app_id, &record.operation_id)
            .await
            .unwrap()
            .unwrap()
            .lease,
        Some(compute_receipt())
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn compute_uncertain_write_cannot_be_downgraded_to_failure_or_reclaimed() {
    let dir = tempfile::tempdir().unwrap();
    let store = ToastyUserAppStore::open_exclusive(&dir.path().join("uncertain.db"))
        .await
        .unwrap();
    let app = store.ensure_identity("uncertainapp").await.unwrap();
    let pending = store
        .admit_compute_control(&request(&app, "stop", ComputeControlAction::Stop))
        .await
        .unwrap();
    let identity = compute_identity(&pending);
    store
        .claim_compute_control(&identity, pending.revision)
        .await
        .unwrap();
    let record = store
        .bind_compute_lease(&identity, &compute_receipt())
        .await
        .unwrap();
    let record = store
        .advance_compute_control(&compute_progress(&record, ComputeControlStage::Stopping))
        .await
        .unwrap();
    let mut failure = compute_progress(&record, ComputeControlStage::Stopping);
    failure.state = ComputeControlState::Failed;
    failure.error_code = Some("ERR_BACKEND_ERROR".into());
    failure.error_message = Some("Remote write response lost".into());
    assert!(store.advance_compute_control(&failure).await.is_err());
    failure.state = ComputeControlState::RecoveryRequired;
    let uncertain = store.advance_compute_control(&failure).await.unwrap();
    assert_eq!(uncertain.checkpoint, failure.checkpoint);
    assert_eq!(uncertain.error_message, failure.error_message);
    assert!(
        store
            .claim_compute_control(&identity, uncertain.revision)
            .await
            .is_err()
    );
    assert!(
        store
            .forget_compute_lease(&identity, &compute_receipt())
            .await
            .is_err()
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn compute_drain_recovery_uses_stage_and_explicit_outcome_preserving_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let store = ToastyUserAppStore::open_exclusive(&dir.path().join("drain-recovery.db"))
        .await
        .unwrap();
    for (app_id, diagnostic, unknown, submitted) in [
        ("cleanrecovery", false, false, false),
        ("diagnosticrecovery", true, false, false),
        ("unknownrecovery", false, true, false),
        ("submittedrecovery", false, false, true),
    ] {
        let app = store.ensure_identity(app_id).await.unwrap();
        let mut input = request(
            &app,
            &format!("restart{app_id}"),
            ComputeControlAction::Restart,
        );
        input.restart_image_roll = true;
        let pending = store.admit_compute_control(&input).await.unwrap();
        let identity = compute_identity(&pending);
        let mut claimed = store
            .claim_compute_control(&identity, pending.revision)
            .await
            .unwrap();
        if submitted {
            claimed = store
                .bind_compute_lease(&identity, &compute_receipt())
                .await
                .unwrap();
        }
        let mut failure = compute_progress(
            &claimed,
            if submitted {
                ComputeControlStage::Stopping
            } else {
                ComputeControlStage::DrainingPrevious
            },
        );
        failure.state = ComputeControlState::RecoveryRequired;
        failure.checkpoint = if diagnostic {
            // A diagnostic name alone says nothing about a submitted RPC.
            serde_json::json!({"restart_image_roll":true,"runtime_write":"old diagnostic","new_diagnostic":{"epoch":3}})
        } else if unknown {
            serde_json::json!({"restart_image_roll":true,"unknown_write":true})
        } else {
            claimed.checkpoint.clone()
        };
        failure.error_code = Some("ERR_BACKEND_ERROR".into());
        failure.error_message = Some("Drain interrupted".into());
        let uncertain = store.advance_compute_control(&failure).await.unwrap();
        let resumed = store
            .resume_released_compute_drain(&uncertain, uncertain.lease.as_ref())
            .await;
        if unknown || submitted {
            assert!(
                resumed.is_err(),
                "unknown outcome or submitted stage needs actual reconciliation"
            );
            assert_eq!(
                store
                    .get_compute_control(app_id, &pending.operation_id)
                    .await
                    .unwrap()
                    .unwrap(),
                uncertain
            );
        } else {
            let resumed = resumed.unwrap();
            assert_eq!(resumed.operation_id, pending.operation_id);
            assert_eq!(resumed.request_id, pending.request_id);
            assert_eq!(resumed.generation, pending.generation);
            assert_eq!(resumed.state, ComputeControlState::Pending);
            assert_eq!(resumed.checkpoint, uncertain.checkpoint);
        }
    }
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn compute_original_executor_drain_ack_releases_only_old_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let store = ToastyUserAppStore::open_exclusive(&dir.path().join("drain.db"))
        .await
        .unwrap();
    let app = store.ensure_identity("drainapp").await.unwrap();
    let restart = store
        .admit_compute_control(&request(&app, "restart", ComputeControlAction::Restart))
        .await
        .unwrap();
    let identity = compute_identity(&restart);
    store
        .claim_compute_control(&identity, restart.revision)
        .await
        .unwrap();
    let bound = store
        .bind_compute_lease(&identity, &compute_receipt())
        .await
        .unwrap();
    store
        .advance_compute_control(&compute_progress(&bound, ComputeControlStage::Stopping))
        .await
        .unwrap();
    let stop = store
        .admit_compute_control(&request(&app, "stop", ComputeControlAction::Stop))
        .await
        .unwrap();
    let old = store
        .get_compute_control(&app.app_id, &restart.operation_id)
        .await
        .unwrap()
        .unwrap();
    let mut ack = ComputeControlDrainAcknowledgement {
        identity: identity.clone(),
        expected_revision: old.revision,
        evidence: ComputeControlDrainEvidence::NoMutationSubmitted,
    };
    assert!(
        store.acknowledge_compute_drain(&ack).await.is_err(),
        "submitted write cannot claim no mutation"
    );
    ack.evidence = ComputeControlDrainEvidence::MutationCompleted {
        checkpoint: serde_json::json!({"fixture":"confirmed runtime response"}),
    };
    ack.identity.executor_id = "foreignworker".into();
    assert!(store.acknowledge_compute_drain(&ack).await.is_err());
    ack.identity = identity.clone();
    let drained = store.acknowledge_compute_drain(&ack).await.unwrap();
    assert_eq!(drained.state, ComputeControlState::Failed);
    assert_eq!(drained.lease, Some(compute_receipt()));
    let scan = store.scan_compute_controls(None, 10).await.unwrap();
    assert_eq!(scan.len(), 2);
    let scan_ids = scan
        .iter()
        .map(|record| record.operation_id.clone())
        .collect::<Vec<_>>();
    let mut sorted_ids = scan_ids.clone();
    sorted_ids.sort();
    assert_eq!(scan_ids, sorted_ids, "批量读取必须保持 operation_id 顺序");

    let first_page = store.scan_compute_controls(None, 1).await.unwrap();
    assert_eq!(first_page.len(), 1);
    let second_page = store
        .scan_compute_controls(Some(&first_page[0].operation_id), 1)
        .await
        .unwrap();
    assert_eq!(second_page.len(), 1);
    assert_ne!(
        first_page[0].operation_id, second_page[0].operation_id,
        "cursor 分页不得重复或跳过记录"
    );

    store
        .forget_compute_lease(&identity, &compute_receipt())
        .await
        .unwrap();
    let stop_identity = compute_identity(&stop);
    store
        .claim_compute_control(&stop_identity, stop.revision)
        .await
        .unwrap();
    let stop = store
        .bind_compute_lease(&stop_identity, &compute_receipt())
        .await
        .unwrap();
    store
        .advance_compute_control(&compute_progress(&stop, ComputeControlStage::Stopping))
        .await
        .unwrap();
    let scan = store.scan_compute_controls(None, 10).await.unwrap();
    assert_eq!(scan.len(), 1);
    assert_eq!(scan[0].operation_id, stop.operation_id);
    assert!(
        store
            .scan_compute_controls(Some(&stop.operation_id), 10)
            .await
            .unwrap()
            .is_empty()
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn public_repair_prefix_is_rejected_before_control_intent_changes() {
    let dir = tempfile::tempdir().unwrap();
    let store = ToastyUserAppStore::open_exclusive(&dir.path().join("publicrequest.db"))
        .await
        .unwrap();
    let app = store.ensure_identity("publicrequestapp").await.unwrap();
    for action in [ComputeControlAction::Stop, ComputeControlAction::Restart] {
        let mut input = request(&app, "manualrequest", action);
        input.request_id = "auto-repair-manual1".into();
        assert!(matches!(
            store.admit_compute_control(&input).await,
            Err(UserAppStoreError::InvalidOperation(_))
        ));
        assert!(
            store
                .get_compute_control(&app.app_id, &input.operation_id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            !store
                .compute_desired_stopped(&app.app_id, &app.lifecycle_id, UserAppOperationScope::Dev)
                .await
                .unwrap()
        );
    }
    let normal = request(&app, "normalstop", ComputeControlAction::Stop);
    assert_eq!(
        store.admit_compute_control(&normal).await.unwrap().state,
        ComputeControlState::Pending
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn stopped_restart_replacement_uid_requires_witness_and_single_cas_winner() {
    let dir = tempfile::tempdir().unwrap();
    let store = ToastyUserAppStore::open_exclusive(&dir.path().join("restartrestore.db"))
        .await
        .unwrap();
    for (index, (scope, kind, archive_kind)) in [
        (
            UserAppOperationScope::Prod,
            AppResourceKind::Deployment,
            AppResourceKind::Secret,
        ),
        (
            UserAppOperationScope::Prod,
            AppResourceKind::Container,
            AppResourceKind::File,
        ),
        (
            UserAppOperationScope::Dev,
            AppResourceKind::StatefulSet,
            AppResourceKind::Secret,
        ),
        (
            UserAppOperationScope::Dev,
            AppResourceKind::Container,
            AppResourceKind::File,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let app = store
            .ensure_identity(&format!("restorecase{index}"))
            .await
            .unwrap();
        let mut req = request(
            &app,
            &format!("restoreop{index}"),
            ComputeControlAction::Restart,
        );
        req.scope = scope;
        let pending = store.admit_compute_control(&req).await.unwrap();
        let identity = compute_identity(&pending);
        store
            .claim_compute_control(&identity, pending.revision)
            .await
            .unwrap();
        let mut receipt = compute_receipt();
        if let UserAppOperationLeaseReceipt::Kubernetes { service_type, .. } = &mut receipt {
            *service_type = if scope == UserAppOperationScope::Prod {
                ServiceType::Userapp
            } else {
                ServiceType::UserappBuilder
            };
        }
        let mut record = store.bind_compute_lease(&identity, &receipt).await.unwrap();
        let context = record.execution_context().unwrap();
        let resource = AppResourceIdentity {
            kind,
            name: "workload".into(),
            uid: "oldphysical".into(),
            resource_version: Some("1".into()),
        };
        let volume = AppResourceIdentity {
            kind: AppResourceKind::HostPath,
            name: "/workspace".into(),
            uid: "originalvolume".into(),
            resource_version: None,
        };
        let archive = AppResourceIdentity {
            kind: archive_kind,
            name: "archive".into(),
            uid: "archiveuid".into(),
            resource_version: None,
        };
        let old = UserAppMutationTarget {
            context: context.clone(),
            resource: resource.clone(),
        };
        let mut new = old.clone();
        new.resource.uid = "newphysical".into();
        let builder = BuilderControlTarget {
            builder_startup_mode: Default::default(),
            context,
            resource_binding: None,
            workload: Some(resource),
            pod: None,
            restart_image: Some("imagev2".into()),
            restart_runtime_workspace: (kind == AppResourceKind::StatefulSet)
                .then(|| paths::userapp_dev_workspace(&app.app_id)),
        };
        let mut new_builder = builder.clone();
        new_builder.workload.as_mut().unwrap().uid = "newphysical".into();
        let mut checkpoint = if scope == UserAppOperationScope::Prod {
            let mut value = serde_json::to_value(UserAppComputeStartTarget {
                target: old.clone(),
                compute_start_single_write: kind == AppResourceKind::Deployment,
                volumes: vec![volume.clone()],
                restart_image: Some("imagev2".into()),
                resources: None,
            })
            .unwrap();
            if kind == AppResourceKind::Deployment {
                value["app_restart_template"] = serde_json::to_value(AppRestartTemplate {
                    source: old,
                    archive: archive.clone(),
                    volumes: vec![volume.clone()],
                })
                .unwrap();
            }
            value
        } else {
            let mut value = serde_json::to_value(&builder).unwrap();
            if kind == AppResourceKind::StatefulSet {
                value["builder_compute_single_write"] = serde_json::json!(true);
                value["builder_volumes"] = serde_json::json!([volume.clone()]);
            }
            value["builder_restart_template"] = serde_json::to_value(BuilderRestartTemplate {
                source: builder.clone(),
                archive,
                volumes: vec![volume],
            })
            .unwrap();
            value
        };
        for stage in [ComputeControlStage::Stopping, ComputeControlStage::Stopped] {
            let mut progress = compute_progress(&record, stage);
            progress.checkpoint = checkpoint.clone();
            record = store.advance_compute_control(&progress).await.unwrap();
            if scope == UserAppOperationScope::Dev && kind == AppResourceKind::StatefulSet {
                let persisted = store
                    .get_compute_control(&app.app_id, &record.operation_id)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    persisted.checkpoint["restart_runtime_workspace"],
                    paths::userapp_dev_workspace(&app.app_id)
                );
            }
        }
        let mut missing = record.clone();
        if scope == UserAppOperationScope::Prod {
            checkpoint
                .as_object_mut()
                .unwrap()
                .remove("app_restart_template");
            checkpoint["volumes"] = serde_json::json!([]);
        } else {
            checkpoint
                .as_object_mut()
                .unwrap()
                .remove("builder_restart_template");
        }
        missing.checkpoint = checkpoint;
        if scope == UserAppOperationScope::Prod {
            assert!(
                store
                    .resume_compute_restart_start(&missing, &new)
                    .await
                    .is_err()
            );
            let claimed = store
                .resume_compute_restart_start(&record, &new)
                .await
                .unwrap();
            assert_eq!(claimed.checkpoint["resource"]["uid"], "newphysical");
            assert!(
                store
                    .resume_compute_restart_start(&record, &new)
                    .await
                    .is_err()
            );
        } else {
            if kind == AppResourceKind::StatefulSet {
                let mut changed_intent = new_builder.clone();
                changed_intent.restart_runtime_workspace = None;
                assert!(
                    store
                        .resume_builder_restart_start(&record, &changed_intent)
                        .await
                        .is_err(),
                    "recovery cannot drop frozen directory intent"
                );
                let mut late = compute_progress(&record, ComputeControlStage::Starting);
                late.checkpoint = serde_json::to_value(&changed_intent).unwrap();
                assert!(
                    store.advance_compute_control(&late).await.is_err(),
                    "normal progress cannot drop frozen directory intent"
                );
            }
            let mut changed_image = new_builder.clone();
            changed_image.restart_image = Some("later-platform-version".into());
            assert!(
                store
                    .resume_builder_restart_start(&record, &changed_image)
                    .await
                    .is_err(),
                "recovery cannot switch frozen image"
            );
            assert!(
                store
                    .resume_builder_restart_start(&missing, &new_builder)
                    .await
                    .is_err()
            );
            let claimed = store
                .resume_builder_restart_start(&record, &new_builder)
                .await
                .unwrap();
            assert_eq!(claimed.checkpoint["workload"]["uid"], "newphysical");
            assert_eq!(
                claimed.checkpoint["restart_runtime_workspace"],
                record.checkpoint["restart_runtime_workspace"]
            );
            assert_eq!(
                claimed.checkpoint["builder_restart_template"],
                record.checkpoint["builder_restart_template"]
            );
            assert!(
                store
                    .resume_builder_restart_start(&record, &new_builder)
                    .await
                    .is_err()
            );
            if kind == AppResourceKind::StatefulSet {
                let mut interrupted = compute_progress(&claimed, ComputeControlStage::Starting);
                interrupted.state = ComputeControlState::RecoveryRequired;
                interrupted.checkpoint = claimed.checkpoint.clone();
                interrupted.error_code = Some("ERR_BACKEND_ERROR".into());
                interrupted.error_message = Some("startup write response lost".into());
                let interrupted = store.advance_compute_control(&interrupted).await.unwrap();
                let continued = store
                    .resume_builder_restart_start(&interrupted, &new_builder)
                    .await
                    .unwrap();
                assert_eq!(continued.operation_id, record.operation_id);
                assert_eq!(
                    continued.checkpoint["restart_runtime_workspace"],
                    record.checkpoint["restart_runtime_workspace"]
                );
                assert_eq!(
                    continued.checkpoint["builder_restart_template"],
                    record.checkpoint["builder_restart_template"]
                );
            }
        }
    }
    store.shutdown().await.unwrap();
}

#[path = "compute_restart_absence_tests.rs"]
mod absence;

#[path = "compute_restart_witness_tests.rs"]
mod restart_witness;

#[path = "compute_stop_observation_tests.rs"]
mod stop_observation;

/// Runs the same CAS protocol on Turso and two independent PG connections.
async fn early_handoff_contract(
    first: &dyn UserAppLifecycleStore,
    second: &dyn UserAppLifecycleStore,
) {
    for (scope, bound) in [
        (UserAppOperationScope::Dev, false),
        (UserAppOperationScope::Prod, true),
    ] {
        let app = first
            .ensure_identity(&format!("handoff{}", uuid::Uuid::new_v4().simple()))
            .await
            .unwrap();
        let mut input = request(
            &app,
            &format!("stop{}", uuid::Uuid::new_v4().simple()),
            ComputeControlAction::Stop,
        );
        input.scope = scope;
        input.restart_image_roll = true;
        let pending = first.admit_compute_control(&input).await.unwrap();
        let mut sibling_request = request(
            &app,
            &format!("sibling{}", uuid::Uuid::new_v4().simple()),
            ComputeControlAction::Stop,
        );
        sibling_request.scope = if scope == UserAppOperationScope::Dev {
            UserAppOperationScope::Prod
        } else {
            UserAppOperationScope::Dev
        };
        let sibling = first.admit_compute_control(&sibling_request).await.unwrap();
        let old = compute_identity(&pending);
        let mut snapshot = first
            .claim_compute_control(&old, pending.revision)
            .await
            .unwrap();
        let receipt = UserAppOperationLeaseReceipt::Docker {
            service_type: compute_lease_family(scope).unwrap(),
            device: 1,
            inode: 42,
            token: old.executor_id.clone(),
        };
        if bound {
            snapshot = first.bind_compute_lease(&old, &receipt).await.unwrap();
        }
        let (a, b) = tokio::join!(
            first.reserve_compute_drain_recovery(&snapshot),
            second.reserve_compute_drain_recovery(&snapshot)
        );
        let reserved = match (a, b) {
            (Ok(record), Err(UserAppStoreError::VersionConflict))
            | (Err(UserAppStoreError::VersionConflict), Ok(record)) => record,
            pair => panic!("exactly one recovery wins: {pair:?}"),
        };
        assert!(first.bind_compute_lease(&old, &receipt).await.is_err());
        assert!(
            first
                .advance_compute_control(&compute_progress(
                    &snapshot,
                    ComputeControlStage::Stopping
                ))
                .await
                .is_err()
        );
        assert!(first.check_compute_executor(&old).await.is_err());
        // Captured after a lost acquisition response, or previously bound.
        let captured = if bound {
            reserved
        } else {
            first
                .capture_compute_drain_lease(
                    &reserved,
                    &receipt,
                    &reserved.execution_context().unwrap(),
                )
                .await
                .unwrap()
        };
        assert!(
            first
                .resume_released_compute_drain(&captured, None)
                .await
                .is_err()
        );
        let resumed = first
            .resume_released_compute_drain(&captured, Some(&receipt))
            .await
            .unwrap();
        assert_eq!(resumed.operation_id, pending.operation_id);
        assert_eq!(resumed.generation, pending.generation);
        assert_eq!(resumed.lifecycle_id, pending.lifecycle_id);
        assert_eq!(resumed.checkpoint, pending.checkpoint);
        assert_eq!(resumed.request_id, pending.request_id);
        assert_eq!(resumed.request_fingerprint, pending.request_fingerprint);
        assert!(resumed.executor_id.is_none() && resumed.lease.is_none());
        assert!(
            second
                .resume_released_compute_drain(&captured, Some(&receipt))
                .await
                .is_err()
        );
        let mut next = old.clone();
        next.executor_id = "newexecutor".into();
        let mut competing = next.clone();
        competing.executor_id = "competingexecutor".into();
        let (a, b) = tokio::join!(
            first.claim_compute_control(&next, resumed.revision),
            second.claim_compute_control(&competing, resumed.revision)
        );
        let mut record = match (a, b) {
            (Ok(record), Err(UserAppStoreError::VersionConflict)) => record,
            (Err(UserAppStoreError::VersionConflict), Ok(record)) => {
                next = competing;
                record
            }
            pair => panic!("exactly one executor wins: {pair:?}"),
        };
        assert_eq!(
            record.executor_id.as_deref(),
            Some(next.executor_id.as_str())
        );
        assert!(first.bind_compute_lease(&old, &receipt).await.is_err());
        let mut replacement = receipt.clone();
        if let UserAppOperationLeaseReceipt::Docker { token, .. } = &mut replacement {
            token.clone_from(&next.executor_id);
        }
        record = first.bind_compute_lease(&next, &replacement).await.unwrap();
        assert!(first.forget_compute_lease(&old, &receipt).await.is_err());
        for stage in [
            ComputeControlStage::Stopping,
            ComputeControlStage::Stopped,
            ComputeControlStage::Completed,
        ] {
            let mut progress = compute_progress(&record, stage);
            progress.identity = next.clone();
            if stage == ComputeControlStage::Completed {
                progress.state = ComputeControlState::Succeeded;
            }
            record = first.advance_compute_control(&progress).await.unwrap();
        }
        assert_eq!(record.state, ComputeControlState::Succeeded);
        first
            .forget_compute_lease(&next, &replacement)
            .await
            .unwrap();
        first
            .check_compute_access(&app.app_id, scope, true)
            .await
            .unwrap();
        assert_eq!(
            first
                .get_compute_control(&app.app_id, &sibling.operation_id)
                .await
                .unwrap(),
            Some(sibling),
            "other scope remains unchanged"
        );
        let mut again = request(
            &app,
            &format!("restart{}", uuid::Uuid::new_v4().simple()),
            ComputeControlAction::Restart,
        );
        again.scope = scope;
        first
            .admit_compute_control(&again)
            .await
            .expect("explicit restart after Stop recovers");
    }
}

#[tokio::test]
async fn early_compute_handoff_fences_old_executor_and_preserves_operation() {
    let dir = tempfile::tempdir().unwrap();
    let store = ToastyUserAppStore::open_exclusive(&dir.path().join("handoff.db"))
        .await
        .unwrap();
    early_handoff_contract(&store, &store).await;
    // A writer reaching Stopping wins over early recovery, which must not rewind.
    let app = store.ensure_identity("stagewinner").await.unwrap();
    let pending = store
        .admit_compute_control(&request(&app, "stagecontrol", ComputeControlAction::Stop))
        .await
        .unwrap();
    let identity = compute_identity(&pending);
    store
        .claim_compute_control(&identity, pending.revision)
        .await
        .unwrap();
    let before = store
        .bind_compute_lease(&identity, &compute_receipt())
        .await
        .unwrap();
    let stopping = store
        .advance_compute_control(&compute_progress(&before, ComputeControlStage::Stopping))
        .await
        .unwrap();
    assert!(store.reserve_compute_drain_recovery(&before).await.is_err());
    assert!(
        store
            .reserve_compute_drain_recovery(&stopping)
            .await
            .is_err()
    );
    assert_eq!(
        store
            .get_compute_control(&app.app_id, &stopping.operation_id)
            .await
            .unwrap(),
        Some(stopping)
    );
    store.shutdown().await.unwrap();
}

#[cfg(feature = "pg")]
#[tokio::test]
#[ignore = "requires explicit disposable PostgreSQL database"]
async fn early_compute_handoff_pg_independent_connections() {
    let config = crate::config::PostgresConfig {
        url: Some(std::env::var("RCODER_USERAPP_PG_TEST_DSN").expect("disposable PG required")),
        max_connections: Some(1),
        min_connections: Some(1),
        statement_timeout_secs: Some(5),
        ..Default::default()
    };
    let first = ToastyUserAppStore::connect(&config).await.unwrap();
    let second = ToastyUserAppStore::connect(&config).await.unwrap();
    early_handoff_contract(&first, &second).await;
    first.shutdown().await.unwrap();
    second.shutdown().await.unwrap();
}

#[path = "compute_lifecycle_tests.rs"]
mod lifecycle;
