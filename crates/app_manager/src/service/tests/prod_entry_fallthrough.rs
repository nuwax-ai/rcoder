//! prod 入口唤醒没等到就绪时改走直连（[`AppService::wake_prod_entry`]）：
//! - 业务启动失败或一直没就绪、容器在跑 → 日志/文件/PG 入口照常提供；
//! - 容器稍晚才拿到实例 IP → 在本次唤醒剩余的预算内等到它；
//! - 容器不在（启动即崩、等待期间被停掉）或入口一直不监听 → 交回唤醒失败。
use super::prod_entry_wake::{INSTANCE_IP, base_of, closed_port_address, files_base, logs_base};
use super::*;
use crate::models::{AppOperationError, AppStatus, ProdEntryWake};
use crate::test_support::{MockRuntime, release_lock, test_service_with_wake_timeout};
use shared_types::UserappStage;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// start 之后业务没起来的方式。
#[derive(Clone, Copy)]
enum StartFault {
    /// 容器在跑，app-cli 状态回复 failed：唤醒很快以启动失败收尾。
    BusinessFails,
    /// 容器在跑，业务一直没就绪：唤醒等到超时。
    BusinessNeverReady,
    /// 启动即崩（phase=Error）：没有可用的运行容器。
    Crashes,
}

/// 已创建的应用逐个置为已停止（replicas=0），挂上唤醒需要的协调器与运行时视图。
async fn faulty_start_service(
    root: &std::path::Path,
    fault: StartFault,
    app_ids: &[&str],
    wake_timeout: Duration,
) -> (Arc<AppService>, Arc<MockRuntime>) {
    let runtime = Arc::new(MockRuntime::default());
    match fault {
        StartFault::BusinessFails | StartFault::BusinessNeverReady => {
            runtime.startup_fails_on_start.store(true, Ordering::SeqCst);
        }
        StartFault::Crashes => runtime.crash_on_start.store(true, Ordering::SeqCst),
    }
    let (service, _) = test_service_with_wake_timeout(root, runtime.clone(), wake_timeout).await;
    for app_id in app_ids {
        let app_id = *app_id;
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
        if matches!(fault, StartFault::BusinessFails) {
            // 唤醒观察经容器内 app-cli 的部署状态识别“业务启动失败”；普通流量唤醒
            // 不持运行时租约。
            runtime
                .configuration_without_lease
                .store(true, Ordering::SeqCst);
            runtime.specs.insert(
                app_id.into(),
                container_runtime_api::ContainerSpecSnapshot {
                    env: Some(std::collections::HashMap::from([(
                        shared_types::APP_DEPLOY_GENERATION_ID.to_string(),
                        format!("gen-{app_id}"),
                    )])),
                    ..Default::default()
                },
            );
            runtime
                .configuration_replies
                .lock()
                .expect("configuration replies")
                .push_back(container_runtime_api::ExecResult {
                    stdout: r#"{"phase":"failed"}"#.into(),
                    stderr: String::new(),
                    exit_code: 0,
                });
        }
    }
    let service = Arc::new(service);
    service
        .attach_activity_coordinator()
        .expect("attach coordinator");
    service.activity.set_runtime(runtime.clone());
    (service, runtime)
}

/// 入口探测指向本机一个在监听的端口。
async fn listening_entry_probe() -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let acceptor = tokio::spawn(async move { while listener.accept().await.is_ok() {} });
    crate::lifecycle::set_runtime_entry_probe(Some(address));
    acceptor
}

async fn wake_failure_of(kind: &str, service: &AppService, app_id: &str) -> AppOperationError {
    let error = base_of(kind, service, app_id)
        .await
        .expect_err("the wake failure must be handed back");
    assert!(
        matches!(&error, AppOperationError::Diagnostic(_)),
        "{kind}: {error}"
    );
    error
}

/// 业务启动失败、容器在跑：唤醒失败后日志、文件、PG 入口照常提供；之后的访问
/// 直接定位，不再唤醒。
#[tokio::test]
async fn a_failed_business_start_keeps_log_file_and_pg_entry_access() {
    let root = tempfile::tempdir().unwrap();
    let (service, runtime) = faulty_start_service(
        root.path(),
        StartFault::BusinessFails,
        &["logsfailed", "filesfailed", "pgfailed"],
        Duration::from_secs(5),
    )
    .await;
    let acceptor = listening_entry_probe().await;

    let base = service
        .log_api_base(UserappStage::Prod, "logsfailed")
        .await
        .expect("a failed business start must not block log access");
    assert_eq!(base, logs_base());
    let status = service.get_app("logsfailed").await.expect("read app");
    assert_eq!(
        (status.replicas, status.ready_replicas),
        (1, 0),
        "the container is up while the business is not ready"
    );
    assert_ne!(status.status, AppStatus::Stopped);

    let base = service
        .app_files_base(UserappStage::Prod, "filesfailed")
        .await
        .expect("a failed business start must not block file access");
    assert_eq!(base, files_base());

    let entry: Arc<dyn crate::AppServiceTrait> = service.clone();
    let woken = entry
        .wake_prod_entry(
            "pgfailed",
            shared_types::AGENT_FILE_SERVER_PORT,
            "PostgreSQL commands",
        )
        .await
        .expect("the PG entry is woken");
    assert_eq!(
        woken,
        ProdEntryWake::Running(files_base()),
        "a failed business start must not block PG commands"
    );
    assert_eq!(
        entry
            .prod_direct_entry("pgfailed", shared_types::AGENT_FILE_SERVER_PORT)
            .await
            .expect("the running container is located directly"),
        Some(files_base()),
        "the direct entry is available after the failed wake"
    );
    assert_eq!(
        runtime.scale_calls.load(Ordering::SeqCst),
        3,
        "each app is woken exactly once"
    );

    let base = service
        .log_api_base(UserappStage::Prod, "logsfailed")
        .await
        .expect("a running container is located directly after the failed wake");
    assert_eq!(base, logs_base());
    assert_eq!(
        runtime.scale_calls.load(Ordering::SeqCst),
        3,
        "the running container is not woken again"
    );
    acceptor.abort();
}

