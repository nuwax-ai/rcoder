//! 独占准入之下的复核走真实重启路径：轮到这个工作负载时现场已经和计划对不上，就不停旧、不建新，
//! 报告里写明原因。清单第一次（出计划）交出之后被改掉，模拟计划做完之后别的操作动了这个工作负载。
//!
//! 被叫停的在复核处就结束；放行的那两条会走到停旧（建新在没有可写 `/app` 的平台上失败，断言只看停旧）。
//! 所以这些用例在 macOS 上也能跑。

use std::sync::Arc;
use std::time::Duration;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use rcoder_storage::WorkloadAdmissionMode;
use shared_types::ServiceType;

use super::execute;
use super::real_path::{RealPathFixture, real_path_fixture};
use super::{NEW_IMAGE, OTHER_USER, USER, call, drifted_computer};
use crate::app_state::AppState;

const EXECUTE: &str = r#"{"dry_run": false}"#;

/// 不停旧、不建新。
fn assert_untouched(fixture: &RealPathFixture) {
    assert_eq!(fixture.runtime.stops(), 0, "现场对不上就不能停旧实例");
    assert!(fixture.runtime.created_limits().is_empty(), "更不能建新");
    assert!(fixture.runtime.current().is_none(), "也没有建出任何实例");
}

async fn execute(state: Arc<AppState>, body: &str) -> (StatusCode, serde_json::Value) {
    call(
        state,
        Request::post("/restart-all")
            .header("content-type", "application/json")
            .body(Body::from(body.to_owned()))
            .unwrap(),
    )
    .await
}

/// 执行一次，断言这个工作负载因为复核被跳过：动作与原因如约定，没有重启结果，没有动它。
/// 返回它的报告项。
async fn assert_declined(
    fixture: &RealPathFixture,
    action: &str,
    reason: &str,
) -> serde_json::Value {
    let (status, body) = execute(fixture.state.clone(), EXECUTE).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert_eq!(data["mode"], "execute", "{body}");
    assert_eq!(data["items"].as_array().map(Vec::len), Some(1), "{body}");
    let item = &data["items"][0];
    assert_eq!(item["identifier"], USER, "{body}");
    assert_eq!(item["action"], action, "{body}");
    assert_eq!(item["reason"], reason, "{body}");
    assert!(item["result"].is_null(), "没有动它，就没有重启结果: {body}");
    assert_eq!(
        (
            data["summary"]["restarted"].as_u64(),
            data["summary"]["failed"].as_u64(),
            data["summary"]["skipped"].as_u64(),
            data["summary"]["remaining"].as_u64(),
        ),
        (Some(0), Some(0), Some(1), Some(0)),
        "{body}"
    );
    assert_untouched(fixture);
    item.clone()
}

/// 计划之后别的操作把这个工作负载重建成了当前镜像：默认只重启有漂移的，它已经不用重启了。
#[tokio::test]
async fn a_workload_aligned_by_another_operation_after_the_plan_is_left_alone() {
    let fixture = real_path_fixture().await;
    fixture
        .inventory
        .change_workload_after_next_listing(USER, |workload| {
            workload.image = workload.desired_image.clone();
        });

    let item = assert_declined(
        &fixture,
        execute::ACTION_SKIP_ALIGNED,
        "aligned by another operation after the plan was made",
    )
    .await;
    // 现状写复核时的样子，不是计划时的快照。
    assert_eq!(item["drifted"], false, "{item}");
    assert_eq!(item["current_image"], NEW_IMAGE, "{item}");
}

/// 计划之后 limits 变了：计划里预演过的资源限制不再适用，不能照着它把实例建回去。
#[tokio::test]
async fn a_workload_whose_limits_changed_after_the_plan_is_left_alone() {
    let fixture = real_path_fixture().await;
    fixture
        .inventory
        .change_workload_after_next_listing(USER, |workload| {
            workload
                .limits
                .insert("memory".to_string(), "4Gi".to_string());
        });

    let item = assert_declined(
        &fixture,
        execute::ACTION_SKIP_CHANGED,
        "the limits changed after the plan was made; run again to restart it with its current limits",
    )
    .await;
    assert_eq!(item["limits"]["memory"], "4Gi", "{item}");
}

