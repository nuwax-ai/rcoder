#![cfg(feature = "embed-file-server")]

use axum::{
    http::HeaderMap,
    response::IntoResponse,
    routing::{any, post},
};
use file_server_proxy::{FileServerProxyConfig, RoutePolicy};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ProbeObservation {
    probe: Vec<String>,
    cookie: Vec<String>,
    token: Vec<String>,
    hop: Vec<String>,
    authorization: Vec<String>,
    proxy_authorization: Vec<String>,
}

async fn probe(headers: HeaderMap) -> impl IntoResponse {
    let values = |name: &str| {
        headers
            .get_all(name)
            .iter()
            .map(|value| value.to_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let mut response = axum::Json(ProbeObservation {
        probe: values("x-probe"),
        cookie: values("cookie"),
        token: values("x-proxy-token"),
        hop: values("x-local-hop"),
        authorization: values("authorization"),
        proxy_authorization: values("proxy-authorization"),
    })
    .into_response();
    response
        .headers_mut()
        .insert("connection", "x-response-hop".parse().unwrap());
    response
        .headers_mut()
        .insert("x-response-hop", "private".parse().unwrap());
    response
        .headers_mut()
        .insert("x-proxy-token", "private".parse().unwrap());
    response
        .headers_mut()
        .insert("proxy-authenticate", "Basic realm=proxy".parse().unwrap());
    response.headers_mut().insert(
        "proxy-authentication-info",
        "nextnonce=private".parse().unwrap(),
    );
    response
        .headers_mut()
        .insert("www-authenticate", "Bearer realm=business".parse().unwrap());
    response
        .headers_mut()
        .append("set-cookie", "first=1".parse().unwrap());
    response
        .headers_mut()
        .append("set-cookie", "second=2".parse().unwrap());
    response
}

async fn request(address: &str) -> (String, ProbeObservation) {
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream.write_all(b"GET /api/git/status HTTP/1.1\r\nHost: localhost\r\nConnection: close, x-local-hop\r\nX-Proxy-Token: test-private-token\r\nX-Local-Hop: private\r\nX-Probe: first\r\nX-Probe: second\r\nCookie: a=1\r\nCookie: b=2\r\nAuthorization: Bearer business-canary\r\nProxy-Authorization: Basic proxy-canary\r\n\r\n").await.unwrap();
    let mut bytes = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        stream.read_to_end(&mut bytes),
    )
    .await
    .unwrap()
    .unwrap();
    let text = String::from_utf8(bytes).unwrap();
    let (headers, body) = text.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    (headers.to_owned(), serde_json::from_str(body).unwrap())
}

#[tokio::test]
async fn embed_and_forward_preserve_duplicate_headers_without_hop_credentials() {
    let host_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let captured_hits = host_hits.clone();
    let router = axum::Router::new()
        .route("/api/git/status", any(probe))
        .route(
            "/api/system/file-server/stop",
            post(move || {
                let hits = captured_hits.clone();
                async move {
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    "host-management"
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_port = listener.local_addr().unwrap().port();
    let upstream_router = router.clone();
    let upstream =
        tokio::spawn(async move { axum::serve(listener, upstream_router).await.unwrap() });
    file_server_proxy::init(FileServerProxyConfig {
        listen_host: "127.0.0.1".into(),
        listen_port: 0,
        rust_upstream_port: upstream_port,
        ts_upstream_port: upstream_port,
        policy: RoutePolicy::AllRust,
        auth_token: Some("test-private-token".into()),
        public_bind_declared: false,
        coordinated_dev_lifecycle: false,
        computer_domain_requires_rust: true,
        role: file_server_proxy::ProxyRole::MainInstance,
        upstream_response_timeout_secs: file_server_proxy::DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_SECS,
        response_body_idle_secs: file_server_proxy::DEFAULT_RESPONSE_BODY_IDLE_SECS,
    });
    let address = file_server_proxy::try_start().await.unwrap();
    let upstream_address = format!("127.0.0.1:{upstream_port}");
    assert_eq!(
        request_status(&upstream_address, "POST", "/api/system/file-server/stop").await,
        200
    );
    assert_eq!(
        request_status(&upstream_address, "POST", "/api/git/status").await,
        200
    );
    for embed in [true, false] {
        if embed {
            file_server_proxy::set_in_process_router(router.clone());
        } else {
            file_server_proxy::clear_in_process_router();
        }
        let (headers, body) = request(&address).await;
        assert_eq!(body.probe, ["first", "second"], "embed={embed}");
        assert_eq!(body.cookie, ["a=1", "b=2"], "embed={embed}");
        assert!(body.token.is_empty());
        assert!(body.hop.is_empty());
        assert!(body.proxy_authorization.is_empty());
        assert_eq!(body.authorization, ["Bearer business-canary"]);
        assert!(!headers.to_ascii_lowercase().contains("x-proxy-token:"));
        assert!(!headers.to_ascii_lowercase().contains("x-response-hop:"));
        assert!(!headers.to_ascii_lowercase().contains("proxy-authenticate:"));
        assert!(
            !headers
                .to_ascii_lowercase()
                .contains("proxy-authentication-info:")
        );
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("www-authenticate: bearer realm=business")
        );
        assert!(headers.to_ascii_lowercase().contains("set-cookie: first=1"));
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("set-cookie: second=2")
        );
        assert_eq!(
            request_status(&address, "POST", "/api/system/file-server/stop").await,
            404
        );
        assert_eq!(
            host_hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "denied management must not reach upstream, embed={embed}"
        );
        assert_eq!(
            request_status(&address, "POST", "/api/git/status").await,
            404,
            "extra upstream methods must not widen the public contract"
        );
    }
    file_server_proxy::stop().await.unwrap();
    upstream.abort();
}

/// 上游接受连接后永不应答：代理必须按**配置的** `upstream_response_timeout_secs`
/// 收尾（502），而不是挂到默认的 300 秒——容器形态靠它覆盖 execute-command /
/// install-project 这类 handler 自身允许跑数百秒的接口。
#[tokio::test]
async fn a_configured_upstream_timeout_ends_a_hanging_upstream_with_502() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_port = listener.local_addr().unwrap().port();
    let hanging = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            // 把连接攥住，永不应答
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                drop(socket);
            });
        }
    });
    file_server_proxy::init(FileServerProxyConfig {
        listen_host: "127.0.0.1".into(),
        listen_port: 0,
        rust_upstream_port: upstream_port,
        ts_upstream_port: upstream_port,
        policy: RoutePolicy::AllRust,
        upstream_response_timeout_secs: 1,
        ..FileServerProxyConfig::default()
    });
    let address = file_server_proxy::try_start().await.unwrap();
    let started = std::time::Instant::now();
    assert_eq!(
        request_status(&address, "GET", "/api/git/status").await,
        502
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "必须按配置的 1 秒超时收尾，实际 {:?}",
        started.elapsed()
    );
    file_server_proxy::stop().await.unwrap();
    hanging.abort();
}

