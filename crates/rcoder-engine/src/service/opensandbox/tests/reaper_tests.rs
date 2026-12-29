//! 回收器与重启恢复。

use std::time::Duration;

use shared_types::sandbox::{OpensandboxControl, OpensandboxInstanceState, OpensandboxStore};

use super::Harness;

#[tokio::test]
async fn sweep_revokes_expired_instances_and_leaves_live_ones_alone() {
    let h = Harness::new(5, 1).await;
    let expired = h.create_ok().await;
    let live = h.create_ok().await;
    h.store.expire_now(&expired);

    h.manager.sweep().await;

    let gone = h.row(&expired).await;
    assert_eq!(gone.desired_state, OpensandboxInstanceState::Terminated);
    assert_eq!(gone.failure_reason, None, "到期是正常终止");
    assert_eq!(gone.revoke_generation, 2);
    assert!(h.runtime.pod_of(&expired).is_none(), "到期的 Pod 被回收");
    assert_eq!(
        h.row(&live).await.desired_state,
        OpensandboxInstanceState::Running
    );
    assert_eq!(h.row(&live).await.revoke_generation, 1);
    assert!(h.runtime.pod_of(&live).is_some(), "没到期的 Pod 不动");
}

/// Running 行的 Pod 被节点驱逐/抢占之后，不等 TTL：回收器按"Pod 已不在"收尾，
/// 免得租户在 TTL 内一直看到 Running、数据面却全是 401。
#[tokio::test]
async fn sweep_collects_a_running_instance_whose_pod_vanished() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    h.runtime.forget_pod(&id);

    h.manager.sweep().await;

    let row = h.row(&id).await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Failed);
    assert_eq!(
        row.failure_reason.as_deref(),
        Some("pod is no longer running")
    );
}

/// 扫描与撤销之间有并发续期：CAS 冲突，回收器放弃，刚续上的实例不被误杀。
#[tokio::test]
async fn sweep_does_not_revoke_an_instance_renewed_meanwhile() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    h.store.expire_now(&id);
    h.store.touch_rows_after_next_scan();

    h.manager.sweep().await;

    assert_eq!(
        h.row(&id).await.desired_state,
        OpensandboxInstanceState::Running
    );
    assert!(h.runtime.pod_of(&id).is_some());
}

#[tokio::test]
async fn sweep_gives_up_on_creates_that_outlived_their_budget() {
    let h = Harness::new(5, 1).await;
    let stuck = h.pending("stuck0000001").await;
    h.store.overdue_create(&stuck.sandbox_id);

    h.manager.sweep().await;

    let row = h.row(&stuck.sandbox_id).await;
    assert_eq!(
        row.desired_state,
        OpensandboxInstanceState::Failed,
        "被放弃的创建落 Failed"
    );
    assert_eq!(
        row.failure_reason.as_deref(),
        Some("creation exceeded its budget")
    );
    assert!(h.runtime.pod_of(&stuck.sandbox_id).is_none());

    // 预算没过的 Pending 实例不碰（创建方还在预算内推进）
    let fresh = h.pending("fresh00000001").await;
    h.manager.sweep().await;
    assert_eq!(
        h.row(&fresh.sandbox_id).await.desired_state,
        OpensandboxInstanceState::Pending
    );
    assert!(h.runtime.pod_of(&fresh.sandbox_id).is_some());
}

#[tokio::test]
async fn sweep_finishes_stopping_instances_once_the_pod_is_gone() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    h.runtime.fail_deletes();
    h.manager.kill(&h.principal, &id).await.expect("kill");
    assert_eq!(
        h.row(&id).await.desired_state,
        OpensandboxInstanceState::Stopping
    );

    h.manager.sweep().await;
    assert_eq!(
        h.row(&id).await.desired_state,
        OpensandboxInstanceState::Stopping,
        "Pod 删不掉就留着"
    );

    h.runtime.allow_deletes();
    h.manager.sweep().await;
    assert_eq!(
        h.row(&id).await.desired_state,
        OpensandboxInstanceState::Terminated
    );
}

#[tokio::test]
async fn recover_closes_interrupted_creates_and_instances_that_lost_their_pod() {
    let h = Harness::new(5, 1).await;
    let interrupted = h.pending("pending000001").await;
    let orphan = h.create_ok().await;
    let healthy = h.create_ok().await;
    h.runtime.forget_pod(&orphan);

    h.manager.recover().await;

    let row = h.row(&interrupted.sandbox_id).await;
    assert_eq!(
        row.desired_state,
        OpensandboxInstanceState::Pending,
        "预算内的创建可能仍在另一个副本手里，重启对账不能收"
    );
    assert!(h.runtime.pod_of(&interrupted.sandbox_id).is_some());

    h.store.overdue_create(&interrupted.sandbox_id);
    h.manager.recover().await;
    let row = h.row(&interrupted.sandbox_id).await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Failed);
    assert_eq!(
        row.failure_reason.as_deref(),
        Some("creation interrupted by a restart")
    );
    assert!(h.runtime.pod_of(&interrupted.sandbox_id).is_none());

    let orphan = h.row(&orphan).await;
    assert_eq!(
        orphan.desired_state,
        OpensandboxInstanceState::Failed,
        "丢了 Pod 的运行中实例按失败收尾"
    );
    assert_eq!(
        orphan.failure_reason.as_deref(),
        Some("pod is no longer running")
    );
    assert_eq!(orphan.revoke_generation, 2, "它的代理凭据随之作废");

    let kept = h.row(&healthy).await;
    assert_eq!(kept.desired_state, OpensandboxInstanceState::Running);
    assert_eq!(
        kept.revoke_generation, 1,
        "健康的实例原样保留：进程重启不打断运行中的沙箱"
    );
}

#[tokio::test]
async fn recover_finishes_stopping_instances() {
    let h = Harness::new(5, 1).await;
    let row = h.pending("stopping00001").await;
    let revoked = h
        .store
        .revoke(&row.sandbox_id, row.instance_revision, None)
        .await
        .unwrap();
    assert_eq!(
        revoked.desired_state,
        OpensandboxInstanceState::Stopping,
        "销毁进行到一半时进程重启"
    );

    h.manager.recover().await;

    let row = h.row(&row.sandbox_id).await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Terminated);
    assert_eq!(row.revoke_generation, 2);
    assert_eq!(h.runtime.pod_count(), 0);
}

#[tokio::test]
async fn recover_leaves_an_instance_alone_when_the_pod_cannot_be_queried() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    h.runtime.status_errors(1);

    h.manager.recover().await;

    // 查不到不等于没了：这一轮不动它
    let row = h.row(&id).await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Running);
    assert_eq!(row.revoke_generation, 1);
}

#[tokio::test]
async fn the_reaper_loop_sweeps_on_its_interval_and_stops_on_shutdown() {
    let h = Harness::new(5, 1).await;
    let doomed = h.create_ok().await;
    let survivor = h.create_ok().await;
    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel::<()>(1);
    let reaper = tokio::spawn(h.manager.clone().run_reaper(shutdown_rx, 1));

    // 启动后的第一轮什么都没到期；到期的实例要等下一轮
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.store.expire_now(&doomed);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while !h.row(&doomed).await.desired_state.terminal() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "一个周期之内应当被回收"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    shutdown.send(()).expect("reaper is listening");
    tokio::time::timeout(Duration::from_secs(5), reaper)
        .await
        .expect("the loop stops on shutdown")
        .expect("the reaper task never panics");
    assert_eq!(
        h.row(&survivor).await.desired_state,
        OpensandboxInstanceState::Running
    );
}
