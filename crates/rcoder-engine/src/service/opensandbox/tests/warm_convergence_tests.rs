//! 温池的收敛：池子里少了一个就马上补、补池器停手时不留在途的行、回收器顺手收掉不该保温的实例。
//!
//! 都是 2026-11-30 在 31.45 上滚动发布十次之后补的（`specs/p1b-e2e/VERIFY-WARM.md` §4）。

use std::sync::Arc;
use std::time::{Duration, Instant};

use shared_types::sandbox::{
    OpensandboxControl, OpensandboxInstanceRecord, OpensandboxInstanceState,
};

use crate::config::OpensandboxSandboxConfig;

use super::super::warm::Backoff;
use super::super::warm::WARM_POOL_TENANT;
use super::super::warm::test_support::reconcile;
use super::{Harness, PodPlan, still_starting, warm_ready, warm_rows};

/// 补池周期设成 60 秒：几秒之内补上了，就说明补池器是被叫醒的，不是等到了下一个周期。
fn slow_config(target: u32) -> OpensandboxSandboxConfig {
    let mut config = Harness::warm_config(target);
    config.warm_pool.replenish_interval_seconds = 60;
    config
}

type Stop = tokio::sync::broadcast::Sender<()>;

/// 起一个补池器，返回叫停它的发送端。它的第一个周期立刻就跑（水位是满的，什么都不会做）。
fn start_replenisher(h: &Harness) -> (Stop, tokio::task::JoinHandle<()>) {
    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    (
        shutdown,
        tokio::spawn(h.manager.clone().run_replenisher(shutdown_rx)),
    )
}

/// 叫停补池器，等它退出。
async fn stop(shutdown: Stop, task: tokio::task::JoinHandle<()>) {
    shutdown.send(()).expect("the replenisher is listening");
    stopped(task).await;
}

async fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 等池子回到 `count` 个就绪的实例（最多 5 秒）。
async fn refilled(h: &Harness, count: usize) -> Vec<OpensandboxInstanceRecord> {
    wait_until("the pool was not refilled", || warm_rows(h).len() >= count).await;
    warm_rows(h)
}

async fn stopped(task: tokio::task::JoinHandle<()>) {
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the replenisher stops at once, not after the create budget")
        .expect("the replenisher task never panics");
}

/// 回收器收掉一个保温实例（闲置到期、在途的过了创建预算）之后，补池器马上补，不等下一个周期。
#[tokio::test]
async fn a_warm_instance_retired_by_the_reaper_is_replaced_at_once() {
    let h = Harness::with_config(slow_config(1)).await;
    // 上一个进程留下的"创建中"：过了创建预算才被回收器收走
    let overdue = still_starting(&h, "w-overdue").await;
    h.store.overdue_create("w-overdue");
    let (shutdown, task) = start_replenisher(&h);
    // 第一个周期：在建的算进水位，不补
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.store.all_rows().len(), 1, "没有多建");

    h.manager.sweep().await;
    assert_eq!(
        h.row("w-overdue").await.desired_state,
        OpensandboxInstanceState::Failed
    );
    let rows = refilled(&h, 1).await;
    assert_eq!(rows.len(), 1);
    assert_ne!(rows[0].sandbox_id, overdue.sandbox_id, "补上的是一个新的");

    // 闲置到期：同样马上补
    let idle = rows[0].sandbox_id.clone();
    h.store.expire_now(&idle);
    h.manager.sweep().await;
    assert_eq!(
        h.row(&idle).await.desired_state,
        OpensandboxInstanceState::Terminated
    );
    let rows = refilled(&h, 1).await;
    assert_eq!(rows.len(), 1);
    assert_ne!(rows[0].sandbox_id, idle);
    assert!(h.runtime.pod_of(&idle).is_none());
    assert_eq!(h.runtime.pod_count(), 1);

    stop(shutdown, task).await;
}

