use super::*;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[path = "previous_owner_wire_tests.rs"]
mod previous_owner_wire_tests;

#[path = "hot_lease_tests.rs"]
mod hot_lease_tests;

#[path = "observed_expired_tests.rs"]
mod observed_expired_tests;

#[path = "handoff_wire_tests.rs"]
mod handoff_wire_tests;

#[path = "settlement_fence_wire_tests.rs"]
mod settlement_fence_wire_tests;

fn runtime_for(client: kube::Client) -> KubernetesRuntime {
    use crate::runtime::kubernetes_runtime::{KubernetesRuntime, KubernetesRuntimeConfig};
    KubernetesRuntime {
        client,
        namespace: "lease-test".into(),
        config: KubernetesRuntimeConfig {
            namespace: "lease-test".into(),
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

async fn read_request(stream: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 4096];
    let (head, offset, length) = loop {
        let n = stream.read(&mut buffer).await.expect("read");
        assert!(n > 0);
        bytes.extend_from_slice(&buffer[..n]);
        if let Some(offset) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&bytes[..offset]).to_string();
            let length = head
                .lines()
                .find_map(|line| {
                    line.to_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse::<usize>().expect("length"))
                })
                .unwrap_or(0);
            break (head, offset + 4, length);
        }
    };
    while bytes.len() < offset + length {
        let n = stream.read(&mut buffer).await.expect("body");
        assert!(n > 0);
        bytes.extend_from_slice(&buffer[..n]);
    }
    (head, bytes[offset..offset + length].to_vec())
}

