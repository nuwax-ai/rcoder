//! 传输层的端到端用例：对真实的本地 TCP 上游转发，不经过任何沙箱或集群。
//!
//! 假上游和客户端都用裸 TCP 写 HTTP/1.1 文本——响应头怎么定界，只有在套接字上读原始
//! 字节才看得出来。经过网关的用例起一个 hyper 服务，由它去调 `proxy` / `tunnel`
//! （WebSocket 那组需要真的协议升级）。

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use http_body_util::BodyExt;
use hyper_util::rt::TokioIo;
use sandbox_transport::{DataPlaneSpec, TransportError};
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const STRIP: &[&str] = &["x-sandbox-route-id", "x-access-token"];

fn spec(target: String) -> DataPlaneSpec {
    DataPlaneSpec {
        target,
        strip_request_headers: STRIP,
        upstream_credential: ("X-Access-Token", "verified".to_string()),
    }
}

async fn unused_port() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().to_string()
}

/// 读到 `\\r\\n\\r\\n`，返回头区文本与其后已读到的字节。
async fn read_head(stream: &mut TcpStream) -> (String, Vec<u8>) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let head_end = position + 4;
            let head = String::from_utf8(buffer[..head_end].to_vec()).unwrap();
            return (head, buffer.split_off(head_end));
        }
        let read = stream.read(&mut chunk).await.unwrap();
        assert!(read > 0, "对端在响应头结束之前关闭了连接");
        buffer.extend_from_slice(&chunk[..read]);
    }
}

/// 把请求体读全：按 Content-Length，或 chunked（流式请求体没有长度，reqwest 用 chunked 发）。
async fn read_body(stream: &mut TcpStream, mut buffer: Vec<u8>, head: &str) -> Vec<u8> {
    if lower_head(head).contains("\ntransfer-encoding: chunked") {
        return read_chunked(stream, buffer).await;
    }
    let content_length = head
        .to_ascii_lowercase()
        .split("\r\n")
        .find_map(|line| line.strip_prefix("content-length: "))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut chunk = [0u8; 4096];
    while buffer.len() < content_length {
        let read = stream.read(&mut chunk).await.unwrap();
        assert!(read > 0, "对端在请求体结束之前关闭了连接");
        buffer.extend_from_slice(&chunk[..read]);
    }
    assert_eq!(
        buffer.len(),
        content_length,
        "请求体不应多于 Content-Length"
    );
    buffer
}

async fn read_chunked(stream: &mut TcpStream, mut buffer: Vec<u8>) -> Vec<u8> {
    let mut body = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        // 一行的边界：块大小行、数据后的 CRLF、终止块之后的 CRLF
        let line_end = loop {
            if let Some(position) = buffer.windows(2).position(|window| window == b"\r\n") {
                break position;
            }
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "对端在请求体结束之前关闭了连接");
            buffer.extend_from_slice(&chunk[..read]);
        };
        let line = String::from_utf8(buffer[..line_end].to_vec()).unwrap();
        buffer.drain(..line_end + 2);
        let size = usize::from_str_radix(line.trim(), 16).unwrap();
        if size == 0 {
            return body;
        }
        while buffer.len() < size + 2 {
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "对端在请求体结束之前关闭了连接");
            buffer.extend_from_slice(&chunk[..read]);
        }
        body.extend_from_slice(&buffer[..size]);
        assert_eq!(&buffer[size..size + 2], b"\r\n");
        buffer.drain(..size + 2);
    }
}

fn lower_head(head: &str) -> String {
    head.to_ascii_lowercase()
}

// ---------------------------------------------------------------- 测试用的网关与假上游

/// 一次数据面转发：`proxy` 或 `tunnel`。
type Forward = fn(
    DataPlaneSpec,
    Request<Body>,
) -> Pin<Box<dyn Future<Output = Result<Response, TransportError>> + Send>>;

