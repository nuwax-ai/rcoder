use super::*;
use shared_types::{
    UserAppAdmission, UserAppAdmissionOutcome as Outcome, UserAppLifecycleState,
    UserAppLifecycleStore, UserAppOperationKind as Kind, UserAppOperationProgress,
    UserAppOperationRecord, UserAppOperationState as State, UserAppStoreError as Error,
};

fn request(id: &str, kind: Kind) -> UserAppAdmission {
    UserAppAdmission {
        runtime_policy_on_success: None,
        command: None,
        metadata: None,
        app_id: "contract-app".into(),
        lifecycle_id: None,
        operation_id: id.into(),
        request_id: Some(id.into()),
        request_fingerprint: "a".repeat(64),
        kind,
    }
}
fn operation(outcome: Outcome) -> UserAppOperationRecord {
    match outcome {
        Outcome::Accepted(op) | Outcome::Existing(op) => op,
    }
}
fn progress(op: &UserAppOperationRecord, state: State) -> UserAppOperationProgress {
    UserAppOperationProgress {
        app_id: op.app_id.clone(),
        operation_id: op.operation_id.clone(),
        lifecycle_id: op.lifecycle_id.clone(),
        expected_revision: op.revision,
        executor_id: "worker-A".into(),
        state,
        step: "verified".into(),
        checkpoint: serde_json::json!({"uid":"physical-A"}),
        error_code: None,
        error_message: None,
    }
}
async fn database() -> (tempfile::TempDir, TursoUserAppStore) {
    let directory = tempfile::tempdir().unwrap();
    let path = std::path::absolute(directory.path().join("userapp.turso.db")).unwrap();
    let store = TursoUserAppStore::open_exclusive(&path).await.unwrap();
    (directory, store)
}

