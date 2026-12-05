//! 温池认领落库之后必须受总预算约束；超时先回收，再回落冷启动。
//!
//! 两个用例都让卡住的那一步**一直卡着**（闸门不放），所以 create 能返回只能是因为认领预算到了——
//! 靠"过一会儿放开闸门"写出来的用例证明不了预算：没有预算时它也会在放开之后自己走完。

use std::time::{Duration, Instant};

use shared_types::sandbox::{
    CreateSandboxParams, SandboxApiError, SandboxE2b, SandboxInstanceState, SandboxPrincipal,
};

use super::{Harness, TEMPLATE, warm_row};

/// 认领落库之后的总预算，与编排核心里的一致。
const WARM_CLAIM_BUDGET: Duration = Duration::from_secs(5);

fn params(idempotency_key: Option<&str>) -> CreateSandboxParams {
    CreateSandboxParams {
        template_id: TEMPLATE.to_string(),
        timeout_seconds: Some(60),
        env: Vec::new(),
        metadata: None,
        volume_mounts: Vec::new(),
        idempotency_key: idempotency_key.map(str::to_string),
    }
}

fn seed_warm(h: &Harness, sandbox_id: &str, gate: impl FnOnce(&Harness)) {
    let warm = warm_row(
        sandbox_id,
        chrono::Utc::now().timestamp_micros(),
        SandboxInstanceState::WarmReady,
    );
    h.api.seed_pod(&warm.pod_name);
    h.store.insert(warm);
    gate(h);
}

fn assert_cold_start_error(error: SandboxApiError) {
    match error {
        SandboxApiError::Unavailable(reason) => assert!(
            reason.contains("wait ready") && reason.contains("not ready within"),
            "应当失败在冷启动的就绪预算，而不是温池认领：{reason}"
        ),
        other => panic!("expected a cold-start readiness error, got {other:?}"),
    }
}

/// 被放弃的认领已经回收（行 Deleted、Pod 删掉），冷启动照常走了：带同一个幂等键的请求没有被
/// 那条 Initializing 的旧行挡成 409。
fn assert_cold_fallback(h: &Harness, warm_id: &str, idempotency_key: Option<&str>) {
    assert_eq!(
        h.row(warm_id).expect("warm row").desired_state,
        SandboxInstanceState::Deleted
    );
    assert!(
        h.api
            .deleted()
            .iter()
            .any(|pod| pod == &format!("e2b-warm-{warm_id}"))
    );
    let rows = h.store.rows();
    assert!(
        rows.iter().any(|row| {
            row.tenant_id == "tenant-a"
                && row.sandbox_id != warm_id
                && row.idempotency_key.as_deref() == idempotency_key
                && row.desired_state == SandboxInstanceState::Failed
        }),
        "超时回收后应走冷启动，而不是被旧行的 idempotency key 挡住"
    );
}

#[tokio::test]
async fn a_warm_claim_stuck_on_the_deadline_patch_gives_up_within_the_budget() {
    let h = Harness::new(1).await;
    seed_warm(&h, "w-patch-hang", |h| h.api.hold_deadline_patch());

    let principal = SandboxPrincipal::new("tenant-a", "key-1");
    let request = params(Some("claim-patch"));
    let started = Instant::now();
    let create = h.manager.create(&principal, &request);
    tokio::pin!(create);
    tokio::select! {
        _ = h.api.wait_until_a_deadline_patch_is_held() => {}
        result = &mut create => panic!("create returned before the deadline PATCH was issued: {result:?}"),
    }

    let error = tokio::time::timeout(Duration::from_secs(9), create)
        .await
        .expect("the deadline PATCH never answers: create must give up within the claim budget")
        .expect_err("the fake cold pod never becomes ready");

    assert_cold_start_error(error);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= WARM_CLAIM_BUDGET,
        "认领不能早于预算就放弃：{elapsed:?}"
    );
    assert_eq!(
        h.api.deadline("e2b-warm-w-patch-hang"),
        None,
        "那个 PATCH 一直没有得到应答，闸门从没放开"
    );
    assert_cold_fallback(&h, "w-patch-hang", Some("claim-patch"));
}

#[tokio::test]
async fn a_warm_claim_stuck_on_the_pod_query_gives_up_within_the_budget() {
    let h = Harness::new(1).await;
    seed_warm(&h, "w-get-hang", |h| h.api.hold_pod_status());

    let principal = SandboxPrincipal::new("tenant-a", "key-1");
    let request = params(None);
    // 放到独立的任务里跑：下面的断言要在 create 还没返回的时候看库里的行。
    let mut create = tokio::spawn({
        let manager = h.manager.clone();
        async move { manager.create(&principal, &request).await }
    });
    tokio::select! {
        _ = h.api.wait_until_a_pod_status_is_held() => {}
        result = &mut create => panic!("create returned before the Pod query was issued: {result:?}"),
    }

    // 查询还卡着：这一行已经被回收了（回收不经过那次查询）——说明认领是按预算放弃的，
    // 不是等查询回来才失败的。
    tokio::time::sleep(WARM_CLAIM_BUDGET + Duration::from_millis(300)).await;
    assert!(
        !create.is_finished(),
        "冷启动的 Pod 一直不就绪，create 要等查询放开之后才会返回"
    );
    assert_eq!(
        h.row("w-get-hang").expect("warm row").desired_state,
        SandboxInstanceState::Deleted,
        "预算到点之后、查询还没有回来，这一行就必须已经回收"
    );
    assert!(
        h.api
            .deleted()
            .iter()
            .any(|pod| pod == "e2b-warm-w-get-hang"),
        "它的 Pod 也删了"
    );

    // 冷启动也要查 Pod：放开闸门让它走完
    h.api.release_pod_status();
    let error = tokio::time::timeout(Duration::from_secs(5), create)
        .await
        .expect("the cold start finishes once Pod queries answer again")
        .expect("the create task never panics")
        .expect_err("the fake cold pod never becomes ready");
    assert_cold_start_error(error);
    assert_cold_fallback(&h, "w-get-hang", None);
}
