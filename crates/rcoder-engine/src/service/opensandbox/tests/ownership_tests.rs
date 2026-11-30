//! 温池 owner 只门控依赖本进程配置的收敛；认领与配置无关的回收继续工作。
//!
//! 滚动发布时新旧两个 rcoder 进程并存约半分钟，配置可能不一样（升修订号、改目标、关温池）：
//! 各按各的配置收敛同一个池子会互相拆台，所以只有持锁的 owner 才补池、裁超额、排旧修订。

use std::sync::Arc;
use std::time::Duration;

use shared_types::sandbox::OpensandboxInstanceState;

use super::{Harness, warm_ready};
use crate::service::test_support::MutableWarmPoolOwnership;

/// 非 owner 的补池器一轮都不跑：不补池。
#[tokio::test]
async fn a_non_owner_replenisher_does_not_spawn() {
    let h = Harness::warm(1).await;
    let ownership = Arc::new(MutableWarmPoolOwnership::default());
    let manager = h.reassemble_with_ownership(&Harness::warm_config(1), ownership);
    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(Arc::new(manager).run_replenisher(shutdown_rx));

    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(h.runtime.pod_count(), 0, "非 owner 不能补池");
    shutdown.send(()).expect("the replenisher is listening");
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("the replenisher stops")
        .expect("the replenisher never panics");
}

/// 非 owner 的回收器：不按本进程（旧）配置排"不再保温"的实例——那可能是新 owner 刚按新配置建的；
/// 但丢了 Pod 的保温实例是配置无关的事实，照收。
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

/// 关温池：旧进程还按旧配置补池的时候不能现在就把池子收空。等拿到所有权（旧进程放手了）再排，
/// 排干净才放开所有权。
#[tokio::test]
async fn a_disabled_pool_waits_for_ownership_before_draining() {
    let h = Harness::warm(1).await;
    let warm = warm_ready(&h, "w-disabled", 1).await;
    let mut off = Harness::warm_config(0);
    off.warm_pool.enabled = false;
    let ownership = Arc::new(MutableWarmPoolOwnership::default());
    let manager = h.reassemble_with_ownership(&off, ownership.clone());
    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(Arc::new(manager).run_replenisher(shutdown_rx));

    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        h.row(&warm.sandbox_id).await.desired_state,
        OpensandboxInstanceState::WarmReady,
        "另一个进程还持有池子：不能按本进程'温池关了'的配置去收"
    );
    assert_eq!(ownership.releases(), 0);

    ownership.set(true);
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("the owner drains the disabled pool and exits")
        .expect("the replenisher never panics");
    assert_eq!(
        h.row(&warm.sandbox_id).await.desired_state,
        OpensandboxInstanceState::Terminated
    );
    assert_eq!(ownership.releases(), 1, "排干净之后才放开所有权");
    drop(shutdown);
}

/// 启动对账不能收预算内的 Pending：滚动发布时它可能是另一个活着的进程正在建的（用户的 create）。
/// 过了预算的照收，回收器也会收。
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
