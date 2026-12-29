//! 操作记录在真实 PG 上的往返与 CAS。需要可破坏的 PG（`RCODER_PG_TEST_DSN`），
//! 未设置时跳过。
#![cfg(all(test, feature = "pg"))]

use super::reconcile::PgReconcileStore;
use crate::pg::test_support;
use chrono::Utc;
use shared_types::{
    ReconcileOperationKind, ReconcileOperationRecord, ReconcileOperationStatus,
    ReconcileOperationStore, ReconcileStoreError,
};

fn record(id: &str) -> ReconcileOperationRecord {
    ReconcileOperationRecord {
        operation_id: id.into(),
        kind: ReconcileOperationKind::Execute,
        status: ReconcileOperationStatus::Running,
        revision: 1,
        params: serde_json::json!({"dry_run": false}),
        requested_at: Utc::now(),
        started_at: Some(Utc::now()),
        finished_at: None,
        updated_at: Utc::now(),
        target_images: Default::default(),
        items: Vec::new(),
    }
}

#[tokio::test]
async fn pg_reconcile_operations_round_trip_with_cas_heartbeat_and_prune() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let database = test_support::database(&dsn).await;
    let store = PgReconcileStore::new(database);
    let id = format!("op-{}", uuid::Uuid::new_v4().simple());

    store.insert(&record(&id)).await.unwrap();
    let loaded = store.get(&id).await.unwrap().expect("inserted record");
    assert_eq!(loaded.operation_id, id);
    assert_eq!(loaded.revision, 1);
    assert_eq!(loaded.summary().total, 0);

    let mut updated = loaded.clone();
    updated.status = ReconcileOperationStatus::Succeeded;
    assert_eq!(store.save(&updated).await.unwrap(), 2);
    let stale = store.save(&updated).await.expect_err("revision 1 is gone");
    assert!(matches!(stale, ReconcileStoreError::Conflict(_)), "{stale}");
    assert!(
        store
            .get(&id)
            .await
            .unwrap()
            .is_some_and(|row| row.revision == 2)
    );

    let running_id = format!("op-{}", uuid::Uuid::new_v4().simple());
    store.insert(&record(&running_id)).await.unwrap();
    let running = store.running().await.unwrap();
    assert!(
        running.iter().any(|row| row.operation_id == running_id),
        "a running record is listed"
    );
    store.touch(&running_id).await.unwrap();
    let touched = store.get(&running_id).await.unwrap().expect("still there");
    assert_eq!(touched.revision, 1, "touch does not move the revision");
    assert!(touched.updated_at > loaded.updated_at);

    // 只清理非运行记录。把已结束那条的更新时间拨回保留期之前再保存。
    let mut old = store.get(&id).await.unwrap().expect("finished record");
    old.updated_at = Utc::now() - chrono::Duration::days(31);
    store.save(&old).await.unwrap();

    let pruned = store
        .prune(Utc::now() - chrono::Duration::days(30))
        .await
        .unwrap();

    assert_eq!(pruned, 1, "only the old finished record is deleted");
    assert!(store.get(&id).await.unwrap().is_none());
    assert!(
        store.get(&running_id).await.unwrap().is_some(),
        "running records stay"
    );
}
