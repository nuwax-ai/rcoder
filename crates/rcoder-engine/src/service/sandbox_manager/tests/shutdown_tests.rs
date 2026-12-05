//! 补池器收到停止信号时正好在补：在建的那一个当场收尾（删 Pod、行落 Failed），补池器随即退出。
//!
//! 修复前它只在两轮之间看停止信号：一轮中间收到，要等 Pod 就绪等到创建预算用完才退出；
//! 而 rcoder 关机并不等这个任务，节点忙的时候收尾来不及做完就被掐掉，那一行留在 Provisioning 没人收。

use std::time::Duration;

use shared_types::sandbox::SandboxInstanceState;

use super::{Harness, stop, wait_until, warm_row};
use crate::service::sandbox_manager::WARM_POOL_KEY_ID;

/// 创建预算取 60 秒：修复前补池器要等 Pod 就绪等到预算用完（假 API server 建出来的 Pod 永远是 Pending）。
const CREATE_READY_TIMEOUT_SECONDS: u64 = 60;
const INTERRUPTED: &str = "warm instance creation was interrupted by the shutdown";

/// 起一个补池器（周期 10 秒，第一个周期立刻就跑）。
fn start_replenisher(
    h: &Harness,
) -> (
    tokio::sync::broadcast::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    (
        shutdown,
        tokio::spawn(h.manager.clone().run_pool_replenisher(shutdown_rx, 10)),
    )
}

#[tokio::test]
async fn a_warm_spawn_waiting_for_its_pod_is_closed_when_the_replenisher_stops() {
    let h = Harness::new(CREATE_READY_TIMEOUT_SECONDS).await;
    let (shutdown, task) = start_replenisher(&h);
    wait_until("the in-flight spawn did not create its pod", || {
        h.api.pods().len() == 1 && h.store.rows().len() == 1
    })
    .await;
    let in_flight = h.store.rows()[0].sandbox_id.clone();
    assert_eq!(
        h.row(&in_flight).expect("row").desired_state,
        SandboxInstanceState::Provisioning
    );

    stop(shutdown, task).await;

    let row = h.row(&in_flight).expect("row");
    assert_eq!(row.desired_state, SandboxInstanceState::Failed);
    assert_eq!(row.failure_reason.as_deref(), Some(INTERRUPTED));
    assert_eq!(
        h.api.deleted(),
        vec![row.pod_name.clone()],
        "它的 Pod 被删了"
    );
    assert!(h.api.pods().is_empty());
    assert_eq!(h.api.created().len(), 1, "停手之后不再补");
}

/// 停止信号落在"建 Pod 的请求还没返回"的时候：等 Pod 建出来再收——请求中途放手的话，
/// Pod 可能随后才落库，那时已经没有人会删它。
#[tokio::test]
async fn a_stop_during_pod_creation_waits_for_the_pod_and_then_closes_it() {
    let h = Harness::new(CREATE_READY_TIMEOUT_SECONDS).await;
    h.api.hold_pod_creation();
    let (shutdown, task) = start_replenisher(&h);
    h.api.wait_until_a_creation_is_held().await;
    let in_flight = h.store.rows()[0].sandbox_id.clone();
    assert!(
        h.api.pods().is_empty(),
        "建 Pod 的请求还挂着，Pod 还没建出来"
    );

    shutdown.send(()).expect("the replenisher is listening");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!task.is_finished(), "Pod 还没建出来：补池器不放手");
    h.api.release_pod_creation();

    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("stops once the pod exists, without waiting for it to become ready")
        .expect("the replenisher task never panics");

    let row = h.row(&in_flight).expect("row");
    assert_eq!(row.desired_state, SandboxInstanceState::Failed);
    assert_eq!(row.failure_reason.as_deref(), Some(INTERRUPTED));
    assert_eq!(
        h.api.created(),
        vec![row.pod_name.clone()],
        "Pod 确实建出来过"
    );
    assert_eq!(h.api.deleted(), vec![row.pod_name.clone()], "又被收走了");
}

/// 池子是满的、没有在建的：收到停止信号什么都不收，补池器直接退出。
#[tokio::test]
async fn a_stop_with_nothing_in_flight_leaves_the_pool_alone() {
    let h = Harness::new(CREATE_READY_TIMEOUT_SECONDS).await;
    let now = chrono::Utc::now().timestamp_micros();
    let warm = warm_row("warm000000001", now, SandboxInstanceState::WarmReady);
    let pod_name = warm.pod_name.clone();
    h.store.insert(warm);
    h.api.seed_pod(&pod_name);
    let (shutdown, task) = start_replenisher(&h);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.api.created().len(), 0, "水位是满的：不补");

    stop(shutdown, task).await;

    let row = h.row("warm000000001").expect("row");
    assert_eq!(
        row.desired_state,
        SandboxInstanceState::WarmReady,
        "就绪的保温实例不动"
    );
    assert_eq!(row.key_id, WARM_POOL_KEY_ID);
    assert!(h.api.deleted().is_empty());
}