/// 起一个带协议升级的 hyper 服务，所有请求都交给 `forward`。
async fn serve(
    spec: DataPlaneSpec,
    forward: Forward,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let spec = spec.clone();
            tokio::spawn(async move {
                let service =
                    hyper::service::service_fn(move |request: Request<hyper::body::Incoming>| {
                        let spec = spec.clone();
                        async move {
                            let response: Response = match forward(spec, request.map(Body::new))
                                .await
                            {
                                Ok(response) => response,
                                Err(error) => {
                                    (StatusCode::BAD_GATEWAY, format!("forward failed: {error}"))
                                        .into_response()
                                }
                            };
                            Ok::<_, Infallible>(response)
                        }
                    });
                let _unused = hyper_util::server::conn::auto::Builder::new(
                    hyper_util::rt::TokioExecutor::new(),
                )
                .serve_connection_with_upgrades(TokioIo::new(stream), service)
                .await;
            });
        }
    });
    (address, server)
}

/// 假上游只应答一次，然后把连接读到客户端关闭为止。
async fn reply_once(response: &'static [u8]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _head = read_head(&mut stream).await;
        stream.write_all(response).await.unwrap();
        // 连接保持打开：响应体的边界只能靠 Content-Length / chunked 判定
        let mut chunk = [0u8; 64];
        let _unused = stream.read(&mut chunk).await;
    });
    target
}

/// 裸 TCP 发一个请求，读回响应头与其后的原始字节。
async fn raw_exchange(address: std::net::SocketAddr, request: &[u8]) -> (String, Vec<u8>) {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(request).await.unwrap();
    let (head, rest) = read_head(&mut stream).await;
    stream.shutdown().await.unwrap();
    (head, rest)
}

// ---------------------------------------------------------------- HTTP

#[tokio::test]
async fn proxy_forwards_the_request_and_streams_the_response() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = listener.local_addr().unwrap().to_string();
    let upstream = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (head, rest) = read_head(&mut stream).await;
        let body = read_body(&mut stream, rest, &head).await;
        stream
            .write_all(
                b"HTTP/1.1 201 Created\r\nContent-Type: text/plain\r\nX-Upstream: yes\r\n\
                  Connection: close\r\nTransfer-Encoding: chunked\r\n\r\n",
            )
            .await
            .unwrap();
        // 响应体分两块写出：转发必须是流式的，不能等上游结束才回包
        stream.write_all(b"5\r\nhello\r\n").await.unwrap();
        stream.write_all(b"6\r\n world\r\n0\r\n\r\n").await.unwrap();
        (head, body)
    });

    let request = Request::builder()
        .method("POST")
        .uri("/things?x=1")
        .header("X-Sandbox-Route-Id", "abc123")
        .header("X-Access-Token", "client-side-token")
        .header("X-Custom", "kept")
        .header("Connection", "keep-alive")
        .body(Body::from("payload"))
        .unwrap();
    let response = spec(target).proxy(request, "/things?x=1").await.unwrap();

    let (head, body) = upstream.await.unwrap();
    assert!(head.starts_with("POST /things?x=1 HTTP/1.1\r\n"), "{head}");
    let lower = lower_head(&head);
    // 客户端自带的凭据头被换成守卫给定的值，且只出现一次
    assert!(lower.contains("\nx-access-token: verified\r\n"), "{head}");
    assert_eq!(lower.matches("x-access-token:").count(), 1, "{head}");
    assert!(!lower.contains("client-side-token"), "{head}");
    assert!(!lower.contains("x-sandbox-route-id"), "{head}");
    assert!(lower.contains("\nx-custom: kept\r\n"), "{head}");
    // 逐跳头不转发
    assert!(!lower.contains("connection: keep-alive"), "{head}");
    assert_eq!(body, b"payload");

    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers().get("x-upstream").unwrap(), "yes");
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "text/plain"
    );
    assert!(response.headers().get("connection").is_none());
    assert!(response.headers().get("transfer-encoding").is_none());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(bytes.as_ref(), b"hello world".as_slice());
}

