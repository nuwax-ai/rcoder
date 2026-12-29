//! 门面契约用例共用的替身与夹具。
//!
//! `FakeCore` 实现门面契约的两个 trait：只记录调用、返回固定结果。假上游是一个把请求原样
//! 回显成 JSON 的 HTTP 服务（经 hyper，支持分块请求体）。这些用例不需要沙箱或集群。

// 每个测试二进制只用到这里的一部分夹具。
#![allow(dead_code)]

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use http_body::Frame;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::http::StatusCode;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use shared_types::sandbox::{
    OpensandboxControl, OpensandboxCreateRequest, OpensandboxDataPlane,
    OpensandboxDiagnosticContent, OpensandboxDiagnosticContext, OpensandboxDiagnosticKind,
    OpensandboxEndpoint, OpensandboxError, OpensandboxInstanceState, OpensandboxListQuery,
    OpensandboxPage, OpensandboxRoute, OpensandboxSandboxView, OpensandboxTarget, SandboxPrincipal,
    codes,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Duration, Instant, Sleep};

pub const KEY: &str = "osb-key-1";
/// execd 在沙箱里监听的端口。
pub const EXECD_PORT: u16 = 44772;
pub const BOOTSTRAP_PORT: u16 = 18080;
/// 核心签发给 sbx-a 的 44772 端口的代理凭据。
pub const CREDENTIAL: &str = "cred-sbx-a-44772";
/// 上游应收到的 execd 访问令牌。
pub const EXECD_TOKEN: &str = "execd-token-1";
/// 微秒 Unix 时间：2023-11-14T22:13:20Z（整秒）。
pub const CREATED_AT_US: i64 = 1_700_000_000_000_000;
pub const READY_AT_US: i64 = 1_700_000_001_123_456;
pub const EXPIRES_AT_US: i64 = 1_700_000_600_000_000;

/// 核心收到的一次调用，供用例断言"门面把什么交给了核心"。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Authenticate(String),
    Create {
        tenant: String,
        key: String,
        request: OpensandboxCreateRequest,
    },
    Get {
        tenant: String,
        sandbox: String,
    },
    List {
        tenant: String,
        query: OpensandboxListQuery,
    },
    Kill {
        tenant: String,
        sandbox: String,
    },
    Renew {
        tenant: String,
        sandbox: String,
        expires_at: DateTime<Utc>,
    },
    Endpoint {
        tenant: String,
        sandbox: String,
        port: u16,
    },
    PatchMetadata {
        tenant: String,
        sandbox: String,
        patch: std::collections::BTreeMap<String, Option<String>>,
    },
    DiagnosticContext {
        tenant: String,
        sandbox: String,
    },
    Diagnostics {
        tenant: String,
        sandbox: String,
        kind: OpensandboxDiagnosticKind,
        scope: String,
    },
    Authorize {
        sandbox: String,
        port: u16,
        credential: String,
    },
}

/// get 的可注入失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GetFailure {
    NotFound,
}

pub struct FakeCore {
    pub calls: Mutex<Vec<Call>>,
    /// 数据面授权通过后转发的上游地址（`ip:port`）。
    pub upstream: Mutex<String>,
    pub get_failure: Option<GetFailure>,
}

impl FakeCore {
    pub fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            upstream: Mutex::new(String::new()),
            get_failure: None,
        }
    }

    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().expect("calls lock").clone()
    }

    fn record(&self, call: Call) {
        self.calls.lock().expect("calls lock").push(call);
    }
}

pub fn view(sandbox_id: &str, state: OpensandboxInstanceState) -> OpensandboxSandboxView {
    OpensandboxSandboxView {
        id: sandbox_id.to_string(),
        state,
        image: "registry.example/opensandbox-sandbox:v1".to_string(),
        metadata: [("team".to_string(), "core".to_string())]
            .into_iter()
            .collect(),
        created_at: DateTime::from_timestamp_micros(CREATED_AT_US).unwrap(),
        updated_at: DateTime::from_timestamp_micros(CREATED_AT_US).unwrap(),
        ready_at: DateTime::from_timestamp_micros(READY_AT_US),
        expires_at: DateTime::from_timestamp_micros(EXPIRES_AT_US),
    }
}

#[async_trait]
impl OpensandboxControl for FakeCore {
    async fn authenticate(&self, api_key: &str) -> Result<SandboxPrincipal, OpensandboxError> {
        self.record(Call::Authenticate(api_key.to_string()));
        if api_key == KEY {
            Ok(SandboxPrincipal::new("tenant-a", "key-1"))
        } else {
            Err(OpensandboxError::unauthorized(
                codes::INVALID_API_KEY,
                "Authentication credentials are invalid. Check your API key and try again.",
            ))
        }
    }

