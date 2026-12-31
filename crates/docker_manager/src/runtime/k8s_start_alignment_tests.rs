//! Start-path image alignment guard regressions (spec sandbox-image-version-drift R1).
//!
//! Real HTTP/Kubernetes client: the start write only rolls a pod template onto
//! the platform's current image when the template already runs a
//! platform-managed reference (same repository). Foreign or pinned images keep
//! the template and start on it unchanged.
use super::*;
use container_runtime_api::UserAppDeploymentRuntime as _;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn runtime(client: kube::Client) -> KubernetesRuntime {
    use crate::runtime::kubernetes_runtime::KubernetesRuntimeConfig;
    KubernetesRuntime {
        client,
        namespace: "alignment-test".into(),
        config: KubernetesRuntimeConfig {
            namespace: "alignment-test".into(),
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

fn deployment_fixture(template_image: &str) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {
            "name": "rcoder-app-9",
            "uid": "deploy-uid-1",
            "resourceVersion": "1",
            "labels": {
                "app.kubernetes.io/name": "user-app",
                "app.kubernetes.io/instance": "9",
                "app.kubernetes.io/managed-by": "rcoder-app-manager",
                "app.kubernetes.io/part-of": "rcoder",
                "rcoder.io/app-id": "9"
            },
            "annotations": {
                "rcoder.io/application-id": "9",
                "rcoder.io/lifecycle-id": "life-9"
            }
        },
        "spec": {
            "template": {
                "spec": {"containers": [{"name": "app", "image": template_image}]}
            }
        }
    })
}

fn pvc_fixture(name: &str) -> serde_json::Value {
    let uid = format!("{name}-uid");
    serde_json::json!({
        "apiVersion": "v1",
        "kind": "PersistentVolumeClaim",
        "metadata": {
            "name": name,
            "uid": uid,
            "resourceVersion": "1",
            "labels": {
                "app.kubernetes.io/managed-by": "rcoder-app-manager",
                "service_type": "user-app"
            },
            "annotations": {
                "rcoder.io/application-id": "9",
                "rcoder.io/lifecycle-id": "life-9"
            }
        },
        "spec": {
            "accessModes": ["ReadWriteOnce"],
            "resources": {"requests": {"storage": "1Gi"}}
        }
    })
}

fn captured_target() -> shared_types::UserAppMutationTarget {
    shared_types::UserAppMutationTarget {
        context: shared_types::UserAppExecutionContext {
            app_id: "9".into(),
            lifecycle_id: "life-9".into(),
            operation_id: "start-align".into(),
            executor_id: "worker".into(),
            request_fingerprint: "a".repeat(64),
        },
        resource: shared_types::AppResourceIdentity {
            kind: shared_types::AppResourceKind::Deployment,
            name: "rcoder-app-9".into(),
            uid: "deploy-uid-1".into(),
            resource_version: Some("1".into()),
        },
    }
}

async fn read_request(stream: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    let (head, offset, length) = loop {
        let count = stream.read(&mut chunk).await.unwrap();
        assert!(count > 0);
        bytes.extend_from_slice(&chunk[..count]);
        if let Some(end) = bytes.windows(4).position(|b| b == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&bytes[..end]).into_owned();
            let length = head
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            break (head, end + 4, length);
        }
    };
    while bytes.len() < offset + length {
        let count = stream.read(&mut chunk).await.unwrap();
        assert!(count > 0);
        bytes.extend_from_slice(&chunk[..count]);
    }
    (head, bytes[offset..offset + length].to_vec())
}

/// One aligned start attempt against a mock API server. Returns the final
/// deployment PATCH bodies (claim writes go to PVCs, not the deployment).
async fn aligned_start_patches(
    template_image: &str,
    desired: Option<&str>,
) -> Vec<serde_json::Value> {
    start_patches_with_resources(template_image, desired, None).await
}

