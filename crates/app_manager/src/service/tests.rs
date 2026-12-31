use super::*;
use std::sync::atomic::Ordering;

use crate::models::ResourceLimits;
use crate::test_support::{
    MockRuntime, StubDevCleanup, release_lock, restart_image_env, test_service,
};
use container_runtime_api::StorageResizeOutcome;

pub(crate) fn create_request(app_id: &str) -> CreateAppRequest {
    CreateAppRequest {
        app_id: Some(app_id.to_owned()),
        lifecycle_id: None,
        request_id: None,
        name: "r2app".into(),
        image: Some("registry.example/app-runtime:test".into()),
        command: None,
        env: None,
        secrets: None,
        resources: None,
        ports: None,
        health_check: None,
        tenant_id: None,
        space_id: None,
        recycle_enabled: None,
        idle_timeout_seconds: None,
    }
}

#[tokio::test]
async fn docker_startup_restores_only_current_running_http_backends() {
    let root = tempfile::tempdir().expect("tempdir");
    let runtime = Arc::new(MockRuntime::default());
    let mut service = test_service(root.path(), runtime.clone()).await;
    service.config.http_expose = HttpExpose::Pingora;
    let pingora = Arc::new(PingoraProxyService::new(
        rcoder_proxy::ProxyConfig::default(),
    ));
    service.pingora = Some(pingora.clone());
    for (app_id, running, matching) in [
        ("runningapp", true, true),
        ("stoppedapp", false, true),
        ("foreignapp", true, false),
    ] {
        let identity = service
            .metadata
            .store
            .ensure_identity(app_id)
            .await
            .expect("application identity");
        runtime.deployments.insert(
            app_id.into(),
            DeploymentStatus {
                app_id: app_id.into(),
                lifecycle_id: Some(if matching {
                    identity.lifecycle_id
                } else {
                    "oldlifecycle".into()
                }),
                replicas: i32::from(running),
                pod_ip: running.then(|| "10.0.0.7".into()),
                ports: vec![AppPortStatus {
                    name: "http".into(),
                    port: 9080,
                    expose_type: container_runtime_api::ExposeType::Http,
                    external_port: None,
                }],
                ..Default::default()
            },
        );
    }
    service
        .rebuild_pingora_backends()
        .await
        .expect("rebuild routes");
    assert!(pingora.remove_app_backend("runningapp", 9080));
    assert!(!pingora.remove_app_backend("stoppedapp", 9080));
    assert!(!pingora.remove_app_backend("foreignapp", 9080));
    assert_eq!(service.registered_http_ports("stoppedapp"), vec![9080]);
}

#[tokio::test]
async fn failed_update_restores_registered_ports_not_drifted_live_ports() {
    let root = tempfile::tempdir().expect("tempdir");
    let runtime = Arc::new(MockRuntime::default());
    let mut service = test_service(root.path(), runtime.clone()).await;
    service
        .metadata
        .store
        .ensure_identity("portdrift")
        .await
        .expect("owner identity");
    service.pingora = Some(Arc::new(PingoraProxyService::new(
        rcoder_proxy::ProxyConfig::default(),
    )));
    runtime.deployments.insert(
        "portdrift".into(),
        DeploymentStatus {
            app_id: "portdrift".into(),
            phase: "Running".into(),
            pod_ip: Some("10.0.0.1".into()),
            ..Default::default()
        },
    );
    runtime.specs.insert(
        "portdrift".into(),
        container_runtime_api::ContainerSpecSnapshot {
            ports: Some(vec![container_runtime_api::AppPortSpec {
                name: "http".into(),
                port: 9081,
                expose_type: container_runtime_api::ExposeType::Http,
                strip_prefix: None,
            }]),
            ..Default::default()
        },
    );
    service
        .register_pingora_backends("portdrift", &[9080], "10.0.0.1")
        .await;
    runtime.create_fails.store(true, Ordering::SeqCst);
    let request = UpdateAppRequest {
        request_id: None,
        lifecycle_id: None,
        image: Some("registry.example/app-runtime:test".into()),
        name: None,
        env: None,
        secrets: None,
        resources: None,
        header_resources: None,
        tenant_id: None,
        space_id: None,
        recycle_enabled: None,
        idle_timeout_seconds: None,
        expected_resource_version: None,
    };
    assert!(service.update_app("portdrift", request).await.is_err());
    assert_eq!(
        runtime.create_calls.load(Ordering::SeqCst),
        1,
        "patch was attempted"
    );
    assert_eq!(service.registered_http_ports("portdrift"), vec![9080]);
}

/// 外部 delete 快失败 + 版本保护两段覆盖：
/// 1. 锁被进行中操作持有 → 立即 Conflict（不排队——旧"等锁后复查版本"场景
///    在新语义下不可达）；
/// 2. 释放锁后以过期 expected_resource_version 重新发起 → 仍 Conflict，
///    拿锁后复查版本防误删的保护不丢失（delete/PVC 销毁调用均为 0）。
#[tokio::test]
async fn busy_delete_fails_fast_and_stale_version_conflicts_after_release() {
    let root = tempfile::tempdir().expect("tempdir");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(root.path(), runtime.clone()).await;
    service
        .metadata
        .store
        .ensure_identity("deleterace")
        .await
        .expect("owner identity");
    runtime.deployments.insert(
        "deleterace".into(),
        DeploymentStatus {
            app_id: "deleterace".into(),
            phase: "Running".into(),
            resource_version: Some("1".into()),
            ..Default::default()
        },
    );
    // 段 1：锁被占 → 有界时间内 Conflict（1s 是测试防挂预算，不是 HTTP SLA；
    // 等待语义回归时此处超时失败而非挂死）。
    let writer = service
        .acquire_process_release_lock("deleterace")
        .await
        .expect("writer lock");
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        service.delete_app("deleterace", true, Some("1")),
    )
    .await
    .expect("busy delete must not queue behind the held lock")
    .expect_err("held lock must reject delete");
    // A bare lease has no durable holder; preserve the unknown window without
    // manufacturing a Start/Pending sentinel or exposing a runtime token.
    assert_eq!(error.code(), shared_types::ERR_OPERATION_IN_PROGRESS);
    assert!(matches!(
        &error,
        AppOperationError::OperationInProgress { blocker: None, .. }
    ));
    assert_eq!(
        error.operation_in_progress_data(),
        Some(shared_types::OperationInProgressData::default())
    );
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 0);
    // 版本在锁被占期间漂移（旧测试的竞争窗口，如今只能发生在拒绝之后）。
    runtime
        .deployments
        .get_mut("deleterace")
        .expect("deployment")
        .resource_version = Some("2".into());
    drop(writer);
    // 段 2：锁已释放，过期版本重新发起 → 版本复查仍拒绝，零物理副作用。
    let error = service
        .delete_app("deleterace", true, Some("1"))
        .await
        .expect_err("stale expected version must conflict after lock release");
    assert!(
        matches!(error.root_cause(), AppOperationError::Conflict(message)
            if message.contains("resource version mismatch: expected=1, actual=2")),
        "got: {error}"
    );
    assert_eq!(error.code(), shared_types::ERR_CONFLICT);
    let operation = service
        .metadata
        .store
        .get_operation(
            "deleterace",
            error.operation_id().expect("admitted delete identity"),
        )
        .await
        .expect("operation query")
        .expect("durable delete receipt");
    assert_eq!(
        operation.error_code.as_deref(),
        Some(shared_types::ERR_CONFLICT)
    );
    assert_eq!(operation.state, shared_types::UserAppOperationState::Failed);
    assert_eq!(operation.step, "rejected_without_mutation");
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn independent_services_share_application_file_lock() {
    let root = tempfile::tempdir().expect("tempdir");
    let first = test_service(root.path(), Arc::new(MockRuntime::default())).await;
    let second = test_service(root.path(), Arc::new(MockRuntime::default())).await;
    let held = first
        .acquire_process_release_lock("crossprocess")
        .await
        .expect("first lock");
    let contender = second.acquire_process_release_lock("crossprocess");
    tokio::pin!(contender);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), contender.as_mut())
            .await
            .is_err()
    );
    drop(held);
    let guard = tokio::time::timeout(std::time::Duration::from_secs(2), contender)
        .await
        .expect("released lock must progress")
        .expect("second lock");
    drop(guard);
}

/// 外部 stop 快失败：锁被进行中操作持有 → 有界时间内 Conflict，不排队、
/// 零副作用（无运行时变更/无本次操作持久记录/无唤醒围栏变化）；释放锁
/// 不会使被拒请求自行执行；释放后重新发起的新请求正常完成。
#[tokio::test]
async fn stop_conflicts_immediately_while_release_lock_held() {
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "stopbusy").await;
    let held = service
        .acquire_process_release_lock("stopbusy")
        .await
        .expect("held lock");
    let request = shared_types::UserAppControlRequest {
        lifecycle_id: None,
        request_id: Some("stopbusyreject".into()),
    };
    // 1s = 测试防挂预算，不是 HTTP SLA；等待语义回归时此处超时失败而非挂死。
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        service.stop_app_controlled("stopbusy", request.clone()),
    )
    .await
    .expect("stop must not queue behind the held lock")
    .expect_err("held lock must reject stop");
    // A bare lease has no durable holder; preserve the unknown window without
    // manufacturing a Start/Pending sentinel or exposing a runtime token.
    assert_eq!(error.code(), shared_types::ERR_OPERATION_IN_PROGRESS);
    assert!(matches!(
        &error,
        AppOperationError::OperationInProgress { blocker: None, .. }
    ));
    assert_eq!(
        error.operation_in_progress_data(),
        Some(shared_types::OperationInProgressData::default())
    );
    // 拒绝后零副作用
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        runtime
            .deployments
            .get("stopbusy")
            .expect("deployment")
            .replicas,
        1,
        "rejected stop must not touch the running workload"
    );
    assert!(
        service
            .get_control_operation_by_request("stopbusy", "stopbusyreject")
            .await
            .expect("operation query")
            .is_none(),
        "rejected stop must leave no durable operation record"
    );
    assert!(!service.activity.is_wake_blocked("stopbusy"));
    // 释放锁不会使被拒请求自行执行（锁不排队 ≠ 延迟执行）
    drop(held);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        runtime.scale_calls.load(Ordering::SeqCst),
        0,
        "rejected stop must not auto-execute after lock release"
    );
    // 释放后重新发起新请求（同一 request_id 亦证明拒绝未留下持久痕迹）→ 正常完成
    service
        .stop_app_controlled("stopbusy", request)
        .await
        .expect("fresh stop after release");
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        runtime
            .deployments
            .get("stopbusy")
            .expect("deployment")
            .replicas,
        0
    );
    let operation = service
        .get_control_operation_by_request("stopbusy", "stopbusyreject")
        .await
        .expect("operation query")
        .expect("operation record");
    assert_eq!(operation.kind, shared_types::UserAppOperationKind::Stop);
    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::Succeeded
    );
}

/// 外部 restart（无 url 路径）快失败：与 stop 同款断言矩阵。
#[tokio::test]
async fn restart_conflicts_immediately_while_restart_lock_held() {
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "restartbusy").await;
    let held = service
        .acquire_process_release_lock("restartbusy")
        .await
        .expect("held lock");
    let request = shared_types::UserAppControlRequest {
        lifecycle_id: None,
        request_id: Some("restartbusyreject".into()),
    };
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        service.restart_app_controlled("restartbusy", request.clone()),
    )
    .await
    .expect("restart must not queue behind the held lock")
    .expect_err("held lock must reject restart");
    // A bare lease has no durable holder; preserve the unknown window without
    // manufacturing a Start/Pending sentinel or exposing a runtime token.
    assert_eq!(error.code(), shared_types::ERR_OPERATION_IN_PROGRESS);
    assert!(matches!(
        &error,
        AppOperationError::OperationInProgress { blocker: None, .. }
    ));
    assert_eq!(
        error.operation_in_progress_data(),
        Some(shared_types::OperationInProgressData::default())
    );
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
    assert!(
        service
            .get_control_operation_by_request("restartbusy", "restartbusyreject")
            .await
            .expect("operation query")
            .is_none(),
        "rejected restart must leave no durable operation record"
    );
    drop(held);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        runtime.scale_calls.load(Ordering::SeqCst),
        0,
        "rejected restart must not auto-execute after lock release"
    );
    service
        .restart_app_controlled("restartbusy", request)
        .await
        .expect("fresh restart after release");
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        runtime
            .deployments
            .get("restartbusy")
            .expect("deployment")
            .phase,
        "Running"
    );
    let operation = service
        .get_control_operation_by_request("restartbusy", "restartbusyreject")
        .await
        .expect("operation query")
        .expect("operation record");
    assert_eq!(operation.kind, shared_types::UserAppOperationKind::Restart);
    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::Succeeded
    );
}

/// 外部 delete 快失败：锁被占立即 Conflict，身份/运行态/持久记录零变化；
/// 释放后被拒请求不自行执行；重新发起的新删除正常完成。
#[tokio::test]
async fn delete_conflicts_immediately_while_release_lock_held() {
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "deletebusy").await;
    let held = service
        .acquire_process_release_lock("deletebusy")
        .await
        .expect("held lock");
    let request = DeleteAppRequest {
        lifecycle_id: None,
        request_id: Some("deletebusyreject".into()),
        purge: Some(false),
        expected_resource_version: None,
    };
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        service.delete_app_controlled("deletebusy", request.clone()),
    )
    .await
    .expect("delete must not queue behind the held lock")
    .expect_err("held lock must reject delete");
    // A bare lease has no durable holder; preserve the unknown window without
    // manufacturing a Start/Pending sentinel or exposing a runtime token.
    assert_eq!(error.code(), shared_types::ERR_OPERATION_IN_PROGRESS);
    assert!(matches!(
        &error,
        AppOperationError::OperationInProgress { blocker: None, .. }
    ));
    assert_eq!(
        error.operation_in_progress_data(),
        Some(shared_types::OperationInProgressData::default())
    );
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 0);
    assert!(
        runtime.deployments.contains_key("deletebusy"),
        "rejected delete must keep the running workload"
    );
    assert!(
        service
            .metadata
            .store
            .get_application("deletebusy")
            .await
            .expect("identity query")
            .is_some(),
        "rejected delete must keep the lifecycle identity"
    );
    assert!(
        service
            .get_control_operation_by_request("deletebusy", "deletebusyreject")
            .await
            .expect("operation query")
            .is_none(),
        "rejected delete must leave no durable operation record"
    );
    drop(held);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        runtime.delete_calls.load(Ordering::SeqCst),
        0,
        "rejected delete must not auto-execute after lock release"
    );
    service
        .delete_app_controlled("deletebusy", request)
        .await
        .expect("fresh delete after release");
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 1);
    assert!(!runtime.deployments.contains_key("deletebusy"));
}

/// 等待语义保留：无 url 的外部 start 与内部回收器（recycle_app）在锁被占
/// 期间保持排队（有界窗口内不返回，更不返回 Conflict），释放锁后继续完成。
/// 与快失败测试互为对照——防止把 try 锁误扩散到等待型入口。
#[tokio::test]
async fn start_and_recycle_keep_waiting_for_the_held_lock() {
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "waitqueue").await;

    // 阶段 1：内部回收路径（recycle_app → wake_on_traffic=true）保持等待
    let held = service
        .acquire_process_release_lock("waitqueue")
        .await
        .expect("held lock");
    let recycle = service.recycle_app("waitqueue");
    tokio::pin!(recycle);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), recycle.as_mut())
            .await
            .is_err(),
        "internal recycler must keep waiting for the lock instead of failing fast"
    );
    drop(held);
    tokio::time::timeout(std::time::Duration::from_secs(5), recycle)
        .await
        .expect("recycle proceeds after lock release")
        .expect("recycle succeeds");
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 1);
    {
        let deployment = runtime.deployments.get("waitqueue").expect("deployment");
        assert_eq!(deployment.replicas, 0);
        assert_eq!(deployment.wake_on_traffic, Some(true));
    }

    // 阶段 2：无 url 的外部 start 保持等待
    let held = service
        .acquire_process_release_lock("waitqueue")
        .await
        .expect("held lock again");
    let start = service.start_app_controlled(
        "waitqueue",
        shared_types::UserAppControlRequest {
            lifecycle_id: None,
            request_id: Some("waitqueuestart".into()),
        },
    );
    tokio::pin!(start);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), start.as_mut())
            .await
            .is_err(),
        "external start (no url) must keep waiting for the lock instead of failing fast"
    );
    drop(held);
    tokio::time::timeout(std::time::Duration::from_secs(5), start)
        .await
        .expect("start proceeds after lock release")
        .expect("start succeeds");
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        runtime
            .deployments
            .get("waitqueue")
            .expect("deployment")
            .replicas,
        1
    );
}

/// 跨实例文件锁层同样快失败：两个独立 AppService 共用锁根，第一实例持锁
/// （进程 Mutex + flock）时，第二实例的外部 stop/restart/delete 都必须在
/// 文件锁层立即 Conflict（不能只测同一实例的进程 Mutex）。
#[tokio::test]
async fn external_operations_fail_fast_across_service_file_lock() {
    let root = tempfile::tempdir().expect("tempdir");
    let first = test_service(root.path(), Arc::new(MockRuntime::default())).await;
    // Establish the actual authority and runtime before testing ownership:
    // absence must still fail as ERR_APP_NOT_FOUND before restart admission.
    let (second, second_runtime) = created_app_service(root.path(), "crosslock").await;
    let lifecycle_before = second.get_lifecycle("crosslock").await.unwrap();
    let counters = || {
        (
            second_runtime.create_calls.load(Ordering::SeqCst),
            second_runtime.scale_calls.load(Ordering::SeqCst),
            second_runtime.delete_calls.load(Ordering::SeqCst),
            second_runtime.destroy_pvc_calls.load(Ordering::SeqCst),
        )
    };
    let baseline = counters();
    assert_eq!(
        baseline.0, 1,
        "fixture must have performed real create admission"
    );
    let held = first
        .acquire_process_release_lock("crosslock")
        .await
        .expect("first instance lock");

    let control = shared_types::UserAppControlRequest {
        lifecycle_id: None,
        request_id: Some("crosslockreject".into()),
    };

    // 三个外部入口返回类型不同（stop/restart=AppRuntimeInfo，delete=()），
    // 用泛型 helper 收敛"文件锁层快失败"断言。
    async fn expect_file_lock_conflict<T>(label: &str, future: impl Future<Output = AppResult<T>>) {
        let error = match tokio::time::timeout(std::time::Duration::from_secs(1), future).await {
            Ok(Err(error)) => error,
            Ok(Ok(_)) => panic!("{label} must be rejected by the cross-instance file lock"),
            Err(_) => {
                panic!("{label} must not queue behind the cross-instance file lock")
            }
        };
        assert_eq!(
            error.code(),
            shared_types::ERR_OPERATION_IN_PROGRESS,
            "{label} got: {error}"
        );
        assert!(
            matches!(
                &error,
                AppOperationError::OperationInProgress { blocker: None, .. }
            ),
            "{label} got: {error}"
        );
        assert_eq!(error.operation_id(), None);
        assert_eq!(
            error.operation_in_progress_data(),
            Some(shared_types::OperationInProgressData::default())
        );
    }

    expect_file_lock_conflict(
        "stop",
        second.stop_app_controlled("crosslock", control.clone()),
    )
    .await;
    expect_file_lock_conflict(
        "restart",
        second.restart_app_controlled("crosslock", control.clone()),
    )
    .await;
    expect_file_lock_conflict(
        "delete",
        second.delete_app_controlled(
            "crosslock",
            DeleteAppRequest {
                lifecycle_id: None,
                request_id: Some("crosslockrejectdelete".into()),
                purge: Some(false),
                expected_resource_version: None,
            },
        ),
    )
    .await;
    assert_eq!(
        counters(),
        baseline,
        "rejected requests must not change runtime resources"
    );
    assert_eq!(
        second.get_lifecycle("crosslock").await.unwrap(),
        lifecycle_before
    );
    for request_id in ["crosslockreject", "crosslockrejectdelete"] {
        assert!(
            second
                .get_control_operation_by_request("crosslock", request_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    // 释放后第二实例可正常取得文件锁（等待版语义未变，见
    // independent_services_share_application_file_lock）。
    drop(held);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        counters(),
        baseline,
        "rejected requests must not execute after release"
    );
    let guard = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        second.acquire_process_release_lock("crosslock"),
    )
    .await
    .expect("released file lock must progress")
    .expect("second instance lock");
    guard.finish().await.expect("finish guard");
}

/// 按指定 access_mode 直构造 AppService（K8s 分支测试用；test_support 的
/// test_service 固定 Docker，本任务六文件范围内不改 test_support）。
async fn test_service_with_mode(
    workspace_root: &std::path::Path,
    runtime: Arc<MockRuntime>,
    access_mode: AppAccessMode,
) -> AppService {
    tokio::fs::create_dir_all(workspace_root)
        .await
        .expect("test workspace");
    // Turso 实例独占目录：独立子目录避免同 root 多实例锁冲突
    let metadata_dir = workspace_root.join(format!("metadata-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&metadata_dir)
        .await
        .expect("metadata directory");
    let store = rcoder_storage::userapp_lifecycle::TursoUserAppStore::open_exclusive(
        &metadata_dir.join("userapp.turso.db"),
    )
    .await
    .expect("Turso metadata store");
    let config = AppManagerConfig {
        workspace_root: Some(workspace_root.to_string_lossy().into_owned()),
        operation_lock_root: workspace_root.to_string_lossy().into_owned(),
        access_mode,
        ..AppManagerConfig::default()
    };
    let store = Arc::new(store);
    AppService {
        operation_flight: Arc::default(),
        file_credentials: std::sync::OnceLock::new(),
        config,
        runtime: runtime as Arc<dyn UserAppRuntime>,
        activity: Arc::new(AppActivityRegistry::new(std::time::Duration::from_secs(
            300,
        ))),
        pingora: None,
        pingora_ports: DashMap::new(),
        release_locks: DashMap::new(),
        metadata: AppMetadataStore::new(store),
        dev_cleanup: std::sync::RwLock::new(None),
        dev_locator: std::sync::RwLock::new(None),
        builder_recovery: std::sync::RwLock::new(None),
        readiness_reader: std::sync::RwLock::new(None),
        dbx_prober: std::sync::RwLock::new(None),
        deploy_list_cache: tokio::sync::Mutex::new(None),
    }
}

/// K8s 模式租约冲突快失败：operation_guard 的 K8s 分支经 acquire_app_operation
/// 取得跨副本租约；受控 runtime 报告租约被占（MockRuntime 的 Conflict 与
/// OperationInProgress 在 map_runtime_error 同一映射臂）→ 外部 stop 立即
/// Conflict、不重试不排队、零运行时变更；租约释放后可正常取得。
#[tokio::test]
async fn kubernetes_waiting_acquire_polls_until_lease_released() {
    // K8s 模式等待语义：wait=true 时租约被占轮询直至持有者释放
    //（131 实测修复前 start 无 url 在忙锁下立即 ERR_CONFLICT）
    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service =
        test_service_with_mode(directory.path(), runtime.clone(), AppAccessMode::Kubernetes).await;
    service
        .metadata
        .store
        .ensure_identity("k8swait")
        .await
        .expect("identity");
    // 他者持有租约
    runtime.lease_held.store(true, Ordering::SeqCst);
    let process = service
        .release_locks
        .entry((
            "k8swait".to_owned(),
            shared_types::UserAppOperationScope::Prod,
        ))
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
        .lock_owned()
        .await;
    let waiting = service.operation_guard("k8swait", process, true);
    tokio::pin!(waiting);
    // 等待者保持排队（不立即失败）
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(400), &mut waiting)
            .await
            .is_err(),
        "wait=true 必须排队等待而非立即 Conflict"
    );
    // 释放租约 → 等待者在有界时间内获得
    runtime.lease_held.store(false, Ordering::SeqCst);
    let guard = tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
        .await
        .expect("bounded wait")
        .expect("waiting acquire succeeds");
    assert!(runtime.lease_held.load(Ordering::SeqCst));
    drop(guard);
}

#[tokio::test]
async fn kubernetes_lease_conflict_fails_fast_without_queueing() {
    let root = tempfile::tempdir().expect("tempdir");
    let runtime = Arc::new(MockRuntime::default());
    let service =
        test_service_with_mode(root.path(), runtime.clone(), AppAccessMode::Kubernetes).await;
    service
        .metadata
        .store
        .ensure_identity("k8sbusy")
        .await
        .expect("owner identity");
    // 模拟另一副本持有跨实例操作租约
    runtime.lease_held.store(true, Ordering::SeqCst);

    let error = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        service.stop_app_controlled(
            "k8sbusy",
            shared_types::UserAppControlRequest {
                lifecycle_id: None,
                request_id: Some("k8sbusyreject".into()),
            },
        ),
    )
    .await
    .expect("K8s lease conflict must fail fast without queueing")
    .expect_err("held lease must reject stop");
    assert_eq!(error.code(), shared_types::ERR_OPERATION_IN_PROGRESS);
    assert_eq!(error.operation_id(), None);
    assert!(!error.message().contains("rcoder-operation-prod-k8sbusy"));
    assert_eq!(
        error.operation_in_progress_data(),
        Some(shared_types::OperationInProgressData::default())
    );
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
    assert!(
        service
            .get_control_operation_by_request("k8sbusy", "k8sbusyreject")
            .await
            .expect("operation query")
            .is_none(),
        "lease-rejected stop must leave no durable operation record"
    );

    // 租约释放后 try 版可正常取得（快失败不是永久拒绝）
    runtime.lease_held.store(false, Ordering::SeqCst);
    let guard = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        service.try_acquire_process_release_lock("k8sbusy"),
    )
    .await
    .expect("free lease must be acquired")
    .expect("guard");
    guard.finish().await.expect("finish releases the lease");
    assert!(!runtime.lease_held.load(Ordering::SeqCst));
}

/// Docker 模式孤儿 marker 受控回收(flock 活性证明):上次持有者死亡留下的
/// 非空锁文件不再永久围栏该应用——下一次操作在获取点已持有 flock 时回收
/// 残留并放行,原入口自动恢复。(修复前:Conflict "incomplete application
/// mutation requires operator recovery" 永久拦截,只能人工 SSH 清锁。)
#[tokio::test]
async fn docker_orphan_marker_is_reclaimed_by_next_operation() {
    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service =
        test_service_with_mode(directory.path(), runtime.clone(), AppAccessMode::Docker).await;
    let app_id = "orphandocker";
    let locks =
        std::path::Path::new(&service.config.operation_lock_root).join(".app-operation-locks");
    let lock_path = locks.join(format!("prod-{app_id}.lock"));
    // 模拟进程死亡残留:持有者已写 marker、未完成即退出(内核已释放 flock)
    std::fs::create_dir_all(&locks).expect("lock directory");
    std::fs::write(&lock_path, "0192f0ac-1111-4222-8333-444455556666")
        .expect("orphan marker from a dead holder");
    let process = service
        .release_locks
        .entry((app_id.to_owned(), shared_types::UserAppOperationScope::Prod))
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
        .lock_owned()
        .await;
    let guard = service
        .operation_guard(app_id, process, false)
        .await
        .expect("next operation reclaims the orphan marker under held flock");
    assert!(
        std::fs::read(&lock_path).expect("lock file").is_empty(),
        "orphan marker reclaimed at acquisition"
    );
    drop(guard);
    assert!(
        std::fs::read(&lock_path).expect("lock file").is_empty(),
        "clean release keeps the marker empty"
    );
}