/// 上游发了响应头就卡住：响应体必须按**配置的** `response_body_idle_secs` 结束，
/// 而不是挂住——否则客户端会一直等一个永不完结的 body。
#[tokio::test]
async fn a_configured_idle_budget_ends_a_stalled_body() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_port = listener.local_addr().unwrap().port();
    let stalling = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                // 只读请求头，然后发半个 body 卡住
                let mut buf = [0u8; 1024];
                drop(socket.read(&mut buf).await);
                drop(
                    socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabc",
                        )
                        .await,
                );
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            });
        }
    });
    file_server_proxy::init(FileServerProxyConfig {
        listen_host: "127.0.0.1".into(),
        listen_port: 0,
        rust_upstream_port: upstream_port,
        ts_upstream_port: upstream_port,
        policy: RoutePolicy::AllRust,
        response_body_idle_secs: 1,
        ..FileServerProxyConfig::default()
    });
    let address = file_server_proxy::try_start().await.unwrap();
    let mut stream = tokio::net::TcpStream::connect(&address).await.unwrap();
    stream
        .write_all(b"GET /api/git/status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let mut bytes = Vec::new();
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        stream.read_to_end(&mut bytes),
    )
    .await;
    assert!(read.is_ok(), " stalled body 必须在预算内收尾");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "必须按配置的 1 秒空闲预算收尾，实际 {:?}",
        started.elapsed()
    );
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    assert!(text.ends_with("abc"), "已到达的字节要交付: {text}");
    file_server_proxy::stop().await.unwrap();
    stalling.abort();
}

/// 进程内直连（embed 形态）同样受配置的超时约束：router 里的 handler 挂住时按
/// `upstream_response_timeout_secs` 以 502 收尾。下界断言不可省——上游端口无人听时
/// 连接被拒也会立刻给出 502，只有"等满了配置的 1 秒"才证明超时真的生效。
#[tokio::test]
async fn a_configured_upstream_timeout_also_ends_a_hanging_embedded_handler() {
    let router = axum::Router::new().route(
        "/api/git/status",
        axum::routing::get(|| async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            "never"
        }),
    );
    file_server_proxy::set_in_process_router(router);
    file_server_proxy::init(FileServerProxyConfig {
        listen_host: "127.0.0.1".into(),
        listen_port: 0,
        // 无人听的端口：证明是进程内直连在服务，而不是转发
        rust_upstream_port: 1,
        ts_upstream_port: 1,
        policy: RoutePolicy::AllRust,
        upstream_response_timeout_secs: 1,
        ..FileServerProxyConfig::default()
    });
    let address = file_server_proxy::try_start().await.unwrap();
    let started = std::time::Instant::now();
    assert_eq!(
        request_status(&address, "GET", "/api/git/status").await,
        502
    );
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(900),
        "必须等满配置的 1 秒才算超时生效，实际 {:?}",
        started.elapsed()
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "必须按配置的 1 秒超时收尾，实际 {:?}",
        started.elapsed()
    );
    file_server_proxy::clear_in_process_router();
    file_server_proxy::stop().await.unwrap();
}

async fn request_status(address: &str, method: &str, path: &str) -> u16 {
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    let wire = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nX-Proxy-Token: test-private-token\r\nContent-Length: 0\r\n\r\n"
    );
    stream.write_all(wire.as_bytes()).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        stream.read_to_string(&mut response),
    )
    .await
    .unwrap()
    .unwrap();
    response
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap()
}
