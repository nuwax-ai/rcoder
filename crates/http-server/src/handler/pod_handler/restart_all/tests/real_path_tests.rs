//! 走真实重启路径（停旧建新）的端到端用例。新建前 rcoder 会在 `/app` 下准备用户目录，
//! 只能在有可写 `/app` 的 Linux 环境里跑。
#![cfg(target_os = "linux")]

use axum::{
    body::Body,
    http::{Request, StatusCode},
};

use super::USER;
use super::call;
use super::execute;
use super::real_path::{RealPathFixture, real_path_fixture};

async fn execute(fixture: &RealPathFixture) -> serde_json::Value {
    let (status, body) = call(
        fixture.state.clone(),
        Request::post("/restart-all")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"dry_run": false}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// 现场没有变过的：复核放行，停旧建新照常走到，建新用的是预演过的 limits。
#[tokio::test]
async fn the_real_restart_path_creates_the_container_with_the_preserved_limits() {
    let fixture = real_path_fixture().await;

    let body = execute(&fixture).await;

    assert_eq!(body["success"], true, "{body}");
    let item = &body["data"]["items"][0];
    assert_eq!(item["action"], execute::ACTION_RESTART, "{body}");
    assert_eq!(
        item["result"]["status"], "ok",
        "{}",
        item["result"]["message"]
    );
    assert_eq!(item["result"]["spec_preserved"], true, "{body}");
    assert_eq!(fixture.runtime.stops(), 1);
    let created = fixture.runtime.created_limits();
    assert_eq!(created.len(), 1, "exactly one creation");
    let limits = created[0].as_ref().expect("the creation carries limits");
    assert_eq!(limits.cpu, Some(2.0));
    assert_eq!(limits.memory, Some(8.0 * 1024.0 * 1024.0 * 1024.0));
    assert_eq!(limits.ephemeral_storage_limit.as_deref(), Some("10Gi"));
    assert!(fixture.runtime.current().is_some());
}

/// 计划之后 limits 变了的那一个：第一次不会照着旧清单把实例停掉再建回旧规格；再调一次，按它此刻的
/// limits 重启。
#[tokio::test]
async fn a_rerun_restarts_the_workload_with_its_current_limits() {
    let fixture = real_path_fixture().await;
    fixture
        .inventory
        .change_workload_after_next_listing(USER, |workload| {
            workload
                .limits
                .insert("memory".to_string(), "4Gi".to_string());
        });

    let first = execute(&fixture).await;
    assert_eq!(
        first["data"]["items"][0]["action"],
        execute::ACTION_SKIP_CHANGED,
        "{first}"
    );
    assert_eq!(fixture.runtime.stops(), 0, "不能把新实例停掉");
    assert!(
        fixture.runtime.created_limits().is_empty(),
        "更不能照着旧清单把它建回旧规格"
    );

    let second = execute(&fixture).await;
    let item = &second["data"]["items"][0];
    assert_eq!(
        item["result"]["status"], "ok",
        "{}",
        item["result"]["message"]
    );
    assert_eq!(fixture.runtime.stops(), 1);
    let created = fixture.runtime.created_limits();
    assert_eq!(created.len(), 1);
    assert_eq!(
        created[0].as_ref().unwrap().memory,
        Some(4.0 * 1024.0 * 1024.0 * 1024.0)
    );
}