/// 正式信封验收：忙锁 stop 经真实 handler + axum router + envelope_errors
/// 中间件 → HTTP 200、success=false、code=ERR_OPERATION_IN_PROGRESS（不能只看 HTTP 状态）。
#[tokio::test]
async fn busy_stop_envelope_returns_http_200_with_operation_in_progress() {
    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = Arc::new(test_service(directory.path(), runtime.clone()).await);
    let held = service
        .acquire_process_release_lock("envelopebusy")
        .await
        .expect("held lock");
    let router = axum::Router::new()
        .route(
            "/api/v1/userapp/{app_id}/stop",
            axum::routing::post(crate::handlers::ops::stop_app),
        )
        .layer(axum::middleware::from_fn(
            shared_types::userapp_http::envelope_errors,
        ))
        .with_state(Arc::new(crate::handlers::state::AppManagerState {
            app_service: service.clone(),
            http_client: reqwest::Client::new(),
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let address = listener.local_addr().expect("listener address");
    struct Server(tokio::task::JoinHandle<()>);
    impl Drop for Server {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _server = Server(tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("HTTP test server");
    }));
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .expect("HTTP client");
    let response = client
        .post(format!("http://{address}/api/v1/userapp/envelopebusy/stop"))
        .send()
        .await
        .expect("HTTP response");
    // 业务信封：HTTP 200，失败语义在 body 的 success/code
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let envelope: serde_json::Value = response.json().await.expect("JSON envelope");
    assert_eq!(envelope["success"], false);
    assert_eq!(
        envelope["code"],
        shared_types::error_codes::ERR_OPERATION_IN_PROGRESS
    );
    assert_eq!(
        envelope["data"],
        serde_json::to_value(shared_types::OperationInProgressData::default()).unwrap()
    );
    assert!(
        envelope["message"]
            .as_str()
            .expect("message")
            .contains("holder unknown"),
        "envelope: {envelope}"
    );
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
    drop(held);
}

/// R01：runtime 未返回创建凭据时，service 不得按名字补偿删除竞争赢家。
#[tokio::test]
pub(crate) async fn create_app_runtime_failure_does_not_delete_unowned_resources() {
    let root = tempfile::tempdir().expect("tempdir");
    let runtime = Arc::new(MockRuntime::default());
    runtime.create_fails.store(true, Ordering::SeqCst);
    let service = test_service(root.path(), runtime.clone()).await;
    // build_container_params 需 code/release.lock.toml，预铺现场
    let app_dir = root.path().join("appr2");
    tokio::fs::create_dir_all(app_dir.join("code"))
        .await
        .expect("create code dir");
    tokio::fs::write(
        app_dir.join("code").join("release.lock.toml"),
        release_lock(),
    )
    .await
    .expect("write release lock");

    let mut request = create_request("appr2");
    request.request_id = Some("unowned-create-failure".into());
    let error = service
        .create_app(request)
        .await
        .expect_err("create_app must fail");

    // 原始错误原样返回（create_deployment 失败的映射，未被清理逻辑覆盖）
    assert!(
        matches!(error.root_cause(), AppOperationError::Diagnostic(failure)
            if failure.code.as_ref() == shared_types::ERR_CONTAINER_CREATE_FAILED
                && failure.message.contains("mock create_deployment failure")),
        "original error must be preserved, got: {error}"
    );
    assert_eq!(error.code(), shared_types::ERR_CONTAINER_CREATE_FAILED);
    let operation = service
        .metadata
        .store
        .get_operation_by_request("appr2", "unowned-create-failure")
        .await
        .expect("read admission")
        .expect("durable creation receipt");
    assert_eq!(error.operation_id(), Some(operation.operation_id.as_str()));
    assert_eq!(operation.error_code.as_deref(), Some(error.code()));
    assert_eq!(operation.kind, shared_types::UserAppOperationKind::Create);
    assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        runtime.delete_calls.load(Ordering::SeqCst),
        0,
        "failed creation does not establish ownership of the named deployment"
    );
}

/// A′：创建链在 claim 阶段被确定性拒绝且仅保留幂等资源 → 操作落 Failed
/// （step=rejected_without_mutation），错误消息显式记录保留资源（不冒充
/// 零变更），围栏释放——后续创建可直接重新受理。
#[tokio::test]
pub(crate) async fn creation_safe_failure_settles_failed_and_releases_fence() {
    let root = tempfile::tempdir().expect("tempdir");
    let runtime = Arc::new(MockRuntime::default());
    *runtime.create_abort.lock().expect("injection") =
        Some((container_runtime_api::CreationStage::StorageClaim, true));
    let service = test_service(root.path(), runtime.clone()).await;
    let app_dir = root.path().join("appsafe");
    tokio::fs::create_dir_all(app_dir.join("code"))
        .await
        .expect("create code dir");
    tokio::fs::write(
        app_dir.join("code").join("release.lock.toml"),
        release_lock(),
    )
    .await
    .expect("write release lock");
    let mut request = create_request("appsafe");
    request.request_id = Some("safefailure1".into());

    let error = service
        .create_app(request)
        .await
        .expect_err("definitive claim rejection must fail creation");
    // wire 保真：source 是 Conflict → ERR_CONFLICT；安全注记进 message
    assert!(
        matches!(error.root_cause(), AppOperationError::Conflict(message)
            if message.contains("safe failure")
                && message.contains("workspace pvc ensured")
                && message.contains("storage-claim annotations may persist")),
        "wire keeps conflict class with explicit retention note, got: {error}"
    );

    let operation = service
        .metadata
        .store
        .get_operation_by_request("appsafe", "safefailure1")
        .await
        .expect("read")
        .expect("operation");
    assert_eq!(error.code(), shared_types::ERR_CONFLICT);
    assert_eq!(error.operation_id(), Some(operation.operation_id.as_str()));
    assert_eq!(operation.error_code.as_deref(), Some(error.code()));
    assert_eq!(operation.state, shared_types::UserAppOperationState::Failed);
    assert_eq!(operation.step, "rejected_without_mutation");
    assert!(
        operation
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("safe failure")),
        "{operation:?}"
    );

    // 围栏已释放：同一 app 的下一次创建可直接受理并成功
    *runtime.create_abort.lock().expect("injection") = None;
    service
        .create_app(create_request("appsafe"))
        .await
        .expect("subsequent creation admits after safe failure");
}

/// A′ 对照：claim 阶段未知结果（超时类）不构成安全证明 → 操作保持
/// RecoveryRequired 围栏，后续创建被「操作进行中」拒绝（R02 保守语义）。
#[tokio::test]
pub(crate) async fn creation_unknown_outcome_keeps_recovery_fence() {
    let root = tempfile::tempdir().expect("tempdir");
    let runtime = Arc::new(MockRuntime::default());
    *runtime.create_abort.lock().expect("injection") =
        Some((container_runtime_api::CreationStage::StorageClaim, false));
    let service = test_service(root.path(), runtime.clone()).await;
    let app_dir = root.path().join("appunknown");
    tokio::fs::create_dir_all(app_dir.join("code"))
        .await
        .expect("create code dir");
    tokio::fs::write(
        app_dir.join("code").join("release.lock.toml"),
        release_lock(),
    )
    .await
    .expect("write release lock");
    let mut request = create_request("appunknown");
    request.request_id = Some("unknownoutcome1".into());

    let error = service
        .create_app(request)
        .await
        .expect_err("unknown claim outcome must fail creation");
    assert_eq!(error.code(), shared_types::ERR_OPERATION_OUTCOME_UNKNOWN);
    assert!(!error.message().contains("safe failure"));

    let operation = service
        .metadata
        .store
        .get_operation_by_request("appunknown", "unknownoutcome1")
        .await
        .expect("read")
        .expect("operation");
    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::RecoveryRequired
    );

    // 围栏仍在：新创建被未完成变更围栏挡回
    let response = shared_types::AppError::from(error).into_http_result::<()>("en-US");
    assert_eq!(
        response.operation_id.as_deref(),
        Some(operation.operation_id.as_str())
    );
    let detail = response.error_detail.expect("creation failure diagnostic");
    assert_eq!(detail.reason_code, shared_types::ERR_RUNTIME_TIMEOUT);
    assert_eq!(detail.stage, "creation_storage_claim");
    assert!(!detail.retryable);

    let fenced = service
        .create_app(create_request("appunknown"))
        .await
        .expect_err("fence must block new operations");
    // 围栏仍在,但由记录层承担(RecoveryRequired 操作占用 active_operations):
    // 文件层孤儿 marker 已在下一次获取点受控回收,不再永久拦截。
    assert_eq!(
        fenced.code(),
        shared_types::ERR_OPERATION_IN_PROGRESS,
        "record-level fence, got: {fenced}"
    );
}

/// B′：未知围栏操作的 retry 拒绝必须携带只读观察证据且零状态迁移——
/// 观察不裁决（R02：查无≠安全），围栏原样保留。
#[tokio::test]
pub(crate) async fn uncertain_retry_refusal_carries_readonly_observation() {
    for observation in ["absent", "unavailable"] {
        let root = tempfile::tempdir().expect("tempdir");
        let runtime = Arc::new(MockRuntime::default());
        *runtime.create_abort.lock().expect("injection") =
            Some((container_runtime_api::CreationStage::StorageClaim, false));
        let service = test_service(root.path(), runtime.clone()).await;
        let app_dir = root.path().join("appdiag");
        tokio::fs::create_dir_all(app_dir.join("code"))
            .await
            .expect("create code dir");
        tokio::fs::write(
            app_dir.join("code").join("release.lock.toml"),
            release_lock(),
        )
        .await
        .expect("write release lock");
        let mut request = create_request("appdiag");
        request.request_id = Some("diag-1".into());
        service
            .create_app(request)
            .await
            .expect_err("uncertain creation fails");
        let operation = service
            .metadata
            .store
            .get_operation_by_request("appdiag", "diag-1")
            .await
            .expect("read")
            .expect("operation");
        assert_eq!(
            operation.state,
            shared_types::UserAppOperationState::RecoveryRequired
        );

        // "unavailable" 形态在重试调用前注入（避免被 create 前置查询提前消费）
        if observation == "unavailable" {
            runtime.status_fails.store(1, Ordering::SeqCst);
        }
        let refusal = service
            .retry_control_operation(
                "appdiag",
                &operation.operation_id,
                shared_types::UserAppRetryRequest {
                    lifecycle_id: operation.lifecycle_id.clone(),
                    expected_revision: operation.revision,
                    accept_unknown_database_write: false,
                },
            )
            .await
            .expect_err("uncertain operations are not replayable");
        let expected_fragment = if observation == "absent" {
            "observed runtime deployment absent"
        } else {
            "runtime observation unavailable"
        };
        let proof_caveat_required = observation == "absent";
        assert!(
            matches!(&refusal, AppOperationError::InvalidState(message)
                if message.contains(expected_fragment)
                    && message.contains("manual reconciliation required")
                    && (!proof_caveat_required || message.contains("not proof of absence"))),
            "[{observation}] refusal carries read-only evidence, got: {refusal}"
        );
        // 零状态迁移：操作记录逐字节不变
        assert_eq!(
            service
                .metadata
                .store
                .get_operation("appdiag", &operation.operation_id)
                .await
                .expect("read"),
            Some(operation)
        );
    }
}

/// R2 对照：清理自身失败也不改变原始错误（只 warn）。
#[tokio::test]
pub(crate) async fn create_app_cleanup_failure_keeps_original_error() {
    let root = tempfile::tempdir().expect("tempdir");
    let runtime = Arc::new(MockRuntime::default());
    runtime.create_fails.store(true, Ordering::SeqCst);
    runtime.delete_fails.store(true, Ordering::SeqCst);
    let service = test_service(root.path(), runtime.clone()).await;
    let app_dir = root.path().join("appr2b");
    tokio::fs::create_dir_all(app_dir.join("code"))
        .await
        .expect("create code dir");
    tokio::fs::write(
        app_dir.join("code").join("release.lock.toml"),
        release_lock(),
    )
    .await
    .expect("write release lock");

    let mut request = create_request("appr2b");
    request.request_id = Some("cleanup-create-failure".into());
    let error = service
        .create_app(request)
        .await
        .expect_err("create_app must fail");

    assert!(
        matches!(error.root_cause(), AppOperationError::Diagnostic(failure)
            if failure.code.as_ref() == shared_types::ERR_CONTAINER_CREATE_FAILED
                && failure.message.contains("mock create_deployment failure")),
        "original error must not be masked by cleanup failure, got: {error}"
    );
    assert_eq!(error.code(), shared_types::ERR_CONTAINER_CREATE_FAILED);
    let operation = service
        .metadata
        .store
        .get_operation_by_request("appr2b", "cleanup-create-failure")
        .await
        .expect("read admission")
        .expect("durable creation receipt");
    assert_eq!(error.operation_id(), Some(operation.operation_id.as_str()));
    assert_eq!(operation.error_code.as_deref(), Some(error.code()));
    assert_eq!(operation.kind, shared_types::UserAppOperationKind::Create);
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
}

/// 回归（userapp_metadata）：update 不带 name（name 是"仅元数据"调用方常省略）
/// 不得清空已存业务名——否则 query name 过滤对该 app 永久失效。带 name 则覆盖。
#[tokio::test]
pub(crate) async fn update_app_without_name_keeps_metadata_name() {
    use crate::models::UpdateAppRequest;

    let root = tempfile::tempdir().expect("tempdir");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(root.path(), runtime).await;
    // create_app 需要 code/release.lock.toml
    let app_dir = root.path().join("appmeta");
    tokio::fs::create_dir_all(app_dir.join("code"))
        .await
        .expect("create code dir");
    tokio::fs::write(
        app_dir.join("code").join("release.lock.toml"),
        release_lock(),
    )
    .await
    .expect("write release lock");

    let mut create = create_request("appmeta");
    create.name = "alpha".into();
    service.create_app(create).await.expect("create app");
    assert_eq!(
        service
            .metadata
            .lookup("appmeta")
            .await
            .expect("metadata query")
            .and_then(|m| m.name),
        Some("alpha".into()),
        "create records name"
    );

    let update_no_name = UpdateAppRequest {
        request_id: None,
        lifecycle_id: None,
        name: None,
        image: Some("registry.example/app-runtime:v2".into()),
        env: None,
        secrets: None,
        resources: None,
        header_resources: None,
        tenant_id: None,
        space_id: None,
        recycle_enabled: None,
        idle_timeout_seconds: None,
        expected_resource_version: None,
    };
    service
        .update_app("appmeta", update_no_name.clone())
        .await
        .expect("update without name");
    assert_eq!(
        service
            .metadata
            .lookup("appmeta")
            .await
            .expect("metadata query")
            .and_then(|m| m.name),
        Some("alpha".into()),
        "update without name must NOT clear recorded name"
    );

    let mut update_with_name = update_no_name;
    update_with_name.image = Some("registry.example/app-runtime:v3".into());
    update_with_name.name = Some("beta".into());
    service
        .update_app("appmeta", update_with_name)
        .await
        .expect("update with name");
    assert_eq!(
        service
            .metadata
            .lookup("appmeta")
            .await
            .expect("metadata query")
            .and_then(|m| m.name),
        Some("beta".into()),
        "explicit name overrides"
    );
}

/// update 与发布并发：发布锁被占 → 立即 409（不排队傻等 activate 的就绪窗口）。
#[tokio::test]
pub(crate) async fn update_app_conflicts_while_release_lock_held() {
    let root = tempfile::tempdir().expect("tempdir");
    let service = test_service(root.path(), Arc::new(MockRuntime::default())).await;
    let _publish_lock = service
        .acquire_process_release_lock("appbusy")
        .await
        .expect("operation lock");

    let request = UpdateAppRequest {
        request_id: None,
        lifecycle_id: None,
        name: None,
        image: Some("registry.example/app-runtime:v2".into()),
        env: None,
        secrets: None,
        resources: None,
        header_resources: None,
        tenant_id: None,
        space_id: None,
        recycle_enabled: None,
        idle_timeout_seconds: None,
        expected_resource_version: None,
    };
    let error = service
        .update_app("appbusy", request)
        .await
        .expect_err("update during publish must 409");
    assert!(
        matches!(error, AppOperationError::Conflict(_)),
        "got: {error}"
    );
}

/// update 前置：create 一个 running app（fetch_runtime_status 需要 Deployment
/// 存在），返回 service 与 runtime 句柄（resize/patch 调用断言用）。
async fn created_app_service(
    root: &std::path::Path,
    app_id: &str,
) -> (AppService, Arc<MockRuntime>) {
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(root, runtime.clone()).await;
    let app_dir = root.join(app_id);
    tokio::fs::create_dir_all(app_dir.join("code"))
        .await
        .expect("create code dir");
    tokio::fs::write(
        app_dir.join("code").join("release.lock.toml"),
        release_lock(),
    )
    .await
    .expect("write release lock");
    service
        .create_app(create_request(app_id))
        .await
        .expect("create app");
    (service, runtime)
}

fn update_request_with_storage(storage: Option<&str>) -> UpdateAppRequest {
    UpdateAppRequest {
        request_id: None,
        lifecycle_id: None,
        name: None,
        image: Some("registry.example/app-runtime:v2".into()),
        env: None,
        secrets: None,
        resources: storage.map(|s| ResourceLimits {
            cpu: None,
            memory: None,
            storage: Some(s.to_string()),
            ephemeral_storage: None,
        }),
        header_resources: None,
        tenant_id: None,
        space_id: None,
        recycle_enabled: None,
        idle_timeout_seconds: None,
        expected_resource_version: None,
    }
}

async fn admit_recovery_control(
    service: &AppService,
    app_id: &str,
    command: shared_types::UserAppControlCommand,
) -> shared_types::UserAppOperationRecord {
    let identity = service
        .metadata
        .store
        .get_application(app_id)
        .await
        .expect("identity query")
        .expect("identity");
    let operation_id = uuid::Uuid::new_v4().to_string();
    let admission = shared_types::UserAppAdmission {
        runtime_policy_on_success: None,
        app_id: app_id.into(),
        lifecycle_id: Some(identity.lifecycle_id),
        request_id: Some(operation_id.clone()),
        operation_id,
        request_fingerprint: "a".repeat(64),
        kind: command.kind(),
        command: Some(command),
        metadata: None,
    };
    match service
        .metadata
        .store
        .admit(&admission)
        .await
        .expect("pending admission")
    {
        shared_types::UserAppAdmissionOutcome::Accepted(record) => record,
        shared_types::UserAppAdmissionOutcome::Existing(_) => {
            panic!("fresh operation must be accepted")
        }
    }
}

#[tokio::test]
async fn pending_control_recovery_keeps_the_original_operation_and_executes_once() {
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "recovercontrol").await;
    let pending = admit_recovery_control(
        &service,
        "recovercontrol",
        shared_types::UserAppControlCommand::Restart,
    )
    .await;
    assert!(
        service
            .resume_pending_control(&pending)
            .await
            .expect("recover pending")
    );
    assert!(
        !service
            .resume_pending_control(&pending)
            .await
            .expect("stale scan is ignored")
    );
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 1);
    let completed = service
        .metadata
        .store
        .get_operation("recovercontrol", &pending.operation_id)
        .await
        .expect("operation query")
        .expect("operation");
    assert_eq!(
        completed.state,
        shared_types::UserAppOperationState::Succeeded
    );
    assert_eq!(completed.command, pending.command);
    assert_eq!(
        completed.checkpoint["target"]["context"]["operation_id"],
        pending.operation_id
    );
    assert_eq!(
        completed.checkpoint["target"]["context"]["lifecycle_id"],
        pending.lifecycle_id
    );
}

#[tokio::test]
async fn pending_control_recovery_does_not_take_over_a_running_executor() {
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "recoverrunning").await;
    let pending = admit_recovery_control(
        &service,
        "recoverrunning",
        shared_types::UserAppControlCommand::Start { traffic: false },
    )
    .await;
    let claimed = OwnedOperation::claim_pending(service.metadata.store.clone(), pending.clone())
        .await
        .expect("claim")
        .expect("executor");
    assert!(
        !service
            .resume_pending_control(&pending)
            .await
            .expect("stale pending snapshot")
    );
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
    let running = service
        .metadata
        .store
        .get_operation("recoverrunning", &pending.operation_id)
        .await
        .expect("operation query")
        .expect("operation");
    assert_eq!(running.state, shared_types::UserAppOperationState::Running);
    assert_eq!(running.revision, pending.revision + 1);
    claimed
        .reject_without_mutation(&AppOperationError::Backend(
            "Test executor did not mutate runtime".into(),
        ))
        .await
        .expect("test cleanup");
}

#[tokio::test]
async fn traffic_rechecks_stale_local_block_and_wakes_committed_manual_stop() {
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "stalewakeblock").await;
    let service = Arc::new(service);
    service.attach_activity_coordinator().expect("coordinator");
    service.activity.mark_wake_blocked("stalewakeblock");
    let result =
        shared_types::AppWakeControl::ensure_running(service.activity.as_ref(), "stalewakeblock")
            .await;
    assert_eq!(result, shared_types::WakeOutcome::AlreadyRunning);
    assert!(!service.activity.is_wake_blocked("stalewakeblock"));
    assert_eq!(
        runtime.scale_calls.load(Ordering::SeqCst),
        0,
        "old local state does not restart a running application"
    );
    service
        .stop_app_controlled(
            "stalewakeblock",
            shared_types::UserAppControlRequest {
                lifecycle_id: None,
                request_id: Some("committed-manual-stop".into()),
            },
        )
        .await
        .expect("intentional stop");
    let before = runtime.scale_calls.load(Ordering::SeqCst);
    let result =
        shared_types::AppWakeControl::ensure_running(service.activity.as_ref(), "stalewakeblock")
            .await;
    // 拍板 2026-09-23：手动 stop 与闲置回收统一——流量照常唤醒已提交的手动停止。
    assert!(
        matches!(
            result,
            shared_types::WakeOutcome::Ready | shared_types::WakeOutcome::AlreadyRunning
        ),
        "{result:?}"
    );
    assert!(!shared_types::AppWakeControl::is_stopped(
        service.activity.as_ref(),
        "stalewakeblock"
    ));
    assert_eq!(
        runtime.scale_calls.load(Ordering::SeqCst),
        before + 1,
        "traffic wakes a committed manual stop"
    );
}

#[tokio::test]
async fn pending_traffic_recovery_completes_over_a_manual_stop() {
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "recovermanual").await;
    service
        .stop_app_controlled(
            "recovermanual",
            shared_types::UserAppControlRequest {
                lifecycle_id: None,
                request_id: Some("manual-stop-before-recovery".into()),
            },
        )
        .await
        .expect("persist intentional stop");
    let prior_scale_calls = runtime.scale_calls.load(Ordering::SeqCst);
    let pending = admit_recovery_control(
        &service,
        "recovermanual",
        shared_types::UserAppControlCommand::Start { traffic: true },
    )
    .await;
    // 拍板 2026-09-23：手动 stop 与闲置回收统一——恢复已受理的流量唤醒
    // 不再被手动停止意图否决，照常完成拉起。
    assert!(
        service
            .resume_pending_control(&pending)
            .await
            .expect("resume admitted traffic wake")
    );
    assert_eq!(
        runtime.scale_calls.load(Ordering::SeqCst),
        prior_scale_calls + 1,
        "traffic recovery starts a manually stopped application"
    );
    let done = service
        .metadata
        .store
        .get_operation("recovermanual", &pending.operation_id)
        .await
        .expect("operation query")
        .expect("operation");
    assert_eq!(done.state, shared_types::UserAppOperationState::Succeeded);
    assert!(!service.activity.is_wake_blocked("recovermanual"));
}

#[tokio::test]
async fn stop_rejection_releases_ownership_but_uncertain_result_retains_it() {
    for status in [403, 408, 500] {
        let directory = tempfile::tempdir().expect("directory");
        let (service, runtime) = created_app_service(directory.path(), "stopoutcome").await;
        runtime.stop_failure_status.store(status, Ordering::SeqCst);
        let request = shared_types::UserAppControlRequest {
            lifecycle_id: None,
            request_id: Some("stop-outcome-request".into()),
        };
        let error = service
            .stop_app_controlled("stopoutcome", request)
            .await
            .expect_err("injected failure");
        let rejected = status == 403;
        assert_eq!(
            matches!(error.root_cause(), AppOperationError::RuntimeRejected(_)),
            rejected
        );
        let record = service
            .metadata
            .store
            .get_operation_by_request("stopoutcome", "stop-outcome-request")
            .await
            .expect("operation query")
            .expect("operation");
        assert_eq!(error.operation_id(), Some(record.operation_id.as_str()));
        if !rejected {
            assert_eq!(error.code(), shared_types::ERR_OPERATION_OUTCOME_UNKNOWN);
            let response = shared_types::AppError::from(error).into_http_result::<()>("en-US");
            assert_eq!(
                response.operation_id.as_deref(),
                Some(record.operation_id.as_str())
            );
            let detail = response.error_detail.expect("unknown write diagnostic");
            assert_eq!(detail.reason_code, shared_types::ERR_RUNTIME_UNAVAILABLE);
            assert_eq!(detail.stage, "container_stop");
            assert!(!detail.retryable);
        }
        assert_eq!(
            record.state,
            if rejected {
                shared_types::UserAppOperationState::Failed
            } else {
                shared_types::UserAppOperationState::RecoveryRequired
            }
        );
        assert_eq!(
            shared_types::AppWakeControl::is_stopped(service.activity.as_ref(), "stopoutcome"),
            !rejected
        );
        let next = service
            .try_acquire_process_release_lock("stopoutcome")
            .await;
        if rejected {
            next.expect("definitive rejection releases marker")
                .finish()
                .await
                .expect("release test lease");
        } else {
            // 孤儿 marker 在下一次获取点受控回收:不确定结局的 stop 不再永久
            // 拒绝下一个写入者;对账由 RecoveryRequired 记录驱动的恢复链收敛。
            next.expect("next writer reclaims the orphan marker")
                .finish()
                .await
                .expect("release test lease");
        }
        assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn policy_control_is_durable_idempotent_and_does_not_restart_runtime() {
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "durablepolicy").await;
    let request = RecyclePolicyRequest {
        lifecycle_id: None,
        request_id: Some("policy-request".into()),
        recycle_enabled: Some(false),
        idle_timeout_seconds: Some(0),
        wake_on_traffic: Some(false),
    };
    service
        .set_recycle_policy("durablepolicy", request.clone())
        .await
        .expect("policy");
    service
        .set_recycle_policy("durablepolicy", request.clone())
        .await
        .expect("repeat");
    assert_eq!(runtime.policy_calls.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
    let identity = service
        .metadata
        .store
        .get_application("durablepolicy")
        .await
        .expect("identity query")
        .expect("identity");
    assert_eq!(identity.runtime_policy.recycle_enabled, Some(false));
    let status = service
        .get_app("durablepolicy")
        .await
        .expect("policy readback");
    assert_eq!(status.recycle_enabled, Some(false));
    assert_eq!(status.idle_timeout_seconds, Some(0));
    assert_eq!(status.wake_on_traffic, Some(false));
    let mut changed = request;
    changed.wake_on_traffic = Some(true);
    assert!(
        service
            .set_recycle_policy("durablepolicy", changed)
            .await
            .is_err()
    );
    assert_eq!(runtime.policy_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn creation_commits_initial_runtime_policy() {
    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime).await;
    let mut request = create_request("initialruntimepolicy");
    request.recycle_enabled = Some(false);
    request.idle_timeout_seconds = Some(1800);
    service.create_app(request).await.expect("create");
    let identity = service
        .metadata
        .store
        .get_application("initialruntimepolicy")
        .await
        .expect("read")
        .expect("identity");
    assert_eq!(
        identity.runtime_policy,
        shared_types::UserAppRuntimePolicy {
            recycle_enabled: Some(false),
            idle_timeout_seconds: Some(1800),
            wake_on_traffic: Some(true),
        }
    );
}

#[tokio::test]
async fn configuration_update_commits_new_policy_and_releases_operation_marker() {
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "updatepolicy").await;
    service
        .set_recycle_policy(
            "updatepolicy",
            RecyclePolicyRequest {
                lifecycle_id: None,
                request_id: Some("initial-policy".into()),
                recycle_enabled: Some(false),
                idle_timeout_seconds: Some(300),
                wake_on_traffic: Some(false),
            },
        )
        .await
        .expect("initial policy");
    let mut update = update_request_with_storage(None);
    update.request_id = Some("update-policy-request".into());
    update.recycle_enabled = Some(true);
    update.idle_timeout_seconds = Some(900);
    let result = service
        .update_app("updatepolicy", update.clone())
        .await
        .expect("configuration update");
    assert_eq!(result.recycle_enabled, Some(true));
    assert_eq!(result.idle_timeout_seconds, Some(900));
    assert_eq!(result.wake_on_traffic, Some(false));
    let calls = runtime.create_calls.load(Ordering::SeqCst);
    service
        .update_app("updatepolicy", update)
        .await
        .expect("exact replay after successful update");
    assert_eq!(runtime.create_calls.load(Ordering::SeqCst), calls);
    let next = service
        .acquire_process_release_lock("updatepolicy")
        .await
        .expect("successful update releases resource marker");
    next.finish().await.expect("release test lease");
}

#[tokio::test]
async fn pending_policy_recovery_applies_the_original_policy() {
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "recoverpolicy").await;
    let policy = shared_types::UserAppRuntimePolicy {
        recycle_enabled: Some(false),
        idle_timeout_seconds: Some(450),
        wake_on_traffic: None,
    };
    let previous_wake = service
        .metadata
        .store
        .get_application("recoverpolicy")
        .await
        .expect("read previous policy")
        .expect("identity")
        .runtime_policy
        .wake_on_traffic;
    let pending = admit_recovery_control(
        &service,
        "recoverpolicy",
        shared_types::UserAppControlCommand::SetRecyclePolicy {
            policy: policy.clone(),
        },
    )
    .await;
    assert!(
        service
            .resume_pending_control(&pending)
            .await
            .expect("policy recovery")
    );
    assert_eq!(runtime.policy_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        service
            .metadata
            .store
            .get_application("recoverpolicy")
            .await
            .expect("read")
            .expect("identity")
            .runtime_policy,
        shared_types::UserAppRuntimePolicy {
            wake_on_traffic: previous_wake,
            ..policy
        }
    );
}

/// update 带 resources.storage → resize_app_storage 收到扩容目标，update 整体成功。
#[tokio::test]
async fn update_commits_a_durable_operation_matching_runtime_context() {
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "durableupdate").await;
    let mut request = update_request_with_storage(None);
    request.name = Some("updated-name".into());
    request.request_id = Some("update-request".into());
    service
        .update_app("durableupdate", request.clone())
        .await
        .expect("update");
    let calls = runtime.create_calls.load(Ordering::SeqCst);
    service
        .update_app("durableupdate", request.clone())
        .await
        .expect("exact retry");
    assert_eq!(
        runtime.create_calls.load(Ordering::SeqCst),
        calls,
        "completed retry must not reapply runtime configuration"
    );
    request.name = Some("different-intent".into());
    assert!(matches!(
        service.update_app("durableupdate", request).await,
        Err(AppOperationError::Conflict(_))
    ));
    assert_eq!(runtime.create_calls.load(Ordering::SeqCst), calls);
    let context = runtime
        .create_params_history
        .get("durableupdate")
        .and_then(|history| {
            history
                .last()
                .and_then(|params| params.execution_context.clone())
        })
        .expect("runtime received operation context");
    let target = runtime
        .create_params_history
        .get("durableupdate")
        .and_then(|history| {
            history
                .last()
                .and_then(|params| params.mutation_target.clone())
        })
        .expect("runtime received captured update identity");
    assert_eq!(target.context, context);
    let operation = service
        .metadata
        .store
        .get_operation("durableupdate", &context.operation_id)
        .await
        .expect("read operation")
        .expect("operation persisted");
    let stored_target: shared_types::UserAppMutationTarget =
        serde_json::from_value(operation.checkpoint["target"].clone())
            .expect("stored mutation identity");
    assert_eq!(stored_target, target);

    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::Succeeded
    );
    assert_eq!(operation.lifecycle_id, context.lifecycle_id);
    assert_eq!(
        operation.executor_id.as_deref(),
        Some(context.executor_id.as_str())
    );
    assert_eq!(operation.kind, shared_types::UserAppOperationKind::Update);
    let queried = service
        .get_control_operation_by_request("durableupdate", "update-request")
        .await
        .expect("query by caller token")
        .expect("operation");
    assert_eq!(queried.operation_id, operation.operation_id);

    let app = service
        .metadata
        .store
        .get_application("durableupdate")
        .await
        .expect("read identity")
        .expect("identity");
    assert_eq!(app.name.as_deref(), Some("updated-name"));
    assert!(app.active_operations.is_empty());
}