#[tokio::test]
async fn proxy_reports_a_send_failure_when_the_upstream_refuses() {
    let error = spec(unused_port().await)
        .proxy(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
            "/health",
        )
        .await
        .expect_err("连不上上游必须是 Err");
    assert!(matches!(error, TransportError::Send(_)), "{error:?}");
}

#[tokio::test]
async fn proxy_relays_an_empty_upstream_body_as_content_length_zero() {
    // execd 的无返回值接口：Go 的 net/http 对空体写的就是 `Content-Length: 0`
    let target = reply_once(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 0\r\n\r\n",
    )
    .await;
    let (address, server) = serve(spec(target), |spec, request| {
        Box::pin(async move { spec.proxy(request, "/command").await })
    })
    .await;
    let (head, rest) = raw_exchange(
        address,
        b"DELETE /sandboxes/abc123/44772/command HTTP/1.1\r\nHost: gateway\r\n\r\n",
    )
    .await;
    server.abort();

    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    let lower = lower_head(&head);
    assert!(lower.contains("\ncontent-length: 0\r\n"), "{head}");
    // 不能变成 chunked 的空体：那要多出终止块，只认 Content-Length 的客户端会把它当成残缺的 JSON
    assert!(!lower.contains("transfer-encoding"), "{head}");
    assert!(
        lower.contains("\ncontent-type: application/json\r\n"),
        "{head}"
    );
    assert!(
        rest.is_empty(),
        "Content-Length: 0 之后不该有任何字节：{rest:?}"
    );
}

#[tokio::test]
async fn proxy_still_streams_a_body_that_has_a_length() {
    // 非空响应体照旧流式转发：不因为有 Content-Length 就等上游读完，定界也还是 chunked
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = listener.local_addr().unwrap().to_string();
    let upstream = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (head, rest) = read_head(&mut stream).await;
        let body = read_body(&mut stream, rest, &head).await;
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 10\r\n\r\n01234",
            )
            .await
            .unwrap();
        // 确认信号走另一条连接：客户端读到前一半之后再连进来，这里才写后一半
        let (_confirm, _) = listener.accept().await.unwrap();
        stream.write_all(b"56789").await.unwrap();
        (head, body)
    });
    let (address, server) = serve(spec(target.clone()), |spec, request| {
        Box::pin(async move { spec.proxy(request, "/files/download").await })
    })
    .await;
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(b"GET /sandboxes/abc123/44772/files/download HTTP/1.1\r\nHost: gateway\r\n\r\n")
        .await
        .unwrap();
    let budget = std::time::Duration::from_secs(20);
    let (head, mut seen) = tokio::time::timeout(budget, read_head(&mut stream))
        .await
        .expect("代理应在上游写完后一半之前回响应头");
    let lower = lower_head(&head);
    assert!(lower.contains("\ntransfer-encoding: chunked\r\n"), "{head}");
    assert!(!lower.contains("\ncontent-length:"), "{head}");
    let mut chunk = [0u8; 256];
    while !seen.ends_with(b"5\r\n01234\r\n") {
        let read = tokio::time::timeout(budget, stream.read(&mut chunk))
            .await
            .expect("第一块应在上游写完后一半之前到达")
            .unwrap();
        assert!(read > 0, "响应体在第一块到达之前关闭了");
        seen.extend_from_slice(&chunk[..read]);
    }
    assert!(
        !seen.windows(5).any(|window| window == b"56789"),
        "后一半不该在上游写出之前到达：{seen:?}"
    );
    let _confirm = TcpStream::connect(&target).await.unwrap();
    while !seen.ends_with(b"0\r\n\r\n") {
        let read = stream.read(&mut chunk).await.unwrap();
        assert!(read > 0, "响应体在终止块之前关闭了");
        seen.extend_from_slice(&chunk[..read]);
    }
    stream.shutdown().await.unwrap();
    let (upstream_head, body) = upstream.await.unwrap();
    server.abort();

    assert!(
        upstream_head.starts_with("GET /files/download HTTP/1.1\r\n"),
        "{upstream_head}"
    );
    assert!(body.is_empty());
    assert_eq!(seen, b"5\r\n01234\r\n5\r\n56789\r\n0\r\n\r\n");
}

