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
    let (client, requests) = serve_routes(vec![
        (
            "/statefulsets",
            (
                200,
                serde_json::json!({
                    "apiVersion": "apps/v1", "kind": "StatefulSetList",
                    "metadata": {"resourceVersion": "1"},
                    "items": [runner("rcoder-computer-agent-runner-7"), unmanaged, sidecar_only]
                }),
            ),
        ),
        (
            "/deployments",
            (
                200,
                serde_json::json!({
                    "apiVersion": "apps/v1", "kind": "DeploymentList", "items": []
                }),
            ),
        ),
    ])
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

// ---------------------------------------------------------------------------
// 清单纳入 Deployment、单读、PVC 身份、环境变量差异
// ---------------------------------------------------------------------------

type Reply = (u16, serde_json::Value);

/// 按路径分派的假 API Server：请求行里第一个命中的关键字决定回复，都没命中回 404。
async fn serve_routes(
    routes: Vec<(&'static str, Reply)>,
) -> (kube::Client, Arc<Mutex<Vec<String>>>) {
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
            let line = head.lines().next().unwrap().to_string();
            seen.lock().unwrap().push(line.clone());
            let reply = routes
                .iter()
                .find(|(needle, _)| line.contains(needle))
                .map(|(_, reply)| reply.clone())
                .unwrap_or((
                    404u16,
                    serde_json::json!({
                        "kind": "Status", "apiVersion": "v1", "status": "Failure",
                        "reason": "NotFound", "code": 404
                    }),
                ));
            let reason = if reply.0 == 200 { "OK" } else { "Not Found" };
            let body = reply.1.to_string();
            let text = format!(
                "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                reply.0,
                body.len()
            );
            stream.write_all(text.as_bytes()).await.unwrap();
        }
    });
    drop(rustls::crypto::ring::default_provider().install_default());
    let client = kube::Client::try_from(kube::Config::new(
        format!("http://{address}").parse().unwrap(),
    ))
    .unwrap();
    (client, requests)
}

fn target(line: &str) -> String {
    line.strip_prefix("GET ")
        .and_then(|rest| rest.strip_suffix(" HTTP/1.1"))
        .unwrap()
        .replace("%2F", "/")
        .replace("%3D", "=")
}

fn deployment(name: &str, app_id: &str) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": "apps/v1", "kind": "Deployment",
        "metadata": {
            "name": name, "uid": format!("uid-{name}"),
            "creationTimestamp": "2026-12-01T02:03:04Z",
            "labels": {
                "app.kubernetes.io/managed-by": "rcoder-app-manager",
                "app.kubernetes.io/instance": app_id,
                "rcoder.io/app-id": app_id
            }
        },
        "spec": { "replicas": 2, "template": { "spec": {
            "containers": [{
                "name": "app", "image": "registry/app-runtime:0.1.490",
                "resources": {
                    "limits": {"cpu": "1", "memory": "4Gi"},
                    "requests": {"cpu": "50m", "memory": "1Gi"}
                },
                "env": [{"name": "APP_STAGE", "value": "prod"}],
                "volumeMounts": [{"name": "app-workspace", "mountPath": "/workspace"}]
            }],
            "volumes": [{
                "name": "app-workspace",
                "persistentVolumeClaim": {"claimName": format!("rcoder-app-{app_id}-workspace")}
            }]
        }}},
        "status": {"readyReplicas": 1, "updatedReplicas": 1}
    })
}

#[test]
fn a_deployment_with_every_replica_ready_but_the_rollout_in_progress_is_not_ready() {
    let mut json = deployment("rcoder-app-51", "51");
    json["status"] = serde_json::json!({"readyReplicas": 2, "updatedReplicas": 1});
    let lagging = deployment_to_workload(
        &serde_json::from_value(json.clone()).unwrap(),
        String::new(),
    )
    .unwrap();
    assert_eq!(lagging.ready_replicas, 2);
    assert!(
        !lagging.is_ready(),
        "one replica still runs the previous template"
    );

    json["status"] = serde_json::json!({"readyReplicas": 2, "updatedReplicas": 2});
    let settled =
        deployment_to_workload(&serde_json::from_value(json).unwrap(), String::new()).unwrap();
    assert!(settled.is_ready());
}