async fn start_patches_with_resources(
    template_image: &str,
    desired: Option<&str>,
    resources: Option<shared_types::ServiceResourceLimits>,
) -> Vec<serde_json::Value> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(rustls::crypto::ring::default_provider().install_default());
    let runtime = runtime(
        kube::Client::try_from(kube::Config::new(
            format!("http://{address}").parse().unwrap(),
        ))
        .unwrap(),
    );
    let deployment = deployment_fixture(template_image);
    let patches = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let server_patches = patches.clone();
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (head, body) = read_request(&mut stream).await;
            let method = head.split_whitespace().next().unwrap();
            let path = head
                .split_whitespace()
                .nth(1)
                .unwrap()
                .split('?')
                .next()
                .unwrap();
            let (code, value) = if path.ends_with("/deployments/rcoder-app-9") {
                if method == "PATCH" {
                    let patch: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    server_patches.lock().unwrap().push(patch);
                }
                (200, deployment.clone())
            } else if path.ends_with("/persistentvolumeclaims/rcoder-app-9-workspace")
                || path.ends_with("/persistentvolumeclaims/rcoder-app-9-data")
            {
                let name = if path.ends_with("-workspace") {
                    "rcoder-app-9-workspace"
                } else {
                    "rcoder-app-9-data"
                };
                (200, pvc_fixture(name))
            } else {
                (
                    404,
                    serde_json::json!({"apiVersion":"v1","kind":"Status","status":"Failure",
                        "reason":"NotFound","message":"absent","code":404}),
                )
            };
            let body = value.to_string();
            let response = format!(
                "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let target = captured_target();
    if let Some(resources) = resources.as_ref() {
        runtime
            .prepare_app_start_resources(&target, Some(resources), None)
            .await
            .expect("prepare resources");
        runtime
            .start_app_target_with_image_and_resources(&target, desired, Some(resources))
            .await
            .expect("aligned start with resources");
    } else {
        runtime
            .start_captured_with_policy(&target, true, desired)
            .await
            .expect("aligned start");
    }
    server.abort();
    patches.lock().unwrap().clone()
}