async fn write_reply(stream: &mut tokio::net::TcpStream, code: u16, body: &serde_json::Value) {
    let body = body.to_string();
    stream
            .write_all(
                format!(
                    "HTTP/1.1 {code} Reply\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .expect("response");
}

fn status(code: u16, message: &str) -> serde_json::Value {
    let reason = if code == 404 { "NotFound" } else { "Conflict" };
    serde_json::json!({
        "apiVersion": "v1", "kind": "Status", "status": "Failure",
        "reason": reason, "code": code, "message": message,
    })
}

/// 构造一个 Lease JSON。renew 偏移秒数（相对 now）决定过期判定。
fn lease_json(
    uid: &str,
    rv: &str,
    operation_id: Option<&str>,
    renew_age_secs: i64,
    transitions: i32,
) -> serde_json::Value {
    let renew = (k8s_openapi::jiff::Timestamp::now()
        - k8s_openapi::jiff::SignedDuration::from_secs(renew_age_secs))
    .to_string();
    let mut annotations = serde_json::Map::new();
    if let Some(operation) = operation_id {
        annotations.insert("rcoder.io/operation-id".into(), operation.into());
    } else {
        annotations.insert(
            "rcoder.io/legacy-operation-id".into(),
            "legacy-holder".into(),
        );
    }
    serde_json::json!({
        "apiVersion": "coordination.k8s.io/v1", "kind": "Lease",
        "metadata": {
            "name": "rcoder-operation-prod-takeover",
            "namespace": "lease-test",
            "uid": uid, "resourceVersion": rv,
            "labels": {
                "rcoder.io/operation-app": "takeover",
                "rcoder.io/operation-family": ServiceType::Userapp.to_string(),
            },
            "annotations": annotations,
        },
        "spec": {
            "holderIdentity": format!("executor:{operation_id:?}"),
            "leaseDurationSeconds": LEASE_TTL_SECONDS,
            "acquireTime": renew,
            "renewTime": renew,
            "leaseTransitions": transitions,
        },
    })
}

fn context_for(app_id: &str, operation_id: &str) -> shared_types::UserAppExecutionContext {
    shared_types::UserAppExecutionContext {
        app_id: app_id.into(),
        lifecycle_id: "lifecycle-one".into(),
        operation_id: operation_id.into(),
        executor_id: "executor-live".into(),
        request_fingerprint: "ab".repeat(32),
    }
}

async fn client_for(address: std::net::SocketAddr) -> kube::Client {
    drop(rustls::crypto::ring::default_provider().install_default());
    kube::Client::try_from(kube::Config::new(
        format!("http://{address}").parse().expect("uri"),
    ))
    .expect("client")
}

#[tokio::test]
async fn original_lease_observation_is_read_only_and_distinguishes_expiry_from_identity() {
    use container_runtime_api::AppOperationLeaseObservation;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        for variant in 0..17 {
            let context = context_for("takeover", "original-op");
            let mut lease = lease_json("original-uid", "99", Some(&context.operation_id), 3600, 0);
            let annotations = lease["metadata"]["annotations"].as_object_mut().unwrap();
            annotations.insert(
                "rcoder.io/lifecycle-id".into(),
                context.lifecycle_id.clone().into(),
            );
            annotations.insert(
                "rcoder.io/executor-id".into(),
                context.executor_id.clone().into(),
            );
            annotations.insert(
                "rcoder.io/request-fingerprint".into(),
                context.request_fingerprint.clone().into(),
            );
            annotations.insert(
                "rcoder.io/lease-token".into(),
                context.executor_id.clone().into(),
            );
            annotations.insert("rcoder.io/compute-lease".into(), "true".into());
            lease["spec"]["holderIdentity"] =
                format!("{}:{}", context.executor_id, context.operation_id).into();
            let mut token = context.executor_id.clone();
            let mut code = 200;
            match variant {
                0 => {}
                1 => {
                    lease["spec"]["renewTime"] =
                        k8s_openapi::jiff::Timestamp::now().to_string().into()
                }
                2 => lease["metadata"]["uid"] = "successor-uid".into(),
                3 => {
                    lease["metadata"]["annotations"]["rcoder.io/lease-token"] =
                        "successor-token".into()
                }
                4 => {
                    lease["metadata"]["annotations"]["rcoder.io/lifecycle-id"] =
                        "foreign-lifecycle".into()
                }
                5 => {
                    lease["metadata"]["annotations"]["rcoder.io/executor-id"] =
                        "foreign-executor".into()
                }
                6 => {
                    lease["metadata"]["annotations"]["rcoder.io/request-fingerprint"] =
                        "cd".repeat(32).into()
                }
                7 => lease["spec"]["holderIdentity"] = "foreign:original-op".into(),
                8 => {
                    lease["metadata"]["annotations"]
                        .as_object_mut()
                        .unwrap()
                        .remove("rcoder.io/lifecycle-id");
                }
                9 => {
                    lease["metadata"]["deletionTimestamp"] =
                        k8s_openapi::jiff::Timestamp::now().to_string().into()
                }
                10 => {
                    code = 404;
                    lease = status(404, "absent");
                }
                11 => {
                    // Existing ordinary locks use operation-id as their receipt
                    // token, while holderIdentity is still executor:operation.
                    token = context.operation_id.clone();
                    let annotations = lease["metadata"]["annotations"].as_object_mut().unwrap();
                    annotations.remove("rcoder.io/lease-token");
                    annotations.remove("rcoder.io/compute-lease");
                }
                12 => {
                    code = 500;
                    lease = status(500, "transport unavailable");
                }
                13 => {
                    lease["metadata"]["annotations"]["rcoder.io/application-id"] =
                        "foreign-app".into()
                }
                // 14-16：Lease 缺席后的 legacy ConfigMap fallback 观察。
                14..=16 => {
                    code = 404;
                    lease = status(404, "absent");
                }
                _ => unreachable!(),
            }
            // ConfigMap fallback 应答（仅 Lease 404 的 variant 会触发第二个 GET）。
            let configmap = serde_json::json!({
                "apiVersion": "v1", "kind": "ConfigMap",
                "metadata": {
                    "name": "rcoder-operation-prod-takeover",
                    "namespace": "lease-test",
                    "uid": "original-uid",
                    "resourceVersion": "old-acquisition-rv",
                    "labels": {
                        "rcoder.io/operation-app": "takeover",
                        "rcoder.io/operation-family": ServiceType::Userapp.to_string(),
                    },
                    "annotations": {
                        "rcoder.io/legacy-operation-id": token,
                    },
                },
            });
            let mut configmap_code = 200;
            let mut configmap_body = configmap.clone();
            match variant {
                10 | 15 => {
                    if variant == 15 {
                        configmap_code = 200;
                        configmap_body["metadata"]["annotations"]["rcoder.io/legacy-operation-id"] =
                            "successor-token".into();
                    } else {
                        configmap_code = 404;
                        configmap_body = status(404, "absent");
                    }
                }
                16 => {
                    configmap_code = 500;
                    configmap_body = status(500, "transport unavailable");
                }
                _ => {}
            }
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let needs_configmap = matches!(variant, 10 | 14..=16);
            let server = tokio::spawn(async move {
                let mut replies = vec![(
                    "GET /apis/coordination.k8s.io/v1/namespaces/lease-test/leases/rcoder-operation-prod-takeover HTTP/1.1",
                    code,
                    lease,
                )];
                if needs_configmap {
                    replies.push((
                        "GET /api/v1/namespaces/lease-test/configmaps/rcoder-operation-prod-takeover HTTP/1.1",
                        configmap_code,
                        configmap_body,
                    ));
                }
                for (expected_request, reply_code, reply_body) in replies {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let (head, body) = read_request(&mut stream).await;
                    assert_eq!(
                        head.lines().next(),
                        Some(expected_request),
                        "observation must read the expected object in order: {head}"
                    );
                    assert!(body.is_empty(), "observation cannot submit a mutation body");
                    write_reply(&mut stream, reply_code, &reply_body).await;
                }
                observed_expired_tests::reject_additional_request(&listener).await;
            });
            let runtime = runtime_for(client_for(address).await);
            let receipt = shared_types::UserAppOperationLeaseReceipt::Kubernetes {
                service_type: ServiceType::Userapp,
                namespace: "lease-test".into(),
                name: "rcoder-operation-prod-takeover".into(),
                uid: "original-uid".into(),
                resource_version: "old-acquisition-rv".into(),
                token,
            };
            let result = runtime
                .observe_original_application_lease(&context, &receipt)
                .await;
            match variant {
                0 | 11 => assert_eq!(
                    result.unwrap(),
                    AppOperationLeaseObservation::ExpiredOriginalIdentity
                ),
                1 | 14 => assert_eq!(result.unwrap(), AppOperationLeaseObservation::Held),
                10 => assert_eq!(
                    result.unwrap(),
                    AppOperationLeaseObservation::AbsentOriginalIdentity
                ),
                _ => assert!(
                    result.is_err(),
                    "variant {variant} unexpectedly granted observation: {result:?}"
                ),
            }
            server.await.unwrap();
        }
    })
    .await
    .expect("bounded readonly Lease HTTP fixture");
}

