//! 部署状态轮询对 app-cli 管理口的寻址。

/// 宿主机 Published：部署状态轮询拨容器发布到宿主机的管理口，不拨容器 IP
/// （夹具里的实例 IP `10.0.0.5` 不可达，只有登记的宿主机端口上有应答）。
#[cfg(feature = "deploy-host")]
#[tokio::test]
async fn deploy_host_status_poll_goes_through_the_published_admin_port() {
    use crate::test_support::{MockRuntime, test_service};
    use axum::{Json, Router, routing::get};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const APP: &str = "waitpublished";
    const OPERATION: &str = "op-published";
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = reads.clone();
    let router = Router::new().route(
        "/v1/deploy/status",
        get(move || {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, Ordering::SeqCst);
                Json(serde_json::json!({"data": {
                    "protocol_version": shared_types::APP_CLI_UNIFIED_DEPLOY_PROTOCOL,
                    "phase": "orchestrating",
                    "operation": {
                        "operation_id": OPERATION,
                        "deployment_generation_id": OPERATION,
                        "request_release_id": "request",
                        "artifact_release_id": "artifact",
                        "deploy_stage": "succeeded", "persisted": true,
                        "phase": "orchestrating", "error": null
                    }
                }}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listen");
    let admin_port = listener.local_addr().expect("address").port();
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.expect("serve");
    });

    let root = tempfile::tempdir().expect("root");
    let runtime = Arc::new(MockRuntime::default());
    runtime.deployments.insert(
        APP.into(),
        container_runtime_api::DeploymentStatus {
            app_id: APP.into(),
            replicas: 1,
            ready_replicas: 1,
            phase: "Running".into(),
            pod_ip: Some("10.0.0.5".into()),
            ..Default::default()
        },
    );
    runtime.specs.insert(
        APP.into(),
        container_runtime_api::ContainerSpecSnapshot {
            env: Some(
                [
                    (
                        shared_types::APP_DEPLOY_OPERATION_ID.to_string(),
                        OPERATION.to_string(),
                    ),
                    ("APP_CLI_DEPLOY_TOKEN".to_string(), "token".to_string()),
                ]
                .into_iter()
                .collect(),
            ),
            ..Default::default()
        },
    );
    shared_types::published::register_port(
        &shared_types::app_runtime_container_name(APP),
        shared_types::APP_CLI_ADMIN_PORT,
        admin_port,
    );
    let service = test_service(root.path(), runtime).await;
    let guard = service
        .acquire_process_release_lock(APP)
        .await
        .expect("lock");

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        service.wait_deploy_stage(APP, OPERATION, &guard),
    )
    .await
    .expect("the published admin port answers on the first poll")
    .expect("deploy stage done");
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    server.abort();
}
