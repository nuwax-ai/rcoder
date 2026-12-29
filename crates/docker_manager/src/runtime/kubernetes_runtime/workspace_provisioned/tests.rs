use super::*;
use std::time::Duration;

use container_runtime_api::WorkspaceRuntime;
use kube::Config;

use crate::runtime::k8s_pvc::K8sPvcOps;
use crate::runtime::kubernetes_runtime::{KubernetesRuntime, KubernetesRuntimeConfig};
use shared_types::ServiceType;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const GIB: u64 = 1024 * 1024 * 1024;

fn pvc_with_capacity(json: &str) -> PersistentVolumeClaim {
    serde_json::from_str::<PersistentVolumeClaim>(json)
        .unwrap_or_else(|error| panic!("fixture is not a PersistentVolumeClaim: {error}"))
}

#[test]
fn capacity_comes_from_status_not_from_the_request() {
    let pvc = pvc_with_capacity(
        r#"{
            "spec": { "resources": { "requests": { "storage": "50Gi" } } },
            "status": { "capacity": { "storage": "100Gi" } }
        }"#,
    );
    assert_eq!(pvc_capacity(&pvc), Some(100 * GIB));
}

#[test]
fn binary_and_decimal_suffixes_follow_kubernetes_semantics() {
    for (raw, expected) in [
        ("100Gi", 100 * GIB),
        ("1500Mi", 1500 * 1024 * 1024),
        ("1Ti", 1024 * GIB),
        ("100G", 100_000_000_000),
        ("107374182400", 100 * GIB),
    ] {
        let pvc = pvc_with_capacity(&format!(
            r#"{{ "status": {{ "capacity": {{ "storage": "{raw}" }} }} }}"#
        ));
        assert_eq!(pvc_capacity(&pvc), Some(expected), "storage = {raw}");
    }
}

#[test]
fn zero_missing_and_unreadable_capacity_count_as_absent() {
    for (json, because) in [
        (
            r#"{ "status": { "capacity": { "storage": "0" } } }"#,
            "zero capacity",
        ),
        (
            r#"{ "spec": { "resources": { "requests": { "storage": "100Gi" } } } }"#,
            "only a request, no status yet",
        ),
        (r#"{ "status": {} }"#, "status without capacity"),
        (
            r#"{ "status": { "capacity": {} } }"#,
            "capacity without storage",
        ),
        (
            r#"{ "status": { "capacity": { "storage": "about a hundred" } } }"#,
            "unreadable quantity",
        ),
        (
            r#"{ "status": { "capacity": { "storage": "-5Gi" } } }"#,
            "negative capacity",
        ),
    ] {
        assert_eq!(pvc_capacity(&pvc_with_capacity(json)), None, "{because}");
    }
}

// ---- 走真实 `WorkspaceRuntime` 实现的回归 ----
//
// 上面三条只测"一个 PVC 对象怎么读出容量"。从运行时的 trait 方法到那次查询
// 之间还有一整段接线：标识符换成 PVC 名、缓存键、后台查询、结果回到调用方。
// 这一段任何一环断开，调用方拿到的都是"空"而不是报错，只有走一遍才看得出来。

/// 假的 apiserver：对每个请求回同样的状态码和对象，记下请求的路径。第一个
/// 请求不带超时地等；之后 1 秒内没有新请求就收工。
async fn serve_pvc_reads(
    code: u16,
    reply: serde_json::Value,
) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requested = Vec::new();
        let mut first = true;
        loop {
            let accepted = if first {
                first = false;
                Some(listener.accept().await)
            } else {
                tokio::time::timeout(Duration::from_secs(1), listener.accept())
                    .await
                    .ok()
            };
            let Some(Ok((mut stream, _))) = accepted else {
                break;
            };
            let head = read_request_head(&mut stream).await;
            let request_line = head.lines().next().unwrap().to_string();
            let path = request_line.split_whitespace().nth(1).unwrap().to_string();
            assert!(request_line.starts_with("GET "), "{request_line}");
            requested.push(path);
            let reason = if code == 200 { "OK" } else { "Not Found" };
            let body = reply.to_string();
            let head = format!(
                "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(head.as_bytes()).await.unwrap();
        }
        requested
    });
    (format!("http://{address}"), server)
}

/// 读到请求头结束（这里的请求都没有体）。
async fn read_request_head(stream: &mut tokio::net::TcpStream) -> String {
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        let read = stream.read(&mut chunk).await.unwrap();
        assert!(read > 0, "the client closed before a complete request head");
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(offset) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            return String::from_utf8_lossy(&bytes[..offset]).to_string();
        }
    }
}

