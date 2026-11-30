//! 回收器收掉"创建途中被丢下"的实例：还停在 Provisioning，但早就超过了创建预算——创建它的进程在创建途中
//! 退出（关机时被掐的补池、超过关机截止时刻的 create）。以前只有进程启动时的对账管这件事，之后留下的没人收：
//! 回收器的到期扫描不含 Provisioning，Pod 要跑到自己的截止时间才被 K8s 杀掉，那一行还要等下一次重启才终态化。

use std::time::Duration;

use shared_types::sandbox::{SandboxInstanceRecord, SandboxInstanceState};

use super::{Harness, MICROS_PER_SECOND, stop, wait_until, warm_row};

const CREATE_READY_TIMEOUT_SECONDS: u64 = 5;
/// 创建预算之外的余量，与编排核心里的一致。
const CREATION_GRACE_SECONDS: i64 = 120;
/// 从建行到"算作被丢下"的秒数：创建预算 + 余量。
const OVERDUE_AFTER_SECONDS: i64 = CREATE_READY_TIMEOUT_SECONDS as i64 + CREATION_GRACE_SECONDS;

fn created_seconds_ago(age_seconds: i64) -> i64 {
    chrono::Utc::now().timestamp_micros() - age_seconds * MICROS_PER_SECOND
}

/// 落一行实例：创建于 `age_seconds` 之前、到期于 `expires_in_seconds` 之后（None = 到期时间留空）。返回它的 Pod 名。
fn seed(
    h: &Harness,
    sandbox_id: &str,
    age_seconds: i64,
    state: SandboxInstanceState,
    expires_in_seconds: Option<i64>,
) -> String {
    let mut record = warm_row(sandbox_id, created_seconds_ago(age_seconds), state);
    record.expires_at_us = expires_in_seconds
        .map(|ttl| chrono::Utc::now().timestamp_micros() + ttl * MICROS_PER_SECOND);
    let pod_name = record.pod_name.clone();
    h.store.insert(record);
    pod_name
}

/// 起一个回收器（周期 1 秒，第一个周期立刻就跑）。
fn start_reaper(
    h: &Harness,
) -> (
    tokio::sync::broadcast::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    (
        shutdown,
        tokio::spawn(h.manager.clone().run_reaper(shutdown_rx, 1)),
    )
}

fn state_of(h: &Harness, sandbox_id: &str) -> SandboxInstanceState {
    h.row(sandbox_id).expect("row").desired_state
}

#[tokio::test]
async fn the_reaper_kills_an_instance_left_in_provisioning_long_after_its_creation_budget() {
    let h = Harness::new(CREATE_READY_TIMEOUT_SECONDS).await;
    // 上一个进程在创建途中退出留下的：行停在 Provisioning，Pod 还在跑
    let stuck_pod = seed(
        &h,
        "stuck00000001",
        OVERDUE_AFTER_SECONDS * 5,
        SandboxInstanceState::Provisioning,
        None,
    );
    h.api.seed_pod(&stuck_pod);
    // 另一个进程正在建的（还在预算之内）：不动
    let fresh_pod = seed(
        &h,
        "fresh00000001",
        0,
        SandboxInstanceState::Provisioning,
        None,
    );
    h.api.seed_pod(&fresh_pod);

    let (shutdown, task) = start_reaper(&h);
    wait_until("the stuck instance was not reaped", || {
        h.row("stuck00000001")
            .is_some_and(|row| row.desired_state.terminal())
    })
    .await;

    let row: SandboxInstanceRecord = h.row("stuck00000001").expect("row");
    assert_eq!(row.desired_state, SandboxInstanceState::Deleted);
    assert!(row.deleted_at_us.is_some());
    assert_eq!(h.api.deleted(), vec![stuck_pod], "它的 Pod 被删了");

    assert_eq!(
        state_of(&h, "fresh00000001"),
        SandboxInstanceState::Provisioning,
        "还在创建预算之内：留给创建方"
    );
    assert!(h.api.pods().contains_key(&fresh_pod));
    stop(shutdown, task).await;
}