/// 认领落库之后出岔子（这里注入一次截止时间下调被拒）：那个实例回不了池子，补池器同样马上补。
#[tokio::test]
async fn a_failed_claim_is_replaced_at_once() {
    let h = Harness::with_config(slow_config(1)).await;
    let warm = warm_ready(&h, "w-broken", 1).await;
    let (shutdown, task) = start_replenisher(&h);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(warm_rows(&h).len(), 1);

    // Pod 还在、行也正常，认领落库之后下调截止时间那一步被 K8s 拒了：回收这个实例，回落冷启动。
    // （Pod 没了的情形在认领之前就跳过了，不落库也不收走，见 `warm_claim_tests`。）
    h.runtime.deadline_patch_errors(1);
    let view = h
        .manager
        .create(&h.principal, Harness::request("osb-base"))
        .await
        .expect("falls back to a cold start");
    assert_ne!(view.id, warm.sandbox_id);
    assert_eq!(
        h.row("w-broken").await.desired_state,
        OpensandboxInstanceState::Failed
    );

    let rows = refilled(&h, 1).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].tenant_id, WARM_POOL_TENANT, "补的是保温实例");

    stop(shutdown, task).await;
}

/// 关池排水也收还在建的保温实例：另一个进程补到一半停下的（进程被强行结束，或者它已经丢了
/// 所有权），没有会再推进它，留着要占到创建预算。
#[tokio::test]
async fn a_disabled_pool_drains_an_in_progress_warm_spawn() {
    let h = Harness::warm(1).await;
    still_starting(&h, "w-spawning").await;
    let mut off = Harness::warm_config(0);
    off.warm_pool.enabled = false;
    let manager = Arc::new(h.reassemble(&off));

    let (_shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    tokio::time::timeout(Duration::from_secs(5), manager.run_replenisher(shutdown_rx))
        .await
        .expect("the disabled pool drains and exits");

    let row = h.row("w-spawning").await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Failed);
    assert_eq!(
        row.failure_reason.as_deref(),
        Some("creation interrupted by a restart")
    );
    assert!(h.runtime.pod_of("w-spawning").is_none());
}

/// 不再该保温的实例（温池关了、模板升了修订号）回收器也收：补池器在温池关着时只扫一次，
/// 上一个进程停手前建的那一个不该再占一个闲置窗口。
#[tokio::test]
async fn the_reaper_retires_warm_instances_that_no_longer_belong_to_the_pool() {
    let off = Harness::with_config(Harness::warm_config(0)).await;
    warm_ready(&off, "w-leftover", 1).await;
    off.manager.sweep().await;
    let row = off.row("w-leftover").await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Terminated);
    assert_eq!(row.failure_reason, None, "不是失败");
    assert!(off.runtime.pod_of("w-leftover").is_none());

    // 模板升了修订号：旧修订的立刻收，新修订的不动
    let mut bumped = Harness::warm_config(1);
    bumped.templates[0].revision = 2;
    let bumped = Harness::with_config(bumped).await;
    warm_ready(&bumped, "w-old-revision", 1).await;
    warm_ready(&bumped, "w-new-revision", 2).await;
    bumped.manager.sweep().await;
    assert_eq!(
        bumped.row("w-old-revision").await.desired_state,
        OpensandboxInstanceState::Terminated
    );
    assert_eq!(
        bumped.row("w-new-revision").await.desired_state,
        OpensandboxInstanceState::WarmReady
    );
    assert_eq!(bumped.runtime.pod_count(), 1);
}

/// 补池器收到停止信号时正好在等就绪：在建的那个当场收尾（Failed、Pod 收走），补池器随即退出，
/// 不给下一个进程留一条占着创建预算的"创建中"。创建预算是 8 秒，不等它。
#[tokio::test]
async fn a_spawn_waiting_for_its_pod_is_closed_when_the_replenisher_stops() {
    let h = Harness::with_config(slow_config(1)).await;
    // Pod 一直没排上（调度器也没报放不下）：要等满创建预算才会自己放弃
    h.runtime.plan(PodPlan::Pending);
    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(h.manager.clone().run_replenisher(shutdown_rx));
    wait_until("the in-flight spawn did not create its pod", || {
        h.store.all_rows().len() == 1 && h.runtime.pod_count() == 1
    })
    .await;

    shutdown.send(()).expect("the replenisher is listening");
    stopped(task).await;

    let row = h.row_of_only().await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Failed);
    assert_eq!(
        row.failure_reason.as_deref(),
        Some("creation interrupted by a restart")
    );
    assert_eq!(row.tenant_id, WARM_POOL_TENANT, "还没被任何人认领");
    assert!(h.runtime.pod_of(&row.sandbox_id).is_none(), "Pod 收走");
    assert!(warm_rows(&h).is_empty());
}