/// 带真实接线的运行时：申请空间缓存接在一个指向假 apiserver 的客户端上。
async fn runtime_reading_from(api: &str) -> KubernetesRuntime {
    drop(rustls::crypto::ring::default_provider().install_default());
    let client = Client::try_from(Config::new(api.parse().unwrap())).unwrap();
    KubernetesRuntime {
        workspace_provisioned: provisioned_cache(client.clone(), "review-test".to_string()),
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
        event_publisher: Default::default(),
        event_counters: Arc::new(crate::runtime::k8s_event_publisher::PublisherCounters::default()),
    }
}

/// 反复读，直到后台查询把容量写进缓存；到点还没有就返回最后一次读到的值。
async fn wait_for_capacity(
    runtime: &KubernetesRuntime,
    identifier: &str,
    service_type: &ServiceType,
) -> Option<u64> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let value = runtime
            .workspace_provisioned_bytes(identifier, service_type)
            .await
            .unwrap();
        if value.is_some() || tokio::time::Instant::now() >= deadline {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 运行时给 `u1` 的工作区 PVC 发的 GET 请求路径。PVC 名以运行时的命名规则为准
/// （前缀来自配置），这里只钉住"查的正是那块 PVC"。
fn expected_request_path(runtime: &KubernetesRuntime) -> String {
    let pvc_name = runtime
        .workspace_pvc_name("u1", &ServiceType::ComputerAgentRunner)
        .unwrap();
    assert!(pvc_name.ends_with("-u1-workspace"), "{pvc_name}");
    format!("/api/v1/namespaces/review-test/persistentvolumeclaims/{pvc_name}")
}

fn bound_pvc() -> serde_json::Value {
    serde_json::json!({
        "apiVersion":"v1","kind":"PersistentVolumeClaim",
        "metadata":{"name":"rcoder-computer-agent-runner-u1-workspace"},
        "status":{"capacity":{"storage":"100Gi"}}
    })
}

#[tokio::test]
async fn the_runtime_reports_the_capacity_of_the_workspace_pvc() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (api, server) = serve_pvc_reads(200, bound_pvc()).await;
        let runtime = runtime_reading_from(&api).await;
        let expected = expected_request_path(&runtime);
        let computer = ServiceType::ComputerAgentRunner;

        // 冷缓存：这一轮还没有，也不报错。
        assert_eq!(
            runtime
                .workspace_provisioned_bytes("u1", &computer)
                .await
                .unwrap(),
            None
        );
        let capacity = wait_for_capacity(&runtime, "u1", &computer).await;

        // computer 族的另一个类型用的是同一块卷：读的是同一条缓存。
        let shared = runtime
            .workspace_provisioned_bytes("u1", &ServiceType::ComputerNormalProject)
            .await
            .unwrap();
        // 不在范围内的族：不查，也没有值。
        let web = runtime
            .workspace_provisioned_bytes("proj-1", &ServiceType::WebAgentRunner)
            .await
            .unwrap();
        let builder = runtime
            .workspace_provisioned_bytes("app-1", &ServiceType::UserappBuilder)
            .await
            .unwrap();
        // 非法标识符是配置错误：上抛，不拼进 PVC 名去查。
        let rejected = runtime
            .workspace_provisioned_bytes("../u1", &computer)
            .await
            .is_err();

        let requested = server.await.unwrap();
        assert_eq!(
            requested,
            vec![expected],
            "exactly one lookup serves both computer service types"
        );
        assert_eq!(capacity, Some(100 * GIB));
        assert_eq!(shared, Some(100 * GIB));
        assert_eq!((web, builder), (None, None));
        assert!(rejected);
    })
    .await
    .expect("the provisioned-bytes regression must finish within its budget");
}

#[tokio::test]
async fn a_missing_pvc_stays_empty_without_error_or_retry_storms() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let not_found = serde_json::json!({
            "kind":"Status","apiVersion":"v1","status":"Failure",
            "reason":"NotFound","code":404,"message":"not found"
        });
        let (api, server) = serve_pvc_reads(404, not_found).await;
        let runtime = runtime_reading_from(&api).await;
        let expected = expected_request_path(&runtime);
        let computer = ServiceType::ComputerAgentRunner;

        assert_eq!(
            runtime
                .workspace_provisioned_bytes("u1", &computer)
                .await
                .unwrap(),
            None
        );
        // 退避窗口内反复读：每次都是"空"，但不会再去查。
        let after = wait_for_capacity(&runtime, "u1", &computer).await;

        let requested = server.await.unwrap();
        assert_eq!(
            requested,
            vec![expected],
            "a failed lookup backs off instead of being retried on every read"
        );
        assert_eq!(after, None);
    })
    .await
    .expect("the missing-PVC regression must finish within its budget");
}
