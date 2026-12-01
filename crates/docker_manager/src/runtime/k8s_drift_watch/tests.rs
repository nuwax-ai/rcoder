use super::*;

fn pod(json: serde_json::Value) -> Pod {
    serde_json::from_value(json).expect("pod")
}

#[test]
fn pull_failure_detection_covers_kubelet_reasons() {
    let failing = pod(serde_json::json!({
        "metadata": {"name": "p"},
        "status": {"containerStatuses": [
            {"name": "app", "state": {"waiting": {"reason": "ImagePullBackOff"}}}
        ]}
    }));
    assert!(is_image_pull_failure(&failing));
    let crash = pod(serde_json::json!({
        "metadata": {"name": "p"},
        "status": {"containerStatuses": [
            {"name": "app", "state": {"waiting": {"reason": "CrashLoopBackOff"}}}
        ]}
    }));
    assert!(
        !is_image_pull_failure(&crash),
        "业务崩溃不是镜像漂移兜底范围"
    );
    let running = pod(serde_json::json!({
        "metadata": {"name": "p"},
        "status": {"containerStatuses": [
            {"name": "app", "state": {"running": {"startedAt": "2026-01-01T00:00:00Z"}}}
        ]}
    }));
    assert!(!is_image_pull_failure(&running));
}

#[test]
fn app_id_reads_managed_label() {
    let labeled = pod(serde_json::json!({
        "metadata": {"labels": {"rcoder.io/app-id": "184"}}
    }));
    assert_eq!(pod_app_id(&labeled).as_deref(), Some("184"));
    assert_eq!(pod_app_id(&pod(serde_json::json!({"metadata": {}}))), None);
}

/// 有界恢复三态：平台仓库旧模板滚动；外部镜像与已对齐模板不动。
#[tokio::test]
async fn bounded_recovery_rolls_only_platform_managed_stale_templates() {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        for scenario in ["stale", "foreign", "aligned", "unmanaged"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            drop(rustls::crypto::ring::default_provider().install_default());
            let client =
                kube::Client::try_from(kube::Config::new(format!("http://{address}").parse().unwrap()))
                    .unwrap();
            let image = match scenario {
                "stale" => "registry.test/app-runtime:0.1.306",
                "foreign" => "docker.io/someone/custom:1",
                _ => "registry.test/app-runtime:0.1.456",
            };
            let mut deployment = serde_json::json!({
                "apiVersion": "apps/v1", "kind": "Deployment",
                "metadata": {
                    "name": "rcoder-app-9", "uid": "deploy-uid-1", "resourceVersion": "1",
                    "labels": {"app.kubernetes.io/managed-by": "rcoder-app-manager"},
                    "annotations": {"rcoder.io/application-id": "9"}
                },
                "spec": {"template": {"spec": {"containers": [
                    {"name": "app", "image": image}
                ]}}}
            });
            if scenario == "unmanaged" {
                deployment["metadata"]["labels"]
                    .as_object_mut()
                    .unwrap()
                    .remove("app.kubernetes.io/managed-by");
            }
            let patches = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
            let server_patches = patches.clone();
            let server = tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut bytes = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let (head, offset, length) = loop {
                        let count = stream.read(&mut chunk).await.unwrap();
                        assert!(count > 0);
                        bytes.extend_from_slice(&chunk[..count]);
                        if let Some(end) = bytes.windows(4).position(|b| b == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&bytes[..end]).into_owned();
                            let length = head.lines().find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().unwrap())
                            }).unwrap_or(0);
                            break (head, end + 4, length);
                        }
                    };
                    while bytes.len() < offset + length {
                        let count = stream.read(&mut chunk).await.unwrap();
                        assert!(count > 0);
                        bytes.extend_from_slice(&chunk[..count]);
                    }
                    let method = head.split_whitespace().next().unwrap();
                    let path = head.split_whitespace().nth(1).unwrap().split('?').next().unwrap();
                    let (code, value) = if path.ends_with("/deployments/rcoder-app-9") {
                        if method == "PATCH" {
                            let patch: serde_json::Value =
                                serde_json::from_slice(&bytes[offset..offset + length]).unwrap();
                            server_patches.lock().unwrap().push(patch);
                        }
                        (200, deployment.clone())
                    } else {
                        (404, serde_json::json!({"kind": "Status", "code": 404}))
                    };
                    let body = value.to_string();
                    let response = format!(
                        "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
            });
            let result = recover_drifted_app(
                client,
                "drift-test",
                "9",
                "",  // 无触发 pod 名 → 跳过 pod 复核（单元测试聚焦 patch 语义）
                "registry.test/app-runtime:0.1.456",
                "registry.test/app-runtime",
            )
            .await;
            server.abort();
            let writes = patches.lock().unwrap().clone();
            match scenario {
                "stale" => {
                    result.expect("stale rolls");
                    assert_eq!(writes.len(), 1);
                    assert_eq!(
                        writes[0]["spec"]["template"]["spec"]["containers"][0]["image"],
                        "registry.test/app-runtime:0.1.456"
                    );
                    assert_eq!(
                        writes[0]["metadata"]["resourceVersion"], "1",
                        "对齐写必须携带读取时的 resourceVersion 前置条件"
                    );
                }
                "foreign" | "aligned" => {
                    result.expect("keep is Ok without writes");
                    assert!(writes.is_empty(), "{scenario} must not patch");
                }
                "unmanaged" => {
                    // 第十一轮 P2：前置不满足是 Skipped（不消耗冷却），
                    // 不再是 Err。
                    result.expect("unmanaged skip is Ok(Skipped)");
                    assert!(writes.is_empty());
                }
                _ => unreachable!(),
            }
        }
    })
    .await
    .unwrap();
}

