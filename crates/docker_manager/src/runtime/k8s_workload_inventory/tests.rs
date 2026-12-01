use std::sync::{Arc, Mutex};

use super::*;
use crate::runtime::kubernetes_runtime::KubernetesRuntimeConfig;

fn runtime(client: kube::Client) -> KubernetesRuntime {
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

fn offline_runtime() -> KubernetesRuntime {
    drop(rustls::crypto::ring::default_provider().install_default());
    runtime(
        kube::Client::try_from(kube::Config::new("http://127.0.0.1:1".parse().unwrap())).unwrap(),
    )
}

fn statefulset(json: serde_json::Value) -> StatefulSet {
    serde_json::from_value(json).expect("StatefulSet")
}

fn runner(name: &str) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": "apps/v1", "kind": "StatefulSet",
        "metadata": {
            "name": name,
            "uid": format!("uid-{name}"),
            "creationTimestamp": "2026-11-01T02:03:04Z",
            "labels": {
                "app.kubernetes.io/managed-by": "rcoder-runtime",
                "rcoder.io/service-type": "computer-agent-runner",
                "rcoder.io/identifier": "7"
            }
        },
        "spec": { "replicas": 1, "template": { "spec": { "containers": [
            {"name": "log-shipper", "image": "shipper:1"},
            {"name": "agent", "image": "registry/runner:0.1.490",
             "resources": {
                "limits": {"cpu": "2", "memory": "8Gi", "ephemeral-storage": "10Gi"},
                "requests": {"cpu": "50m", "memory": "1Gi", "ephemeral-storage": "512Mi"}
             },
             "env": [
                {"name": "PROJECT_ID", "value": "proj-1"},
                {"name": "USER_ID", "value": "7"},
                {"name": "TENANT_ID", "value": ""},
                {"name": "SPACE_ID", "value": "836"},
                {"name": "RUST_LOG", "value": "info"}
             ]}
        ]}}},
        "status": {"readyReplicas": 1}
    })
}

fn limits(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect()
}

async fn check(current: &[(&str, &str)], resolved: &ServiceResourceLimits) -> Result<(), String> {
    let workload = ManagedWorkload {
        limits: limits(current),
        ..workload_from_statefulset(
            &statefulset(runner("rcoder-computer-agent-runner-7")),
            ServiceType::ComputerAgentRunner,
            "7",
            "registry/runner:0.1.495".into(),
        )
    };
    offline_runtime().verify_preserved_limits_inner(&workload, resolved)
}

#[test]
fn statefulset_maps_to_the_agent_container_template() {
    let sts = statefulset(runner("rcoder-computer-agent-runner-7"));

    let workload = workload_from_statefulset(
        &sts,
        ServiceType::ComputerAgentRunner,
        "7",
        "registry/runner:0.1.495".into(),
    );

    assert_eq!(workload.name, "rcoder-computer-agent-runner-7");
    assert_eq!(workload.uid, "uid-rcoder-computer-agent-runner-7");
    assert_eq!(workload.service_type, ServiceType::ComputerAgentRunner);
    assert_eq!(workload.identifier, "7");
    assert_eq!((workload.replicas, workload.ready_replicas), (1, 1));
    assert!(workload.running());
    assert_eq!(workload.image, "registry/runner:0.1.490");
    assert_eq!(workload.desired_image, "registry/runner:0.1.495");
    assert!(workload.drifted());
    assert_eq!(
        workload.limits,
        limits(&[
            ("cpu", "2"),
            ("memory", "8Gi"),
            ("ephemeral-storage", "10Gi")
        ])
    );
    assert_eq!(workload.requests["memory"], "1Gi");
    assert_eq!(
        workload.identity_env,
        [
            ("PROJECT_ID".to_string(), "proj-1".to_string()),
            ("SPACE_ID".to_string(), "836".to_string()),
            ("USER_ID".to_string(), "7".to_string()),
        ]
        .into_iter()
        .collect()
    );
    assert_eq!(
        workload.created_at,
        Some("2026-11-01T02:03:04Z".parse::<DateTime<Utc>>().unwrap())
    );
}

