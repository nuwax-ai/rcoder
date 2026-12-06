//! 数据面守卫的运行时契约：起真实的路由与假 execd，核对什么被拦下、什么被转发、
//! 转发出去的请求长什么样。
//!
//! 假 execd 把收到的请求回显成 JSON；`/ready` 回 418（看状态码是否原样回传），
//! `/metrics/watch` 分两块回、中间隔 600 毫秒（看响应是否边到边转）。

mod common;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::middleware::from_fn_with_state;
use common::{
    BOOTSTRAP_PORT, CREDENTIAL, Call, EXECD_PORT, EXECD_TOKEN, Echo, FakeCore, KEY, Wire,
    credential_of, echo_upstream, open, read_raw_head, read_within, request, serve, unused_address,
};
use sandbox_opensandbox::{OpensandboxCore, OpensandboxDeps, data_plane_guard, routes};

const SECURE: &str = "OpenSandbox-Secure-Access";

type Seen = Arc<Mutex<Vec<Echo>>>;

type Upstream = String;

async fn app() -> (SocketAddr, Arc<FakeCore>, Seen, Upstream) {
    let core = Arc::new(FakeCore::new());
    let (ip, port, seen) = echo_upstream().await;
    let upstream = format!("{ip}:{port}");
    *core.upstream.lock().expect("upstream lock") = upstream.clone();
    let deps = OpensandboxDeps::new(OpensandboxCore::new(core.clone()));
    let router: Router = routes(deps.clone()).layer(from_fn_with_state(deps, data_plane_guard));
    (serve(router).await, core, seen, upstream)
}

async fn data(
    address: SocketAddr,
    method: &str,
    target: &str,
    credential: Option<&str>,
    extra: &[(&str, &str)],
    body: Option<&str>,
) -> Wire {
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(credential) = credential {
        headers.push((SECURE, credential));
    }
    headers.extend_from_slice(extra);
    request(address, method, target, &headers, body).await
}

fn upstream(seen: &Seen) -> Vec<Echo> {
    seen.lock().expect("echo lock").clone()
}

fn header<'a>(echo: &'a Echo, name: &str) -> Option<&'a str> {
    echo.headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn assert_error(wire: &Wire, status: u16, code: &str) {
    assert_eq!(wire.status, status, "{}", wire.body);
    assert_eq!(wire.json()["code"], code, "{}", wire.body);
}

#[tokio::test]
async fn a_data_plane_request_needs_a_credential_bound_to_its_sandbox_and_port() {
    let (address, core, seen, _upstream) = app().await;
    let denied = "MISSING_OR_INVALID_SECURE_ACCESS";
    let message = "This sandbox requires the OpenSandbox-Secure-Access header for access.";

    let missing = data(
        address,
        "GET",
        "/sandboxes/sbx-a/port/44772/ping",
        None,
        &[],
        None,
    )
    .await;
    assert_error(&missing, 401, denied);
    assert_eq!(missing.json()["message"], message);
    assert!(matches!(core.calls().as_slice(), []), "没带凭据不查核心");

    for (target, credential) in [
        ("/sandboxes/sbx-a/port/44772/ping", "not-a-credential"),
        // 给别的沙箱签的
        (
            "/sandboxes/sbx-a/port/44772/ping",
            credential_of("sbx-b", EXECD_PORT).as_str(),
        ),
        // 给别的端口签的
        ("/sandboxes/sbx-a/port/8787/ping", CREDENTIAL),
        // 给 18080 签的凭据拿去访问 44772
        (
            "/sandboxes/sbx-a/port/44772/ping",
            credential_of("sbx-a", BOOTSTRAP_PORT).as_str(),
        ),
    ] {
        let wire = data(address, "GET", target, Some(credential), &[], None).await;
        assert_error(&wire, 401, denied);
        assert_eq!(wire.json()["message"], message, "对外不区分是哪一步没过");
    }
    assert!(upstream(&seen).is_empty(), "拒绝的请求一次都不拨号");
    assert!(
        core.calls()
            .iter()
            .all(|call| matches!(call, Call::Authorize { .. }))
    );
    assert_eq!(core.calls().len(), 4);
}

