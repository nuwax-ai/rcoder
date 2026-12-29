//! prod 日志/文件入口对运行容器的定位：
//! - 已停止 → 回退到普通唤醒：只拉起既有工作负载（不重建），之后直连，不再唤醒；
//! - 启动中（未就绪）→ 等入口端口监听：已监听立即直连，晚监听在唤醒预算内等，
//!   一直不监听返回可重试错误；已就绪的容器不探测入口。
use super::*;
use crate::models::AppStatus;
use crate::test_support::test_service_with_wake_timeout;
use shared_types::UserappStage;
use std::sync::atomic::Ordering;

/// Start 之后才观测得到的实例地址；停止态下不得被当成"容器在跑"。
pub(super) const INSTANCE_IP: &str = "10.0.0.7";

pub(super) fn logs_base() -> String {
    format!("http://{INSTANCE_IP}:{}", shared_types::APP_CLI_ADMIN_PORT)
}

pub(super) fn files_base() -> String {
    format!(
        "http://{INSTANCE_IP}:{}",
        shared_types::AGENT_FILE_SERVER_PORT
    )
}

/// 已创建的应用置为已停止（replicas=0），挂上唤醒需要的协调器与运行时视图。
async fn stopped_prod_service(
    root: &std::path::Path,
    app_id: &str,
) -> (Arc<AppService>, Arc<MockRuntime>) {
    let (service, runtime) = created_app_service(root, app_id).await;
    {
        let mut status = runtime
            .deployments
            .get_mut(app_id)
            .expect("created deployment");
        status.replicas = 0;
        status.ready_replicas = 0;
        status.phase = "Stopped".into();
        status.pod_ip = Some(INSTANCE_IP.into());
    }
    crate::test_support::register_prod_entry_direct(app_id, INSTANCE_IP);
    let service = Arc::new(service);
    service
        .attach_activity_coordinator()
        .expect("attach coordinator");
    service.activity.set_runtime(runtime.clone());
    (service, runtime)
}

async fn assert_stopped(service: &AppService, app_id: &str) {
    let status = service.get_app(app_id).await.expect("read stopped app");
    assert_eq!(status.status, AppStatus::Stopped);
    assert_eq!(status.replicas, 0);
    assert!(
        status.running_instance_ip().is_none(),
        "a stale instance IP must not count as a running container"
    );
}