#[test]
fn a_recreated_statefulset_is_told_apart_by_uid() {
    // 删掉重建的同名对象：名字、身份、镜像、规格、创建时间全都一样，只有 UID 不同。
    let mut recreated = runner("rcoder-computer-agent-runner-7");
    recreated["metadata"]["uid"] = serde_json::json!("uid-after-recreation");
    let convert = |json: serde_json::Value| {
        workload_from_statefulset(
            &statefulset(json),
            ServiceType::ComputerAgentRunner,
            "7",
            "registry/runner:0.1.495".into(),
        )
    };
    let before = convert(runner("rcoder-computer-agent-runner-7"));
    let after = convert(recreated);

    assert_ne!(before, after);
    let mut same_except_uid = after.clone();
    same_except_uid.uid = before.uid.clone();
    assert_eq!(same_except_uid, before);
}

#[test]
fn computer_family_label_keeps_its_representative_and_stopped_is_not_running() {
    let mut json = runner("rcoder-app-builder-9");
    json["metadata"]["labels"]["rcoder.io/service-type"] = "user-app-builder".into();
    json["metadata"]["labels"]["rcoder.io/identifier"] = "app-9".into();
    json["spec"]["replicas"] = serde_json::json!(0);
    json["status"] = serde_json::Value::Null;

    let workload = workload_from_statefulset(
        &statefulset(json),
        ServiceType::UserappBuilder,
        "app-9",
        "registry/runner:0.1.495".into(),
    );

    assert_eq!(workload.service_type, ServiceType::UserappBuilder);
    assert_eq!(workload.identifier, "app-9");
    assert!(!workload.running());
    assert_eq!(workload.ready_replicas, 0);
}

#[test]
fn statefulset_without_agent_container_has_no_template_to_read() {
    let mut json = runner("rcoder-computer-agent-runner-7");
    json["spec"]["template"]["spec"]["containers"]
        .as_array_mut()
        .unwrap()
        .retain(|container| container["name"] != "agent");

    assert!(agent_container(&statefulset(json)).is_none());
}

#[tokio::test]
async fn limits_round_trip_through_the_creation_mapping() {
    let resolved = ServiceResourceLimits {
        cpu: Some(2.0),
        memory: Some(8.0 * 1024.0 * 1024.0 * 1024.0),
        swap: Some(17_179_869_184.0),
        storage_size: Some("10Gi".into()),
        ephemeral_storage_limit: Some("10Gi".into()),
    };

    check(
        &[
            ("cpu", "2"),
            ("memory", "8Gi"),
            ("ephemeral-storage", "10Gi"),
        ],
        &resolved,
    )
    .await
    .unwrap();
    // 写法不同、数值相同的现有 limits 同样通过。
    let without_ephemeral = ServiceResourceLimits {
        cpu: Some(2.0),
        memory: Some(8.0 * 1024.0 * 1024.0 * 1024.0),
        ..Default::default()
    };
    check(
        &[("cpu", "2000m"), ("memory", "8589934592")],
        &without_ephemeral,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn limits_created_before_the_request_policy_change_are_still_accepted() {
    // requests 不在比较之列：重启后按平台当前策略重算。
    let mut json = runner("rcoder-computer-agent-runner-7");
    json["spec"]["template"]["spec"]["containers"][1]["resources"]["requests"]["memory"] =
        serde_json::json!("64Mi");
    let workload = workload_from_statefulset(
        &statefulset(json),
        ServiceType::ComputerAgentRunner,
        "7",
        String::new(),
    );

    offline_runtime()
        .verify_preserved_limits_inner(&workload, &workload.resource_limits())
        .unwrap();
}

#[tokio::test]
async fn limits_the_creation_mapping_cannot_reproduce_are_rejected() {
    let exact = ServiceResourceLimits {
        cpu: Some(2.0),
        memory: Some(8.0 * 1024.0 * 1024.0 * 1024.0),
        ..Default::default()
    };
    // 内存按 Mi 取整：不是整 Mi 的现有值重建后会变。
    let error = check(&[("cpu", "2"), ("memory", "500M")], &exact)
        .await
        .unwrap_err();
    assert!(
        error.contains("would change the container limits"),
        "{error}"
    );

    // 现有没有内存上限，重建会补上配置默认值。
    let error = check(&[("cpu", "2")], &exact).await.unwrap_err();
    assert!(
        error.contains("would change the container limits"),
        "{error}"
    );

    // 创建映射不认识的资源项无法由 ServiceResourceLimits 表达。
    let error = check(
        &[("cpu", "2"), ("memory", "8Gi"), ("hugepages-2Mi", "1Gi")],
        &exact,
    )
    .await
    .unwrap_err();
    assert!(
        error.contains("would change the container limits"),
        "{error}"
    );
}

/// 单请求的假 API Server：返回预置的列表 JSON，并记下请求行。
async fn serve_list(response: serde_json::Value) -> (kube::Client, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0u8; 4096];
            let head = loop {
                let count = stream.read(&mut chunk).await.unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
                if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                    break String::from_utf8_lossy(&bytes[..end]).into_owned();
                }
            };
            seen.lock()
                .unwrap()
                .push(head.lines().next().unwrap().to_string());
            let body = response.to_string();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    drop(rustls::crypto::ring::default_provider().install_default());
    let client = kube::Client::try_from(kube::Config::new(
        format!("http://{address}").parse().unwrap(),
    ))
    .unwrap();
    (client, requests)
}

