//! 集成测试共用的小工具：临时端口的标记上游、手写的 HTTP 客户端、代理配置。
//!
//! 端口一律让内核分配（绑 `127.0.0.1:0`）；确实要事先定好的，在本文件末尾登记一个常量。
//! 写死的端口不可靠：`46000` 这类数落在 Linux 的临时端口范围里（默认 32768–60999），别的进程
//! 发起回环连接时内核可能把它分出去当源端口，那条连接还在时 `bind` 就报 `Address already in use`，
//! 对端先关的话它的 TIME_WAIT 还会接着挡到一分钟期满（GitHub 的 runner 上偶发过两次）。
//! macOS 的临时端口范围是 49152 以上，所以本地从来复现不出来。
//!
//! 另一条规矩：代理的配置一个进程只能注册一次（`init` 首次生效，之后的调用被忽略），而每个
//! 集成测试文件就是一个进程——所以一个文件里只放一个会 `init` 的用例。`cargo test` 把同一个
//! 文件里的用例放在同一个进程里跑，放两个就会互相拿错配置；nextest 每个用例一个进程，看不出来。

#![allow(dead_code)]

use file_server_proxy::{FileServerProxyConfig, RoutePolicy};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// 请求头最多读这么多：对端一直不发空行也不能无限读。
const HEAD_LIMIT: usize = 64 * 1024;

/// 测试用的代理配置：只听回环、无令牌、`TsFirst`，上游是两个本机端口。
pub fn config(
    listen_port: u16,
    rust_upstream_port: u16,
    ts_upstream_port: u16,
) -> FileServerProxyConfig {
    FileServerProxyConfig {
        auth_token: None,
        public_bind_declared: false,
        listen_host: "127.0.0.1".to_string(),
        listen_port,
        rust_upstream_port,
        ts_upstream_port,
        policy: RoutePolicy::TsFirst,
        coordinated_dev_lifecycle: false,
        computer_domain_requires_rust: true,
        role: file_server_proxy::ProxyRole::MainInstance,
        upstream_response_timeout_secs: file_server_proxy::DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_SECS,
        response_body_idle_secs: file_server_proxy::DEFAULT_RESPONSE_BODY_IDLE_SECS,
    }
}

/// 一个标记上游：对任何请求回 200，正文是 `{marker} probes=[…]`，回显 `x-probe` 的全部出现值。
/// 活到测试的运行时结束。
pub struct MarkerUpstream {
    pub port: u16,
}

impl MarkerUpstream {
    pub async fn start(marker: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind upstream");
        let port = listener.local_addr().expect("upstream address").port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let head = read_head(&mut stream).await;
                    let probes: Vec<&str> = head
                        .lines()
                        .filter_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("x-probe").then(|| value.trim())
                        })
                        .collect();
                    let body = format!("{marker} probes=[{}]", probes.join(","));
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _unused = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        Self { port }
    }
}

/// 读到请求头结束（空行）为止；对端先关、或超过上限也停。
/// 只读一次是不够的：请求头分几个 TCP 段到达时，后到的头会漏掉。
async fn read_head(stream: &mut TcpStream) -> String {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let read = stream.read(&mut buffer).await.unwrap_or(0);
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read]);
        let head_complete = bytes.windows(4).any(|window| window == b"\r\n\r\n");
        if head_complete || bytes.len() >= HEAD_LIMIT {
            break;
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// 手写的 HTTP 客户端（不引入额外依赖）：向本机 `port` 发一个 GET，读到对端关闭，
/// 返回完整响应文本。
pub async fn http_get(port: u16, path: &str, headers: &[(&str, &str)]) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect proxy");
    let mut request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await.expect("send");
    let mut response = String::new();
    stream.read_to_string(&mut response).await.expect("recv");
    response
}

/// `try_start` 返回的监听地址（`127.0.0.1:<端口>`）里的端口。
pub fn proxy_port(address: &str) -> u16 {
    let port = address
        .rsplit_once(':')
        .expect("host:port")
        .1
        .parse::<u16>()
        .expect("port");
    assert_ne!(port, 0, "返回的应是真实端口，不是 :0");
    port
}

/// 需要事先定好的端口（生产就是这么配的）。两条规矩：
///
/// - 取 32768 以下：Linux 的临时端口范围是 32768–60999、macOS 是 49152 以上，范围之外的数不会被
///   别的进程的连接和临时监听拿去。
/// - 每个测试文件用自己的数：nextest 并行跑这些文件，共用一个数会互相挡住。"探测到空着再放开、
///   随后用"也不行——两个文件会同时探测成功，而代理的配置一个进程只能注册一次，撞上了换不了端口。
///
/// 加新的用例时在这里登记一个没用过的数。
/// `split_integration` 的代理监听端口；别的文件不要监听它。
pub const SPLIT_PROXY_PORT: u16 = 20600;
/// `in_process_integration` 里"上游不存在"的端口：那个文件不会去监听它，别的文件也不要。
pub const IN_PROCESS_UNLISTENED_UPSTREAM_PORT: u16 = 20601;