#[tokio::test]
async fn explicit_stop_is_durable_idempotent_and_traffic_wakeable() {
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "durablestop").await;
    let request = shared_types::UserAppControlRequest {
        lifecycle_id: None,
        request_id: Some("stop-request".into()),
    };
    let before = runtime.scale_calls.load(Ordering::SeqCst);
    service
        .stop_app_controlled("durablestop", request.clone())
        .await
        .expect("stop");
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), before + 1);
    // 拍板 2026-09-23：手动 stop 与闲置回收统一——stopped 档可被流量唤醒。
    assert!(shared_types::AppWakeControl::is_stopped(
        service.activity.as_ref(),
        "durablestop"
    ));
    assert!(!service.activity.is_wake_blocked("durablestop"));
    service
        .stop_app_controlled("durablestop", request.clone())
        .await
        .expect("exact retry");
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), before + 1);
    let operation = service
        .get_control_operation_by_request("durablestop", "stop-request")
        .await
        .expect("query")
        .expect("operation");
    assert_eq!(operation.kind, shared_types::UserAppOperationKind::Stop);
    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::Succeeded
    );
    let persisted = service
        .metadata
        .store
        .get_operation_by_request("durablestop", "stop-request")
        .await
        .expect("stored operation")
        .expect("receipt");
    let target: shared_types::UserAppMutationTarget =
        serde_json::from_value(persisted.checkpoint["target"].clone())
            .expect("persisted physical stop target");
    assert_eq!(target.context.operation_id, operation.operation_id);
    assert_eq!(target.context.lifecycle_id, persisted.lifecycle_id);
    assert!(!target.resource.uid.is_empty());
    assert_eq!(persisted.checkpoint["wake_on_traffic"], false);
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), before + 1);
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn compute_delete_failure_keeps_wake_blocked_until_reconciliation() {
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "deletefence").await;
    runtime.delete_fails.store(true, Ordering::SeqCst);
    let result = service
        .delete_app_controlled(
            "deletefence",
            DeleteAppRequest {
                lifecycle_id: None,
                request_id: Some("delete-fence-request".into()),
                purge: Some(false),
                expected_resource_version: None,
            },
        )
        .await;
    assert!(result.is_err());
    assert!(service.activity.is_wake_blocked("deletefence"));
    assert!(runtime.deployments.contains_key("deletefence"));
    let operation = service
        .get_control_operation_by_request("deletefence", "delete-fence-request")
        .await
        .expect("query")
        .expect("operation");
    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::RecoveryRequired
    );
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 1);
    service.activity.forget_app("deletefence");
    service
        .rebuild_stopped_apps()
        .await
        .expect("restore activity from durable deletion");
    assert!(
        service.activity.is_wake_blocked("deletefence"),
        "a still-running old container cannot remove the deletion fence on restart"
    );
}

#[tokio::test]
async fn compute_delete_replays_after_runtime_disappears_and_preserves_lifecycle() {
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "durabledelete").await;
    let before = service
        .metadata
        .store
        .get_application("durabledelete")
        .await
        .expect("read")
        .expect("identity");
    let request = DeleteAppRequest {
        request_id: Some("delete-request".into()),
        purge: Some(false),
        lifecycle_id: Some(before.lifecycle_id.clone()),
        expected_resource_version: None,
    };
    service
        .delete_app_controlled("durabledelete", request.clone())
        .await
        .expect("delete compute");
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 1);
    service
        .delete_app_controlled("durabledelete", request.clone())
        .await
        .expect("exact replay despite absent runtime");
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 0);
    let operation = service
        .get_control_operation_by_request("durabledelete", "delete-request")
        .await
        .expect("query")
        .expect("operation");
    assert_eq!(
        operation.kind,
        shared_types::UserAppOperationKind::DeleteCompute
    );
    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::Succeeded
    );
    let after = service
        .metadata
        .store
        .get_application("durabledelete")
        .await
        .expect("read")
        .expect("identity retained");
    assert_eq!(after.lifecycle_id, before.lifecycle_id);
    assert_eq!(after.state, shared_types::UserAppLifecycleState::Active);
    let mut another = request.clone();
    another.request_id = Some("deletealreadyabsent".into());
    service
        .delete_app_controlled("durabledelete", another)
        .await
        .expect("known lifecycle with absent compute is idempotent");
    let absent = service
        .get_control_operation_by_request("durabledelete", "deletealreadyabsent")
        .await
        .expect("query")
        .expect("record");
    assert_eq!(absent.state, shared_types::UserAppOperationState::Succeeded);
    let mut changed = request;
    changed.purge = Some(true);
    assert!(matches!(
        service
            .delete_app_controlled("durabledelete", changed)
            .await,
        Err(AppOperationError::Conflict(_))
    ));
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
pub(crate) async fn update_app_storage_resize_triggered() {
    let root = tempfile::tempdir().expect("tempdir");
    let (service, runtime) = created_app_service(root.path(), "appresize").await;
    let create_calls_before = runtime.create_calls.load(Ordering::SeqCst);

    service
        .update_app("appresize", update_request_with_storage(Some("200Gi")))
        .await
        .expect("update with storage");

    assert_eq!(
        runtime.resize_calls.get("appresize").map(|c| c.clone()),
        Some(vec!["200Gi".to_string()]),
        "resize target forwarded"
    );
    assert_eq!(
        runtime.create_calls.load(Ordering::SeqCst),
        create_calls_before + 1,
        "patch_deployment still applied after successful resize"
    );
}

/// 缩容拒绝（ShrinkRejected）→ update 整体 400 Validation，且 patch 不再执行
/// （resize 在 patch 之前——阻断顺序防"语义错误却滚动生效"）。
#[tokio::test]
pub(crate) async fn update_app_storage_shrink_rejected_blocks_update() {
    let root = tempfile::tempdir().expect("tempdir");
    let (service, runtime) = created_app_service(root.path(), "appshrink").await;
    *runtime.resize_outcome.lock().expect("outcome lock") =
        Some(StorageResizeOutcome::ShrinkRejected {
            current: "200Gi".into(),
            requested: "50Gi".into(),
        });
    let create_calls_before = runtime.create_calls.load(Ordering::SeqCst);

    let mut request = update_request_with_storage(Some("50Gi"));
    request.request_id = Some("shrink-rejected-update".into());
    let error = service
        .update_app("appshrink", request)
        .await
        .expect_err("shrink must be rejected");
    assert!(
        matches!(error.root_cause(), AppOperationError::Validation(_)),
        "got: {error}"
    );
    assert_eq!(error.code(), shared_types::ERR_VALIDATION);
    let operation = service
        .metadata
        .store
        .get_operation_by_request("appshrink", "shrink-rejected-update")
        .await
        .expect("read admission")
        .expect("durable update receipt");
    assert_eq!(error.operation_id(), Some(operation.operation_id.as_str()));
    assert_eq!(operation.error_code.as_deref(), Some(error.code()));
    assert_eq!(operation.kind, shared_types::UserAppOperationKind::Update);
    assert_eq!(operation.state, shared_types::UserAppOperationState::Failed);
    assert_eq!(
        runtime.create_calls.load(Ordering::SeqCst),
        create_calls_before,
        "patch_deployment must NOT run when resize rejected"
    );
}

/// resize 后端失败 → update 整体失败（storage 字段承诺生效，不静默降级）。
#[tokio::test]
pub(crate) async fn update_app_storage_resize_failure_blocks_update() {
    let root = tempfile::tempdir().expect("tempdir");
    let (service, runtime) = created_app_service(root.path(), "apprfail").await;
    runtime.resize_fails.store(true, Ordering::SeqCst);
    let create_calls_before = runtime.create_calls.load(Ordering::SeqCst);

    let mut request = update_request_with_storage(Some("200Gi"));
    request.request_id = Some("resize-unknown-outcome".into());
    let error = service
        .update_app("apprfail", request)
        .await
        .expect_err("resize failure must block update");
    assert_eq!(error.code(), shared_types::ERR_OPERATION_OUTCOME_UNKNOWN);
    let operation = service
        .metadata
        .store
        .get_operation_by_request("apprfail", "resize-unknown-outcome")
        .await
        .unwrap()
        .expect("durable resize admission");
    assert_eq!(error.operation_id(), Some(operation.operation_id.as_str()));
    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::RecoveryRequired
    );
    let response = shared_types::AppError::from(error).into_http_result::<()>("en-US");
    let detail = response.error_detail.expect("original resize cause");
    assert_eq!(detail.reason_code, shared_types::ERR_RUNTIME_UNAVAILABLE);
    assert_eq!(detail.stage, "container_storage_resize");
    assert!(!detail.retryable);
    assert_eq!(
        runtime.create_calls.load(Ordering::SeqCst),
        create_calls_before,
        "patch_deployment must NOT run when resize failed"
    );
}

/// 已发布应用纯 start/restart 携带资源头：live 环境含 APP_DEPLOY_URL 等平台保留变量，
/// 不应被当成用户输入触发 ensure_business_env 拒绝；资源变更仍生效且平台变量保留。
#[tokio::test]
async fn start_and_restart_with_resource_header_preserve_live_platform_env() {
    restart_image_env();
    for restart in [false, true] {
        let root = tempfile::tempdir().expect("tempdir");
        let (service, runtime) = created_app_service(root.path(), "appheaderenv").await;
        runtime.specs.insert(
            "appheaderenv".into(),
            container_runtime_api::ContainerSpecSnapshot {
                env: Some(std::collections::HashMap::from([
                    ("BUSINESS".into(), "1".into()),
                    ("APP_DEPLOY_URL".into(), "http://files/app.zip".into()),
                    ("APP_RELEASE_ID".into(), "rel-1".into()),
                    ("APP_DEPLOY_GENERATION_ID".into(), "gen-1".into()),
                    ("APP_ID".into(), "appheaderenv".into()),
                    ("PGDATA".into(), "/home/user/pg".into()),
                ])),
                resources: Some(container_runtime_api::AppResourceRequirements {
                    cpu: Some("2".into()),
                    memory: Some("6Gi".into()),
                    storage: None,
                    ephemeral_storage: None,
                }),
                ..Default::default()
            },
        );
        let request = StartAppRequest {
            header_resources: Some(Box::new(ResourceLimits {
                cpu: Some("4".into()),
                memory: None,
                storage: None,
                ephemeral_storage: None,
            })),
            ..Default::default()
        };
        let result = if restart {
            service.restart_app_enhanced("appheaderenv", request).await
        } else {
            service.start_app_enhanced("appheaderenv", request).await
        };
        assert!(result.is_ok(), "restart={restart}: {result:?}");
        let params = runtime
            .create_params_history
            .get("appheaderenv")
            .and_then(|history| history.last().cloned())
            .expect("updated params");
        let env = params.env.expect("env");
        assert_eq!(env.get("BUSINESS").map(String::as_str), Some("1"));
        assert_eq!(
            env.get("APP_DEPLOY_URL").map(String::as_str),
            Some("http://files/app.zip"),
            "platform env preserved"
        );
        assert_eq!(env.get("APP_ID").map(String::as_str), Some("appheaderenv"));
        let resources = params.app_resources.expect("resources");
        assert_eq!(resources.cpu.as_deref(), Some("4"));
        assert_eq!(resources.memory.as_deref(), Some("6Gi"));
    }
}

/// 保留卷恢复（restart 时部署缺失）也应应用 x-resource-* header：
/// 资源覆盖到 retained 参数，storage 作为扩容目标写入 storage_size。
#[tokio::test]
async fn restart_with_resource_header_applies_to_retained_recovery() {
    restart_image_env();
    let root = tempfile::tempdir().expect("tempdir");
    let (mut service, runtime) = created_app_service(root.path(), "appretainedhdr").await;
    service.config.access_mode = AppAccessMode::Kubernetes;
    service.config.default_recovery_enabled = true;
    runtime.deployments.remove("appretainedhdr");
    let request = StartAppRequest {
        header_resources: Some(Box::new(ResourceLimits {
            cpu: Some("4".into()),
            memory: None,
            storage: Some("80Gi".into()),
            ephemeral_storage: None,
        })),
        ..Default::default()
    };
    service
        .restart_app_enhanced("appretainedhdr", request)
        .await
        .expect("retained restart with resource header");
    let params = runtime
        .create_params_history
        .get("appretainedhdr")
        .and_then(|history| history.last().cloned())
        .expect("recovered params");
    let resources = params.app_resources.expect("resources");
    assert_eq!(resources.cpu.as_deref(), Some("4"));
    assert_eq!(resources.memory.as_deref(), Some("6Gi"));
    assert_eq!(resources.ephemeral_storage.as_deref(), Some("50Gi"));
    assert_eq!(resources.storage.as_deref(), Some("80Gi"));
    assert_eq!(params.storage_size.as_deref(), Some("80Gi"));
    assert!(params.storage_expand_only);
}

/// header 派生的 storage 只扩不缩：小于当前 PVC 时忽略（不阻塞 update），
/// 其他 header 资源字段仍生效；大于当前时照常扩容。
#[tokio::test]
pub(crate) async fn update_header_storage_shrink_is_ignored_while_other_limits_apply() {
    let root = tempfile::tempdir().expect("tempdir");
    let (service, runtime) = created_app_service(root.path(), "apphdrshrink").await;
    *runtime.resize_outcome.lock().expect("outcome lock") =
        Some(StorageResizeOutcome::ShrinkRejected {
            current: "200Gi".into(),
            requested: "50Gi".into(),
        });
    let create_calls_before = runtime.create_calls.load(Ordering::SeqCst);
    let mut request = update_request_with_storage(None);
    request.header_resources = Some(Box::new(ResourceLimits {
        cpu: Some("4".into()),
        memory: Some("8Gi".into()),
        storage: Some("50Gi".into()),
        ephemeral_storage: None,
    }));
    service
        .update_app("apphdrshrink", request)
        .await
        .expect("header storage shrink must not block update");
    assert_eq!(
        runtime.create_calls.load(Ordering::SeqCst),
        create_calls_before + 1,
        "update still patches deployment for cpu/memory"
    );
    let params = runtime
        .create_params_history
        .get("apphdrshrink")
        .and_then(|history| history.last().cloned())
        .expect("updated params");
    let resources = params.app_resources.expect("resources");
    assert_eq!(resources.cpu.as_deref(), Some("4"));
    assert_eq!(resources.memory.as_deref(), Some("8Gi"));
    assert_eq!(
        resources.storage, None,
        "ignored shrink header storage must not be written"
    );
    assert_eq!(params.storage_size, None);
    assert_eq!(
        runtime.resize_calls.get("apphdrshrink").map(|c| c.clone()),
        Some(vec!["50Gi".to_string()])
    );

    *runtime.resize_outcome.lock().expect("outcome lock") = None;
    let mut grow = update_request_with_storage(None);
    grow.header_resources = Some(Box::new(ResourceLimits {
        cpu: None,
        memory: None,
        storage: Some("300Gi".into()),
        ephemeral_storage: None,
    }));
    service
        .update_app("apphdrshrink", grow)
        .await
        .expect("header storage grow applies");
    let params = runtime
        .create_params_history
        .get("apphdrshrink")
        .and_then(|history| history.last().cloned())
        .expect("grown params");
    assert_eq!(
        params.app_resources.expect("resources").storage.as_deref(),
        Some("300Gi")
    );
    assert_eq!(params.storage_size.as_deref(), Some("300Gi"));
    assert_eq!(
        runtime.resize_calls.get("apphdrshrink").map(|c| c.clone()),
        Some(vec!["50Gi".to_string(), "300Gi".to_string()])
    );
}

/// update 不带 resources.storage（None 或无 storage 字段）→ resize 不触发。
#[tokio::test]
pub(crate) async fn update_app_without_storage_skips_resize() {
    let root = tempfile::tempdir().expect("tempdir");
    let (service, runtime) = created_app_service(root.path(), "appnosize").await;

    service
        .update_app("appnosize", update_request_with_storage(None))
        .await
        .expect("update without storage");

    assert!(
        runtime.resize_calls.is_empty(),
        "resize must not be called without storage"
    );
}

/// query_apps 分页校验：page<1 / page_size∉[1,100] → 400（对齐 query_storage 与
/// publish tasks 口径；此前静默 clamp，超大 page 在 debug 构建乘法溢出 panic）。
#[tokio::test]
pub(crate) async fn query_apps_rejects_invalid_pagination_and_sort() {
    let service = test_service(
        tempfile::tempdir().expect("tempdir").path(),
        Arc::new(MockRuntime::default()),
    )
    .await;
    for (page, page_size) in [(0u32, 20u32), (1, 0), (1, 101)] {
        let request = QueryAppsRequest {
            page: Some(page),
            page_size: Some(page_size),
            ..QueryAppsRequest::default()
        };
        let error = service
            .query_apps(request)
            .await
            .expect_err("invalid pagination must 400");
        assert!(
            matches!(error, AppOperationError::Validation(_)),
            "page={page} page_size={page_size}: {error}"
        );
    }
    let request = QueryAppsRequest {
        sort_by: Some("bogus".into()),
        ..QueryAppsRequest::default()
    };
    let error = service
        .query_apps(request)
        .await
        .expect_err("invalid sort_by must 400");
    assert!(matches!(error, AppOperationError::Validation(_)));
}

/// 三档删除语义：delete(purge=true) 销毁存储但**保留**元数据行（误删找回）；
/// 仅独立 storage/destroy 接口删行。
#[tokio::test]
pub(crate) async fn production_storage_destroy_preserves_application_identity() {
    let root = tempfile::tempdir().expect("tempdir");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(root.path(), runtime).await;
    let persistence = service.metadata.store.clone();
    service
        .set_dev_cleanup(Arc::new(StubDevCleanup::default()))
        .expect("inject dev cleanup");
    let app_dir = root.path().join("apppurge");
    tokio::fs::create_dir_all(app_dir.join("code"))
        .await
        .expect("create code dir");
    tokio::fs::write(
        app_dir.join("code").join("release.lock.toml"),
        release_lock(),
    )
    .await
    .expect("write release lock");

    let mut create = create_request("apppurge");
    create.name = "keep-me".into();
    service.create_app(create).await.expect("create app");
    assert!(
        service
            .metadata
            .lookup("apppurge")
            .await
            .expect("metadata query")
            .is_some()
    );

    service
        .delete_app("apppurge", true, None)
        .await
        .expect("purge delete");
    assert!(
        service
            .metadata
            .lookup("apppurge")
            .await
            .expect("metadata query")
            .is_some(),
        "purge must retain metadata row (three-tier contract)"
    );
    assert!(
        persistence
            .list_applications(None, 256)
            .await
            .expect("persisted")
            .iter()
            .any(|r| r.app_id == "apppurge"),
        "PG row retained after purge"
    );

    service
        .destroy_app_storage(shared_types::UserappStage::Prod, "apppurge", "apppurge")
        .await
        .expect("explicit destroy");
    assert!(
        service
            .metadata
            .lookup("apppurge")
            .await
            .expect("metadata query")
            .is_some(),
        "storage destruction must retain application identity"
    );
}

/// query_apps 的 name/created_at 过滤:纯内存模式（无 metadata 持久化）维持忽略
/// （全量返回,旧行为）;注入持久化（PG 模式同构）后经内存 join 生效。
#[tokio::test]
pub(crate) async fn query_apps_name_filter_respects_metadata_mode() {
    use container_runtime_api::DeploymentStatus;

    let root = tempfile::tempdir().expect("tempdir");
    let runtime = Arc::new(MockRuntime::default());
    for app_id in ["appalpha", "appbeta"] {
        runtime.deployments.insert(
            app_id.into(),
            DeploymentStatus {
                app_id: app_id.into(),
                ..Default::default()
            },
        );
    }
    let service = test_service(root.path(), runtime.clone()).await;
    let by_name = |name: &str| QueryAppsRequest {
        page: None,
        page_size: None,
        filters: Some(AppFilters {
            status: None,
            name: Some(name.into()),
            app_ids: None,
            created_at: None,
        }),
        sort_by: None,
        sort_order: None,
    };

    let alpha = service
        .metadata
        .store
        .ensure_identity("appalpha")
        .await
        .unwrap();
    // Distinct actual registration times, without an import-only backdoor.
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let beta = service
        .metadata
        .store
        .ensure_identity("appbeta")
        .await
        .unwrap();
    assert!(beta.created_at > alpha.created_at);
    for (row, name) in [(&alpha, "alpha"), (&beta, "beta")] {
        service
            .metadata
            .store
            .patch_metadata(&shared_types::UserAppMetadataPatch {
                app_id: row.app_id.clone(),
                lifecycle_id: row.lifecycle_id.clone(),
                expected_revision: row.metadata_revision,
                name: Some(Some(name.into())),
                tenant_id: None,
                space_id: None,
            })
            .await
            .unwrap();
    }

    let response = service.query_apps(by_name("alpha")).await.expect("query");
    assert_eq!(response.items.len(), 1, "name filter now effective");
    assert_eq!(response.items[0].app_id, "appalpha");

    // Use the first actual registration timestamp; beta lies outside the range.
    let response = service
        .query_apps(QueryAppsRequest {
            page: None,
            page_size: None,
            filters: Some(AppFilters {
                status: None,
                name: None,
                app_ids: None,
                created_at: Some(DateRange {
                    start: (alpha.created_at - chrono::Duration::seconds(1)).to_rfc3339(),
                    end: alpha.created_at.to_rfc3339(),
                }),
            }),
            sort_by: None,
            sort_order: None,
        })
        .await
        .expect("query by range");
    assert_eq!(response.items.len(), 1);
    assert_eq!(response.items[0].app_id, "appalpha");
}

// ===== purge_app（彻底删除：dev+prod 容器/PVC + 元数据行，幂等）=====

/// purge_app 测试基座：直构造 service + 注入 dev cleanup + 预置元数据行。
/// 返回 (service, runtime, dev_stub, persistence)。
async fn purge_test_service(
    root: &std::path::Path,
    runtime: Arc<MockRuntime>,
) -> (
    AppService,
    Arc<MockRuntime>,
    Arc<StubDevCleanup>,
    Arc<dyn shared_types::UserAppLifecycleStore>,
) {
    let service = test_service(root, runtime.clone()).await;
    let persistence = service.metadata.store.clone();
    let dev = Arc::new(StubDevCleanup::default());
    *service.dev_cleanup.write().expect("dev_cleanup lock") =
        Some(dev.clone() as Arc<dyn shared_types::UserappDevCleanup>);
    (service, runtime, dev, persistence)
}

/// 预置"app 存在"（deployments 直插——purge_app 不走 build_container_params，
/// 无需 create_app 全链路）+ 元数据行。
async fn seed_running_app(service: &AppService, runtime: &MockRuntime, app_id: &str) {
    runtime.deployments.insert(
        app_id.to_string(),
        DeploymentStatus {
            app_id: app_id.to_string(),
            replicas: 1,
            ready_replicas: 1,
            phase: "Running".into(),
            ..Default::default()
        },
    );
    service
        .metadata
        .record(app_id, Some("purgeme".into()), None, None)
        .await
        .expect("metadata registration");
}

/// happy path：计算面 + prod PVC + dev 环境 + 元数据行全删。
#[tokio::test]
pub(crate) async fn purge_app_deletes_everything_and_metadata_row() {
    let root = tempfile::tempdir().expect("tempdir");
    let runtime = Arc::new(MockRuntime::default());
    let (service, runtime, dev, persistence) =
        purge_test_service(root.path(), runtime.clone()).await;
    seed_running_app(&service, &runtime, "appp1").await;

    service.purge_app("appp1").await.expect("purge app");

    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 1);
    assert!(runtime.deployments.get("appp1").is_none());
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 1);
    assert_eq!(dev.calls.load(Ordering::SeqCst), 1);
    assert!(
        service
            .metadata
            .lookup("appp1")
            .await
            .expect("metadata query")
            .is_none(),
        "purge_app must delete metadata row (permanent delete)"
    );
    assert!(
        persistence
            .list_applications(None, 256)
            .await
            .expect("persisted")
            .iter()
            .any(
                |r| r.app_id == "appp1" && r.state == shared_types::UserAppLifecycleState::Deleted
            ),
        "PG row deleted by purge_app"
    );
}

/// 幂等：app 不存在 = 任务成功，其余清理步骤照做（重入收敛）。
#[tokio::test]
pub(crate) async fn purge_app_on_absent_app_is_idempotent_and_still_cleans_rest() {
    let root = tempfile::tempdir().expect("tempdir");
    let runtime = Arc::new(MockRuntime::default());
    let (service, runtime, dev, _persistence) =
        purge_test_service(root.path(), runtime.clone()).await;
    // 不预置 deployment（计算面缺席），仅预置元数据行使断言非空洞
    service
        .metadata
        .record("appp2", None, None, None)
        .await
        .expect("metadata registration");

    service.purge_app("appp2").await.expect("idempotent purge");

    assert_eq!(
        runtime.delete_calls.load(Ordering::SeqCst),
        0,
        "compute plane absent → skip delete_deployment"
    );
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 1);
    assert_eq!(dev.calls.load(Ordering::SeqCst), 1);
    assert!(
        service
            .metadata
            .lookup("appp2")
            .await
            .expect("metadata query")
            .is_none(),
        "metadata row still deleted on absent compute plane"
    );
}

/// dev 回收失败透传（确定性，区别于 delete_app purge 分支的 best-effort），
/// 元数据行保留（幂等重试收敛）。
#[tokio::test]
pub(crate) async fn purge_app_dev_cleanup_failure_propagates_and_keeps_metadata() {
    let root = tempfile::tempdir().expect("tempdir");
    let runtime = Arc::new(MockRuntime::default());
    let (service, runtime, dev, _persistence) =
        purge_test_service(root.path(), runtime.clone()).await;
    seed_running_app(&service, &runtime, "appp3").await;
    dev.fails.store(true, Ordering::SeqCst);

    let error = service.purge_app("appp3").await.expect_err("must fail");

    assert!(matches!(error, AppOperationError::Backend(_)));
    assert!(
        error
            .to_string()
            .contains("destroy captured userapp dev resources"),
        "dev cleanup failure message, got: {error}"
    );
    // 前置步骤已执行（重试时幂等跳过/重做）
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 1);
    assert_eq!(dev.calls.load(Ordering::SeqCst), 1);
    assert!(
        service
            .metadata
            .lookup("appp3")
            .await
            .expect("metadata query")
            .is_some(),
        "metadata row kept for retry convergence"
    );
}

