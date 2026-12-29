//! 普通 agent 的 per-pod Service 在创建流程里的复用规则（重启确认旧计算退出后，
//! 残留的 Service 会原样留给创建流程）：只复用归属、selector、类型、终止状态都
//! 与期望一致的对象；缺端口或 targetPort 偏移的在同一个对象上条件修复。
use super::*;
use crate::runtime::kubernetes_runtime::KubernetesRuntimeConfig;
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const IDENTIFIER: &str = "owner";
const NAMESPACE: &str = "svc-test";

fn family() -> ServiceType {
    ServiceType::ComputerAgentRunner
}

fn runtime(client: kube::Client) -> KubernetesRuntime {
    KubernetesRuntime {
        client,
        namespace: NAMESPACE.into(),
        config: KubernetesRuntimeConfig {
            namespace: NAMESPACE.into(),
            cluster_domain: "cluster.local".into(),
            pod_ttl_seconds: None,
            image_pull_secret: None,
            service_account_name: "test".into(),
            nfs_server: "unused".into(),
            nfs_path: "/unused".into(),
            storage_class: "unused".into(),
            access_mode: "ReadWriteMany".into(),
            docker_manager_config: Default::default(),
            kubernetes_config: Default::default(),
            execution_authority: "test".into(),
        },
        pod_cache: Default::default(),
        subvolume_path_cache: Default::default(),
        workspace_exists_cache: Default::default(),
        workspace_provisioned: Default::default(),
        event_publisher: Default::default(),
        event_counters: Arc::new(crate::runtime::k8s_event_publisher::PublisherCounters::default()),
    }
}

fn deploy_host() -> bool {
    shared_types::is_deploy_host()
}

/// The Service type creation writes in this build: NodePort on a deploy host,
/// ClusterIP otherwise.
fn service_type() -> &'static str {
    if deploy_host() {
        "NodePort"
    } else {
        "ClusterIP"
    }
}

/// An owned ordinary-agent Service exactly as creation writes it, with every
/// port the API server would have allocated by now.
fn owned_service(name: &str) -> serde_json::Value {
    let mut ports = agent_service_ports(&family());
    if deploy_host() {
        for (index, port) in ports.iter_mut().enumerate() {
            port.node_port = Some(31000 + index as i32);
        }
    }
    serde_json::json!({
        "apiVersion":"v1", "kind":"Service",
        "metadata":{"namespace":NAMESPACE, "name":name, "uid":"kept-uid", "resourceVersion":"7",
            "labels": build_standard_labels(IDENTIFIER, &family()),
            "creationTimestamp":"2026-10-01T00:00:00Z"},
        "spec":{"type":service_type(), "clusterIP":"10.0.0.7",
            "selector": build_selector_labels(IDENTIFIER, &family()),
            "ports": ports}
    })
}

/// The API server allocates a nodePort for every port a NodePort Service
/// declares and none has been handed out for yet.
fn allocate_node_ports(object: &mut serde_json::Value) {
    if object["spec"]["type"] != "NodePort" {
        return;
    }
    for (index, port) in object["spec"]["ports"]
        .as_array_mut()
        .expect("declared ports")
        .iter_mut()
        .enumerate()
    {
        if port.get("nodePort").is_none() {
            port["nodePort"] = (32000 + index as i32).into();
        }
    }
}

fn expected_ports() -> Vec<i32> {
    agent_service_ports(&family())
        .iter()
        .map(|port| port.port)
        .collect()
}