/// 过期租约被 CAS 接管：POST 409 → GET（过期持有者）→ PATCH（断言 RV
/// 锚 + 身份改写 + transitions 递增）→ 获得租约；release 再走 GET→
/// DELETE（实时 RV precondition）。修复前语义（409 一律 OperationInProgress、
/// 永不接管）正是"死持有者永久占锁"事故的根源。
#[tokio::test]
async fn expired_lease_is_taken_over_with_cas_and_releases() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("acquire POST");
            let (head, _) = read_request(&mut stream).await;
            assert!(
                head.starts_with("POST ") && head.contains("/leases"),
                "{head}"
            );
            write_reply(&mut stream, 409, &status(409, "lease exists")).await;

            let (mut stream, _) = listener.accept().await.expect("takeover GET");
            let (head, _) = read_request(&mut stream).await;
            assert!(head.starts_with("GET "), "{head}");
            write_reply(
                &mut stream,
                200,
                &lease_json("dead-holder", "9", Some("dead-operation"), 3600, 2),
            )
            .await;

            let (mut stream, _) = listener.accept().await.expect("takeover PATCH");
            let (head, body) = read_request(&mut stream).await;
            assert!(head.starts_with("PATCH "), "{head}");
            let patch: serde_json::Value = serde_json::from_slice(&body).expect("patch");
            assert_eq!(patch["metadata"]["resourceVersion"], "9", "CAS anchor");
            assert_eq!(patch["spec"]["leaseTransitions"], 3, "transitions bump");
            assert_eq!(
                patch["metadata"]["annotations"]["rcoder.io/operation-id"], "live-operation",
                "holder identity rewrite"
            );
            let mut taken = lease_json("dead-holder", "10", Some("live-operation"), 0, 3);
            taken["metadata"]["resourceVersion"] = "10".into();
            write_reply(&mut stream, 200, &taken).await;

            // release：GET（实时身份/RV）→ DELETE（uid + 实时 RV）。
            let (mut stream, _) = listener.accept().await.expect("release GET");
            let (head, _) = read_request(&mut stream).await;
            assert!(head.starts_with("GET "), "{head}");
            write_reply(&mut stream, 200, &taken).await;

            let (mut stream, _) = listener.accept().await.expect("release DELETE");
            let (head, body) = read_request(&mut stream).await;
            assert!(head.starts_with("DELETE "), "{head}");
            let preconditions: serde_json::Value =
                serde_json::from_slice(&body).expect("release body");
            assert_eq!(preconditions["preconditions"]["uid"], "dead-holder");
            assert_eq!(preconditions["preconditions"]["resourceVersion"], "10");
            write_reply(
                &mut stream,
                200,
                &serde_json::json!({"apiVersion":"v1","kind":"Status",
                        "status":"Success","code":200}),
            )
            .await;
        });
        let context = context_for("takeover", "live-operation");
        let lease = runtime_for(client_for(address).await)
            .acquire_application_operation_with_context(
                "takeover",
                &ServiceType::Userapp,
                Some(&context),
            )
            .await
            .expect("expired lease must be taken over");
        assert!(lease.receipt().is_some());
        lease.release().await.expect("release after takeover");
        server.await.expect("adapter assertions");
    })
    .await
    .expect("takeover scenario within budget");
}

/// 接管竞争失败（PATCH 409 = 别的副本先赢）：上报持有者身份的
/// OperationInProgress，绝不重试抢占。
#[tokio::test]
async fn takeover_race_surfaces_holder_in_progress() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("acquire POST");
            let (head, _) = read_request(&mut stream).await;
            assert!(head.starts_with("POST "), "{head}");
            write_reply(&mut stream, 409, &status(409, "lease exists")).await;

            let (mut stream, _) = listener.accept().await.expect("takeover GET");
            read_request(&mut stream).await;
            write_reply(
                &mut stream,
                200,
                &lease_json("dead-holder", "9", Some("dead-operation"), 3600, 2),
            )
            .await;

            let (mut stream, _) = listener.accept().await.expect("takeover PATCH");
            read_request(&mut stream).await;
            write_reply(&mut stream, 409, &status(409, "another taker won")).await;

            // 竞争失败后重读一次：上报真赢家身份，而非刚读到的死持有者。
            let (mut stream, _) = listener.accept().await.expect("winner re-read");
            read_request(&mut stream).await;
            write_reply(
                &mut stream,
                200,
                &lease_json("actual-winner", "11", Some("winning-operation"), 0, 4),
            )
            .await;
        });
        let context = context_for("takeover", "live-operation");
        let result = runtime_for(client_for(address).await)
            .acquire_application_operation_with_context(
                "takeover",
                &ServiceType::Userapp,
                Some(&context),
            )
            .await;
        assert!(
            matches!(
                &result,
                Err(ContainerRuntimeError::OperationInProgress(operation))
                    if operation.operation_id.as_deref() == Some("winning-operation")
            ),
            "racing takeover must surface the actual winner's identity"
        );
        server.await.expect("adapter assertions");
    })
    .await
    .expect("takeover race within budget");
}