#[tokio::test]
async fn failed_purge_retains_both_runtime_and_registry_deletion_receipts() {
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime, dev, _) =
        purge_test_service(root.path(), Arc::new(MockRuntime::default())).await;
    let app_id = "purgereceipts";
    seed_running_app(&service, &runtime, app_id).await;
    dev.fails.store(true, Ordering::SeqCst);
    assert!(service.purge_app(app_id).await.is_err());
    let identity = service
        .metadata
        .store
        .get_application(app_id)
        .await
        .expect("identity query")
        .expect("identity");
    let operation = service
        .metadata
        .store
        .get_operation(
            app_id,
            identity
                .active_operations
                .slot(shared_types::UserAppOperationScope::Application)
                .map(String::as_str)
                .expect("unfinished purge"),
        )
        .await
        .expect("operation query")
        .expect("operation");
    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::RecoveryRequired
    );
    let checkpoint: shared_types::UserAppDeletionCheckpoint =
        serde_json::from_value(operation.checkpoint.clone()).expect("typed checkpoint");
    checkpoint
        .validate_operation(&operation)
        .expect("checkpoint belongs to original operation");
    assert_eq!(
        checkpoint.stage,
        shared_types::UserAppDeletionStage::ProductionStorageRemoved,
        "failed dev cleanup retains the last confirmed boundary"
    );
    assert!(
        service.activity.is_wake_blocked(app_id),
        "compute removal cannot unblock wake before purge commits"
    );
    service.activity.forget_app(app_id);
    service
        .rebuild_stopped_apps()
        .await
        .expect("restore fence for absent compute");
    assert!(
        service.activity.is_wake_blocked(app_id),
        "pending purge remains fenced even without a runtime list entry"
    );
    let mut replacement = operation.clone();
    replacement.lifecycle_id = "replacement-lifecycle".into();
    assert!(checkpoint.validate_operation(&replacement).is_err());
    let mut incomplete = checkpoint.clone();
    incomplete.development = None;
    assert!(incomplete.validate().is_err());
    let mut future_version = checkpoint.clone();
    future_version.schema_version = 2;
    assert!(future_version.validate().is_err());
    let mut missing_version = checkpoint.clone();
    missing_version
        .production
        .resources
        .push(shared_types::AppResourceIdentity {
            kind: shared_types::AppResourceKind::Deployment,
            name: "deployment".into(),
            uid: "uid".into(),
            resource_version: None,
        });
    assert!(missing_version.validate().is_err());
    let mut old_format = operation.checkpoint.clone();
    old_format
        .as_object_mut()
        .expect("object")
        .remove("context");
    assert!(
        serde_json::from_value::<shared_types::UserAppDeletionCheckpoint>(old_format).is_err(),
        "missing identity cannot be defaulted for recovery"
    );
    let production: shared_types::AppDeletionSnapshot =
        serde_json::from_value(operation.checkpoint["production"].clone())
            .expect("production receipt");
    assert_eq!(production.app_id, app_id);
    let development: shared_types::UserappDevDeletionReceipt =
        serde_json::from_value(operation.checkpoint["development"].clone())
            .expect("development receipt");
    assert_eq!(
        development,
        crate::test_support::dev_deletion_receipt(app_id)
    );
    assert_eq!(dev.calls.load(Ordering::SeqCst), 1);
}

/// 状态查询失败不得当成"不存在"（对齐 fetch_runtime_status_or_err 两态分类）：
/// 保留运行时不可用诊断，且未执行任何删除步骤。
#[tokio::test]
pub(crate) async fn purge_app_query_failure_propagates_not_treated_as_absent() {
    let root = tempfile::tempdir().expect("tempdir");
    let runtime = Arc::new(MockRuntime::default());
    let (service, runtime, dev, _persistence) =
        purge_test_service(root.path(), runtime.clone()).await;
    seed_running_app(&service, &runtime, "appp4").await;
    runtime.status_fails.store(1, Ordering::SeqCst);

    let error = service.purge_app("appp4").await.expect_err("must fail");

    assert!(matches!(
        &error,
        AppOperationError::Diagnostic(failure)
            if failure.code.as_ref() == shared_types::ERR_RUNTIME_UNAVAILABLE
                && failure.cause_code.as_ref() == shared_types::ERR_RUNTIME_UNAVAILABLE
    ));
    assert_ne!(error.code(), shared_types::ERR_APP_NOT_FOUND);
    assert!(
        error.to_string().contains("capture purge resources"),
        "query failure message, got: {error}"
    );
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 0);
    assert_eq!(dev.calls.load(Ordering::SeqCst), 0);
    assert!(
        service
            .metadata
            .lookup("appp4")
            .await
            .expect("metadata query")
            .is_some()
    );
}

/// dev_cleanup 未注入 → 硬错（确定性语义；对齐独立 dev destroy），元数据行保留。
#[tokio::test]
pub(crate) async fn purge_app_without_dev_cleanup_injected_is_hard_error() {
    let root = tempfile::tempdir().expect("tempdir");
    let runtime = Arc::new(MockRuntime::default());
    // 不注入 dev_cleanup（test_service 默认 None）
    let service = test_service(root.path(), runtime.clone()).await;
    seed_running_app(&service, &runtime, "appp5").await;

    let error = service.purge_app("appp5").await.expect_err("must fail");

    assert!(matches!(error, AppOperationError::Backend(_)));
    assert!(
        error.to_string().contains("dev cleanup not injected"),
        "not-injected message, got: {error}"
    );
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 0);
    assert!(
        service
            .metadata
            .lookup("appp5")
            .await
            .expect("metadata query")
            .is_some()
    );
}

#[tokio::test]
async fn rejected_delete_version_releases_kubernetes_operation_before_return() {
    let root = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    runtime.deployments.insert(
        "versionlease".into(),
        DeploymentStatus {
            resource_version: Some("2".into()),
            ..Default::default()
        },
    );
    let mut service = test_service(root.path(), runtime.clone()).await;
    service
        .metadata
        .store
        .ensure_identity("versionlease")
        .await
        .expect("owner identity");
    service.config.access_mode = AppAccessMode::Kubernetes;
    let error = service
        .delete_app("versionlease", false, Some("1"))
        .await
        .expect_err("stale version must reject before deletion");
    assert!(
        matches!(error.root_cause(), AppOperationError::Conflict(message)
        if message.contains("resource version mismatch: expected=1, actual=2"))
    );
    assert_eq!(error.code(), shared_types::ERR_CONFLICT);
    let operation = service
        .metadata
        .store
        .get_operation(
            "versionlease",
            error.operation_id().expect("admitted delete identity"),
        )
        .await
        .expect("operation query")
        .expect("durable delete receipt");
    assert_eq!(
        operation.error_code.as_deref(),
        Some(shared_types::ERR_CONFLICT)
    );
    assert_eq!(operation.state, shared_types::UserAppOperationState::Failed);
    assert_eq!(operation.step, "rejected_without_mutation");
    assert!(!runtime.lease_held.load(Ordering::SeqCst));
    service
        .acquire_process_release_lock("versionlease")
        .await
        .expect("next operation admitted")
        .finish()
        .await
        .expect("release");
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cancelled_docker_mutation_marker_no_longer_fences_later_deletion() {
    let root = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(root.path(), runtime.clone()).await;
    service
        .metadata
        .store
        .ensure_identity("cancelledwriter")
        .await
        .expect("owner identity");
    let operation = service
        .acquire_process_release_lock("cancelledwriter")
        .await
        .expect("lease");
    operation.mark_mutating().expect("durable mutation marker");
    drop(operation);
    // 文件 marker 只是物理残留:它单独不再构成永久围栏(修复前 delete_app 被
    // Conflict "requires operator recovery" 无限期拒绝,普通用户无法自救)。
    // 真实围栏由记录层承担——有持久 RecoveryRequired 记录的场景见
    // creation_unknown_outcome_keeps_recovery_fence(记录占用 → 拒绝受理);
    // 无记录的孤儿残留由下一次获取受控回收,删除流程按捕获身份收敛。
    service
        .delete_app("cancelledwriter", false, None)
        .await
        .expect("later deletion is admitted and converges");
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn production_lock_prefix_keeps_builder_shaped_ids_separate() {
    let root = tempfile::tempdir().expect("directory");
    let service = test_service(root.path(), Arc::new(MockRuntime::default())).await;
    let guard = service
        .acquire_process_release_lock("builderfoo")
        .await
        .expect("prod lease");
    let directory =
        std::path::Path::new(&service.config.operation_lock_root).join(".app-operation-locks");
    assert!(directory.join("prod-builderfoo.lock").exists());
    assert!(!directory.join("builderfoo.lock").exists());
    guard.finish().await.expect("release");
}

#[tokio::test]
async fn create_reserved_env_rejection_does_not_provision_or_retain_ownership() {
    for kubernetes in [false, true] {
        let root = tempfile::tempdir().expect("directory");
        let runtime = Arc::new(MockRuntime::default());
        let mut service = test_service(root.path(), runtime.clone()).await;
        if kubernetes {
            service.config.access_mode = AppAccessMode::Kubernetes;
        }
        let mut request = create_request("invalidenv");
        request.env = Some(std::collections::HashMap::from([(
            "RCODER_PINGAP_VERSION".into(),
            "forged".into(),
        )]));
        assert!(matches!(
            service.create_app(request).await,
            Err(AppOperationError::Validation(_))
        ));
        assert_eq!(runtime.ensure_workspace_calls.load(Ordering::SeqCst), 0);
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 0);
        service
            .try_acquire_process_release_lock("invalidenv")
            .await
            .expect("rejection releases ownership")
            .finish()
            .await
            .expect("release next operation");
    }
}

/// 应用端口与 K8s 运行容器 Service 恒声明的平台端口同号：Service 会被 apiserver 拒掉，
/// 所以在创建入口就拒绝，不 provision、不留所有权。Docker 形态没有 Service，不做这项检查。
#[tokio::test]
async fn create_reserved_port_number_is_rejected_on_kubernetes_before_provisioning() {
    use crate::models::{ExposeType, PortConfig};
    for kubernetes in [false, true] {
        let root = tempfile::tempdir().expect("directory");
        let runtime = Arc::new(MockRuntime::default());
        let mut service = test_service(root.path(), runtime.clone()).await;
        if kubernetes {
            service.config.access_mode = AppAccessMode::Kubernetes;
        }
        let mut request = create_request("reservedport");
        request.ports = Some(vec![PortConfig {
            name: "web".into(),
            port: 7681,
            expose_type: ExposeType::Http,
            strip_prefix: None,
        }]);
        let result = service.create_app(request).await;
        if kubernetes {
            assert!(
                matches!(
                    &result,
                    Err(AppOperationError::Validation(message))
                        if message.contains("7681") && message.contains("ttyd")
                ),
                "{result:?}"
            );
            assert_eq!(runtime.ensure_workspace_calls.load(Ordering::SeqCst), 0);
            assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 0);
            service
                .try_acquire_process_release_lock("reservedport")
                .await
                .expect("rejection releases ownership")
                .finish()
                .await
                .expect("release next operation");
        } else {
            assert!(
                !matches!(
                    &result,
                    Err(AppOperationError::Validation(message))
                        if message.contains("reserved for platform builtin services")
                ),
                "{result:?}"
            );
        }
    }
}

/// 用户端口连名带号都占平台固定端口（dbx 4224、file-server 60000，宿主机形态另有
/// app-cli-admin 3010）：按撞名处理，固定端口不再声明、Service 里号只出现一次，所以创建
/// 入口放行，与 runtime 的 `app_service_spec` 一致（ttyd 仍被上面的保留名规则拒绝）。
#[tokio::test]
async fn create_port_named_and_numbered_like_platform_builtin_is_kept_on_kubernetes() {
    use crate::models::{ExposeType, PortConfig};
    let mut cases: Vec<(&str, u16)> = vec![("dbx", 4224), ("file-server", 60000)];
    if shared_types::is_deploy_host() {
        cases.push(("app-cli-admin", 3010));
    }
    for (name, port) in cases {
        let root = tempfile::tempdir().expect("directory");
        let runtime = Arc::new(MockRuntime::default());
        let mut service = test_service(root.path(), runtime.clone()).await;
        service.config.access_mode = AppAccessMode::Kubernetes;
        let mut request = create_request(&format!("same{port}"));
        request.ports = Some(vec![PortConfig {
            name: name.into(),
            port,
            expose_type: ExposeType::Tcp,
            strip_prefix: None,
        }]);
        let result = service.create_app(request).await;
        assert!(result.is_ok(), "{name}={port}: {result:?}");
    }
}

#[tokio::test]
async fn update_reserved_secrets_rejects_before_mutation_and_releases_ownership() {
    for kubernetes in [false, true] {
        for key in [
            shared_types::APP_DEPLOY_OPERATION_ID,
            shared_types::APP_DEPLOY_GENERATION_ID,
            "APP_CLI_DEPLOY_TOKEN",
        ] {
            let root = tempfile::tempdir().expect("directory");
            let runtime = Arc::new(MockRuntime::default());
            let mut service = test_service(root.path(), runtime.clone()).await;
            if kubernetes {
                service.config.access_mode = AppAccessMode::Kubernetes;
            }
            runtime.deployments.insert(
                "reservedsecret".into(),
                DeploymentStatus {
                    app_id: "reservedsecret".into(),
                    phase: "Running".into(),
                    resource_version: Some("before".into()),
                    ..Default::default()
                },
            );
            let mut request = update_request_with_storage(Some("200Gi"));
            request.secrets = Some(std::collections::HashMap::from([(
                key.into(),
                "forged".into(),
            )]));
            let error = service
                .update_app("reservedsecret", request)
                .await
                .expect_err("platform identity cannot be injected through secrets");
            assert!(matches!(error, AppOperationError::Validation(_)), "{error}");
            assert!(error.to_string().contains(key));
            assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 0);
            assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
            assert_eq!(runtime.ensure_workspace_calls.load(Ordering::SeqCst), 0);
            assert!(runtime.resize_calls.is_empty());
            assert!(runtime.create_params_history.is_empty());
            assert_eq!(
                runtime
                    .deployments
                    .get("reservedsecret")
                    .unwrap()
                    .resource_version
                    .as_deref(),
                Some("before"),
            );
            service
                .try_acquire_process_release_lock("reservedsecret")
                .await
                .expect("validation failure releases ownership")
                .finish()
                .await
                .expect("release next operation");
        }
    }
}

#[tokio::test]
async fn failed_update_preparation_releases_lease_for_next_update() {
    let root = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    runtime.deployments.insert(
        "prepareretry".into(),
        DeploymentStatus {
            app_id: "prepareretry".into(),
            phase: "Running".into(),
            pod_ip: Some("10.0.0.1".into()),
            ..Default::default()
        },
    );
    runtime
        .patch_preparation_fails
        .store(true, Ordering::SeqCst);
    let service = test_service(root.path(), runtime.clone()).await;
    service
        .metadata
        .store
        .ensure_identity("prepareretry")
        .await
        .expect("authoritative application identity");
    let request = |attempt| UpdateAppRequest {
        request_id: Some(format!("failed-update-preparation-{attempt}")),
        lifecycle_id: None,
        image: Some("unavailable:image".into()),
        name: None,
        env: None,
        secrets: None,
        resources: None,
        header_resources: None,
        tenant_id: None,
        space_id: None,
        recycle_enabled: None,
        idle_timeout_seconds: None,
        expected_resource_version: None,
    };
    let mut previous_operation_id = None;
    for attempt in 0..2 {
        let error = service
            .update_app("prepareretry", request(attempt))
            .await
            .expect_err("preparation fails");
        assert_eq!(error.code(), shared_types::ERR_BACKEND_ERROR);
        assert!(
            matches!(error.root_cause(), AppOperationError::Diagnostic(failure)
            if failure.code.as_ref() == shared_types::ERR_BACKEND_ERROR)
        );
        assert!(error.to_string().contains("image preparation failed"));
        let operation = service
            .metadata
            .store
            .get_operation_by_request(
                "prepareretry",
                &format!("failed-update-preparation-{attempt}"),
            )
            .await
            .expect("read admission")
            .expect("durable update receipt");
        assert_eq!(error.operation_id(), Some(operation.operation_id.as_str()));
        assert_eq!(operation.error_code.as_deref(), Some(error.code()));
        assert_eq!(operation.kind, shared_types::UserAppOperationKind::Update);
        assert_eq!(operation.state, shared_types::UserAppOperationState::Failed);
        assert_ne!(
            previous_operation_id.as_deref(),
            Some(operation.operation_id.as_str()),
            "new retry is admitted as a distinct operation after preparation failure"
        );
        previous_operation_id = Some(operation.operation_id);
    }
    assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
}

#[cfg(test)]
mod purge_http_cancellation {
    use super::*;
    use std::time::Duration;
    use tokio::sync::Notify;

    struct ControlledCleanup {
        app_id: String,
        entered: Arc<Notify>,
        release: Arc<Notify>,
        completed: Arc<Notify>,
        outcome: u8,
    }
    #[async_trait::async_trait]
    impl shared_types::UserappDevCleanup for ControlledCleanup {
        async fn capture_with_lease(
            &self,
            app_id: &str,
            lease: Box<dyn shared_types::AppOperationLease>,
        ) -> Result<Box<dyn shared_types::UserappDevDeletion>, String> {
            let captured = self.capture(app_id).await;
            lease.release().await?;
            captured
        }

        async fn capture(
            &self,
            app_id: &str,
        ) -> Result<Box<dyn shared_types::UserappDevDeletion>, String> {
            Ok(Box::new(Self {
                app_id: app_id.into(),
                entered: self.entered.clone(),
                release: self.release.clone(),
                completed: self.completed.clone(),
                outcome: self.outcome,
            }))
        }
    }
    #[async_trait::async_trait]
    impl shared_types::UserappDevDeletion for ControlledCleanup {
        fn receipt(&self) -> shared_types::UserappDevDeletionReceipt {
            crate::test_support::dev_deletion_receipt(&self.app_id)
        }
        async fn cleanup(self: Box<Self>) -> Result<(), String> {
            tokio::spawn(async move {
                self.entered.notify_one();
                self.release.notified().await;
                self.completed.notify_one();
                match self.outcome {
                    0 => Ok(()),
                    1 => Err("runtime deletion outcome is unknown".into()),
                    _ => panic!("controlled deletion worker panic"),
                }
            })
            .await
            .map_err(|error| format!("cleanup worker failed: {error}"))?
        }
    }

    async fn cancelled_purge(outcome: u8) {
        let root = tempfile::tempdir().expect("tempdir");
        let runtime = Arc::new(MockRuntime::default());
        let (service, runtime, _, persistence) = purge_test_service(root.path(), runtime).await;
        let app_id = "cancelledhttppurge";
        seed_running_app(&service, &runtime, app_id).await;
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let completed = Arc::new(Notify::new());
        *service.dev_cleanup.write().expect("cleanup lock") = Some(Arc::new(ControlledCleanup {
            app_id: app_id.into(),
            entered: entered.clone(),
            release: release.clone(),
            completed: completed.clone(),
            outcome,
        }));
        let service = Arc::new(service);
        let state = Arc::new(crate::handlers::AppManagerState {
            app_service: service.clone(),
            http_client: reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("HTTP client"),
        });
        let caller = tokio::spawn(async move {
            crate::handlers::purge_app(
                axum::extract::State(state),
                axum::extract::Path(app_id.into()),
                Ok(axum::Json(PurgeAppRequest {
                    lifecycle_id: None,
                    request_id: Some("cancelled-purge-request".into()),
                })),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(3), entered.notified())
            .await
            .expect("entered deletion");
        caller.abort();
        assert!(caller.await.expect_err("caller cancelled").is_cancelled());
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(3), completed.notified())
            .await
            .expect("owned deletion completed");
        // The process lock is a deterministic completion barrier for the outer
        // purge: its guard must survive caller cancellation until all tail work.
        let marker = root
            .path()
            .join(".app-operation-locks/prod-cancelledhttppurge.lock");
        // 不确定结局保留物理 marker(完成后清理由尾部收尾,读取时机与 acquire
        // 竞态,完成分支不做前置断言)。保留的残留不再永久拦截——下一次获取
        // 在已持有 flock 时受控回收并继续。
        if outcome != 0 {
            assert!(
                !std::fs::read(&marker).expect("marker").is_empty(),
                "uncertain deletion retains the physical marker"
            );
        }
        let next = tokio::time::timeout(
            Duration::from_secs(3),
            service.acquire_process_release_lock(app_id),
        )
        .await
        .expect("operation ended")
        .expect("next writer reclaims the retained marker");
        next.finish().await.expect("release new operation");

        if outcome == 0 {
            assert!(
                service
                    .metadata
                    .lookup(app_id)
                    .await
                    .expect("metadata query")
                    .is_none(),
                "metadata tail must complete"
            );
            assert!(
                persistence
                    .list_applications(None, 256)
                    .await
                    .expect("metadata persistence")
                    .iter()
                    .any(|row| row.app_id == app_id
                        && row.state == shared_types::UserAppLifecycleState::Deleted)
            );
        } else {
            assert!(
                service
                    .metadata
                    .lookup(app_id)
                    .await
                    .expect("metadata query")
                    .is_some()
            );
        }
    }
    #[tokio::test]
    async fn caller_cancelled_success_finishes_metadata_and_marker() {
        cancelled_purge(0).await;
    }
    #[tokio::test]
    async fn caller_cancelled_unknown_error_preserves_marker() {
        cancelled_purge(1).await;
    }
    #[tokio::test]
    async fn caller_cancelled_worker_panic_preserves_marker() {
        cancelled_purge(2).await;
    }
}

#[tokio::test]
async fn full_delete_deduplicates_and_rejects_old_lifecycle_after_recreation() {
    let root = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let (service, runtime, dev, store) = purge_test_service(root.path(), runtime).await;
    let app_id = "purgerequestfence";
    seed_running_app(&service, &runtime, app_id).await;
    let original = store
        .get_application(app_id)
        .await
        .expect("read")
        .expect("identity");
    let request = shared_types::UserAppControlRequest {
        lifecycle_id: Some(original.lifecycle_id.clone()),
        request_id: Some("full-delete-request".into()),
    };
    service
        .purge_app_controlled(app_id, request.clone())
        .await
        .expect("delete");
    service
        .purge_app_controlled(app_id, request.clone())
        .await
        .expect("replay");
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 1);
    assert_eq!(dev.calls.load(Ordering::SeqCst), 1);
    let operation = store
        .get_operation_by_request(app_id, "full-delete-request")
        .await
        .expect("read")
        .expect("operation");
    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::Succeeded
    );
    let replacement = store
        .recreate(app_id, &original.lifecycle_id, "rebuild-request")
        .await
        .expect("recreate");
    assert_ne!(original.lifecycle_id, replacement.lifecycle_id);
    assert!(service.purge_app_controlled(app_id, request).await.is_err());
    assert!(
        service.purge_app(app_id).await.is_err(),
        "missing lifecycle cannot authorize replacement deletion"
    );
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 1);
    assert_eq!(dev.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        store
            .get_application(app_id)
            .await
            .expect("read")
            .expect("replacement")
            .state,
        shared_types::UserAppLifecycleState::Active
    );
}

#[tokio::test]
async fn creation_records_lifecycle_execution_and_replays_without_new_resources() {
    let root = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(root.path(), runtime.clone()).await;
    let mut request = create_request("durablecreate");
    request.request_id = Some("create-request".into());
    service.create_app(request.clone()).await.expect("create");
    let context = {
        let history = runtime
            .create_params_history
            .get("durablecreate")
            .expect("create parameters");
        assert_eq!(history.len(), 1);
        history[0]
            .execution_context
            .clone()
            .expect("execution context")
    };
    context
        .validate_identity("durablecreate")
        .expect("valid credential");
    let persisted = service
        .metadata
        .store
        .get_operation_by_request("durablecreate", "create-request")
        .await
        .expect("read")
        .expect("operation");
    assert_eq!(persisted.operation_id, context.operation_id);
    assert_eq!(persisted.lifecycle_id, context.lifecycle_id);
    assert_eq!(persisted.kind, shared_types::UserAppOperationKind::Create);
    assert_eq!(
        persisted.state,
        shared_types::UserAppOperationState::Succeeded
    );
    assert!(persisted.checkpoint.get("resource").is_some());
    service
        .create_app(request.clone())
        .await
        .expect("exact replay");
    assert_eq!(
        runtime
            .create_params_history
            .get("durablecreate")
            .expect("history")
            .len(),
        1
    );
    request.name = "changed-intent".into();
    assert!(service.create_app(request).await.is_err());
    assert_eq!(
        runtime
            .create_params_history
            .get("durablecreate")
            .expect("history")
            .len(),
        1
    );
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn storage_expansion_receipt_is_bound_to_the_update_operation() {
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "resizereceipt").await;
    let request: UpdateAppRequest = serde_json::from_value(serde_json::json!({
        "user_id":"u-test", "request_id":"resize-operation", "resources":{"storage":"200Gi"},
        "image":"registry.example/app-runtime:v2"
    }))
    .expect("request");
    service
        .update_app("resizereceipt", request)
        .await
        .expect("update");
    let operation = service
        .metadata
        .store
        .get_operation_by_request("resizereceipt", "resize-operation")
        .await
        .expect("read")
        .expect("operation");
    let target: shared_types::UserAppStorageResizeTarget =
        serde_json::from_value(operation.checkpoint["storage_target"].clone())
            .expect("storage checkpoint");
    assert_eq!(target.context.operation_id, operation.operation_id);
    assert_eq!(target.context.lifecycle_id, operation.lifecycle_id);
    assert_eq!(
        target.resource.kind,
        shared_types::AppResourceKind::PersistentVolumeClaim
    );
    assert!(!target.resource.uid.is_empty());
    assert_eq!(target.current_size, "100Gi");
    assert_eq!(operation.checkpoint["requested_storage_size"], "200Gi");
    assert_eq!(
        runtime
            .resize_calls
            .get("resizereceipt")
            .expect("resize history")
            .as_slice(),
        &["200Gi".to_owned()]
    );
}

#[tokio::test]
async fn controlled_start_persists_target_and_replays_without_another_runtime_write() {
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "durablestart").await;
    service.stop_app("durablestart").await.expect("stop");
    let request = shared_types::UserAppControlRequest {
        lifecycle_id: None,
        request_id: Some("start-request".into()),
    };
    let before = runtime.scale_calls.load(Ordering::SeqCst);
    service
        .start_app_controlled("durablestart", request.clone())
        .await
        .expect("start");
    assert!(!service.activity.is_wake_blocked("durablestart"));
    let operation = service
        .metadata
        .store
        .get_operation_by_request("durablestart", "start-request")
        .await
        .expect("read")
        .expect("operation");
    assert_eq!(operation.kind, shared_types::UserAppOperationKind::Start);
    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::Succeeded
    );
    let target: shared_types::UserAppMutationTarget =
        serde_json::from_value(operation.checkpoint["target"].clone())
            .expect("persisted start identity");
    assert_eq!(target.context.operation_id, operation.operation_id);
    assert_eq!(target.context.lifecycle_id, operation.lifecycle_id);
    service
        .start_app_controlled("durablestart", request.clone())
        .await
        .expect("replay");
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), before + 1);
    let mut stale = request;
    stale.lifecycle_id = Some("obsolete-life".into());
    assert!(
        service
            .start_app_controlled("durablestart", stale)
            .await
            .is_err()
    );
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), before + 1);
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn controlled_restart_deduplicates_and_is_distinct_from_start() {
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "durablerestart").await;
    let request = shared_types::UserAppControlRequest {
        lifecycle_id: None,
        request_id: Some("restart-request".into()),
    };
    let before = runtime.scale_calls.load(Ordering::SeqCst);
    service
        .restart_app_controlled("durablerestart", request.clone())
        .await
        .expect("restart");
    let operation = service
        .metadata
        .store
        .get_operation_by_request("durablerestart", "restart-request")
        .await
        .expect("read")
        .expect("operation");
    assert_eq!(operation.kind, shared_types::UserAppOperationKind::Restart);
    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::Succeeded
    );
    let target: shared_types::UserAppMutationTarget =
        serde_json::from_value(operation.checkpoint["target"].clone()).expect("restart receipt");
    assert_eq!(target.context.operation_id, operation.operation_id);
    service
        .restart_app_controlled("durablerestart", request.clone())
        .await
        .expect("replay");
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), before + 1);
    assert!(
        service
            .start_app_controlled("durablerestart", request.clone())
            .await
            .is_err(),
        "same request key cannot change operation kind"
    );
    let mut stale = request;
    stale.lifecycle_id = Some("obsolete-life".into());
    assert!(
        service
            .restart_app_controlled("durablerestart", stale)
            .await
            .is_err()
    );
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), before + 1);
}

#[tokio::test]
async fn traffic_cold_wake_carries_platform_image_into_start_write() {
    restart_image_env();
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "coldwakeimage").await;
    service
        .stop_app_controlled(
            "coldwakeimage",
            shared_types::UserAppControlRequest {
                lifecycle_id: None,
                request_id: Some("stop-before-wake".into()),
            },
        )
        .await
        .expect("stop");
    let before_restart = runtime.restart_calls.load(Ordering::SeqCst);
    let outcome = service
        .wake_app_on_traffic("coldwakeimage", std::time::Duration::from_secs(5))
        .await
        .expect("cold wake");
    assert!(
        matches!(
            outcome,
            shared_types::WakeOutcome::Ready | shared_types::WakeOutcome::AlreadyRunning
        ),
        "{outcome:?}"
    );
    // 冷唤醒与显式启动共享同一镜像意图（spec sandbox-image-version-drift R1）：
    // 平台镜像受理时冻结并进入启动写入；归属守卫在 k8s 写边界。
    assert_eq!(
        runtime.restart_calls.load(Ordering::SeqCst),
        before_restart + 1
    );
    assert_eq!(
        runtime.restart_images.lock().expect("images").as_slice(),
        &[Some("registry.test/app-runtime:ut".to_string())]
    );
}

#[tokio::test]
async fn traffic_wake_applies_resource_headers_to_existing_start() {
    restart_image_env();
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "wakeheaders").await;
    service
        .stop_app_controlled(
            "wakeheaders",
            shared_types::UserAppControlRequest {
                lifecycle_id: None,
                request_id: Some("stop-before-header-wake".into()),
            },
        )
        .await
        .expect("stop");
    let limits = shared_types::ServiceResourceLimits {
        cpu: Some(4.0),
        memory: Some(8_589_934_592.0),
        storage_size: Some("150Gi".into()),
        ..Default::default()
    };
    let outcome = service
        .wake_app_on_traffic_with_resources(
            "wakeheaders",
            std::time::Duration::from_secs(5),
            Some(limits.clone()),
        )
        .await
        .expect("cold wake with resource headers");
    assert!(
        matches!(
            outcome,
            shared_types::WakeOutcome::Ready | shared_types::WakeOutcome::AlreadyRunning
        ),
        "{outcome:?}"
    );
    let recorded = runtime.start_resource_limits.lock().expect("limits");
    assert_eq!(recorded.len(), 1);
    let captured = recorded[0].as_ref().expect("resource limits forwarded");
    assert_eq!(captured.cpu, Some(4.0));
    assert_eq!(captured.memory, Some(8_589_934_592.0));
    assert_eq!(captured.storage_size.as_deref(), Some("150Gi"));
}

