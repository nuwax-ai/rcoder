//! 温池 owner 只门控后台收敛，不门控 create / 认领，也不阻断配置无关的回收。

use std::time::Duration;

use shared_types::sandbox::{
    CreateSandboxParams, SandboxE2b, SandboxInstanceState, SandboxPrincipal,
};

use super::{Harness, TEMPLATE, stop, wait_until, warm_row};

fn now_us() -> i64 {
    chrono::Utc::now().timestamp_micros()
}

#[tokio::test]
async fn a_non_owner_replenisher_neither_spawns_nor_drains() {
    let (h, ownership) = Harness::with_mutable_ownership(5, true).await;
    ownership.set(false);
    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(h.manager.clone().run_pool_replenisher(shutdown_rx, 10));

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(h.api.created().is_empty(), "非 owner 不能补池");
    assert!(h.store.rows().is_empty(), "非 owner 不能落补池行");
    stop(shutdown, task).await;
}

#[tokio::test]
async fn a_disabled_pool_waits_for_ownership_before_draining() {
    let (h, ownership) = Harness::with_mutable_ownership(5, false).await;
    let warm = warm_row("w-disabled-wait", now_us(), SandboxInstanceState::WarmReady);
    h.store.insert(warm.clone());
    h.api.seed_pod(&warm.pod_name);
    ownership.set(false);
    let (_shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(h.manager.clone().run_pool_replenisher(shutdown_rx, 10));

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        h.row("w-disabled-wait").expect("row").desired_state,
        SandboxInstanceState::WarmReady
    );
    ownership.set(true);
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("owner drains the disabled pool")
        .expect("the replenisher never panics");
    assert_eq!(
        h.row("w-disabled-wait").expect("row").desired_state,
        SandboxInstanceState::Deleted
    );
}

#[tokio::test]
async fn a_non_owner_reaper_still_collects_lost_pods_but_does_not_drain_stale_revisions() {
    let (h, ownership) = Harness::with_mutable_ownership(5, true).await;
    ownership.set(false);
    let mut stale = warm_row("w-stale-owner", now_us(), SandboxInstanceState::WarmReady);
    stale.template_revision = 2;
    h.store.insert(stale.clone());
    h.api.seed_pod(&stale.pod_name);
    let gone = warm_row("w-gone-owner", now_us(), SandboxInstanceState::WarmReady);
    h.store.insert(gone);

    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(h.manager.clone().run_reaper(shutdown_rx, 1));
    wait_until("the lost warm pod was reaped", || {
        h.row("w-gone-owner")
            .is_some_and(|row| row.desired_state == SandboxInstanceState::Deleted)
    })
    .await;
    stop(shutdown, task).await;

    assert_eq!(
        h.row("w-stale-owner").expect("row").desired_state,
        SandboxInstanceState::WarmReady,
        "非 owner 不能按本地旧配置排新修订"
    );
}

#[tokio::test]
async fn warm_claim_and_cold_fallback_do_not_require_ownership() {
    let (h, ownership) = Harness::with_mutable_ownership(1, true).await;
    ownership.set(false);
    let warm = warm_row(
        "w-claim-no-owner",
        now_us(),
        SandboxInstanceState::WarmReady,
    );
    h.store.insert(warm);

    let error = h
        .manager
        .create(
            &SandboxPrincipal::new("tenant-a", "key-1"),
            &CreateSandboxParams {
                template_id: TEMPLATE.to_string(),
                timeout_seconds: Some(60),
                env: Vec::new(),
                metadata: None,
                volume_mounts: Vec::new(),
                idempotency_key: None,
            },
        )
        .await
        .expect_err("the fake cold pod never becomes ready");

    assert!(matches!(
        error,
        shared_types::sandbox::SandboxApiError::Unavailable(_)
    ));
    assert_eq!(
        h.row("w-claim-no-owner").expect("row").desired_state,
        SandboxInstanceState::Deleted,
        "认领已经发生，失败后按既有语义回收"
    );
}

#[tokio::test]
async fn restart_recovery_does_not_delete_a_fresh_in_flight_create() {
    let h = Harness::new(5).await;
    let fresh = warm_row(
        "w-fresh-create",
        now_us(),
        SandboxInstanceState::Provisioning,
    );
    h.store.insert(fresh);

    h.manager.recover_orphans().await;
    assert_eq!(
        h.row("w-fresh-create").expect("row").desired_state,
        SandboxInstanceState::Provisioning
    );

    let mut old = warm_row(
        "w-fresh-create",
        now_us() - 1_000 * super::MICROS_PER_SECOND,
        SandboxInstanceState::Provisioning,
    );
    old.instance_revision = 1;
    h.store.insert(old);
    h.manager.recover_orphans().await;
    assert_eq!(
        h.row("w-fresh-create").expect("row").desired_state,
        SandboxInstanceState::Deleted
    );
}
