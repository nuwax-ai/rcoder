//! E2B 温池的水位与资源回收：上个进程遗留的在建行、裁超额、排旧修订、关池排水、优先级、
//! 并发认领保护、补池退避。

use std::time::Duration;

use shared_types::sandbox::{
    CreateSandboxParams, SandboxE2b, SandboxInstanceState, SandboxPrincipal,
};

use crate::service::warm_backoff::SpawnBackoff;

use super::{Harness, MICROS_PER_SECOND, TEMPLATE, stop, wait_until, warm_row};

fn now_us() -> i64 {
    chrono::Utc::now().timestamp_micros()
}

async fn seed_warm(
    h: &Harness,
    sandbox_id: &str,
    created_at_us: i64,
    state: SandboxInstanceState,
) -> String {
    let record = warm_row(sandbox_id, created_at_us, state);
    let pod_name = record.pod_name.clone();
    h.store.insert(record);
    h.api.seed_pod(&pod_name);
    pod_name
}

/// 上一个进程被强行结束（当前镜像的入口脚本给 rcoder 发完 TERM 几毫秒就退出），保温实例停在建池途中、
/// Pod 还排不上。owner 的一轮开始就把它连行带 Pod 收掉，并在同一轮补上——不是让它占一个水位等到
/// 创建预算到期（31.45 上实测占满五分钟，池子一直差一个）。
#[tokio::test]
async fn a_warm_spawn_abandoned_mid_creation_is_reaped_and_replaced_in_the_same_round() {
    let h = Harness::new(5).await;
    let leftover = warm_row(
        "w-abandoned",
        now_us() - 3 * MICROS_PER_SECOND,
        SandboxInstanceState::Provisioning,
    );
    let leftover_pod = leftover.pod_name.clone();
    h.store.insert(leftover);
    h.api.seed_pod_phase(&leftover_pod, "Pending");
    h.api.new_pods_become_running();

    h.manager.replenish_once().await;

    assert_eq!(state_of(&h, "w-abandoned"), SandboxInstanceState::Deleted);
    assert!(
        h.api.deleted().contains(&leftover_pod),
        "遗留的 Pod 也要删，不能留给它跑到自己的截止时间"
    );
    let created = h.api.created();
    assert_eq!(created.len(), 1, "收掉之后这一轮就把缺的补上");
    let fresh = h
        .store
        .rows()
        .into_iter()
        .find(|row| row.sandbox_id != "w-abandoned")
        .expect("a fresh instance was spawned");
    assert_eq!(fresh.pod_name, created[0]);
    assert_eq!(fresh.desired_state, SandboxInstanceState::WarmReady);
}

/// 保温实例就绪了、行却写不进 WarmReady（写库失败）：Pod 没有人会再推进，当场删掉；行留在
/// Provisioning，下一轮开头被当作建构途中的遗留收掉并重补，不留一个占到截止时间的孤儿 Pod。
#[tokio::test]
async fn a_warm_instance_that_cannot_enter_the_pool_has_its_pod_removed() {
    let h = Harness::new(5).await;
    h.api.pods_become_running();
    h.store.fail_next_warm_transition();

    h.manager.replenish_once().await;

    let stuck = h
        .store
        .rows()
        .into_iter()
        .find(|row| row.desired_state == SandboxInstanceState::Provisioning)
        .expect("the row stays Provisioning when the transition cannot be written");
    assert!(
        !h.api.pods().contains_key(&stuck.pod_name),
        "进不了池子的保温实例，Pod 不能留着"
    );
    assert_eq!(h.api.created().len(), 1, "这一轮不再多建");

    // 下一轮：遗留的行被收掉，换一个新的进池子
    h.manager.replenish_once().await;
    assert_eq!(
        state_of(&h, &stuck.sandbox_id),
        SandboxInstanceState::Deleted
    );
    assert_eq!(h.api.created().len(), 2);
    assert!(h.store.rows().iter().any(|row| {
        row.sandbox_id != stuck.sandbox_id && row.desired_state == SandboxInstanceState::WarmReady
    }));
}

#[tokio::test]
async fn an_overfull_pool_is_trimmed_back_to_the_target() {
    let h = Harness::new(5).await;
    let now = now_us();
    // 创建越早 = 闲置到期越早 = 越该先裁
    let oldest = seed_warm(
        &h,
        "w-oldest",
        now - 300 * MICROS_PER_SECOND,
        SandboxInstanceState::WarmReady,
    )
    .await;
    let middle = seed_warm(
        &h,
        "w-middle",
        now - 200 * MICROS_PER_SECOND,
        SandboxInstanceState::WarmReady,
    )
    .await;
    let newest = seed_warm(
        &h,
        "w-newest",
        now - 100 * MICROS_PER_SECOND,
        SandboxInstanceState::WarmReady,
    )
    .await;

    h.manager.replenish_once().await;

    assert_eq!(state_of(&h, "w-oldest"), SandboxInstanceState::Deleted);
    assert_eq!(state_of(&h, "w-middle"), SandboxInstanceState::Deleted);
    assert_eq!(state_of(&h, "w-newest"), SandboxInstanceState::WarmReady);
    assert_eq!(h.api.deleted(), vec![oldest, middle]);
    assert!(h.api.pods().contains_key(&newest));
}