#[tokio::test]
async fn definitive_resource_prepare_rejection_allows_corrected_wake_retry() {
    restart_image_env();
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "wakeprep").await;
    service
        .stop_app_controlled(
            "wakeprep",
            shared_types::UserAppControlRequest {
                lifecycle_id: None,
                request_id: Some("stop-before-prep-reject".into()),
            },
        )
        .await
        .expect("stop");
    let limits = shared_types::ServiceResourceLimits {
        cpu: Some(4.0),
        memory: Some(8_589_934_592.0),
        storage_size: Some("150Gi".into()),
        ..Default::default()
    };
    runtime
        .prepare_resource_rejected
        .store(true, Ordering::SeqCst);
    let error = service
        .wake_app_on_traffic_with_resources(
            "wakeprep",
            std::time::Duration::from_secs(5),
            Some(limits.clone()),
        )
        .await
        .expect_err("explicit PVC rejection must fail the wake");
    assert!(
        matches!(
            &error,
            AppOperationError::Operation { source, .. }
                if matches!(source.as_ref(), AppOperationError::RuntimeRejected(_))
        ),
        "{error:?}"
    );
    assert!(
        service
            .metadata
            .store
            .unfinished_operations(None, 10)
            .await
            .expect("operations")
            .is_empty(),
        "explicit rejection must not leave a recovery fence"
    );
    let identity = service.get_lifecycle("wakeprep").await.expect("identity");
    assert!(identity.active_operations.prod.is_none());

    runtime
        .prepare_resource_rejected
        .store(false, Ordering::SeqCst);
    let outcome = service
        .wake_app_on_traffic_with_resources(
            "wakeprep",
            std::time::Duration::from_secs(5),
            Some(limits),
        )
        .await
        .expect("corrected wake must be admitted after explicit rejection");
    assert!(
        matches!(
            outcome,
            shared_types::WakeOutcome::Ready | shared_types::WakeOutcome::AlreadyRunning
        ),
        "{outcome:?}"
    );
    let recorded = runtime.start_resource_limits.lock().expect("limits");
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].is_some());
}

#[tokio::test]
async fn prewrite_resource_preparation_failure_allows_wake_retry() {
    restart_image_env();
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "wakeprepfail").await;
    service
        .stop_app_controlled(
            "wakeprepfail",
            shared_types::UserAppControlRequest {
                lifecycle_id: None,
                request_id: Some("stop-before-prep-failure".into()),
            },
        )
        .await
        .expect("stop");
    let limits = shared_types::ServiceResourceLimits {
        cpu: Some(4.0),
        memory: Some(8_589_934_592.0),
        storage_size: Some("150Gi".into()),
        ..Default::default()
    };
    runtime
        .prepare_resource_preparation_failed
        .store(true, Ordering::SeqCst);
    let error = service
        .wake_app_on_traffic_with_resources(
            "wakeprepfail",
            std::time::Duration::from_secs(5),
            Some(limits.clone()),
        )
        .await
        .expect_err("PVC read failure before resize patch must fail the wake");
    assert!(!error.requires_recovery(), "{error:?}");
    assert!(
        service
            .metadata
            .store
            .unfinished_operations(None, 10)
            .await
            .expect("operations")
            .is_empty(),
        "pre-write read failure must not leave a recovery fence"
    );
    let identity = service
        .get_lifecycle("wakeprepfail")
        .await
        .expect("identity");
    assert!(identity.active_operations.prod.is_none());

    runtime
        .prepare_resource_preparation_failed
        .store(false, Ordering::SeqCst);
    let outcome = service
        .wake_app_on_traffic_with_resources(
            "wakeprepfail",
            std::time::Duration::from_secs(5),
            Some(limits),
        )
        .await
        .expect("wake must retry after the transient read failure");
    assert!(
        matches!(
            outcome,
            shared_types::WakeOutcome::Ready | shared_types::WakeOutcome::AlreadyRunning
        ),
        "{outcome:?}"
    );
    let recorded = runtime.start_resource_limits.lock().expect("limits");
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].is_some());
}

#[tokio::test]
async fn stalled_wake_pre_read_releases_the_slot_when_the_request_expires() {
    let root = tempfile::tempdir().expect("directory");
    let app = "wake-pre-read";
    let (service, runtime) = created_app_service(root.path(), app).await;
    let service = Arc::new(service);
    service.attach_activity_coordinator().expect("coordinator");
    service
        .stop_app_controlled(
            app,
            shared_types::UserAppControlRequest {
                lifecycle_id: None,
                request_id: None,
            },
        )
        .await
        .expect("stop");
    let specs = shared_types::ServiceResourceLimits {
        storage_size: Some("150Gi".into()),
        ..Default::default()
    };
    runtime
        .prepare_resource_read_stalled
        .store(true, Ordering::SeqCst);
    let waiter = {
        let service = service.clone();
        let specs = specs.clone();
        tokio::spawn(async move {
            service
                .wake_app_on_traffic_with_resources(
                    app,
                    std::time::Duration::from_secs(1),
                    Some(specs),
                )
                .await
        })
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        runtime.prepare_resource_read_entered.notified(),
    )
    .await
    .expect("entered PVC read before any write");
    let active = service
        .get_lifecycle(app)
        .await
        .expect("identity")
        .active_operations
        .prod
        .expect("admitted wake");
    waiter.abort();
    assert!(waiter.await.expect_err("request dropped").is_cancelled());
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let record = service
                .metadata
                .store
                .get_operation(app, &active)
                .await
                .expect("read wake")
                .expect("admitted wake");
            if record.state.is_terminal() && service.operation_flight().active() == 0 {
                assert_eq!(record.state, shared_types::UserAppOperationState::Failed);
                assert_eq!(record.step, "rejected_without_mutation");
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("owned coordinator finishes the read timeout");
    assert!(
        runtime
            .start_resource_limits
            .lock()
            .expect("starts")
            .is_empty()
    );
    assert!(
        service
            .get_lifecycle(app)
            .await
            .expect("identity")
            .active_operations
            .prod
            .is_none()
    );
    runtime
        .prepare_resource_read_stalled
        .store(false, Ordering::SeqCst);
    assert_eq!(
        service
            .wake_app_on_traffic_with_resources(app, std::time::Duration::from_secs(5), Some(specs))
            .await
            .expect("ordinary retry"),
        shared_types::WakeOutcome::Ready
    );
}

#[tokio::test]
async fn wake_address_refresh_failure_preserves_the_confirmed_start() {
    let root = tempfile::tempdir().expect("directory");
    let app = "wake-address";
    let (service, runtime) = created_app_service(root.path(), app).await;
    service
        .stop_app_controlled(
            app,
            shared_types::UserAppControlRequest {
                lifecycle_id: None,
                request_id: None,
            },
        )
        .await
        .expect("stop");
    runtime
        .wake_address_refresh_failed
        .store(true, Ordering::SeqCst);
    let error = service
        .wake_app_on_traffic(app, std::time::Duration::from_secs(5))
        .await
        .expect_err("post-start addressing failure");
    let id = error.operation_id().expect("wake operation id");
    let record = service
        .metadata
        .store
        .get_operation(app, id)
        .await
        .expect("read wake")
        .expect("wake record");
    assert_eq!(record.step, "traffic_wake_observation_failed");
    assert_eq!(record.checkpoint["start_write_acknowledged"], true);
    assert!(
        service
            .get_lifecycle(app)
            .await
            .expect("identity")
            .active_operations
            .prod
            .is_none()
    );
    runtime
        .wake_address_refresh_failed
        .store(false, Ordering::SeqCst);
    assert_eq!(
        service
            .wake_app_on_traffic(app, std::time::Duration::from_secs(5))
            .await
            .expect("retry the address refresh"),
        shared_types::WakeOutcome::AlreadyRunning
    );
    assert_eq!(
        runtime.start_resource_limits.lock().expect("starts").len(),
        1
    );
}

#[tokio::test]
async fn prewrite_start_preparation_failure_allows_wake_retry_after_resource_ack() {
    restart_image_env();
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "wakestartprep").await;
    service
        .stop_app_controlled(
            "wakestartprep",
            shared_types::UserAppControlRequest {
                lifecycle_id: None,
                request_id: Some("stop-before-start-prep-failure".into()),
            },
        )
        .await
        .expect("stop");
    let limits = shared_types::ServiceResourceLimits {
        cpu: Some(4.0),
        memory: Some(8_589_934_592.0),
        storage_size: Some("150Gi".into()),
        ..Default::default()
    };
    runtime
        .start_preparation_failed
        .store(true, Ordering::SeqCst);
    let error = service
        .wake_app_on_traffic_with_resources(
            "wakestartprep",
            std::time::Duration::from_secs(5),
            Some(limits.clone()),
        )
        .await
        .expect_err("image preparation failure before replacement must fail the wake");
    assert!(!error.requires_recovery(), "{error:?}");
    assert!(
        service
            .metadata
            .store
            .unfinished_operations(None, 10)
            .await
            .expect("operations")
            .is_empty(),
        "image preparation failure before replacement must not leave a recovery fence"
    );
    let identity = service
        .get_lifecycle("wakestartprep")
        .await
        .expect("identity");
    assert!(identity.active_operations.prod.is_none());

    runtime
        .start_preparation_failed
        .store(false, Ordering::SeqCst);
    let outcome = service
        .wake_app_on_traffic_with_resources(
            "wakestartprep",
            std::time::Duration::from_secs(5),
            Some(limits),
        )
        .await
        .expect("wake must retry after image preparation failure");
    assert!(
        matches!(
            outcome,
            shared_types::WakeOutcome::Ready | shared_types::WakeOutcome::AlreadyRunning
        ),
        "{outcome:?}"
    );
    let recorded = runtime.start_resource_limits.lock().expect("limits");
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].is_some());
}

#[tokio::test]
async fn unknown_resource_prepare_write_retains_recovery_fence() {
    restart_image_env();
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "wakeprepunknown").await;
    service
        .stop_app_controlled(
            "wakeprepunknown",
            shared_types::UserAppControlRequest {
                lifecycle_id: None,
                request_id: Some("stop-before-prep-unknown".into()),
            },
        )
        .await
        .expect("stop");
    let limits = shared_types::ServiceResourceLimits {
        cpu: Some(4.0),
        memory: Some(8_589_934_592.0),
        storage_size: Some("150Gi".into()),
        ..Default::default()
    };
    runtime
        .prepare_resource_unknown
        .store(true, Ordering::SeqCst);
    let error = service
        .wake_app_on_traffic_with_resources(
            "wakeprepunknown",
            std::time::Duration::from_secs(5),
            Some(limits),
        )
        .await
        .expect_err("lost write reply must fail the wake");
    assert!(error.requires_recovery(), "{error:?}");
    let unfinished = service
        .metadata
        .store
        .unfinished_operations(None, 10)
        .await
        .expect("operations");
    assert_eq!(unfinished.len(), 1);
    assert_eq!(
        unfinished[0].state,
        shared_types::UserAppOperationState::RecoveryRequired
    );
    let identity = service
        .get_lifecycle("wakeprepunknown")
        .await
        .expect("identity");
    assert!(identity.active_operations.prod.is_some());
}

#[tokio::test]
async fn pending_wake_recovers_original_resource_limits_from_admission_input() {
    restart_image_env();
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "wakepending").await;
    service
        .stop_app_controlled(
            "wakepending",
            shared_types::UserAppControlRequest {
                lifecycle_id: None,
                request_id: Some("stop-before-pending-wake".into()),
            },
        )
        .await
        .expect("stop");
    let identity = service
        .get_lifecycle("wakepending")
        .await
        .expect("identity");
    let limits = shared_types::ServiceResourceLimits {
        cpu: Some(4.0),
        memory: Some(8_589_934_592.0),
        storage_size: Some("150Gi".into()),
        ..Default::default()
    };
    let mut payload = serde_json::json!({
        "version": 1,
        "trigger": "traffic",
        "lifecycle_id": identity.lifecycle_id,
        "resource_limits": limits.clone(),
    });
    payload.sort_all_objects();
    let input = shared_types::UserAppExecutionInput::new(
        serde_json::to_string(&payload).expect("encode wake input"),
    );
    let admission = shared_types::UserAppAdmission {
        runtime_policy_on_success: None,
        command: Some(shared_types::UserAppControlCommand::Start { traffic: true }),
        metadata: None,
        app_id: "wakepending".into(),
        lifecycle_id: Some(identity.lifecycle_id.clone()),
        operation_id: "pending-wake-operation".into(),
        request_id: None,
        request_fingerprint: input.digest(),
        kind: shared_types::UserAppOperationKind::Start,
    };
    let pending = match service
        .metadata
        .store
        .admit_with_input(&admission, Some(&input))
        .await
        .expect("admit pending wake")
    {
        shared_types::UserAppAdmissionOutcome::Accepted(record) => record,
        shared_types::UserAppAdmissionOutcome::Existing(_) => {
            panic!("pending wake must be newly admitted")
        }
    };
    assert_eq!(pending.state, shared_types::UserAppOperationState::Pending);

    assert!(
        service
            .resume_pending_control(&pending)
            .await
            .expect("resume pending wake")
    );
    {
        let recorded = runtime.start_resource_limits.lock().expect("limits");
        assert_eq!(recorded.len(), 1);
        let captured = recorded[0].as_ref().expect("resource limits recovered");
        assert_eq!(captured.cpu, Some(4.0));
        assert_eq!(captured.memory, Some(8_589_934_592.0));
        assert_eq!(captured.storage_size.as_deref(), Some("150Gi"));
    }
    let finished = service
        .metadata
        .store
        .get_operation("wakepending", "pending-wake-operation")
        .await
        .expect("operation query")
        .expect("operation");
    assert_eq!(
        finished.state,
        shared_types::UserAppOperationState::Succeeded
    );
}

#[tokio::test]
async fn pending_wake_observation_read_failure_releases_after_start_ack() {
    restart_image_env();
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "wakependingfail").await;
    service
        .stop_app_controlled(
            "wakependingfail",
            shared_types::UserAppControlRequest {
                lifecycle_id: None,
                request_id: Some("stop-before-pending-wake-read".into()),
            },
        )
        .await
        .expect("stop");
    let identity = service
        .get_lifecycle("wakependingfail")
        .await
        .expect("identity");
    let limits = shared_types::ServiceResourceLimits {
        cpu: Some(4.0),
        memory: Some(8_589_934_592.0),
        storage_size: Some("150Gi".into()),
        ..Default::default()
    };
    let mut payload = serde_json::json!({
        "version": 1,
        "trigger": "traffic",
        "lifecycle_id": identity.lifecycle_id,
        "resource_limits": limits.clone(),
    });
    payload.sort_all_objects();
    let input = shared_types::UserAppExecutionInput::new(
        serde_json::to_string(&payload).expect("encode wake input"),
    );
    let admission = shared_types::UserAppAdmission {
        runtime_policy_on_success: None,
        command: Some(shared_types::UserAppControlCommand::Start { traffic: true }),
        metadata: None,
        app_id: "wakependingfail".into(),
        lifecycle_id: Some(identity.lifecycle_id.clone()),
        operation_id: "pending-wake-read-fail".into(),
        request_id: None,
        request_fingerprint: input.digest(),
        kind: shared_types::UserAppOperationKind::Start,
    };
    let pending = match service
        .metadata
        .store
        .admit_with_input(&admission, Some(&input))
        .await
        .expect("admit pending wake")
    {
        shared_types::UserAppAdmissionOutcome::Accepted(record) => record,
        shared_types::UserAppAdmissionOutcome::Existing(_) => {
            panic!("pending wake must be newly admitted")
        }
    };
    assert_eq!(pending.state, shared_types::UserAppOperationState::Pending);

    // The first post-start GET fails after the runtime start already returned.
    runtime
        .post_activation_status_fails
        .store(1, Ordering::SeqCst);
    let error = service
        .resume_pending_control(&pending)
        .await
        .expect_err("first read-only wake observation fails");
    assert!(!error.requires_recovery(), "{error:?}");

    let failed = service
        .metadata
        .store
        .get_operation("wakependingfail", "pending-wake-read-fail")
        .await
        .expect("operation query")
        .expect("operation");
    assert_eq!(failed.state, shared_types::UserAppOperationState::Failed);
    assert_eq!(failed.step, "traffic_wake_observation_failed");
    assert_eq!(
        failed.checkpoint.get("start_write_acknowledged"),
        Some(&serde_json::Value::Bool(true))
    );
    let observed_target = failed
        .checkpoint
        .get("target")
        .cloned()
        .expect("confirmed observed target checkpoint");
    assert!(serde_json::from_value::<shared_types::UserAppMutationTarget>(observed_target).is_ok());
    assert!(
        service
            .metadata
            .store
            .unfinished_operations(None, 10)
            .await
            .expect("operations")
            .is_empty(),
        "confirmed start observation failure must release the operation fence"
    );
    let identity = service
        .get_lifecycle("wakependingfail")
        .await
        .expect("identity");
    assert!(identity.active_operations.prod.is_none());

    let outcome = service
        .wake_app_on_traffic_with_resources(
            "wakependingfail",
            std::time::Duration::from_secs(5),
            Some(limits),
        )
        .await
        .expect("original wake entry retries after released slot");
    assert!(
        matches!(
            outcome,
            shared_types::WakeOutcome::Ready | shared_types::WakeOutcome::AlreadyRunning
        ),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn bare_start_rolls_existing_app_to_platform_image() {
    restart_image_env();
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "imagestart").await;
    service
        .start_app_enhanced("imagestart", StartAppRequest::default())
        .await
        .expect("bare start");
    assert_eq!(runtime.restart_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        runtime.restart_images.lock().expect("images").as_slice(),
        &[Some("registry.test/app-runtime:ut".to_string())]
    );
}

/// 裸 restart（无 url/env）把平台默认镜像传给运行时，且保持单次定向写：
/// 不走 create/patch 全量重建（突变证明——重启通道不得回退成 update 通道）。
#[tokio::test]
async fn bare_restart_rolls_captured_target_to_platform_default_image() {
    restart_image_env();
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "imagerestart").await;
    let create_calls = runtime.create_calls.load(Ordering::SeqCst);
    let params_before = runtime
        .create_params_history
        .get("imagerestart")
        .map(|entry| entry.value().len())
        .unwrap_or(0);
    let result = service
        .restart_app_enhanced("imagerestart", StartAppRequest::default())
        .await
        .expect("bare restart");
    assert_eq!(result.runtime.phase, "Running");
    assert_eq!(runtime.restart_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        runtime.restart_images.lock().expect("images").as_slice(),
        &[Some("registry.test/app-runtime:ut".to_string())]
    );
    assert_eq!(
        runtime.create_calls.load(Ordering::SeqCst),
        create_calls,
        "restart must stay a single targeted write, not a full re-apply"
    );
    let params_after = runtime
        .create_params_history
        .get("imagerestart")
        .map(|entry| entry.value().len())
        .unwrap_or(0);
    assert_eq!(
        params_before, params_after,
        "restart must not rebuild container params"
    );
    let operation = service
        .metadata
        .store
        .get_operation("imagerestart", &result.operation_id.expect("operation id"))
        .await
        .expect("read")
        .expect("operation");
    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::Succeeded
    );
}

/// 带 env 的 restart 走既有 update 通道滚镜像（image 缺省=平台默认），
/// 不再叠加 restart_app_target（防未来双重突变回归）。
#[tokio::test]
async fn restart_with_env_rolls_image_via_single_update_not_restart_target() {
    restart_image_env();
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "envrestart").await;
    service
        .restart_app_enhanced(
            "envrestart",
            StartAppRequest {
                env: Some([("APP_BAR".to_string(), "2".to_string())].into()),
                ..Default::default()
            },
        )
        .await
        .expect("restart with env");
    assert_eq!(
        runtime.restart_calls.load(Ordering::SeqCst),
        0,
        "env-carrying restart rolls the image through the update channel only"
    );
    let history = runtime
        .create_params_history
        .get("envrestart")
        .expect("update recorded")
        .value()
        .clone();
    let last = history.last().expect("update params");
    assert_eq!(
        last.image_override.as_deref(),
        Some("registry.test/app-runtime:ut"),
        "update must resolve the image to the platform default"
    );
}

/// ops.rs 控制通道的 restart 同样携带平台镜像（与前两个入口行为一致）。
#[tokio::test]
async fn controlled_restart_passes_platform_image() {
    restart_image_env();
    let root = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(root.path(), "controlledimage").await;
    service
        .restart_app_controlled(
            "controlledimage",
            shared_types::UserAppControlRequest {
                lifecycle_id: None,
                request_id: Some("controlled-image".into()),
            },
        )
        .await
        .expect("controlled restart");
    assert_eq!(runtime.restart_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        runtime.restart_images.lock().expect("images").as_slice(),
        &[Some("registry.test/app-runtime:ut".to_string())]
    );
}

#[tokio::test]
async fn explicit_retry_checks_owner_lifecycle_and_revision_before_execution() {
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "retrycontrol").await;
    let pending = admit_recovery_control(
        &service,
        "retrycontrol",
        shared_types::UserAppControlCommand::Restart,
    )
    .await;
    let request = shared_types::UserAppRetryRequest {
        lifecycle_id: pending.lifecycle_id.clone(),
        expected_revision: pending.revision,
        accept_unknown_database_write: false,
    };
    for invalid in [
        shared_types::UserAppRetryRequest {
            lifecycle_id: "old-lifecycle".into(),
            ..request.clone()
        },
        shared_types::UserAppRetryRequest {
            expected_revision: pending.revision + 1,
            ..request.clone()
        },
    ] {
        assert!(
            service
                .retry_control_operation("retrycontrol", &pending.operation_id, invalid)
                .await
                .is_err()
        );
        assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            service
                .metadata
                .store
                .get_operation("retrycontrol", &pending.operation_id)
                .await
                .expect("read"),
            Some(pending.clone())
        );
    }
    for _ in 0..2 {
        let result = service
            .retry_control_operation("retrycontrol", &pending.operation_id, request.clone())
            .await
            .expect("retry or observe success");
        assert_eq!(result.operation_id, pending.operation_id);
        assert_eq!(result.state, shared_types::UserAppOperationState::Succeeded);
    }
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn explicit_retry_cannot_take_over_a_claimed_operation() {
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "retryclaimed").await;
    let pending = admit_recovery_control(
        &service,
        "retryclaimed",
        shared_types::UserAppControlCommand::Restart,
    )
    .await;
    let _claimed = OwnedOperation::claim_pending(service.metadata.store.clone(), pending.clone())
        .await
        .expect("claim")
        .expect("executor");
    let before = service
        .metadata
        .store
        .get_operation("retryclaimed", &pending.operation_id)
        .await
        .expect("read")
        .expect("operation");
    let result = service
        .retry_control_operation(
            "retryclaimed",
            &pending.operation_id,
            shared_types::UserAppRetryRequest {
                lifecycle_id: pending.lifecycle_id,
                expected_revision: before.revision,
                accept_unknown_database_write: false,
            },
        )
        .await;
    assert!(matches!(result, Err(AppOperationError::InvalidState(_))));
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        service
            .metadata
            .store
            .get_operation("retryclaimed", &pending.operation_id)
            .await
            .expect("read"),
        Some(before)
    );
}

#[tokio::test]
async fn pending_delete_recovery_preserves_scope_and_original_operation() {
    for purge in [false, true] {
        let directory = tempfile::tempdir().expect("directory");
        let (service, runtime) = created_app_service(directory.path(), "recoverdelete").await;
        let dev = Arc::new(StubDevCleanup::default());
        service
            .set_dev_cleanup(dev.clone())
            .expect("attach cleanup");
        let pending = admit_recovery_control(
            &service,
            "recoverdelete",
            shared_types::UserAppControlCommand::DeleteResources {
                purge,
                expected_resource_version: None,
            },
        )
        .await;
        assert!(
            service
                .resume_pending_control(&pending)
                .await
                .expect("resume deletion")
        );
        assert!(
            !service
                .resume_pending_control(&pending)
                .await
                .expect("ignore old pending snapshot")
        );
        assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            runtime.destroy_pvc_calls.load(Ordering::SeqCst),
            usize::from(purge)
        );
        assert_eq!(dev.calls.load(Ordering::SeqCst), usize::from(purge));
        assert!(runtime.deployments.get("recoverdelete").is_none());
        let completed = service
            .metadata
            .store
            .get_operation("recoverdelete", &pending.operation_id)
            .await
            .expect("read")
            .expect("operation");
        assert_eq!(
            completed.state,
            shared_types::UserAppOperationState::Succeeded
        );
        let checkpoint: shared_types::UserAppDeletionCheckpoint =
            serde_json::from_value(completed.checkpoint.clone()).expect("typed checkpoint");
        checkpoint
            .validate_operation(&completed)
            .expect("original operation identity");
        assert_eq!(
            checkpoint.stage,
            if purge {
                shared_types::UserAppDeletionStage::DevelopmentRemoved
            } else {
                shared_types::UserAppDeletionStage::ComputeRemoved
            }
        );
        assert_eq!(checkpoint.development.is_some(), purge);
        assert_eq!(
            service
                .get_lifecycle("recoverdelete")
                .await
                .expect("retained lifecycle")
                .state,
            shared_types::UserAppLifecycleState::Active
        );
    }
}

#[tokio::test]
async fn pending_delete_recovery_checks_original_expected_resource_version() {
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "recoverdeleteversion").await;
    runtime
        .deployments
        .get_mut("recoverdeleteversion")
        .expect("runtime")
        .resource_version = Some("new-version".into());
    let pending = admit_recovery_control(
        &service,
        "recoverdeleteversion",
        shared_types::UserAppControlCommand::DeleteResources {
            purge: false,
            expected_resource_version: Some("old-version".into()),
        },
    )
    .await;
    assert!(matches!(
        service.resume_pending_control(&pending).await,
        Err(AppOperationError::Conflict(_))
    ));
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 0);
    assert!(runtime.deployments.get("recoverdeleteversion").is_some());
    let failed = service
        .metadata
        .store
        .get_operation("recoverdeleteversion", &pending.operation_id)
        .await
        .expect("read")
        .expect("operation");
    assert_eq!(failed.state, shared_types::UserAppOperationState::Failed);
    assert!(failed.checkpoint.is_null());
}