    async fn create(
        &self,
        principal: &SandboxPrincipal,
        request: OpensandboxCreateRequest,
    ) -> Result<OpensandboxSandboxView, OpensandboxError> {
        self.record(Call::Create {
            tenant: principal.tenant_id().to_string(),
            key: principal.key_id().to_string(),
            request,
        });
        Ok(view("sbx-created", OpensandboxInstanceState::Running))
    }

    async fn get(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
    ) -> Result<OpensandboxSandboxView, OpensandboxError> {
        self.record(Call::Get {
            tenant: principal.tenant_id().to_string(),
            sandbox: sandbox_id.to_string(),
        });
        if self.get_failure == Some(GetFailure::NotFound) || sandbox_id == "missing" {
            return Err(OpensandboxError::not_found(sandbox_id));
        }
        let state = if sandbox_id == "stopping" {
            OpensandboxInstanceState::Stopping
        } else {
            OpensandboxInstanceState::Running
        };
        let mut view = view(sandbox_id, state);
        if sandbox_id == "bare" {
            view.metadata.clear();
            view.expires_at = None;
        }
        Ok(view)
    }

    async fn list(
        &self,
        principal: &SandboxPrincipal,
        query: OpensandboxListQuery,
    ) -> Result<OpensandboxPage, OpensandboxError> {
        self.record(Call::List {
            tenant: principal.tenant_id().to_string(),
            query: query.clone(),
        });
        Ok(OpensandboxPage {
            items: vec![
                view("sbx-b", OpensandboxInstanceState::Running),
                view("sbx-a", OpensandboxInstanceState::Pending),
            ],
            page: query.page,
            page_size: query.page_size,
            total_items: 3,
            total_pages: 2,
            has_next_page: query.page < 2,
        })
    }

    async fn kill(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
    ) -> Result<(), OpensandboxError> {
        self.record(Call::Kill {
            tenant: principal.tenant_id().to_string(),
            sandbox: sandbox_id.to_string(),
        });
        Ok(())
    }

    async fn renew_expiration(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
        expires_at: DateTime<Utc>,
    ) -> Result<DateTime<Utc>, OpensandboxError> {
        self.record(Call::Renew {
            tenant: principal.tenant_id().to_string(),
            sandbox: sandbox_id.to_string(),
            expires_at,
        });
        if sandbox_id == "late" {
            return Err(OpensandboxError::new(
                400,
                codes::INVALID_EXPIRATION,
                "New expiration time must be in the future.",
            ));
        }
        Ok(expires_at)
    }

    async fn endpoint(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
        port: u16,
    ) -> Result<OpensandboxEndpoint, OpensandboxError> {
        self.record(Call::Endpoint {
            tenant: principal.tenant_id().to_string(),
            sandbox: sandbox_id.to_string(),
            port,
        });
        Ok(OpensandboxEndpoint {
            endpoint: format!("rcoder.example:8089/sandboxes/{sandbox_id}/port/{port}"),
            credential: credential_of(sandbox_id, port),
        })
    }

    /// 替身把补丁并进固定视图（初始 `team=core`）；`stopping` 表示实例不在 Running。
    async fn patch_metadata(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
        patch: &std::collections::BTreeMap<String, Option<String>>,
    ) -> Result<OpensandboxSandboxView, OpensandboxError> {
        self.record(Call::PatchMetadata {
            tenant: principal.tenant_id().to_string(),
            sandbox: sandbox_id.to_string(),
            patch: patch.clone(),
        });
        if sandbox_id == "stopping" {
            return Err(OpensandboxError::new(
                409,
                codes::INVALID_STATE,
                format!("Sandbox '{sandbox_id}' is not running"),
            ));
        }
        if sandbox_id == "missing" {
            return Err(OpensandboxError::not_found(sandbox_id));
        }
        let mut view = view(sandbox_id, OpensandboxInstanceState::Running);
        for (key, value) in patch {
            match value {
                Some(value) => {
                    view.metadata.insert(key.clone(), value.clone());
                }
                None => {
                    view.metadata.remove(key);
                }
            }
        }
        Ok(view)
    }