#[tokio::test]
async fn warm_instances_of_an_old_revision_are_drained_at_once() {
    let h = Harness::new(5).await;
    let now = now_us();
    seed_warm(&h, "w-current", now, SandboxInstanceState::WarmReady).await;
    let mut stale = warm_row("w-stale", now, SandboxInstanceState::WarmReady);
    stale.template_revision = 2;
    let stale_pod = stale.pod_name.clone();
    h.store.insert(stale);
    h.api.seed_pod(&stale_pod);

    h.manager.replenish_once().await;

    assert_eq!(state_of(&h, "w-current"), SandboxInstanceState::WarmReady);
    assert_eq!(state_of(&h, "w-stale"), SandboxInstanceState::Deleted);
    assert_eq!(h.api.deleted(), vec![stale_pod]);
}

#[tokio::test]
async fn warm_instances_of_a_disabled_template_are_drained() {
    let h = Harness::new(5).await;
    // 默认模板的水位先补满，避免本轮又去建一个（假 Pod 永远 Pending，会等到创建预算超时）。
    seed_warm(&h, "w-current", now_us(), SandboxInstanceState::WarmReady).await;
    h.seed_template("disabled", 1, false, 1).await;
    let mut record = warm_row("w-disabled", now_us(), SandboxInstanceState::WarmReady);
    record.template_id = "disabled".to_string();
    let pod_name = record.pod_name.clone();
    h.store.insert(record);
    h.api.seed_pod(&pod_name);

    h.manager.replenish_once().await;

    assert_eq!(state_of(&h, "w-disabled"), SandboxInstanceState::Deleted);
    assert_eq!(h.api.deleted(), vec![pod_name]);
}

#[tokio::test]
async fn turning_the_pool_off_drains_leftovers_before_the_task_exits() {
    let h = Harness::with_options(5, false, None).await;
    let pod_name = seed_warm(&h, "w-leftover", now_us(), SandboxInstanceState::WarmReady).await;
    let (_shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);

    h.manager
        .clone()
        .run_pool_replenisher(shutdown_rx, 10)
        .await;

    assert_eq!(state_of(&h, "w-leftover"), SandboxInstanceState::Deleted);
    assert_eq!(h.api.deleted(), vec![pod_name]);
}

#[tokio::test]
async fn a_trim_that_races_a_claim_does_not_kill_the_claimed_instance() {
    let h = Harness::new(5).await;
    // 目标 0 → 这一行属于"不再该保温"的，补池器本轮会排它
    h.seed_template(TEMPLATE, 2, true, 0).await;
    seed_warm(&h, "w-raced", now_us(), SandboxInstanceState::WarmReady).await;
    // 补池器读到它之后、动手之前，另一个 create 把它认领走了
    h.store.claim_before_next_transition("w-raced");

    h.manager.replenish_once().await;

    let row = h.row("w-raced").expect("row");
    assert_eq!(row.desired_state, SandboxInstanceState::Initializing);
    assert_eq!(row.tenant_id, "tenant-a");
    assert_eq!(row.key_id, "key-1");
    assert!(h.api.deleted().is_empty(), "不能把刚认领的实例删掉");
}

#[tokio::test]
async fn warm_pods_get_the_configured_priority_class() {
    let h = Harness::with_options(5, true, Some("nuwax-warm-pool".to_string())).await;
    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(h.manager.clone().run_pool_replenisher(shutdown_rx, 10));
    wait_until("the warm pod was not created", || {
        h.api.created().len() == 1
    })
    .await;

    let pod_name = &h.api.created()[0];
    assert_eq!(
        h.api.priority_class(pod_name),
        Some(Some("nuwax-warm-pool".to_string()))
    );
    stop(shutdown, task).await;
}

#[tokio::test]
async fn cold_start_pods_do_not_get_the_warm_priority_class() {
    let h = Harness::with_options(1, true, Some("nuwax-warm-pool".to_string())).await;
    // 新修订目标 0：没有温池候选，create 走冷启动
    h.seed_template(TEMPLATE, 2, true, 0).await;
    let principal = SandboxPrincipal::new("tenant-a", "key-1");
    let params = CreateSandboxParams {
        template_id: TEMPLATE.to_string(),
        timeout_seconds: Some(60),
        env: Vec::new(),
        metadata: None,
        volume_mounts: Vec::new(),
        idempotency_key: None,
    };

    // 假 API server 建出来的 Pod 一直 Pending，冷启动会在预算结束后失败；
    // 这里只关心它建 Pod 时没有带温池优先级。
    let _unused = h.manager.create(&principal, &params).await;
    let created = h.api.created();
    let pod_name = created.first().expect("a cold pod was created");
    assert_eq!(h.api.priority_class(pod_name), Some(None));
}