#[tokio::test]
async fn pending_full_delete_recovery_owns_deleting_lifecycle_until_completion() {
    for cleanup_fails in [false, true] {
        let directory = tempfile::tempdir().expect("directory");
        let (service, runtime) = created_app_service(directory.path(), "recoverfulldelete").await;
        let dev = Arc::new(StubDevCleanup::default());
        dev.fails.store(cleanup_fails, Ordering::SeqCst);
        service
            .set_dev_cleanup(dev.clone())
            .expect("attach cleanup");
        let pending = admit_recovery_control(
            &service,
            "recoverfulldelete",
            shared_types::UserAppControlCommand::DeleteApplication,
        )
        .await;
        let identity = service
            .get_lifecycle("recoverfulldelete")
            .await
            .expect("admitted identity");
        assert_eq!(
            identity.state,
            shared_types::UserAppLifecycleState::Deleting
        );
        assert_eq!(
            identity
                .active_operations
                .slot(pending.scope)
                .map(String::as_str),
            Some(pending.operation_id.as_str())
        );

        let result = service.resume_pending_control(&pending).await;
        assert_eq!(result.is_err(), cleanup_fails);
        assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 1);
        assert_eq!(dev.calls.load(Ordering::SeqCst), 1);
        let operation = service
            .metadata
            .store
            .get_operation("recoverfulldelete", &pending.operation_id)
            .await
            .expect("read")
            .expect("operation");
        let identity = service
            .get_lifecycle("recoverfulldelete")
            .await
            .expect("identity");
        assert_eq!(identity.lifecycle_id, pending.lifecycle_id);
        let checkpoint: shared_types::UserAppDeletionCheckpoint =
            serde_json::from_value(operation.checkpoint.clone()).expect("deletion checkpoint");
        checkpoint
            .validate_operation(&operation)
            .expect("captured identity");
        if cleanup_fails {
            assert_eq!(
                operation.state,
                shared_types::UserAppOperationState::RecoveryRequired
            );
            assert_eq!(
                identity.state,
                shared_types::UserAppLifecycleState::Deleting
            );
            assert_eq!(
                checkpoint.stage,
                shared_types::UserAppDeletionStage::ProductionStorageRemoved
            );
            assert!(service.activity.is_wake_blocked("recoverfulldelete"));
        } else {
            assert_eq!(
                operation.state,
                shared_types::UserAppOperationState::Succeeded
            );
            assert_eq!(identity.state, shared_types::UserAppLifecycleState::Deleted);
            assert_eq!(
                checkpoint.stage,
                shared_types::UserAppDeletionStage::DevelopmentRemoved
            );
            assert!(identity.active_operations.is_empty());
        }
        let repeated = service.resume_pending_control(&pending).await;
        // 孤儿 marker 不再把恢复扫描挡在锁外(修复前 cleanup_fails 分支在此被
        // 文件围栏 Conflict 拒绝):非 Pending 快照如实返回无可续跑项;不确定
        // 删除仍由记录层拥有(Deleting 态 + active_operations 占用),且绝不
        // 重放清理副作用(下方计数断言)。
        assert!(!repeated.expect("recovery scan must not be locked out"));
        assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 1);
        assert_eq!(dev.calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn controlled_storage_destruction_checks_owner_and_replays_without_duplicate_cleanup() {
    for production in [false, true] {
        let directory = tempfile::tempdir().expect("directory");
        let (service, runtime) = created_app_service(directory.path(), "controlledstorage").await;
        let dev = Arc::new(StubDevCleanup::default());
        service
            .set_dev_cleanup(dev.clone())
            .expect("cleanup adapter");
        if production {
            runtime.deployments.remove("controlledstorage");
        }
        let stage = if production {
            shared_types::UserappStage::Prod
        } else {
            shared_types::UserappStage::Dev
        };
        let request = DestroyStorageRequest {
            confirm: "controlledstorage".into(),
            lifecycle_id: None,
            request_id: Some("storage-request".into()),
        };
        let operation_id = service
            .destroy_app_storage_controlled(stage, "controlledstorage", request.clone())
            .await
            .expect("destroy");
        assert_eq!(
            service
                .destroy_app_storage_controlled(stage, "controlledstorage", request)
                .await
                .expect("replay"),
            operation_id
        );
        assert_eq!(dev.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            runtime.destroy_pvc_calls.load(Ordering::SeqCst),
            usize::from(production)
        );
        assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
        let operation = service
            .metadata
            .store
            .get_operation("controlledstorage", &operation_id)
            .await
            .expect("read")
            .expect("operation");
        assert_eq!(
            operation.state,
            shared_types::UserAppOperationState::Succeeded
        );
        let evidence: shared_types::UserAppStorageDestruction =
            serde_json::from_value(operation.checkpoint).expect("evidence");
        assert_eq!(evidence.production.is_some(), production);
        assert_eq!(evidence.context.operation_id, operation_id);
        assert_eq!(
            service
                .get_lifecycle("controlledstorage")
                .await
                .expect("identity")
                .state,
            shared_types::UserAppLifecycleState::Active
        );
    }
}

#[tokio::test]
async fn controlled_production_clear_preserves_scope_and_request_identity() {
    let directory = tempfile::tempdir().expect("directory");
    let (mut service, runtime) = created_app_service(directory.path(), "clearproduction").await;
    service.config.access_mode = AppAccessMode::Kubernetes;
    runtime.deployments.remove("clearproduction");
    let request = ClearStorageRequest {
        lifecycle_id: None,
        request_id: Some("clear-request".into()),
    };
    let id = service
        .clear_app_storage_controlled(
            shared_types::UserappStage::Prod,
            "clearproduction",
            request.clone(),
        )
        .await
        .expect("clear");
    assert_eq!(
        service
            .clear_app_storage_controlled(
                shared_types::UserappStage::Prod,
                "clearproduction",
                request
            )
            .await
            .expect("replay"),
        id
    );
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
    let operation = service
        .metadata
        .store
        .get_operation("clearproduction", &id)
        .await
        .expect("read")
        .expect("operation");
    assert_eq!(
        operation.kind,
        shared_types::UserAppOperationKind::ClearProdStorage
    );
    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::Succeeded
    );
    let evidence: shared_types::UserAppStorageClear =
        serde_json::from_value(operation.checkpoint).expect("evidence");
    assert!(matches!(
        evidence.target,
        shared_types::UserAppStorageClearTarget::Production { .. }
    ));
    assert_eq!(
        service
            .get_lifecycle("clearproduction")
            .await
            .expect("identity")
            .state,
        shared_types::UserAppLifecycleState::Active
    );
}

#[tokio::test]
async fn controlled_production_clear_refuses_existing_compute_before_storage_effects() {
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "clearrunning").await;
    let result = service
        .clear_app_storage_controlled(
            shared_types::UserappStage::Prod,
            "clearrunning",
            ClearStorageRequest {
                lifecycle_id: None,
                request_id: Some("clear-running-request".into()),
            },
        )
        .await;
    let error = result.expect_err("existing compute rejects production clear");
    assert_eq!(error.code(), shared_types::ERR_INVALID_STATE);
    assert!(matches!(
        error.root_cause(),
        AppOperationError::InvalidState(_)
    ));
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
    let operation = service
        .metadata
        .store
        .get_operation_by_request("clearrunning", "clear-running-request")
        .await
        .expect("read")
        .expect("recorded rejection");
    assert_eq!(error.operation_id(), Some(operation.operation_id.as_str()));
    assert_eq!(operation.error_code.as_deref(), Some(error.code()));
    assert_eq!(operation.state, shared_types::UserAppOperationState::Failed);
    assert!(operation.checkpoint.is_null());
}

#[tokio::test]
async fn pending_storage_clear_reuses_operation_without_recreating_compute() {
    let directory = tempfile::tempdir().expect("directory");
    let (mut service, runtime) = created_app_service(directory.path(), "recoverclear").await;
    service.config.access_mode = AppAccessMode::Kubernetes;
    runtime.deployments.remove("recoverclear");
    let pending = admit_recovery_control(
        &service,
        "recoverclear",
        shared_types::UserAppControlCommand::ClearStorage { production: true },
    )
    .await;
    assert!(
        service
            .resume_pending_control(&pending)
            .await
            .expect("resume")
    );
    assert!(
        !service
            .resume_pending_control(&pending)
            .await
            .expect("old snapshot")
    );
    assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
    let completed = service
        .metadata
        .store
        .get_operation("recoverclear", &pending.operation_id)
        .await
        .expect("read")
        .expect("record");
    assert_eq!(
        completed.state,
        shared_types::UserAppOperationState::Succeeded
    );
    assert_eq!(completed.operation_id, pending.operation_id);
    assert_eq!(completed.command, pending.command);
    assert_eq!(
        service
            .get_lifecycle("recoverclear")
            .await
            .expect("identity")
            .state,
        shared_types::UserAppLifecycleState::Active
    );
}

#[tokio::test]
async fn pending_configuration_recovery_uses_private_resolved_input_once() {
    for update in [false, true] {
        let directory = tempfile::tempdir().expect("directory");
        let (service, runtime) = created_app_service(directory.path(), "recoverconfig").await;
        let identity = service
            .get_lifecycle("recoverconfig")
            .await
            .expect("identity");
        let mut params = runtime
            .create_params_history
            .get("recoverconfig")
            .expect("history")[0]
            .clone();
        params.execution_context = None;
        params.mutation_target = None;
        params.env = Some(std::collections::HashMap::from([(
            "RECOVERY_SENTINEL".into(),
            "original-private-value".into(),
        )]));
        let previous = if update {
            Some(
                service
                    .fetch_runtime_status_or_err("recoverconfig")
                    .await
                    .expect("prior state"),
            )
        } else {
            runtime.deployments.remove("recoverconfig");
            None
        };
        let input = shared_types::UserAppExecutionInput::new(
            serde_json::to_string(&serde_json::json!({
                "version": 1, "params": params, "previous": previous,
            }))
            .expect("encode"),
        );
        let command = if update {
            shared_types::UserAppControlCommand::Update {
                input_digest: input.digest(),
            }
        } else {
            shared_types::UserAppControlCommand::Create {
                input_digest: input.digest(),
            }
        };
        let admission = shared_types::UserAppAdmission {
            runtime_policy_on_success: None,
            metadata: None,
            kind: command.kind(),
            command: Some(command),
            app_id: identity.app_id.clone(),
            lifecycle_id: Some(identity.lifecycle_id),
            operation_id: uuid::Uuid::new_v4().to_string(),
            request_id: None,
            request_fingerprint: "a".repeat(64),
        };
        let pending = match service
            .metadata
            .store
            .admit_with_input(&admission, Some(&input))
            .await
            .expect("admit")
        {
            shared_types::UserAppAdmissionOutcome::Accepted(record) => record,
            _ => panic!("new operation"),
        };
        let before = runtime.create_calls.load(Ordering::SeqCst);
        assert!(
            service
                .resume_pending_control(&pending)
                .await
                .expect("recover")
        );
        assert!(
            !service
                .resume_pending_control(&pending)
                .await
                .expect("old snapshot")
        );
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), before + 1);
        let env = runtime
            .create_params_history
            .get("recoverconfig")
            .expect("history")
            .last()
            .expect("latest")
            .env
            .clone()
            .expect("env");
        assert_eq!(
            env.get("RECOVERY_SENTINEL").map(String::as_str),
            Some("original-private-value")
        );
        let completed = service
            .metadata
            .store
            .get_operation("recoverconfig", &pending.operation_id)
            .await
            .expect("read")
            .expect("operation");
        assert_eq!(
            completed.state,
            shared_types::UserAppOperationState::Succeeded
        );
        assert!(
            !serde_json::to_string(&completed)
                .expect("public record")
                .contains("original-private-value")
        );
    }
}

/// D′：已成功请求的幂等回放不触发任何新的 runtime 调用（replay 保留在
/// deploy_admitted 内部、ensure_identity 之后；新 app 的 lifecycle 在
/// ensure_identity 时创建，不存在时 replay 无法查重——此时 replay 跳过，
/// 走锁内首次受理，新 app 正常创建）。
#[tokio::test]
async fn completed_deploy_replay_is_idempotent() {
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "replayidempotent").await;
    let request = StartAppRequest {
        request_id: Some("replaylocked".into()),
        ..Default::default()
    };
    let first = service
        .start_app_enhanced("replayidempotent", request.clone())
        .await
        .expect("first control");
    let create_before = runtime.create_calls.load(Ordering::SeqCst);
    let policy_before = runtime.policy_calls.load(Ordering::SeqCst);

    let replayed = service
        .start_app_enhanced("replayidempotent", request)
        .await
        .expect("replay must return stored result");
    assert_eq!(
        serde_json::to_value(&first).unwrap(),
        serde_json::to_value(&replayed).unwrap()
    );
    assert_eq!(
        runtime.create_calls.load(Ordering::SeqCst),
        create_before,
        "replay must not re-create"
    );
    assert_eq!(
        runtime.policy_calls.load(Ordering::SeqCst),
        policy_before,
        "replay must not reapply overrides"
    );
}

#[tokio::test]
async fn enhanced_start_and_restart_deduplicate_complete_policy_intent() {
    for restart in [false, true] {
        let directory = tempfile::tempdir().expect("directory");
        let (service, runtime) = created_app_service(directory.path(), "compositestart").await;
        let request = StartAppRequest {
            request_id: Some("complete-control".into()),
            idle_timeout_seconds: Some(812),
            ..Default::default()
        };
        let first = if restart {
            service
                .restart_app_enhanced("compositestart", request.clone())
                .await
        } else {
            service
                .start_app_enhanced("compositestart", request.clone())
                .await
        }
        .expect("control");
        let second = if restart {
            service
                .restart_app_enhanced("compositestart", request.clone())
                .await
        } else {
            service
                .start_app_enhanced("compositestart", request.clone())
                .await
        }
        .expect("replay");
        assert_eq!(
            serde_json::to_value(&first).unwrap(),
            serde_json::to_value(&second).unwrap()
        );
        assert_eq!(
            runtime.policy_calls.load(Ordering::SeqCst),
            1,
            "replay must not reapply overrides"
        );
        let record = service
            .metadata
            .store
            .get_operation_by_request("compositestart", "complete-control")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            first.operation_id.as_deref(),
            Some(record.operation_id.as_str())
        );
        assert_eq!(record.state, shared_types::UserAppOperationState::Succeeded);
        assert!(
            matches!(record.command, Some(shared_types::UserAppControlCommand::Deploy { restart: value, .. }) if value == restart)
        );
        assert_eq!(record.checkpoint["idle_timeout_seconds"], 812);
        assert_eq!(
            service
                .get_lifecycle("compositestart")
                .await
                .unwrap()
                .runtime_policy
                .idle_timeout_seconds,
            Some(812)
        );
        let changed = StartAppRequest {
            idle_timeout_seconds: Some(913),
            ..request
        };
        let error = if restart {
            service
                .restart_app_enhanced("compositestart", changed)
                .await
        } else {
            service.start_app_enhanced("compositestart", changed).await
        }
        .expect_err("changed intent");
        assert!(matches!(error, AppOperationError::Conflict(_)));
        assert_eq!(runtime.policy_calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn pending_composite_deployment_recovers_original_control_and_completion() {
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "recovercomposite").await;
    let request = StartAppRequest {
        request_id: Some("recovercomplete".into()),
        idle_timeout_seconds: Some(714),
        ..Default::default()
    };
    let previous = service
        .fetch_runtime_status_or_err("recovercomposite")
        .await
        .unwrap();
    let input = shared_types::UserAppExecutionInput::new(serde_json::to_string(&serde_json::json!({
        "version": 1, "request": request, "params": null, "previous": previous, "restart": false,
    })).unwrap());
    let identity = service.get_lifecycle("recovercomposite").await.unwrap();
    use sha2::Digest as _;
    let admission = shared_types::UserAppAdmission {
        metadata: None,
        runtime_policy_on_success: Some(shared_types::UserAppRuntimePolicy {
            recycle_enabled: Some(true),
            idle_timeout_seconds: Some(714),
            wake_on_traffic: Some(true),
        }),
        command: Some(shared_types::UserAppControlCommand::Deploy {
            restart: false,
            input_digest: input.digest(),
            serving_recovery: false,
        }),
        app_id: identity.app_id,
        lifecycle_id: Some(identity.lifecycle_id),
        operation_id: uuid::Uuid::new_v4().to_string(),
        request_id: request.request_id.clone(),
        request_fingerprint: hex::encode(sha2::Sha256::digest(
            shared_types::encode_userapp_intent(&request).unwrap(),
        )),
        kind: shared_types::UserAppOperationKind::StartDeployment,
    };
    let pending = match service
        .metadata
        .store
        .admit_with_input(&admission, Some(&input))
        .await
        .unwrap()
    {
        shared_types::UserAppAdmissionOutcome::Accepted(record) => record,
        _ => panic!("new request"),
    };
    assert!(service.resume_pending_control(&pending).await.unwrap());
    let replay = service
        .start_app_enhanced("recovercomposite", request)
        .await
        .unwrap();
    assert_eq!(
        replay.operation_id.as_deref(),
        Some(pending.operation_id.as_str())
    );
    assert_eq!(replay.runtime.idle_timeout_seconds, Some(714));
    assert_eq!(runtime.policy_calls.load(Ordering::SeqCst), 1);
    assert!(!service.resume_pending_control(&pending).await.unwrap());
}

#[tokio::test]
async fn controlled_start_ignores_historical_saved_database_configuration() {
    let root = tempfile::tempdir().unwrap();
    use shared_types::UserAppRuntimeConfigurationStore as _;
    let runtime = Arc::new(MockRuntime::default());
    let (service, store) =
        crate::test_support::test_service_with_store(root.path(), runtime.clone()).await;
    let code = root.path().join("historicalpassword/code");
    tokio::fs::create_dir_all(&code).await.unwrap();
    tokio::fs::write(code.join("release.lock.toml"), release_lock())
        .await
        .unwrap();
    service
        .create_app(create_request("historicalpassword"))
        .await
        .unwrap();
    let identity = service
        .metadata
        .store
        .ensure_identity("historicalpassword")
        .await
        .unwrap();
    store
        .save_runtime_configuration(
            "historicalpassword",
            shared_types::UserAppOperationScope::Prod,
            &shared_types::SaveRuntimeConfigurationRequest {
                lifecycle_id: identity.lifecycle_id,
                request_id: "oldsave".into(),
                expected_revision: 0,
                pg: StartPgCredential {
                    username: "olduser".into(),
                    password: "oldprivate".into(),
                },
            },
        )
        .await
        .unwrap();
    service.stop_app("historicalpassword").await.unwrap();
    let creates = runtime.create_calls.load(Ordering::SeqCst);
    let deletes = runtime.delete_calls.load(Ordering::SeqCst);
    service
        .start_app_controlled(
            "historicalpassword",
            shared_types::UserAppControlRequest {
                lifecycle_id: None,
                request_id: Some("newstart".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(runtime.create_calls.load(Ordering::SeqCst), creates);
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), deletes);
    assert!(runtime.configuration_commands.lock().unwrap().is_empty());
    service
        .restart_app_controlled(
            "historicalpassword",
            shared_types::UserAppControlRequest {
                lifecycle_id: None,
                request_id: Some("newrestart".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(runtime.create_calls.load(Ordering::SeqCst), creates);
    assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), deletes);
    assert!(runtime.configuration_commands.lock().unwrap().is_empty());
}

#[tokio::test]
async fn admitted_deployment_failure_keeps_identity_and_recovery_fence() {
    restart_image_env();
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(MockRuntime::default());
    runtime.create_fails.store(true, Ordering::SeqCst);
    let service = test_service(root.path(), runtime.clone()).await;
    let request = StartAppRequest {
        request_id: Some("failed-deployment-request".into()),
        env: Some(std::collections::HashMap::from([(
            "APP_FOO".into(),
            "1".into(),
        )])),
        ..Default::default()
    };
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        service.start_app_enhanced("deployment-failure", request.clone()),
    )
    .await
    .expect("bounded deployment rejection")
    .expect_err("runtime creation fails");
    let record = service
        .metadata
        .store
        .get_operation_by_request("deployment-failure", "failed-deployment-request")
        .await
        .unwrap()
        .expect("durable admission exists");
    assert_eq!(error.operation_id(), Some(record.operation_id.as_str()));
    assert_eq!(error.code(), shared_types::ERR_CONTAINER_CREATE_FAILED);
    assert!(
        matches!(error.root_cause(), AppOperationError::Diagnostic(failure)
        if failure.code.as_ref() == shared_types::ERR_CONTAINER_CREATE_FAILED
            && failure.message.contains("mock create_deployment failure")),
        "{error}"
    );
    assert_eq!(record.error_code.as_deref(), Some(error.code()));
    assert_eq!(
        record.state,
        shared_types::UserAppOperationState::RecoveryRequired
    );
    assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
    let next = StartAppRequest {
        request_id: Some("next-deployment-request".into()),
        ..request
    };
    assert!(
        service
            .start_app_enhanced("deployment-failure", next)
            .await
            .is_err(),
        "identity reporting must not release uncertain execution"
    );
    assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
    let current = service
        .get_control_operation("deployment-failure", None)
        .await
        .unwrap()
        .expect("original scope is still occupied");
    assert_eq!(current.operation_id, record.operation_id);
    assert_eq!(
        current.state,
        shared_types::UserAppOperationState::RecoveryRequired
    );
}

// Append to crates/app_manager/src/service/tests.rs in the current pre-fix snapshot.
// Protocol/runtime fixture only; exercises real AppService + persisted lifecycle store.
mod physical_absence_service_counterexamples {
    use crate::app_service_trait::AppServiceTrait;
    use crate::test_support::{MockRuntime, test_service};
    use container_runtime_api::{
        ContainerRuntimeError, ContainerRuntimeResult, DeploymentStatus, UserAppDeploymentRuntime,
        WorkspaceRuntime,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct PhysicalMissingRuntime {
        missing_at_query: bool,
        queries: AtomicUsize,
        captures: AtomicUsize,
        writes: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl WorkspaceRuntime for PhysicalMissingRuntime {}

    #[async_trait::async_trait]
    impl UserAppDeploymentRuntime for PhysicalMissingRuntime {
        async fn get_deployment_status(
            &self,
            app_id: &str,
        ) -> ContainerRuntimeResult<Option<DeploymentStatus>> {
            self.queries.fetch_add(1, Ordering::SeqCst);
            if self.missing_at_query {
                return Err(ContainerRuntimeError::ContainerNotFound(
                    "captured physical workload disappeared".into(),
                ));
            }
            Ok(Some(DeploymentStatus {
                app_id: app_id.into(),
                phase: "Running".into(),
                replicas: 1,
                ready_replicas: 1,
                ..Default::default()
            }))
        }

        async fn capture_app_mutation_target(
            &self,
            context: &shared_types::UserAppExecutionContext,
            _expected_version: Option<&str>,
        ) -> ContainerRuntimeResult<shared_types::UserAppMutationTarget> {
            context
                .validate_identity(&context.app_id)
                .expect("real admitted identity");
            self.captures.fetch_add(1, Ordering::SeqCst);
            Err(ContainerRuntimeError::ContainerNotFound(
                "observed workload disappeared before physical capture".into(),
            ))
        }

        async fn stop_app_target(
            &self,
            _target: &shared_types::UserAppMutationTarget,
            _wake_on_traffic: bool,
        ) -> ContainerRuntimeResult<()> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Err(ContainerRuntimeError::ConfigurationError(
                "A missing physical target must never be stopped".into(),
            ))
        }
    }

    #[tokio::test]
    async fn known_application_runtime_not_found_is_not_application_absence() {
        let directory = tempfile::tempdir().expect("fixture directory");
        let mut service = test_service(directory.path(), Arc::new(MockRuntime::default())).await;
        let runtime = Arc::new(PhysicalMissingRuntime {
            missing_at_query: true,
            queries: AtomicUsize::new(0),
            captures: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
        });
        service.runtime = runtime.clone();
        service
            .metadata
            .record(
                "physicalquery",
                Some("retained application".into()),
                None,
                None,
            )
            .await
            .expect("authoritative application row");
        let before = service
            .metadata
            .store
            .get_application("physicalquery")
            .await
            .expect("read identity")
            .expect("application exists");
        let error = service
            .get_app_for_owner("physicalquery")
            .await
            .expect_err("physical query must propagate");
        assert_eq!(runtime.queries.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.captures.load(Ordering::SeqCst), 0);
        assert_eq!(runtime.writes.load(Ordering::SeqCst), 0);
        let after = service
            .metadata
            .store
            .get_application("physicalquery")
            .await
            .expect("read retained row")
            .expect("row retained");
        assert_eq!(after.lifecycle_id, before.lifecycle_id);
        assert_eq!(after.lifecycle_epoch, before.lifecycle_epoch);
        assert_eq!(after.state, shared_types::UserAppLifecycleState::Active);
        assert_eq!(after.name.as_deref(), Some("retained application"));
        let response = shared_types::AppError::from(error).into_http_result::<()>("en-US");
        assert_eq!(
            response.code,
            shared_types::ERR_CONTAINER_NOT_FOUND,
            "a physical runtime error cannot authorize Java to recreate an existing application"
        );
        assert!(!response.success);
        assert_eq!(
            response
                .error_detail
                .expect("physical diagnostic")
                .reason_code,
            shared_types::ERR_CONTAINER_NOT_FOUND
        );
    }

    #[tokio::test]
    async fn admitted_stop_missing_physical_capture_is_not_application_absence() {
        let directory = tempfile::tempdir().expect("fixture directory");
        let mut service = test_service(directory.path(), Arc::new(MockRuntime::default())).await;
        let runtime = Arc::new(PhysicalMissingRuntime {
            missing_at_query: false,
            queries: AtomicUsize::new(0),
            captures: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
        });
        service.runtime = runtime.clone();
        service
            .metadata
            .record("physicalcapture", None, None, None)
            .await
            .expect("authoritative application row");
        let before = service
            .metadata
            .store
            .get_application("physicalcapture")
            .await
            .expect("read identity")
            .expect("application exists");
        let error = service
            .stop_app_controlled(
                "physicalcapture",
                shared_types::UserAppControlRequest {
                    lifecycle_id: Some(before.lifecycle_id.clone()),
                    request_id: Some("stop-before-physical-disappearance".into()),
                },
            )
            .await
            .expect_err("physical capture must propagate");
        assert_eq!(runtime.queries.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.captures.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.writes.load(Ordering::SeqCst), 0);
        assert!(
            !error.requires_recovery(),
            "capture failed before any physical write"
        );
        let after = service
            .metadata
            .store
            .get_application("physicalcapture")
            .await
            .expect("read retained row")
            .expect("row retained");
        assert_eq!(after.lifecycle_id, before.lifecycle_id);
        assert_eq!(after.lifecycle_epoch, before.lifecycle_epoch);
        assert_eq!(after.state, shared_types::UserAppLifecycleState::Active);
        let response = shared_types::AppError::from(error).into_http_result::<()>("en-US");
        assert_eq!(
            response.code,
            shared_types::ERR_CONTAINER_NOT_FOUND,
            "a physical capture race is not authoritative application absence"
        );
        assert!(!response.success);
        assert_eq!(
            response
                .error_detail
                .expect("physical diagnostic")
                .reason_code,
            shared_types::ERR_CONTAINER_NOT_FOUND
        );
    }

    #[tokio::test]
    async fn missing_authoritative_application_still_has_original_app_not_found_code() {
        let directory = tempfile::tempdir().expect("fixture directory");
        let mut service = test_service(directory.path(), Arc::new(MockRuntime::default())).await;
        let runtime = Arc::new(PhysicalMissingRuntime {
            missing_at_query: true,
            queries: AtomicUsize::new(0),
            captures: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
        });
        service.runtime = runtime.clone();
        let error = service
            .get_app_for_owner("absentapplication")
            .await
            .expect_err("no authoritative identity");
        assert_eq!(runtime.queries.load(Ordering::SeqCst), 0);
        assert_eq!(runtime.captures.load(Ordering::SeqCst), 0);
        assert_eq!(runtime.writes.load(Ordering::SeqCst), 0);
        let response = shared_types::AppError::from(error).into_http_result::<()>("en-US");
        assert_eq!(response.code, shared_types::ERR_APP_NOT_FOUND);
        assert!(!response.success);
    }
}

#[tokio::test]
async fn known_application_empty_runtime_snapshot_is_not_application_absence() {
    use crate::app_service_trait::AppServiceTrait as _;
    for action in ["query", "stop", "restart", "deployment_restart"] {
        let directory = tempfile::tempdir().expect("fixture directory");
        let (service, runtime) = created_app_service(directory.path(), "emptyworkload").await;
        let before = service
            .metadata
            .store
            .get_application("emptyworkload")
            .await
            .unwrap()
            .unwrap();
        runtime.deployments.remove("emptyworkload");
        let creates = runtime.create_calls.load(Ordering::SeqCst);
        let scales = runtime.scale_calls.load(Ordering::SeqCst);
        let request_id = format!("missing-physical-{action}");
        let control = shared_types::UserAppControlRequest {
            lifecycle_id: Some(before.lifecycle_id.clone()),
            request_id: Some(request_id.clone()),
        };
        let error = match action {
            "query" => service
                .get_app_for_owner("emptyworkload")
                .await
                .unwrap_err(),
            "stop" => service
                .stop_app_controlled("emptyworkload", control)
                .await
                .unwrap_err(),
            "restart" => service
                .restart_app_controlled("emptyworkload", control)
                .await
                .unwrap_err(),
            "deployment_restart" => service
                .restart_app_enhanced(
                    "emptyworkload",
                    StartAppRequest {
                        lifecycle_id: Some(before.lifecycle_id.clone()),
                        request_id: Some(request_id.clone()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err(),
            _ => unreachable!(),
        };
        assert_eq!(
            error.code(),
            shared_types::ERR_CONTAINER_NOT_FOUND,
            "{action}: retained authoritative application with no workload must not authorize Java to recreate it: {error}"
        );
        assert!(error.operation_id().is_none(), "no command was admitted");
        let after = service
            .metadata
            .store
            .get_application("emptyworkload")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.lifecycle_id, before.lifecycle_id);
        assert_eq!(after.lifecycle_epoch, before.lifecycle_epoch);
        assert_eq!(after.state, before.state);
        assert!(
            service
                .metadata
                .store
                .get_operation_by_request("emptyworkload", &request_id)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), creates);
        assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), scales);
        let response = shared_types::AppError::from(error).into_http_result::<()>("en-US");
        assert!(!response.success);
        assert_eq!(response.code, shared_types::ERR_CONTAINER_NOT_FOUND);
        assert!(!response.error_detail.unwrap().retryable);
    }
}

mod final_error_contract_tests {
    use super::*;

    #[tokio::test]
    async fn known_application_missing_operation_is_generic_not_found() {
        let directory = tempfile::tempdir().expect("directory");
        let runtime = Arc::new(MockRuntime::default());
        let service = test_service(directory.path(), runtime.clone()).await;
        service
            .metadata
            .record("missingoperation", None, None, None)
            .await
            .unwrap();
        let before = service.get_lifecycle("missingoperation").await.unwrap();
        let error = service
            .get_control_operation("missingoperation", Some("absent-operation"))
            .await
            .expect_err("operation record does not exist");
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 0);
        assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            service.get_lifecycle("missingoperation").await.unwrap(),
            before
        );
        assert!(
            service
                .get_control_operation("missingoperation", None)
                .await
                .unwrap()
                .is_none()
        );
        let response_error = shared_types::AppError::from(error);
        assert_eq!(
            response_error.status_code(),
            axum::http::StatusCode::NOT_FOUND
        );
        let response = response_error.into_http_result::<()>("en-US");
        assert!(!response.success);
        assert_eq!(
            response.code,
            shared_types::ERR_NOT_FOUND,
            "a missing operation must not tell Java that the retained application disappeared"
        );
        assert!(
            response.operation_id.is_none(),
            "an absent record supplies no admitted identity"
        );
    }

    #[tokio::test]
    async fn failed_stop_retry_preserves_persisted_error_code_and_identity() {
        let directory = tempfile::tempdir().expect("directory");
        let (service, runtime) = created_app_service(directory.path(), "failedreplay").await;
        runtime.stop_failure_status.store(409, Ordering::SeqCst);
        let request = shared_types::UserAppControlRequest {
            lifecycle_id: None,
            request_id: Some("failed-stop-original-request".into()),
        };
        let original = service
            .stop_app_controlled("failedreplay", request.clone())
            .await
            .unwrap_err();
        let persisted = service
            .metadata
            .store
            .get_operation_by_request("failedreplay", "failed-stop-original-request")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.state, shared_types::UserAppOperationState::Failed);
        assert_eq!(
            persisted.error_code.as_deref(),
            Some(shared_types::ERR_CONFLICT)
        );
        assert_eq!(
            original.operation_id(),
            Some(persisted.operation_id.as_str())
        );
        assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 1);
        let retry = service
            .stop_app_controlled("failedreplay", request)
            .await
            .unwrap_err();
        assert_eq!(
            runtime.scale_calls.load(Ordering::SeqCst),
            1,
            "retry must not issue another Stop"
        );
        assert_eq!(
            service
                .metadata
                .store
                .get_operation("failedreplay", &persisted.operation_id)
                .await
                .unwrap()
                .unwrap(),
            persisted,
            "querying a terminal result cannot rewrite its receipt"
        );
        assert_eq!(retry.operation_id(), Some(persisted.operation_id.as_str()));
        let response = shared_types::AppError::from(retry).into_http_result::<()>("en-US");
        assert!(!response.success);
        assert_eq!(
            response.operation_id.as_deref(),
            Some(persisted.operation_id.as_str())
        );
        assert_eq!(
            response.code,
            persisted.error_code.clone().unwrap(),
            "replay must retain the stored failure classification"
        );
        assert!(
            response
                .message
                .contains(persisted.error_message.as_deref().unwrap())
        );
        let diagnostic = response.error_detail.expect("persisted failure diagnostic");
        assert_eq!(diagnostic.stage, persisted.step);
        assert!(
            !diagnostic.retryable,
            "retry must query the original terminal result"
        );
    }

    async fn stop_observation_failure_retains_receipt(replay: bool) {
        let directory = tempfile::tempdir().expect("directory");
        let (service, runtime) = created_app_service(directory.path(), "stopobservation").await;
        let before = service.get_lifecycle("stopobservation").await.unwrap();
        let request = shared_types::UserAppControlRequest {
            lifecycle_id: Some(before.lifecycle_id.clone()),
            request_id: Some("acknowledged-stop-request".into()),
        };
        if replay {
            service
                .stop_app_controlled("stopobservation", request.clone())
                .await
                .unwrap();
            runtime.status_fails.store(1, Ordering::SeqCst);
        } else {
            runtime.post_stop_status_fails.store(1, Ordering::SeqCst);
        }
        let error = service
            .stop_app_controlled("stopobservation", request)
            .await
            .unwrap_err();
        let persisted = service
            .metadata
            .store
            .get_operation_by_request("stopobservation", "acknowledged-stop-request")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            persisted.state,
            shared_types::UserAppOperationState::Succeeded,
            "the final read failure must not overwrite the acknowledged Stop result"
        );
        assert_eq!(persisted.step, "completed");
        assert!(persisted.error_code.is_none());
        assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 1);
        let physical = runtime.deployments.get("stopobservation").unwrap();
        assert_eq!(physical.replicas, 0);
        assert_eq!(physical.phase, "Stopped");
        drop(physical);
        assert!(shared_types::AppWakeControl::is_stopped(
            service.activity.as_ref(),
            "stopobservation"
        ));
        let after = service.get_lifecycle("stopobservation").await.unwrap();
        assert_eq!(after.lifecycle_id, before.lifecycle_id);
        assert_eq!(after.lifecycle_epoch, before.lifecycle_epoch);
        assert_eq!(after.active_operations.occupied_scopes().count(), 0);
        assert!(
            !error.requires_recovery(),
            "only the read observation failed after confirmed completion"
        );
        assert_eq!(
            error.operation_id(),
            Some(persisted.operation_id.as_str()),
            "a failed final observation must retain the admitted parent operation"
        );
        let response = shared_types::AppError::from(error).into_http_result::<()>("en-US");
        assert!(!response.success);
        assert_eq!(response.code, shared_types::ERR_RUNTIME_UNAVAILABLE);
        assert_eq!(
            response.operation_id.as_deref(),
            Some(persisted.operation_id.as_str())
        );
    }

    #[tokio::test]
    async fn acknowledged_stop_final_query_failure_retains_parent_identity() {
        stop_observation_failure_retains_receipt(false).await;
    }

    #[tokio::test]
    async fn succeeded_stop_replay_query_failure_retains_parent_identity() {
        stop_observation_failure_retains_receipt(true).await;
    }

    #[tokio::test]
    async fn unsafe_stop_rejection_labels_preserve_activity_and_mutation_fence() {
        for status in [408, 499, 500, 503] {
            let directory = tempfile::tempdir().expect("directory");
            let (mut service, runtime) =
                created_app_service(directory.path(), "unsaferejection").await;
            service.config.access_mode = AppAccessMode::Kubernetes;
            runtime.stop_failure_status.store(status, Ordering::SeqCst);
            runtime.stop_raw_rejection.store(true, Ordering::SeqCst);
            let error = service
                .stop_app_controlled(
                    "unsaferejection",
                    shared_types::UserAppControlRequest {
                        lifecycle_id: None,
                        request_id: Some("unsafe-stop-rejection".into()),
                    },
                )
                .await
                .unwrap_err();
            let record = service
                .metadata
                .store
                .get_operation_by_request("unsaferejection", "unsafe-stop-rejection")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                record.state,
                shared_types::UserAppOperationState::RecoveryRequired
            );
            assert_eq!(record.step, "stopping_runtime");
            assert_eq!(
                record.error_code.as_deref(),
                Some(shared_types::ERR_OPERATION_OUTCOME_UNKNOWN)
            );
            assert_eq!(error.operation_id(), Some(record.operation_id.as_str()));
            assert!(error.requires_recovery());
            assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 1);
            assert!(
                shared_types::AppWakeControl::is_stopped(
                    service.activity.as_ref(),
                    "unsaferejection"
                ),
                "HTTP {status} does not establish that the captured Stop had no effects"
            );
            assert!(
                runtime.lease_held.load(Ordering::SeqCst),
                "unconfirmed physical mutation retains its exact runtime lease"
            );
            assert!(
                service
                    .try_acquire_process_release_lock("unsaferejection")
                    .await
                    .is_err(),
                "no second writer may enter"
            );
            assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 1);
            let response = shared_types::AppError::from(error).into_http_result::<()>("en-US");
            assert!(!response.success);
            assert_eq!(
                response.operation_id.as_deref(),
                Some(record.operation_id.as_str())
            );
            assert_eq!(response.code, shared_types::ERR_OPERATION_OUTCOME_UNKNOWN);
            assert!(!response.error_detail.unwrap().retryable);
        }
    }

    #[tokio::test]
    async fn traffic_wake_missing_workload_is_not_authoritative_application_absence() {
        let directory = tempfile::tempdir().expect("directory");
        let (service, runtime) = created_app_service(directory.path(), "wakephysicalabsence").await;
        let before = service.get_lifecycle("wakephysicalabsence").await.unwrap();
        let creates = runtime.create_calls.load(Ordering::SeqCst);
        let service = Arc::new(service);
        service.attach_activity_coordinator().unwrap();
        service.activity.set_runtime(runtime.clone());
        runtime.deployments.remove("wakephysicalabsence");
        let outcome = shared_types::AppWakeControl::ensure_running(
            service.activity.as_ref(),
            "wakephysicalabsence",
        )
        .await;
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), creates);
        assert_eq!(
            runtime.scale_calls.load(Ordering::SeqCst),
            0,
            "observation cannot start a missing physical workload"
        );
        assert_eq!(
            service.get_lifecycle("wakephysicalabsence").await.unwrap(),
            before
        );
        let shared_types::WakeOutcome::Failed(failure) = outcome else {
            panic!("physical absence must report a failure: {outcome:?}")
        };
        assert_eq!(
            failure.code.as_ref(),
            shared_types::ERR_CONTAINER_NOT_FOUND,
            "the retained application identity must not be reported as absent to Java"
        );
        assert_eq!(
            failure.cause_code.as_ref(),
            shared_types::ERR_CONTAINER_NOT_FOUND
        );
        assert_eq!(failure.stage.as_ref(), "wake_runtime_probe");
        assert!(
            failure.operation_id.is_none(),
            "a read-only cold probe admits no operation"
        );
        assert!(!failure.retryable);
    }

    async fn explicit_pg_readiness_transport_failure_preserves_cause(marker_succeeds: bool) {
        let directory = tempfile::tempdir().expect("directory");
        let (mut service, runtime) =
            created_app_service(directory.path(), "pgreadinesscause").await;
        service.config.access_mode = AppAccessMode::Kubernetes;
        service.config.deploy_budget.absolute_budget_secs = 1;
        let before = service.get_lifecycle("pgreadinesscause").await.unwrap();
        runtime.specs.insert(
            "pgreadinesscause".into(),
            container_runtime_api::ContainerSpecSnapshot {
                env: Some(
                    [(
                        shared_types::APP_DEPLOY_GENERATION_ID.into(),
                        "retained-generation".into(),
                    )]
                    .into(),
                ),
                ..Default::default()
            },
        );
        if marker_succeeds {
            runtime.configuration_replies.lock().unwrap().push_back(
                container_runtime_api::ExecResult {
                    stdout: "administrator".into(),
                    stderr: String::new(),
                    exit_code: 0,
                },
            );
        }
        // Exhausting the scripted response queue produces the runtime's actual
        // typed ConfigurationError, not a normal PostgreSQL nonzero exit code.
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            service.start_app_enhanced(
                "pgreadinesscause",
                StartAppRequest {
                    request_id: Some("pg-readiness-original-request".into()),
                    lifecycle_id: Some(before.lifecycle_id.clone()),
                    pg: Some(StartPgCredential {
                        username: "business".into(),
                        password: "newprivate".into(),
                    }),
                    ..Default::default()
                },
            ),
        )
        .await
        .expect("bounded explicit credential request")
        .unwrap_err();
        let record = service
            .metadata
            .store
            .get_operation_by_request("pgreadinesscause", "pg-readiness-original-request")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(error.operation_id(), Some(record.operation_id.as_str()));
        assert_eq!(
            record.state,
            shared_types::UserAppOperationState::RecoveryRequired,
            "an earlier acknowledged Start still owns this deployment operation"
        );
        assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 1);
        assert!(runtime.lease_held.load(Ordering::SeqCst));
        let commands = runtime.configuration_commands.lock().unwrap().clone();
        assert!(
            !commands
                .iter()
                .any(|command| command.join(" ").contains("BEGIN")
                    || command.join(" ").contains("ALTER ROLE")
                    || command.join(" ").contains("CREATE ROLE")),
            "no credential mutation was issued"
        );
        assert_eq!(
            error.code(),
            shared_types::ERR_RUNTIME_CONFIGURATION,
            "a typed runtime error must not become ordinary database unreadiness or a fabricated unknown write"
        );
        assert_eq!(
            record.error_code.as_deref(),
            Some(shared_types::ERR_RUNTIME_CONFIGURATION)
        );
        assert_eq!(
            commands.len(),
            if marker_succeeds { 2 } else { 1 },
            "typed failure is propagated without retrying it as unreadiness"
        );
        let response = shared_types::AppError::from(error).into_http_result::<()>("en-US");
        assert_eq!(
            response.operation_id.as_deref(),
            Some(record.operation_id.as_str())
        );
        let detail = response
            .error_detail
            .expect("readiness transport diagnostic");
        assert_eq!(detail.reason_code, shared_types::ERR_RUNTIME_CONFIGURATION);
        assert_eq!(detail.stage, "database_readiness");
        assert!(!response.message.contains("newprivate"));
        assert!(!detail.detail.contains("newprivate"));
        assert!(
            !detail.retryable,
            "the admitted parent owns the previous Start write"
        );
        assert_eq!(
            service
                .get_lifecycle("pgreadinesscause")
                .await
                .unwrap()
                .lifecycle_id,
            before.lifecycle_id
        );
        assert!(
            service
                .try_acquire_process_release_lock("pgreadinesscause")
                .await
                .is_err()
        );
        assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn explicit_pg_marker_transport_failure_preserves_typed_cause() {
        explicit_pg_readiness_transport_failure_preserves_cause(false).await;
    }

    #[tokio::test]
    async fn explicit_pg_readiness_transport_failure_preserves_typed_cause() {
        explicit_pg_readiness_transport_failure_preserves_cause(true).await;
    }

    #[tokio::test]
    async fn explicit_pg_normal_readiness_nonzero_still_retries_and_succeeds() {
        let directory = tempfile::tempdir().expect("directory");
        let (mut service, runtime) = created_app_service(directory.path(), "pgreadyretry").await;
        service.config.access_mode = AppAccessMode::Kubernetes;
        service.config.deploy_budget.absolute_budget_secs = 3;
        runtime.specs.insert(
            "pgreadyretry".into(),
            container_runtime_api::ContainerSpecSnapshot {
                env: Some(
                    [(
                        shared_types::APP_DEPLOY_GENERATION_ID.into(),
                        "retained-generation".into(),
                    )]
                    .into(),
                ),
                ..Default::default()
            },
        );
        for (stdout, exit_code) in [
            ("administrator", 0),
            ("", 1),
            ("administrator", 0),
            ("1", 0),
            ("1", 0),
            ("", 0),
            ("1", 0),
            ("1", 0),
        ] {
            runtime.configuration_replies.lock().unwrap().push_back(
                container_runtime_api::ExecResult {
                    stdout: stdout.into(),
                    stderr: String::new(),
                    exit_code,
                },
            );
        }
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            service.start_app_enhanced(
                "pgreadyretry",
                StartAppRequest {
                    request_id: Some("normal-pg-readiness-retry".into()),
                    pg: Some(StartPgCredential {
                        username: "business".into(),
                        password: "newprivate".into(),
                    }),
                    ..Default::default()
                },
            ),
        )
        .await
        .expect("bounded normal readiness retry")
        .unwrap();
        assert_eq!(result.pg_aligned, Some(true));
        let record = service
            .metadata
            .store
            .get_operation_by_request("pgreadyretry", "normal-pg-readiness-retry")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.state, shared_types::UserAppOperationState::Succeeded);
        assert_eq!(
            result.operation_id.as_deref(),
            Some(record.operation_id.as_str())
        );
        let commands = runtime.configuration_commands.lock().unwrap().clone();
        assert_eq!(commands.len(), 8);
        assert_eq!(
            commands
                .iter()
                .filter(|command| command
                    .join(" ")
                    .contains("BEGIN ISOLATION LEVEL READ COMMITTED;"))
                .count(),
            1
        );
        let targets = runtime.configuration_targets.lock().unwrap().clone();
        assert!(
            targets
                .iter()
                .all(|target| target.deployment_generation == "retained-generation")
        );
        assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.management_start_calls.load(Ordering::SeqCst), 0);
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
        assert!(!record.checkpoint.to_string().contains("newprivate"));
    }
}