/// 迁移回退：无 Lease 对象时按 legacy ConfigMap 校验并释放（存量 PG
/// 绑定里的旧 receipt 逐字节兼容）。
#[tokio::test]
async fn captured_release_falls_back_to_legacy_configmap() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let server = tokio::spawn(async move {
            // 先 Lease 探测 → 404。
            let (mut stream, _) = listener.accept().await.expect("lease probe");
            let (head, _) = read_request(&mut stream).await;
            assert!(
                head.contains("/leases/rcoder-operation-prod-legacy"),
                "{head}"
            );
            write_reply(&mut stream, 404, &status(404, "not found")).await;

            // ConfigMap GET → 存量身份。
            let (mut stream, _) = listener.accept().await.expect("configmap read");
            let (head, _) = read_request(&mut stream).await;
            assert!(
                head.contains("/configmaps/rcoder-operation-prod-legacy"),
                "{head}"
            );
            write_reply(
                &mut stream,
                200,
                &serde_json::json!({
                    "apiVersion": "v1", "kind": "ConfigMap",
                    "metadata": {
                        "name": "rcoder-operation-prod-legacy",
                        "namespace": "lease-test",
                        "uid": "legacy-uid", "resourceVersion": "5",
                        "labels": {
                            "rcoder.io/operation-app": "legacy",
                            "rcoder.io/operation-family": ServiceType::Userapp.to_string(),
                        },
                        "annotations": {"rcoder.io/legacy-operation-id": "legacy-token"},
                    },
                }),
            )
            .await;

            let (mut stream, _) = listener.accept().await.expect("configmap delete");
            let (head, body) = read_request(&mut stream).await;
            assert!(head.starts_with("DELETE "), "{head}");
            let preconditions: serde_json::Value =
                serde_json::from_slice(&body).expect("release body");
            assert_eq!(preconditions["preconditions"]["uid"], "legacy-uid");
            assert_eq!(preconditions["preconditions"]["resourceVersion"], "5");
            write_reply(
                &mut stream,
                200,
                &serde_json::json!({"apiVersion":"v1","kind":"Status",
                        "status":"Success","code":200}),
            )
            .await;
        });
        let context = context_for("legacy", "legacy-operation");
        let receipt = shared_types::UserAppOperationLeaseReceipt::Kubernetes {
            service_type: ServiceType::Userapp,
            namespace: "lease-test".into(),
            name: "rcoder-operation-prod-legacy".into(),
            uid: "legacy-uid".into(),
            resource_version: "5".into(),
            token: "legacy-token".into(),
        };
        runtime_for(client_for(address).await)
            .release_captured_application_operation(&context, &receipt)
            .await
            .expect("legacy fallback release");
        server.await.expect("adapter assertions");
    })
    .await
    .expect("legacy fallback within budget");
}

/// 释放时的身份防线（D2 语义更新）：Lease 已被别的持有者接管（uid 不符）
/// → 对旧回执是**已释放态**（Ok，清理链可继续 forget），但后继者的锁
/// 绝不被删——服务端必须只观察到一次 GET，任何 DELETE 都会让 release
/// 失败。修复前这里是 Err，喂进清理链造成永久重试与 completed→fence。
#[tokio::test]
async fn captured_release_treats_taken_over_lease_as_released_without_deleting() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("lease probe");
            let (head, _) = read_request(&mut stream).await;
            assert!(
                head.starts_with("GET "),
                "taken-over lease must only be observed, never deleted: {head}"
            );
            write_reply(
                &mut stream,
                200,
                &lease_json("someone-else", "12", Some("other-operation"), 0, 4),
            )
            .await;
        });
        let context = context_for("takeover", "live-operation");
        let receipt = shared_types::UserAppOperationLeaseReceipt::Kubernetes {
            service_type: ServiceType::Userapp,
            namespace: "lease-test".into(),
            name: "rcoder-operation-prod-takeover".into(),
            uid: "dead-holder".into(),
            resource_version: "10".into(),
            token: "live-operation".into(),
        };
        runtime_for(client_for(address).await)
            .release_captured_application_operation(&context, &receipt)
            .await
            .expect("taken-over lease is a released state for the old receipt");
        server.await.expect("adapter assertions");
    })
    .await
    .expect("taken-over release within budget");
}