/// 回收器读到这一行之后、动手之前，创建方把创建做完了：版本号已经变了，重读之后看到的不再是
/// "停在创建途中"的实例——放弃，不能把一个刚就绪的沙箱杀掉。
#[tokio::test]
async fn a_late_create_that_finished_meanwhile_is_not_killed() {
    let h = Harness::new(CREATE_READY_TIMEOUT_SECONDS).await;
    let late_pod = seed(
        &h,
        "late000000001",
        OVERDUE_AFTER_SECONDS * 5,
        SandboxInstanceState::Provisioning,
        None,
    );
    h.api.seed_pod(&late_pod);
    h.store.mark_ready_before_next_transition("late000000001");
    // 早就在跑的实例不在这条规则里：它们的创建时刻本来就很久以前（到期时间还在将来）
    let ready_pod = seed(
        &h,
        "ready00000001",
        3_600,
        SandboxInstanceState::Ready,
        Some(600),
    );
    let idle_pod = seed(
        &h,
        "idle00000001",
        3_600,
        SandboxInstanceState::WarmReady,
        Some(600),
    );
    // 温池回收器现在会检查 WarmReady 的 Pod 存活：给它一个仍在跑的 Pod，
    // 这条对照才是在验证“创建方做完的那一行不被误杀”。
    h.api.seed_pod(&idle_pod);

    let (shutdown, task) = start_reaper(&h);
    wait_until("the late create was not marked ready", || {
        h.row("late000000001")
            .is_some_and(|row| row.desired_state == SandboxInstanceState::Ready)
    })
    .await;
    // 再让回收器跑两轮：已经 Ready 的那一行不能被收
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    stop(shutdown, task).await;

    assert_eq!(state_of(&h, "late000000001"), SandboxInstanceState::Ready);
    assert!(h.api.deleted().is_empty(), "{} {idle_pod}", ready_pod);
    assert_eq!(state_of(&h, "ready00000001"), SandboxInstanceState::Ready);
    assert_eq!(
        state_of(&h, "idle00000001"),
        SandboxInstanceState::WarmReady
    );
}

/// 创建预算过了、余量还没过：还不算被丢下，这一轮不动。
#[tokio::test]
async fn an_instance_still_inside_its_grace_is_left_alone() {
    let h = Harness::new(CREATE_READY_TIMEOUT_SECONDS).await;
    let aging_pod = seed(
        &h,
        "aging00000001",
        OVERDUE_AFTER_SECONDS - 30,
        SandboxInstanceState::Provisioning,
        None,
    );
    h.api.seed_pod(&aging_pod);

    let (shutdown, task) = start_reaper(&h);
    // 两个周期
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    stop(shutdown, task).await;

    assert_eq!(
        state_of(&h, "aging00000001"),
        SandboxInstanceState::Provisioning
    );
    assert!(h.api.pods().contains_key(&aging_pod));
}

#[tokio::test]
async fn the_reaper_cleans_up_a_warm_instance_whose_pod_was_preempted() {
    let h = Harness::new(CREATE_READY_TIMEOUT_SECONDS).await;
    // 只落行，不建 Pod：模拟低优先级温池实例被调度器抢占
    let record = warm_row(
        "w-preempted",
        chrono::Utc::now().timestamp_micros(),
        SandboxInstanceState::WarmReady,
    );
    h.store.insert(record);

    let (shutdown, task) = start_reaper(&h);
    wait_until("the preempted warm instance was not reaped", || {
        h.row("w-preempted")
            .is_some_and(|row| row.desired_state.terminal())
    })
    .await;
    stop(shutdown, task).await;

    assert_eq!(
        state_of(&h, "w-preempted"),
        SandboxInstanceState::Deleted
    );
}

#[tokio::test]
async fn the_reaper_keeps_a_warm_instance_whose_pod_is_running() {
    let h = Harness::new(CREATE_READY_TIMEOUT_SECONDS).await;
    let pod_name = seed(
        &h,
        "w-healthy",
        0,
        SandboxInstanceState::WarmReady,
        Some(600),
    );
    h.api.seed_pod(&pod_name);

    let (shutdown, task) = start_reaper(&h);
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    stop(shutdown, task).await;

    assert_eq!(
        state_of(&h, "w-healthy"),
        SandboxInstanceState::WarmReady
    );
    assert!(h.api.pods().contains_key(&pod_name));
    assert!(h.api.deleted().is_empty());
}

#[tokio::test]
async fn the_reaper_drains_stale_warm_instances_without_a_replenisher() {
    let h = Harness::new(CREATE_READY_TIMEOUT_SECONDS).await;
    let mut stale = warm_row(
        "w-stale",
        chrono::Utc::now().timestamp_micros(),
        SandboxInstanceState::WarmReady,
    );
    stale.template_revision = 2;
    let pod_name = stale.pod_name.clone();
    h.store.insert(stale);
    h.api.seed_pod(&pod_name);

    let (shutdown, task) = start_reaper(&h);
    wait_until("the stale warm instance was not drained", || {
        h.row("w-stale")
            .is_some_and(|row| row.desired_state.terminal())
    })
    .await;
    stop(shutdown, task).await;

    assert_eq!(state_of(&h, "w-stale"), SandboxInstanceState::Deleted);
    assert_eq!(h.api.deleted(), vec![pod_name]);
}
