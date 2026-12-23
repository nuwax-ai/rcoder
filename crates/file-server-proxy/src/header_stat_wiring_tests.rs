use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use http_body_util::{BodyExt, Empty};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::config::{ProxyRole, RoutePolicy};
use crate::header_stat::{Family, FamilyCounters, counters};

const GIT: usize = Family::Git as usize;

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn closed_ports() -> (u16, u16) {
    let port = || {
        std::net::TcpListener::bind("127.0.0.1:0")
            .expect("bind a loopback port")
            .local_addr()
            .expect("bound address")
            .port()
    };
    (port(), port())
}

fn config(role: ProxyRole) -> FileServerProxyConfig {
    let (rust_upstream_port, ts_upstream_port) = closed_ports();
    FileServerProxyConfig {
        listen_host: "127.0.0.1".to_string(),
        listen_port: 0,
        rust_upstream_port,
        ts_upstream_port,
        policy: RoutePolicy::TsFirst,
        auth_token: None,
        public_bind_declared: false,
        coordinated_dev_lifecycle: false,
        computer_domain_requires_rust: true,
        role,
        ..FileServerProxyConfig::default()
    }
}

fn request(
    method: &str,
    path: &str,
    service_type: Option<&str>,
    user_id: Option<&str>,
) -> hyper::Request<Empty<Bytes>> {
    let mut builder = hyper::Request::builder().method(method).uri(path);
    if let Some(value) = service_type {
        builder = builder.header("x-service-type", value);
    }
    if let Some(value) = user_id {
        builder = builder.header("x-user-id", value);
    }
    builder.body(Empty::new()).expect("the request builds")
}

/// 让一条请求真的穿过 60000 入口的分流代理；上游端口没人监听，所以响应是 502，观测在那之前就做完了。
async fn proxy(request: hyper::Request<Empty<Bytes>>, config: FileServerProxyConfig) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let address = listener.local_addr().expect("bound address");
    let upstream =
        hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
            .build_http();
    let shutdown = CancellationToken::new();
    let serve = tokio::spawn(serve(listener, upstream, config, shutdown.clone()));
    let stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect to the proxy");
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
            .await
            .expect("handshake");
    let client = tokio::spawn(connection);
    let response = sender.send_request(request).await.expect("a response");
    let status = response.status().as_u16();
    response.into_body().collect().await.expect("the body");
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), serve)
        .await
        .expect("the proxy stops")
        .expect("the serve task")
        .expect("serve");
    let _client_end = tokio::time::timeout(Duration::from_secs(2), client).await;
    status
}

/// 把本线程的默认 subscriber 换成带捕获的：单线程 runtime 上，代理的任务也在这个线程上跑。
fn capture() -> (tracing::subscriber::DefaultGuard, Capture) {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .with_writer(capture.clone())
        .finish();
    (tracing::subscriber::set_default(subscriber), capture)
}

fn text(capture: &Capture) -> String {
    let bytes = capture
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    String::from_utf8(bytes).expect("log output is UTF-8")
}

#[tokio::test]
async fn a_typed_request_of_the_forward_table_is_counted_and_logged() {
    let (_subscriber, capture) = capture();
    let before = counters()[GIT];
    let status = proxy(
        request(
            "POST",
            "/api/git/commit",
            Some("computer-agent-runner"),
            Some("1001"),
        ),
        config(ProxyRole::MainInstance),
    )
    .await;
    assert_eq!(
        status, 502,
        "the upstream is closed; the observation does not depend on it"
    );
    assert_eq!(
        counters()[GIT],
        FamilyCounters {
            requests: before.requests + 1,
            computer_typed: before.computer_typed + 1,
            with_user_id: before.with_user_id + 1,
            writes: before.writes + 1,
            writes_with_user_id: before.writes_with_user_id + 1,
            to_rust: before.to_rust + 1
        }
    );
    let log = text(&capture);
    let sample = log
        .lines()
        .find(|line| line.contains("x-user-id sample"))
        .unwrap_or_else(|| panic!("no sample line in {log}"));
    for part in [
        "family=\"git\"",
        "service_type=ComputerDomain",
        "x_user_id=true",
        "upstream=\"rust\"",
        "method=\"POST\"",
        "path=\"/api/git/commit\"",
    ] {
        assert!(sample.contains(part), "{part} missing from {sample}");
    }
}

#[tokio::test]
async fn an_untyped_request_of_the_forward_table_is_logged_as_sent_to_ts() {
    let (_subscriber, capture) = capture();
    let before = counters()[GIT];
    let status = proxy(
        request("GET", "/api/git/status", None, None),
        config(ProxyRole::MainInstance),
    )
    .await;
    assert_eq!(status, 502);
    assert_eq!(
        counters()[GIT],
        FamilyCounters {
            requests: before.requests + 1,
            computer_typed: before.computer_typed,
            with_user_id: before.with_user_id,
            writes: before.writes,
            writes_with_user_id: before.writes_with_user_id,
            to_rust: before.to_rust
        }
    );
    let log = text(&capture);
    let sample = log
        .lines()
        .find(|line| line.contains("x-user-id sample"))
        .unwrap_or_else(|| panic!("no sample line in {log}"));
    for part in ["service_type=Absent", "x_user_id=false", "upstream=\"ts\""] {
        assert!(sample.contains(part), "{part} missing from {sample}");
    }
}

#[tokio::test]
async fn other_roles_and_other_paths_are_neither_counted_nor_logged() {
    let before = counters()[GIT];
    let cases = [
        (ProxyRole::ManagedAgent, "/api/git/commit"),
        (ProxyRole::Standalone, "/api/git/commit"),
        (ProxyRole::MainInstance, "/api/project/list"),
        (ProxyRole::MainInstance, "/api/computer/static/7/9/a.png"),
        (ProxyRole::MainInstance, "/api/v1/userapp/12/files"),
    ];
    for (role, path) in cases {
        let (_subscriber, capture) = capture();
        proxy(
            request("POST", path, Some("computer-agent-runner"), Some("1001")),
            config(role),
        )
        .await;
        let log = text(&capture);
        assert!(
            !log.contains("x-user-id"),
            "{role:?} {path} wrote a header-stat line: {log}"
        );
        assert_eq!(counters()[GIT].requests, before.requests, "{role:?} {path}");
    }
}