#[tokio::test]
async fn start_rolls_platform_managed_template_onto_current_platform_image() {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let patches = aligned_start_patches(
            "registry.test/app-runtime:0.1.293",
            Some("registry.test/app-runtime:0.1.450"),
        )
        .await;
        assert_eq!(patches.len(), 1, "one deployment write");
        let containers = patches[0]["spec"]["template"]["spec"]["containers"]
            .as_array()
            .expect("aligned start carries containers");
        assert_eq!(containers[0]["name"], "app");
        assert_eq!(containers[0]["image"], "registry.test/app-runtime:0.1.450");
        assert_eq!(containers[0]["resources"]["limits"]["cpu"], "2");
        assert_eq!(containers[0]["resources"]["limits"]["memory"], "6Gi");
        assert_eq!(
            containers[0]["resources"]["limits"]["ephemeral-storage"],
            "50Gi"
        );
        assert_eq!(patches[0]["spec"]["replicas"], 1);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn start_keeps_foreign_images_while_filling_default_resources() {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        for template in ["docker.io/someone/custom:1", "sha256:0123abcd"] {
            let patches =
                aligned_start_patches(template, Some("registry.test/app-runtime:0.1.450")).await;
            assert_eq!(patches.len(), 1, "one deployment write for {template}");
            let containers = patches[0]["spec"]["template"]["spec"]["containers"]
                .as_array()
                .expect("cold start fills default resources");
            assert!(
                containers[0].get("image").is_none(),
                "foreign template {template} must not be rolled"
            );
            assert_eq!(containers[0]["resources"]["limits"]["cpu"], "2");
            assert_eq!(containers[0]["resources"]["limits"]["memory"], "6Gi");
            assert_eq!(patches[0]["spec"]["replicas"], 1);
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn start_without_desired_image_keeps_image_but_fills_resources() {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let patches = aligned_start_patches("registry.test/app-runtime:0.1.293", None).await;
        assert_eq!(patches.len(), 1);
        let containers = patches[0]["spec"]["template"]["spec"]["containers"]
            .as_array()
            .expect("cold start fills default resources");
        assert!(containers[0].get("image").is_none());
        assert_eq!(containers[0]["resources"]["limits"]["memory"], "6Gi");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn pvc_read_failure_before_resize_is_pre_mutation_preparation_failure() {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(rustls::crypto::ring::default_provider().install_default());
        let runtime = runtime(
            kube::Client::try_from(kube::Config::new(
                format!("http://{address}").parse().unwrap(),
            ))
            .unwrap(),
        );
        let patch_seen = Arc::new(Mutex::new(false));
        let server_patch_seen = patch_seen.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (head, _) = read_request(&mut stream).await;
                let method = head.split_whitespace().next().unwrap();
                if method == "PATCH" {
                    *server_patch_seen.lock().unwrap() = true;
                }
                // Drop the connection before replying to model a lost read-only
                // PVC GET; no mutation was dispatched yet.
                drop(stream);
            }
        });
        let resources = shared_types::ServiceResourceLimits {
            storage_size: Some("150Gi".into()),
            ..Default::default()
        };
        let error = runtime
            .prepare_app_start_resources(&captured_target(), Some(&resources), None)
            .await
            .expect_err("PVC GET disconnect must abort resource preparation");
        server.abort();
        assert!(
            matches!(&error, ContainerRuntimeError::PreparationFailed(_)),
            "pre-write PVC read failure must be a safe preparation failure, got {error:?}"
        );
        assert!(
            !*patch_seen.lock().unwrap(),
            "no PVC or Deployment PATCH may be sent when the pre-read fails"
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn wake_fence_retires_only_the_captured_pvc_version() {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(rustls::crypto::ring::default_provider().install_default());
        let runtime = runtime(
            kube::Client::try_from(kube::Config::new(
                format!("http://{address}").parse().unwrap(),
            ))
            .unwrap(),
        );
        let name = "rcoder-app-9-workspace";
        let mut target = captured_target();
        target.resource = shared_types::AppResourceIdentity {
            kind: shared_types::AppResourceKind::PersistentVolumeClaim,
            name: name.into(),
            uid: format!("{name}-uid"),
            resource_version: Some("1".into()),
        };
        let server = tokio::spawn(async move {
            for (method, version) in [("GET", "1"), ("PATCH", "2"), ("GET", "2")] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (head, body) = read_request(&mut stream).await;
                let mut fields = head.split_whitespace();
                assert_eq!(fields.next(), Some(method));
                assert!(fields.next().unwrap().starts_with("/api/v1/namespaces/alignment-test/persistentvolumeclaims/rcoder-app-9-workspace"));
                if method == "PATCH" {
                    let patch: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(
                        patch,
                        serde_json::json!({"metadata": {
                            "uid": format!("{name}-uid"),
                            "resourceVersion": "1",
                            "annotations": {"rcoder.io/traffic-wake-write-fence": "start-align:1"}
                        }})
                    );
                }
                let mut pvc = pvc_fixture(name);
                pvc["metadata"]["resourceVersion"] = version.into();
                let body = pvc.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        assert!(runtime.fence_app_wake_write(&target).await.expect("retire version 1"));
        assert!(runtime.fence_app_wake_write(&target).await.expect("version already retired"));
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn start_applies_request_resource_overrides_in_the_same_patch() {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let resources = shared_types::ServiceResourceLimits {
            cpu: Some(4.0),
            memory: Some(8_589_934_592.0),
            storage_size: Some("150Gi".into()),
            ..Default::default()
        };
        let patches = start_patches_with_resources(
            "registry.test/app-runtime:0.1.293",
            Some("registry.test/app-runtime:0.1.450"),
            Some(resources),
        )
        .await;
        assert_eq!(patches.len(), 1, "one deployment write");
        let containers = patches[0]["spec"]["template"]["spec"]["containers"]
            .as_array()
            .expect("start carries containers");
        assert_eq!(containers[0]["resources"]["limits"]["cpu"], "4");
        assert_eq!(containers[0]["resources"]["limits"]["memory"], "8589934592");
        assert_eq!(
            containers[0]["resources"]["limits"]["ephemeral-storage"],
            "50Gi"
        );
        assert_eq!(containers[0]["resources"]["requests"]["cpu"], "50m");
        assert_eq!(containers[0]["resources"]["requests"]["memory"], "1Gi");
        assert_eq!(patches[0]["spec"]["replicas"], 1);
    })
    .await
    .unwrap();
}