fn builder_with_sub_paths() -> serde_json::Value {
    let mut json = runner("rcoder-app-builder-9");
    json["metadata"]["labels"]["rcoder.io/service-type"] = "user-app-builder".into();
    json["metadata"]["labels"]["rcoder.io/identifier"] = "app-9".into();
    json["spec"]["template"]["spec"]["volumes"] = serde_json::json!([
        {"name": "workspace", "persistentVolumeClaim": {"claimName": "rcoder-app-builder-9-workspace"}},
        {"name": "rcoder-platform-binding", "downwardAPI": {}}
    ]);
    json["spec"]["template"]["spec"]["containers"][1]["volumeMounts"] = serde_json::json!([
        {"name": "workspace", "mountPath": "/data/logs", "subPath": "logs"},
        {"name": "rcoder-platform-binding", "mountPath": "/binding"},
        {"name": "workspace", "mountPath": "/data", "subPath": "data"}
    ]);
    json["spec"]["template"]["spec"]["containers"][1]["env"] = serde_json::json!([
        {"name": "PROJECT_ID", "value": "app-9"},
        {"name": "USER_ID", "value": ""},
        {"name": "RCODER_PHYSICAL_POD_UID", "valueFrom": {"fieldRef": {"fieldPath": "metadata.uid"}}},
        {"name": "APP_CLI_RUNTIME_WORKSPACE", "value": "/home/user/app-9"}
    ]);
    json
}

#[tokio::test]
async fn listing_reads_statefulsets_then_deployments_with_their_own_selectors() {
    let (client, requests) = serve_routes(vec![
        (
            "/statefulsets",
            (
                200,
                serde_json::json!({
                    "apiVersion": "apps/v1", "kind": "StatefulSetList",
                    "metadata": {"resourceVersion": "1"},
                    "items": [runner("rcoder-computer-agent-runner-7")]
                }),
            ),
        ),
        (
            "/deployments",
            (
                200,
                serde_json::json!({
                    "apiVersion": "apps/v1", "kind": "DeploymentList",
                    "metadata": {"resourceVersion": "2"},
                    "items": [deployment("rcoder-app-51", "51")]
                }),
            ),
        ),
    ])
    .await;

    let workloads = runtime(client).list_agent_workloads_inner().await.unwrap();

    let lines = requests.lock().unwrap().clone();
    assert_eq!(lines.len(), 2, "one LIST per object kind: {lines:?}");
    let statefulsets = target(&lines[0]);
    assert!(
        statefulsets.starts_with("/apis/apps/v1/namespaces/review-test/statefulsets?"),
        "{statefulsets}"
    );
    assert!(
        statefulsets.ends_with("labelSelector=app.kubernetes.io/managed-by=rcoder-runtime"),
        "{statefulsets}"
    );
    let deployments = target(&lines[1]);
    assert!(
        deployments.starts_with("/apis/apps/v1/namespaces/review-test/deployments?"),
        "{deployments}"
    );
    assert!(
        deployments.ends_with("labelSelector=app.kubernetes.io/managed-by=rcoder-app-manager"),
        "{deployments}"
    );

    assert_eq!(workloads.len(), 2);
    let k8s = offline_runtime();
    assert_eq!(workloads[0].kind, WorkloadKind::StatefulSet);
    let app = &workloads[1];
    assert_eq!(app.name, "rcoder-app-51");
    assert_eq!(app.kind, WorkloadKind::Deployment);
    assert_eq!(app.service_type, ServiceType::Userapp);
    assert_eq!(app.identifier, "51");
    assert_eq!(app.image, "registry/app-runtime:0.1.490");
    assert_eq!(app.desired_image, k8s.platform_runtime_image());
    assert_eq!((app.replicas, app.ready_replicas), (2, 1));
    assert_eq!(app.updated_replicas, Some(1));
    assert!(!app.is_ready(), "only one of two replicas is ready");
    assert_eq!(app.limits["memory"], "4Gi");
    assert_eq!(app.env["APP_STAGE"], "prod");
    assert_eq!(
        app.workspace,
        Some(WorkspaceBinding {
            claim: "rcoder-app-51-workspace".into(),
            sub_paths: Vec::new(),
        })
    );
}

#[tokio::test]
async fn deployments_without_app_identity_or_app_container_are_left_out() {
    let mut anonymous = deployment("rcoder-app-52", "52");
    anonymous["metadata"]["labels"]
        .as_object_mut()
        .unwrap()
        .remove("rcoder.io/app-id");
    let mut containerless = deployment("rcoder-app-53", "53");
    containerless["spec"]["template"]["spec"]["containers"] =
        serde_json::json!([{"name": "sidecar", "image": "shipper:1"}]);
    let (client, _) = serve_routes(vec![
        ("/statefulsets", (200, serde_json::json!({"apiVersion": "apps/v1", "kind": "StatefulSetList", "items": []}))),
        ("/deployments", (200, serde_json::json!({
            "apiVersion": "apps/v1", "kind": "DeploymentList",
            "items": [anonymous, containerless, deployment("rcoder-app-54", "54")]
        }))),
    ])
    .await;

    let workloads = runtime(client).list_agent_workloads_inner().await.unwrap();

    assert_eq!(workloads.len(), 1);
    assert_eq!(workloads[0].identifier, "54");
}