#[tokio::test]
async fn compute_lease_lost_create_reply_is_discoverable_and_late_release_spares_successor() {
    use container_runtime_api::UserAppDeploymentRuntime as _;
    use shared_types::{ComputeLeaseInspection, UserAppExecutionContext, UserAppOperationScope};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let deletes = Arc::new(AtomicUsize::new(0));
        let observed_deletes = deletes.clone();
        let expire = Arc::new(AtomicBool::new(false));
        let server_expire = expire.clone();
        let server = tokio::spawn(async move {
            let mut stored: Option<serde_json::Value> = None;
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (head, body) = read_request(&mut stream).await;
                if head.starts_with("POST ") {
                    if stored.is_some() {
                        write_reply(&mut stream, 409, &status(409, "lease exists")).await;
                        continue;
                    }
                    let mut object: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    object["metadata"]["uid"] = "same-lease-uid".into();
                    object["metadata"]["resourceVersion"] = "1".into();
                    assert_eq!(object["metadata"]["annotations"]["rcoder.io/compute-lease"], "true");
                    stored = Some(object);
                    // The first create commits, but the client never gets its reply.
                } else if head.starts_with("GET ") {
                    match &mut stored {
                        Some(object) => {
                            if server_expire.load(Ordering::SeqCst) {
                                object["spec"]["renewTime"] = "2000-01-01T00:00:00.000000Z".into();
                            }
                            write_reply(&mut stream, 200, object).await;
                        }
                        None => write_reply(&mut stream, 404, &status(404, "absent")).await,
                    }
                } else if head.starts_with("PATCH ") {
                    let patch: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let object = stored.as_mut().unwrap();
                    assert_eq!(patch["metadata"]["resourceVersion"], object["metadata"]["resourceVersion"]);
                    let annotations = object["metadata"]["annotations"].as_object_mut().unwrap();
                    for (key, value) in patch["metadata"]["annotations"].as_object().unwrap() {
                        if value.is_null() {
                            annotations.remove(key);
                        } else {
                            annotations.insert(key.clone(), value.clone());
                        }
                    }
                    object["metadata"]["labels"] = patch["metadata"]["labels"].clone();
                    object["metadata"]["resourceVersion"] = "2".into();
                    object["spec"] = patch["spec"].clone();
                    write_reply(&mut stream, 200, object).await;
                } else if head.starts_with("DELETE ") {
                    let params: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let object = stored.take().unwrap();
                    assert_eq!(params["preconditions"]["uid"], object["metadata"]["uid"]);
                    assert_eq!(params["preconditions"]["resourceVersion"], object["metadata"]["resourceVersion"]);
                    observed_deletes.fetch_add(1, Ordering::SeqCst);
                    write_reply(&mut stream, 200, &object).await;
                } else {
                    panic!("unexpected request: {head}");
                }
            }
        });
        let runtime = runtime_for(client_for(address).await);
        let context = UserAppExecutionContext {
            app_id: "computelease".into(),
            lifecycle_id: "life".into(),
            operation_id: "sameoperation".into(),
            executor_id: "firstattempt".into(),
            request_fingerprint: "a".repeat(64),
        };
        assert!(runtime.prepare_compute_operation(&context, UserAppOperationScope::Prod).await.is_err());
        let ComputeLeaseInspection::Discovered { receipt: original, attempt } = runtime
            .inspect_compute_drain_lease(&context, UserAppOperationScope::Prod, None)
            .await.unwrap()
        else { panic!("lost reply receipt must be recovered"); };
        assert_eq!(attempt, context);
        let mut next_context = context.clone();
        next_context.executor_id = "secondattempt".into();
        assert!(matches!(
            runtime.inspect_compute_drain_lease(&next_context, UserAppOperationScope::Prod, None).await.unwrap(),
            ComputeLeaseInspection::Discovered { attempt, .. } if attempt == context
        ));
        let mut foreign = context.clone();
        foreign.request_fingerprint = "b".repeat(64);
        assert!(matches!(
            runtime.inspect_compute_drain_lease(&foreign, UserAppOperationScope::Prod, None).await.unwrap(),
            ComputeLeaseInspection::IdentityChanged(_)
        ));
        // A competing acquisition can take over the very same Lease object.
        // UID alone must not authorize a late release from the previous attempt.
        expire.store(true, Ordering::SeqCst);
        let next = runtime.prepare_compute_operation(&next_context, UserAppOperationScope::Prod).await.unwrap();
        expire.store(false, Ordering::SeqCst);
        let receipt = next.receipt().unwrap();
        match (&original, &receipt) {
            (shared_types::UserAppOperationLeaseReceipt::Kubernetes { uid: old_uid, token: old_token, .. },
             shared_types::UserAppOperationLeaseReceipt::Kubernetes { uid, token, .. }) => {
                assert_eq!(uid, old_uid);
                assert_ne!(token, old_token);
                assert_eq!(token, &next_context.executor_id);
            }
            _ => panic!("Kubernetes receipts required"),
        }
        assert!(matches!(
            runtime.inspect_compute_drain_lease(&context, UserAppOperationScope::Prod, Some(&original)).await.unwrap(),
            ComputeLeaseInspection::IdentityChanged(_)
        ));
        runtime.release_app_operation_receipt(&context, &original).await.unwrap();
        assert_eq!(deletes.load(Ordering::SeqCst), 0);
        next.release().await.unwrap();
        assert_eq!(deletes.load(Ordering::SeqCst), 1);
        server.abort();
    }).await.expect("bounded compute lease protocol test");
}