mod historical_failure_replay_tests {
    use super::*;
    use sha2::Digest as _;

    #[tokio::test]
    async fn historical_failure_code_and_stage_survive_control_replay_and_wake_conversion() {
        for code in ["ERR_VENDOR_HISTORICAL_FAILURE", "LEGACY_RESOURCE_DENIED"] {
            let directory = tempfile::tempdir().expect("directory");
            let (service, runtime) =
                created_app_service(directory.path(), "historicalfailure").await;
            let identity = service.get_lifecycle("historicalfailure").await.unwrap();
            let request = shared_types::UserAppControlRequest {
                lifecycle_id: Some(identity.lifecycle_id.clone()),
                request_id: Some("original-historical-failure".into()),
            };
            let fingerprint = hex::encode(sha2::Sha256::digest(
                shared_types::encode_userapp_intent(&serde_json::json!({
                    "request": &request,
                    "wake_on_traffic": false,
                }))
                .unwrap(),
            ));
            let admitted = OwnedOperation::admit(
                service.metadata.store.clone(),
                shared_types::UserAppAdmission {
                    runtime_policy_on_success: None,
                    command: Some(shared_types::UserAppControlCommand::Stop {
                        wake_on_traffic: false,
                    }),
                    app_id: "historicalfailure".into(),
                    lifecycle_id: Some(identity.lifecycle_id),
                    operation_id: uuid::Uuid::new_v4().to_string(),
                    request_id: request.request_id.clone(),
                    request_fingerprint: fingerprint,
                    kind: shared_types::UserAppOperationKind::Stop,
                    metadata: None,
                },
            )
            .await
            .unwrap();
            let original_id = admitted.execution_context().operation_id;
            admitted
                .reject_without_mutation(&AppOperationError::Diagnostic(
                    shared_types::WakeFailure::new(
                        code.to_owned(),
                        "historical_preflight".to_owned(),
                        "Historical failure with safe details",
                    ),
                ))
                .await
                .unwrap();
            let stored = service
                .metadata
                .store
                .get_operation("historicalfailure", &original_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored.state, shared_types::UserAppOperationState::Failed);
            assert_eq!(stored.error_code.as_deref(), Some(code));
            let error = service
                .stop_app_controlled("historicalfailure", request)
                .await
                .unwrap_err();
            assert_eq!(error.code(), code);
            assert_eq!(error.operation_id(), Some(original_id.as_str()));
            assert_eq!(
                runtime.scale_calls.load(Ordering::SeqCst),
                0,
                "recorded failure replay must not execute Stop"
            );
            assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
            assert_eq!(
                service
                    .metadata
                    .store
                    .get_operation("historicalfailure", &original_id)
                    .await
                    .unwrap()
                    .unwrap(),
                stored
            );
            let wake = error.wake_failure("later_observation");
            assert_eq!(wake.code.as_ref(), code);
            assert_eq!(wake.cause_code.as_ref(), code);
            assert_eq!(wake.stage.as_ref(), stored.step);
            assert!(!wake.retryable);
            let response = wake.into_app_error().into_http_result::<()>("en-US");
            assert!(!response.success);
            assert_eq!(response.code, code);
            assert_eq!(response.operation_id.as_deref(), Some(original_id.as_str()));
            let detail = response.error_detail.unwrap();
            assert_eq!(detail.reason_code, code);
            assert_eq!(detail.stage, stored.step);
            assert!(!detail.retryable);
        }
    }
}

mod activation_final_query_identity_tests {
    use super::*;

    async fn acknowledged_activation_query_failure_keeps_original_receipt(
        restart: bool,
        replay: bool,
    ) {
        // 本组用例的前提是"未配置平台镜像"：配了平台镜像时 start 会走 restart
        // （换镜像必须重启）。env 是进程级的，先跑过的用例可能已设置它，
        // 这里显式清掉，避免结论随执行顺序漂移。
        crate::test_support::clear_runtime_image_env();
        let directory = tempfile::tempdir().expect("directory");
        let (service, runtime) = created_app_service(directory.path(), "activationquery").await;
        let before = service.get_lifecycle("activationquery").await.unwrap();
        let request = shared_types::UserAppControlRequest {
            lifecycle_id: Some(before.lifecycle_id.clone()),
            request_id: Some("activation-final-query-original".into()),
        };
        if replay {
            if restart {
                service
                    .restart_app_controlled("activationquery", request.clone())
                    .await
                    .unwrap();
            } else {
                service
                    .start_app_controlled("activationquery", request.clone())
                    .await
                    .unwrap();
            }
            runtime.status_fails.store(1, Ordering::SeqCst);
        } else {
            // The first post-write read refreshes Pingora (best effort); the
            // second is the public final runtime result. Both are read-only.
            runtime
                .post_activation_status_fails
                .store(2, Ordering::SeqCst);
        }
        let error = if restart {
            service
                .restart_app_controlled("activationquery", request)
                .await
                .unwrap_err()
        } else {
            service
                .start_app_controlled("activationquery", request)
                .await
                .unwrap_err()
        };
        let record = service
            .metadata
            .store
            .get_operation_by_request("activationquery", "activation-final-query-original")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.state, shared_types::UserAppOperationState::Succeeded);
        assert_eq!(record.step, "completed");
        assert!(
            record.error_code.is_none(),
            "observation failure cannot rewrite the successful physical receipt"
        );
        assert_eq!(
            record.kind,
            if restart {
                shared_types::UserAppOperationKind::Restart
            } else {
                shared_types::UserAppOperationKind::Start
            }
        );
        assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            runtime.restart_calls.load(Ordering::SeqCst),
            usize::from(restart)
        );
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
        let physical = runtime.deployments.get("activationquery").unwrap();
        assert_eq!(physical.replicas, 1);
        assert_eq!(physical.phase, "Running");
        drop(physical);
        assert!(!shared_types::AppWakeControl::is_stopped(
            service.activity.as_ref(),
            "activationquery"
        ));
        let after = service.get_lifecycle("activationquery").await.unwrap();
        assert_eq!(after.lifecycle_id, before.lifecycle_id);
        assert_eq!(after.lifecycle_epoch, before.lifecycle_epoch);
        assert_eq!(after.active_operations.occupied_scopes().count(), 0);
        assert!(
            !error.requires_recovery(),
            "only the post-acknowledgement query failed"
        );
        assert_eq!(error.operation_id(), Some(record.operation_id.as_str()));
        let response = shared_types::AppError::from(error).into_http_result::<()>("en-US");
        assert!(!response.success);
        assert_eq!(response.code, shared_types::ERR_RUNTIME_UNAVAILABLE);
        assert_eq!(
            response.operation_id.as_deref(),
            Some(record.operation_id.as_str())
        );
    }

    #[tokio::test]
    async fn acknowledged_start_final_query_failure_keeps_parent_identity() {
        acknowledged_activation_query_failure_keeps_original_receipt(false, false).await;
    }
    #[tokio::test]
    async fn succeeded_start_replay_query_failure_keeps_parent_identity() {
        acknowledged_activation_query_failure_keeps_original_receipt(false, true).await;
    }
    #[tokio::test]
    async fn acknowledged_restart_final_query_failure_keeps_parent_identity() {
        acknowledged_activation_query_failure_keeps_original_receipt(true, false).await;
    }
    #[tokio::test]
    async fn succeeded_restart_replay_query_failure_keeps_parent_identity() {
        acknowledged_activation_query_failure_keeps_original_receipt(true, true).await;
    }
}
#[path = "startup_wake_fence_tests.rs"]
mod startup_wake_fence_tests;

#[path = "tests/traffic_reconstruction_cancellation.rs"]
mod traffic_reconstruction_cancellation;

#[path = "tests/deploy_schema_sync.rs"]
mod deploy_schema_sync;

#[path = "tests/prod_entry_fallthrough.rs"]
mod prod_entry_fallthrough;
#[path = "tests/prod_entry_wake.rs"]
mod prod_entry_wake;

mod retained_traffic_runtime_tests {
    use super::*;
    use shared_types::{AppWakeControl, WakeOutcome};

    async fn admit_prod_compute_stop(
        service: &AppService,
        app_id: &str,
    ) -> shared_types::ComputeControlRecord {
        let app = service.get_lifecycle(app_id).await.unwrap();
        service
            .metadata
            .store
            .admit_compute_control(&shared_types::ComputeControlRequest {
                app_id: app_id.into(),
                lifecycle_id: app.lifecycle_id,
                scope: shared_types::UserAppOperationScope::Prod,
                operation_id: "original-compute-stop".into(),
                request_id: "original-compute-stop".into(),
                request_fingerprint: "a".repeat(64),
                action: shared_types::ComputeControlAction::Stop,
                restart_image_roll: false,
                builder_startup_mode: Default::default(),
            })
            .await
            .unwrap()
    }

    async fn complete_prod_compute_stop(
        service: &AppService,
        runtime: &MockRuntime,
        pending: &shared_types::ComputeControlRecord,
    ) -> shared_types::ComputeControlRecord {
        use container_runtime_api::UserAppDeploymentRuntime as _;
        let identity = shared_types::ComputeExecutorIdentity {
            app_id: pending.app_id.clone(),
            lifecycle_id: pending.lifecycle_id.clone(),
            scope: pending.scope,
            operation_id: pending.operation_id.clone(),
            generation: pending.generation,
            executor_id: "original-stop-executor".into(),
        };
        let store = &service.metadata.store;
        store
            .claim_compute_control(&identity, pending.revision)
            .await
            .unwrap();
        let receipt = shared_types::UserAppOperationLeaseReceipt::Kubernetes {
            service_type: shared_types::ServiceType::Userapp,
            namespace: "test".into(),
            name: "compute-stop-lease".into(),
            uid: "compute-stop-uid".into(),
            resource_version: "1".into(),
            token: "compute-stop-token".into(),
        };
        let mut record = store.bind_compute_lease(&identity, &receipt).await.unwrap();
        let target = runtime
            .capture_app_mutation_target(&record.execution_context().unwrap(), None)
            .await
            .unwrap();
        let checkpoint = serde_json::to_value(&target).unwrap();
        for stage in [
            shared_types::ComputeControlStage::Stopping,
            shared_types::ComputeControlStage::Stopped,
            shared_types::ComputeControlStage::Completed,
        ] {
            if stage == shared_types::ComputeControlStage::Stopped {
                runtime.stop_app_target(&target, true).await.unwrap();
                assert_eq!(
                    runtime
                        .get_deployment_status(&pending.app_id)
                        .await
                        .unwrap()
                        .unwrap()
                        .replicas,
                    0
                );
            }
            record = store
                .advance_compute_control(&shared_types::ComputeControlProgress {
                    identity: identity.clone(),
                    expected_revision: record.revision,
                    state: if stage == shared_types::ComputeControlStage::Completed {
                        shared_types::ComputeControlState::Succeeded
                    } else {
                        shared_types::ComputeControlState::Running
                    },
                    stage,
                    checkpoint: checkpoint.clone(),
                    error_code: None,
                    error_message: None,
                })
                .await
                .unwrap();
        }
        store
            .forget_compute_lease(&identity, &receipt)
            .await
            .unwrap();
        service.activity.mark_stopped(&pending.app_id);
        store
            .get_compute_control(&pending.app_id, &pending.operation_id)
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn ordinary_start_replaces_completed_compute_stop_intent_before_traffic_recreation() {
        let directory = tempfile::tempdir().unwrap();
        let app_id = "stop-start-recreate";
        let (service, runtime) = configured_service(directory.path(), app_id).await;
        let pending = admit_prod_compute_stop(&service, app_id).await;
        let historical_stop = complete_prod_compute_stop(&service, &runtime, &pending).await;
        let store = &service.metadata.store;
        assert!(
            store
                .read_compute_status(app_id, &pending.lifecycle_id, pending.scope)
                .await
                .unwrap()
                .desired_stopped
        );
        let started = service
            .start_app_enhanced(app_id, StartAppRequest::default())
            .await
            .unwrap();
        assert_eq!(started.runtime.phase, "Running");
        let intent = store
            .read_compute_status(app_id, &pending.lifecycle_id, pending.scope)
            .await
            .unwrap();
        assert!(
            !intent.desired_stopped,
            "a successful ordinary Start must supersede the old completed Stop intent"
        );
        assert!(intent.operation.is_none());
        runtime.deployments.remove(app_id);
        runtime.native_params.remove(app_id);
        service
            .set_readiness_reader(Arc::new(MissingReadiness))
            .unwrap();
        let readiness = service
            .get_app_readiness(shared_types::UserappStage::Prod, app_id)
            .await
            .unwrap();
        assert_eq!(
            readiness.container.status,
            shared_types::UserAppContainerStatus::Missing,
            "the historical Stop cannot misreport the later removed Running workload as Stopped"
        );
        let outcome = AppWakeControl::ensure_serving(service.activity.as_ref(), app_id).await;
        assert!(
            matches!(outcome, WakeOutcome::Ready | WakeOutcome::AlreadyRunning),
            "{outcome:?}"
        );
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            store
                .get_compute_control(app_id, &pending.operation_id)
                .await
                .unwrap()
                .unwrap(),
            historical_stop,
            "ordinary Start and traffic recovery preserve the exact historical Stop receipt"
        );
        assert!(
            !store
                .read_compute_status(app_id, &pending.lifecycle_id, pending.scope)
                .await
                .unwrap()
                .desired_stopped
        );
    }