/// 触发 pod 复核的 owner 链反例（221aa662 回归）：真实 K8s 中 Pod 的
/// controller owner 是 ReplicaSet 而非 Deployment——修复前直接比对 pod
/// owner uid 与 deployment uid，两级链必然不匹配，全部对齐被跳过
/// （旧逻辑下 chain-matched 场景 0 次 PATCH，本测试随之失败）。
///
/// 后三个场景钉住证据与模板的绑定：Deployment UID 跨滚动不变，owner 链
/// 对得上不代表失败的 Pod 来自当前模板。
#[tokio::test]
async fn two_level_owner_chain_gates_trigger_pod_recheck() {
    const STALE: &str = "registry.test/app-runtime:0.1.306";
    const ROLLED: &str = "registry.test/app-runtime:0.1.455";
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        for (scenario, pod_waiting, rs_owner_uid, template_image, pod_image, expect_patch) in [
            // 两级链 Pod→RS→Deployment 归属一致且业务容器仍拉取失败 → 必须对齐
            ("chain-matched", true, "deploy-uid-1", STALE, Some(STALE), true),
            // RS 的 Deployment owner 已换代（uid 不同）→ 旧触发不作数
            ("chain-superseded", true, "old-deploy-uid", STALE, Some(STALE), false),
            // 窗口期内 pod 已自愈 Running → 证据失效，不对齐
            ("pod-recovered", false, "deploy-uid-1", STALE, Some(STALE), false),
            // 滚动发布到一半：模板已是另一个平台镜像、尚未 Ready，旧 ReplicaSet
            // 的 Pod 还按旧镜像拉取失败 → 失败的不是当前模板，不改模板
            ("older-replicaset", true, "deploy-uid-1", ROLLED, Some(STALE), false),
            // Pod 的业务容器没有镜像可对 → 证据绑不上模板，不对齐
            ("pod-without-image", true, "deploy-uid-1", STALE, None, false),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            drop(rustls::crypto::ring::default_provider().install_default());
            let client =
                kube::Client::try_from(kube::Config::new(format!("http://{address}").parse().unwrap()))
                    .unwrap();
            let deployment = serde_json::json!({
                "apiVersion": "apps/v1", "kind": "Deployment",
                "metadata": {
                    "name": "rcoder-app-9", "uid": "deploy-uid-1", "resourceVersion": "1",
                    "labels": {"app.kubernetes.io/managed-by": "rcoder-app-manager"},
                    "annotations": {"rcoder.io/application-id": "9"}
                },
                "spec": {"template": {"spec": {"containers": [
                    {"name": "app", "image": template_image}
                ]}}}
            });
            let container_state = if pod_waiting {
                serde_json::json!({"waiting": {"reason": "ImagePullBackOff"}})
            } else {
                serde_json::json!({"running": {"startedAt": "2026-01-01T00:00:00Z"}})
            };
            // 没有业务容器镜像的 Pod 只有 sidecar；状态里仍报着 app 的容器状态。
            let pod_containers = match pod_image {
                Some(image) => serde_json::json!([{"name": "app", "image": image}]),
                None => serde_json::json!([{"name": "log-shipper", "image": "shipper:1"}]),
            };
            let trigger_pod = serde_json::json!({
                "apiVersion": "v1", "kind": "Pod",
                "metadata": {
                    "name": "trigger-pod",
                    "ownerReferences": [{
                        "apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "rs-1",
                        "uid": "rs-uid-1", "controller": true
                    }]
                },
                "spec": {"containers": pod_containers},
                "status": {"containerStatuses": [
                    {"name": "app", "state": container_state}
                ]}
            });
            let replica_set = serde_json::json!({
                "apiVersion": "apps/v1", "kind": "ReplicaSet",
                "metadata": {
                    "name": "rs-1", "uid": "rs-uid-1",
                    "ownerReferences": [{
                        "apiVersion": "apps/v1", "kind": "Deployment", "name": "rcoder-app-9",
                        "uid": rs_owner_uid, "controller": true
                    }]
                }
            });
            let patches = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
            let server_patches = patches.clone();
            let requests = Arc::new(Mutex::new(Vec::<String>::new()));
            let server_requests = requests.clone();
            let server = tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut bytes = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let (head, offset, length) = loop {
                        let count = stream.read(&mut chunk).await.unwrap();
                        assert!(count > 0);
                        bytes.extend_from_slice(&chunk[..count]);
                        if let Some(end) = bytes.windows(4).position(|b| b == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&bytes[..end]).into_owned();
                            let length = head.lines().find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().unwrap())
                            }).unwrap_or(0);
                            break (head, end + 4, length);
                        }
                    };
                    while bytes.len() < offset + length {
                        let count = stream.read(&mut chunk).await.unwrap();
                        assert!(count > 0);
                        bytes.extend_from_slice(&chunk[..count]);
                    }
                    let method = head.split_whitespace().next().unwrap();
                    let path = head.split_whitespace().nth(1).unwrap().split('?').next().unwrap();
                    server_requests.lock().unwrap().push(format!("{method} {path}"));
                    let (code, value) = if path.ends_with("/deployments/rcoder-app-9") {
                        if method == "PATCH" {
                            let patch: serde_json::Value =
                                serde_json::from_slice(&bytes[offset..offset + length]).unwrap();
                            server_patches.lock().unwrap().push(patch);
                        }
                        (200, deployment.clone())
                    } else if path.ends_with("/pods/trigger-pod") {
                        (200, trigger_pod.clone())
                    } else if path.ends_with("/replicasets/rs-1") {
                        (200, replica_set.clone())
                    } else {
                        (404, serde_json::json!({"kind": "Status", "code": 404}))
                    };
                    let body = value.to_string();
                    let response = format!(
                        "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
            });
            let result = recover_drifted_app(
                client,
                "drift-test",
                "9",
                "trigger-pod",
                "registry.test/app-runtime:0.1.456",
                "registry.test/app-runtime",
            )
            .await;
            server.abort();
            result.expect("recheck outcomes are Ok (skip or align)");
            let writes = patches.lock().unwrap().clone();
            let reads = requests.lock().unwrap().clone();
            if matches!(scenario, "older-replicaset" | "pod-without-image") {
                // owner 链走完、Pod 也读到了：这次不改模板只可能是因为证据绑不上当前模板。
                assert!(
                    reads.iter().any(|request| request.ends_with("/pods/trigger-pod"))
                        && reads.iter().any(|request| request.ends_with("/replicasets/rs-1")),
                    "{scenario}: the pod recheck must be reached, saw {reads:?}"
                );
            }
            if expect_patch {
                assert_eq!(
                    writes.len(),
                    1,
                    "{scenario}: Pod→ReplicaSet→Deployment 两级链不得挡住对齐"
                );
                assert_eq!(
                    writes[0]["spec"]["template"]["spec"]["containers"][0]["image"],
                    "registry.test/app-runtime:0.1.456"
                );
            } else {
                assert!(writes.is_empty(), "{scenario} must not patch");
            }
        }
    })
    .await
    .unwrap();
}

/// 非受管形态直接判 None（不发起任何 K8s 请求）：无 ownerReferences，
/// 或 controller owner 不是 ReplicaSet（如 StatefulSet 直管 Pod）。
#[tokio::test]
async fn resolve_owner_uid_requires_replicaset_controller() {
    drop(rustls::crypto::ring::default_provider().install_default());
    let client =
        kube::Client::try_from(kube::Config::new("http://127.0.0.1:1".parse().unwrap())).unwrap();
    let bare = pod(serde_json::json!({"metadata": {"name": "p"}}));
    assert_eq!(resolve_owner_uid(client.clone(), "ns", &bare).await, None);
    let stateful = pod(serde_json::json!({
        "metadata": {"name": "p", "ownerReferences": [{
            "apiVersion": "apps/v1", "kind": "StatefulSet", "name": "sts",
            "uid": "sts-uid", "controller": true
        }]}
    }));
    assert_eq!(resolve_owner_uid(client, "ns", &stateful).await, None);
}
