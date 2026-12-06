//! E2B 数据面守卫的运行时契约：请求经过真实的 axum 中间件与传输层，核心换成替身。
//!
//! 钉住的是改造前在 31.45 上实测到的行为（specs/opensandbox-e2b-baseline）：头路由与路径路由、
//! 端口白名单、授权失败的统一 401、目标解析失败的 404、未启用时的 404、非数据面请求原样放行，
//! 以及传输失败到状态码与错误码的映射。

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::middleware::from_fn_with_state;
use axum::response::Response;
use axum::routing::get;
use common::{
    Call, DOMAIN, FakeCore, TOKEN, http_upstream, open_websocket, read_head, serve, unused_port,
};
use http_body_util::BodyExt;
use sandbox_e2b::{SandboxCore, SandboxDeps, data_plane_guard};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tower::ServiceExt;

// Connection: close 让反代客户端读完响应就关连接，假上游随即返回。
const PONG: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 4\r\nConnection: close\r\n\r\npong";

fn app(deps: SandboxDeps) -> axum::Router {
    axum::Router::new()
        .route(
            "/sandboxes/{id}/timeout",
            get(|| async { "control-plane-route" }),
        )
        .fallback(|| async { (StatusCode::IM_A_TEAPOT, "fell-through") })
        .layer(from_fn_with_state(deps, data_plane_guard))
}

fn deps(core: Arc<FakeCore>, allowed_ports: Vec<i32>) -> SandboxDeps {
    SandboxDeps::new(SandboxCore::new(core), allowed_ports, DOMAIN.to_string())
}

async fn body(response: Response) -> Vec<u8> {
    response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec()
}