/// 业务一直没就绪、唤醒等到超时：容器在跑，入口同样照常提供。
#[tokio::test]
async fn a_wake_that_times_out_on_a_running_container_still_locates_the_entry() {
    let root = tempfile::tempdir().unwrap();
    let (service, _) = faulty_start_service(
        root.path(),
        StartFault::BusinessNeverReady,
        &["slowlogs", "slowfiles"],
        Duration::from_millis(400),
    )
    .await;
    let acceptor = listening_entry_probe().await;

    assert_eq!(
        base_of("logs", &service, "slowlogs")
            .await
            .expect("a timed-out wake must not block log access"),
        logs_base()
    );
    assert_eq!(
        base_of("files", &service, "slowfiles")
            .await
            .expect("a timed-out wake must not block file access"),
        files_base()
    );
    acceptor.abort();
}

/// 启动即崩（没有可用的运行容器）：日志与文件入口都交回唤醒失败。
#[tokio::test]
async fn a_crashed_start_hands_the_wake_failure_back() {
    let root = tempfile::tempdir().unwrap();
    let (service, _) = faulty_start_service(
        root.path(),
        StartFault::Crashes,
        &["crashlogs", "crashfiles"],
        Duration::from_secs(5),
    )
    .await;
    let acceptor = listening_entry_probe().await;

    for (kind, app_id) in [("logs", "crashlogs"), ("files", "crashfiles")] {
        let error = wake_failure_of(kind, &service, app_id).await;
        assert_eq!(error.code(), shared_types::ERR_BACKEND_ERROR, "{kind}");
        assert!(error.message().contains("failed"), "{kind}: {error}");
    }
    acceptor.abort();
}

/// 容器还没拿到实例 IP（Pod 重建中）：唤醒失败后在剩余预算内等到 IP，再等入口。
#[tokio::test]
async fn an_instance_ip_that_arrives_later_is_located_within_the_remaining_budget() {
    let root = tempfile::tempdir().unwrap();
    let (service, runtime) = faulty_start_service(
        root.path(),
        StartFault::BusinessFails,
        &["lateip"],
        Duration::from_secs(5),
    )
    .await;
    let acceptor = listening_entry_probe().await;
    runtime
        .deployments
        .get_mut("lateip")
        .expect("created deployment")
        .pod_ip = None;
    let assigner = {
        let runtime = runtime.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            runtime
                .deployments
                .get_mut("lateip")
                .expect("created deployment")
                .pod_ip = Some(INSTANCE_IP.into());
        })
    };

    let started = Instant::now();
    let base = base_of("logs", &service, "lateip")
        .await
        .expect("the entry is located once the instance IP arrives");
    assert_eq!(base, logs_base());
    assert!(
        started.elapsed() >= Duration::from_millis(400),
        "the request must wait for the instance IP"
    );
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 1);
    acceptor.abort();
    assigner.abort();
}

/// 等待期间应用被停掉：不再等预算用完，交回唤醒失败。
#[tokio::test]
async fn an_app_stopped_during_the_wait_hands_the_wake_failure_back() {
    let root = tempfile::tempdir().unwrap();
    let budget = Duration::from_secs(5);
    let (service, runtime) = faulty_start_service(
        root.path(),
        StartFault::BusinessFails,
        &["stopmidway"],
        budget,
    )
    .await;
    let acceptor = listening_entry_probe().await;
    runtime
        .deployments
        .get_mut("stopmidway")
        .expect("created deployment")
        .pod_ip = None;
    let stopper = {
        let runtime = runtime.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let mut status = runtime
                .deployments
                .get_mut("stopmidway")
                .expect("created deployment");
            status.replicas = 0;
            status.ready_replicas = 0;
            status.phase = "Stopped".into();
        })
    };

    let started = Instant::now();
    let error = wake_failure_of("logs", &service, "stopmidway").await;
    assert_eq!(error.code(), shared_types::ERR_BACKEND_ERROR);
    assert!(
        started.elapsed() < budget,
        "a stopped app must not consume the remaining budget"
    );
    acceptor.abort();
    stopper.abort();
}

/// 入口一直不监听：等满本次唤醒的预算，交回唤醒失败（不叠加另一段等待）。
#[tokio::test]
async fn an_entry_that_never_listens_hands_the_wake_failure_back_at_the_budget() {
    let root = tempfile::tempdir().unwrap();
    let budget = Duration::from_secs(2);
    let (service, runtime) = faulty_start_service(
        root.path(),
        StartFault::BusinessFails,
        &["silententry"],
        budget,
    )
    .await;
    crate::lifecycle::set_runtime_entry_probe(Some(closed_port_address()));

    let started = Instant::now();
    let error = wake_failure_of("logs", &service, "silententry").await;
    assert_eq!(error.code(), shared_types::ERR_BACKEND_ERROR);
    assert!(
        error.message().contains("Application startup failed"),
        "{error}"
    );
    assert!(
        started.elapsed() >= budget,
        "the remaining budget is spent waiting for the entry"
    );
    assert!(
        started.elapsed() < budget * 3,
        "no second wait is added on top of the wake budget"
    );
    assert_eq!(runtime.scale_calls.load(Ordering::SeqCst), 1);
}