#[test]
fn workspace_binding_keeps_the_claim_and_sorted_sub_paths() {
    let workload = workload_from_statefulset(
        &statefulset(builder_with_sub_paths()),
        ServiceType::UserappBuilder,
        "app-9",
        String::new(),
    );

    assert_eq!(
        workload.workspace,
        Some(WorkspaceBinding {
            claim: "rcoder-app-builder-9-workspace".into(),
            sub_paths: vec!["data".to_string(), "logs".to_string()],
        })
    );
    // valueFrom 的条目和空值不进环境变量表。
    assert!(!workload.env.contains_key("RCODER_PHYSICAL_POD_UID"));
    assert!(!workload.env.contains_key("USER_ID"));
    assert_eq!(
        workload.env["APP_CLI_RUNTIME_WORKSPACE"],
        "/home/user/app-9"
    );
}

#[tokio::test]
async fn a_single_read_falls_through_from_statefulset_to_deployment() {
    let mut foreign = runner("rcoder-app-builder-7");
    foreign["metadata"]["labels"]
        .as_object_mut()
        .unwrap()
        .remove("app.kubernetes.io/managed-by");
    let (client, requests) = serve_routes(vec![
        (
            "/statefulsets/rcoder-computer-agent-runner-7",
            (200, runner("rcoder-computer-agent-runner-7")),
        ),
        (
            "/statefulsets/rcoder-app-51",
            (404, serde_json::json!({"kind": "Status", "code": 404})),
        ),
        (
            "/statefulsets/rcoder-app-52",
            (404, serde_json::json!({"kind": "Status", "code": 404})),
        ),
        ("/statefulsets/foreign", (200, foreign)),
        (
            "/deployments/rcoder-app-51",
            (200, deployment("rcoder-app-51", "51")),
        ),
    ])
    .await;
    let k8s = runtime(client);

    let statefulset = k8s
        .get_agent_workload_inner("rcoder-computer-agent-runner-7")
        .await
        .unwrap()
        .expect("StatefulSet is read first");
    assert_eq!(statefulset.kind, WorkloadKind::StatefulSet);
    assert_eq!(
        statefulset.desired_image,
        offline_runtime().select_image(&ServiceType::ComputerAgentRunner)
    );

    let app = k8s
        .get_agent_workload_inner("rcoder-app-51")
        .await
        .unwrap()
        .expect("a Deployment is read when there is no StatefulSet");
    assert_eq!(app.kind, WorkloadKind::Deployment);
    assert_eq!(app.desired_image, k8s.platform_runtime_image());

    assert!(
        k8s.get_agent_workload_inner("rcoder-app-52")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        k8s.get_agent_workload_inner("foreign")
            .await
            .unwrap()
            .is_none()
    );

    let lines = requests.lock().unwrap().clone();
    assert!(
        lines.iter().any(|line| target(line)
            .starts_with("/apis/apps/v1/namespaces/review-test/deployments/rcoder-app-51")),
        "{lines:?}"
    );
    // 单读不 LIST。
    assert!(
        lines.iter().all(|line| !target(line).contains("?")),
        "{lines:?}"
    );
}

#[tokio::test]
async fn a_partial_deployment_page_is_refused() {
    let (client, _) = serve_routes(vec![
        ("/statefulsets", (200, serde_json::json!({"apiVersion": "apps/v1", "kind": "StatefulSetList", "items": []}))),
        ("/deployments", (200, serde_json::json!({
            "apiVersion": "apps/v1", "kind": "DeploymentList", "metadata": {"continue": "next"}, "items": []
        }))),
    ])
    .await;

    let error = runtime(client)
        .list_agent_workloads_inner()
        .await
        .expect_err("a partial list is not a usable inventory");
    assert!(
        error.to_string().contains("incomplete Deployment list"),
        "{error}"
    );
}