async fn interrupted_deletion_recovery_contract(
    first: &dyn UserAppLifecycleStore,
    second: &dyn UserAppLifecycleStore,
) {
    for kind in [
        Kind::DeleteCompute,
        Kind::PurgeResources,
        Kind::DeleteApplication,
    ] {
        let mut admission = request(&uuid::Uuid::new_v4().to_string(), kind);
        admission.app_id = format!("deletion-recovery-{}", uuid::Uuid::new_v4().simple());
        let pending = operation(first.admit(&admission).await.unwrap());
        let mut claimed = progress(&pending, State::Running);
        claimed.step = "claimed".into();
        claimed.checkpoint = serde_json::Value::Null;
        let running = first.advance(&claimed).await.unwrap();
        let context = shared_types::UserAppExecutionContext {
            app_id: running.app_id.clone(),
            lifecycle_id: running.lifecycle_id.clone(),
            operation_id: running.operation_id.clone(),
            executor_id: "worker-A".into(),
            request_fingerprint: running.request_fingerprint.clone(),
        };
        let lease = shared_types::UserAppOperationLeaseReceipt::Docker {
            service_type: shared_types::ServiceType::Userapp,
            device: 1,
            inode: 42,
            token: "original-deletion-lease".into(),
        };
        first.bind_operation_lease(&context, &lease).await.unwrap();
        let checkpoint = shared_types::UserAppDeletionCheckpoint {
            schema_version: 1,
            stage: shared_types::UserAppDeletionStage::Captured,
            context: context.clone(),
            kind,
            production: shared_types::AppDeletionSnapshot {
                app_id: running.app_id.clone(),
                operation_id: "captured-production".into(),
                resources: vec![],
                directories: None,
            },
            development: (kind != Kind::DeleteCompute).then(|| {
                shared_types::UserappDevDeletionReceipt {
                    runtime: shared_types::BuilderDeletionSnapshot {
                        app_id: running.app_id.clone(),
                        operation_id: "captured-development".into(),
                        resources: vec![],
                        docker_bind_cleanup: false,
                        resource_binding: None,
                    },
                    registry: None,
                    lease: None,
                    collaborators: vec![],
                    directories: None,
                }
            }),
            resume: None,
        };
        let mut captured = progress(&running, State::Running);
        captured.step = "deleting_resources".into();
        captured.checkpoint = serde_json::to_value(&checkpoint).unwrap();
        let captured = first.advance(&captured).await.unwrap();
        first.check_business_execution(&context).await.unwrap();
        let (a, b) = tokio::join!(
            first.reserve_interrupted_deletion(&captured),
            second.reserve_interrupted_deletion(&captured)
        );
        assert_eq!(
            usize::from(a.is_ok()) + usize::from(b.is_ok()),
            1,
            "only one recovery may revoke this exact execution snapshot"
        );
        let reserved = a.or(b).unwrap();
        assert_eq!(reserved.state, State::RecoveryRequired);
        assert_eq!(reserved.checkpoint, captured.checkpoint);
        assert_eq!(reserved.executor_id, captured.executor_id);
        assert_eq!(reserved.operation_id, captured.operation_id);
        assert_eq!(reserved.revision, captured.revision + 1);
        // A fenced operation is returned untouched on reinspection: no
        // revision bump or row rewrite while the scanner keeps observing.
        let reinforced = first.reserve_interrupted_deletion(&reserved).await.unwrap();
        assert_eq!(reinforced, reserved);
        assert!(
            first.check_business_execution(&context).await.is_err(),
            "old executor cannot submit the next deletion stage"
        );
        let mut late_stage = progress(&captured, State::Running);
        let mut next_checkpoint = checkpoint.clone();
        next_checkpoint.stage = shared_types::UserAppDeletionStage::ComputeRemoved;
        late_stage.checkpoint = serde_json::to_value(next_checkpoint).unwrap();
        assert!(
            first.advance(&late_stage).await.is_err(),
            "a normally legal next stage is rejected after the original executor is revoked"
        );
        assert!(
            first
                .advance(&progress(&captured, State::Succeeded))
                .await
                .is_err()
        );
        assert!(first.bind_operation_lease(&context, &lease).await.is_err());
        let binding = first
            .get_operation_lease(&reserved.app_id, &reserved.operation_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(binding.context, context);
        assert_eq!(binding.receipt, lease);
        let mut next = request(&uuid::Uuid::new_v4().to_string(), Kind::Restart);
        next.app_id = reserved.app_id.clone();
        next.lifecycle_id = Some(reserved.lifecycle_id.clone());
        assert!(
            first.admit(&next).await.is_err(),
            "inspection does not release the slot"
        );
        let evidence = serde_json::json!({
            "execution_quiescent": true,
            "context": context,
            "captured_checkpoint": reserved.checkpoint,
            "production_remaining": [],
            "development_remaining": [],
        });
        let mut unknown = evidence.clone();
        unknown["execution_quiescent"] = serde_json::json!(false);
        assert!(
            first
                .finalize_interrupted_deletion(&reserved, &unknown)
                .await
                .is_err()
        );
        let mut foreign = evidence.clone();
        foreign["context"]["executor_id"] = serde_json::json!("foreign-worker");
        assert!(
            first
                .finalize_interrupted_deletion(&reserved, &foreign)
                .await
                .is_err()
        );
        if kind == Kind::DeleteApplication {
            assert!(
                first
                    .finalize_interrupted_deletion(&reserved, &evidence)
                    .await
                    .is_err()
            );
            let app = first
                .get_application(&reserved.app_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(app.state, UserAppLifecycleState::Deleting);
            assert_eq!(
                app.active_operations.application.as_deref(),
                Some(reserved.operation_id.as_str())
            );
        } else {
            let (a, b) = tokio::join!(
                first.finalize_interrupted_deletion(&reserved, &evidence),
                second.finalize_interrupted_deletion(&reserved, &evidence)
            );
            assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
            let failed = a.or(b).unwrap();
            assert_eq!(
                failed.state,
                State::Failed,
                "quiescent execution must not manufacture purge success"
            );
            assert_eq!(failed.checkpoint["stage"], captured.checkpoint["stage"]);
            assert_eq!(failed.checkpoint["fence_released_evidence"], evidence);
            assert!(!shared_types::userapp_operation_has_final_evidence(&failed));
            first.forget_operation_lease(&binding).await.unwrap();
            let successor = operation(first.admit(&next).await.unwrap());
            assert_eq!(successor.lifecycle_id, failed.lifecycle_id);
            assert!(
                first
                    .advance(&progress(&captured, State::Succeeded))
                    .await
                    .is_err(),
                "old callbacks cannot clear the successor's slot"
            );
            assert_eq!(
                first
                    .get_application(&failed.app_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .active_operations
                    .prod
                    .as_deref(),
                Some(successor.operation_id.as_str())
            );
        }
    }
}

#[tokio::test]
async fn turso_interrupted_deletion_revokes_only_original_snapshot_and_preserves_tombstone() {
    let (_directory, store) = database().await;
    interrupted_deletion_recovery_contract(&store, &store).await;
}

/// 陈旧 Running EnsureBuilder 专用收束（窄门 + 快照 CAS + slot 原子释放）。
/// 覆盖：正常收束、终态与证据留痕、slot 释放、重复/过期快照拒绝、
/// 非 EnsureBuilder 与 RecoveryRequired 拒绝、后继 slot 不受影响。
async fn stale_running_builder_settlement_contract(store: &dyn UserAppLifecycleStore) {
    let app_id = format!("stale-running-{}", uuid::Uuid::new_v4().simple());
    let mut admission = request(&uuid::Uuid::new_v4().to_string(), Kind::EnsureBuilder);
    admission.app_id = app_id.clone();
    let pending = operation(store.admit(&admission).await.unwrap());
    let mut claim = progress(&pending, State::Running);
    claim.step = "claimed".into();
    claim.checkpoint = serde_json::Value::Null;
    let running = store.advance(&claim).await.unwrap();
    assert_eq!(running.state, State::Running);
    let evidence = serde_json::json!({
        "kind": "stale_running_authority_lost",
        "authority": {"state": "expired_original", "holder": "worker-A:op"},
        "builder": {"state": "live"},
    });
    let settled = store
        .settle_stale_running_builder(&running, &evidence, "original authority expired")
        .await
        .unwrap();
    assert_eq!(settled.state, State::Failed, "never manufacture success");
    assert_eq!(settled.step, "claimed", "original step is preserved");
    assert_eq!(settled.executor_id.as_deref(), Some("worker-A"));
    assert_eq!(
        settled.checkpoint["fence_released_evidence"], evidence,
        "observation evidence is retained for audit"
    );
    assert!(
        settled
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("stale running released"))
    );
    // 终态 + slot 释放：新同 scope 受理 Accepted；旧回调不能翻动。
    let retry = request(&uuid::Uuid::new_v4().to_string(), Kind::EnsureBuilder);
    let mut retry = retry;
    retry.app_id = app_id.clone();
    retry.lifecycle_id = Some(settled.lifecycle_id.clone());
    let successor = operation(store.admit(&retry).await.unwrap());
    assert!(
        store
            .advance(&progress(&settled, State::Failed))
            .await
            .is_err(),
        "settled snapshot cannot be advanced anymore"
    );
    assert_eq!(
        store
            .get_application(&app_id)
            .await
            .unwrap()
            .unwrap()
            .active_operations
            .dev
            .as_deref(),
        Some(successor.operation_id.as_str()),
        "settlement frees the original slot and the successor owns it"
    );
    assert!(
        store
            .settle_stale_running_builder(&running, &evidence, "double settle")
            .await
            .is_err(),
        "a stale snapshot must never settle twice"
    );
    // Even EnsureBuilder must remain in an unresolved creation stage.
    // A later Running readiness checkpoint belongs to its completion protocol.
    let mut later = progress(&successor, State::Running);
    later.step = "builder_ready_confirmed".into();
    later.checkpoint = serde_json::json!({"ready":true});
    let later = store.advance(&later).await.unwrap();
    assert!(
        store
            .settle_stale_running_builder(&later, &evidence, "wrong stage")
            .await
            .is_err()
    );
    assert_eq!(
        store
            .get_operation(&app_id, &later.operation_id)
            .await
            .unwrap()
            .unwrap(),
        later
    );
    // 非 EnsureBuilder 的 Running 不开放给本动作（窄门）。
    let other_app = format!("stale-running-other-{}", uuid::Uuid::new_v4().simple());
    let input = shared_types::UserAppExecutionInput::new("{}".into());
    let mut control = request(&uuid::Uuid::new_v4().to_string(), Kind::StartDeployment);
    control.app_id = other_app.clone();
    control.command = Some(shared_types::UserAppControlCommand::Deploy {
        restart: false,
        input_digest: input.digest(),
        serving_recovery: false,
    });
    let control_running = {
        let pending = operation(
            store
                .admit_with_input(&control, Some(&input))
                .await
                .unwrap(),
        );
        let mut claim = progress(&pending, State::Running);
        claim.step = "claimed".into();
        store.advance(&claim).await.unwrap()
    };
    assert!(
        store
            .settle_stale_running_builder(&control_running, &evidence, "narrow gate")
            .await
            .is_err(),
        "generic Running operations are not exposed to scanner settlement"
    );
    // RecoveryRequired EnsureBuilder 属围栏收束域，本动作拒绝。
    let fenced_app = format!("stale-running-fenced-{}", uuid::Uuid::new_v4().simple());
    let mut fenced = request(&uuid::Uuid::new_v4().to_string(), Kind::EnsureBuilder);
    fenced.app_id = fenced_app.clone();
    let fenced_record = {
        let pending = operation(store.admit(&fenced).await.unwrap());
        let mut claim = progress(&pending, State::Running);
        claim.step = "claimed".into();
        let running = store.advance(&claim).await.unwrap();
        let mut fence = progress(&running, State::RecoveryRequired);
        fence.step = "creation_confirmation_timed_out".into();
        store.advance(&fence).await.unwrap()
    };
    assert!(
        store
            .settle_stale_running_builder(&fenced_record, &evidence, "fence domain")
            .await
            .is_err(),
        "RecoveryRequired records belong to the fence settler"
    );
    assert_eq!(
        store
            .get_operation(&fenced_app, &fenced_record.operation_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        State::RecoveryRequired
    );
    // `creation_storage_captured` 只在 checkpoint 携带属于本操作的
    // retained_storage 时进入收束域（生产 app 54 形态）；伪造的存储身份拒绝。
    let storage_checkpoint = |app: &str, lifecycle: &str| {
        serde_json::json!({"retained_storage": {
            "app_id": app,
            "scope": "Dev",
            "lifecycle_id": lifecycle,
            "volumes": [shared_types::AppResourceIdentity {
                kind: shared_types::AppResourceKind::PersistentVolumeClaim,
                name: format!("rcoder-app-builder-{app}-workspace"),
                uid: "retained-pvc-uid".into(),
                resource_version: None,
            }],
            "services": [],
        }})
    };
    let running_storage_captured = |app: &str, lifecycle: &str, checkpoint: serde_json::Value| {
        let app = app.to_owned();
        let lifecycle = lifecycle.to_owned();
        async move {
            let mut admission = request(&uuid::Uuid::new_v4().to_string(), Kind::EnsureBuilder);
            admission.app_id = app;
            admission.lifecycle_id = Some(lifecycle);
            let pending = operation(store.admit(&admission).await.unwrap());
            let mut claim = progress(&pending, State::Running);
            claim.step = "creation_storage_captured".into();
            claim.checkpoint = checkpoint;
            store.advance(&claim).await.unwrap()
        }
    };
    let forged_app = format!("stale-storage-forged-{}", uuid::Uuid::new_v4().simple());
    let forged_lifecycle = store.ensure_identity(&forged_app).await.unwrap();
    let forged = running_storage_captured(
        &forged_app,
        &forged_lifecycle.lifecycle_id,
        storage_checkpoint("another-app", &forged_lifecycle.lifecycle_id),
    )
    .await;
    assert!(
        store
            .settle_stale_running_builder(&forged, &evidence, "forged storage identity")
            .await
            .is_err(),
        "retained storage for another operation must not settle"
    );
    assert_eq!(
        store
            .get_operation(&forged_app, &forged.operation_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        State::Running
    );
    let captured_app = format!("stale-storage-{}", uuid::Uuid::new_v4().simple());
    let captured_lifecycle = store.ensure_identity(&captured_app).await.unwrap();
    let genuine = running_storage_captured(
        &captured_app,
        &captured_lifecycle.lifecycle_id,
        storage_checkpoint(&captured_app, &captured_lifecycle.lifecycle_id),
    )
    .await;
    let settled_captured = store
        .settle_stale_running_builder(&genuine, &evidence, "captured storage orphan")
        .await
        .unwrap();
    assert_eq!(settled_captured.state, State::Failed);
    assert_eq!(settled_captured.step, "creation_storage_captured");
    assert_eq!(
        settled_captured.checkpoint["fence_released_evidence"], evidence,
        "observation evidence is retained for audit"
    );
    // 运行时确认取消时，带捕获存储的记录同样可以收束，并保留存储历史
    // （独立评审 P1，2026-12-02）。
    let cancel_app = format!("stale-cancel-{}", uuid::Uuid::new_v4().simple());
    let cancel_lifecycle = store.ensure_identity(&cancel_app).await.unwrap();
    let cancellable = running_storage_captured(
        &cancel_app,
        &cancel_lifecycle.lifecycle_id,
        storage_checkpoint(&cancel_app, &cancel_lifecycle.lifecycle_id),
    )
    .await;
    let cancelled = store
        .finalize_builder_creation_cancellation(&cancellable)
        .await
        .unwrap();
    assert_eq!(cancelled.state, State::Failed);
    assert_eq!(cancelled.step, "creation_result");
    assert_eq!(cancelled.checkpoint["creation_cancelled"], true);
    assert!(
        cancelled.checkpoint.get("retained_storage").is_some(),
        "captured storage is kept as history: {}",
        cancelled.checkpoint
    );
    // 旧阶段不因本修复放宽：claimed 携带捕获存储时取消仍被拒绝。
    let narrow_app = format!("stale-narrow-{}", uuid::Uuid::new_v4().simple());
    let narrow_lifecycle = store.ensure_identity(&narrow_app).await.unwrap();
    let mut narrow_admission = request(&uuid::Uuid::new_v4().to_string(), Kind::EnsureBuilder);
    narrow_admission.app_id = narrow_app.clone();
    narrow_admission.lifecycle_id = Some(narrow_lifecycle.lifecycle_id.clone());
    let narrow_pending = operation(store.admit(&narrow_admission).await.unwrap());
    let mut narrow_claim = progress(&narrow_pending, State::Running);
    narrow_claim.step = "claimed".into();
    narrow_claim.checkpoint = storage_checkpoint(&narrow_app, &narrow_lifecycle.lifecycle_id);
    let narrow = store.advance(&narrow_claim).await.unwrap();
    assert!(
        store
            .finalize_builder_creation_cancellation(&narrow)
            .await
            .is_err(),
        "captured storage alone does not widen older creation stages"
    );
    // 明确拒绝（rejection Some）同样允许经校验的超时 checkpoint，并保留历史。
    let run_to_timeout = |app: String, lifecycle: String| {
        let checkpoint = storage_checkpoint(&app, &lifecycle);
        async move {
            let mut admission = request(&uuid::Uuid::new_v4().to_string(), Kind::EnsureBuilder);
            admission.app_id = app;
            admission.lifecycle_id = Some(lifecycle);
            let pending = operation(store.admit(&admission).await.unwrap());
            let mut claim = progress(&pending, State::Running);
            claim.step = "claimed".into();
            let running = store.advance(&claim).await.unwrap();
            let mut timeout = progress(&running, State::RecoveryRequired);
            timeout.step = "creation_confirmation_timed_out".into();
            timeout.checkpoint = checkpoint;
            store.advance(&timeout).await.unwrap()
        }
    };
    let reject_app = format!("stale-reject-{}", uuid::Uuid::new_v4().simple());
    let reject_lifecycle = store.ensure_identity(&reject_app).await.unwrap();
    let timed_out = run_to_timeout(reject_app.clone(), reject_lifecycle.lifecycle_id.clone()).await;
    let rejection =
        shared_types::RuntimeRequestRejection::from_status(409, "rejected".into()).unwrap();
    let rejected = store
        .finalize_builder_creation_rejection(&timed_out, &rejection)
        .await
        .unwrap();
    assert_eq!(rejected.state, State::Failed);
    assert_eq!(rejected.step, "creation_result");
    assert!(
        rejected.checkpoint.get("retained_storage").is_some(),
        "captured storage is kept as history: {}",
        rejected.checkpoint
    );
    // 恢复绑定必须在同一事务核实后继撤权：没有后继控制时拒绝且不落绑定。
    let bind_app = format!("stale-rebind-{}", uuid::Uuid::new_v4().simple());
    let bind_lifecycle = store.ensure_identity(&bind_app).await.unwrap();
    let bind_op = running_storage_captured(
        &bind_app,
        &bind_lifecycle.lifecycle_id,
        storage_checkpoint(&bind_app, &bind_lifecycle.lifecycle_id),
    )
    .await;
    let receipt = shared_types::UserAppOperationLeaseReceipt::Docker {
        service_type: shared_types::ServiceType::UserappBuilder,
        device: 7,
        inode: 7,
        token: "recovery-executor".into(),
    };
    assert!(
        store
            .bind_recovery_operation_lease(&bind_op, &receipt)
            .await
            .is_err(),
        "recovery binding without a successor interruption must be refused"
    );
    assert!(
        store
            .get_operation_lease(&bind_app, &bind_op.operation_id)
            .await
            .unwrap()
            .is_none(),
        "refused binding leaves no row"
    );
    let _successor = store
        .admit_compute_control(&shared_types::ComputeControlRequest {
            app_id: bind_app.clone(),
            lifecycle_id: bind_lifecycle.lifecycle_id.clone(),
            scope: shared_types::UserAppOperationScope::Dev,
            operation_id: format!("rebind-successor-{}", uuid::Uuid::new_v4().simple()),
            request_id: "rebind-successor-request".into(),
            request_fingerprint: "12".repeat(32),
            action: shared_types::ComputeControlAction::Restart,
            restart_image_roll: true,
            builder_startup_mode: Default::default(),
        })
        .await
        .unwrap();
    store
        .bind_recovery_operation_lease(&bind_op, &receipt)
        .await
        .unwrap();
    let bound = store
        .get_operation_lease(&bind_app, &bind_op.operation_id)
        .await
        .unwrap()
        .expect("recovery binding");
    assert_eq!(bound.receipt, receipt);
    // 恢复绑定复用完整恢复谓词：不满足的创建阶段（带 creation_abort 的
    // creation_result）即使有后继中断也不落绑定（独立评审建议）。
    let narrow_bind_app = format!("stale-rebind-narrow-{}", uuid::Uuid::new_v4().simple());
    let narrow_bind_lifecycle = store.ensure_identity(&narrow_bind_app).await.unwrap();
    let narrow_bind_op = running_storage_captured(
        &narrow_bind_app,
        &narrow_bind_lifecycle.lifecycle_id,
        storage_checkpoint(&narrow_bind_app, &narrow_bind_lifecycle.lifecycle_id),
    )
    .await;
    let mut narrow_bind_advance = progress(&narrow_bind_op, State::Running);
    narrow_bind_advance.step = "creation_result".into();
    narrow_bind_advance.checkpoint = serde_json::json!({
        "retained_storage": storage_checkpoint(&narrow_bind_app, &narrow_bind_lifecycle.lifecycle_id)["retained_storage"],
        "creation_abort": {"failed_at": "storage_claim"},
    });
    let narrow_bind_op = store.advance(&narrow_bind_advance).await.unwrap();
    let _narrow_successor = store
        .admit_compute_control(&shared_types::ComputeControlRequest {
            app_id: narrow_bind_app.clone(),
            lifecycle_id: narrow_bind_lifecycle.lifecycle_id.clone(),
            scope: shared_types::UserAppOperationScope::Dev,
            operation_id: format!("rebind-narrow-successor-{}", uuid::Uuid::new_v4().simple()),
            request_id: "rebind-narrow-request".into(),
            request_fingerprint: "34".repeat(32),
            action: shared_types::ComputeControlAction::Restart,
            restart_image_roll: true,
            builder_startup_mode: Default::default(),
        })
        .await
        .unwrap();
    assert!(
        store
            .bind_recovery_operation_lease(&narrow_bind_op, &receipt)
            .await
            .is_err(),
        "recovery binding follows the full recovery predicate, not just kind/step"
    );
}

#[tokio::test]
async fn turso_stale_running_builder_settlement_contract() {
    let (_directory, store) = database().await;
    stale_running_builder_settlement_contract(&store).await;
}

#[cfg(feature = "pg")]
#[tokio::test]
#[ignore = "requires RCODER_USERAPP_PG_TEST_DSN for an isolated PostgreSQL instance"]
async fn postgres_stale_running_builder_settlement_contract() {
    let dsn = std::env::var("RCODER_USERAPP_PG_TEST_DSN")
        .expect("explicit isolated PostgreSQL test DSN required");
    let mut admin = toasty::Db::builder().connect(&dsn).await.unwrap();
    let schema = format!("stale_running_{}", uuid::Uuid::new_v4().simple());
    toasty::sql::statement(format!("CREATE SCHEMA {schema}"))
        .exec(&mut admin)
        .await
        .unwrap();
    let separator = if dsn.contains('?') { '&' } else { '?' };
    let config = crate::config::PostgresConfig {
        url: Some(format!("{dsn}{separator}options=-csearch_path%3D{schema}")),
        ..Default::default()
    };
    let store = PgUserAppStore::connect(&config).await.unwrap();
    stale_running_builder_settlement_contract(&store).await;
    store.shutdown().await.unwrap();
    toasty::sql::statement(format!("DROP SCHEMA {schema} CASCADE"))
        .exec(&mut admin)
        .await
        .unwrap();
}

#[cfg(feature = "pg")]
#[tokio::test]
#[ignore = "requires RCODER_USERAPP_PG_TEST_DSN for an isolated PostgreSQL instance"]
async fn postgres_two_connections_interrupted_deletion_recovery_cas() {
    let dsn = std::env::var("RCODER_USERAPP_PG_TEST_DSN")
        .expect("explicit isolated PostgreSQL test DSN required");
    let mut admin = toasty::Db::builder().connect(&dsn).await.unwrap();
    let schema = format!("deletion_recovery_{}", uuid::Uuid::new_v4().simple());
    toasty::sql::statement(format!("CREATE SCHEMA {schema}"))
        .exec(&mut admin)
        .await
        .unwrap();
    let separator = if dsn.contains('?') { '&' } else { '?' };
    let config = crate::config::PostgresConfig {
        url: Some(format!("{dsn}{separator}options=-csearch_path%3D{schema}")),
        ..Default::default()
    };
    let first = std::sync::Arc::new(PgUserAppStore::connect(&config).await.unwrap());
    let second = std::sync::Arc::new(PgUserAppStore::connect(&config).await.unwrap());
    let a = first.clone();
    let b = second.clone();
    let outcome = tokio::spawn(async move {
        interrupted_deletion_recovery_contract(a.as_ref(), b.as_ref()).await;
    })
    .await;
    first.shutdown().await.unwrap();
    second.shutdown().await.unwrap();
    toasty::sql::statement(format!("DROP SCHEMA {schema} CASCADE"))
        .exec(&mut admin)
        .await
        .unwrap();
    outcome.expect("deletion recovery CAS contract");
}

async fn storage_deletion_preserves_lifecycle(store: &dyn UserAppLifecycleStore) {
    let mut req = request("storage-only", Kind::DestroyProdStorage);
    req.app_id = "storage-only-app".into();
    let op = operation(store.admit(&req).await.unwrap());
    let before = store.get_application(&req.app_id).await.unwrap().unwrap();
    assert_eq!(before.state, UserAppLifecycleState::Active);
    complete(store, &op, State::Succeeded).await;
    let after = store.get_application(&req.app_id).await.unwrap().unwrap();
    assert_eq!(after.lifecycle_id, before.lifecycle_id);
    assert_eq!(after.state, UserAppLifecycleState::Active);
    assert!(after.active_operations.is_empty());
}

async fn admission_metadata_is_atomic(store: &dyn UserAppLifecycleStore) {
    let app = store.ensure_identity("atomic-admission-app").await.unwrap();
    let mut req = request("atomic-admission", Kind::Update);
    req.app_id = app.app_id.clone();
    req.lifecycle_id = Some(app.lifecycle_id.clone());
    req.metadata = Some(shared_types::UserAppMetadataPatch {
        app_id: app.app_id.clone(),
        lifecycle_id: app.lifecycle_id.clone(),
        expected_revision: app.metadata_revision,
        name: Some(Some("admitted-name".into())),
        tenant_id: Some(None),
        space_id: None,
    });
    let mut stale = req.clone();
    stale.metadata.as_mut().unwrap().expected_revision += 1;
    assert!(matches!(
        store.admit(&stale).await,
        Err(Error::VersionConflict)
    ));
    assert_eq!(
        store.get_application(&app.app_id).await.unwrap().unwrap(),
        app
    );
    assert!(
        store
            .get_operation(&app.app_id, &req.operation_id)
            .await
            .unwrap()
            .is_none()
    );
    let op = operation(store.admit(&req).await.unwrap());
    let committed = store.get_application(&app.app_id).await.unwrap().unwrap();
    assert_eq!(committed.name.as_deref(), Some("admitted-name"));
    assert_eq!(committed.metadata_revision, app.metadata_revision + 1);
    assert_eq!(
        committed
            .active_operations
            .slot(op.scope)
            .map(String::as_str),
        Some(op.operation_id.as_str())
    );
    assert_eq!(op.admitted_metadata, req.metadata);
    assert!(
        matches!(store.admit(&req).await.unwrap(), Outcome::Existing(_)),
        "exact replay must not reapply stale metadata revision"
    );
    let mut changed = req.clone();
    changed.metadata.as_mut().unwrap().name = Some(Some("changed-with-same-token".into()));
    assert!(matches!(
        store.admit(&changed).await,
        Err(Error::InvalidOperation(_))
    ));
    changed.request_id = Some("competing-update".into());
    changed.operation_id = "competing-update".into();
    assert!(matches!(
        store.admit(&changed).await,
        Err(Error::OperationInProgress(_))
    ));
    assert_eq!(
        store.get_application(&app.app_id).await.unwrap().unwrap(),
        committed
    );
    complete(store, &op, State::Succeeded).await;
}

#[tokio::test]
async fn metadata_changes_commit_with_admission_and_never_before_rejection() {
    let (_directory, store) = database().await;
    admission_metadata_is_atomic(&store).await;
}

// 原子性反例的中途存储失败注入已由 Turso 后端原位覆盖
// （`common::local_tests::failed_admission_rolls_back_every_row_and_same_request_can_retry`）。

async fn request_identity_spans_recreation_and_control(store: &dyn UserAppLifecycleStore) {
    for (index, bad_request_id) in [" ".to_owned(), "a".repeat(129)].into_iter().enumerate() {
        let mut invalid = request("invalid-token", Kind::EnsureBuilder);
        invalid.app_id = format!("invalid-request-{index}");
        invalid.request_id = Some(bad_request_id);
        assert!(matches!(
            store.admit(&invalid).await,
            Err(Error::InvalidOperation(_))
        ));
        assert!(
            store
                .get_application(&invalid.app_id)
                .await
                .unwrap()
                .is_none(),
            "rejected admission must not persist identity"
        );
    }
    let mut invalid = request("invalid/operation", Kind::EnsureBuilder);
    invalid.app_id = "invalid-operation-token".into();
    assert!(matches!(
        store.admit(&invalid).await,
        Err(Error::InvalidOperation(_))
    ));
    assert!(
        store
            .get_application(&invalid.app_id)
            .await
            .unwrap()
            .is_none()
    );
    let mut deletion = request("request-space-delete", Kind::DeleteApplication);
    deletion.app_id = "request-space-app".into();
    let op = operation(store.admit(&deletion).await.unwrap());
    complete(store, &op, State::Succeeded).await;
    assert!(matches!(
        store
            .recreate(&deletion.app_id, &op.lifecycle_id, "request-space-delete")
            .await,
        Err(Error::InvalidOperation(_))
    ));
    let recreated = store
        .recreate(&deletion.app_id, &op.lifecycle_id, "request-space-recreate")
        .await
        .unwrap();
    let mut changed = request("request-space-start", Kind::Start);
    changed.app_id = deletion.app_id.clone();
    changed.lifecycle_id = Some(recreated.lifecycle_id.clone());
    changed.request_id = Some("request-space-recreate".into());
    assert!(matches!(
        store.admit(&changed).await,
        Err(Error::InvalidOperation(_))
    ));
    assert_eq!(
        store
            .get_application(&deletion.app_id)
            .await
            .unwrap()
            .unwrap(),
        recreated
    );
    assert_eq!(
        store
            .recreate(&deletion.app_id, &op.lifecycle_id, "request-space-recreate")
            .await
            .unwrap(),
        recreated
    );
}

#[tokio::test]
async fn recreation_and_control_cannot_reuse_the_same_request_identity() {
    let (_directory, store) = database().await;
    request_identity_spans_recreation_and_control(&store).await;
}

#[tokio::test]
async fn storage_deletion_does_not_end_the_application_lifecycle() {
    let (_directory, store) = database().await;
    storage_deletion_preserves_lifecycle(&store).await;
}

async fn paginated_scan_and_identity_contract(store: &dyn UserAppLifecycleStore) {
    let original = store.ensure_identity("scanidentity").await.unwrap();
    let patched = store
        .patch_metadata(&shared_types::UserAppMetadataPatch {
            app_id: original.app_id.clone(),
            lifecycle_id: original.lifecycle_id.clone(),
            expected_revision: original.metadata_revision,
            name: Some(Some("original".into())),
            tenant_id: Some(Some("tenant".into())),
            space_id: None,
        })
        .await
        .unwrap();
    assert_eq!(patched.created_at, original.created_at);
    assert_eq!(
        patched,
        store.ensure_identity(&original.app_id).await.unwrap()
    );
    let mut delete = request("scandelete", Kind::DeleteApplication);
    delete.app_id = original.app_id.clone();
    let op = operation(store.admit(&delete).await.unwrap());
    complete(store, &op, State::Succeeded).await;
    assert!(matches!(
        store.ensure_identity(&original.app_id).await,
        Err(Error::LifecycleConflict)
    ));
    let tombstone = store
        .get_application(&original.app_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tombstone.state, UserAppLifecycleState::Deleted);
    assert_eq!(tombstone.lifecycle_id, original.lifecycle_id);

    let mut expected = Vec::new();
    for i in 0..5 {
        let mut req = request(&format!("scan-{i}"), Kind::EnsureBuilder);
        req.app_id = format!("scan-app-{i}");
        let op = operation(store.admit(&req).await.unwrap());
        expected.push(op.operation_id.clone());
        if i == 0 {
            // A permanently unresolved first row must not starve later pages.
            complete(store, &op, State::RecoveryRequired).await;
        }
    }
    let mut cursor = None;
    let mut operations = Vec::new();
    loop {
        let page = store
            .unfinished_operations(cursor.as_deref(), 2)
            .await
            .unwrap();
        if page.is_empty() {
            break;
        }
        cursor = page.last().map(|op| op.operation_id.clone());
        operations.extend(page.into_iter().map(|op| op.operation_id));
    }
    assert_eq!(operations, expected);
    let mut cursor = None;
    let mut apps = Vec::new();
    loop {
        let page = store.list_applications(cursor.as_deref(), 2).await.unwrap();
        if page.is_empty() {
            break;
        }
        cursor = page.last().map(|app| app.app_id.clone());
        apps.extend(page.into_iter().map(|app| app.app_id));
    }
    assert!(apps.contains(&original.app_id));
    assert!(apps.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(
        apps.iter().filter(|id| id.starts_with("scan-app-")).count(),
        5
    );
    assert!(store.list_applications(None, 0).await.is_err());
    assert!(store.unfinished_operations(None, 0).await.is_err());
}

#[tokio::test]
async fn turso_paginated_recovery_and_identity() {
    let (_directory, store) = database().await;
    paginated_scan_and_identity_contract(&store).await;
}

async fn control_command_is_durable_and_part_of_deduplication(store: &dyn UserAppLifecycleStore) {
    store
        .ensure_identity("control-command")
        .await
        .expect("identity");
    let mut input = request("control-command-start", Kind::Start);
    input.app_id = "control-command".into();
    input.command = Some(shared_types::UserAppControlCommand::Start { traffic: false });
    let admitted = operation(store.admit(&input).await.expect("admission"));
    assert_eq!(admitted.command, input.command);
    assert_eq!(
        store
            .get_operation(&input.app_id, &input.operation_id)
            .await
            .expect("read")
            .expect("operation"),
        admitted
    );
    assert!(matches!(
        store.admit(&input).await.expect("repeat"),
        Outcome::Existing(_)
    ));
    let mut changed = input.clone();
    changed.command = Some(shared_types::UserAppControlCommand::Start { traffic: true });
    assert!(
        matches!(store.admit(&changed).await, Err(Error::InvalidOperation(_))),
        "equal caller keys and digests cannot hide a changed trigger"
    );
    changed.command = Some(shared_types::UserAppControlCommand::Stop {
        wake_on_traffic: true,
    });
    assert!(
        matches!(store.admit(&changed).await, Err(Error::InvalidOperation(_))),
        "command kind must match its operation"
    );
    assert_eq!(
        store
            .get_operation(&input.app_id, &input.operation_id)
            .await
            .expect("read")
            .expect("operation"),
        admitted
    );
    let mut legacy = serde_json::to_value(&admitted).expect("encoded record");
    legacy.as_object_mut().expect("object").remove("command");
    let decoded: UserAppOperationRecord = serde_json::from_value(legacy).expect("legacy record");
    assert!(
        decoded.command.is_none(),
        "missing replay input must remain missing"
    );
    complete(store, &admitted, State::Succeeded).await;
}

#[tokio::test]
async fn turso_control_command_persistence_contract() {
    let (_directory, store) = database().await;
    control_command_is_durable_and_part_of_deduplication(&store).await;
}

async fn runtime_policy_commits_only_with_success(store: &dyn UserAppLifecycleStore) {
    for (label, terminal) in [
        ("success", State::Succeeded),
        ("failure", State::Failed),
        ("unknown", State::RecoveryRequired),
    ] {
        let app_id = format!("policy-{label}");
        let before = store.ensure_identity(&app_id).await.expect("identity");
        let policy = shared_types::UserAppRuntimePolicy {
            recycle_enabled: Some(false),
            idle_timeout_seconds: Some(0),
            wake_on_traffic: Some(false),
        };
        let mut input = request(&format!("policy-command-{label}"), Kind::SetRecyclePolicy);
        input.app_id = app_id.clone();
        input.command = Some(shared_types::UserAppControlCommand::SetRecyclePolicy {
            policy: policy.clone(),
        });
        let admitted = operation(store.admit(&input).await.expect("policy admission"));
        assert_eq!(
            store
                .get_application(&app_id)
                .await
                .expect("read")
                .expect("app")
                .runtime_policy,
            before.runtime_policy
        );
        complete(store, &admitted, terminal).await;
        let after = store
            .get_application(&app_id)
            .await
            .expect("read")
            .expect("app");
        if terminal == State::Succeeded {
            assert_eq!(after.runtime_policy, policy);
            assert_eq!(after.metadata_revision, before.metadata_revision + 1);
            input.operation_id = "policy-same-content".into();
            input.request_id = Some("policy-same-content".into());
            let duplicate_content =
                operation(store.admit(&input).await.expect("same policy new request"));
            complete(store, &duplicate_content, State::Succeeded).await;
            assert_eq!(
                store
                    .get_application(&app_id)
                    .await
                    .expect("read")
                    .expect("app")
                    .metadata_revision,
                after.metadata_revision
            );
            let mut deletion = request("policy-delete", Kind::DeleteApplication);
            deletion.app_id = app_id.clone();
            complete(
                store,
                &operation(store.admit(&deletion).await.expect("delete")),
                State::Succeeded,
            )
            .await;
            let recreated = store
                .recreate(&app_id, &before.lifecycle_id, "policy-recreate")
                .await
                .expect("recreate");
            assert_eq!(
                recreated.runtime_policy,
                shared_types::UserAppRuntimePolicy::default()
            );
        } else {
            assert_eq!(after.runtime_policy, before.runtime_policy);
            assert_eq!(after.metadata_revision, before.metadata_revision);
        }
    }
}

async fn configuration_policy_is_transactional(store: &dyn UserAppLifecycleStore) {
    for (kind_label, kind) in [("create", Kind::Create), ("update", Kind::Update)] {
        for (label, terminal) in [
            ("ok", State::Succeeded),
            ("failed", State::Failed),
            ("unknown", State::RecoveryRequired),
        ] {
            let app_id = format!("config-policy-{kind_label}-{label}");
            store.ensure_identity(&app_id).await.expect("identity");
            let original = shared_types::UserAppRuntimePolicy {
                recycle_enabled: Some(false),
                idle_timeout_seconds: Some(600),
                wake_on_traffic: Some(false),
            };
            let mut seed = request(&format!("{app_id}-seed-policy"), Kind::SetRecyclePolicy);
            seed.app_id = app_id.clone();
            seed.command = Some(shared_types::UserAppControlCommand::SetRecyclePolicy {
                policy: original.clone(),
            });
            complete(
                store,
                &operation(store.admit(&seed).await.expect("seed")),
                State::Succeeded,
            )
            .await;
            let before = store
                .get_application(&app_id)
                .await
                .expect("read")
                .expect("app");
            let target = shared_types::UserAppRuntimePolicy {
                recycle_enabled: Some(true),
                idle_timeout_seconds: Some(1200),
                wake_on_traffic: None,
            };
            let mut input = request(&format!("{app_id}-configuration"), kind);
            input.app_id = app_id.clone();
            input.runtime_policy_on_success = Some(target.clone());
            let admitted = operation(store.admit(&input).await.expect("admit configuration"));
            let persisted = store
                .get_operation(&app_id, &admitted.operation_id)
                .await
                .expect("read operation")
                .expect("operation");
            assert_eq!(persisted.runtime_policy_on_success, Some(target));
            assert_eq!(
                store
                    .get_application(&app_id)
                    .await
                    .expect("read")
                    .expect("app")
                    .runtime_policy,
                original
            );
            let mut conflicting = input.clone();
            conflicting
                .runtime_policy_on_success
                .as_mut()
                .expect("policy")
                .idle_timeout_seconds = Some(99);
            assert!(matches!(
                store.admit(&conflicting).await,
                Err(Error::InvalidOperation(_))
            ));
            complete(store, &admitted, terminal).await;
            let after = store
                .get_application(&app_id)
                .await
                .expect("read")
                .expect("app");
            if terminal == State::Succeeded {
                assert_eq!(after.runtime_policy.recycle_enabled, Some(true));
                assert_eq!(after.runtime_policy.idle_timeout_seconds, Some(1200));
                assert_eq!(
                    after.runtime_policy.wake_on_traffic,
                    Some(false),
                    "omitted fields retain their applied value"
                );
                assert_eq!(after.metadata_revision, before.metadata_revision + 1);
            } else {
                assert_eq!(after.runtime_policy, original);
                assert_eq!(after.metadata_revision, before.metadata_revision);
            }
        }
    }
    let mut invalid = request("policy-wrong-kind", Kind::EnsureBuilder);
    invalid.app_id = "config-policy-wrong-kind".into();
    store
        .ensure_identity(&invalid.app_id)
        .await
        .expect("identity");
    invalid.runtime_policy_on_success = Some(Default::default());
    assert!(matches!(
        store.admit(&invalid).await,
        Err(Error::InvalidOperation(_))
    ));
}

#[tokio::test]
async fn turso_configuration_policy_contract() {
    let (_directory, store) = database().await;
    configuration_policy_is_transactional(&store).await;
}

#[tokio::test]
async fn turso_policy_commit_contract() {
    let (_directory, store) = database().await;
    runtime_policy_commits_only_with_success(&store).await;
}

#[tokio::test]
async fn turso_instance_directory_is_exclusive_and_restart_preserves_data() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("userapp.turso.db");
    let first = TursoUserAppStore::open_exclusive(&path).await.unwrap();
    let before = first.ensure_identity("persistent-app").await.unwrap();
    assert!(TursoUserAppStore::open_exclusive(&path).await.is_err());
    // A second database filename cannot hide sharing the same instance directory.
    assert!(
        TursoUserAppStore::open_exclusive(
            &std::path::absolute(dir.path().join("other.turso.db")).unwrap()
        )
        .await
        .is_err()
    );
    first.shutdown().await.expect("shutdown");
    drop(first);
    let restarted = TursoUserAppStore::open_exclusive(&path).await.unwrap();
    assert_eq!(
        before,
        restarted
            .get_application("persistent-app")
            .await
            .unwrap()
            .unwrap()
    );
    restarted.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn repeated_registration_is_an_idempotent_noop() {
    let (_directory, store) = database().await;
    let first = store.ensure_identity("contract-app").await.unwrap();
    assert_eq!(first, store.ensure_identity("contract-app").await.unwrap());
}

#[tokio::test]
async fn concurrent_ensure_joins_but_different_intent_does_not() {
    let (_directory, store) = database().await;
    let first = request("first", Kind::EnsureBuilder);
    let second = request("second", Kind::EnsureBuilder);
    let (a, b) = tokio::join!(store.admit(&first), store.admit(&second));
    let a = a.unwrap();
    let b = b.unwrap();
    assert!(matches!(
        (&a, &b),
        (Outcome::Accepted(_), Outcome::Existing(_)) | (Outcome::Existing(_), Outcome::Accepted(_))
    ));
    assert_eq!(operation(a).operation_id, operation(b).operation_id);
    assert!(matches!(
        store
            .admit(&request("delete", Kind::DeleteApplication))
            .await,
        Err(Error::OperationInProgress(_))
    ));
}

#[tokio::test]
async fn old_progress_cannot_overwrite_new_checkpoint() {
    let (_directory, store) = database().await;
    let op = operation(
        store
            .admit(&request("first", Kind::EnsureBuilder))
            .await
            .unwrap(),
    );
    let p = progress(&op, State::Running);
    let (a, b) = tokio::join!(store.advance(&p), store.advance(&p));
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    assert!(matches!(a.err().or(b.err()), Some(Error::VersionConflict)));
}

#[tokio::test]
async fn request_replay_returns_original_and_rejects_changed_parameters() {
    let (_directory, store) = database().await;
    let req = request("first", Kind::EnsureBuilder);
    let op = operation(store.admit(&req).await.unwrap());
    complete(&store, &op, State::Succeeded).await;
    let mut replay = req.clone();
    replay.operation_id = "new-network-attempt".into();
    let old = operation(store.admit(&replay).await.unwrap());
    assert_eq!(old.operation_id, op.operation_id);
    assert_eq!(old.state, State::Succeeded);
    replay.request_fingerprint = "config-B".into();
    assert!(matches!(
        store.admit(&replay).await,
        Err(Error::InvalidOperation(_))
    ));
}

#[tokio::test]
async fn deletion_and_recreation_fence_late_unqualified_requests() {
    let (_directory, store) = database().await;
    let op = operation(
        store
            .admit(&request("delete", Kind::DeleteApplication))
            .await
            .unwrap(),
    );
    assert_eq!(
        store
            .get_application("contract-app")
            .await
            .unwrap()
            .unwrap()
            .state,
        UserAppLifecycleState::Deleting
    );
    assert!(matches!(
        store.ensure_identity("contract-app").await,
        Err(Error::LifecycleConflict)
    ));
    complete(&store, &op, State::Succeeded).await;
    assert!(matches!(
        store.ensure_identity("contract-app").await,
        Err(Error::LifecycleConflict)
    ));
    let new = store
        .recreate("contract-app", &op.lifecycle_id, "recreate-1")
        .await
        .unwrap();
    assert_eq!(new.lifecycle_epoch, 2);
    assert_ne!(new.lifecycle_id, op.lifecycle_id);
    assert_eq!(
        new,
        store
            .recreate("contract-app", &op.lifecycle_id, "recreate-1")
            .await
            .unwrap()
    );
    assert!(matches!(
        store.admit(&request("late", Kind::Start)).await,
        Err(Error::LifecycleConflict)
    ));
    let mut qualified = request("qualified", Kind::Start);
    qualified.lifecycle_id = Some(new.lifecycle_id);
    assert!(matches!(
        store.admit(&qualified).await.unwrap(),
        Outcome::Accepted(_)
    ));
    assert!(matches!(
        store.advance(&progress(&op, State::Succeeded)).await,
        Err(Error::LifecycleConflict)
    ));
}

#[tokio::test]
async fn restart_keeps_operation_and_uncertainty_blocks_new_creators() {
    let (directory, store) = database().await;
    let op = operation(
        store
            .admit(&request("first", Kind::EnsureBuilder))
            .await
            .unwrap(),
    );
    complete(&store, &op, State::RecoveryRequired).await;
    store.shutdown().await.expect("shutdown");
    drop(store); // 目录锁随结构体持有——释放后才能重开
    let restored = TursoUserAppStore::open_exclusive(&directory.path().join("userapp.turso.db"))
        .await
        .unwrap();
    let unfinished = restored.unfinished_operations(None, 10).await.unwrap();
    assert_eq!(unfinished.len(), 1);
    assert_eq!(unfinished[0].operation_id, op.operation_id);
    assert_eq!(unfinished[0].state, State::RecoveryRequired);
    assert!(matches!(
        restored
            .admit(&request("second", Kind::EnsureBuilder))
            .await,
        Err(Error::OperationInProgress(_))
    ));
    restored.shutdown().await.expect("shutdown");
}

/// 反例 1（spec §7.1/7.3）：prod 未知结果（RecoveryRequired）不得阻塞 dev 域
/// 受理；同域排他与整体操作保护保留；prod 记录原样不动。
async fn cross_scope_admission_is_independent(store: &dyn UserAppLifecycleStore) {
    let app = store
        .ensure_identity("scope-cross-app")
        .await
        .expect("identity");
    let mut prod = request("scope-prod-wake", Kind::Start);
    prod.app_id = app.app_id.clone();
    prod.lifecycle_id = Some(app.lifecycle_id.clone());
    let prod_op = operation(store.admit(&prod).await.expect("prod admission"));
    complete(store, &prod_op, State::RecoveryRequired).await;
    let uncertain = store
        .get_operation(&app.app_id, &prod_op.operation_id)
        .await
        .expect("read")
        .expect("prod record");

    let mut dev = request("scope-dev-restart", Kind::RestartBuilder);
    dev.app_id = app.app_id.clone();
    dev.lifecycle_id = Some(app.lifecycle_id.clone());
    let dev_op = operation(
        store
            .admit(&dev)
            .await
            .expect("dev restart must be admitted while prod outcome is unknown"),
    );
    assert_eq!(dev_op.kind, Kind::RestartBuilder);

    let mut same_scope = request("scope-dev-stop", Kind::StopBuilder);
    same_scope.app_id = app.app_id.clone();
    same_scope.lifecycle_id = Some(app.lifecycle_id.clone());
    assert!(
        matches!(
            store.admit(&same_scope).await,
            Err(Error::OperationInProgress(_))
        ),
        "same-scope exclusivity must survive scope isolation"
    );

    let mut prod_again = request("scope-prod-stop", Kind::Stop);
    prod_again.app_id = app.app_id.clone();
    prod_again.lifecycle_id = Some(app.lifecycle_id.clone());
    assert!(
        matches!(
            store.admit(&prod_again).await,
            Err(Error::OperationInProgress(_))
        ),
        "prod slot stays occupied by its unresolved operation"
    );

    let mut whole = request("scope-delete", Kind::DeleteApplication);
    whole.app_id = app.app_id.clone();
    whole.lifecycle_id = Some(app.lifecycle_id.clone());
    assert!(
        matches!(
            store.admit(&whole).await,
            Err(Error::OperationInProgress(_))
        ),
        "application-wide operations require both environments idle"
    );

    assert_eq!(
        store
            .get_operation(&app.app_id, &prod_op.operation_id)
            .await
            .expect("read")
            .expect("prod record"),
        uncertain,
        "dev admission must not disturb the unresolved prod operation"
    );
}

/// 反例 2（spec §7.3）：dev 未知结果不得阻塞 prod 域受理。
async fn dev_uncertainty_does_not_block_prod(store: &dyn UserAppLifecycleStore) {
    let app = store
        .ensure_identity("scope-reverse-app")
        .await
        .expect("identity");
    let mut dev = request("reverse-dev-ensure", Kind::EnsureBuilder);
    dev.app_id = app.app_id.clone();
    dev.lifecycle_id = Some(app.lifecycle_id.clone());
    let dev_op = operation(store.admit(&dev).await.expect("dev admission"));
    complete(store, &dev_op, State::RecoveryRequired).await;

    let mut prod = request("reverse-prod-start", Kind::Start);
    prod.app_id = app.app_id.clone();
    prod.lifecycle_id = Some(app.lifecycle_id.clone());
    let prod_op = operation(
        store
            .admit(&prod)
            .await
            .expect("prod start must be admitted while dev outcome is unknown"),
    );
    assert_eq!(prod_op.kind, Kind::Start);

    let mut dev_again = request("reverse-dev-second", Kind::RestartBuilder);
    dev_again.app_id = app.app_id.clone();
    dev_again.lifecycle_id = Some(app.lifecycle_id.clone());
    assert!(matches!(
        store.admit(&dev_again).await,
        Err(Error::OperationInProgress(_))
    ));
}

#[tokio::test]
async fn turso_cross_scope_admission_is_independent() {
    let (_directory, store) = database().await;
    cross_scope_admission_is_independent(&store).await;
}

#[tokio::test]
async fn turso_dev_uncertainty_does_not_block_prod() {
    let (_directory, store) = database().await;
    dev_uncertainty_does_not_block_prod(&store).await;
}

/// §7.5/7.6：双域在途各自终态只清己槽；全部收束后整体操作才可受理且
/// Deleting 同事务生效；冲突错误携带结构化 blocker。
#[tokio::test]
async fn scoped_terminals_clear_own_slots_and_blocker_is_structured() {
    let (_directory, store) = database().await;
    let app = store.ensure_identity("scope-terminal-app").await.unwrap();
    let mut dev = request("terminal-dev", Kind::RestartBuilder);
    dev.app_id = app.app_id.clone();
    dev.lifecycle_id = Some(app.lifecycle_id.clone());
    let dev_op = operation(store.admit(&dev).await.unwrap());
    let mut prod = request("terminal-prod", Kind::Start);
    prod.app_id = app.app_id.clone();
    prod.lifecycle_id = Some(app.lifecycle_id.clone());
    prod.command = Some(shared_types::UserAppControlCommand::Start { traffic: true });
    prod.request_fingerprint = "b".repeat(64);
    let prod_op = operation(store.admit(&prod).await.unwrap());

    // prod 已受理未认领即占槽：同域第二个操作被拦，且 blocker 指名 prod 域
    let mut prod_again = request("terminal-prod-2", Kind::Stop);
    prod_again.app_id = app.app_id.clone();
    prod_again.lifecycle_id = Some(app.lifecycle_id.clone());
    match store.admit(&prod_again).await {
        Err(Error::OperationInProgress(blocker)) => {
            assert_eq!(blocker.scope, shared_types::UserAppOperationScope::Prod);
            assert_eq!(blocker.operation_id, prod_op.operation_id);
            assert_eq!(blocker.kind, Kind::Start);
            assert_eq!(blocker.state, State::Pending);
            assert_eq!(blocker.step, "admitted");
        }
        other => panic!("expected structured conflict, got {other:?}"),
    }

    // dev 先终态：prod 槽不受影响
    complete(&store, &dev_op, State::Succeeded).await;
    let after_dev = store.get_application(&app.app_id).await.unwrap().unwrap();
    assert_eq!(after_dev.active_operations.dev, None);
    assert_eq!(
        after_dev.active_operations.prod.as_deref(),
        Some(prod_op.operation_id.as_str())
    );

    // prod 终态后全槽清空
    complete(&store, &prod_op, State::Succeeded).await;
    let cleared = store.get_application(&app.app_id).await.unwrap().unwrap();
    assert!(cleared.active_operations.is_empty());
    assert_eq!(
        cleared.state,
        UserAppLifecycleState::Active,
        "Deleting only flips in the whole operation's own admission"
    );

    // 整体操作可受理：占 application 槽，Deleting 同事务生效
    let mut whole = request("terminal-delete", Kind::DeleteApplication);
    whole.app_id = app.app_id.clone();
    let whole_op = operation(store.admit(&whole).await.unwrap());
    let deleting = store.get_application(&app.app_id).await.unwrap().unwrap();
    assert_eq!(deleting.state, UserAppLifecycleState::Deleting);
    assert_eq!(
        deleting.active_operations.application.as_deref(),
        Some(whole_op.operation_id.as_str())
    );
}

#[tokio::test]
async fn closed_database_returns_error_not_absence_or_admission() {
    let (_directory, store) = database().await;
    store.shutdown().await.expect("shutdown");
    assert!(matches!(
        store.get_application("absent").await,
        Err(Error::Storage(_))
    ));
    assert!(matches!(
        store.admit(&request("new", Kind::EnsureBuilder)).await,
        Err(Error::Storage(_))
    ));
}

#[tokio::test]
async fn rejected_admission_does_not_leave_new_identity() {
    let (_directory, store) = database().await;
    let mut invalid = request("new", Kind::EnsureBuilder);
    invalid.request_fingerprint.clear();
    assert!(matches!(
        store.admit(&invalid).await,
        Err(Error::InvalidOperation(_))
    ));
    assert!(
        store
            .get_application("contract-app")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn joined_request_identity_remains_idempotent_after_completion() {
    let (_directory, store) = database().await;
    let op = operation(
        store
            .admit(&request("first", Kind::EnsureBuilder))
            .await
            .unwrap(),
    );
    let joined = request("second", Kind::EnsureBuilder);
    assert!(matches!(
        store.admit(&joined).await.unwrap(),
        Outcome::Existing(_)
    ));
    complete(&store, &op, State::Succeeded).await;
    let replay = store.admit(&joined).await.unwrap();
    assert!(
        matches!(replay, Outcome::Existing(_)),
        "joined request must not create again after completion"
    );
    assert_eq!(operation(replay).operation_id, op.operation_id);
    assert_eq!(
        store
            .get_operation_by_request("contract-app", "second")
            .await
            .unwrap()
            .unwrap()
            .operation_id,
        op.operation_id
    );
    assert!(
        store
            .get_operation_by_request("another-app", "second")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn metadata_cas_preserves_unmentioned_fields_and_noop_revision() {
    let (_directory, store) = database().await;
    metadata_cas_contract(&store).await;
}

async fn metadata_cas_contract(store: &dyn UserAppLifecycleStore) {
    let app = store.ensure_identity("metadatacasapp").await.unwrap();
    let patch = shared_types::UserAppMetadataPatch {
        app_id: app.app_id,
        lifecycle_id: app.lifecycle_id,
        expected_revision: 1,
        name: Some(Some("A".into())),
        tenant_id: Some(Some("tenant".into())),
        space_id: None,
    };
    let changed = store.patch_metadata(&patch).await.unwrap();
    assert_eq!(changed.metadata_revision, 2);
    assert!(matches!(
        store.patch_metadata(&patch).await,
        Err(Error::VersionConflict)
    ));
    let noop = shared_types::UserAppMetadataPatch {
        expected_revision: 2,
        ..patch.clone()
    };
    assert_eq!(store.patch_metadata(&noop).await.unwrap(), changed);
    let rename = shared_types::UserAppMetadataPatch {
        name: Some(Some("B".into())),
        tenant_id: None,
        ..noop
    };
    let renamed = store.patch_metadata(&rename).await.unwrap();
    assert_eq!(renamed.tenant_id.as_deref(), Some("tenant"));
    assert_eq!(renamed.created_at, changed.created_at);
}

/// Run explicitly with --ignored and an isolated PostgreSQL DSN. Missing environment
/// fails this test; it never turns an explicit integration run into a skip.
#[cfg(feature = "pg")]
#[tokio::test]
#[ignore = "requires RCODER_USERAPP_PG_TEST_DSN for an isolated PostgreSQL instance"]
async fn postgres_real_transactions_and_restart_contract() {
    let dsn =
        std::env::var("RCODER_USERAPP_PG_TEST_DSN").expect("explicit PG integration DSN required");
    let mut admin = toasty::Db::builder().connect(&dsn).await.unwrap();
    let schema = format!("userapp_test_{}", uuid::Uuid::new_v4().simple());
    toasty::sql::statement(format!("CREATE SCHEMA {schema}"))
        .exec(&mut admin)
        .await
        .unwrap();
    let separator = if dsn.contains('?') { '&' } else { '?' };
    let config = crate::config::PostgresConfig {
        url: Some(format!("{dsn}{separator}options=-csearch_path%3D{schema}")),
        ..Default::default()
    };
    let store = std::sync::Arc::new(PgUserAppStore::connect(&config).await.unwrap());
    let tested = store.clone();
    let result = tokio::spawn(async move {
        let store = tested.as_ref();
        metadata_cas_contract(store).await;
        old_lease_cleanup_and_retry_preserve_recreated_lifecycle(store).await;
        storage_deletion_preserves_lifecycle(store).await;
        admission_metadata_is_atomic(store).await;
        request_identity_spans_recreation_and_control(store).await;
        paginated_scan_and_identity_contract(store).await;
        control_command_is_durable_and_part_of_deduplication(store).await;
        private_execution_input_contract(store).await;
        operation_lease_contract(store).await;
        operation_deadline_contract(store).await;
        physical_binding_is_atomic_and_cannot_cross_lifecycles(store).await;
        runtime_policy_commits_only_with_success(store).await;
        configuration_policy_is_transactional(store).await;
        deletion_success_requires_committed_evidence(store).await;
        control_snapshot_links_identity_and_operation(store).await;
        cross_scope_admission_is_independent(store).await;
        dev_uncertainty_does_not_block_prod(store).await;
        let a = store.ensure_identity("contract-app").await.unwrap();
        assert_eq!(a, store.ensure_identity("contract-app").await.unwrap());
        let first = request("first", Kind::EnsureBuilder);
        let second = request("second", Kind::EnsureBuilder);
        let (a, b) = tokio::join!(store.admit(&first), store.admit(&second));
        let op = operation(a.unwrap());
        assert_eq!(operation(b.unwrap()).operation_id, op.operation_id);
        let change = progress(&op, State::Running);
        let (a, b) = tokio::join!(store.advance(&change), store.advance(&change));
        assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
        let running = store
            .get_operation("contract-app", &op.operation_id)
            .await
            .unwrap()
            .unwrap();
        store
            .advance(&progress(&running, State::Succeeded))
            .await
            .unwrap();
        // Both aliases must still point at the completed operation.
        assert_eq!(
            operation(store.admit(&first).await.unwrap()).operation_id,
            op.operation_id
        );
        assert_eq!(
            operation(store.admit(&second).await.unwrap()).operation_id,
            op.operation_id
        );
        let deletion = operation(
            store
                .admit(&request("delete", Kind::DeleteApplication))
                .await
                .unwrap(),
        );
        complete(store, &deletion, State::Succeeded).await;
        let next = store
            .recreate("contract-app", &op.lifecycle_id, "recreation")
            .await
            .unwrap();
        assert_eq!(next.lifecycle_epoch, 2);
        assert!(matches!(
            store.admit(&request("late", Kind::Start)).await,
            Err(Error::LifecycleConflict)
        ));
        assert!(matches!(
            store.advance(&change).await,
            Err(Error::LifecycleConflict)
        ));
        let invalid = UserAppAdmission {
            runtime_policy_on_success: None,
            command: None,
            metadata: None,
            app_id: "rolled-back".into(),
            request_fingerprint: String::new(),
            ..request("invalid", Kind::Start)
        };
        assert!(store.admit(&invalid).await.is_err());
        assert!(
            store
                .get_application("rolled-back")
                .await
                .unwrap()
                .is_none()
        );
        store.shutdown().await.unwrap();
        let restored = PgUserAppStore::connect(&config).await.unwrap();
        assert_eq!(
            restored
                .get_application("contract-app")
                .await
                .unwrap()
                .unwrap(),
            next
        );
        restored.shutdown().await.unwrap();
    })
    .await;
    store.shutdown().await.unwrap();
    // Only the generated schema owned by this test is removed, including when
    // its contract task panics. Production initialization never resets a schema.
    toasty::sql::statement(format!("DROP SCHEMA {schema} CASCADE"))
        .exec(&mut admin)
        .await
        .unwrap();
    result.expect("PG lifecycle contract failed");
}

async fn control_snapshot_links_identity_and_operation(store: &dyn UserAppLifecycleStore) {
    for app_id in ["snapshot-contract-a", "snapshot-contract-b"] {
        store.ensure_identity(app_id).await.expect("identity");
    }
    assert!(store.list_control_snapshots(None, 0).await.is_err());
    let before = store
        .list_control_snapshots(Some("snapshot-contract-"), 1)
        .await
        .expect("first page");
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].application.app_id, "snapshot-contract-a");
    assert!(before[0].operations.iter().next().is_none());
    let second = store
        .list_control_snapshots(Some(&before[0].application.app_id), 1)
        .await
        .expect("second page");
    assert_eq!(second[0].application.app_id, "snapshot-contract-b");
    let mut input = request("snapshot-control", Kind::Start);
    input.app_id = "snapshot-contract-a".into();
    let pending = operation(store.admit(&input).await.expect("admit"));
    let snapshot = store
        .list_control_snapshots(Some("snapshot-contract-"), 1)
        .await
        .expect("pending snapshot")
        .remove(0);
    assert_eq!(
        snapshot
            .application
            .active_operations
            .slot(pending.scope)
            .map(String::as_str),
        Some(pending.operation_id.as_str())
    );
    assert_eq!(
        snapshot.operations.slot(pending.scope),
        Some(&pending.clone())
    );
    assert!(snapshot.operations.iter().count() == 1);
    complete(store, &pending, State::Succeeded).await;
    let snapshot = store
        .list_control_snapshots(Some("snapshot-contract-"), 1)
        .await
        .expect("committed snapshot")
        .remove(0);
    assert!(snapshot.application.active_operations.is_empty());
    assert!(
        snapshot.operations.iter().next().is_none(),
        "historical completed operation is not an active operation"
    );
}

#[tokio::test]
async fn turso_control_snapshot_contract() {
    let (_directory, store) = database().await;
    control_snapshot_links_identity_and_operation(&store).await;
}

// 损坏数据反例（lifecycle 槽位指向不存在的操作）已由 Turso 后端原位
// 覆盖（`common::local_tests::broken_slot_is_rejected_instead_of_reported_idle`）。

async fn deletion_success_requires_committed_evidence(store: &dyn UserAppLifecycleStore) {
    use shared_types::{UserAppDeletionCheckpoint, UserAppDeletionStage as Stage};
    let mut input = request("guard-deletion", Kind::DeleteApplication);
    input.app_id = "deletion-stage-guard".into();
    let admitted = operation(store.admit(&input).await.expect("admit"));
    let mut claim = progress(&admitted, State::Running);
    claim.step = "claimed".into();
    claim.checkpoint = serde_json::Value::Null;
    let running = store.advance(&claim).await.expect("claim");
    let mut premature = progress(&running, State::Succeeded);
    premature.checkpoint = serde_json::Value::Null;
    assert!(matches!(
        store.advance(&premature).await,
        Err(Error::InvalidOperation(_))
    ));
    assert_eq!(
        store
            .get_operation(&input.app_id, &running.operation_id)
            .await
            .unwrap()
            .unwrap(),
        running
    );
    let mut checkpoint = UserAppDeletionCheckpoint {
        schema_version: 1,
        stage: Stage::Captured,
        kind: Kind::DeleteApplication,
        context: shared_types::UserAppExecutionContext {
            app_id: input.app_id.clone(),
            lifecycle_id: running.lifecycle_id.clone(),
            operation_id: running.operation_id.clone(),
            executor_id: "worker-A".into(),
            request_fingerprint: input.request_fingerprint.clone(),
        },
        production: shared_types::AppDeletionSnapshot {
            directories: None,
            app_id: input.app_id.clone(),
            operation_id: "original-production".into(),
            resources: vec![],
        },
        development: Some(shared_types::UserappDevDeletionReceipt {
            lease: None,
            collaborators: Vec::new(),
            directories: None,
            runtime: shared_types::BuilderDeletionSnapshot {
                resource_binding: None,
                app_id: input.app_id.clone(),
                operation_id: "original-development".into(),
                resources: vec![],
                docker_bind_cleanup: false,
            },
            registry: None,
        }),
        resume: None,
    };
    let mut update = progress(&running, State::Running);
    update.checkpoint = serde_json::to_value(&checkpoint).unwrap();
    let mut current = store.advance(&update).await.expect("capture");
    checkpoint.stage = Stage::DevelopmentRemoved;
    update = progress(&current, State::Running);
    update.checkpoint = serde_json::to_value(&checkpoint).unwrap();
    assert!(
        matches!(
            store.advance(&update).await,
            Err(Error::InvalidOperation(_))
        ),
        "no skipping confirmed boundaries"
    );
    checkpoint.stage = Stage::ComputeRemoved;
    checkpoint.production.operation_id = "replacement-targets".into();
    update.checkpoint = serde_json::to_value(&checkpoint).unwrap();
    assert!(
        matches!(
            store.advance(&update).await,
            Err(Error::InvalidOperation(_))
        ),
        "no replacing captured evidence"
    );
    let mut erased_failure = progress(&current, State::RecoveryRequired);
    erased_failure.checkpoint = serde_json::Value::Null;
    assert!(
        matches!(
            store.advance(&erased_failure).await,
            Err(Error::InvalidOperation(_))
        ),
        "failure cannot erase evidence"
    );
    checkpoint.production.operation_id = "original-production".into();
    for stage in [
        Stage::ComputeRemoved,
        Stage::ProductionStorageRemoved,
        Stage::DevelopmentRemoved,
    ] {
        checkpoint.stage = stage;
        update = progress(&current, State::Running);
        update.checkpoint = serde_json::to_value(&checkpoint).unwrap();
        current = store.advance(&update).await.expect("ordered stage");
    }
    let mut success = progress(&current, State::Succeeded);
    success.checkpoint = current.checkpoint.clone();
    store.advance(&success).await.expect("confirmed terminal");
    assert_eq!(
        store
            .get_application(&input.app_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        UserAppLifecycleState::Deleted
    );
}

#[tokio::test]
async fn turso_deletion_success_requires_evidence() {
    let (_directory, store) = database().await;
    deletion_success_requires_committed_evidence(&store).await;
}

async fn complete(store: &dyn UserAppLifecycleStore, op: &UserAppOperationRecord, state: State) {
    let deletion = matches!(
        op.kind,
        Kind::DeleteApplication | Kind::DeleteCompute | Kind::PurgeResources
    );
    let storage = matches!(op.kind, Kind::DestroyDevStorage | Kind::DestroyProdStorage);
    let mut claim = progress(op, State::Running);
    if deletion || storage {
        claim.step = "claimed".into();
        claim.checkpoint = serde_json::Value::Null;
    }
    let mut running = store.advance(&claim).await.unwrap();
    if storage && state == State::Succeeded {
        let _identity = store.get_application(&op.app_id).await.unwrap().unwrap();
        let evidence = shared_types::UserAppStorageDestruction {
            context: shared_types::UserAppExecutionContext {
                app_id: op.app_id.clone(),
                lifecycle_id: op.lifecycle_id.clone(),
                operation_id: op.operation_id.clone(),
                executor_id: "worker-A".into(),
                request_fingerprint: op.request_fingerprint.clone(),
            },
            production: (op.kind == Kind::DestroyProdStorage).then(|| {
                shared_types::AppDeletionSnapshot {
                    directories: None,
                    app_id: op.app_id.clone(),
                    operation_id: "storage-production".into(),
                    resources: vec![],
                }
            }),
            development: shared_types::UserappDevDeletionReceipt {
                lease: None,
                collaborators: Vec::new(),
                directories: None,
                runtime: shared_types::BuilderDeletionSnapshot {
                    resource_binding: None,
                    app_id: op.app_id.clone(),
                    operation_id: "storage-development".into(),
                    resources: vec![],
                    docker_bind_cleanup: false,
                },
                registry: None,
            },
        };
        let checkpoint = serde_json::to_value(evidence).unwrap();
        let steps: &[&str] = if op.kind == Kind::DestroyProdStorage {
            &[
                "storage_captured",
                "production_storage_removed",
                "development_storage_removed",
            ]
        } else {
            &["storage_captured", "development_storage_removed"]
        };
        for step in steps {
            let mut premature = progress(&running, State::Succeeded);
            premature.checkpoint = checkpoint.clone();
            assert!(
                store.advance(&premature).await.is_err(),
                "cannot succeed before final storage stage"
            );
            let mut update = progress(&running, State::Running);
            update.step = (*step).into();
            update.checkpoint = checkpoint.clone();
            running = store.advance(&update).await.unwrap();
        }
    }
    if deletion && state == State::Succeeded {
        use shared_types::{UserAppDeletionCheckpoint, UserAppDeletionStage as Stage};
        let _identity = store.get_application(&op.app_id).await.unwrap().unwrap();
        let mut checkpoint = UserAppDeletionCheckpoint {
            schema_version: 1,
            stage: Stage::Captured,
            kind: op.kind,
            context: shared_types::UserAppExecutionContext {
                app_id: op.app_id.clone(),
                lifecycle_id: op.lifecycle_id.clone(),
                operation_id: op.operation_id.clone(),
                executor_id: "worker-A".into(),
                request_fingerprint: op.request_fingerprint.clone(),
            },
            production: shared_types::AppDeletionSnapshot {
                directories: None,
                app_id: op.app_id.clone(),
                operation_id: "fixture-production".into(),
                resources: vec![],
            },
            development: (op.kind != Kind::DeleteCompute).then(|| {
                shared_types::UserappDevDeletionReceipt {
                    lease: None,
                    collaborators: Vec::new(),
                    directories: None,
                    runtime: shared_types::BuilderDeletionSnapshot {
                        resource_binding: None,
                        app_id: op.app_id.clone(),
                        operation_id: "fixture-development".into(),
                        resources: vec![],
                        docker_bind_cleanup: false,
                    },
                    registry: None,
                }
            }),
            resume: None,
        };
        let stages: &[Stage] = if op.kind == Kind::DeleteCompute {
            &[Stage::Captured, Stage::ComputeRemoved]
        } else {
            &[
                Stage::Captured,
                Stage::ComputeRemoved,
                Stage::ProductionStorageRemoved,
                Stage::DevelopmentRemoved,
            ]
        };
        for stage in stages {
            checkpoint.stage = *stage;
            let mut update = progress(&running, State::Running);
            update.checkpoint = serde_json::to_value(&checkpoint).unwrap();
            running = store.advance(&update).await.unwrap();
        }
    }
    let mut terminal = progress(&running, state);
    if deletion || storage {
        terminal.checkpoint = running.checkpoint.clone();
    }
    store.advance(&terminal).await.unwrap();
}

#[tokio::test]
async fn another_executor_cannot_advance_a_running_operation() {
    let (_directory, store) = database().await;
    let op = operation(
        store
            .admit(&request("first", Kind::EnsureBuilder))
            .await
            .unwrap(),
    );
    let running = store.advance(&progress(&op, State::Running)).await.unwrap();
    let mut stolen = progress(&running, State::Succeeded);
    stolen.executor_id = "worker-B".into();
    assert!(matches!(
        store.advance(&stolen).await,
        Err(Error::InvalidOperation(_))
    ));
    assert_eq!(
        store
            .get_operation(&op.app_id, &op.operation_id)
            .await
            .unwrap()
            .unwrap(),
        running
    );
}

// 取消不留事务的等价保护已由 Turso worker 架构原位覆盖
// （`db::tests::cancelled_caller_does_not_cancel_admitted_transaction / abandoned_transaction_rolls_back_before_connection_reuse`）。

async fn private_execution_input_contract(store: &dyn UserAppLifecycleStore) {
    let input = shared_types::UserAppExecutionInput::new("{\"password\":\"private-token\"}".into());
    assert!(!format!("{input:?}").contains("private-token"));
    let mut req = request("private-input", Kind::Create);
    req.app_id = "private-input-app".into();
    req.command = Some(shared_types::UserAppControlCommand::Create {
        input_digest: input.digest(),
    });
    assert!(
        store.admit(&req).await.is_err(),
        "missing payload cannot be admitted"
    );
    assert!(
        store
            .get_operation(&req.app_id, &req.operation_id)
            .await
            .unwrap()
            .is_none()
    );
    let wrong = shared_types::UserAppExecutionInput::new("different".into());
    assert!(store.admit_with_input(&req, Some(&wrong)).await.is_err());
    let op = operation(store.admit_with_input(&req, Some(&input)).await.unwrap());
    assert!(
        !serde_json::to_string(&op)
            .unwrap()
            .contains("private-token")
    );
    let context = shared_types::UserAppExecutionContext {
        app_id: op.app_id.clone(),
        lifecycle_id: op.lifecycle_id.clone(),
        operation_id: op.operation_id.clone(),
        executor_id: "worker-A".into(),
        request_fingerprint: op.request_fingerprint.clone(),
    };
    assert!(
        store.read_execution_input(&context).await.is_err(),
        "unclaimed input must be inaccessible"
    );
    let claimed = store.advance(&progress(&op, State::Running)).await.unwrap();
    assert_eq!(
        store
            .read_execution_input(&context)
            .await
            .unwrap()
            .encoded(),
        input.encoded()
    );
    let mut foreign = context.clone();
    foreign.executor_id = "other-worker".into();
    assert!(store.read_execution_input(&foreign).await.is_err());
    let mut changed = req.clone();
    changed.command = Some(shared_types::UserAppControlCommand::Create {
        input_digest: wrong.digest(),
    });
    assert!(
        store
            .admit_with_input(&changed, Some(&wrong))
            .await
            .is_err(),
        "same request cannot replace private input"
    );
    let completed = store
        .advance(&progress(&claimed, State::Succeeded))
        .await
        .unwrap();
    assert_eq!(completed.state, State::Succeeded);
    assert!(
        store.read_execution_input(&context).await.is_err(),
        "terminal input is no longer executable"
    );
    assert!(matches!(
        store.admit_with_input(&req, Some(&input)).await.unwrap(),
        Outcome::Existing(_)
    ));
}

#[tokio::test]
async fn turso_private_execution_input_contract() {
    let (_directory, store) = database().await;
    private_execution_input_contract(&store).await;
}

async fn physical_binding_is_atomic_and_cannot_cross_lifecycles(store: &dyn UserAppLifecycleStore) {
    let app = store
        .ensure_identity("binding-app")
        .await
        .expect("identity");
    let input = shared_types::UserAppExecutionInput::new(
        serde_json::to_string(&shared_types::AdoptBuilderRequest {
            lifecycle_id: app.lifecycle_id.clone(),
            request_id: "binding-adopt".into(),
            expected_container_id: "physical-original".into(),
        })
        .expect("input"),
    );
    let mut admission = request("binding-adopt", Kind::AdoptBuilder);
    admission.app_id = app.app_id.clone();
    admission.lifecycle_id = Some(app.lifecycle_id.clone());
    admission.request_fingerprint = input.digest();
    let accepted = operation(
        store
            .admit_with_input(&admission, Some(&input))
            .await
            .expect("admit"),
    );
    let running = store
        .advance(&UserAppOperationProgress {
            checkpoint: serde_json::Value::Null,
            ..progress(&accepted, State::Running)
        })
        .await
        .expect("claim");
    let binding = shared_types::UserAppResourceBinding {
        app_id: app.app_id.clone(),
        lifecycle_id: app.lifecycle_id.clone(),
        service_type: shared_types::ServiceType::UserappBuilder,
        physical_uid: "physical-original".into(),
        adopted_by_operation: running.operation_id.clone(),
    };
    let mut commit = progress(&running, State::Succeeded);
    commit.expected_revision += 1;
    assert!(
        store
            .commit_resource_binding(&binding, &commit)
            .await
            .is_err()
    );
    assert!(
        store
            .get_resource_binding(&binding.service_type, &binding.physical_uid)
            .await
            .expect("read")
            .is_none()
    );
    assert_eq!(
        store
            .get_operation(&app.app_id, &running.operation_id)
            .await
            .expect("read")
            .expect("operation")
            .state,
        State::Running
    );
    commit.expected_revision = running.revision;
    let done = store
        .commit_resource_binding(&binding, &commit)
        .await
        .expect("commit");
    assert_eq!(done.state, State::Succeeded);
    assert_eq!(
        store
            .get_resource_binding(&binding.service_type, &binding.physical_uid)
            .await
            .expect("read"),
        Some(binding.clone())
    );
    assert!(
        store
            .get_application(&app.app_id)
            .await
            .expect("read")
            .expect("identity")
            .active_operations
            .is_empty()
    );

    let mut deletion = request("binding-delete", Kind::DeleteApplication);
    deletion.app_id = app.app_id.clone();
    deletion.lifecycle_id = Some(app.lifecycle_id.clone());
    let deletion = operation(store.admit(&deletion).await.expect("delete admission"));
    complete(store, &deletion, State::Succeeded).await;
    let next = store
        .recreate(&app.app_id, &app.lifecycle_id, "binding-recreate")
        .await
        .expect("recreate");
    let input = shared_types::UserAppExecutionInput::new(
        serde_json::to_string(&shared_types::AdoptBuilderRequest {
            lifecycle_id: next.lifecycle_id.clone(),
            request_id: "replacement-adopt".into(),
            expected_container_id: binding.physical_uid.clone(),
        })
        .expect("input"),
    );
    let mut admission = request("replacement-adopt", Kind::AdoptBuilder);
    admission.app_id = app.app_id.clone();
    admission.lifecycle_id = Some(next.lifecycle_id.clone());
    admission.request_fingerprint = input.digest();
    let accepted = operation(
        store
            .admit_with_input(&admission, Some(&input))
            .await
            .expect("new admission"),
    );
    let running = store
        .advance(&UserAppOperationProgress {
            checkpoint: serde_json::Value::Null,
            ..progress(&accepted, State::Running)
        })
        .await
        .expect("claim");
    let replacement = shared_types::UserAppResourceBinding {
        lifecycle_id: next.lifecycle_id,
        adopted_by_operation: running.operation_id.clone(),
        ..binding.clone()
    };
    assert!(matches!(
        store
            .commit_resource_binding(&replacement, &progress(&running, State::Succeeded))
            .await,
        Err(Error::LifecycleConflict)
    ));
    assert_eq!(
        store
            .get_resource_binding(&binding.service_type, &binding.physical_uid)
            .await
            .expect("read"),
        Some(binding)
    );
    assert_eq!(
        store
            .get_operation(&app.app_id, &running.operation_id)
            .await
            .expect("read")
            .expect("operation")
            .state,
        State::Running
    );
}

#[tokio::test]
async fn turso_physical_binding_contract() {
    let (_directory, store) = database().await;
    physical_binding_is_atomic_and_cannot_cross_lifecycles(&store).await;
}

async fn operation_lease_contract(store: &dyn UserAppLifecycleStore) {
    for (suffix, kind, family, step) in [
        (
            "prod",
            Kind::Stop,
            shared_types::ServiceType::Userapp,
            "control_confirmed",
        ),
        (
            "builder",
            Kind::StopBuilder,
            shared_types::ServiceType::UserappBuilder,
            "compute_confirmed",
        ),
    ] {
        let mut req = request(&format!("lease-{suffix}"), kind);
        req.app_id = format!("lease-{suffix}");
        let pending = operation(store.admit(&req).await.unwrap());
        let running = store
            .advance(&progress(&pending, State::Running))
            .await
            .unwrap();
        let context = shared_types::UserAppExecutionContext {
            app_id: running.app_id.clone(),
            lifecycle_id: running.lifecycle_id.clone(),
            operation_id: running.operation_id.clone(),
            executor_id: "worker-A".into(),
            request_fingerprint: running.request_fingerprint.clone(),
        };
        let receipt = shared_types::UserAppOperationLeaseReceipt::Docker {
            service_type: family,
            device: 1,
            inode: 42,
            token: "lease-token".into(),
        };
        store
            .bind_operation_lease(&context, &receipt)
            .await
            .unwrap();
        store
            .bind_operation_lease(&context, &receipt)
            .await
            .unwrap();
        let binding = store
            .get_operation_lease(&req.app_id, &req.operation_id)
            .await
            .unwrap()
            .unwrap();
        let mut other = binding.clone();
        other.context.executor_id = "foreign-executor".into();
        assert!(
            store
                .bind_operation_lease(&other.context, &receipt)
                .await
                .is_err()
        );
        assert!(
            store.reserve_completed_operation(&running).await.is_err(),
            "unconfirmed write cannot authorize cleanup"
        );
        assert!(
            store.forget_operation_lease(&binding).await.is_err(),
            "running lease cannot be forgotten"
        );
        let mut checkpoint = progress(&running, State::Running);
        checkpoint.step = step.into();
        checkpoint.checkpoint = serde_json::json!({"target":{"context":context},"result":{"operation_id":running.operation_id}});
        let confirmed = store.advance(&checkpoint).await.unwrap();
        assert!(shared_types::userapp_operation_has_final_evidence(
            &confirmed
        ));
        let reserved = store.reserve_completed_operation(&confirmed).await.unwrap();
        assert!(
            store.reserve_completed_operation(&confirmed).await.is_err(),
            "stale completion cannot reserve twice"
        );
        let mut failed_release = progress(&reserved, State::RecoveryRequired);
        failed_release.step = reserved.step.clone();
        failed_release.checkpoint = reserved.checkpoint.clone();
        failed_release.error_message = Some("Conditional lease release failed".into());
        let recovery = store.advance(&failed_release).await.unwrap();
        assert!(shared_types::userapp_operation_has_final_evidence(
            &recovery
        ));
        assert_eq!(
            store
                .get_operation_lease(&req.app_id, &req.operation_id)
                .await
                .unwrap(),
            Some(binding.clone())
        );
        let retried = store.reserve_completed_operation(&recovery).await.unwrap();
        let mut success = progress(&retried, State::Succeeded);
        success.step = retried.step.clone();
        success.checkpoint = retried.checkpoint.clone();
        store.advance(&success).await.unwrap();
        assert!(
            store
                .terminal_operation_leases(None, 100)
                .await
                .unwrap()
                .contains(&binding)
        );
        assert!(store.forget_operation_lease(&other).await.is_err());
        store.forget_operation_lease(&binding).await.unwrap();
        store.forget_operation_lease(&binding).await.unwrap();
        assert!(
            store
                .get_operation_lease(&req.app_id, &req.operation_id)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn turso_operation_lease_contract() {
    let (_directory, store) = database().await;
    operation_lease_contract(&store).await;
}

/// Deadline bind-once side-record contract:
/// - identity checks (lifecycle mismatch → LifecycleConflict, terminal → VersionConflict)
/// - bind-once semantics (second bind returns persisted value, different deadline not accepted)
/// - read returns None for unknown app/operation
async fn operation_deadline_contract(store: &dyn UserAppLifecycleStore) {
    // --- fresh app, no deadline yet ---
    let mut req = request("dl-fresh", Kind::Update);
    req.app_id = "dl-app".into();
    let op = operation(store.admit(&req).await.unwrap());
    assert!(
        store
            .operation_deadline(&req.app_id, &op.operation_id)
            .await
            .unwrap()
            .is_none(),
        "no deadline before first bind"
    );

    // --- first bind succeeds, returns the value ---
    let deadline_a: i64 = 1_000_000;
    let returned = store
        .bind_operation_deadline(&req.app_id, &op.operation_id, &op.lifecycle_id, deadline_a)
        .await
        .unwrap();
    assert_eq!(returned, deadline_a);

    // --- bind-once: second bind with different deadline returns persisted value ---
    let deadline_b: i64 = 9_999_999;
    let returned = store
        .bind_operation_deadline(&req.app_id, &op.operation_id, &op.lifecycle_id, deadline_b)
        .await
        .unwrap();
    assert_eq!(returned, deadline_a, "bind-once must return first value");
    assert_eq!(
        store
            .operation_deadline(&req.app_id, &op.operation_id)
            .await
            .unwrap(),
        Some(deadline_a)
    );

    // --- lifecycle mismatch → LifecycleConflict ---
    assert!(matches!(
        store
            .bind_operation_deadline(&req.app_id, &op.operation_id, "wrong-lifecycle", deadline_a)
            .await,
        Err(Error::LifecycleConflict)
    ));

    // --- wrong app_id → LifecycleConflict (app lifecycle_id won't match) ---
    assert!(matches!(
        store
            .bind_operation_deadline("wrong-app", &op.operation_id, &op.lifecycle_id, deadline_a)
            .await,
        Err(Error::NotFound)
    ));

    // --- unknown operation → LifecycleConflict (identity check fires first) ---
    assert!(matches!(
        store
            .bind_operation_deadline(&req.app_id, "no-such-op", &op.lifecycle_id, deadline_a)
            .await,
        Err(Error::LifecycleConflict)
    ));

    // --- read unknown app → None ---
    assert!(
        store
            .operation_deadline("nonexistent", "nonexistent")
            .await
            .unwrap()
            .is_none(),
        "unknown app/operation returns None"
    );

    // --- terminal operation → LifecycleConflict (current_operation_id cleared) ---
    complete(store, &op, State::Succeeded).await;
    // After completion, current_operation_id is cleared; identity check fires first
    let dl_result = store
        .bind_operation_deadline(&req.app_id, &op.operation_id, &op.lifecycle_id, deadline_a)
        .await;
    assert!(
        matches!(dl_result, Err(Error::LifecycleConflict)),
        "completed operation no longer matches current_operation_id"
    );

    // --- read still returns the persisted deadline after terminal ---
    assert_eq!(
        store
            .operation_deadline(&req.app_id, &op.operation_id)
            .await
            .unwrap(),
        Some(deadline_a),
        "deadline side-record persists after operation completion"
    );
}

#[tokio::test]
async fn turso_operation_deadline_contract() {
    let (_directory, store) = database().await;
    operation_deadline_contract(&store).await;
}

async fn old_lease_cleanup_and_retry_preserve_recreated_lifecycle(
    store: &dyn UserAppLifecycleStore,
) {
    let mut old_request = request("oldleaseoperation", Kind::Stop);
    old_request.app_id = "recreatedleaseapp".into();
    let old_pending = operation(store.admit(&old_request).await.unwrap());
    let old_running = store
        .advance(&progress(&old_pending, State::Running))
        .await
        .unwrap();
    let context = |op: &UserAppOperationRecord| shared_types::UserAppExecutionContext {
        app_id: op.app_id.clone(),
        lifecycle_id: op.lifecycle_id.clone(),
        operation_id: op.operation_id.clone(),
        executor_id: "worker-A".into(),
        request_fingerprint: op.request_fingerprint.clone(),
    };
    let receipt = |inode| shared_types::UserAppOperationLeaseReceipt::Docker {
        service_type: shared_types::ServiceType::Userapp,
        device: 1,
        inode,
        token: format!("fixturelease{inode}"),
    };
    store
        .bind_operation_lease(&context(&old_running), &receipt(1))
        .await
        .unwrap();
    let old_binding = store
        .get_operation_lease(&old_request.app_id, &old_running.operation_id)
        .await
        .unwrap()
        .unwrap();
    let old_terminal = store
        .advance(&progress(&old_running, State::Succeeded))
        .await
        .unwrap();
    let mut deletion = request("recreatedleasedeletion", Kind::DeleteApplication);
    deletion.app_id = old_request.app_id.clone();
    deletion.lifecycle_id = Some(old_running.lifecycle_id.clone());
    let deletion = operation(store.admit(&deletion).await.unwrap());
    complete(store, &deletion, State::Succeeded).await;
    let new_app = store
        .recreate(
            &old_request.app_id,
            &old_running.lifecycle_id,
            "recreatedleaserequest",
        )
        .await
        .unwrap();
    let mut new_request = request("newleaseoperation", Kind::Start);
    new_request.app_id = old_request.app_id.clone();
    new_request.lifecycle_id = Some(new_app.lifecycle_id.clone());
    let new_pending = operation(store.admit(&new_request).await.unwrap());
    let new_running = store
        .advance(&progress(&new_pending, State::Running))
        .await
        .unwrap();
    store
        .bind_operation_lease(&context(&new_running), &receipt(2))
        .await
        .unwrap();
    let new_binding = store
        .get_operation_lease(&new_request.app_id, &new_running.operation_id)
        .await
        .unwrap()
        .unwrap();
    let app_before = store
        .get_application(&new_request.app_id)
        .await
        .unwrap()
        .unwrap();

    // Terminal history cleanup is legal; it must delete only the old receipt.
    store.forget_operation_lease(&old_binding).await.unwrap();
    store.forget_operation_lease(&old_binding).await.unwrap();
    let mut forged = old_binding.clone();
    forged.context.operation_id = new_running.operation_id.clone();
    assert!(store.forget_operation_lease(&forged).await.is_err());
    assert!(
        store
            .advance(&progress(&old_running, State::Running))
            .await
            .is_err()
    );
    assert!(
        store
            .reserve_completed_operation(&old_running)
            .await
            .is_err()
    );
    match store.admit(&old_request).await {
        Ok(Outcome::Existing(replayed)) => assert_eq!(replayed, old_terminal),
        Err(Error::LifecycleConflict) => {}
        other => panic!("old retry must be historical or lifecycle-rejected: {other:?}"),
    }
    assert_eq!(
        store
            .get_application(&new_request.app_id)
            .await
            .unwrap()
            .unwrap(),
        app_before
    );
    assert_eq!(
        store
            .get_operation(&new_request.app_id, &new_running.operation_id)
            .await
            .unwrap()
            .unwrap(),
        new_running
    );
    assert_eq!(
        store
            .get_operation_lease(&new_request.app_id, &new_running.operation_id)
            .await
            .unwrap(),
        Some(new_binding.clone())
    );
    assert_eq!(
        store
            .get_operation(&old_request.app_id, &old_terminal.operation_id)
            .await
            .unwrap()
            .unwrap(),
        old_terminal
    );
    assert!(
        store
            .get_operation_lease(&old_request.app_id, &old_terminal.operation_id)
            .await
            .unwrap()
            .is_none()
    );
    // This contract shares the PG fixture with pagination tests. After proving
    // the replacement remains untouched, settle only this fixture's new owner.
    store
        .advance(&progress(&new_running, State::Succeeded))
        .await
        .unwrap();
    store.forget_operation_lease(&new_binding).await.unwrap();
}

#[tokio::test]
async fn turso_old_lease_cleanup_and_retry_preserve_recreated_lifecycle() {
    let (_directory, store) = database().await;
    old_lease_cleanup_and_retry_preserve_recreated_lifecycle(&store).await;
}

/// 执行者在服务重启中消失的 `Running` 操作（任意 kind）：凭持有者死亡证明收束为
/// Failed 并原子释放受理槽位。反例：生产 app 521（Start/claimed）与 414
/// （StartDeployment/explicit_pg_applied）在执行者 Pod 被替换后各被围栏 3–4 天。
async fn orphaned_running_settlement_contract(store: &dyn UserAppLifecycleStore) {
    let app_id = format!("orphaned-running-{}", uuid::Uuid::new_v4().simple());
    let mut admission = request(&uuid::Uuid::new_v4().to_string(), Kind::Start);
    admission.app_id = app_id.clone();
    admission.command = Some(shared_types::UserAppControlCommand::Start { traffic: false });
    let pending = operation(store.admit(&admission).await.unwrap());
    let mut claim = progress(&pending, State::Running);
    claim.step = "claimed".into();
    claim.checkpoint = serde_json::Value::Null;
    let orphan = store.advance(&claim).await.unwrap();
    assert_eq!(orphan.state, State::Running);

    // 围栏事实：执行者已不存在，同 scope 的新请求仍被"操作进行中"挡住。
    let mut retry = request(&uuid::Uuid::new_v4().to_string(), Kind::Start);
    retry.app_id = app_id.clone();
    retry.lifecycle_id = Some(orphan.lifecycle_id.clone());
    retry.command = Some(shared_types::UserAppControlCommand::Start { traffic: false });
    assert!(
        matches!(
            store.admit(&retry).await,
            Err(Error::OperationInProgress(_))
        ),
        "a Running operation fences its scope regardless of executor liveness"
    );

    // 没有 kind 的证据不是持有者死亡证明：拒绝且不改记录。
    assert!(
        store
            .settle_orphaned_running_operation(
                &orphan,
                &serde_json::json!({"lease": "expired"}),
                "evidence without kind"
            )
            .await
            .is_err()
    );
    assert_eq!(
        store
            .get_operation(&app_id, &orphan.operation_id)
            .await
            .unwrap()
            .unwrap(),
        orphan,
        "a rejected settlement must not touch the record"
    );

    let evidence = serde_json::json!({
        "kind": "lease_expired",
        "holder": "worker-A",
        "checked_at_us": 1,
    });
    let settled = store
        .settle_orphaned_running_operation(&orphan, &evidence, "native lease expired")
        .await
        .unwrap();
    assert_eq!(settled.state, State::Failed, "never manufacture success");
    assert_eq!(settled.step, "claimed", "original step is preserved");
    assert_eq!(settled.executor_id.as_deref(), Some("worker-A"));
    assert_eq!(
        settled.error_code.as_deref(),
        Some("ERR_OPERATION_RECOVERY"),
        "no prior error: the settlement names its own reason"
    );
    assert!(
        settled
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("orphaned running released"))
    );
    assert_eq!(
        settled.checkpoint["fence_released_evidence"], evidence,
        "holder-death evidence is retained for audit"
    );
    // 终态落盘：未终态扫描不再看到它。
    let unfinished = store.unfinished_operations(None, 1000).await.unwrap();
    assert!(
        unfinished
            .iter()
            .all(|record| record.operation_id != orphan.operation_id),
        "a settled operation is no longer discovered as unfinished"
    );

    // 槽位释放：同一用户的重试被受理为后继操作；旧快照不能翻动、不能二次收束。
    let successor = operation(store.admit(&retry).await.unwrap());
    assert!(
        store
            .advance(&progress(&settled, State::Failed))
            .await
            .is_err(),
        "settled snapshot cannot be advanced anymore"
    );
    assert!(
        store
            .settle_orphaned_running_operation(&orphan, &evidence, "double settle")
            .await
            .is_err(),
        "a stale snapshot must never settle twice"
    );
    assert_eq!(
        store
            .get_application(&app_id)
            .await
            .unwrap()
            .unwrap()
            .active_operations
            .prod
            .as_deref(),
        Some(successor.operation_id.as_str()),
        "settlement frees the original slot and the successor owns it"
    );

    // 已有错误码与 checkpoint 的 Running 记录：原错误码保留，证据追加而不覆盖。
    let other_app = format!("orphaned-other-{}", uuid::Uuid::new_v4().simple());
    let mut stop = request(&uuid::Uuid::new_v4().to_string(), Kind::Stop);
    stop.app_id = other_app.clone();
    stop.command = Some(shared_types::UserAppControlCommand::Stop {
        wake_on_traffic: false,
    });
    let pending = operation(store.admit(&stop).await.unwrap());
    let mut claim = progress(&pending, State::Running);
    claim.step = "draining".into();
    claim.checkpoint = serde_json::json!({"drain": "issued"});
    claim.error_code = Some("ERR_BACKEND_ERROR".into());
    let running = store.advance(&claim).await.unwrap();
    let settled = store
        .settle_orphaned_running_operation(
            &running,
            &serde_json::json!({"kind": "no_receipt_beyond_grace"}),
            "claimed without a lease receipt beyond the settle grace",
        )
        .await
        .unwrap();
    assert_eq!(settled.error_code.as_deref(), Some("ERR_BACKEND_ERROR"));
    assert_eq!(
        settled.checkpoint["drain"], "issued",
        "captured evidence is kept"
    );
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["kind"],
        "no_receipt_beyond_grace"
    );

    // 非 Running 不在本动作域：Pending 归 resume，RecoveryRequired 归围栏收束器。
    let pending_app = format!("orphaned-pending-{}", uuid::Uuid::new_v4().simple());
    let mut pending_request = request(&uuid::Uuid::new_v4().to_string(), Kind::EnsureBuilder);
    pending_request.app_id = pending_app.clone();
    let unclaimed = operation(store.admit(&pending_request).await.unwrap());
    assert!(
        store
            .settle_orphaned_running_operation(&unclaimed, &evidence, "pending")
            .await
            .is_err(),
        "unclaimed records belong to pending resume"
    );
    let fenced_app = format!("orphaned-fenced-{}", uuid::Uuid::new_v4().simple());
    let mut fenced_request = request(&uuid::Uuid::new_v4().to_string(), Kind::EnsureBuilder);
    fenced_request.app_id = fenced_app.clone();
    let fenced_pending = operation(store.admit(&fenced_request).await.unwrap());
    let fenced_running = store
        .advance(&progress(&fenced_pending, State::Running))
        .await
        .unwrap();
    let mut fence = progress(&fenced_running, State::RecoveryRequired);
    fence.step = "stalled".into();
    let fenced = store.advance(&fence).await.unwrap();
    assert!(
        store
            .settle_orphaned_running_operation(&fenced, &evidence, "fenced")
            .await
            .is_err(),
        "RecoveryRequired records belong to the fence settler"
    );

    // 流量唤醒：只有"确定从未派发"的认领可收束。一旦捕获了写目标，启动写可能已在途，
    // 租约过期不是依据——拒绝且不改记录（与 settle_fenced_operation 的已捕获写证据
    // 要求同源）。
    for (index, (step, checkpoint, settleable)) in [
        ("claimed", serde_json::Value::Null, true),
        (
            "traffic_wake_target",
            serde_json::json!({"target": {"resource": "Deployment"}}),
            false,
        ),
        (
            shared_types::TRAFFIC_WAKE_WRITE_STEP,
            serde_json::json!({"target": {"resource": "Deployment"}}),
            false,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let wake_app = format!("orphaned-wake-{index}-{}", uuid::Uuid::new_v4().simple());
        let mut wake = request(&uuid::Uuid::new_v4().to_string(), Kind::Start);
        wake.app_id = wake_app.clone();
        wake.command = Some(shared_types::UserAppControlCommand::Start { traffic: true });
        let pending = operation(store.admit(&wake).await.unwrap());
        let mut running = progress(&pending, State::Running);
        running.step = step.into();
        running.checkpoint = checkpoint;
        let wake = store.advance(&running).await.unwrap();
        let settled = store
            .settle_orphaned_running_operation(&wake, &evidence, "traffic wake")
            .await;
        if settleable {
            assert_eq!(settled.unwrap().state, State::Failed, "{step}");
        } else {
            assert!(
                settled.is_err(),
                "{step}: a possibly dispatched wake write is kept"
            );
            assert_eq!(
                store
                    .get_operation(&wake_app, &wake.operation_id)
                    .await
                    .unwrap()
                    .unwrap(),
                wake,
                "{step}: a rejected settlement must not touch the record"
            );
        }
    }

    // 有自有权威协议的 kind 死在 `claimed` + 空 checkpoint：没有任何已派发的写需要
    // 核对，领域层的终态校验接受这种收束（与执行器自身失败路径的判定一致）。
    // AdoptApplication 不在此表：下方 `operation_scope` CHECK 约束的 prod 列表没有
    // 'adopt_application'，受理即被拒绝（既有缺陷，已单独上报）。
    for (index, (kind, command)) in [
        (Kind::AdoptBuilder, None),
        (Kind::HotDeploy, None),
        (
            Kind::DeleteCompute,
            Some(shared_types::UserAppControlCommand::DeleteResources {
                purge: false,
                expected_resource_version: None,
            }),
        ),
        (
            Kind::PurgeResources,
            Some(shared_types::UserAppControlCommand::DeleteResources {
                purge: true,
                expected_resource_version: None,
            }),
        ),
        (
            Kind::DeleteApplication,
            Some(shared_types::UserAppControlCommand::DeleteApplication),
        ),
        (
            Kind::DestroyDevStorage,
            Some(shared_types::UserAppControlCommand::DestroyStorage { production: false }),
        ),
        (
            Kind::DestroyProdStorage,
            Some(shared_types::UserAppControlCommand::DestroyStorage { production: true }),
        ),
        (
            Kind::ClearDevStorage,
            Some(shared_types::UserAppControlCommand::ClearStorage { production: false }),
        ),
        (
            Kind::ClearProdStorage,
            Some(shared_types::UserAppControlCommand::ClearStorage { production: true }),
        ),
        (
            Kind::ResetDevDatabasePassword,
            Some(shared_types::UserAppControlCommand::ResetDatabasePassword {
                production: false,
                username: "app".into(),
            }),
        ),
        (
            Kind::ResetProdDatabasePassword,
            Some(shared_types::UserAppControlCommand::ResetDatabasePassword {
                production: true,
                username: "app".into(),
            }),
        ),
        (
            Kind::PrepareProdDatabase,
            Some(shared_types::UserAppControlCommand::PrepareProdDatabase),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let never_app = format!("orphaned-never-{index}-{}", uuid::Uuid::new_v4().simple());
        let mut admission = request(&uuid::Uuid::new_v4().to_string(), kind);
        admission.app_id = never_app.clone();
        admission.command = command;
        // 采用类受理时必须携带原始输入摘要（与执行器相同的受理形态）。
        let input = shared_types::UserAppExecutionInput::new("{}".into());
        let execution_input = if kind == Kind::AdoptBuilder {
            admission.request_fingerprint = input.digest();
            Some(&input)
        } else {
            None
        };
        let pending = operation(
            store
                .admit_with_input(&admission, execution_input)
                .await
                .unwrap(),
        );
        let mut claim = progress(&pending, State::Running);
        claim.step = "claimed".into();
        claim.checkpoint = serde_json::Value::Null;
        let claimed = store.advance(&claim).await.unwrap();
        assert!(claimed.never_dispatched(), "{kind:?}");
        let settled = store
            .settle_orphaned_running_operation(&claimed, &evidence, "never dispatched")
            .await
            .unwrap_or_else(|error| panic!("{kind:?}: {error:?}"));
        assert_eq!(
            settled.state,
            State::Failed,
            "{kind:?}: never manufacture success"
        );
        let app = store.get_application(&never_app).await.unwrap().unwrap();
        assert!(
            app.active_operations.dev.is_none()
                && app.active_operations.prod.is_none()
                && app.active_operations.application.is_none(),
            "{kind:?}: the admission slot is released with the terminal write"
        );
    }
}

#[tokio::test]
async fn turso_orphaned_running_settlement_contract() {
    let (_directory, store) = database().await;
    orphaned_running_settlement_contract(&store).await;
}

#[cfg(feature = "pg")]
#[tokio::test]
#[ignore = "requires RCODER_USERAPP_PG_TEST_DSN for an isolated PostgreSQL instance"]
async fn postgres_orphaned_running_settlement_contract() {
    let dsn = std::env::var("RCODER_USERAPP_PG_TEST_DSN")
        .expect("explicit isolated PostgreSQL test DSN required");
    let mut admin = toasty::Db::builder().connect(&dsn).await.unwrap();
    let schema = format!("orphaned_running_{}", uuid::Uuid::new_v4().simple());
    toasty::sql::statement(format!("CREATE SCHEMA {schema}"))
        .exec(&mut admin)
        .await
        .unwrap();
    let separator = if dsn.contains('?') { '&' } else { '?' };
    let config = crate::config::PostgresConfig {
        url: Some(format!("{dsn}{separator}options=-csearch_path%3D{schema}")),
        ..Default::default()
    };
    let store = PgUserAppStore::connect(&config).await.unwrap();
    orphaned_running_settlement_contract(&store).await;
    store.shutdown().await.unwrap();
    toasty::sql::statement(format!("DROP SCHEMA {schema} CASCADE"))
        .exec(&mut admin)
        .await
        .unwrap();
}
