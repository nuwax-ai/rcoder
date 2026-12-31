//! Real Pingora requests verify that only authorized application traffic uses
//! the reconstruction capability. Runtime creation itself is tested by AppService.
use super::*;
use shared_types::{RemoteWakeState, WakeFailure, WakeOutcome};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const APP_ID: &str = "serving-recovery";
const APP_PATH: &str = "/api/v1/userapp/proxy/app/prod/user/serving-recovery/";
const TEST_KEY: &str = "isolated-proxy-recovery-key";

#[derive(Clone, Copy)]
enum ProbeMode {
    ColdMissing,
    MissingAfterDispatch,
    MissingAfterConnect,
    ColdUnavailable,
    FreshUnavailable,
    LegacyStopped,
    /// 已停止、业务启动失败的应用：唤醒把容器拉起来，但等不到就绪。
    StoppedFailed,
    /// 工作负载启动中：业务未就绪，容器已在跑。
    Starting,
    /// 启动中，且登记的地址连不上（启动窗口内端口未监听或地址漂移）；入口的
    /// 缓存判定仍认为不需要等待。
    StartingAfterConnect,
}

struct ServingControl {
    mode: ProbeMode,
    service: Arc<PingoraProxyService>,
    backend_port: u16,
    backend_host: String,
    stale_port: Option<u16>,
    serving_calls: AtomicUsize,
    legacy_calls: AtomicUsize,
    serving_probes: AtomicUsize,
    fresh_probes: AtomicUsize,
    serving_resource_limits: std::sync::Mutex<Vec<Option<shared_types::ServiceResourceLimits>>>,
    legacy_resource_limits: std::sync::Mutex<Vec<Option<shared_types::ServiceResourceLimits>>>,
}

impl ServingControl {
    const fn starting(&self) -> bool {
        matches!(
            self.mode,
            ProbeMode::Starting | ProbeMode::StartingAfterConnect
        )
    }
}

#[async_trait::async_trait]
impl shared_types::AppWakeControl for ServingControl {
    fn is_stopped(&self, _: &str) -> bool {
        matches!(
            self.mode,
            ProbeMode::LegacyStopped | ProbeMode::StoppedFailed
        )
    }

    fn wake_timeout(&self) -> Duration {
        Duration::from_secs(3)
    }

    async fn remote_wake_pending_result(&self, _: &str) -> Result<bool, WakeFailure> {
        if self.starting() {
            return Ok(false);
        }
        Err(WakeFailure::new(
            shared_types::ERR_CONTAINER_NOT_FOUND,
            "wake_runtime_probe",
            "missing workload does not authorize tool reconstruction",
        ))
    }

    async fn remote_serving_pending_result(&self, _: &str) -> Result<bool, WakeFailure> {
        self.serving_probes.fetch_add(1, Ordering::SeqCst);
        match self.mode {
            ProbeMode::ColdMissing | ProbeMode::Starting => Ok(true),
            ProbeMode::ColdUnavailable => Err(WakeFailure::new(
                shared_types::ERR_RUNTIME_UNAVAILABLE,
                "wake_runtime_probe",
                "runtime query unavailable",
            )),
            _ => Ok(false),
        }
    }

    async fn remote_wake_state_fresh(&self, _: &str) -> RemoteWakeState {
        self.fresh_probes.fetch_add(1, Ordering::SeqCst);
        if matches!(self.mode, ProbeMode::FreshUnavailable) {
            RemoteWakeState::Unavailable
        } else if self.starting() {
            RemoteWakeState::Starting
        } else if matches!(self.mode, ProbeMode::StoppedFailed) {
            // 唤醒之前确实停着；唤醒之后容器在跑，只是业务没有就绪。
            if self.legacy_calls.load(Ordering::SeqCst) == 0 {
                RemoteWakeState::WakePending
            } else {
                RemoteWakeState::Starting
            }
        } else {
            RemoteWakeState::Missing
        }
    }

    async fn ensure_running(&self, _: &str) -> WakeOutcome {
        self.legacy_calls.fetch_add(1, Ordering::SeqCst);
        if matches!(self.mode, ProbeMode::StoppedFailed) {
            return WakeOutcome::Failed(startup_failed());
        }
        WakeOutcome::AlreadyRunning
    }