/// 同名的工作负载换了一批身份：计划里的请求是照着旧身份拼的，不能拿去停新实例。
#[tokio::test]
async fn a_workload_replaced_by_another_identity_after_the_plan_is_left_alone() {
    let fixture = real_path_fixture().await;
    fixture
        .inventory
        .change_workload_after_next_listing(USER, |workload| {
            workload.identity_env.insert("USER_ID".into(), "8".into());
        });

    assert_declined(
        &fixture,
        execute::ACTION_SKIP_CHANGED,
        "the workload was replaced by a different identity after the plan was made; run again to pick up its current identity",
    )
    .await;
}

/// 计划之后这个工作负载被删掉重建过：身份、运行状态、镜像、limits 都和计划一样，只有 UID 不同。
/// 计划里的那个实例已经不在了，不照着它停现在这个；下一次调用按新清单来。
#[tokio::test]
async fn a_workload_recreated_after_the_plan_is_left_to_the_next_call() {
    let fixture = real_path_fixture().await;
    fixture
        .inventory
        .change_workload_after_next_listing(USER, |workload| {
            workload.uid = "uid-after-recreation".into();
        });

    let item = assert_declined(
        &fixture,
        execute::ACTION_SKIP_CHANGED,
        "the workload was recreated after the plan was made; run again to restart the current instance",
    )
    .await;
    assert_eq!(item["running"], true, "{item}");
    assert_eq!(item["drifted"], true, "{item}");
}

#[tokio::test]
async fn a_workload_scaled_to_zero_after_the_plan_is_left_alone() {
    let fixture = real_path_fixture().await;
    fixture
        .inventory
        .change_workload_after_next_listing(USER, |workload| {
            workload.replicas = 0;
        });

    let item = assert_declined(
        &fixture,
        execute::ACTION_SKIP_STOPPED,
        "scaled to 0 after the plan was made; the next start applies the current template",
    )
    .await;
    assert_eq!(item["running"], false, "{item}");
}

#[tokio::test]
async fn a_workload_removed_after_the_plan_is_not_resurrected() {
    let fixture = real_path_fixture().await;
    fixture.inventory.remove_after_next_listing(USER);

    let item = assert_declined(
        &fixture,
        execute::ACTION_SKIP_GONE,
        "the workload was removed after the plan was made; the next start applies the current template",
    )
    .await;
    assert_eq!(item["running"], false, "{item}");
}

