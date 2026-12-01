//! 温池 owner 只门控依赖本进程配置的收敛；认领与配置无关的回收继续工作。
//!
//! 滚动发布时新旧两个 rcoder 进程并存约半分钟，配置可能不一样（升修订号、改目标、关温池）：
//! 各按各的配置收敛同一个池子会互相拆台，所以只有持锁的 owner 才补池、裁超额、排旧修订。

use std::sync::Arc;
use std::time::{Duration, Instant};

use shared_types::sandbox::OpensandboxInstanceState;

use super::super::warm::Backoff;
use super::super::warm::WARM_POOL_TENANT;
use super::super::warm::test_support::reconcile;
use super::{Harness, IMAGE, warm_ready, warm_rows};
use crate::config::{OpensandboxSandboxConfig, OpensandboxTemplateSeed};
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

/// 一轮进行中丢了所有权的用例。一轮可能跑好几分钟（补一个实例要等 Pod 就绪），只在开头看一次所有权
/// 挡不住这种情形：从第一次回收（或第一次建出 Pod）之后起本进程不再是 owner。
fn lose_ownership_after_the_first_kill(h: &Harness, ownership: &Arc<MutableWarmPoolOwnership>) {
    let ownership = Arc::clone(ownership);
    h.runtime.after_next_delete(move || ownership.set(false));
}

/// 两个模板各保温 1 个的配置。
fn two_target_config() -> OpensandboxSandboxConfig {
    let mut config = Harness::warm_config(1);
    config.templates.push(OpensandboxTemplateSeed {
        template_id: "osb-second".to_string(),
        image: IMAGE.to_string(),
        enabled: true,
        warm_target: 1,
        ..Default::default()
    });
    config
}

/// 补池器的一轮进行中丢了所有权：已经发出去的那一步做完，这一轮剩下的排水不再发起，也不再补池。
#[tokio::test]
async fn a_pass_that_loses_ownership_midway_stops_draining() {
    let h = Harness::warm(1).await;
    warm_ready(&h, "w-lost-a", 2).await;
    warm_ready(&h, "w-lost-b", 2).await;
    let ownership = Arc::new(MutableWarmPoolOwnership::default());
    let manager = h.reassemble_with_ownership(&Harness::warm_config(1), ownership.clone());
    ownership.set(true);
    lose_ownership_after_the_first_kill(&h, &ownership);

    reconcile(&manager, &mut Backoff::default()).await;

    assert_eq!(
        h.row("w-lost-a").await.desired_state,
        OpensandboxInstanceState::Terminated,
        "已经发出去的那一步做完"
    );
    assert_eq!(
        h.row("w-lost-b").await.desired_state,
        OpensandboxInstanceState::WarmReady,
        "丢了所有权之后不再发起"
    );
    assert!(h.runtime.pod_of("w-lost-b").is_some());
    assert_eq!(h.runtime.pod_count(), 1, "也不再补池");
}

#[tokio::test]
async fn a_pass_that_loses_ownership_midway_stops_trimming() {
    let h = Harness::warm(1).await;
    // 目标 1 个，池子里有 3 个：先裁掉到期最近的两个
    for index in 1..=3 {
        warm_ready(&h, &format!("w-trim-{index}"), 1).await;
    }
    let ownership = Arc::new(MutableWarmPoolOwnership::default());
    let manager = h.reassemble_with_ownership(&Harness::warm_config(1), ownership.clone());
    ownership.set(true);
    lose_ownership_after_the_first_kill(&h, &ownership);

    reconcile(&manager, &mut Backoff::default()).await;

    assert_eq!(
        h.row("w-trim-1").await.desired_state,
        OpensandboxInstanceState::Terminated
    );
    for index in [2, 3] {
        assert_eq!(
            h.row(&format!("w-trim-{index}")).await.desired_state,
            OpensandboxInstanceState::WarmReady,
            "w-trim-{index}: 丢了所有权之后不再裁"
        );
    }
    assert_eq!(h.runtime.pod_count(), 2);
}

/// 一个保温实例刚建出来、还没等到就绪时丢了所有权：等到一半的那个照常建完进池，这一轮不再开第二个。
#[tokio::test]
async fn an_in_flight_spawn_finishes_but_no_further_spawn_starts_after_ownership_is_lost() {
    let h = Harness::warm(1).await;
    let config = two_target_config();
    let ownership = Arc::new(MutableWarmPoolOwnership::default());
    let manager = h.reassemble_with_ownership(&config, ownership.clone());
    manager.seed_registry(&config).await.expect("seed");
    ownership.set(true);
    let flag = Arc::clone(&ownership);
    h.runtime.after_next_create(move || flag.set(false));

    reconcile(&manager, &mut Backoff::default()).await;

    assert_eq!(h.runtime.pod_count(), 1, "只建了轮到的第一个");
    let rows = warm_rows(&h);
    assert_eq!(rows.len(), 1, "等到一半的那个照常建完，别的没有再建");
    assert_eq!(rows[0].template_id, "osb-base");
    assert_eq!(rows[0].tenant_id, WARM_POOL_TENANT);
}