async fn assert_woken_once(
    service: &AppService,
    runtime: &MockRuntime,
    app_id: &str,
    creates_before: usize,
) {
    let status = service.get_app(app_id).await.expect("read woken app");
    assert_eq!(status.status, AppStatus::Running);
    assert_eq!(status.replicas, 1);
    assert_eq!(
        runtime.scale_calls.load(Ordering::SeqCst),
        1,
        "one ordinary scale-up"
    );
    assert_eq!(
        runtime.create_calls.load(Ordering::SeqCst),
        creates_before,
        "an existing workload is scaled, never recreated"
    );
    assert_eq!(runtime.management_start_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn stopped_prod_logs_base_wakes_the_existing_workload_once() {
    let root = tempfile::tempdir().unwrap();
    let (service, runtime) = stopped_prod_service(root.path(), "stoppedlogs").await;
    let creates = runtime.create_calls.load(Ordering::SeqCst);
    assert_stopped(&service, "stoppedlogs").await;

    let base = service
        .log_api_base(UserappStage::Prod, "stoppedlogs")
        .await
        .expect("a stopped app is woken for log access");
    assert_eq!(base, logs_base());
    assert_woken_once(&service, &runtime, "stoppedlogs", creates).await;

    let base = service
        .log_api_base(UserappStage::Prod, "stoppedlogs")
        .await
        .expect("a running app is located directly");
    assert_eq!(base, logs_base());
    assert_eq!(
        runtime.scale_calls.load(Ordering::SeqCst),
        1,
        "the running app is not woken again"
    );
}

#[tokio::test]
async fn stopped_prod_files_base_wakes_the_existing_workload_once() {
    let root = tempfile::tempdir().unwrap();
    let (service, runtime) = stopped_prod_service(root.path(), "stoppedfiles").await;
    let creates = runtime.create_calls.load(Ordering::SeqCst);
    assert_stopped(&service, "stoppedfiles").await;

    let base = service
        .app_files_base(UserappStage::Prod, "stoppedfiles")
        .await
        .expect("a stopped app is woken for file access");
    assert_eq!(base, files_base());
    assert_woken_once(&service, &runtime, "stoppedfiles", creates).await;

    let base = service
        .app_files_base(UserappStage::Prod, "stoppedfiles")
        .await
        .expect("a running app is located directly");
    assert_eq!(base, files_base());
    assert_eq!(
        runtime.scale_calls.load(Ordering::SeqCst),
        1,
        "the running app is not woken again"
    );
    assert!(
        service.activity.last_accessed_at("stoppedfiles").is_some(),
        "direct file access counts as recent access"
    );
}

const POD_IP: &str = "10.0.0.5";

fn unready_status(app_id: &str) -> DeploymentStatus {
    crate::test_support::register_prod_entry_direct(app_id, POD_IP);
    DeploymentStatus {
        app_id: app_id.into(),
        replicas: 1,
        ready_replicas: 0,
        phase: "Starting".into(),
        pod_ip: Some(POD_IP.into()),
        ..Default::default()
    }
}

fn ready_status(app_id: &str) -> DeploymentStatus {
    DeploymentStatus {
        ready_replicas: 1,
        phase: "Running".into(),
        ..unready_status(app_id)
    }
}

pub(super) fn port(address: &str) -> u16 {
    address
        .rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .expect("port")
}

/// 本机一个此刻没人监听的端口（先占后放）。
pub(super) fn closed_port_address() -> String {
    let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    reservation.local_addr().unwrap().to_string()
}

pub(super) async fn base_of(kind: &str, service: &AppService, app_id: &str) -> AppResult<String> {
    match kind {
        "logs" => service.log_api_base(UserappStage::Prod, app_id).await,
        _ => service.app_files_base(UserappStage::Prod, app_id).await,
    }
}

/// 启动中的容器入口已在监听：立即直连（业务失败的应用也走这条），不唤醒。
#[tokio::test]
async fn unready_pod_with_a_listening_entry_is_located_directly() {
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(MockRuntime::default());
    runtime
        .deployments
        .insert("app1".into(), unready_status("app1"));
    let service = test_service(root.path(), runtime.clone()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let acceptor = tokio::spawn(async move { while listener.accept().await.is_ok() {} });
    crate::lifecycle::set_runtime_entry_probe(Some(address));

    let base = base_of("logs", &service, "app1")
        .await
        .expect("a listening entry is located directly");
    assert_eq!(
        base,
        format!("http://{POD_IP}:{}", shared_types::APP_CLI_ADMIN_PORT)
    );
    let base = base_of("files", &service, "app1")
        .await
        .expect("a listening entry is located directly");
    assert_eq!(
        base,
        format!("http://{POD_IP}:{}", shared_types::AGENT_FILE_SERVER_PORT)
    );
    assert!(
        service.activity.last_accessed_at("app1").is_some(),
        "direct access still counts as recent access"
    );
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
    acceptor.abort();
}

/// 入口晚于容器 Running 才监听：在预算内等它，监听后照常直连，不唤醒。
#[tokio::test]
async fn unready_pod_waits_for_a_late_entry_within_the_wake_budget() {
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(MockRuntime::default());
    runtime
        .deployments
        .insert("app1".into(), unready_status("app1"));
    let (service, _) = test_service_with_wake_timeout(
        root.path(),
        runtime.clone(),
        std::time::Duration::from_secs(5),
    )
    .await;
    let address = closed_port_address();
    let entry_port = port(&address);
    crate::lifecycle::set_runtime_entry_probe(Some(address));
    let delay = std::time::Duration::from_millis(600);
    let late_entry = tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", entry_port))
            .await
            .expect("late entry binds the reserved port");
        while listener.accept().await.is_ok() {}
    });

    let started = std::time::Instant::now();
    let base = base_of("logs", &service, "app1")
        .await
        .expect("the request waits until the entry listens");
    assert_eq!(
        base,
        format!("http://{POD_IP}:{}", shared_types::APP_CLI_ADMIN_PORT)
    );
    assert!(
        started.elapsed() >= delay,
        "the request must not return before the entry listens"
    );
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
    late_entry.abort();
}

/// 入口一直不监听：等满唤醒预算后返回可重试的 ERR_RUNTIME_UNAVAILABLE，
/// 不唤醒、不记最近访问。
#[tokio::test]
async fn unready_pod_with_a_silent_entry_fails_after_the_wake_budget() {
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(MockRuntime::default());
    runtime
        .deployments
        .insert("app1".into(), unready_status("app1"));
    let budget = std::time::Duration::from_millis(600);
    let (service, _) = test_service_with_wake_timeout(root.path(), runtime.clone(), budget).await;
    crate::lifecycle::set_runtime_entry_probe(Some(closed_port_address()));

    for kind in ["logs", "files"] {
        let started = std::time::Instant::now();
        let error = base_of(kind, &service, "app1")
            .await
            .expect_err("an entry that never listens must fail");
        assert_eq!(
            error.code(),
            shared_types::ERR_RUNTIME_UNAVAILABLE,
            "{kind}"
        );
        assert!(
            matches!(
                &error,
                AppOperationError::Diagnostic(detail)
                    if detail.retryable && detail.stage.as_ref() == "runtime_entry"
            ),
            "{kind}: {error}"
        );
        assert!(
            error.message().contains("not accepting connections"),
            "{kind}: {error}"
        );
        assert!(
            started.elapsed() >= budget,
            "{kind}: the wait must last the whole budget"
        );
    }
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
    assert!(service.activity.last_accessed_at("app1").is_none());
}

/// 已就绪的容器入口必然在监听：不探测（探测地址故意指向没人监听的端口）。
#[tokio::test]
async fn ready_pod_skips_the_entry_probe() {
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(MockRuntime::default());
    runtime
        .deployments
        .insert("app1".into(), ready_status("app1"));
    let (service, _) = test_service_with_wake_timeout(
        root.path(),
        runtime.clone(),
        std::time::Duration::from_millis(100),
    )
    .await;
    crate::lifecycle::set_runtime_entry_probe(Some(closed_port_address()));

    for kind in ["logs", "files"] {
        let base = base_of(kind, &service, "app1")
            .await
            .expect("a ready pod is never probed");
        assert!(base.starts_with("http://"), "{kind}: {base}");
    }
}

/// 入口拨号地址：平台入口（file-server 60000、app-cli 管理口 3010）按运行形态解析，其余
/// 端口恒为容器 IP。夹具按 Direct 登记，所以平台入口与非 deploy-host 构建同址。
#[tokio::test]
async fn platform_entries_resolve_by_reach_and_other_ports_dial_the_container_ip() {
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(MockRuntime::default());
    runtime
        .deployments
        .insert("app1".into(), unready_status("app1"));
    let service = test_service(root.path(), runtime).await;
    let info = service.get_app("app1").await.expect("read app");
    let ip = info.running_instance_ip().expect("running instance IP");

    for port in [
        shared_types::APP_CLI_ADMIN_PORT,
        shared_types::AGENT_FILE_SERVER_PORT,
    ] {
        assert_eq!(
            crate::lifecycle::prod_entry_address(&info, ip, port)
                .expect("a platform entry resolves to its container IP"),
            format!("{ip}:{port}"),
            "port {port}"
        );
    }
    let user_port = shared_types::APP_ENTRY_PORT;
    assert_eq!(
        crate::lifecycle::prod_entry_address(&info, ip, user_port)
            .expect("other ports never consult the registry"),
        format!("{ip}:{user_port}")
    );
}

/// deploy-host 形态下平台入口只认 published 注册表：没登记的容器报地址未就绪；
/// 其余端口不查注册表，照常按容器 IP。
#[cfg(feature = "deploy-host")]
#[tokio::test]
async fn deploy_host_platform_entries_require_a_registered_address() {
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(MockRuntime::default());
    runtime.deployments.insert(
        "unregistered".into(),
        DeploymentStatus {
            app_id: "unregistered".into(),
            replicas: 1,
            ready_replicas: 0,
            phase: "Starting".into(),
            pod_ip: Some(POD_IP.into()),
            ..Default::default()
        },
    );
    let service = test_service(root.path(), runtime).await;
    let info = service.get_app("unregistered").await.expect("read app");

    for port in [
        shared_types::AGENT_FILE_SERVER_PORT,
        shared_types::APP_CLI_ADMIN_PORT,
    ] {
        assert!(
            crate::lifecycle::prod_entry_address(&info, POD_IP, port).is_err(),
            "port {port}: an unregistered container has no dialable platform entry"
        );
    }
    let user_port = shared_types::APP_ENTRY_PORT;
    assert_eq!(
        crate::lifecycle::prod_entry_address(&info, POD_IP, user_port)
            .expect("other ports never consult the registry"),
        format!("{POD_IP}:{user_port}")
    );
}

/// deploy-host Published：日志与文件入口拨容器发布到宿主机的端口，不拨容器 IP。
#[cfg(feature = "deploy-host")]
#[tokio::test]
async fn deploy_host_published_entries_dial_the_published_host_port() {
    const APP: &str = "publishedapp";
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(MockRuntime::default());
    runtime.deployments.insert(
        APP.into(),
        DeploymentStatus {
            app_id: APP.into(),
            replicas: 1,
            ready_replicas: 1,
            phase: "Running".into(),
            pod_ip: Some(POD_IP.into()),
            ..Default::default()
        },
    );
    let container = shared_types::app_runtime_container_name(APP);
    shared_types::published::register_port(&container, shared_types::APP_CLI_ADMIN_PORT, 33010);
    shared_types::published::register_port(&container, shared_types::AGENT_FILE_SERVER_PORT, 36000);
    let service = test_service(root.path(), runtime).await;

    let logs = service
        .log_api_base(UserappStage::Prod, APP)
        .await
        .expect("log entry");
    assert_eq!(logs, "http://127.0.0.1:33010");
    let files = service
        .app_files_base(UserappStage::Prod, APP)
        .await
        .expect("file entry");
    assert_eq!(files, "http://127.0.0.1:36000");
}

/// deploy-host 形态下运行容器没登记注册表：日志入口与文件入口一样报可重试的
/// ERR_RUNTIME_UNAVAILABLE（容器在跑，不走唤醒），而不是拨一个不可路由的地址。
#[cfg(feature = "deploy-host")]
#[tokio::test]
async fn deploy_host_unregistered_container_reports_the_entry_unavailable() {
    const APP: &str = "unregisteredentry";
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(MockRuntime::default());
    runtime.deployments.insert(
        APP.into(),
        DeploymentStatus {
            app_id: APP.into(),
            replicas: 1,
            ready_replicas: 1,
            phase: "Running".into(),
            pod_ip: Some(POD_IP.into()),
            ..Default::default()
        },
    );
    let service = test_service(root.path(), runtime.clone()).await;

    for kind in ["logs", "files"] {
        let error = base_of(kind, &service, APP)
            .await
            .expect_err("an unregistered container has no dialable platform entry");
        assert_eq!(
            error.code(),
            shared_types::ERR_RUNTIME_UNAVAILABLE,
            "{kind}: {error}"
        );
        assert!(error.message().contains("not ready"), "{kind}: {error}");
    }
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 0);
}
