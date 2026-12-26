//! `bind_fenced_operation_lease` 的存储契约：围栏（RecoveryRequired）里的创建阶段
//! EnsureBuilder 在收束之前记下观察到的原生回执，收束之后这条绑定进入终态
//! 租约扫描，释放失败或进程中断都能按同一身份重试。

use super::*;
use shared_types::{
    ServiceType, UserAppAdmission, UserAppAdmissionOutcome as Outcome, UserAppExecutionContext,
    UserAppLifecycleStore, UserAppOperationKind as Kind, UserAppOperationLeaseReceipt,
    UserAppOperationProgress, UserAppOperationRecord, UserAppOperationState as State,
    UserAppStoreError as Error,
};

fn kubernetes_receipt(uid: &str) -> UserAppOperationLeaseReceipt {
    UserAppOperationLeaseReceipt::Kubernetes {
        service_type: ServiceType::UserappBuilder,
        namespace: "fenced-ns".into(),
        name: "rcoder-operation-fenced-userapp-builder".into(),
        uid: uid.into(),
        resource_version: "7".into(),
        token: format!("op-{uid}"),
    }
}

fn storage_checkpoint(app: &str, lifecycle: &str) -> serde_json::Value {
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
}

fn step(
    op: &UserAppOperationRecord,
    state: State,
    step: &str,
    checkpoint: serde_json::Value,
) -> UserAppOperationProgress {
    UserAppOperationProgress {
        app_id: op.app_id.clone(),
        operation_id: op.operation_id.clone(),
        lifecycle_id: op.lifecycle_id.clone(),
        expected_revision: op.revision,
        executor_id: "worker-A".into(),
        state,
        step: step.into(),
        checkpoint,
        error_code: None,
        error_message: None,
    }
}

/// Running / `creation_storage_captured`（合法捕获存储）。
async fn running_storage_captured(
    store: &dyn UserAppLifecycleStore,
    app: &str,
) -> UserAppOperationRecord {
    let lifecycle = store.ensure_identity(app).await.unwrap().lifecycle_id;
    let admission = UserAppAdmission {
        runtime_policy_on_success: None,
        command: None,
        metadata: None,
        app_id: app.into(),
        lifecycle_id: Some(lifecycle.clone()),
        operation_id: uuid::Uuid::new_v4().to_string(),
        request_id: None,
        request_fingerprint: "a".repeat(64),
        kind: Kind::EnsureBuilder,
    };
    let Outcome::Accepted(pending) = store.admit(&admission).await.unwrap() else {
        panic!("fresh admission must be accepted");
    };
    let claimed = store
        .advance(&step(
            &pending,
            State::Running,
            "claimed",
            serde_json::Value::Null,
        ))
        .await
        .unwrap();
    store
        .advance(&step(
            &claimed,
            State::Running,
            "creation_storage_captured",
            storage_checkpoint(app, &lifecycle),
        ))
        .await
        .unwrap()
}

