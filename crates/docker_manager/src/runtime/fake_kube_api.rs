//! 测试用的假 K8s API：真实 `kube::Client` 连到本地 TCP 应答器，由用例按请求逐条断言与应答。

use crate::runtime::kubernetes_runtime::{KubernetesRuntime, KubernetesRuntimeConfig};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// 指向给定 client 的运行时夹具（命名空间 `review-test`）。
pub(crate) fn runtime(client: kube::Client) -> KubernetesRuntime {
    KubernetesRuntime {
        client,
        namespace: "review-test".into(),
        config: KubernetesRuntimeConfig {
            namespace: "review-test".into(),
            cluster_domain: "cluster.local".into(),
            pod_ttl_seconds: None,
            image_pull_secret: None,
            service_account_name: "test".into(),
            nfs_server: "unused".into(),
            nfs_path: "/unused".into(),
            storage_class: "unused".into(),
            access_mode: "ReadWriteOnce".into(),
            docker_manager_config: Default::default(),
            kubernetes_config: Default::default(),
            execution_authority: "k8s:test".into(),
        },
        pod_cache: Default::default(),
        subvolume_path_cache: Default::default(),
        workspace_exists_cache: Default::default(),
        workspace_provisioned: Default::default(),
        event_publisher: Default::default(),
        event_counters: Arc::new(crate::runtime::k8s_event_publisher::PublisherCounters::default()),
    }
}

/// 明文 HTTP 端点 `http://{address}` 上的 client。
pub(crate) fn client(address: std::net::SocketAddr) -> kube::Client {
    drop(rustls::crypto::ring::default_provider().install_default());
    let config = kube::Config::new(format!("http://{address}").parse().expect("URI"));
    kube::Client::try_from(config).expect("client")
}

/// 读完整一条请求（头 + `Content-Length` 正文），返回（请求头文本, 正文）。
pub(crate) async fn read_request(stream: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    let (head, offset, length) = loop {
        let count = stream.read(&mut chunk).await.expect("read");
        assert!(count > 0);
        bytes.extend_from_slice(&chunk[..count]);
        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&bytes[..end]).into_owned();
            let length = head
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().expect("length"))
                })
                .unwrap_or(0);
            break (head, end + 4, length);
        }
    };
    while bytes.len() < offset + length {
        let count = stream.read(&mut chunk).await.expect("body");
        assert!(count > 0);
        bytes.extend_from_slice(&chunk[..count]);
    }
    bytes.drain(..offset);
    (head, bytes)
}

/// 回一条 JSON 响应并关闭连接。
pub(crate) async fn respond(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    body: &serde_json::Value,
) {
    let body = serde_json::to_vec(body).expect("reply");
    stream
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .expect("headers");
    stream.write_all(&body).await.expect("reply");
}
