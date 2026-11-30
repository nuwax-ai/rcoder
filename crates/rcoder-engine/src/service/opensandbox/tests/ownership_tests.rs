//! 温池 owner 只门控依赖本进程配置的收敛；认领与配置无关的回收继续工作。

use std::sync::Arc;
use std::time::Duration;

use shared_types::sandbox::OpensandboxInstanceState;

use super::{Harness, warm_ready};
use crate::service::test_support::MutableWarmPoolOwnership;

#[tokio::test]
async fn a_non_owner_replenisher_does_not_spawn() {
    let h = Harness::warm(1).await;
    let ownership = Arc::new(MutableWarmPoolOwnership::default());
    let manager = h.reassemble_with_ownership(&Harness::warm_config(1), ownership);
    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(Arc::new(manager).run_replenisher(shutdown_rx));

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(h.runtime.pod_count(), 0, "非 owner 不能补池");
    shutdown.send(()).expect("the replenisher is listening");
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("the replenisher stops")
        .expect("the replenisher never panics");
}

#[tokio::test]
async fn a_non_owner_sweep_skips_stale_revisions_but_still_collects_lost_pods() {
    let h = Harness::warm(1).await;
    let stale = warm_ready(&h, "w-owner-stale", 2).await;
    let gone = warm_ready(&h, "w-owner-gone", 1).await;
    h.runtime.forget_pod("w-owner-gone");
    let ownership = Arc::new(MutableWarmPoolOwnership::default());
    let manager = h.reassemble_with_ownership(&Harness::warm_config(1), ownership);

    manager.sweep().await;

    assert_eq!(
        h.row(&stale.sandbox_id).await.desired_state,
        OpensandboxInstanceState::WarmReady
    );
    assert_eq!(
        h.row(&gone.sandbox_id).await.desired_state,
        OpensandboxInstanceState::Failed
    );
}

#[tokio::test]
async fn restart_recovery_leaves_a_fresh_pending_create_to_its_owner() {
    let h = Harness::new(8, 1).await;
    let fresh = h.pending("p-fresh-owner").await;
    let ownership = Arc::new(MutableWarmPoolOwnership::default());
    let manager = h.reassemble_with_ownership(&Harness::config(8, 1), ownership);

    manager.recover().await;
    assert_eq!(
        h.row(&fresh.sandbox_id).await.desired_state,
        OpensandboxInstanceState::Pending
    );

    h.store.overdue_create(&fresh.sandbox_id);
    manager.recover().await;
    assert_eq!(
        h.row(&fresh.sandbox_id).await.desired_state,
        OpensandboxInstanceState::Failed
    );
}