#[tokio::test]
async fn deletion_retirement_preserves_replacements_and_recovers_lost_patch_reply() {
    use shared_types::{
        AppDeletionSnapshot, AppResourceIdentity, AppResourceKind, DeletionInspection,
        UserAppExecutionContext,
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        for scenario in ["retire", "already-retired", "lost-reply", "replacement", "terminating", "foreign-life"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let address = listener.local_addr().expect("address");
            let server = tokio::spawn(async move {
                let requests = if scenario == "lost-reply" { 7 } else if scenario == "retire" || scenario == "already-retired" { 4 } else { 3 };
                for step in 0..requests {
                    let (mut stream, _) = listener.accept().await.expect("request");
                    let (head, body) = read_request(&mut stream).await;
                    let phase = if step >= 4 { step - 4 } else { step };
                    let first = head.lines().next().expect("request line");
                    if phase < 2 {
                        assert!(first.starts_with("GET "));
                        assert!(first.contains(if phase == 0 { "/leases/" } else { "/configmaps/" }));
                        write_reply(&mut stream, 404, &status(404, "no original holder")).await;
                    } else if phase == 2 {
                        assert!(first.starts_with("GET /api/v1/namespaces/lease-test/persistentvolumeclaims/original-volume"));
                        let mut metadata = serde_json::json!({"name":"original-volume", "uid": if scenario == "replacement" { "replacement-uid" } else { "original-uid" }, "resourceVersion": if step >= 4 { "43" } else { "42" }, "annotations":{"rcoder.io/lifecycle-id":if scenario == "foreign-life" { "different-life" } else { "life" }}});
                        if scenario == "already-retired" { metadata["annotations"]["rcoder.io/deletion-retired-operation"] = "purge-old".into(); }
                        if scenario == "terminating" { metadata["deletionTimestamp"] = "2026-01-01T00:00:00Z".into(); }
                        write_reply(&mut stream, 200, &serde_json::json!({"kind":"PersistentVolumeClaim", "apiVersion":"v1", "metadata":metadata})).await;
                    } else {
                        assert!(first.starts_with("PATCH /api/v1/namespaces/lease-test/persistentvolumeclaims/original-volume"));
                        let patch: serde_json::Value = serde_json::from_slice(&body).expect("patch body");
                        assert_eq!(patch["metadata"]["uid"], "original-uid");
                        assert_eq!(patch["metadata"]["resourceVersion"], "42");
                        assert_eq!(patch["metadata"]["annotations"]["rcoder.io/deletion-retired-operation"], "purge-old");
                        if scenario == "already-retired" {
                            assert!(patch["metadata"]["annotations"]["rcoder.io/deletion-retired-nonce"].as_str().is_some_and(|nonce| !nonce.is_empty()), "a repeated retirement must still change the object");
                        } else {
                            assert!(patch["metadata"]["annotations"].get("rcoder.io/deletion-retired-nonce").is_none());
                        }
                        assert!(patch.get("spec").is_none(), "retirement must not change replicas or volume data");
                        if scenario != "lost-reply" {
                            write_reply(&mut stream, 200, &serde_json::json!({"kind":"PersistentVolumeClaim", "apiVersion":"v1", "metadata":{"name":"original-volume", "uid":"original-uid", "resourceVersion":"43"}})).await;
                        }
                    }
                    stream.shutdown().await.expect("close");
                }
            });
            drop(rustls::crypto::ring::default_provider().install_default());
            let config = kube::Config::new(format!("http://{address}").parse().expect("URI"));
            let runtime = runtime_for(kube::Client::try_from(config).expect("client"));
            let context = UserAppExecutionContext { app_id:"app".into(), lifecycle_id:"life".into(), operation_id:"purge-old".into(), executor_id:"old-executor".into(), request_fingerprint:"0".repeat(64) };
            let snapshot = AppDeletionSnapshot { app_id:"app".into(), operation_id:"capture-old".into(), directories:None, resources:vec![AppResourceIdentity { kind:AppResourceKind::PersistentVolumeClaim, name:"original-volume".into(), uid:"original-uid".into(), resource_version:Some("42".into()) }] };
            let mut result = runtime.inspect_captured_deletion(&context, ServiceType::Userapp, None, &snapshot.resources).await;
            if scenario == "lost-reply" {
                assert!(result.is_err(), "lost remote reply must remain unknown");
                result = runtime.inspect_captured_deletion(&context, ServiceType::Userapp, None, &snapshot.resources).await;
            }
            match (scenario, result.expect("inspect")) {
                ("terminating", DeletionInspection::Unknown(_)) => {},
                ("foreign-life", DeletionInspection::ForeignIdentity(_)) => {},
                ("replacement", DeletionInspection::ConfirmedQuiescent { remaining_resources }) => assert_eq!(remaining_resources[0].uid, "replacement-uid"),
                (_, DeletionInspection::ConfirmedQuiescent { remaining_resources }) => {
                    assert_eq!(remaining_resources[0].uid, "original-uid");
                    assert_eq!(remaining_resources[0].resource_version.as_deref(), Some("43"), "recovery evidence must include the actual retired resource version");
                },
                (_, other) => panic!("unexpected retirement outcome: {other:?}"),
            }
            server.await.expect("wire assertions");
        }
    }).await.expect("bounded retirement scenarios");
}