#[tokio::test]
async fn listing_reads_managed_statefulsets_with_an_agent_container() {
    let mut unmanaged = runner("foreign-runner");
    unmanaged["metadata"]["labels"]
        .as_object_mut()
        .unwrap()
        .remove("app.kubernetes.io/managed-by");
    let mut sidecar_only = runner("rcoder-computer-agent-runner-8");
    sidecar_only["spec"]["template"]["spec"]["containers"]
        .as_array_mut()
        .unwrap()
        .retain(|container| container["name"] != "agent");
    let (client, requests) = serve_list(serde_json::json!({
        "apiVersion": "apps/v1", "kind": "StatefulSetList",
        "metadata": {"resourceVersion": "1"},
        "items": [runner("rcoder-computer-agent-runner-7"), unmanaged, sidecar_only]
    }))
    .await;

    let k8s = runtime(client);
    let workloads = k8s.list_agent_workloads_inner().await.unwrap();

    let first = requests.lock().unwrap().first().cloned().unwrap();
    let target = first
        .strip_prefix("GET ")
        .and_then(|rest| rest.strip_suffix(" HTTP/1.1"))
        .unwrap()
        .replace("%2F", "/")
        .replace("%3D", "=");
    assert!(
        target.starts_with("/apis/apps/v1/namespaces/review-test/statefulsets?"),
        "{target}"
    );
    assert!(
        target.ends_with("labelSelector=app.kubernetes.io/managed-by=rcoder-runtime"),
        "{target}"
    );
    assert_eq!(
        workloads.len(),
        1,
        "unmanaged and agent-less objects stay out"
    );
    assert_eq!(workloads[0].name, "rcoder-computer-agent-runner-7");
    assert_eq!(
        workloads[0].desired_image,
        offline_runtime().select_image(&ServiceType::ComputerAgentRunner)
    );
}

#[tokio::test]
async fn listing_refuses_a_partial_page() {
    let (client, _) = serve_list(serde_json::json!({
        "apiVersion": "apps/v1", "kind": "StatefulSetList",
        "metadata": {"continue": "next-page"},
        "items": [runner("rcoder-computer-agent-runner-7")]
    }))
    .await;

    let error = runtime(client)
        .list_agent_workloads_inner()
        .await
        .expect_err("a partial list is not a usable inventory");

    assert!(
        error.to_string().contains("incomplete StatefulSet list"),
        "{error}"
    );
}

#[tokio::test]
async fn listing_reports_api_failures() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = [0u8; 4096];
        let mut head = Vec::new();
        loop {
            let count = stream.read(&mut buffer).await.unwrap();
            assert!(count > 0);
            head.extend_from_slice(&buffer[..count]);
            if head.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        stream
            .write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: 20\r\nConnection: close\r\n\r\n{\"kind\":\"Status\"}\n",
            )
            .await
            .unwrap();
    });
    drop(rustls::crypto::ring::default_provider().install_default());
    let client = kube::Client::try_from(kube::Config::new(
        format!("http://{address}").parse().unwrap(),
    ))
    .unwrap();

    let error = runtime(client)
        .list_agent_workloads_inner()
        .await
        .expect_err("an API failure is reported");

    assert!(error.to_string().contains("list StatefulSets"), "{error}");
}