    async fn diagnostic_context(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
    ) -> Result<OpensandboxDiagnosticContext, OpensandboxError> {
        self.record(Call::DiagnosticContext {
            tenant: principal.tenant_id().to_string(),
            sandbox: sandbox_id.to_string(),
        });
        if sandbox_id == "missing" {
            return Err(OpensandboxError::not_found(sandbox_id));
        }
        let state = if sandbox_id == "failed" {
            OpensandboxInstanceState::Failed
        } else {
            OpensandboxInstanceState::Running
        };
        Ok(OpensandboxDiagnosticContext {
            sandbox_id: sandbox_id.to_string(),
            state,
            backend_identifiers: [
                ("namespace".to_string(), "nuwax-e2b".to_string()),
                ("podName".to_string(), format!("osb-{sandbox_id}")),
                ("podUid".to_string(), "uid-1".to_string()),
            ]
            .into_iter()
            .collect(),
        })
    }

    /// 替身照核心的规则认 scope；正文按种类给一段固定文本，`sbx-long` 标记为已截断。
    async fn diagnostics(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
        kind: OpensandboxDiagnosticKind,
        scope: &str,
    ) -> Result<OpensandboxDiagnosticContent, OpensandboxError> {
        self.record(Call::Diagnostics {
            tenant: principal.tenant_id().to_string(),
            sandbox: sandbox_id.to_string(),
            kind,
            scope: scope.to_string(),
        });
        let supported: &[&str] = match kind {
            OpensandboxDiagnosticKind::Logs => &["container", "all"],
            OpensandboxDiagnosticKind::Events => &["runtime", "all"],
        };
        let normalized = scope.trim().to_lowercase();
        if !supported.contains(&normalized.as_str()) {
            return Err(OpensandboxError::new(
                400,
                codes::DIAGNOSTICS_SCOPE_UNSUPPORTED,
                format!(
                    "Unsupported {} diagnostics scope '{scope}'. Supported scopes: {}.",
                    kind.as_str(),
                    supported.join(", ")
                ),
            ));
        }
        if sandbox_id == "missing" {
            return Err(OpensandboxError::not_found(sandbox_id));
        }
        if sandbox_id == "broken" {
            return Err(OpensandboxError::new(
                500,
                codes::API_ERROR,
                "Failed to read logs of sandbox 'broken'",
            ));
        }
        let (text, warning) = match kind {
            // `sbx-cjk`：正文带多字节字符，用来核对 contentLength 是字节数而不是字符数
            OpensandboxDiagnosticKind::Logs if sandbox_id == "sbx-cjk" => (
                "2026-11-29T10:00:00Z 沙箱日志\n",
                "The current backend only contributes sandbox container logs to the all scope.",
            ),
            OpensandboxDiagnosticKind::Logs => (
                "2026-11-29T10:00:00Z execd started\n",
                "The current backend only contributes sandbox container logs to the all scope.",
            ),
            OpensandboxDiagnosticKind::Events => (
                "[2026-11-29T10:00:00Z] Normal   Scheduled            Successfully assigned sandbox pod",
                "The current backend only contributes runtime events to the all scope.",
            ),
        };
        Ok(OpensandboxDiagnosticContent {
            sandbox_id: sandbox_id.to_string(),
            kind,
            scope: normalized,
            content: text.to_string(),
            truncated: sandbox_id == "sbx-long",
            warnings: (scope.ends_with("all"))
                .then(|| warning.to_string())
                .into_iter()
                .collect(),
        })
    }
}

/// 替身的凭据规则：`cred-<沙箱>-<端口>`。
pub fn credential_of(sandbox_id: &str, port: u16) -> String {
    format!("cred-{sandbox_id}-{port}")
}

#[async_trait]
impl OpensandboxDataPlane for FakeCore {
    async fn authorize(
        &self,
        route: OpensandboxRoute<'_>,
        credential: &str,
    ) -> Result<OpensandboxTarget, OpensandboxError> {
        self.record(Call::Authorize {
            sandbox: route.sandbox_id.to_string(),
            port: route.port,
            credential: credential.to_string(),
        });
        if credential != credential_of(route.sandbox_id, route.port) {
            return Err(OpensandboxError::unauthorized(
                codes::MISSING_OR_INVALID_SECURE_ACCESS,
                "denied",
            ));
        }
        if route.port == BOOTSTRAP_PORT {
            return Ok(OpensandboxTarget::LocalOnly);
        }
        Ok(OpensandboxTarget::Upstream {
            address: self.upstream.lock().expect("upstream lock").clone(),
            execd_token: EXECD_TOKEN.to_string(),
        })
    }
}

// ---------------------------------------------------------------- HTTP 夹具