#[tokio::test]
async fn deletion_retirement_after_lease_takeover_never_deletes_successor_lease() {
    use shared_types::{
        AppResourceIdentity, AppResourceKind, DeletionInspection, UserAppOperationLeaseReceipt,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        for step in 0..5 {
            let (mut stream, _) = listener.accept().await.expect("request");
            let (head, body) = read_request(&mut stream).await;
            let first = head.lines().next().expect("request line");
            assert!(
                !first.starts_with("DELETE"),
                "successor lease/resources must be preserved"
            );
            let response = if matches!(step, 0 | 1 | 4) {
                assert!(first.starts_with("GET /apis/coordination.k8s.io/v1/namespaces/lease-test/leases/rcoder-operation-prod-takeover"));
                let mut successor = lease_json("successor-uid", "20", Some("new-operation"), 0, 1);
                successor["metadata"]["annotations"]["rcoder.io/lifecycle-id"] =
                    "lifecycle-one".into();
                successor
            } else {
                assert!(first.contains("/persistentvolumeclaims/original-volume"));
                if step == 3 {
                    assert!(first.starts_with("PATCH "));
                    let patch: serde_json::Value =
                        serde_json::from_slice(&body).expect("patch body");
                    assert_eq!(patch["metadata"]["uid"], "original-volume-uid");
                    assert_eq!(patch["metadata"]["resourceVersion"], "7");
                    assert!(patch.get("spec").is_none());
                } else {
                    assert!(first.starts_with("GET "));
                }
                serde_json::json!({"kind":"PersistentVolumeClaim", "apiVersion":"v1", "metadata":{"name":"original-volume", "uid":"original-volume-uid", "resourceVersion":if step == 3 { "8" } else { "7" }, "annotations":{"rcoder.io/lifecycle-id":"lifecycle-one"}}})
            };
            write_reply(&mut stream, 200, &response).await;
            stream.shutdown().await.expect("close");
        }
    });
    let runtime = runtime_for(client_for(address).await);
    let context = context_for("takeover", "old-purge");
    let original = UserAppOperationLeaseReceipt::Kubernetes {
        service_type: ServiceType::Userapp,
        namespace: "lease-test".into(),
        name: "rcoder-operation-prod-takeover".into(),
        uid: "original-lease-uid".into(),
        resource_version: "1".into(),
        token: "original-holder".into(),
    };
    let resources = vec![AppResourceIdentity {
        kind: AppResourceKind::PersistentVolumeClaim,
        name: "original-volume".into(),
        uid: "original-volume-uid".into(),
        resource_version: Some("7".into()),
    }];
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        assert!(matches!(runtime.inspect_captured_deletion(&context, ServiceType::Userapp, Some(&original), &resources).await.expect("inspect"), DeletionInspection::ConfirmedQuiescent { remaining_resources } if remaining_resources.len() == 1));
        runtime.release_captured_application_operation(&context, &original).await.expect("release old authority without touching successor");
        server.await.expect("wire assertions");
    }).await.expect("bounded lease takeover reconciliation");
}

#[tokio::test]
async fn vacant_serving_acquisition_never_takes_over_an_expired_or_foreign_mutex() {
    drop(rustls::crypto::ring::default_provider().install_default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        let (mut stream, _) = listener.accept().await.unwrap();
        let (head, _) = read_request(&mut stream).await;
        requests.push(head.lines().next().unwrap().to_owned());
        write_reply(&mut stream, 409, &status(409, "occupied")).await;
        let (mut stream, _) = listener.accept().await.unwrap();
        let (head, _) = read_request(&mut stream).await;
        requests.push(head.lines().next().unwrap().to_owned());
        let mut occupied = lease_json("foreign-uid", "41", Some("foreign-holder"), 3600, 0);
        occupied["metadata"]["labels"]["rcoder.io/operation-app"] = "another-app".into();
        write_reply(&mut stream, 200, &occupied).await;
        requests
    });
    let client = kube::Client::try_from(kube::Config::new(
        format!("http://{address}").parse().unwrap(),
    ))
    .unwrap();
    let runtime = runtime_for(client);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        runtime.acquire_vacant_application_operation("takeover"),
    )
    .await
    .unwrap();
    assert!(
        matches!(result, Err(ContainerRuntimeError::OperationInProgress(_))),
        "No create409 path may proceed to a takeover/renew/release"
    );
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].starts_with("POST "));
    assert!(requests[1].starts_with("GET "));
}

