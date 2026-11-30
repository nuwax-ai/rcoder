//! 回收器收掉"创建途中被丢下"的实例。两种：
//! - 还停在 Provisioning，但早就超过了创建预算——创建它的进程在创建途中退出（超过关机截止时刻的 create）。
//!   以前只有进程启动时的对账管这件事，之后留下的没人收：回收器的到期扫描不含 Provisioning，
//!   Pod 要跑到自己的截止时间才被 K8s 杀掉，那一行还要等下一次重启才终态化。
//! - 建了行却没有 Pod，过了宽限——发出去的建 Pod 请求随进程一起没了，或者认领到一半 Pod 被抢占。
//!   启动对账放过宽限之内的（另一个 rcoder 进程可能正在建），之后由回收器收。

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

/// 落一行**用户**的实例（冷启动的行就是这种）：创建于 `age_seconds` 之前，不建 Pod。返回它的 Pod 名。
fn seed_user(
    h: &Harness,
    sandbox_id: &str,
    age_seconds: i64,
    state: SandboxInstanceState,
) -> String {
    h.store.insert(SandboxInstanceRecord {
        tenant_id: "tenant-a".to_string(),
        key_id: "key-1".to_string(),
        idempotency_key: Some(format!("idem-{sandbox_id}")),
        pod_name: format!("e2b-{sandbox_id}"),
        ..warm_row(sandbox_id, created_seconds_ago(age_seconds), state)
    });
    format!("e2b-{sandbox_id}")
}

/// 建了行却没有 Pod：上一个进程发完建 Pod 的请求就被强行结束，或者认领到一半 Pod 被抢占。
/// 启动对账放过宽限之内的，之后由回收器收——不然 Initializing 的行没有任何人收，带着幂等键的
/// 那一条会让客户端的重试一直 409。
#[tokio::test]
async fn the_reaper_abandons_creations_whose_pod_never_appeared() {
    let h = Harness::new(CREATE_READY_TIMEOUT_SECONDS).await;
    seed_user(&h, "nopod-prov0001", 60, SandboxInstanceState::Provisioning);
    seed_user(&h, "nopod-init0001", 60, SandboxInstanceState::Initializing);
    // 宽限之内：建 Pod 的请求可能还没返回（另一个 rcoder 进程正在建）
    seed_user(&h, "nopod-young001", 3, SandboxInstanceState::Provisioning);
    // Pod 还在的创建（排不上，一直 Pending）：不在这条规则里
    let pending_pod = seed_user(&h, "nopod-pod00001", 60, SandboxInstanceState::Provisioning);
    h.api.seed_pod_phase(&pending_pod, "Pending");

    let (shutdown, task) = start_reaper(&h);
    wait_until("the pod-less creations were not reaped", || {
        ["nopod-prov0001", "nopod-init0001"]
            .iter()
            .all(|id| h.row(id).is_some_and(|row| row.desired_state.terminal()))
    })
    .await;
    // 再让它跑两轮：宽限之内的、Pod 还在的都不能动
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    stop(shutdown, task).await;

    for id in ["nopod-prov0001", "nopod-init0001"] {
        assert_eq!(state_of(&h, id), SandboxInstanceState::Deleted, "{id}");
    }
    assert_eq!(
        state_of(&h, "nopod-young001"),
        SandboxInstanceState::Provisioning
    );
    assert_eq!(
        state_of(&h, "nopod-pod00001"),
        SandboxInstanceState::Provisioning
    );
    assert!(h.api.pods().contains_key(&pending_pod));
    assert!(
        h.api.deleted().is_empty(),
        "没有 Pod 可删，别的 Pod 也不能误删"
    );
}

/// 回收器查到"没有 Pod"、动手之前，这一行已经不在创建途中了（被别的回收接手，或者创建方做完了）：
/// 版本号变了，重读之后放弃，不能把一个刚就绪的沙箱杀掉。
#[tokio::test]
async fn a_pod_less_creation_that_left_the_creating_state_meanwhile_is_not_killed() {
    let h = Harness::new(CREATE_READY_TIMEOUT_SECONDS).await;
    seed_user(&h, "nopod-late0001", 60, SandboxInstanceState::Provisioning);
    h.store.mark_ready_before_next_transition("nopod-late0001");

    let (shutdown, task) = start_reaper(&h);
    wait_until("the late create was not marked ready", || {
        h.row("nopod-late0001")
            .is_some_and(|row| row.desired_state == SandboxInstanceState::Ready)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    stop(shutdown, task).await;

    assert_eq!(state_of(&h, "nopod-late0001"), SandboxInstanceState::Ready);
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

    assert_eq!(state_of(&h, "w-preempted"), SandboxInstanceState::Deleted);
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

    assert_eq!(state_of(&h, "w-healthy"), SandboxInstanceState::WarmReady);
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