async fn fenced_lease_binding_contract(store: &dyn UserAppLifecycleStore) {
    let app = format!("fenced-bind-{}", uuid::Uuid::new_v4().simple());
    let running = running_storage_captured(store, &app).await;
    let receipt = kubernetes_receipt("original-uid");
    assert!(
        matches!(
            store.bind_fenced_operation_lease(&running, &receipt).await,
            Err(Error::VersionConflict)
        ),
        "a Running record is not the fence settler's to bind"
    );

    let fenced = store
        .advance(&step(
            &running,
            State::RecoveryRequired,
            "creation_confirmation_timed_out",
            running.checkpoint.clone(),
        ))
        .await
        .unwrap();
    store
        .bind_fenced_operation_lease(&fenced, &receipt)
        .await
        .unwrap();
    let context = UserAppExecutionContext {
        app_id: fenced.app_id.clone(),
        lifecycle_id: fenced.lifecycle_id.clone(),
        operation_id: fenced.operation_id.clone(),
        executor_id: "worker-A".into(),
        request_fingerprint: fenced.request_fingerprint.clone(),
    };
    let binding = store
        .get_operation_lease(&app, &fenced.operation_id)
        .await
        .unwrap()
        .expect("fenced binding");
    assert_eq!(binding.context, context);
    assert_eq!(binding.receipt, receipt);
    store
        .bind_fenced_operation_lease(&fenced, &receipt)
        .await
        .unwrap();
    assert!(
        matches!(
            store
                .bind_fenced_operation_lease(&fenced, &kubernetes_receipt("other-uid"))
                .await,
            Err(Error::VersionConflict)
        ),
        "a different binding is never replaced"
    );
    assert_eq!(
        store
            .get_operation_lease(&app, &fenced.operation_id)
            .await
            .unwrap(),
        Some(binding.clone())
    );

    let other_stage_app = format!("fenced-stage-{}", uuid::Uuid::new_v4().simple());
    let other_running = running_storage_captured(store, &other_stage_app).await;
    let other_stage = store
        .advance(&step(
            &other_running,
            State::RecoveryRequired,
            "runtime_updated",
            serde_json::Value::Null,
        ))
        .await
        .unwrap();
    assert!(
        matches!(
            store
                .bind_fenced_operation_lease(&other_stage, &kubernetes_receipt("stage-uid"))
                .await,
            Err(Error::VersionConflict)
        ),
        "only creation stages are settled through this binding"
    );
    assert!(
        store
            .get_operation_lease(&other_stage_app, &other_stage.operation_id)
            .await
            .unwrap()
            .is_none()
    );

    // 快照已过期（记录被并发推进过）：不落绑定，哪怕此刻还没有任何绑定。
    let stale_app = format!("fenced-stale-{}", uuid::Uuid::new_v4().simple());
    let stale_running = running_storage_captured(store, &stale_app).await;
    let stale_current = store
        .advance(&step(
            &stale_running,
            State::RecoveryRequired,
            "creation_confirmation_timed_out",
            stale_running.checkpoint.clone(),
        ))
        .await
        .unwrap();
    let mut stale_snapshot = stale_current.clone();
    stale_snapshot.revision -= 1;
    assert!(
        matches!(
            store
                .bind_fenced_operation_lease(&stale_snapshot, &kubernetes_receipt("stale-uid"))
                .await,
            Err(Error::VersionConflict)
        ),
        "a stale snapshot never binds"
    );
    assert!(
        store
            .get_operation_lease(&stale_app, &stale_current.operation_id)
            .await
            .unwrap()
            .is_none()
    );

    // 收束之前进程中断：绑定还在，记录未终态，不进终态扫描。
    assert!(
        store
            .scan_terminal_operation_leases(None, 16)
            .await
            .unwrap()
            .records
            .iter()
            .all(|record| record.context.operation_id != fenced.operation_id)
    );
    let settled = store
        .settle_fenced_operation(
            &fenced,
            &serde_json::json!({"kind": "live_builder", "fence": "retained_original"}),
            "physical state verified definite by recovery scanner",
        )
        .await
        .unwrap();
    assert_eq!(settled.state, State::Failed);
    // 收束之后：同一条绑定进入终态扫描，由扫描器重试释放。
    let scanned = store
        .scan_terminal_operation_leases(None, 16)
        .await
        .unwrap();
    assert!(
        scanned
            .records
            .iter()
            .any(|record| record.context.operation_id == fenced.operation_id),
        "a settled creation's receipt must be discoverable for release"
    );
    assert_eq!(
        store
            .get_operation_lease(&app, &fenced.operation_id)
            .await
            .unwrap(),
        Some(binding.clone()),
        "settlement itself does not drop the receipt"
    );
    store.forget_operation_lease(&binding).await.unwrap();
    assert!(
        store
            .get_operation_lease(&app, &fenced.operation_id)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn turso_fenced_lease_binding_contract() {
    let directory = tempfile::tempdir().unwrap();
    let path = std::path::absolute(directory.path().join("userapp.turso.db")).unwrap();
    let store = TursoUserAppStore::open_exclusive(&path).await.unwrap();
    fenced_lease_binding_contract(&store).await;
}

#[cfg(feature = "pg")]
#[tokio::test]
#[ignore = "requires RCODER_USERAPP_PG_TEST_DSN for an isolated PostgreSQL instance"]
async fn postgres_fenced_lease_binding_contract() {
    let dsn = std::env::var("RCODER_USERAPP_PG_TEST_DSN")
        .expect("explicit isolated PostgreSQL test DSN required");
    let mut admin = toasty::Db::builder().connect(&dsn).await.unwrap();
    let schema = format!("fenced_bind_{}", uuid::Uuid::new_v4().simple());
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
    fenced_lease_binding_contract(&store).await;
    store.shutdown().await.unwrap();
    toasty::sql::statement(format!("DROP SCHEMA {schema} CASCADE"))
        .exec(&mut admin)
        .await
        .unwrap();
}