/// 同一个模板要补两个，第一个刚建出来就丢了所有权：等到一半的那个照常建完，第二个不再开。
#[tokio::test]
async fn a_second_spawn_for_the_same_template_does_not_start_after_ownership_is_lost() {
    let h = Harness::warm(2).await;
    let ownership = Arc::new(MutableWarmPoolOwnership::default());
    let manager = h.reassemble_with_ownership(&Harness::warm_config(2), ownership.clone());
    ownership.set(true);
    let flag = Arc::clone(&ownership);
    h.runtime.after_next_create(move || flag.set(false));

    reconcile(&manager, &mut Backoff::default()).await;

    assert_eq!(h.runtime.pod_count(), 1, "第二个没有再开");
    assert_eq!(warm_rows(&h).len(), 1, "等到一半的那个照常建完");
}

/// 回收器的一轮进行中丢了所有权：按保温清单排旧修订的动作不再发起；Pod 丢了是配置无关的事实，照收。
#[tokio::test]
async fn a_sweep_that_loses_ownership_midway_stops_draining_but_still_collects_lost_pods() {
    let h = Harness::warm(1).await;
    warm_ready(&h, "w-sweep-a", 2).await;
    warm_ready(&h, "w-sweep-b", 2).await;
    warm_ready(&h, "w-sweep-gone", 1).await;
    h.runtime.forget_pod("w-sweep-gone");
    let ownership = Arc::new(MutableWarmPoolOwnership::default());
    let manager = h.reassemble_with_ownership(&Harness::warm_config(1), ownership.clone());
    ownership.set(true);
    lose_ownership_after_the_first_kill(&h, &ownership);

    manager.sweep().await;

    assert_eq!(
        h.row("w-sweep-a").await.desired_state,
        OpensandboxInstanceState::Terminated
    );
    assert_eq!(
        h.row("w-sweep-b").await.desired_state,
        OpensandboxInstanceState::WarmReady,
        "丢了所有权之后不再按保温清单排旧修订"
    );
    assert!(h.runtime.pod_of("w-sweep-b").is_some());
    assert_eq!(
        h.row("w-sweep-gone").await.desired_state,
        OpensandboxInstanceState::Failed
    );
}

/// 关温池后的排水排到一半丢了所有权：剩下的留给接手的那个进程，不放开、不硬排；
/// 等本进程重新成为 owner 再排完。
#[tokio::test]
async fn a_disabled_pool_drain_that_loses_ownership_midway_waits_to_own_the_pool_again() {
    let h = Harness::warm(1).await;
    warm_ready(&h, "w-off-a", 1).await;
    warm_ready(&h, "w-off-b", 1).await;
    let mut off = Harness::warm_config(0);
    off.warm_pool.enabled = false;
    let ownership = Arc::new(MutableWarmPoolOwnership::default());
    let manager = h.reassemble_with_ownership(&off, ownership.clone());
    ownership.set(true);
    lose_ownership_after_the_first_kill(&h, &ownership);

    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(Arc::new(manager).run_replenisher(shutdown_rx));
    let deadline = Instant::now() + Duration::from_secs(5);
    while h.row("w-off-a").await.desired_state != OpensandboxInstanceState::Terminated {
        assert!(
            Instant::now() < deadline,
            "the first warm instance was not drained"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        h.row("w-off-b").await.desired_state,
        OpensandboxInstanceState::WarmReady,
        "丢了所有权之后剩下的不排"
    );
    assert_eq!(ownership.releases(), 0);

    ownership.set(true);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the owner finishes the drain and exits")
        .expect("the replenisher never panics");
    assert_eq!(
        h.row("w-off-b").await.desired_state,
        OpensandboxInstanceState::Terminated
    );
    assert_eq!(ownership.releases(), 1, "排干净之后才放开所有权");
    drop(shutdown);
}

/// 最后一个实例收完之后、放开所有权之前锁丢了：不放开（锁已经不是自己的，放开会动到新的 owner），
/// 等重新成为 owner、确认排干净再放开。
#[tokio::test]
async fn a_disabled_pool_drain_does_not_release_ownership_lost_after_the_last_kill() {
    let h = Harness::warm(1).await;
    warm_ready(&h, "w-off-only", 1).await;
    let mut off = Harness::warm_config(0);
    off.warm_pool.enabled = false;
    let ownership = Arc::new(MutableWarmPoolOwnership::default());
    let manager = h.reassemble_with_ownership(&off, ownership.clone());
    ownership.set(true);
    lose_ownership_after_the_first_kill(&h, &ownership);

    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(Arc::new(manager).run_replenisher(shutdown_rx));
    let deadline = Instant::now() + Duration::from_secs(5);
    while h.row("w-off-only").await.desired_state != OpensandboxInstanceState::Terminated {
        assert!(
            Instant::now() < deadline,
            "the only warm instance was not drained"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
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