    #[tokio::test]
    async fn ordinary_start_and_serving_do_not_reverse_an_unfinished_compute_stop() {
        let directory = tempfile::tempdir().unwrap();
        let app_id = "stop-not-completed";
        let (service, runtime) = configured_service(directory.path(), app_id).await;
        let pending = admit_prod_compute_stop(&service, app_id).await;
        let creates = runtime.create_calls.load(Ordering::SeqCst);
        assert!(
            service
                .start_app_enhanced(app_id, StartAppRequest::default())
                .await
                .is_err()
        );
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), creates);
        assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
        // Physical disappearance cannot let traffic clear an accepted Stop.
        runtime.deployments.remove(app_id);
        runtime.native_params.remove(app_id);
        let outcome = AppWakeControl::ensure_serving(service.activity.as_ref(), app_id).await;
        assert!(
            !matches!(outcome, WakeOutcome::Ready | WakeOutcome::AlreadyRunning),
            "{outcome:?}"
        );
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), creates);
        assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
        let store = &service.metadata.store;
        let intent = store
            .read_compute_status(app_id, &pending.lifecycle_id, pending.scope)
            .await
            .unwrap();
        assert!(intent.desired_stopped);
        assert_eq!(intent.operation, Some(pending.clone()));
        assert_eq!(
            store
                .get_compute_control(app_id, &pending.operation_id)
                .await
                .unwrap()
                .unwrap(),
            pending
        );
    }

    async fn interrupted_configuration_publication(
        root: &std::path::Path,
        app_id: &str,
        fail_before_create: bool,
    ) -> (
        Arc<AppService>,
        Arc<MockRuntime>,
        shared_types::UserAppOperationRecord,
    ) {
        restart_image_env();
        let runtime = Arc::new(MockRuntime::default());
        runtime
            .create_fails
            .store(fail_before_create, Ordering::SeqCst);
        runtime
            .create_retention_fails
            .store(!fail_before_create, Ordering::SeqCst);
        let mut service = test_service(root, runtime.clone()).await;
        // The fixture uses its identity-bound test lease so live/dead executor
        // observations exercise the same persisted receipt as real recovery.
        service.config.access_mode = AppAccessMode::Kubernetes;
        let error = service
            .start_app_enhanced(app_id, StartAppRequest::default())
            .await
            .unwrap_err();
        let operation = service
            .metadata
            .store
            .get_operation(app_id, error.operation_id().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            operation.state,
            shared_types::UserAppOperationState::RecoveryRequired
        );
        assert_eq!(operation.step, "creating_runtime");
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
        let service = Arc::new(service);
        service.attach_activity_coordinator().unwrap();
        service.activity.set_runtime(runtime.clone());
        (service, runtime, operation)
    }

    #[tokio::test]
    async fn committed_creation_configuration_recovers_original_failure_without_replaying_writes() {
        let directory = tempfile::tempdir().unwrap();
        let app_id = "retention-repair";
        let (service, runtime, original) =
            interrupted_configuration_publication(directory.path(), app_id, false).await;
        assert_eq!(service.get_app(app_id).await.unwrap().phase, "Running");
        assert!(!runtime.retained_params.contains_key(app_id));
        assert!(
            !service.resume_pending_control(&original).await.unwrap(),
            "a still-live executor cannot be reclaimed"
        );
        // Simulate the original control future having exited and the physical
        // test lease being observed as no longer held; its durable receipt stays.
        runtime.lease_held.store(false, Ordering::SeqCst);
        runtime.retained_save_fails.store(true, Ordering::SeqCst);
        assert!(service.resume_pending_control(&original).await.is_err());
        assert_eq!(
            service
                .metadata
                .store
                .get_operation(app_id, &original.operation_id)
                .await
                .unwrap()
                .unwrap(),
            original
        );
        runtime.retained_save_fails.store(false, Ordering::SeqCst);
        assert!(
            service.resume_pending_control(&original).await.unwrap(),
            "the scanner's original-operation entry repairs publication immediately"
        );
        let settled = service
            .metadata
            .store
            .get_operation(app_id, &original.operation_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settled.operation_id, original.operation_id);
        assert_eq!(settled.executor_id, original.executor_id);
        assert_eq!(settled.state, shared_types::UserAppOperationState::Failed);
        assert_eq!(settled.error_code, original.error_code);
        assert!(
            settled
                .error_message
                .as_ref()
                .unwrap()
                .contains(original.error_message.as_ref().unwrap())
        );
        assert_eq!(
            settled.checkpoint["context"],
            original.checkpoint["context"]
        );
        assert_eq!(
            settled.checkpoint["fence_released_evidence"]["kind"],
            "committed_compute_configuration_retained"
        );
        assert!(runtime.retained_params.contains_key(app_id));
        assert!(
            service
                .metadata
                .store
                .get_operation_lease(app_id, &original.operation_id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            service
                .get_lifecycle(app_id)
                .await
                .unwrap()
                .active_operations
                .prod
                .is_none()
        );
        let outcome = AppWakeControl::ensure_serving(service.activity.as_ref(), app_id).await;
        assert!(
            matches!(outcome, WakeOutcome::Ready | WakeOutcome::AlreadyRunning),
            "{outcome:?}"
        );
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
        assert!(runtime.exec_commands.lock().unwrap().is_empty());
        assert!(runtime.configuration_commands.lock().unwrap().is_empty());
        assert_eq!(
            service
                .metadata
                .store
                .get_operation(app_id, &original.operation_id)
                .await
                .unwrap()
                .unwrap(),
            settled
        );
    }

    #[tokio::test]
    async fn creation_recovery_does_not_infer_commit_from_absence_or_a_foreign_running_resource() {
        for absent in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let app_id = "retention-uncertain";
            let (service, runtime, original) =
                interrupted_configuration_publication(directory.path(), app_id, absent).await;
            runtime.lease_held.store(false, Ordering::SeqCst);
            if !absent {
                runtime
                    .native_params
                    .get_mut(app_id)
                    .unwrap()
                    .execution_context
                    .as_mut()
                    .unwrap()
                    .operation_id = "another-operation".into();
            }
            assert!(!service.resume_pending_control(&original).await.unwrap());
            assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
            assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
            assert_eq!(
                service
                    .metadata
                    .store
                    .get_operation(app_id, &original.operation_id)
                    .await
                    .unwrap()
                    .unwrap(),
                original
            );
            assert!(
                service
                    .metadata
                    .store
                    .get_operation_lease(app_id, &original.operation_id)
                    .await
                    .unwrap()
                    .is_some()
            );
            assert!(runtime.exec_commands.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn creation_configuration_recovery_keeps_actual_image_without_comparing_it_to_original_tag()
     {
        for foreign_instance in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let app_id = "retention-image-proof";
            let (service, runtime, original) =
                interrupted_configuration_publication(directory.path(), app_id, false).await;
            let original_ref = runtime
                .native_params
                .get(app_id)
                .unwrap()
                .image_override
                .clone()
                .unwrap();
            assert!(
                !original_ref.starts_with("sha256:"),
                "fixture must exercise a creation reference distinct from inspect.Image"
            );
            let actual_image = format!("sha256:{}", "c".repeat(64));
            runtime
                .native_image_ids
                .insert(app_id.into(), actual_image.clone());
            if foreign_instance {
                let mut native = runtime.native_params.get_mut(app_id).unwrap();
                native.image_override = Some("registry.example/other:tag".into());
                native.execution_context.as_mut().unwrap().operation_id = "other-creation".into();
                *runtime.mutation_uid_override.lock().unwrap() = Some("foreign-physical-id".into());
            }
            runtime.lease_held.store(false, Ordering::SeqCst);
            let recovered = service.resume_pending_control(&original).await.unwrap();
            assert_eq!(recovered, !foreign_instance);
            let observed = service
                .metadata
                .store
                .get_operation(app_id, &original.operation_id)
                .await
                .unwrap()
                .unwrap();
            if foreign_instance {
                assert_eq!(
                    observed, original,
                    "a foreign native operation/UID cannot authorize configuration recovery"
                );
                assert!(!runtime.retained_params.contains_key(app_id));
            } else {
                assert_eq!(
                    runtime
                        .retained_params
                        .get(app_id)
                        .unwrap()
                        .1
                        .image_override
                        .as_deref(),
                    Some(actual_image.as_str())
                );
                assert_eq!(observed.operation_id, original.operation_id);
                assert_eq!(
                    observed.command, original.command,
                    "the admitted original reference/digest is not rewritten to manufacture a match"
                );
                assert_eq!(observed.state, shared_types::UserAppOperationState::Failed);
                assert_eq!(observed.error_code, original.error_code);
                assert!(
                    observed
                        .error_message
                        .as_ref()
                        .unwrap()
                        .contains(original.error_message.as_ref().unwrap())
                );
                assert_eq!(service.get_app(app_id).await.unwrap().phase, "Running");
            }
            assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
            assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
            assert!(runtime.exec_commands.lock().unwrap().is_empty());
            assert!(runtime.configuration_commands.lock().unwrap().is_empty());
        }
    }

    async fn configured_service(
        root: &std::path::Path,
        app_id: &str,
    ) -> (Arc<AppService>, Arc<MockRuntime>) {
        let runtime = Arc::new(MockRuntime::default());
        let service = test_service(root, runtime.clone()).await;
        let mut request = create_request(app_id);
        request.name = "retained-business-name".into();
        request.image = Some("registry.example/app-runtime:original".into());
        request.command = Some(vec!["/usr/local/bin/original-start".into()]);
        request.env = Some(std::collections::HashMap::from([
            ("BUSINESS_SETTING".into(), "original-business-value".into()),
            ("POSTGRES_USER".into(), "original_role".into()),
            (
                "POSTGRES_PASSWORD".into(),
                "private-original-credential".into(),
            ),
        ]));
        request.secrets = Some(std::collections::HashMap::from([(
            "PRIVATE_BUSINESS_TOKEN".into(),
            "private-business-value".into(),
        )]));
        request.recycle_enabled = Some(true);
        request.idle_timeout_seconds = Some(712);
        service.create_app(request).await.unwrap();
        // A later policy edit must win over the configuration captured at create.
        service
            .set_recycle_policy(
                app_id,
                RecyclePolicyRequest {
                    request_id: Some("changed-policy-before-compute-loss".into()),
                    lifecycle_id: None,
                    recycle_enabled: Some(false),
                    idle_timeout_seconds: Some(0),
                    wake_on_traffic: Some(true),
                },
            )
            .await
            .unwrap();
        {
            let mut retained = runtime.retained_params.get_mut(app_id).unwrap();
            let env = retained.1.env.get_or_insert_default();
            // The declaration is one-time input; the serving generation remains
            // the stable identity used by later hot deployments.
            for (key, value) in [
                ("APP_DEPLOY_URL", "http://artifact.invalid/expired.zip"),
                ("APP_RELEASE_ID", "original-release"),
                ("APP_DEPLOY_SHA256", "original-sha"),
                (shared_types::APP_DEPLOY_OPERATION_ID, "original-operation"),
                (
                    shared_types::APP_DEPLOY_GENERATION_ID,
                    "original-generation",
                ),
            ] {
                env.insert(key.into(), value.into());
            }
        }
        let service = Arc::new(service);
        service.attach_activity_coordinator().unwrap();
        service.activity.set_runtime(runtime.clone());
        (service, runtime)
    }

    #[tokio::test]
    async fn startup_configuration_migration_failure_keeps_live_apps_queryable() {
        use container_runtime_api::UserAppDeploymentRuntime as _;
        use sha2::Digest as _;
        let directory = tempfile::tempdir().unwrap();
        let app_ids = ["startup-old-app", "startup-healthy-app"];
        let (service, runtime) = configured_service(directory.path(), app_ids[0]).await;
        service
            .create_app(create_request(app_ids[1]))
            .await
            .unwrap();
        let mut original = Vec::new();
        for app_id in app_ids {
            let snapshot = runtime.retained_params.get(app_id).unwrap();
            let fingerprint = sha2::Sha256::digest(serde_json::to_vec(&snapshot.1).unwrap());
            drop(snapshot);
            original.push((
                service.get_lifecycle(app_id).await.unwrap(),
                runtime.app_runtime_configuration_uid(app_id).await.unwrap(),
                fingerprint,
            ));
        }
        let creates = runtime.create_calls.load(Ordering::SeqCst);
        let scales = runtime.scale_calls.load(Ordering::SeqCst);
        let saves = runtime.retained_save_calls.load(Ordering::SeqCst);
        runtime.retained_save_fails.store(true, Ordering::SeqCst);

        service
            .rebuild_stopped_apps()
            .await
            .expect("per-app configuration migration failure must not prevent controller startup");

        assert_eq!(
            runtime.retained_save_calls.load(Ordering::SeqCst),
            saves + 2,
            "both live applications were observed and their failing migrations remained local"
        );
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), creates);
        assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), scales);
        assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
        for (app_id, (identity, uid, fingerprint)) in app_ids.into_iter().zip(original) {
            assert_eq!(service.get_lifecycle(app_id).await.unwrap(), identity);
            assert_eq!(
                runtime.app_runtime_configuration_uid(app_id).await.unwrap(),
                uid
            );
            assert_eq!(service.get_app(app_id).await.unwrap().phase, "Running");
            let snapshot = runtime.retained_params.get(app_id).unwrap();
            assert_eq!(
                sha2::Sha256::digest(serde_json::to_vec(&snapshot.1).unwrap()),
                fingerprint,
                "a failed startup publication preserves the previous private configuration"
            );
        }
        assert_eq!(runtime.retained_load_calls.load(Ordering::SeqCst), 0);
        assert!(runtime.exec_commands.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn application_traffic_recreates_missing_compute_with_retained_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let app_id = "serving-restoration";
        let (service, runtime) = configured_service(directory.path(), app_id).await;
        let before = service.get_lifecycle(app_id).await.unwrap();
        runtime
            .wake_mutex_use_default_observer
            .store(true, Ordering::SeqCst);
        assert_eq!(
            container_runtime_api::UserAppDeploymentRuntime::observe_app_operation_mutex(
                runtime.as_ref(),
                app_id,
                &before.lifecycle_id,
            )
            .await
            .unwrap(),
            container_runtime_api::AppOperationMutexObservation::Unconfirmed,
            "Docker inherits the unsupported runtime observer, not the mock's Absent result"
        );
        let mutex_reads = runtime.wake_mutex_observation_calls.load(Ordering::SeqCst);
        let original = runtime.create_params_history.get(app_id).unwrap()[0].clone();
        runtime.deployments.remove(app_id);

        let outcome = AppWakeControl::ensure_serving(service.activity.as_ref(), app_id).await;
        assert!(
            matches!(outcome, WakeOutcome::Ready | WakeOutcome::AlreadyRunning),
            "{outcome:?}"
        );
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            runtime.wake_mutex_observation_calls.load(Ordering::SeqCst),
            mutex_reads,
            "Docker reconstruction uses its real file/process guard"
        );
        assert_eq!(runtime.deployments.len(), 1);
        let after = service.get_lifecycle(app_id).await.unwrap();
        assert_eq!(after.lifecycle_id, before.lifecycle_id);
        assert_eq!(after.lifecycle_epoch, before.lifecycle_epoch);
        assert_eq!(after.metadata_revision, before.metadata_revision);
        assert_eq!(after.name, before.name);
        assert_eq!(after.runtime_policy, before.runtime_policy);
        let history = runtime.create_params_history.get(app_id).unwrap();
        let restored = history.last().unwrap();
        assert_eq!(restored.project_id, original.project_id);
        assert_eq!(restored.image_override, original.image_override);
        assert_eq!(restored.command, original.command);
        assert_eq!(restored.ports, original.ports);
        let mut expected_env = original.env.clone().unwrap_or_default();
        expected_env.insert(
            shared_types::APP_DEPLOY_GENERATION_ID.into(),
            "original-generation".into(),
        );
        assert_eq!(restored.env.as_ref(), Some(&expected_env));
        assert_eq!(restored.secrets, original.secrets);
        assert_eq!(restored.recycle_enabled, Some(false));
        assert_eq!(restored.idle_timeout_seconds, Some(0));
        assert_ne!(
            restored.execution_context.as_ref().unwrap().operation_id,
            original.execution_context.as_ref().unwrap().operation_id,
        );
        for key in [
            "APP_DEPLOY_URL",
            "APP_RELEASE_ID",
            "APP_DEPLOY_SHA256",
            shared_types::APP_DEPLOY_OPERATION_ID,
        ] {
            assert!(!restored.env.as_ref().unwrap().contains_key(key));
        }
        drop(history);
        assert!(
            runtime.exec_commands.lock().unwrap().is_empty(),
            "traffic restoration must not re-execute deployment SQL"
        );
        assert!(
            runtime.configuration_commands.lock().unwrap().is_empty(),
            "traffic restoration must not replay a database credential change"
        );
        assert_eq!(
            runtime.scale_calls.load(Ordering::SeqCst),
            0,
            "create starts the new compute; never try to start the deleted UID"
        );
    }

    #[tokio::test]
    async fn application_traffic_restoration_applies_resource_headers() {
        let directory = tempfile::tempdir().unwrap();
        let app_id = "restore-hdrs";
        let (service, runtime) = configured_service(directory.path(), app_id).await;
        runtime
            .wake_mutex_use_default_observer
            .store(true, Ordering::SeqCst);
        let original = runtime.create_params_history.get(app_id).unwrap()[0].clone();
        runtime.deployments.remove(app_id);
        let limits = shared_types::ServiceResourceLimits {
            cpu: Some(4.0),
            memory: Some(8_589_934_592.0),
            storage_size: Some("180Gi".into()),
            ..Default::default()
        };

        let outcome = AppWakeControl::ensure_serving_with_resource_limits(
            service.activity.as_ref(),
            app_id,
            Some(limits),
        )
        .await;
        assert!(
            matches!(outcome, WakeOutcome::Ready | WakeOutcome::AlreadyRunning),
            "{outcome:?}"
        );
        let history = runtime.create_params_history.get(app_id).unwrap();
        let restored = history.last().unwrap();
        assert_ne!(
            restored.execution_context.as_ref().unwrap().operation_id,
            original.execution_context.as_ref().unwrap().operation_id,
        );
        let resources = restored.app_resources.as_ref().expect("resources");
        assert_eq!(resources.cpu.as_deref(), Some("4"));
        assert_eq!(resources.memory.as_deref(), Some("8589934592"));
        assert_eq!(resources.storage.as_deref(), Some("180Gi"));
        assert_eq!(restored.storage_size.as_deref(), Some("180Gi"));
        assert!(restored.storage_expand_only);
        assert!(
            runtime.exec_commands.lock().unwrap().is_empty(),
            "traffic restoration must not re-execute deployment SQL"
        );
    }

    #[tokio::test]
    async fn concurrent_application_traffic_recreates_only_one_missing_compute() {
        let directory = tempfile::tempdir().unwrap();
        let app_id = "serving-concurrent";
        let (service, runtime) = configured_service(directory.path(), app_id).await;
        runtime
            .wake_mutex_use_default_observer
            .store(true, Ordering::SeqCst);
        runtime.deployments.remove(app_id);
        let started = Arc::new(tokio::sync::Barrier::new(2));
        let release = Arc::new(tokio::sync::Barrier::new(2));
        *runtime.create_started.lock().unwrap() = Some(started.clone());
        *runtime.create_release.lock().unwrap() = Some(release.clone());
        let mut callers = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let service = service.clone();
            callers.spawn(async move {
                AppWakeControl::ensure_serving(service.activity.as_ref(), app_id).await
            });
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), started.wait())
            .await
            .unwrap();
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 2);
        assert!(
            !runtime.deployments.contains_key(app_id),
            "creation is still uncommitted"
        );
        release.wait().await;
        while let Some(outcome) =
            tokio::time::timeout(std::time::Duration::from_secs(5), callers.join_next())
                .await
                .unwrap()
        {
            let outcome = outcome.unwrap();
            assert!(
                matches!(outcome, WakeOutcome::Ready | WakeOutcome::AlreadyRunning),
                "{outcome:?}"
            );
        }
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 2);
        assert_eq!(runtime.create_params_history.get(app_id).unwrap().len(), 2);
        assert_eq!(runtime.deployments.len(), 1);
        assert_eq!(
            runtime.wake_mutex_observation_calls.load(Ordering::SeqCst),
            0
        );
    }

    #[tokio::test]
    async fn kubernetes_serving_keeps_unconfirmed_runtime_mutex_closed() {
        let directory = tempfile::tempdir().unwrap();
        let app_id = "serving-unconfirmed";
        let (mut service, runtime) = created_app_service(directory.path(), app_id).await;
        let before = service.get_lifecycle(app_id).await.unwrap();
        service.config.access_mode = AppAccessMode::Kubernetes;
        runtime
            .wake_mutex_use_default_observer
            .store(true, Ordering::SeqCst);
        runtime.deployments.remove(app_id);
        let service = Arc::new(service);

        let error = service
            .wake_app_for_serving(app_id, std::time::Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(error.code(), shared_types::ERR_OPERATION_IN_PROGRESS);
        assert!(error.operation_id().is_none());
        assert_eq!(
            runtime.wake_mutex_observation_calls.load(Ordering::SeqCst),
            1
        );
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
        assert!(!runtime.deployments.contains_key(app_id));
        assert_eq!(service.get_lifecycle(app_id).await.unwrap(), before);
        assert!(
            service
                .get_current_operations(app_id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    struct MissingReadiness;
    #[async_trait::async_trait]
    impl shared_types::UserAppReadinessReader for MissingReadiness {
        async fn observe(
            &self,
            _: &str,
            _: shared_types::UserappStage,
            _: std::time::Duration,
        ) -> Result<shared_types::UserAppReadinessObservation, String> {
            Ok(shared_types::UserAppReadinessObservation::NoCompute {
                state: shared_types::UserAppNoComputeState::Missing,
            })
        }
    }

    #[tokio::test]
    async fn readiness_and_details_do_not_recreate_missing_compute() {
        let directory = tempfile::tempdir().unwrap();
        let app_id = "serving-readonly";
        let (service, runtime) = configured_service(directory.path(), app_id).await;
        service
            .set_readiness_reader(Arc::new(MissingReadiness))
            .unwrap();
        runtime.deployments.remove(app_id);
        let before = service.get_lifecycle(app_id).await.unwrap();
        assert!(service.get_app(app_id).await.is_err());
        let readiness = service
            .get_app_readiness(shared_types::UserappStage::Prod, app_id)
            .await
            .unwrap();
        assert!(!readiness.ready);
        assert_eq!(
            readiness.container.status,
            shared_types::UserAppContainerStatus::Missing
        );
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.retained_load_calls.load(Ordering::SeqCst), 0);
        assert_eq!(service.get_lifecycle(app_id).await.unwrap(), before);
    }

    #[tokio::test]
    async fn missing_or_unreadable_configuration_never_creates_an_empty_runtime() {
        for read_error in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let app_id = "serving-no-snapshot";
            let (service, runtime) = configured_service(directory.path(), app_id).await;
            runtime.deployments.remove(app_id);
            runtime
                .retained_unavailable
                .store(!read_error, Ordering::SeqCst);
            runtime
                .retained_load_fails
                .store(read_error, Ordering::SeqCst);
            let before = service.get_lifecycle(app_id).await.unwrap();
            let outcome = AppWakeControl::ensure_serving(service.activity.as_ref(), app_id).await;
            assert!(matches!(outcome, WakeOutcome::Failed(_)), "{outcome:?}");
            assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
            assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
            assert_eq!(runtime.retained_load_calls.load(Ordering::SeqCst), 1);
            assert_eq!(service.get_lifecycle(app_id).await.unwrap(), before);
        }
    }

    #[tokio::test]
    async fn runtime_query_failure_does_not_authorize_missing_compute_restoration() {
        let directory = tempfile::tempdir().unwrap();
        let app_id = "serving-query-error";
        let (service, runtime) = configured_service(directory.path(), app_id).await;
        runtime.deployments.remove(app_id);
        runtime.status_fails.store(1, Ordering::SeqCst);
        let before = service.get_lifecycle(app_id).await.unwrap();
        let outcome = AppWakeControl::ensure_serving(service.activity.as_ref(), app_id).await;
        assert!(matches!(outcome, WakeOutcome::Failed(_)), "{outcome:?}");
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.retained_load_calls.load(Ordering::SeqCst), 0);
        assert_eq!(service.get_lifecycle(app_id).await.unwrap(), before);
    }

    #[tokio::test]
    async fn deleted_application_does_not_resurrect_from_a_retained_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let app_id = "serving-deleted";
        let (service, runtime) = configured_service(directory.path(), app_id).await;
        service
            .set_dev_cleanup(Arc::new(StubDevCleanup::default()))
            .unwrap();
        service.purge_app(app_id).await.unwrap();
        let deleted = service
            .metadata
            .store
            .get_application(app_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(deleted.state, shared_types::UserAppLifecycleState::Deleted);
        assert!(
            runtime.retained_params.contains_key(app_id),
            "a stale private snapshot alone is not authority to resurrect"
        );
        let outcome = AppWakeControl::ensure_serving(service.activity.as_ref(), app_id).await;
        assert!(matches!(outcome, WakeOutcome::Failed(_)), "{outcome:?}");
        assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
        assert!(!runtime.deployments.contains_key(app_id));
        assert_eq!(
            service
                .metadata
                .store
                .get_application(app_id)
                .await
                .unwrap()
                .unwrap(),
            deleted
        );
    }
}

#[tokio::test]
async fn default_recovery_discovers_identity_only_when_enabled_and_managed_storage_exists() {
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(MockRuntime::default());
    let mut service = test_service(root.path(), runtime.clone()).await;
    service.config.access_mode = AppAccessMode::Kubernetes;
    runtime.retained_storage.insert(
        "legacy51".into(),
        shared_types::UserAppRetainedStorage {
            services: Vec::new(),
            app_id: "legacy51".into(),
            scope: shared_types::UserAppOperationScope::Dev,
            lifecycle_id: None,
            volumes: vec![shared_types::AppResourceIdentity {
                kind: shared_types::AppResourceKind::PersistentVolumeClaim,
                name: "rcoder-app-builder-legacy51-workspace".into(),
                uid: "legacy-pvc".into(),
                resource_version: Some("1".into()),
            }],
        },
    );
    service.config.default_recovery_enabled = false;
    assert!(
        service
            .discover_missing_identity("legacy51")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        service
            .metadata
            .store
            .get_application("legacy51")
            .await
            .unwrap()
            .is_none()
    );
    service.config.default_recovery_enabled = true;
    let restored = service
        .discover_missing_identity("legacy51")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored.app_id, "legacy51");
    assert_eq!(restored.state, shared_types::UserAppLifecycleState::Active);
    assert_eq!(
        service
            .discover_missing_identity("legacy51")
            .await
            .unwrap()
            .unwrap()
            .lifecycle_id,
        restored.lifecycle_id
    );
    assert!(
        service
            .discover_missing_identity("unknown51")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        runtime.create_calls.load(Ordering::SeqCst),
        0,
        "discovery does not create compute"
    );
}

#[tokio::test]
async fn default_recovery_two_replicas_wait_for_one_original_production_creation() {
    use crate::test_support::test_service_with_store;
    use shared_types::UserAppLifecycleStore as _;
    restart_image_env();
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        let first_root = tempfile::tempdir().unwrap();
        let second_root = tempfile::tempdir().unwrap();
        let runtime = Arc::new(MockRuntime::default());
        runtime
            .wake_mutex_observation_enabled
            .store(true, Ordering::SeqCst);
        let (mut first, store) = test_service_with_store(first_root.path(), runtime.clone()).await;
        let mut second = test_service(second_root.path(), runtime.clone()).await;
        first.config.access_mode = AppAccessMode::Kubernetes;
        second.config.access_mode = AppAccessMode::Kubernetes;
        second.metadata.store = store.clone();
        let app = store.ensure_identity("concurrent-recovery").await.unwrap();
        runtime.retained_storage.insert(
            app.app_id.clone(),
            shared_types::UserAppRetainedStorage {
                app_id: app.app_id.clone(),
                scope: shared_types::UserAppOperationScope::Prod,
                lifecycle_id: Some(app.lifecycle_id),
                services: vec![],
                volumes: vec![shared_types::AppResourceIdentity {
                    kind: shared_types::AppResourceKind::PersistentVolumeClaim,
                    name: "original-pvc".into(),
                    uid: "original-volume".into(),
                    resource_version: None,
                }],
            },
        );
        let started = Arc::new(tokio::sync::Barrier::new(2));
        let release = Arc::new(tokio::sync::Barrier::new(2));
        *runtime.create_started.lock().unwrap() = Some(started.clone());
        *runtime.create_release.lock().unwrap() = Some(release.clone());
        let first = Arc::new(first);
        let second = Arc::new(second);
        let worker = tokio::spawn(async move {
            first
                .wake_app_for_serving("concurrent-recovery", std::time::Duration::from_secs(12))
                .await
        });
        started.wait().await;
        let follower = tokio::spawn(async move {
            second
                .wake_app_for_serving("concurrent-recovery", std::time::Duration::from_secs(12))
                .await
        });
        runtime.wake_mutex_wait_entered.notified().await;
        assert!(
            !follower.is_finished(),
            "another replica must wait for the same recovery instead of returning a conflict"
        );
        release.wait().await;
        assert!(matches!(
            worker.await.unwrap().unwrap(),
            shared_types::WakeOutcome::Ready | shared_types::WakeOutcome::AlreadyRunning
        ));
        assert!(matches!(
            follower.await.unwrap().unwrap(),
            shared_types::WakeOutcome::Ready | shared_types::WakeOutcome::AlreadyRunning
        ));
        assert_eq!(
            runtime.create_calls.load(Ordering::SeqCst),
            1,
            "one physical runtime is created"
        );
        assert!(
            store
                .get_application("concurrent-recovery")
                .await
                .unwrap()
                .unwrap()
                .active_operations
                .prod
                .is_none()
        );
    })
    .await
    .unwrap();
}
