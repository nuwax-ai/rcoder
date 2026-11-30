//! 温池认领失败必须回落冷启动：Pod 可能已被优先级抢占，不能让用户吃一个 500。

use shared_types::sandbox::{
    CreateSandboxParams, SandboxE2b, SandboxInstanceState, SandboxPrincipal,
};

use super::{Harness, TEMPLATE, warm_row};

#[tokio::test]
async fn a_claim_whose_pod_was_preempted_falls_back_to_a_cold_start() {
    let h = Harness::new(1).await;
    // 只落 WarmReady 行，不建 Pod：模拟它刚被调度器抢占
    let warm = warm_row(
        "w-preempted",
        chrono::Utc::now().timestamp_micros(),
        SandboxInstanceState::WarmReady,
    );
    h.store.insert(warm);

    let principal = SandboxPrincipal::new("tenant-a", "key-1");
    let params = CreateSandboxParams {
        template_id: TEMPLATE.to_string(),
        timeout_seconds: Some(60),
        env: Vec::new(),
        metadata: None,
        volume_mounts: Vec::new(),
        idempotency_key: None,
    };

    let error = h
        .manager
        .create(&principal, &params)
        .await
        .expect_err("the fake cold pod never becomes ready");

    // 旧行为：直接返回 warm-pool pod no longer exists（Unavailable）。
    // 新行为：那个实例被收掉，create 继续走冷启动，最后死在冷启动的就绪预算。
    match error {
        shared_types::sandbox::SandboxApiError::Unavailable(reason) => {
            assert!(
                reason.contains("wait ready") && reason.contains("not ready within"),
                "应当失败在冷启动的就绪预算，而不是温池认领：{reason}"
            );
        }
        other => panic!("expected a cold-start readiness error, got {other:?}"),
    }
    assert_eq!(
        h.row("w-preempted").expect("warm row").desired_state,
        SandboxInstanceState::Deleted
    );
    let rows = h.store.rows();
    assert_eq!(rows.len(), 2, "一条被收掉的温池行 + 一条冷启动失败行");
    assert!(
        rows.iter()
            .any(|row| row.desired_state == SandboxInstanceState::Failed
                && row.tenant_id == "tenant-a"
                && row.sandbox_id != "w-preempted")
    );
}