/// 陈旧 Running EnsureBuilder 的免回执权威观测：holder/注解身份区分 + 过期
/// 判定 + 缺席/传输失败。身份不符一律 Foreign（不可判断、不可释放），活续
/// 约 = ActiveOriginal，只有"本执行身份 + 已过期"才给 ExpiredOriginal。
#[tokio::test]
async fn unbound_builder_authority_observation_distinguishes_identity_and_expiry() {
    use container_runtime_api::UnboundBuilderCreationAuthority;
    let base_context = || shared_types::UserAppExecutionContext {
        app_id: "unbound-app".into(),
        lifecycle_id: "lifecycle-unbound".into(),
        operation_id: "op-unbound".into(),
        executor_id: "executor-unbound".into(),
        request_fingerprint: "ab".repeat(32),
    };
    let builder_lease = |renew_age_secs: i64| {
        let renew = (k8s_openapi::jiff::Timestamp::now()
            - k8s_openapi::jiff::SignedDuration::from_secs(renew_age_secs))
        .to_string();
        let context = base_context();
        serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1", "kind": "Lease",
            "metadata": {
                "name": "rcoder-operation-builder-unbound-app",
                "namespace": "lease-test",
                "uid": "lease-uid-1", "resourceVersion": "12",
                "labels": {
                    "rcoder.io/operation-app": "unbound-app",
                    "rcoder.io/operation-family": ServiceType::UserappBuilder.to_string(),
                },
                "annotations": {
                    "rcoder.io/operation-id": context.operation_id,
                    "rcoder.io/lifecycle-id": context.lifecycle_id,
                    "rcoder.io/executor-id": context.executor_id,
                    "rcoder.io/request-fingerprint": context.request_fingerprint,
                    "rcoder.io/lease-token": context.executor_id,
                    "rcoder.io/compute-lease": "true",
                },
            },
            "spec": {
                "holderIdentity": format!("{}:{}", context.executor_id, context.operation_id),
                "leaseDurationSeconds": LEASE_TTL_SECONDS,
                "acquireTime": renew,
                "renewTime": renew,
                "leaseTransitions": 0,
            },
        })
    };
    for variant in 0..14 {
        let context = base_context();
        let mut lease = builder_lease(3600);
        let mut code = 200;
        match variant {
            0 => {}
            1 => {
                lease["spec"]["renewTime"] = k8s_openapi::jiff::Timestamp::now().to_string().into()
            }
            2 => lease["spec"]["holderIdentity"] = "successor:op-later".into(),
            3 => {
                code = 404;
                lease = status(404, "absent");
            }
            4 => {
                lease["metadata"]["annotations"]["rcoder.io/executor-id"] =
                    "foreign-executor".into()
            }
            5 => {
                // 历史部分戳记：只剩 holder 字符串绑定身份。
                lease["metadata"]["annotations"] = serde_json::json!({});
            }
            6 => {
                lease["metadata"]["annotations"]["rcoder.io/lease-token"] = "successor-token".into()
            }
            7 => {
                lease["metadata"]["deletionTimestamp"] =
                    k8s_openapi::jiff::Timestamp::now().to_string().into()
            }
            8 => {
                lease["spec"].as_object_mut().unwrap().remove("renewTime");
            }
            9 => lease["spec"]["leaseDurationSeconds"] = 0.into(),
            10 => {
                lease["metadata"].as_object_mut().unwrap().remove("uid");
            }
            11 => lease["metadata"]["annotations"]["rcoder.io/lifecycle-id"] = "".into(),
            12 | 13 => {}
            _ => unreachable!(),
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (head, _) = read_request(&mut stream).await;
            assert!(
                head.starts_with("GET ")
                    && head.contains("/configmaps/rcoder-operation-builder-unbound-app"),
                "{head}"
            );
            if variant == 12 {
                write_reply(&mut stream, 200, &serde_json::json!({"apiVersion":"v1", "kind":"ConfigMap", "metadata":{"name":"rcoder-operation-builder-unbound-app"}})).await;
                return;
            }
            if variant == 13 {
                write_reply(
                    &mut stream,
                    403,
                    &status(403, "legacy observation forbidden"),
                )
                .await;
                return;
            }
            write_reply(&mut stream, 404, &status(404, "legacy absent")).await;
            stream.shutdown().await.unwrap();
            let (mut stream, _) = listener.accept().await.unwrap();
            let (head, body) = read_request(&mut stream).await;
            assert!(
                head.starts_with("GET ")
                    && head.contains("/leases/rcoder-operation-builder-unbound-app"),
                "{head}"
            );
            assert!(body.is_empty(), "authority observation is read-only");
            write_reply(&mut stream, code, &lease).await;
        });
        let runtime = runtime_for(client_for(address).await);
        let result = runtime
            .observe_unbound_builder_creation_authority(&context)
            .await;
        server.await.expect("wire assertions");
        match variant {
            0 => assert_eq!(
                result.unwrap(),
                UnboundBuilderCreationAuthority::ExpiredOriginal {
                    holder: "executor-unbound:op-unbound".into(),
                    receipt: shared_types::UserAppOperationLeaseReceipt::Kubernetes {
                        service_type: ServiceType::UserappBuilder,
                        namespace: "lease-test".into(),
                        name: "rcoder-operation-builder-unbound-app".into(),
                        uid: "lease-uid-1".into(),
                        resource_version: "12".into(),
                        token: "executor-unbound".into()
                    },
                }
            ),
            1 => assert_eq!(
                result.unwrap(),
                UnboundBuilderCreationAuthority::ActiveOriginal
            ),
            2 | 4 | 5 | 6 | 7 | 8 | 9 | 10 | 11 | 12 => assert!(
                matches!(
                    result.unwrap(),
                    UnboundBuilderCreationAuthority::Foreign { .. }
                ),
                "variant {variant}: identity mismatch must stay foreign"
            ),
            3 => assert_eq!(result.unwrap(), UnboundBuilderCreationAuthority::Absent),
            13 => assert!(
                result.is_err(),
                "legacy observation errors must stay unknown"
            ),
            _ => unreachable!(),
        }
    }
    // 传输失败传播为 Err（保持不判死）。
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (_head, _body) = read_request(&mut stream).await;
        write_reply(&mut stream, 500, &status(500, "transport unavailable")).await;
    });
    let runtime = runtime_for(client_for(address).await);
    let result = runtime
        .observe_unbound_builder_creation_authority(&base_context())
        .await;
    server.abort();
    drop(server.await);
    assert!(result.is_err(), "transport failures must propagate");
}