struct Served {
    address: std::net::SocketAddr,
    objects: Arc<Mutex<Vec<serde_json::Value>>>,
    writes: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Served {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// 回环 API 夹具：按名字应答 Service 的 GET / PATCH / POST，记录每个写请求。
async fn serve(initial: Vec<serde_json::Value>) -> Served {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let objects = Arc::new(Mutex::new(initial));
    let writes = Arc::new(Mutex::new(Vec::new()));
    let (live, recorded) = (objects.clone(), writes.clone());
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let reply = {
                let mut bytes = Vec::new();
                let mut buffer = [0u8; 4096];
                let (method_path, body) = loop {
                    let count = stream.read(&mut buffer).await.unwrap();
                    assert!(count > 0, "client closed before the request was complete");
                    bytes.extend_from_slice(&buffer[..count]);
                    if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&bytes[..end]).to_string();
                        let length = headers
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|value| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if bytes.len() >= end + 4 + length {
                            let head = headers.lines().next().unwrap().to_owned();
                            break (
                                head.split_whitespace()
                                    .take(2)
                                    .collect::<Vec<_>>()
                                    .join(" ")
                                    .trim_end_matches('?')
                                    .to_owned(),
                                bytes[end + 4..end + 4 + length].to_vec(),
                            );
                        }
                    }
                };
                let body: serde_json::Value = if body.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::from_slice(&body).unwrap()
                };
                let name = method_path.split("/services/").nth(1).map(str::to_owned);
                let mut live = live.lock().unwrap();
                let found = name.as_ref().and_then(|name| {
                    live.iter()
                        .position(|object| object["metadata"]["name"] == *name)
                });
                if method_path.starts_with("GET ") {
                    match found.map(|index| live[index].clone()) {
                        Some(object) => (200, object),
                        None => (
                            404,
                            serde_json::json!({"apiVersion":"v1","kind":"Status","code":404,"reason":"NotFound"}),
                        ),
                    }
                } else {
                    recorded
                        .lock()
                        .unwrap()
                        .push((method_path.clone(), body.clone()));
                    if method_path.starts_with("PATCH ") {
                        let object = &mut live[found.expect("patched Service exists")];
                        assert_eq!(body["metadata"]["uid"], object["metadata"]["uid"]);
                        assert_eq!(
                            body["metadata"]["resourceVersion"],
                            object["metadata"]["resourceVersion"]
                        );
                        if let Some(ports) = body["spec"].get("ports") {
                            object["spec"]["ports"] = ports.clone();
                        }
                        if let Some(kind) = body["spec"].get("type") {
                            object["spec"]["type"] = kind.clone();
                        }
                        allocate_node_ports(object);
                        let revision = object["metadata"]["resourceVersion"]
                            .as_str()
                            .unwrap()
                            .parse::<u32>()
                            .unwrap()
                            + 1;
                        object["metadata"]["resourceVersion"] = revision.to_string().into();
                        (200, object.clone())
                    } else {
                        assert!(method_path.starts_with("POST "), "{method_path}");
                        assert!(found.is_none(), "created only when absent");
                        let mut created = body.clone();
                        created["apiVersion"] = "v1".into();
                        created["kind"] = "Service".into();
                        created["metadata"]["namespace"] = NAMESPACE.into();
                        created["metadata"]["uid"] = "created-uid".into();
                        created["metadata"]["resourceVersion"] = "1".into();
                        allocate_node_ports(&mut created);
                        live.push(created.clone());
                        (201, created)
                    }
                }
            };
            let body = reply.1.to_string();
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 {} Reply\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        reply.0,
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }
    });
    Served {
        address,
        objects,
        writes,
        server,
    }
}

/// The per-pod Service name creation derives for this identifier.
async fn service_name() -> String {
    let (_, runtime) = served_with(Vec::new()).await;
    runtime.agent_service_name(IDENTIFIER, &family()).unwrap()
}

async fn served_with(initial: Vec<serde_json::Value>) -> (Served, KubernetesRuntime) {
    drop(rustls::crypto::ring::default_provider().install_default());
    let served = serve(initial).await;
    let mut config = kube::Config::new(format!("http://{}", served.address).parse().unwrap());
    config.default_retry = false;
    let runtime = runtime(kube::Client::try_from(config).unwrap());
    (served, runtime)
}

/// A change that makes an owned Service unusable as it is.
type Damage = fn(&mut serde_json::Value);

fn is_conflict(result: &ContainerRuntimeResult<()>) -> bool {
    matches!(result, Err(ContainerRuntimeError::Conflict(_)))
}

/// Only a Service that is ours and routes exactly like a freshly created one
/// is reused. Anything else is a conflict on the creation path instead of a
/// silently kept wrong route.
#[tokio::test]
async fn ordinary_create_reuses_only_a_compatible_owned_service() {
    fn drop_identifier(service: &mut serde_json::Value) {
        service["spec"]["selector"]
            .as_object_mut()
            .unwrap()
            .shift_remove("rcoder.io/identifier");
    }
    fn extra_selector_key(service: &mut serde_json::Value) {
        service["spec"]["selector"]["app.kubernetes.io/version"] = "v1".into();
    }
    fn foreign_manager(service: &mut serde_json::Value) {
        service["metadata"]["labels"]["app.kubernetes.io/managed-by"] = "someone-else".into();
    }
    fn other_identifier(service: &mut serde_json::Value) {
        service["metadata"]["labels"]["rcoder.io/identifier"] = "other".into();
    }
    fn other_family(service: &mut serde_json::Value) {
        service["metadata"]["labels"]["rcoder.io/service-type"] =
            ServiceType::UserappBuilder.to_string().into();
    }
    fn terminating(service: &mut serde_json::Value) {
        service["metadata"]["deletionTimestamp"] = "2026-12-02T00:00:00Z".into();
    }
    fn external_name(service: &mut serde_json::Value) {
        service["spec"] = serde_json::json!({"type":"ExternalName","externalName":"wrong.invalid"});
    }
    fn headless(service: &mut serde_json::Value) {
        service["spec"]["clusterIP"] = "None".into();
    }
    fn load_balancer(service: &mut serde_json::Value) {
        service["spec"]["type"] = "LoadBalancer".into();
    }

    let cases: &[(&str, Option<Damage>)] = &[
        ("compatible", None),
        ("selector misses a key", Some(drop_identifier)),
        ("selector has an extra key", Some(extra_selector_key)),
        ("another manager owns it", Some(foreign_manager)),
        ("it belongs to another identifier", Some(other_identifier)),
        ("it belongs to another family", Some(other_family)),
        ("it is terminating", Some(terminating)),
        ("it is an ExternalName route", Some(external_name)),
        ("it is headless", Some(headless)),
        ("it is a LoadBalancer", Some(load_balancer)),
    ];
    let name = service_name().await;
    for (label, damage) in cases {
        let mut service = owned_service(&name);
        if let Some(damage) = damage {
            damage(&mut service);
        }
        let (served, runtime) = served_with(vec![service]).await;
        let result = runtime.create_agent_service(IDENTIFIER, &family()).await;
        assert_eq!(
            is_conflict(&result),
            damage.is_some(),
            "{label}: {:?}",
            result.as_ref().err()
        );
        assert!(
            served.writes.lock().unwrap().is_empty(),
            "{label}: reuse and rejection both write nothing"
        );
        assert_eq!(
            served.objects.lock().unwrap()[0]["metadata"]["uid"],
            "kept-uid"
        );
    }
}