#[tokio::test]
async fn a_failed_spawn_backs_off_and_recovers() {
    let h = Harness::new(5).await;
    let mut backoff = SpawnBackoff::default();
    let base = Duration::from_secs(1);
    h.api.reject_pod_creations("exceeded quota");

    h.manager.replenish_round(&mut backoff, base).await;
    assert_eq!(h.store.rows().len(), 1);
    assert_eq!(
        h.store.rows()[0].desired_state,
        SandboxInstanceState::Failed
    );
    let (failures, remaining) = backoff.remaining(TEMPLATE, 1).expect("backoff");
    assert_eq!(failures, 1);
    assert!(remaining <= base && remaining > Duration::ZERO);

    h.api.recover_pod_creations();
    h.manager.replenish_round(&mut backoff, base).await;
    assert_eq!(h.store.rows().len(), 1, "退避期间不能反复失败建行");

    tokio::time::sleep(base + Duration::from_millis(50)).await;
    h.api.reject_pod_creations("exceeded quota");
    h.manager.replenish_round(&mut backoff, base).await;
    assert_eq!(h.store.rows().len(), 2);
    let (failures, remaining) = backoff.remaining(TEMPLATE, 1).expect("backoff");
    assert_eq!(failures, 2);
    assert!(remaining > base && remaining <= base * 2);

    tokio::time::sleep(base * 2 + Duration::from_millis(50)).await;
    h.api.recover_pod_creations();
    h.api.pods_become_running();
    h.manager.replenish_round(&mut backoff, base).await;
    assert_eq!(backoff.remaining(TEMPLATE, 1), None);
    assert!(h.store.rows().iter().any(|row| {
        row.tenant_id == super::WARM_POOL_TENANT
            && row.desired_state == SandboxInstanceState::WarmReady
    }));
}

#[tokio::test]
async fn a_backed_off_template_still_trims_excess_and_drains_stale() {
    let h = Harness::new(5).await;
    let mut backoff = SpawnBackoff::default();
    let base = Duration::from_secs(1);
    h.api.reject_pod_creations("exceeded quota");
    h.manager.replenish_round(&mut backoff, base).await;
    assert!(backoff.blocks(TEMPLATE, 1));

    let now = now_us();
    let oldest = seed_warm(
        &h,
        "w-backoff-old",
        now - 200 * MICROS_PER_SECOND,
        SandboxInstanceState::WarmReady,
    )
    .await;
    let newest = seed_warm(
        &h,
        "w-backoff-new",
        now - 100 * MICROS_PER_SECOND,
        SandboxInstanceState::WarmReady,
    )
    .await;
    let mut stale = warm_row("w-backoff-stale", now, SandboxInstanceState::WarmReady);
    stale.template_revision = 2;
    let stale_pod = stale.pod_name.clone();
    h.store.insert(stale);
    h.api.seed_pod(&stale_pod);

    h.manager.replenish_round(&mut backoff, base).await;

    assert_eq!(state_of(&h, "w-backoff-old"), SandboxInstanceState::Deleted);
    assert_eq!(
        state_of(&h, "w-backoff-new"),
        SandboxInstanceState::WarmReady
    );
    assert_eq!(
        state_of(&h, "w-backoff-stale"),
        SandboxInstanceState::Deleted
    );
    assert!(h.api.deleted().contains(&oldest));
    assert!(h.api.deleted().contains(&stale_pod));
    assert!(!h.api.deleted().contains(&newest));
    assert!(h.api.created().is_empty(), "退避中不再新建");
}

#[tokio::test]
async fn one_failed_template_does_not_stop_the_others() {
    let h = Harness::new(5).await;
    h.seed_template("tpl-b", 1, true, 1).await;
    h.api.pods_become_running();
    h.api.reject_next_pod_creation("exceeded quota");
    let mut backoff = SpawnBackoff::default();

    h.manager
        .replenish_round(&mut backoff, Duration::from_secs(1))
        .await;

    assert!(backoff.remaining(TEMPLATE, 1).is_some());
    assert_eq!(backoff.remaining("tpl-b", 1), None);
    assert!(h.store.rows().iter().any(|row| {
        row.template_id == "tpl-b"
            && row.tenant_id == super::WARM_POOL_TENANT
            && row.desired_state == SandboxInstanceState::WarmReady
    }));
}

fn state_of(h: &Harness, sandbox_id: &str) -> SandboxInstanceState {
    h.row(sandbox_id).expect("row").desired_state
}