/// 停止信号落在"建 Pod 的请求还没返回"的时候：等 Pod 建出来再收——请求中途放手的话，
/// Pod 可能随后才落库，那时已经没有人会删它。
#[tokio::test]
async fn a_stop_during_pod_creation_waits_for_the_pod_and_then_closes_it() {
    let h = Harness::with_config(slow_config(1)).await;
    h.runtime.plan(PodPlan::Pending);
    h.runtime.hold_creates();
    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(h.manager.clone().run_replenisher(shutdown_rx));
    wait_until("the replenisher did not insert the row", || {
        h.store.all_rows().len() == 1
    })
    .await;
    assert_eq!(h.runtime.pod_count(), 0, "建 Pod 的请求还挂着");

    shutdown.send(()).expect("the replenisher is listening");
    wait_until("the stop signal did not reach the replenisher", || {
        h.manager.warm_spawns_stopped()
    })
    .await;
    assert!(
        !task.is_finished(),
        "Pod 还没建出来：补池器不放手，等着这一段做完"
    );
    h.runtime.release_creates();
    stopped(task).await;

    let row = h.row_of_only().await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Failed);
    assert_eq!(
        row.failure_reason.as_deref(),
        Some("creation interrupted by a restart")
    );
    // Pod 确实建出来过，又被收走了
    let deleted = h.runtime.state.lock().unwrap().deleted.clone();
    assert_eq!(deleted, vec![row.pod_name.clone()]);
    assert_eq!(h.runtime.pod_count(), 0);
}

#[tokio::test]
async fn the_reaper_cleans_up_a_warm_instance_whose_pod_was_preempted() {
    let h = Harness::warm(1).await;
    warm_ready(&h, "w-preempted", 1).await;
    h.runtime.forget_pod("w-preempted");

    h.manager.sweep().await;

    let row = h.row("w-preempted").await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Failed);
    assert_eq!(
        row.failure_reason.as_deref(),
        Some("warm instance lost its pod")
    );
    assert!(h.runtime.pod_of("w-preempted").is_none());
}

#[tokio::test]
async fn the_reaper_keeps_a_warm_instance_whose_pod_is_running() {
    let h = Harness::warm(1).await;
    warm_ready(&h, "w-healthy", 1).await;

    h.manager.sweep().await;

    assert_eq!(
        h.row("w-healthy").await.desired_state,
        OpensandboxInstanceState::WarmReady
    );
    assert!(h.runtime.pod_of("w-healthy").is_some());
}

#[tokio::test]
async fn warm_pods_get_the_configured_priority_class() {
    let mut config = Harness::warm_config(1);
    config.warm_pool.priority_class_name = Some("nuwax-warm-pool".to_string());
    let h = Harness::with_config(config).await;

    reconcile(&h.manager, &mut Backoff::default()).await;

    let warm = warm_rows(&h);
    assert_eq!(warm.len(), 1);
    let pod = h.runtime.pod_of(&warm[0].sandbox_id).expect("pod");
    assert_eq!(
        pod.pod.priority_class_name.as_deref(),
        Some("nuwax-warm-pool")
    );
}

#[tokio::test]
async fn cold_start_pods_do_not_get_the_warm_priority_class() {
    let mut config = Harness::warm_config(1);
    config.warm_pool.priority_class_name = Some("nuwax-warm-pool".to_string());
    let h = Harness::with_config(config).await;

    // 没有跑补池器：池子空，create 走冷启动
    let sandbox_id = h.create_ok().await;
    let pod = h.runtime.pod_of(&sandbox_id).expect("pod");
    assert!(pod.pod.priority_class_name.is_none());
}