// ---------------------------------------------------------------- WebSocket
/// 裸 TCP 的 WebSocket 客户端。握手应答之后的第一帧可能和响应头落在同一次 read 里，
/// 所以头区之后读到的字节要留着，不能丢。
struct Client {
    stream: TcpStream,
    pending: Vec<u8>,
}

impl Client {
    async fn read_exactly(&mut self, count: usize) -> Vec<u8> {
        let mut chunk = [0u8; 1024];
        while self.pending.len() < count {
            let read = self.stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "隧道在 {count} 字节读完之前关闭");
            self.pending.extend_from_slice(&chunk[..read]);
        }
        let taken = self.pending[..count].to_vec();
        self.pending.drain(..count);
        taken
    }
}

async fn open_tunnel(address: std::net::SocketAddr) -> (String, Client) {
    let mut stream = TcpStream::connect(address).await.unwrap();
    // 带上路由头和客户端自己的凭据头：这两个都在 spec 的剥除名单里，不该到达上游
    stream
        .write_all(
            b"GET /sandboxes/abc123/8788/ws?session=1 HTTP/1.1\r\nHost: gateway\r\n\
              Connection: Upgrade\r\nUpgrade: websocket\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
              X-Sandbox-Route-Id: abc123\r\nX-Access-Token: client-side-token\r\n\r\n",
        )
        .await
        .unwrap();
    let (head, pending) = read_head(&mut stream).await;
    (head, Client { stream, pending })
}

#[tokio::test]
async fn tunnel_relays_the_upstream_handshake_and_then_passes_bytes_both_ways() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = listener.local_addr().unwrap().to_string();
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
        // 握手应答之后紧跟着一帧：隧道必须把它冲给客户端，再进双向直通
        stream.write_all(b"first-frame").await.unwrap();
        let mut chunk = [0u8; 256];
        let read = stream.read(&mut chunk).await.unwrap();
        stream.write_all(&chunk[..read]).await.unwrap();
        // 等客户端把这条连接关掉
        let _unused = stream.read(&mut chunk).await;
        head
    });

    let (address, server) = serve(spec(target), |spec, request| {
        Box::pin(async move { spec.tunnel(request, "/ws").await })
    })
    .await;
    let (head, mut client) = open_tunnel(address).await;
    assert!(
        head.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
        "{head}"
    );
    let lower = lower_head(&head);
    assert!(lower.contains("upgrade: websocket\r\n"), "{head}");
    // 上游算出来的 Accept 原样回传，代理不自己算
    assert!(
        lower.contains("sec-websocket-accept: s3pplmbitxaq9kygzzhzrbk+xoo=\r\n"),
        "{head}"
    );
    assert_eq!(
        client.read_exactly(b"first-frame".len()).await,
        b"first-frame"
    );
    client.stream.write_all(b"ping").await.unwrap();
    assert_eq!(client.read_exactly(4).await, b"ping");
    client.stream.shutdown().await.unwrap();

    let handshake = upstream.await.unwrap();
    assert!(handshake.starts_with("GET /ws HTTP/1.1\r\n"), "{handshake}");
    let lower = lower_head(&handshake);
    // 客户端的握手头原样到达上游：Accept 要靠这个 Key 算，代理不能改
    let key = "dGhlIHNhbXBsZSBub25jZQ==";
    assert!(
        lower.contains(&format!(
            "sec-websocket-key: {}\r\n",
            key.to_ascii_lowercase()
        )),
        "{handshake}"
    );
    assert!(
        lower.contains("sec-websocket-version: 13\r\n"),
        "{handshake}"
    );
    assert!(lower.contains("upgrade: websocket\r\n"), "{handshake}");
    // 客户端带来的路由头和它自己的凭据头都不透传；凭据只按给出的大小写写上核心给的那一个
    assert!(
        !lower.contains("x-sandbox-route-id"),
        "路由头不得透传: {handshake}"
    );
    assert!(
        !lower.contains("client-side-token"),
        "客户端自己的凭据头不得透传: {handshake}"
    );
    assert_eq!(lower.matches("x-access-token:").count(), 1, "{handshake}");
    assert!(
        lower.contains("\nx-access-token: verified\r\n"),
        "{handshake}"
    );
    assert!(
        handshake.ends_with("X-Access-Token: verified\r\n\r\n"),
        "{handshake}"
    );
    server.abort();
}