    async fn ensure_serving(&self, app_id: &str) -> WakeOutcome {
        self.serving_calls.fetch_add(1, Ordering::SeqCst);
        if matches!(self.mode, ProbeMode::StoppedFailed) {
            return WakeOutcome::Failed(startup_failed());
        }
        if let Some(stale_port) = self.stale_port {
            self.service.remove_app_backend(app_id, stale_port);
        }
        self.service
            .add_app_backend(app_id, self.backend_port, self.backend_host.clone());
        WakeOutcome::Ready
    }

    async fn ensure_running_with_resource_limits(
        &self,
        app_id: &str,
        resource_limits: Option<shared_types::ServiceResourceLimits>,
    ) -> WakeOutcome {
        self.legacy_resource_limits
            .lock()
            .expect("legacy limits lock")
            .push(resource_limits);
        self.ensure_running(app_id).await
    }

    async fn ensure_serving_with_resource_limits(
        &self,
        app_id: &str,
        resource_limits: Option<shared_types::ServiceResourceLimits>,
    ) -> WakeOutcome {
        self.serving_resource_limits
            .lock()
            .expect("serving limits lock")
            .push(resource_limits);
        self.ensure_serving(app_id).await
    }
}

fn startup_failed() -> WakeFailure {
    WakeFailure::new(
        shared_types::ERR_BACKEND_ERROR,
        "wake",
        "Application startup failed",
    )
}

#[derive(Default)]
struct AccessCounter(AtomicUsize);

#[async_trait::async_trait]
impl shared_types::AppAccessTracker for AccessCounter {
    async fn touch(&self, _: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        None
    }
}

struct Harness {
    proxy_port: u16,
    control: Arc<ServingControl>,
    accesses: Arc<AccessCounter>,
    requests: Arc<AtomicUsize>,
    stop: oneshot::Sender<()>,
    proxy: tokio::task::JoinHandle<Result<(), ProxyError>>,
    backend: tokio::task::JoinHandle<()>,
    #[cfg(feature = "deploy-host")]
    registered_hosts: Vec<String>,
}