#[tokio::test]
async fn volume_identity_comes_from_the_claim() {
    let (client, requests) = serve_routes(vec![(
        "/persistentvolumeclaims/",
        (200, serde_json::json!({
            "apiVersion": "v1", "kind": "PersistentVolumeClaim",
            "metadata": {"name": "rcoder-app-51-workspace", "uid": "pvc-original", "creationTimestamp": "2026-11-20T01:02:03Z"}
        })),
    )])
    .await;

    let identity = runtime(client)
        .persistent_volume_claim_identity_inner("rcoder-app-51-workspace")
        .await
        .unwrap()
        .expect("the claim exists");

    assert_eq!(identity.uid, "pvc-original");
    assert_eq!(
        identity.created_at,
        "2026-11-20T01:02:03Z".parse::<DateTime<Utc>>().unwrap()
    );
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_missing_claim_reads_as_none() {
    let (client, _) = serve_routes(vec![]).await;

    assert!(
        runtime(client)
            .persistent_volume_claim_identity_inner("absent")
            .await
            .unwrap()
            .is_none()
    );
}

fn runtime_with_platform_env() -> KubernetesRuntime {
    let mut k8s = offline_runtime();
    let service = shared_types::K8sServiceConfig {
        service_type: ServiceType::ComputerAgentRunner,
        image: None,
        arm64_image: None,
        amd64_image: None,
        default_image: None,
        image_tag_prefix: None,
        enabled: true,
        environment: [
            (
                "PIP_INDEX_URL".to_string(),
                "http://packages.example.internal/simple".to_string(),
            ),
            (
                "UV_INDEX_URL".to_string(),
                "http://packages.example.internal/simple".to_string(),
            ),
        ]
        .into_iter()
        .collect(),
        command: vec![],
        workspace_resolution_path: None,
        resource_limits: ServiceResourceLimits::default(),
        volumes: vec![],
        volume_mounts: vec![],
        sidecars: vec![],
    };
    k8s.config.kubernetes_config.services.insert(
        ServiceType::ComputerAgentRunner
            .container_family_key()
            .to_string(),
        service,
    );
    k8s
}

#[tokio::test]
async fn env_drift_reports_only_platform_environment() {
    let k8s = runtime_with_platform_env();
    let params = container_runtime_api::ContainerCreateParams::builder()
        .user_id("7".to_string())
        .project_id("proj-1".to_string())
        .service_type(ServiceType::ComputerAgentRunner)
        .build();
    let mut existing = workload_from_statefulset(
        &statefulset(runner("rcoder-computer-agent-runner-7")),
        ServiceType::ComputerAgentRunner,
        "7",
        String::new(),
    );
    existing.env.insert(
        "PIP_INDEX_URL".into(),
        "http://packages.example.internal/old".into(),
    );

    let drift = k8s
        .agent_env_drift_inner(&existing, &params)
        .unwrap()
        .expect("StatefulSet sandboxes are compared");

    assert_eq!(
        drift.changed["PIP_INDEX_URL"].desired.as_deref(),
        Some("http://packages.example.internal/simple")
    );
    assert!(drift.missing.contains_key("UV_INDEX_URL"), "{drift:?}");
    // 身份变量相同不算差异。
    assert!(!drift.changed.contains_key("USER_ID"));
    assert!(!drift.missing.contains_key("USER_ID"));
    // 提示只写键名，不写值：值会进操作记录，平台环境变量里可能有凭据。
    assert!(
        drift
            .hints()
            .iter()
            .any(|hint| hint == "PIP_INDEX_URL differs"),
        "{:?}",
        drift.hints()
    );
}

#[tokio::test]
async fn env_drift_ignores_deployments_and_reports_empty_when_aligned() {
    let k8s = runtime_with_platform_env();
    let params = container_runtime_api::ContainerCreateParams::builder()
        .user_id("7".to_string())
        .project_id("proj-1".to_string())
        .service_type(ServiceType::ComputerAgentRunner)
        .build();
    let mut deployment = deployment_to_workload(
        &serde_json::from_value(deployment("rcoder-app-51", "51")).unwrap(),
        String::new(),
    )
    .unwrap();
    deployment.service_type = ServiceType::ComputerAgentRunner;
    assert!(
        k8s.agent_env_drift_inner(&deployment, &params)
            .unwrap()
            .is_none()
    );

    let aligned = workload_from_statefulset(
        &statefulset(runner("rcoder-computer-agent-runner-7")),
        ServiceType::ComputerAgentRunner,
        "7",
        String::new(),
    );
    let drift = k8s
        .agent_env_drift_inner(&aligned, &params)
        .unwrap()
        .unwrap();
    // 夹具里没有平台环境变量，期望的逐个都报缺；身份变量不在其列，也没有值不同的。
    for key in ["UV_INDEX_URL", "PIP_INDEX_URL", "SERVICE_TYPE"] {
        assert!(
            drift.missing.contains_key(key),
            "{key} missing from {drift:?}"
        );
    }
    for key in IDENTITY_ENV_KEYS {
        assert!(
            !drift.missing.contains_key(key) && !drift.changed.contains_key(key),
            "{key} is not platform environment"
        );
    }
    // 夹具里 RUST_LOG 是 info，平台期望是 debug：只有它报值不同。
    assert_eq!(
        drift.changed.keys().cloned().collect::<Vec<_>>(),
        vec!["RUST_LOG".to_string()],
        "{drift:#?}"
    );
}