/// 起一个带协议升级的 hyper 服务来承载 `router`（与 http-server 的装配同款）。
pub async fn serve(router: axum::Router) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let router = router.clone();
            tokio::spawn(async move {
                let _unused = hyper_util::server::conn::auto::Builder::new(
                    hyper_util::rt::TokioExecutor::new(),
                )
                .serve_connection_with_upgrades(
                    TokioIo::new(stream),
                    hyper_util::service::TowerToHyperService::new(router),
                )
                .await;
            });
        }
    });
    address
}

/// 一次 HTTP 应答。
#[derive(Debug, Clone)]
pub struct Wire {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Wire {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).expect("json body")
    }
}

/// 发一个原始 HTTP/1.1 请求并读回一个应答（按 Content-Length / 分块编码定界）。
///
/// 不用 `Connection: close` + 读到 EOF：鉴权失败的请求服务端不读请求体就回包，连接上留着
/// 没读的请求体时关闭连接，内核会发 RST，客户端拿到的是 "connection reset" 而不是 401。
/// 真实客户端（SDK 的 OkHttp）都是 keep-alive，这里保持一致。
pub async fn request(
    address: std::net::SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Wire {
    let stream = open(address, method, target, headers, body).await;
    let mut reader = Reader::new(stream);
    read_response(&mut reader, method == "HEAD").await
}

/// 只发请求、不读应答（流式用例自己控制读的节奏）。
pub async fn open(
    address: std::net::SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> TcpStream {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let mut head = format!("{method} {target} HTTP/1.1\r\nHost: {address}\r\n");
    for (name, value) in headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    if let Some(body) = body {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    if let Some(body) = body {
        stream.write_all(body.as_bytes()).await.unwrap();
    }
    stream
}

/// 带缓冲的连接读端。
struct Reader {
    stream: TcpStream,
    buffer: Vec<u8>,
    position: usize,
}

impl Reader {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
            position: 0,
        }
    }

    /// 读到 `delimiter` 为止，返回它之前（含它）的字节。
    async fn read_until(&mut self, delimiter: &[u8]) -> Vec<u8> {
        loop {
            if let Some(at) = find(&self.buffer[self.position..], delimiter) {
                let end = self.position + at + delimiter.len();
                let taken = self.buffer[self.position..end].to_vec();
                self.position = end;
                return taken;
            }
            self.fill().await;
        }
    }

    async fn read_exact(&mut self, count: usize) -> Vec<u8> {
        while self.buffer.len() - self.position < count {
            self.fill().await;
        }
        let taken = self.buffer[self.position..self.position + count].to_vec();
        self.position += count;
        taken
    }

    async fn fill(&mut self) {
        if self.position > 0 {
            self.buffer.drain(..self.position);
            self.position = 0;
        }
        let mut chunk = [0u8; 8192];
        let read = self
            .stream
            .read(&mut chunk)
            .await
            .expect("server closes the connection unexpectedly");
        assert!(read > 0, "connection closed before the response ended");
        self.buffer.extend_from_slice(&chunk[..read]);
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn read_response(reader: &mut Reader, head_only: bool) -> Wire {
    let head = reader.read_until(b"\r\n\r\n").await;
    let head = String::from_utf8(head).expect("response head is utf-8");
    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("status line: {status_line}"));
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
        .collect();
    let header = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    };
    let mut body = Vec::new();
    if !head_only && status != 204 && !(100..200).contains(&status) {
        if header("transfer-encoding").is_some_and(|value| value.contains("chunked")) {
            loop {
                let size_line = reader.read_until(b"\r\n").await;
                let size = usize::from_str_radix(
                    std::str::from_utf8(&size_line)
                        .expect("size line is utf-8")
                        .split(';')
                        .next()
                        .unwrap_or_default()
                        .trim(),
                    16,
                )
                .expect("chunk size");
                if size == 0 {
                    // 结尾的 CRLF（及可能的 trailer）
                    loop {
                        let line = reader.read_until(b"\r\n").await;
                        if line == b"\r\n" {
                            break;
                        }
                    }
                    break;
                }
                body.extend_from_slice(&reader.read_exact(size).await);
                assert_eq!(reader.read_exact(2).await, b"\r\n");
            }
        } else if let Some(length) = header("content-length") {
            body = reader
                .read_exact(length.parse().expect("content-length"))
                .await;
        } else {
            panic!("response without framing: {status_line}");
        }
    }
    Wire {
        status,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

/// 假 execd：把收到的请求回显成 JSON。三处例外：`/ready` 回 418；`/metrics/watch` 分两块回，
/// 中间隔 600 毫秒；`DELETE /command` 与 `DELETE /session/*` 回空体（无返回值接口的形状）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct Echo {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

pub async fn echo_upstream() -> (&'static str, u16, Arc<Mutex<Vec<Echo>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen: Arc<Mutex<Vec<Echo>>> = Arc::default();
    let recorder = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let recorder = recorder.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let recorder = recorder.clone();
                    async move {
                        let (parts, body) = request.into_parts();
                        let bytes = body
                            .collect()
                            .await
                            .map(|collected| collected.to_bytes())
                            .unwrap_or_default();
                        let echo = Echo {
                            method: parts.method.as_str().to_string(),
                            path: parts
                                .uri
                                .path_and_query()
                                .map(|value| value.as_str().to_string())
                                .unwrap_or_default(),
                            headers: parts
                                .headers
                                .iter()
                                .filter_map(|(name, value)| {
                                    value
                                        .to_str()
                                        .ok()
                                        .map(|value| (name.as_str().to_string(), value.to_string()))
                                })
                                .collect(),
                            body: String::from_utf8_lossy(&bytes).into_owned(),
                        };
                        let is_stream = echo.path.starts_with("/metrics/watch");
                        let is_void = echo.method == "DELETE"
                            && (echo.path == "/command" || echo.path.starts_with("/session/"));
                        recorder.lock().expect("echo lock").push(echo.clone());
                        let response = if is_stream {
                            Response::builder()
                                .status(200)
                                .header("content-type", "text/event-stream")
                                .body(boxed(Ticks::default()))
                        } else if is_void {
                            Response::builder()
                                .status(200)
                                .header("content-type", "application/json")
                                .body(boxed(Full::new(Bytes::new())))
                        } else {
                            let status = if echo.path == "/ready" {
                                StatusCode::IM_A_TEAPOT
                            } else {
                                StatusCode::OK
                            };
                            Response::builder()
                                .status(status)
                                .header("content-type", "application/json")
                                .body(boxed(Full::new(Bytes::from(
                                    serde_json::to_vec(&echo).expect("echo json"),
                                ))))
                        };
                        Ok::<_, Infallible>(response.expect("echo response"))
                    }
                });
                let _unused = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    ("127.0.0.1", port, seen)
}

type BoxBody = http_body_util::combinators::BoxBody<Bytes, Infallible>;

fn boxed<B>(body: B) -> BoxBody
where
    B: http_body::Body<Data = Bytes, Error = Infallible> + Send + Sync + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    body.boxed()
}