impl Harness {
    async fn start(mode: ProbeMode) -> Self {
        let backend = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("backend listener");
        let backend_port = backend.local_addr().unwrap().port();
        let requests = Arc::new(AtomicUsize::new(0));
        let received = requests.clone();
        let backend = tokio::spawn(async move {
            let app = axum::Router::new().fallback(move || {
                let received = received.clone();
                async move {
                    received.fetch_add(1, Ordering::SeqCst);
                    "restored"
                }
            });
            axum::serve(backend, app).await.expect("backend serve");
        });
        #[cfg(feature = "deploy-host")]
        let backend_host = {
            let host = format!("serving-backend-{backend_port}");
            shared_types::published::register_port(&host, backend_port, backend_port);
            host
        };
        #[cfg(not(feature = "deploy-host"))]
        let backend_host = "127.0.0.1".to_string();
        let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_port = reservation.local_addr().unwrap().port();
        drop(reservation);
        let mut manager = PingoraServerManager::new(ProxyConfig::with_listen_port(proxy_port))
            .with_api_key_config(Arc::new(ArcSwap::from_pointee(
                shared_types::ApiKeyAuthConfig {
                    enabled: true,
                    api_key: TEST_KEY.to_string(),
                },
            )));
        let service = manager.service();
        service.set_error_pages(Arc::new(crate::error_page::ErrorPageRenderer::new(None)));
        let stale_port = if matches!(
            mode,
            ProbeMode::MissingAfterConnect
                | ProbeMode::FreshUnavailable
                | ProbeMode::StartingAfterConnect
        ) {
            let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = reservation.local_addr().unwrap().port();
            drop(reservation);
            #[cfg(feature = "deploy-host")]
            let stale_host = {
                let host = format!("serving-stale-{port}");
                shared_types::published::register_port(&host, port, port);
                host
            };
            #[cfg(not(feature = "deploy-host"))]
            let stale_host = "127.0.0.1".to_string();
            service.add_app_backend(APP_ID, port, stale_host);
            Some(port)
        } else {
            None
        };
        let control = Arc::new(ServingControl {
            mode,
            service,
            backend_port,
            backend_host: backend_host.clone(),
            stale_port,
            serving_calls: AtomicUsize::new(0),
            legacy_calls: AtomicUsize::new(0),
            serving_probes: AtomicUsize::new(0),
            fresh_probes: AtomicUsize::new(0),
            serving_resource_limits: std::sync::Mutex::new(Vec::new()),
            legacy_resource_limits: std::sync::Mutex::new(Vec::new()),
        });
        let accesses = Arc::new(AccessCounter::default());
        manager = manager
            .with_wake_control(control.clone())
            .with_access_tracker(accesses.clone());
        let (stop, stopped) = oneshot::channel();
        let proxy = tokio::spawn(async move { manager.start(stopped).await });
        let mut listening = false;
        for _ in 0..100 {
            if tokio::net::TcpStream::connect(("127.0.0.1", proxy_port))
                .await
                .is_ok()
            {
                listening = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(listening, "isolated proxy did not listen");
        #[cfg(feature = "deploy-host")]
        let registered_hosts = {
            let mut hosts = vec![backend_host];
            if let Some(port) = stale_port {
                hosts.push(format!("serving-stale-{port}"));
            }
            hosts
        };
        Self {
            proxy_port,
            control,
            accesses,
            requests,
            stop,
            proxy,
            backend,
            #[cfg(feature = "deploy-host")]
            registered_hosts,
        }
    }

    async fn get(&self, path: &str, key: Option<&str>) -> String {
        self.get_with_headers(path, key, &[]).await
    }

    async fn get_with_headers(
        &self,
        path: &str,
        key: Option<&str>,
        extra_headers: &[(&str, &str)],
    ) -> String {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", self.proxy_port))
            .await
            .expect("proxy connect");
        let key = key
            .map(|key| format!("X-Api-Key: {key}\r\n"))
            .unwrap_or_default();
        let extra: String = extra_headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect();
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\n{key}{extra}Accept: application/json\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(6), stream.read_to_end(&mut response))
            .await
            .expect("response deadline")
            .expect("proxy response");
        String::from_utf8(response).unwrap()
    }

    async fn finish(self) {
        self.stop.send(()).unwrap();
        self.proxy.await.unwrap().unwrap();
        self.backend.abort();
        #[cfg(feature = "deploy-host")]
        for host in self.registered_hosts {
            shared_types::published::unregister(&host);
        }
    }
}

#[tokio::test]
async fn authorized_prod_app_restores_cold_or_disappeared_workload() {
    for mode in [
        ProbeMode::ColdMissing,
        ProbeMode::MissingAfterDispatch,
        ProbeMode::MissingAfterConnect,
    ] {
        let harness = Harness::start(mode).await;
        let response = harness.get(APP_PATH, Some(TEST_KEY)).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with("restored"), "{response}");
        assert_eq!(harness.control.serving_calls.load(Ordering::SeqCst), 1);
        assert_eq!(harness.control.legacy_calls.load(Ordering::SeqCst), 0);
        assert_eq!(harness.requests.load(Ordering::SeqCst), 1);
        if !matches!(mode, ProbeMode::ColdMissing) {
            assert_eq!(harness.control.fresh_probes.load(Ordering::SeqCst), 1);
        }
        harness.finish().await;
    }
}

#[tokio::test]
async fn prod_proxy_wake_forwards_resource_headers_to_serving_wake() {
    let harness = Harness::start(ProbeMode::ColdMissing).await;
    let response = harness
        .get_with_headers(
            APP_PATH,
            Some(TEST_KEY),
            &[
                ("x-resource-cpu", "4"),
                ("x-resource-memory", "8589934592"),
                ("x-resource-storage", "150Gi"),
                ("x-resource-swap", "17179869184"),
            ],
        )
        .await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    {
        let captured = harness
            .control
            .serving_resource_limits
            .lock()
            .expect("limits lock");
        assert_eq!(captured.len(), 1);
        let limits = captured[0].as_ref().expect("resource limits captured");
        assert_eq!(limits.cpu, Some(4.0));
        assert_eq!(limits.memory, Some(8_589_934_592.0));
        assert_eq!(limits.storage_size.as_deref(), Some("150Gi"));
        assert_eq!(limits.swap, Some(17_179_869_184.0));
    }
    harness.finish().await;
}

