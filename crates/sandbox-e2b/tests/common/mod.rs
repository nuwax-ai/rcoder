//! 门面契约用例共用的替身与夹具。
//!
//! `FakeCore` 实现门面契约的全部四个 trait：只记录调用、返回固定结果。假上游是裸 TCP 的
//! HTTP/1.1 服务。这些用例不需要沙箱或集群。

// 每个测试二进制只用到这里的一部分夹具。
#![allow(dead_code)]

use async_trait::async_trait;
pub use shared_types::sandbox::CreateSandboxParams;
use shared_types::sandbox::{
    DataPlaneGrant, DataPlaneSelector, E2bDetail, SandboxApiError, SandboxControl,
    SandboxDataPlane, SandboxE2b, SandboxInstanceState, SandboxPrincipal, SandboxTemplateSummary,
    SandboxView, SandboxVolumeView, SandboxVolumes,
};
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub const DOMAIN: &str = "sandbox.test";
/// 数据面接受的访问令牌。
pub const TOKEN: &str = "access-token-1";
pub const KEY: &str = "e2b-key-1";
/// 微秒 Unix 时间，对应 2023-11-14T22:13:20Z。
pub const CREATED_AT_US: i64 = 1_700_000_000_000_000;
pub const EXPIRES_AT_US: i64 = 1_700_000_300_000_000;

/// 核心收到的一次调用，供用例断言"门面把什么交给了核心"。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Authenticate(String),
    Kill {
        tenant: String,
        key: String,
        sandbox: String,
    },
    Create {
        tenant: String,
        key: String,
        params: CreateSandboxParams,
    },
    Get {
        tenant: String,
        key: String,
        sandbox: String,
    },
    Connect {
        tenant: String,
        key: String,
        sandbox: String,
    },
    SetTimeout {
        tenant: String,
        key: String,
        sandbox: String,
        seconds: i64,
    },
    List {
        tenant: String,
    },
    Authorize {
        sandbox: String,
        port: i32,
        credential: String,
    },
    Target {
        grant: String,
    },
    VolumeCreate {
        tenant: String,
        name: String,
        size_gib: i32,
    },
    VolumeDelete {
        tenant: String,
        volume: String,
    },
}

/// get / connect 的可注入失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GetFailure {
    NotFound,
    Conflict,
    Unavailable,
}

pub struct FakeCore {
    pub calls: Mutex<Vec<Call>>,
    /// 数据面授权是否放行。
    pub authorize_ok: bool,
    /// `target_address` 的结果；`None` 表示解析失败。
    pub pod_ip: Option<&'static str>,
    /// connect 时实例是否 Ready。
    pub ready: bool,
    pub get_failure: Option<GetFailure>,
}

impl FakeCore {
    pub fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            authorize_ok: true,
            pod_ip: Some("127.0.0.1"),
            ready: true,
            get_failure: None,
        }
    }

    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().expect("calls lock").clone()
    }

    fn record(&self, call: Call) {
        self.calls.lock().expect("calls lock").push(call);
    }

    fn identity(&self, principal: &SandboxPrincipal) -> (String, String) {
        (
            principal.tenant_id().to_string(),
            principal.key_id().to_string(),
        )
    }
}