#[tokio::test]
async fn an_authorized_request_is_forwarded_with_the_execd_token_only() {
    let (address, core, seen, upstream_address) = app().await;
    let wire = data(
        address,
        "GET",
        "/sandboxes/sbx-a/port/44772/ping?probe=1",
        Some(CREDENTIAL),
        &[
            ("Authorization", "Bearer tenant-token"),
            ("Cookie", "session=abc"),
            ("X-EXECD-ACCESS-TOKEN", "forged-by-caller"),
            ("X-Forwarded-For", "203.0.113.9"),
            ("X-Real-IP", "203.0.113.9"),
            ("OpenSandbox-Access-Renew", "skip"),
            ("OPEN-SANDBOX-API-KEY", KEY),
            ("X-Custom", "kept"),
            ("Accept", "application/json"),
        ],
        None,
    )
    .await;
    assert_eq!(wire.status, 200, "{}", wire.body);
    let echoes = upstream(&seen);
    assert_eq!(echoes.len(), 1);
    let echo = &echoes[0];
    assert_eq!(
        (echo.method.as_str(), echo.path.as_str()),
        ("GET", "/ping?probe=1")
    );
    assert_eq!(
        echo.headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("x-execd-access-token"))
            .map(|(_, value)| value.as_str())
            .collect::<Vec<_>>(),
        vec![EXECD_TOKEN],
        "上游只看到核心注入的那一个令牌"
    );
    for stripped in [
        SECURE,
        "Authorization",
        "Cookie",
        "X-Forwarded-For",
        "X-Real-IP",
        "OpenSandbox-Access-Renew",
        "OPEN-SANDBOX-API-KEY",
    ] {
        assert!(
            header(echo, stripped).is_none(),
            "{stripped} 不该到上游：{:?}",
            echo.headers
        );
    }
    assert_eq!(
        header(echo, "x-custom"),
        Some("kept"),
        "应用层 headers 原样带过去"
    );
    assert_eq!(header(echo, "accept"), Some("application/json"));
    assert_eq!(
        header(echo, "host"),
        Some(upstream_address.as_str()),
        "Host 由传输层按上游地址重写，不带调用方的"
    );
    match &core.calls()[0] {
        Call::Authorize {
            sandbox,
            port,
            credential,
        } => {
            assert_eq!(sandbox, "sbx-a");
            assert_eq!(*port, 44772);
            assert_eq!(credential, CREDENTIAL);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn request_bodies_and_upstream_statuses_pass_through_untouched() {
    let (address, _, seen, _upstream) = app().await;
    let body = r#"{"command":"echo it's 中文; id","background":false,"envs":{"A":"1"}}"#;
    let wire = data(
        address,
        "POST",
        "/sandboxes/sbx-a/port/44772/command",
        Some(CREDENTIAL),
        &[
            ("Content-Type", "application/json; charset=utf-8"),
            ("Accept", "text/event-stream"),
        ],
        Some(body),
    )
    .await;
    assert_eq!(wire.status, 200, "{}", wire.body);
    let echoes = upstream(&seen);
    assert_eq!(echoes.len(), 1);
    assert_eq!(
        echoes[0].body, body,
        "请求体一个字节都不改：env 不在代理层注入"
    );
    assert_eq!(
        header(&echoes[0], "content-type"),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(header(&echoes[0], "accept"), Some("text/event-stream"));

    // 上游的状态码与非逐跳响应头原样回传
    let ready = data(
        address,
        "GET",
        "/sandboxes/sbx-a/port/44772/ready",
        Some(CREDENTIAL),
        &[],
        None,
    )
    .await;
    assert_eq!(ready.status, 418);
    assert_eq!(ready.header("content-type"), Some("application/json"));
    assert_eq!(ready.json()["method"], "GET");

    let status = data(
        address,
        "GET",
        "/sandboxes/sbx-a/port/44772/command/status/cmd-1",
        Some(CREDENTIAL),
        &[],
        None,
    )
    .await;
    assert_eq!(status.status, 200);
    assert_eq!(upstream(&seen)[2].path, "/command/status/cmd-1");

    // 路径里带参数的其它写法
    for path in ["/session/s-1/run", "/command/cmd-9/logs"] {
        let method = if path.ends_with("run") { "POST" } else { "GET" };
        let wire = data(
            address,
            method,
            &format!("/sandboxes/sbx-a/port/44772{path}"),
            Some(CREDENTIAL),
            &[],
            if method == "POST" { Some("{}") } else { None },
        )
        .await;
        assert_eq!(wire.status, 200, "{path}: {}", wire.body);
    }
}

#[tokio::test]
async fn the_bootstrap_port_is_refused_locally_after_the_credential_is_checked() {
    let (address, _, seen, _upstream) = app().await;
    // SDK 构造 egress adapter 时会查 18080；真正发请求是 getEgressPolicy()
    let no_credential = data(
        address,
        "GET",
        "/sandboxes/sbx-a/port/18080/policy",
        None,
        &[],
        None,
    )
    .await;
    assert_error(&no_credential, 401, "MISSING_OR_INVALID_SECURE_ACCESS");

    let wire = data(
        address,
        "GET",
        "/sandboxes/sbx-a/port/18080/policy",
        Some(&credential_of("sbx-a", BOOTSTRAP_PORT)),
        &[],
        None,
    )
    .await;
    assert_error(&wire, 400, "SANDBOX::API_NOT_SUPPORTED");
    assert_eq!(
        wire.json()["message"],
        "egress is not supported by this platform"
    );
    assert!(upstream(&seen).is_empty(), "零拨号");
}

#[tokio::test]
async fn paths_outside_the_allowlist_never_reach_the_sandbox() {
    let (address, _, seen, _upstream) = app().await;
    for (method, path) in [
        ("POST", "/internal/init"),
        ("GET", "/internal/init"),
        ("POST", "/code"),
        ("DELETE", "/code"),
        ("POST", "/pty"),
        ("GET", "/pty/s1/ws"),
        ("POST", "/v1/isolated/session"),
        ("GET", "/v1/filesystem/0/0/files/info"),
        ("POST", "/v1/filesystem/1000/1000/files/upload"),
        // 方法不对
        ("POST", "/ping"),
        ("GET", "/command"),
        ("GET", "/files/upload"),
        ("PUT", "/files/mv"),
        // 写法不是规范形式
        ("GET", "/files/%75pload"),
        ("GET", "/ping/"),
        ("GET", "/"),
        // 段数不对
        ("POST", "/session/a/b/run"),
        ("POST", "/session//run"),
        ("DELETE", "/session"),
        ("GET", "/command/status/"),
        ("GET", "/command/./logs"),
        ("GET", "/files/.."),
    ] {
        let wire = data(
            address,
            method,
            &format!("/sandboxes/sbx-a/port/44772{path}"),
            Some(CREDENTIAL),
            &[],
            None,
        )
        .await;
        assert_error(&wire, 404, "NOT_FOUND");
        assert_eq!(
            wire.json()["message"],
            "path is not in the OpenSandbox public API allowlist",
            "{method} {path}"
        );
    }
    assert!(upstream(&seen).is_empty());
}

#[tokio::test]
async fn an_empty_upstream_body_keeps_its_content_length() {
    // execd 的无返回值接口（interrupt / deleteSession / setPermissions / createDirectories …）回
    // 空体。官方 JS SDK 的 openapi-fetch 只认 `Content-Length: 0`：空体若被转成 chunked，
    // 客户端读到终止块之前就去解析 JSON，服务端其实已经执行成功却抛 SyntaxError。
    let (address, _, seen, _upstream) = app().await;
    let mut stream = open(
        address,
        "DELETE",
        "/sandboxes/sbx-a/port/44772/command",
        &[(SECURE, CREDENTIAL)],
        None,
    )
    .await;
    let (head, after_head) = read_raw_head(&mut stream).await;
    let mut later = Vec::new();
    let trailing = read_within(&mut stream, &mut later, Duration::from_millis(300)).await;

    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let lower = head.to_ascii_lowercase();
    assert!(
        lower.contains("\r\ncontent-type: application/json\r\n"),
        "{head}"
    );
    assert!(lower.contains("\r\ncontent-length: 0\r\n"), "{head}");
    assert!(
        !lower.contains("transfer-encoding"),
        "空体不能变成 chunked：{head}"
    );
    assert!(
        after_head.is_empty() && trailing.is_none(),
        "Content-Length: 0 之后线上不该有任何字节：{after_head:?} {later:?}"
    );
    assert_eq!(
        (
            upstream(&seen)[0].method.as_str(),
            upstream(&seen)[0].path.as_str()
        ),
        ("DELETE", "/command")
    );
}

#[tokio::test]
async fn websocket_upgrades_are_refused() {
    let (address, _, seen, _upstream) = app().await;
    let wire = data(
        address,
        "GET",
        "/sandboxes/sbx-a/port/44772/metrics/watch",
        Some(CREDENTIAL),
        &[
            ("Connection", "Upgrade"),
            ("Upgrade", "websocket"),
            ("Sec-WebSocket-Version", "13"),
            ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ],
        None,
    )
    .await;
    assert_error(&wire, 400, "SANDBOX::API_NOT_SUPPORTED");
    assert!(upstream(&seen).is_empty());
}

#[tokio::test]
async fn e2b_routing_headers_on_this_entry_are_refused() {
    let (address, core, seen, _upstream) = app().await;
    let wire = data(
        address,
        "GET",
        "/sandboxes/sbx-a/port/44772/ping",
        Some(CREDENTIAL),
        &[("E2b-Sandbox-Id", "e2b-sandbox")],
        None,
    )
    .await;
    assert_error(&wire, 400, "SANDBOX::INVALID_PARAMETER");
    assert_eq!(
        wire.json()["message"],
        "ambiguous routing: E2B sandbox headers on the OpenSandbox entry"
    );
    assert!(core.calls().is_empty(), "跨协议的请求连核心都不查");
    assert!(upstream(&seen).is_empty());
}

#[tokio::test]
async fn malformed_ports_are_not_found_and_control_plane_paths_reach_the_router() {
    let (address, core, _, _upstream) = app().await;
    for path in [
        "/sandboxes/sbx-a/port/abc/ping",
        "/sandboxes/sbx-a/port/0/ping",
        "/sandboxes/sbx-a/port/65536/ping",
        "/sandboxes//port/44772/ping",
    ] {
        let wire = request(address, "GET", path, &[], None).await;
        assert_error(&wire, 404, "NOT_FOUND");
    }
    assert!(core.calls().is_empty());

    // 控制面路径不被守卫拦截，照常进路由树（于是要求 API key）
    let control = request(address, "GET", "/v1/sandboxes", &[], None).await;
    assert_error(&control, 401, "MISSING_API_KEY");
    // E2B 的路径路由（第二段是端口）不归这个守卫管
    let e2b_shape = request(address, "GET", "/sandboxes/sbx-a/49983/health", &[], None).await;
    assert_error(&e2b_shape, 401, "MISSING_API_KEY");
}

#[tokio::test]
async fn an_unreachable_sandbox_is_a_502_without_internal_details() {
    let (address, core, _, _upstream) = app().await;
    let (ip, port) = unused_address().await;
    *core.upstream.lock().expect("upstream lock") = format!("{ip}:{port}");
    let wire = data(
        address,
        "GET",
        "/sandboxes/sbx-a/port/44772/ping",
        Some(CREDENTIAL),
        &[],
        None,
    )
    .await;
    assert_error(&wire, 502, "SANDBOX::INTERNAL_ERROR");
    assert_eq!(wire.json()["message"], "Sandbox is unreachable");
    assert!(!wire.body.contains(ip), "上游地址不进响应：{}", wire.body);
}

#[tokio::test]
async fn responses_stream_through_as_they_arrive() {
    let (address, _, _, _upstream) = app().await;
    let mut stream = open(
        address,
        "GET",
        "/sandboxes/sbx-a/port/44772/metrics/watch",
        &[(SECURE, CREDENTIAL)],
        None,
    )
    .await;
    let mut buffer = Vec::new();
    let first = tokio::time::timeout(
        Duration::from_secs(5),
        read_within(&mut stream, &mut buffer, Duration::from_secs(5)),
    )
    .await
    .expect("first read");
    assert!(first.is_some(), "上游的第一块应当很快到");
    let text = String::from_utf8_lossy(&buffer).into_owned();
    assert!(text.contains("first\n"), "{text:?}");
    assert!(
        !text.contains("second\n"),
        "第二块要 600 毫秒之后才发，此刻不该已经在缓冲区里：{text:?}"
    );
    let mut later = Vec::new();
    assert!(
        read_within(&mut stream, &mut later, Duration::from_secs(3))
            .await
            .is_some(),
        "第二块随后到"
    );
    let later = String::from_utf8_lossy(&later).into_owned();
    assert!(later.contains("second\n"), "{later:?}");
}
