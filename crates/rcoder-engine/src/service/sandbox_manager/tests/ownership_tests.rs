//! 温池 owner 只门控后台收敛，不门控 create / 认领，也不阻断配置无关的回收；
//! 以及启动对账在"另一个 rcoder 进程可能还活着"时的手下留情。

use std::sync::Arc;
use std::time::Duration;

use shared_types::sandbox::{
    CreateSandboxParams, SandboxE2b, SandboxInstanceState, SandboxPrincipal,
};

use super::{Harness, MICROS_PER_SECOND, TEMPLATE, stop, wait_until, warm_row};
use crate::service::test_support::MutableWarmPoolOwnership;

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

fn state_of(h: &Harness, sandbox_id: &str) -> SandboxInstanceState {
    h.row(sandbox_id).expect("row").desired_state
}

/// 带着 Pod 的保温实例；修订不是当前的那一个的话，它就是这一轮要排掉的旧实例。
async fn warm(h: &Harness, sandbox_id: &str, revision: i64, created_at_us: i64) -> String {
    let mut record = warm_row(sandbox_id, created_at_us, SandboxInstanceState::WarmReady);
    record.template_revision = revision;
    let pod_name = record.pod_name.clone();
    h.store.insert(record);
    h.api.seed_pod(&pod_name);
    pod_name
}

/// 锁会话恰好在第一次回收之后断开，另一个进程接了手：从那一刻起本进程不再是 owner。
/// 一轮可能跑好几分钟，只在开头看一次所有权挡不住这种情形。
fn lose_ownership_after_the_first_kill(h: &Harness, ownership: &Arc<MutableWarmPoolOwnership>) {
    let ownership = Arc::clone(ownership);
    h.api.after_next_delete(move || ownership.set(false));
}

/// 补池器的一轮进行中丢了所有权：已经发出去的那一步做完，这一轮剩下的排水不再发起，也不再补池。
#[tokio::test]
async fn a_pass_that_loses_ownership_midway_stops_draining() {
    let (h, ownership) = Harness::with_mutable_ownership(5, true).await;
    let now = now_us();
    warm(&h, "w-lost-a", 2, now).await;
    let kept_pod = warm(&h, "w-lost-b", 2, now).await;
    lose_ownership_after_the_first_kill(&h, &ownership);

    h.manager.replenish_once().await;

    assert_eq!(
        state_of(&h, "w-lost-a"),
        SandboxInstanceState::Deleted,
        "已经发出去的那一步做完"
    );
    assert_eq!(
        state_of(&h, "w-lost-b"),
        SandboxInstanceState::WarmReady,
        "丢了所有权之后不再发起"
    );
    assert!(h.api.pods().contains_key(&kept_pod));
    assert!(h.api.created().is_empty(), "也不再补池");
}

#[tokio::test]
async fn a_pass_that_loses_ownership_midway_stops_trimming() {
    let (h, ownership) = Harness::with_mutable_ownership(5, true).await;
    let now = now_us();
    // 目标 1 个，池子里有 3 个：先裁掉到期最近的两个
    for (index, age_seconds) in [300, 200, 100].into_iter().enumerate() {
        warm(
            &h,
            &format!("w-trim-{}", index + 1),
            1,
            now - age_seconds * MICROS_PER_SECOND,
        )
        .await;
    }
    lose_ownership_after_the_first_kill(&h, &ownership);

    h.manager.replenish_once().await;

    assert_eq!(state_of(&h, "w-trim-1"), SandboxInstanceState::Deleted);
    for id in ["w-trim-2", "w-trim-3"] {
        assert_eq!(
            state_of(&h, id),
            SandboxInstanceState::WarmReady,
            "{id}: 丢了所有权之后不再裁"
        );
        assert!(
            h.api.pods().contains_key(&format!("e2b-warm-{id}")),
            "{id}: Pod 也在"
        );
    }
    assert!(h.api.created().is_empty());
}

/// owner 的一轮开头收掉遗留的在建保温实例，收完才发现所有权已经丢了：这一轮不再补。
#[tokio::test]
async fn a_pass_that_loses_ownership_midway_does_not_spawn() {
    let (h, ownership) = Harness::with_mutable_ownership(5, true).await;
    let abandoned = warm_row(
        "w-abandoned-lost",
        now_us() - 3 * MICROS_PER_SECOND,
        SandboxInstanceState::Provisioning,
    );
    h.store.insert(abandoned.clone());
    h.api.seed_pod(&abandoned.pod_name);
    lose_ownership_after_the_first_kill(&h, &ownership);

    h.manager.replenish_once().await;

    assert_eq!(
        state_of(&h, "w-abandoned-lost"),
        SandboxInstanceState::Deleted
    );
    assert!(
        h.api.created().is_empty(),
        "收掉它之后已经不是 owner 了：这一轮不再补"
    );
}

/// 一个保温实例刚建出来、还没等到就绪时丢了所有权：等到一半的那个照常建完进池，这一轮不再开第二个。
#[tokio::test]
async fn an_in_flight_spawn_finishes_but_no_further_spawn_starts_after_ownership_is_lost() {
    let (h, ownership) = Harness::with_mutable_ownership(5, true).await;
    h.seed_template("tpl-b", 1, true, 1).await;
    h.api.new_pods_become_running();
    let flag = Arc::clone(&ownership);
    h.api.after_next_create(move || flag.set(false));

    h.manager.replenish_once().await;

    assert_eq!(h.api.created().len(), 1, "只建了轮到的第一个");
    let rows = h.store.rows();
    assert_eq!(rows.len(), 1, "等到一半的那个照常建完，别的没有再建");
    assert_eq!(rows[0].template_id, TEMPLATE);
    assert_eq!(
        rows[0].desired_state,
        SandboxInstanceState::WarmReady,
        "已经发出去的那一步做完"
    );
}

