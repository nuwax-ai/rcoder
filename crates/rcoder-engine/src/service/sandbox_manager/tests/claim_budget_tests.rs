//! 温池认领落库之后必须受总预算约束；超时先回收，再回落冷启动。

use std::time::Duration;

use shared_types::sandbox::{
    CreateSandboxParams, SandboxApiError, SandboxE2b, SandboxInstanceState, SandboxPrincipal,
};

use super::{Harness, TEMPLATE, warm_row};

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

fn assert_cold_start_error(error: SandboxApiError) {
    match error {
        SandboxApiError::Unavailable(reason) => assert!(
            reason.contains("wait ready") && reason.contains("not ready within"),
            "应当失败在冷启动的就绪预算，而不是温池认领：{reason}"
        ),
        other => panic!("expected a cold-start readiness error, got {other:?}"),
    }
}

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
async fn a_warm_claim_stuck_on_the_deadline_patch_is_bounded_and_falls_back() {
    let h = Harness::new(1).await;
    let warm = warm_row(
        "w-patch-hang",
        chrono::Utc::now().timestamp_micros(),
        SandboxInstanceState::WarmReady,
    );
    h.store.insert(warm.clone());
    h.api.seed_pod(&warm.pod_name);
    h.api.hold_deadline_patch();

    let principal = SandboxPrincipal::new("tenant-a", "key-1");
    let request = params(Some("claim-patch"));
    let create = h.manager.create(&principal, &request);
    tokio::pin!(create);
    tokio::select! {
        _ = h.api.wait_until_a_deadline_patch_is_held() => {}
        result = &mut create => panic!("create returned before the deadline PATCH was issued: {result:?}"),
    }
    // 让 5 秒认领预算先到点，再放行服务器上的挂起请求并观察回收 + 冷启动。
    tokio::time::sleep(Duration::from_millis(5500)).await;
    h.api.release_deadline_patch();
    let error = tokio::time::timeout(Duration::from_secs(10), create)
        .await
        .expect("warm claim did not respect its total budget")
        .expect_err("the fake cold pod never becomes ready");
    assert_cold_start_error(error);
    assert!(h.api.deadline(&warm.pod_name).is_some());
    assert_cold_fallback(&h, "w-patch-hang", Some("claim-patch"));
}

#[tokio::test]
async fn a_warm_claim_stuck_on_pod_status_is_also_bounded() {
    let h = Harness::new(1).await;
    let warm = warm_row(
        "w-get-hang",
        chrono::Utc::now().timestamp_micros(),
        SandboxInstanceState::WarmReady,
    );
    h.store.insert(warm.clone());
    h.api.seed_pod(&warm.pod_name);
    h.api.hold_pod_status();

    let principal = SandboxPrincipal::new("tenant-a", "key-1");
    let request = params(None);
    let create = h.manager.create(&principal, &request);
    tokio::pin!(create);
    tokio::select! {
        _ = h.api.wait_until_a_pod_status_is_held() => {}
        result = &mut create => panic!("create returned before the Pod query was issued: {result:?}"),
    }
    tokio::time::sleep(Duration::from_millis(5500)).await;
    h.api.release_pod_status();
    let error = tokio::time::timeout(Duration::from_secs(10), create)
        .await
        .expect("warm claim did not respect its total budget")
        .expect_err("the fake cold pod never becomes ready");
    assert_cold_start_error(error);
    assert_cold_fallback(&h, "w-get-hang", None);
}