fn upgrade_request() -> Request<Body> {
    Request::builder()
        .uri("/ws")
        .header("Host", "gateway")
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("Sec-WebSocket-Version", "13")
        .header("X-Access-Token", "client-side-token")
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn tunnel_returns_the_upstream_refusal_with_its_body() {
    let target = reply_once(
        b"HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: 18\r\n\r\n\
          {\"error\":\"denied\"}  ",
    )
    .await;
    let response = spec(target).tunnel(upgrade_request(), "/ws").await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "application/json"
    );
    // 定界头由本端重新编码，不透传上游的
    assert!(response.headers().get("content-length").is_none());
    // 按 Content-Length 精确截取：后面的两个空格不属于响应体
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(bytes.as_ref(), b"{\"error\":\"denied\"}".as_slice());
}

#[tokio::test]
async fn tunnel_decodes_a_chunked_refusal_before_relaying_it() {
    let target = reply_once(
        b"HTTP/1.1 401 Unauthorized\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\r\n\
          2\r\nno\r\n3\r\n pe\r\n0\r\n\r\n",
    )
    .await;
    let response = spec(target).tunnel(upgrade_request(), "/ws").await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(response.headers().get("transfer-encoding").is_none());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(bytes.as_ref(), b"no pe".as_slice());
}

#[tokio::test]
async fn tunnel_reports_an_unreadable_head_when_the_upstream_closes_without_answering() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        drop(stream);
    });
    let error = spec(target)
        .tunnel(upgrade_request(), "/ws")
        .await
        .expect_err("上游不应答就关闭必须是 Err");
    assert!(matches!(error, TransportError::HeadUnreadable), "{error:?}");
}

#[tokio::test]
async fn tunnel_reports_a_connect_failure_when_the_upstream_refuses() {
    let error = spec(unused_port().await)
        .tunnel(upgrade_request(), "/ws")
        .await
        .expect_err("连不上上游必须是 Err");
    assert!(matches!(error, TransportError::Connect(_)), "{error:?}");
}

#[tokio::test]
async fn tunnel_does_not_write_a_request_body_or_follow_the_original_path() {
    // 请求行用的是守卫给的 rest（已去掉路由前缀），不是客户端的原始 URI
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = listener.local_addr().unwrap().to_string();
    let upstream = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (head, rest) = read_head(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\n\r\n")
            .await
            .unwrap();
        let _unused = stream.shutdown().await;
        (head, rest)
    });
    let request = Request::builder()
        .method("GET")
        .uri("/sandboxes/abc123/8788/mcp?session=1")
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("X-Sandbox-Route-Id", "abc123")
        .body(Body::empty())
        .unwrap();
    let response = spec(target)
        .tunnel(request, "/mcp?session=1")
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    let (head, rest) = upstream.await.unwrap();
    assert!(
        head.starts_with("GET /mcp?session=1 HTTP/1.1\r\n"),
        "{head}"
    );
    assert!(!head.contains("/sandboxes/"), "{head}");
    assert!(rest.is_empty(), "握手之外不应有任何字节");
}