/// 一轮开头收遗留的在建保温实例，收到第二个才发现所有权已经丢了：第二个不再收，也不补池。
#[tokio::test]
async fn a_pass_that_loses_ownership_midway_leaves_the_other_abandoned_spawn_alone() {
    let (h, ownership) = Harness::with_mutable_ownership(5, true).await;
    for id in ["w-abandoned-a", "w-abandoned-b"] {
        let record = warm_row(
            id,
            now_us() - 3 * MICROS_PER_SECOND,
            SandboxInstanceState::Provisioning,
        );
        h.store.insert(record.clone());
        h.api.seed_pod(&record.pod_name);
    }
    lose_ownership_after_the_first_kill(&h, &ownership);

    h.manager.replenish_once().await;

    assert_eq!(state_of(&h, "w-abandoned-a"), SandboxInstanceState::Deleted);
    assert_eq!(
        state_of(&h, "w-abandoned-b"),
        SandboxInstanceState::Provisioning,
        "丢了所有权之后不再发起"
    );
    assert!(h.api.pods().contains_key("e2b-warm-w-abandoned-b"));
    assert!(h.api.created().is_empty());
}

/// 最后一个实例收完之后、放开所有权之前锁丢了：不放开（锁已经不是自己的，放开会动到新的 owner），
/// 等重新成为 owner、确认排干净再放开。
#[tokio::test]
async fn a_disabled_pool_drain_does_not_release_ownership_lost_after_the_last_kill() {
    let (h, ownership) = Harness::with_mutable_ownership(5, false).await;
    warm(&h, "w-off-only", 1, now_us()).await;
    lose_ownership_after_the_first_kill(&h, &ownership);

    let (_shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(h.manager.clone().run_pool_replenisher(shutdown_rx, 10));
    wait_until("the only warm instance was drained", || {
        state_of(&h, "w-off-only") == SandboxInstanceState::Deleted
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        ownership.releases(),
        0,
        "排干净了，但锁在放开之前丢了：不能替新的 owner 放开它"
    );

    ownership.set(true);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the owner confirms the drain and exits")
        .expect("the replenisher never panics");
    assert_eq!(ownership.releases(), 1, "重新成为 owner 之后才放开");
}

/// 回收器的一轮进行中丢了所有权：按保温清单排旧修订的动作不再发起；Pod 丢了是配置无关的事实，照收。
#[tokio::test]
async fn a_reaper_pass_that_loses_ownership_midway_stops_draining_but_still_collects_lost_pods() {
    let (h, ownership) = Harness::with_mutable_ownership(5, true).await;
    let now = now_us();
    warm(&h, "w-reap-a", 2, now).await;
    let kept_pod = warm(&h, "w-reap-b", 2, now).await;
    h.store.insert(warm_row(
        "w-reap-gone",
        now,
        SandboxInstanceState::WarmReady,
    ));
    lose_ownership_after_the_first_kill(&h, &ownership);

    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(h.manager.clone().run_reaper(shutdown_rx, 1));
    wait_until("the lost warm pod was collected", || {
        h.row("w-reap-gone")
            .is_some_and(|row| row.desired_state == SandboxInstanceState::Deleted)
    })
    .await;
    stop(shutdown, task).await;

    assert_eq!(state_of(&h, "w-reap-a"), SandboxInstanceState::Deleted);
    assert_eq!(
        state_of(&h, "w-reap-b"),
        SandboxInstanceState::WarmReady,
        "丢了所有权之后不再按保温清单排旧修订"
    );
    assert!(h.api.pods().contains_key(&kept_pod));
}

/// 关温池后的排水排到一半丢了所有权：剩下的留给接手的那个进程，不放开、不硬排；
/// 等本进程重新成为 owner 再排完。
#[tokio::test]
async fn a_disabled_pool_drain_that_loses_ownership_midway_waits_to_own_the_pool_again() {
    let (h, ownership) = Harness::with_mutable_ownership(5, false).await;
    let now = now_us();
    warm(&h, "w-off-a", 1, now).await;
    let kept_pod = warm(&h, "w-off-b", 1, now).await;
    lose_ownership_after_the_first_kill(&h, &ownership);

    let (_shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(h.manager.clone().run_pool_replenisher(shutdown_rx, 10));
    wait_until("the first warm instance was drained", || {
        state_of(&h, "w-off-a") == SandboxInstanceState::Deleted
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        state_of(&h, "w-off-b"),
        SandboxInstanceState::WarmReady,
        "丢了所有权之后剩下的不排"
    );
    assert!(h.api.pods().contains_key(&kept_pod));
    assert_eq!(ownership.releases(), 0);

    ownership.set(true);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the owner finishes the drain and exits")
        .expect("the replenisher never panics");
    assert_eq!(state_of(&h, "w-off-b"), SandboxInstanceState::Deleted);
    assert_eq!(ownership.releases(), 1, "排干净之后才放开所有权");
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
        created_at_us: now_us() - age_seconds * MICROS_PER_SECOND,
        ..warm_row(sandbox_id, now_us(), state)
    }
}