/// 复核发生在拿到独占准入之后：另一个操作持着这个工作负载的准入时改了它，批量重启排到它之后
/// 读到的必须是改过之后的现场。读在拿准入之前的话，读到的是旧现场，停掉的就是新实例。
#[tokio::test]
async fn the_workload_is_re_read_after_acquiring_admission() {
    let fixture = real_path_fixture().await;
    // 另一个操作正持着这个工作负载的独占准入。
    let held = fixture
        .state
        .acquire_agent_workload(
            USER,
            &ServiceType::ComputerAgentRunner,
            WorkloadAdmissionMode::Exclusive,
        )
        .await
        .unwrap();
    let caller = tokio::spawn(execute(fixture.state.clone(), EXECUTE));
    tokio::time::timeout(Duration::from_secs(5), async {
        while fixture.inventory.listings() < 1 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the plan lists the inventory first");
    // 趁它还在等准入，那个操作把工作负载重建成了当前镜像。
    tokio::time::sleep(Duration::from_millis(300)).await;
    fixture.inventory.lock()[0].image = NEW_IMAGE.into();
    assert_eq!(fixture.runtime.stops(), 0, "拿不到准入就不能停旧实例");
    drop(held);

    let (status, body) = caller.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let item = &body["data"]["items"][0];
    assert_eq!(item["action"], execute::ACTION_SKIP_ALIGNED, "{body}");
    assert_eq!(
        item["reason"], "aligned by another operation after the plan was made",
        "{body}"
    );
    assert_eq!(item["drifted"], false, "{body}");
    assert_untouched(&fixture);
}

/// 现场读不到就不停：这一条按失败报，原因里带着读不到的事，不能拿旧计划硬着头皮重启。
#[tokio::test]
async fn a_workload_that_cannot_be_re_read_is_not_restarted() {
    let fixture = real_path_fixture().await;
    fixture.inventory.fail_listings_after(1);

    let (status, body) = execute(fixture.state.clone(), EXECUTE).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let item = &body["data"]["items"][0];
    assert_eq!(item["action"], execute::ACTION_RESTART, "{body}");
    assert_eq!(item["result"]["status"], "failed", "{body}");
    assert!(
        !item["result"]["spec_preserved"].as_bool().unwrap(),
        "{body}"
    );
    let message = item["result"]["message"].as_str().unwrap();
    assert!(
        message.contains("the workload could not be re-read before restarting it")
            && message.contains("controlled listing failure"),
        "{message}"
    );
    assert_eq!(body["data"]["summary"]["failed"], 1, "{body}");
    assert_untouched(&fixture);
}

/// 复核读的是轮到的那一个工作负载，不是清单里碰巧排在最前面的那个。
#[tokio::test]
async fn the_review_reads_the_workload_it_is_about() {
    let fixture = real_path_fixture().await;
    fixture
        .inventory
        .lock()
        .push(drifted_computer(OTHER_USER, "2026-11-02T00:00:00Z"));
    // 排在后面的那个在计划之后改了 limits；排在最前面的没变。
    fixture
        .inventory
        .change_workload_after_next_listing(OTHER_USER, |workload| {
            workload
                .limits
                .insert("memory".to_string(), "4Gi".to_string());
        });

    let (status, body) = execute(fixture.state.clone(), EXECUTE).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let unchanged = &body["data"]["items"][0];
    assert_eq!(unchanged["identifier"], USER, "{body}");
    assert_eq!(unchanged["action"], execute::ACTION_RESTART, "{body}");
    let changed = &body["data"]["items"][1];
    assert_eq!(changed["identifier"], OTHER_USER, "{body}");
    assert_eq!(changed["action"], execute::ACTION_SKIP_CHANGED, "{body}");
    // 是因为它自己的 limits 变了才被叫停，不是拿别的条目比出来的。
    assert_eq!(
        changed["reason"],
        "the limits changed after the plan was made; run again to restart it with its current limits",
        "{body}"
    );
    // 没变的那个照常停旧（能不能建成取决于有没有可写的 /app），变了的那个没动。
    assert_eq!(fixture.runtime.stops(), 1, "{body}");
    assert_eq!(body["data"]["summary"]["skipped"], 1, "{body}");
}

/// 关掉"只处理有漂移的"之后计划里就有它：镜像在计划之后变一致了，照常重启——复核只拦与计划对不上的，
/// 不替调用方改变主意。
#[tokio::test]
async fn an_aligned_workload_is_still_restarted_when_only_drifted_is_off() {
    let fixture = real_path_fixture().await;
    fixture
        .inventory
        .change_workload_after_next_listing(USER, |workload| {
            workload.image = workload.desired_image.clone();
        });

    let (status, body) = execute(
        fixture.state.clone(),
        r#"{"dry_run": false, "only_drifted": false}"#,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    // 复核放行：停旧建新照常走下去（能不能建成取决于有没有可写的 /app）。
    assert_eq!(fixture.runtime.stops(), 1, "{body}");
    assert_eq!(
        body["data"]["items"][0]["action"],
        execute::ACTION_RESTART,
        "{body}"
    );
}