/// A compatible older Service that lacks ports or aims a port at the wrong
/// target is repaired on the same object: missing ports are added, stale
/// targets corrected, and everything else (UID, extra ports, allocated
/// nodePorts) kept.
#[tokio::test]
async fn ordinary_create_repairs_missing_ports_and_stale_targets_in_place() {
    let mut service = owned_service(&service_name().await);
    let mut ports = agent_service_ports(&family());
    // Keep only http; break the gRPC target; add a port the platform never declares.
    let mut http = ports.remove(0);
    http.node_port = Some(31001);
    let mut grpc = ports.remove(0);
    grpc.target_port = Some(IntOrString::Int(1));
    let extra = ServicePort {
        name: Some("extra".into()),
        port: 9999,
        target_port: Some(IntOrString::Int(9999)),
        protocol: Some("TCP".into()),
        node_port: Some(31234),
        ..Default::default()
    };
    service["spec"]["ports"] = serde_json::json!([http, grpc, extra]);
    let (served, runtime) = served_with(vec![service]).await;

    runtime
        .create_agent_service(IDENTIFIER, &family())
        .await
        .unwrap();
    {
        let writes = served.writes.lock().unwrap();
        assert_eq!(writes.len(), 1, "one conditional repair: {writes:?}");
        let (request, body) = &writes[0];
        assert!(request.starts_with("PATCH "), "{request}");
        assert_eq!(body["metadata"]["uid"], "kept-uid");
        assert_eq!(body["metadata"]["resourceVersion"], "7");
    }
    let repaired = served.objects.lock().unwrap()[0].clone();
    assert_eq!(
        repaired["metadata"]["uid"], "kept-uid",
        "the Service is kept, not replaced"
    );
    let ports = repaired["spec"]["ports"].as_array().unwrap();
    let port = |name: &str| {
        ports
            .iter()
            .find(|port| port["name"] == name)
            .unwrap_or_else(|| panic!("{name} missing: {ports:?}"))
    };
    for expected in agent_service_ports(&family()) {
        let current = port(expected.name.as_deref().unwrap());
        assert_eq!(current["port"], expected.port);
        assert_eq!(current["targetPort"], expected.port, "{:?}", expected.name);
    }
    assert_eq!(
        port("http")["nodePort"],
        31001,
        "allocated nodePorts are kept"
    );
    assert_eq!(
        port("extra")["port"],
        9999,
        "ports the platform never declared are kept"
    );
    assert_eq!(port("extra")["nodePort"], 31234);
    assert_eq!(ports.len(), expected_ports().len() + 1);
    assert_eq!(repaired["spec"]["type"], service_type());

    // Converged: the next creation reuses it without writing again.
    runtime
        .create_agent_service(IDENTIFIER, &family())
        .await
        .unwrap();
    assert_eq!(served.writes.lock().unwrap().len(), 1);
}

/// Validation guards reuse; a missing Service is still created.
#[tokio::test]
async fn ordinary_create_still_creates_a_missing_service() {
    let (served, runtime) = served_with(Vec::new()).await;
    runtime
        .create_agent_service(IDENTIFIER, &family())
        .await
        .unwrap();
    let writes = served.writes.lock().unwrap();
    assert_eq!(writes.len(), 1);
    assert!(writes[0].0.starts_with("POST "), "{}", writes[0].0);
    assert_eq!(
        writes[0].1["spec"]["selector"],
        serde_json::to_value(build_selector_labels(IDENTIFIER, &family())).unwrap()
    );
    assert_eq!(writes[0].1["spec"]["ports"].as_array().unwrap().len(), 6);
}