#[tokio::test]
async fn tool_proxy_wake_forwards_resource_headers_to_existing_wake() {
    let harness = Harness::start(ProbeMode::LegacyStopped).await;
    let response = harness
        .get_with_headers(
            "/api/v1/userapp/proxy/ttyd/prod/user/serving-recovery/",
            Some(TEST_KEY),
            &[("x-resource-cpu", "2"), ("x-resource-memory", "6442450944")],
        )
        .await;
    assert!(!response.starts_with("HTTP/1.1 200"), "{response}");
    assert_eq!(harness.control.legacy_calls.load(Ordering::SeqCst), 1);
    {
        let captured = harness
            .control
            .legacy_resource_limits
            .lock()
            .expect("limits lock");
        assert_eq!(captured.len(), 1);
        let limits = captured[0].as_ref().expect("resource limits captured");
        assert_eq!(limits.cpu, Some(2.0));
        assert_eq!(limits.memory, Some(6_442_450_944.0));
    }
    harness.finish().await;
}

#[tokio::test]
async fn invalid_proxy_resource_headers_fail_before_wake() {
    let harness = Harness::start(ProbeMode::ColdMissing).await;
    let response = harness
        .get_with_headers(APP_PATH, Some(TEST_KEY), &[("x-resource-cpu", "999")])
        .await;
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    assert_eq!(harness.control.serving_probes.load(Ordering::SeqCst), 0);
    assert_eq!(harness.control.serving_calls.load(Ordering::SeqCst), 0);
    assert_eq!(harness.control.legacy_calls.load(Ordering::SeqCst), 0);
    harness.finish().await;
}

#[tokio::test]
async fn missing_or_invalid_key_cannot_touch_probe_or_restore_prod() {
    let harness = Harness::start(ProbeMode::ColdMissing).await;
    for key in [None, Some("incorrect-key")] {
        let response = harness.get(APP_PATH, key).await;
        assert!(response.starts_with("HTTP/1.1 401"), "{response}");
    }
    assert_eq!(harness.accesses.0.load(Ordering::SeqCst), 0);
    assert_eq!(harness.control.serving_probes.load(Ordering::SeqCst), 0);
    assert_eq!(harness.control.serving_calls.load(Ordering::SeqCst), 0);
    assert_eq!(harness.control.legacy_calls.load(Ordering::SeqCst), 0);
    assert_eq!(harness.requests.load(Ordering::SeqCst), 0);
    harness.finish().await;
}

#[tokio::test]
async fn tool_and_observation_routes_do_not_authorize_missing_reconstruction() {
    let harness = Harness::start(ProbeMode::ColdMissing).await;
    for path in [
        "/api/v1/userapp/proxy/ttyd/prod/user/serving-recovery/",
        "/api/v1/userapp/proxy/dbx/prod/user/serving-recovery/",
        "/api/v1/userapp/serving-recovery/prod/readiness",
    ] {
        let response = harness.get(path, Some(TEST_KEY)).await;
        assert!(response.starts_with("HTTP/1.1 404"), "{path}: {response}");
    }
    assert_eq!(harness.accesses.0.load(Ordering::SeqCst), 0);
    assert_eq!(harness.control.serving_probes.load(Ordering::SeqCst), 0);
    assert_eq!(harness.control.serving_calls.load(Ordering::SeqCst), 0);
    assert_eq!(harness.control.legacy_calls.load(Ordering::SeqCst), 0);
    harness.finish().await;
}

#[tokio::test]
async fn stopped_tools_keep_the_existing_workload_wake_capability() {
    let harness = Harness::start(ProbeMode::LegacyStopped).await;
    let response = harness
        .get(
            "/api/v1/userapp/proxy/ttyd/prod/user/serving-recovery/",
            Some(TEST_KEY),
        )
        .await;
    assert!(!response.starts_with("HTTP/1.1 200"), "{response}");
    assert_eq!(harness.control.legacy_calls.load(Ordering::SeqCst), 1);
    assert_eq!(harness.control.serving_calls.load(Ordering::SeqCst), 0);
    harness.finish().await;
}

#[tokio::test]
async fn runtime_probe_failures_never_authorize_reconstruction() {
    for mode in [ProbeMode::ColdUnavailable, ProbeMode::FreshUnavailable] {
        let harness = Harness::start(mode).await;
        let response = harness.get(APP_PATH, Some(TEST_KEY)).await;
        assert!(!response.starts_with("HTTP/1.1 200"), "{response}");
        assert_eq!(harness.control.serving_calls.load(Ordering::SeqCst), 0);
        assert_eq!(harness.control.legacy_calls.load(Ordering::SeqCst), 0);
        assert_eq!(harness.requests.load(Ordering::SeqCst), 0);
        harness.finish().await;
    }
}