pub fn view(sandbox_id: &str, state: SandboxInstanceState) -> SandboxView {
    SandboxView {
        sandbox_id: sandbox_id.to_string(),
        template_id: "base".to_string(),
        daemon_version: "0.6.13".to_string(),
        metadata: Some(r#"{"team":"core"}"#.to_string()),
        state,
        cpu_millicores: 500,
        memory_mib: 1024,
        created_at_us: CREATED_AT_US,
        expires_at_us: Some(EXPIRES_AT_US),
    }
}

pub fn detail(sandbox_id: &str) -> E2bDetail {
    E2bDetail {
        sandbox: view(sandbox_id, SandboxInstanceState::Ready),
        envd_access_token: format!("token-{sandbox_id}"),
    }
}

fn volume(volume_id: &str, name: &str, size_gib: i32) -> SandboxVolumeView {
    SandboxVolumeView {
        volume_id: volume_id.to_string(),
        name: name.to_string(),
        size_gib,
        created_at_us: CREATED_AT_US,
    }
}

#[async_trait]
impl SandboxControl for FakeCore {
    async fn authenticate(&self, api_key: &str) -> Result<SandboxPrincipal, SandboxApiError> {
        self.record(Call::Authenticate(api_key.to_string()));
        if api_key == KEY {
            Ok(SandboxPrincipal::new("tenant-a", "key-1"))
        } else {
            Err(SandboxApiError::Unauthorized)
        }
    }

    async fn kill(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
    ) -> Result<(), SandboxApiError> {
        let (tenant, key) = self.identity(principal);
        self.record(Call::Kill {
            tenant,
            key,
            sandbox: sandbox_id.to_string(),
        });
        Ok(())
    }

    async fn list_templates(&self) -> Result<Vec<SandboxTemplateSummary>, SandboxApiError> {
        Ok(vec![SandboxTemplateSummary {
            template_id: "base".to_string(),
            display_name: Some("Base (runc)".to_string()),
            enabled: true,
            current_revision: 4,
        }])
    }
}

#[async_trait]
impl SandboxE2b for FakeCore {
    async fn create(
        &self,
        principal: &SandboxPrincipal,
        params: &CreateSandboxParams,
    ) -> Result<E2bDetail, SandboxApiError> {
        let (tenant, key) = self.identity(principal);
        self.record(Call::Create {
            tenant,
            key,
            params: params.clone(),
        });
        Ok(detail("sbx-created"))
    }

    async fn get(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
    ) -> Result<E2bDetail, SandboxApiError> {
        let (tenant, key) = self.identity(principal);
        self.record(Call::Get {
            tenant,
            key,
            sandbox: sandbox_id.to_string(),
        });
        match self.get_failure {
            Some(GetFailure::NotFound) => Err(SandboxApiError::NotFound(sandbox_id.to_string())),
            Some(GetFailure::Conflict) => Err(SandboxApiError::Conflict("busy".to_string())),
            Some(GetFailure::Unavailable) => {
                Err(SandboxApiError::Unavailable("pg down".to_string()))
            }
            None => Ok(detail(sandbox_id)),
        }
    }

    async fn connect(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
    ) -> Result<E2bDetail, SandboxApiError> {
        let (tenant, key) = self.identity(principal);
        self.record(Call::Connect {
            tenant,
            key,
            sandbox: sandbox_id.to_string(),
        });
        if self.ready {
            Ok(detail(sandbox_id))
        } else {
            Err(SandboxApiError::InvalidCode(
                shared_types::error_codes::ERR_E2B_NOT_READY,
            ))
        }
    }

    async fn list(
        &self,
        principal: &SandboxPrincipal,
    ) -> Result<Vec<SandboxView>, SandboxApiError> {
        self.record(Call::List {
            tenant: principal.tenant_id().to_string(),
        });
        Ok(vec![
            view("sbx-a", SandboxInstanceState::Ready),
            view("sbx-b", SandboxInstanceState::Initializing),
        ])
    }

    async fn set_timeout(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
        seconds: i64,
    ) -> Result<(), SandboxApiError> {
        let (tenant, key) = self.identity(principal);
        self.record(Call::SetTimeout {
            tenant,
            key,
            sandbox: sandbox_id.to_string(),
            seconds,
        });
        Ok(())
    }
}

#[async_trait]
impl SandboxVolumes for FakeCore {
    async fn create(
        &self,
        principal: &SandboxPrincipal,
        name: &str,
        size_gib: i32,
    ) -> Result<SandboxVolumeView, SandboxApiError> {
        self.record(Call::VolumeCreate {
            tenant: principal.tenant_id().to_string(),
            name: name.to_string(),
            size_gib,
        });
        Ok(volume("vol-1", name, size_gib))
    }

    async fn list(
        &self,
        principal: &SandboxPrincipal,
    ) -> Result<Vec<SandboxVolumeView>, SandboxApiError> {
        self.record(Call::List {
            tenant: principal.tenant_id().to_string(),
        });
        Ok(vec![volume("vol-1", "data", 3)])
    }

    async fn delete(
        &self,
        principal: &SandboxPrincipal,
        volume_id: &str,
    ) -> Result<(), SandboxApiError> {
        self.record(Call::VolumeDelete {
            tenant: principal.tenant_id().to_string(),
            volume: volume_id.to_string(),
        });
        Ok(())
    }
}

#[async_trait]
impl SandboxDataPlane for FakeCore {
    async fn authorize(
        &self,
        selector: DataPlaneSelector<'_>,
        credential: &str,
    ) -> Result<DataPlaneGrant, SandboxApiError> {
        self.record(Call::Authorize {
            sandbox: selector.sandbox_id.to_string(),
            port: selector.port,
            credential: credential.to_string(),
        });
        if !self.authorize_ok {
            return Err(SandboxApiError::Unauthorized);
        }
        Ok(DataPlaneGrant::new(format!("e2b-{}", selector.sandbox_id)))
    }

    async fn target_address(&self, grant: &DataPlaneGrant) -> Result<String, SandboxApiError> {
        self.record(Call::Target {
            grant: grant.pod_name().to_string(),
        });
        match self.pod_ip {
            Some(ip) => Ok(ip.to_string()),
            None => Err(SandboxApiError::Unavailable(
                "pod has no IP address yet".to_string(),
            )),
        }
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
                    hyper_util::rt::TokioIo::new(stream),
                    hyper_util::service::TowerToHyperService::new(router),
                )
                .await;
            });
        }
    });
    address
}