/// 先回一块，600 毫秒后再回一块。
#[derive(Default)]
struct Ticks {
    sent: usize,
    delay: Option<Pin<Box<Sleep>>>,
}

impl http_body::Body for Ticks {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if self.sent == 2 {
            return Poll::Ready(None);
        }
        if self.sent == 0 {
            self.sent = 1;
            return Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"first\n")))));
        }
        let delay = self
            .delay
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(Duration::from_millis(600))));
        if delay.as_mut().poll(cx).is_pending() {
            return Poll::Pending;
        }
        self.sent = 2;
        Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"second\n")))))
    }
}

/// 流式用例用的读节奏：在 `within` 之内读到更多数据才算，否则 `None`。
pub async fn read_within(
    stream: &mut TcpStream,
    buffer: &mut Vec<u8>,
    within: Duration,
) -> Option<usize> {
    let deadline = Instant::now() + within;
    let mut chunk = [0u8; 4096];
    match tokio::time::timeout_at(deadline, stream.read(&mut chunk)).await {
        Ok(Ok(read)) if read > 0 => {
            buffer.extend_from_slice(&chunk[..read]);
            Some(read)
        }
        _ => None,
    }
}

/// 读到响应头结束，返回头区文本与其后已读到的字节（不定界响应体）：给要看响应头怎么写的用例用。
pub async fn read_raw_head(stream: &mut TcpStream) -> (String, Vec<u8>) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(at) = find(&buffer, b"\r\n\r\n") {
            let head =
                String::from_utf8(buffer[..at + 4].to_vec()).expect("response head is utf-8");
            return (head, buffer.split_off(at + 4));
        }
        let read = stream
            .read(&mut chunk)
            .await
            .expect("gateway keeps the connection until the response head is sent");
        assert!(read > 0, "connection closed before the response head ended");
        buffer.extend_from_slice(&chunk[..read]);
    }
}

pub async fn unused_address() -> (&'static str, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    ("127.0.0.1", listener.local_addr().unwrap().port())
}