/// 工作负载启动中（业务未就绪、容器已在跑）：工具族不再被入口判成需要拉起，
/// 不唤醒、不等应用就绪；只有应用业务流量等应用就绪。本夹具没有运行容器地址
/// 查找，工具族请求止于上游定位（503），是否唤醒以计数为准。
#[tokio::test]
async fn starting_workload_never_wakes_for_tools_and_waits_for_app_traffic() {
    let harness = Harness::start(ProbeMode::Starting).await;
    for path in [
        "/api/v1/userapp/proxy/ttyd/prod/user/serving-recovery/",
        "/api/v1/userapp/proxy/dbx/prod/user/serving-recovery/",
    ] {
        let response = harness.get(path, Some(TEST_KEY)).await;
        assert!(response.starts_with("HTTP/1.1 503"), "{path}: {response}");
    }
    assert_eq!(
        harness.control.legacy_calls.load(Ordering::SeqCst),
        0,
        "a starting workload must not be woken for tool routes"
    );
    assert_eq!(harness.control.serving_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        harness.accesses.0.load(Ordering::SeqCst),
        0,
        "tool routes never count as business activity"
    );

    let response = harness.get(APP_PATH, Some(TEST_KEY)).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("restored"), "{response}");
    assert_eq!(harness.control.serving_calls.load(Ordering::SeqCst), 1);
    assert_eq!(harness.control.legacy_calls.load(Ordering::SeqCst), 0);
    harness.finish().await;
}

/// 已停止、业务启动失败的应用：工具族请求唤醒失败后不报错、改走直连。本夹具
/// 没有运行容器地址查找，请求止于上游定位，但按原唤醒失败收尾（与不改走直连
/// 同一响应）；之后的工具族请求按集群真实状态直连、不再唤醒。应用业务流量仍以
/// 唤醒失败结束，工具族访问不计业务活跃。
#[tokio::test]
async fn stopped_failed_app_keeps_tool_access_after_the_failed_wake() {
    let harness = Harness::start(ProbeMode::StoppedFailed).await;
    let response = harness
        .get(
            "/api/v1/userapp/proxy/ttyd/prod/user/serving-recovery/",
            Some(TEST_KEY),
        )
        .await;
    assert!(response.starts_with("HTTP/1.1 500"), "{response}");
    assert_eq!(harness.control.legacy_calls.load(Ordering::SeqCst), 1);

    let response = harness
        .get(
            "/api/v1/userapp/proxy/dbx/prod/user/serving-recovery/",
            Some(TEST_KEY),
        )
        .await;
    assert!(response.starts_with("HTTP/1.1 503"), "{response}");
    assert_eq!(
        harness.control.legacy_calls.load(Ordering::SeqCst),
        1,
        "a running container must not be woken again"
    );
    assert_eq!(harness.control.serving_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        harness.accesses.0.load(Ordering::SeqCst),
        0,
        "tool routes never count as business activity"
    );

    let response = harness.get(APP_PATH, Some(TEST_KEY)).await;
    assert!(response.starts_with("HTTP/1.1 500"), "{response}");
    assert_eq!(harness.control.serving_calls.load(Ordering::SeqCst), 1);
    assert_eq!(harness.control.legacy_calls.load(Ordering::SeqCst), 1);
    harness.finish().await;
}

/// 入口缓存判定认为不需要等待、实际连接却被拒：恢复按集群真实状态决策，
/// 启动中的应用流量等到就绪后重试成功，且只走业务流量的唤醒。
#[tokio::test]
async fn connect_recovery_waits_for_a_starting_app_until_it_is_ready() {
    let harness = Harness::start(ProbeMode::StartingAfterConnect).await;
    let response = harness.get(APP_PATH, Some(TEST_KEY)).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("restored"), "{response}");
    assert_eq!(harness.control.fresh_probes.load(Ordering::SeqCst), 1);
    assert_eq!(harness.control.serving_calls.load(Ordering::SeqCst), 1);
    assert_eq!(harness.control.legacy_calls.load(Ordering::SeqCst), 0);
    harness.finish().await;
}