/// 读到 `\\r\\n\\r\\n`，返回头区文本与其后已读到的字节。
pub async fn read_head(stream: &mut TcpStream) -> (String, Vec<u8>) {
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

/// 一次性的 HTTP 假上游：读到一个请求头（及定长的请求体）后原样回 `response`。
/// 返回它的 IP 与端口，以及拿到请求的句柄。
pub async fn http_upstream(
    response: &'static str,
) -> (&'static str, u16, tokio::task::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (head, rest) = read_head(&mut stream).await;
        let content_length = head
            .to_ascii_lowercase()
            .split("\r\n")
            .find_map(|line| line.strip_prefix("content-length: "))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = rest;
        let mut chunk = [0u8; 1024];
        while body.len() < content_length {
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "客户端在请求体结束之前关闭了连接");
            body.extend_from_slice(&chunk[..read]);
        }
        stream.write_all(response.as_bytes()).await.unwrap();
        // 保持连接直到对端关闭，响应体的边界只由 Content-Length 决定
        let _unused = stream.read(&mut chunk).await;
        head
    });
    ("127.0.0.1", port, server)
}

/// 裸 TCP 的 WebSocket 客户端。握手应答之后的第一帧可能和响应头落在同一次 read 里，
/// 所以头区之后读到的字节要留着。
pub struct WsClient {
    pub stream: TcpStream,
    pending: Vec<u8>,
}

impl WsClient {
    pub async fn read_exactly(&mut self, count: usize) -> Vec<u8> {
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

/// 向 `address` 发 WebSocket 升级请求，返回响应头与后续可读的连接。
pub async fn open_websocket(
    address: std::net::SocketAddr,
    target: &str,
    extra: &[(&str, &str)],
) -> (String, WsClient) {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let mut request = format!(
        "GET {target} HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n"
    );
    for (name, value) in extra {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let (head, pending) = read_head(&mut stream).await;
    (head, WsClient { stream, pending })
}

pub async fn unused_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().port()
}
