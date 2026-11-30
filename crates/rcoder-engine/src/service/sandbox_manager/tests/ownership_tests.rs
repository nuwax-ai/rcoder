//! 温池 owner 只门控后台收敛，不门控 create / 认领，也不阻断配置无关的回收；
//! 以及启动对账在"另一个 rcoder 进程可能还活着"时的手下留情。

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
    // 上一个进程停在建池途中的那一个也在排水之列
    let mut spawning = warm_row(
        "w-disabled-spawn",
        now_us(),
        SandboxInstanceState::Provisioning,
    );
    spawning.template_revision = 2;
    h.store.insert(spawning.clone());
    h.api.seed_pod(&spawning.pod_name);
    ownership.set(false);
    let (_shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(h.manager.clone().run_pool_replenisher(shutdown_rx, 10));

    tokio::time::sleep(Duration::from_millis(100)).await;
    for id in ["w-disabled-wait", "w-disabled-spawn"] {
        assert!(
            h.row(id).is_some_and(|row| !row.desired_state.terminal()),
            "另一个进程还持有池子：{id} 不能动"
        );
    }
    assert_eq!(ownership.releases(), 0, "没排水之前不能放开所有权");

    ownership.set(true);
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("owner drains the disabled pool")
        .expect("the replenisher never panics");
    for id in ["w-disabled-wait", "w-disabled-spawn"] {
        assert_eq!(
            h.row(id).expect("row").desired_state,
            SandboxInstanceState::Deleted,
            "{id}"
        );
    }
    assert_eq!(ownership.releases(), 1, "排干净之后放开所有权");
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
async fn a_non_owner_leaves_in_progress_warm_spawns_alone() {
    // 上一手 owner 的补池器正停在建池途中（Pod 还没排上）：非 owner 分不清它是死的还是有人在建，不能动
    let (h, ownership) = Harness::with_mutable_ownership(5, true).await;
    ownership.set(false);
    let mut spawning = warm_row(
        "w-someones-spawn",
        now_us() - 2,
        SandboxInstanceState::Provisioning,
    );
    spawning.template_revision = 2;
    h.store.insert(spawning.clone());
    h.api.seed_pod(&spawning.pod_name);
    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(h.manager.clone().run_pool_replenisher(shutdown_rx, 10));

    tokio::time::sleep(Duration::from_millis(200)).await;
    stop(shutdown, task).await;

    assert_eq!(
        h.row("w-someones-spawn").expect("row").desired_state,
        SandboxInstanceState::Provisioning,
        "非 owner 不能收别人正在建的保温实例"
    );
    assert!(h.api.pods().contains_key(&spawning.pod_name));
    assert!(h.api.created().is_empty());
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

/// 启动对账遇到"建了行却没有 Pod"的创建行：宽限之内的不动（滚动发布时另一个 rcoder 进程可能正停在
/// 建 Pod 的请求上，删了它的行，Pod 随后落下来就没人删了）；过了宽限的照收，上一个进程留下的不能拖。
#[tokio::test]
async fn restart_recovery_spares_only_creates_still_inside_the_pod_grace() {
    let h = Harness::new(5).await;
    for record in [
        user_row("u-fresh-create", 2, SandboxInstanceState::Provisioning),
        user_row("u-fresh-claimed", 2, SandboxInstanceState::Initializing),
        user_row("u-past-create", 60, SandboxInstanceState::Provisioning),
        user_row("u-past-claimed", 60, SandboxInstanceState::Initializing),
    ] {
        h.store.insert(record);
    }

    h.manager.recover_orphans().await;

    for id in ["u-fresh-create", "u-fresh-claimed"] {
        assert!(
            h.row(id).is_some_and(|row| !row.desired_state.terminal()),
            "宽限之内：{id} 可能是另一个进程正在建，先不动"
        );
    }
    for id in ["u-past-create", "u-past-claimed"] {
        assert_eq!(
            h.row(id).expect("row").desired_state,
            SandboxInstanceState::Deleted,
            "{id}"
        );
        assert_eq!(
            h.row(id).expect("row").failure_reason.as_deref(),
            Some("recovered: pod absent")
        );
    }
}

/// 用户租户的实例行：创建于 `age_seconds` 之前，到期时间在 `expires_in_seconds` 之后。
fn user_row(
    sandbox_id: &str,
    age_seconds: i64,
    state: SandboxInstanceState,
) -> shared_types::sandbox::SandboxInstanceRecord {
    shared_types::sandbox::SandboxInstanceRecord {
        tenant_id: "tenant-a".to_string(),
        key_id: "key-1".to_string(),
        pod_name: format!("e2b-{sandbox_id}"),
        idempotency_key: Some(format!("idem-{sandbox_id}")),
        created_at_us: now_us() - age_seconds * super::MICROS_PER_SECOND,
        ..warm_row(sandbox_id, now_us(), state)
    }
}