/// 门面的错误体：`code` 是 HTTP 状态码，`message` 按错误码与语言解析。
fn error_body(status: u16, code: &str, locale: &str) -> Value {
    json!({
        "code": status,
        "message": shared_types::error_codes::get_error_message(code, locale),
    })
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn header_route_is_authorized_then_forwarded_with_the_verified_token() {
    let (ip, port, upstream) = http_upstream(PONG).await;
    let core = Arc::new(FakeCore {
        pod_ip: Some(ip),
        ..FakeCore::new()
    });
    let response = app(deps(core.clone(), vec![port as i32]))
        .oneshot(
            Request::builder()
                .uri("/health?probe=1")
                .header("E2b-Sandbox-Id", "sbx1")
                .header("E2b-Sandbox-Port", port.to_string())
                .header("X-Access-Token", TOKEN)
                .header("X-Client", "kept")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body(response).await, b"pong");
    let head = upstream.await.unwrap();
    assert!(
        head.starts_with("GET /health?probe=1 HTTP/1.1\r\n"),
        "{head}"
    );
    let lower = head.to_ascii_lowercase();
    // 上游只看到守卫校验过的令牌；路由头不透传，其余头原样透传
    assert!(
        lower.contains(&format!("x-access-token: {TOKEN}\r\n")),
        "{head}"
    );
    assert_eq!(lower.matches("x-access-token:").count(), 1, "{head}");
    assert!(lower.contains("\nx-client: kept\r\n"), "{head}");
    assert!(!lower.contains("e2b-sandbox"), "{head}");
    assert_eq!(
        core.calls(),
        vec![
            Call::Authorize {
                sandbox: "sbx1".into(),
                port: port as i32,
                credential: TOKEN.into()
            },
            Call::Target {
                grant: "e2b-sbx1".into()
            },
        ]
    );
}

#[tokio::test]
async fn path_route_takes_the_token_from_the_query_and_strips_only_the_routing_prefix() {
    let (ip, port, upstream) = http_upstream(PONG).await;
    let core = Arc::new(FakeCore {
        pod_ip: Some(ip),
        ..FakeCore::new()
    });
    let response = app(deps(core, vec![port as i32]))
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/sandboxes/sbx1/{port}/cmd?x=1&access_token={TOKEN}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let head = upstream.await.unwrap();
    assert!(
        head.starts_with(&format!("GET /cmd?x=1&access_token={TOKEN} HTTP/1.1\r\n")),
        "{head}"
    );
    // 查询参数里的令牌之外，上游同时得到标准头形式
    assert!(
        head.to_ascii_lowercase()
            .contains(&format!("x-access-token: {TOKEN}\r\n")),
        "{head}"
    );
}

#[tokio::test]
async fn the_header_route_wins_over_the_path_and_forwards_the_path_untouched() {
    let (ip, port, upstream) = http_upstream(PONG).await;
    let core = Arc::new(FakeCore {
        pod_ip: Some(ip),
        ..FakeCore::new()
    });
    let response = app(deps(core.clone(), vec![port as i32]))
        .oneshot(
            Request::builder()
                .uri("/sandboxes/other/1234/x")
                .header("E2b-Sandbox-Id", "sbx1")
                .header("E2b-Sandbox-Port", port.to_string())
                .header("X-Access-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        upstream
            .await
            .unwrap()
            .starts_with("GET /sandboxes/other/1234/x HTTP/1.1\r\n")
    );
    assert_eq!(
        core.calls(),
        vec![
            Call::Authorize {
                sandbox: "sbx1".into(),
                port: port as i32,
                credential: TOKEN.into()
            },
            Call::Target {
                grant: "e2b-sbx1".into()
            },
        ]
    );
}

#[tokio::test]
async fn a_port_outside_the_whitelist_is_403_before_any_authorization() {
    let core = Arc::new(FakeCore::new());
    let response = app(deps(core.clone(), vec![49983]))
        .oneshot(
            Request::builder()
                .uri("/health")
                .header("E2b-Sandbox-Id", "sbx1")
                .header("E2b-Sandbox-Port", "8787")
                .header("X-Access-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        serde_json::from_slice::<Value>(&body(response).await).unwrap(),
        error_body(
            403,
            shared_types::error_codes::ERR_E2B_PORT_NOT_ALLOWED,
            "en-US"
        )
    );
    assert!(core.calls().is_empty(), "端口不在白名单时不该碰核心");
}

#[tokio::test]
async fn a_failed_authorization_is_always_401_without_revealing_why() {
    let core = Arc::new(FakeCore {
        authorize_ok: false,
        ..FakeCore::new()
    });
    let response = app(deps(core.clone(), vec![49983]))
        .oneshot(
            Request::builder()
                .uri("/health")
                .header("E2b-Sandbox-Id", "sbx-missing")
                .header("X-Access-Token", "wrong-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        serde_json::from_slice::<Value>(&body(response).await).unwrap(),
        error_body(
            401,
            shared_types::error_codes::ERR_E2B_SANDBOX_UNAVAILABLE,
            "en-US"
        )
    );
    // 没有令牌头时提交的是空串，同样落到授权这一步
    assert_eq!(
        core.calls(),
        vec![Call::Authorize {
            sandbox: "sbx-missing".into(),
            port: 49983,
            credential: "wrong-token".into(),
        }]
    );
}

#[tokio::test]
async fn an_unresolvable_target_is_404() {
    let core = Arc::new(FakeCore {
        pod_ip: None,
        ..FakeCore::new()
    });
    let response = app(deps(core.clone(), vec![49983]))
        .oneshot(
            Request::builder()
                .uri("/health")
                .header("E2b-Sandbox-Id", "sbx1")
                .header("X-Access-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        serde_json::from_slice::<Value>(&body(response).await).unwrap(),
        error_body(
            404,
            shared_types::error_codes::ERR_E2B_POD_UNREACHABLE,
            "en-US"
        )
    );
}

#[tokio::test]
async fn a_disabled_facade_is_404_for_data_plane_requests() {
    let response = app(SandboxDeps::default())
        .oneshot(
            Request::builder()
                .uri("/health")
                .header("E2b-Sandbox-Id", "sbx1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        serde_json::from_slice::<Value>(&body(response).await).unwrap(),
        error_body(404, shared_types::error_codes::ERR_E2B_NOT_ENABLED, "en-US")
    );
}

#[tokio::test]
async fn requests_that_are_not_data_plane_fall_through_untouched() {
    let core = Arc::new(FakeCore::new());
    let app = app(deps(core.clone(), vec![49983]));
    let cases = [
        // 控制面的子路径：第二段不是纯数字
        (
            "/sandboxes/sbx1/timeout",
            StatusCode::OK,
            "control-plane-route",
        ),
        ("/sandboxes/sbx1", StatusCode::IM_A_TEAPOT, "fell-through"),
        // 与沙箱无关的路径
        ("/health", StatusCode::IM_A_TEAPOT, "fell-through"),
        // 端口头不是数字或越界：不拦截，落回路由树（不会被悄悄改成默认端口）
        ("/health", StatusCode::IM_A_TEAPOT, "fell-through"),
    ];
    let bad_ports = ["", "abc", "-1", "65536"];
    for (index, (path, status, expected)) in cases.iter().enumerate() {
        let mut request = Request::builder()
            .uri(*path)
            .header("X-Access-Token", TOKEN);
        if index >= 2 {
            request = request
                .header("E2b-Sandbox-Id", "sbx1")
                .header("E2b-Sandbox-Port", bad_ports[index - 2]);
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), *status, "{path}");
        assert_eq!(text(&body(response).await), *expected, "{path}");
    }
    assert!(core.calls().is_empty());
}

#[tokio::test]
async fn error_messages_follow_accept_language() {
    let core = Arc::new(FakeCore::new());
    let response = app(deps(core, vec![49983]))
        .oneshot(
            Request::builder()
                .uri("/health")
                .header("Accept-Language", "zh-CN")
                .header("E2b-Sandbox-Id", "sbx1")
                .header("E2b-Sandbox-Port", "8787")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        serde_json::from_slice::<Value>(&body(response).await).unwrap(),
        error_body(
            403,
            shared_types::error_codes::ERR_E2B_PORT_NOT_ALLOWED,
            "zh-CN"
        )
    );
}

#[tokio::test]
async fn an_upstream_that_refuses_the_connection_is_502() {
    let port = unused_port().await;
    let core = Arc::new(FakeCore::new());
    let app = app(deps(core, vec![port as i32]));
    let response = app
        .oneshot(
            Request::builder()
                .uri("/health")
                .header("E2b-Sandbox-Id", "sbx1")
                .header("E2b-Sandbox-Port", port.to_string())
                .header("X-Access-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        serde_json::from_slice::<Value>(&body(response).await).unwrap(),
        error_body(
            502,
            shared_types::error_codes::ERR_E2B_DATA_PLANE_UNREACHABLE,
            "en-US"
        )
    );
}

/// envd 的"无返回值"接口回空体 + `Content-Length: 0`。E2B 的 JS SDK 与 OpenSandbox 的一样走
/// openapi-fetch：空体若被转成 chunked，客户端读到终止块之前就去解析 JSON 而报错。
const EMPTY: &str = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

#[tokio::test]
async fn an_empty_upstream_body_keeps_its_content_length_on_the_wire() {
    let (ip, port, upstream) = http_upstream(EMPTY).await;
    let core = Arc::new(FakeCore {
        pod_ip: Some(ip),
        ..FakeCore::new()
    });
    let address = serve(app(deps(core, vec![port as i32]))).await;
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(
            format!(
                "DELETE /sandboxes/sbx1/{port}/files HTTP/1.1\r\nHost: gateway\r\n\
                 X-Access-Token: {TOKEN}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let (head, rest) = read_head(&mut stream).await;
    stream.shutdown().await.unwrap();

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
        rest.is_empty(),
        "Content-Length: 0 之后线上不该有任何字节：{rest:?}"
    );
    assert!(
        upstream
            .await
            .unwrap()
            .starts_with("DELETE /files HTTP/1.1\r\n"),
        "路径路由只剥掉路由前缀"
    );
}

#[tokio::test]
async fn a_websocket_upgrade_to_a_refusing_upstream_is_502_with_the_tunnel_code() {
    let port = unused_port().await;
    let core = Arc::new(FakeCore::new());
    let address = serve(app(deps(core, vec![port as i32]))).await;
    let (head, _) = open_websocket(
        address,
        &format!("/sandboxes/sbx1/{port}/ws?access_token={TOKEN}"),
        &[],
    )
    .await;

    assert!(head.starts_with("HTTP/1.1 502 Bad Gateway\r\n"), "{head}");
}

#[tokio::test]
async fn a_websocket_upgrade_is_tunnelled_with_the_verified_token_in_the_handshake() {
    // 假上游：应答 101 之后直接回显收到的字节
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let upstream = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (head, _) = read_head(&mut stream).await;
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
                  Connection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n",
            )
            .await
            .unwrap();
        let mut chunk = [0u8; 256];
        let read = stream.read(&mut chunk).await.unwrap();
        stream.write_all(&chunk[..read]).await.unwrap();
        let _unused = stream.read(&mut chunk).await;
        head
    });
    let core = Arc::new(FakeCore::new());
    let address = serve(app(deps(core.clone(), vec![port as i32]))).await;
    let (head, mut client) = open_websocket(
        address,
        &format!("/sandboxes/sbx1/{port}/ws?access_token={TOKEN}"),
        &[("Sec-WebSocket-Protocol", "mcp")],
    )
    .await;

    assert!(
        head.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
        "{head}"
    );
    assert!(
        head.to_ascii_lowercase()
            .contains("sec-websocket-accept: s3pplmbitxaq9kygzzhzrbk+xoo=\r\n"),
        "{head}"
    );
    client.stream.write_all(b"ping").await.unwrap();
    assert_eq!(client.read_exactly(4).await, b"ping");
    client.stream.shutdown().await.unwrap();

    let handshake = upstream.await.unwrap();
    assert!(
        handshake.starts_with(&format!("GET /ws?access_token={TOKEN} HTTP/1.1\r\n")),
        "{handshake}"
    );
    let lower = handshake.to_ascii_lowercase();
    assert!(
        lower.contains("sec-websocket-protocol: mcp\r\n"),
        "{handshake}"
    );
    assert!(
        lower.contains(&format!("x-access-token: {TOKEN}\r\n")),
        "{handshake}"
    );
    assert_eq!(lower.matches("x-access-token:").count(), 1, "{handshake}");
    assert_eq!(
        core.calls(),
        vec![
            Call::Authorize {
                sandbox: "sbx1".into(),
                port: port as i32,
                credential: TOKEN.into()
            },
            Call::Target {
                grant: "e2b-sbx1".into()
            },
        ]
    );
}
