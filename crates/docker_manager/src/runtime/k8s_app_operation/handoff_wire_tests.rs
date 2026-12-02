//! Actual kube HTTP protocol, including an accepted PATCH whose reply is lost.
use super::*;
use container_runtime_api::{ComputeHandoff, UserAppDeploymentRuntime as _};
use shared_types::{ComputeLeaseInspection, UserAppOperationScope};
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

#[tokio::test]
async fn compute_handoff_checks_real_renewal_exact_attempt_and_unknown_patch_without_deleting() {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        for scope in [UserAppOperationScope::Dev, UserAppOperationScope::Prod] {
            for scenario in ["live", "expired", "executor", "token", "holder", "missing-optional", "lost-patch", "cas-loser", "stale-attempt", "stale-live"] {
                let context = context_for("handoff", "original");
                let family = shared_types::compute_lease_family(scope).unwrap();
                let name = operation_name(&context.app_id, &family).unwrap();
                let renew = if scenario == "live" || scenario == "stale-live" { lease_now().0.to_string() } else { "2000-01-01T00:00:00.000000Z".into() };
                let mut object = serde_json::json!({
                    "apiVersion":"coordination.k8s.io/v1", "kind":"Lease",
                    "metadata":{"namespace":"lease-test", "name":name, "uid":"original-uid", "resourceVersion":"42",
                        "labels":{"rcoder.io/operation-app":context.app_id, "rcoder.io/operation-family":family.to_string()},
                        "annotations":{"rcoder.io/application-id":context.app_id,"rcoder.io/operation-id":context.operation_id,"rcoder.io/lifecycle-id":context.lifecycle_id,"rcoder.io/executor-id":context.executor_id,"rcoder.io/request-fingerprint":context.request_fingerprint,"rcoder.io/compute-lease":"true","rcoder.io/lease-token":context.executor_id}},
                    "spec":{"holderIdentity":format!("{}:{}",context.executor_id,context.operation_id),"renewTime":renew,"leaseDurationSeconds":LEASE_TTL_SECONDS}
                });
                match scenario {
                    "executor" => object["metadata"]["annotations"]["rcoder.io/executor-id"] = "another-attempt".into(),
                    "token" => object["metadata"]["annotations"]["rcoder.io/lease-token"] = "another-token".into(),
                    "holder" => object["spec"]["holderIdentity"] = "another:original".into(),
                    "missing-optional" => { object["metadata"]["annotations"].as_object_mut().unwrap().remove("rcoder.io/application-id"); }
                    "stale-attempt" | "stale-live" => {
                        object["metadata"]["annotations"]["rcoder.io/executor-id"] = "previous-attempt".into();
                        object["metadata"]["annotations"]["rcoder.io/lease-token"] = "previous-attempt".into();
                        object["spec"]["holderIdentity"] = "previous-attempt:original".into();
                    }
                    _ => {}
                }
                let original = object.clone();
                let stored = Arc::new(Mutex::new(object));
                let patches = Arc::new(AtomicUsize::new(0));
                let deletes = Arc::new(AtomicUsize::new(0));
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let (server_stored, server_patches, server_deletes) = (stored.clone(), patches.clone(), deletes.clone());
                let server = tokio::spawn(async move {
                    loop {
                        let (mut stream, _) = listener.accept().await.unwrap();
                        let (head, bytes) = read_request(&mut stream).await;
                        if head.starts_with("GET ") {
                            let object = server_stored.lock().unwrap().clone();
                            write_reply(&mut stream, 200, &object).await;
                        } else if head.starts_with("PATCH ") {
                            server_patches.fetch_add(1, Ordering::SeqCst);
                            let patch: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                            assert_eq!(patch["metadata"]["uid"], "original-uid");
                            assert_eq!(patch["metadata"]["resourceVersion"], "42");
                            assert!(patch["metadata"].get("annotations").is_none(), "retaining must not rekey the original attempt");
                            if scenario == "cas-loser" { write_reply(&mut stream, 409, &status(409, "renewal won")).await; continue; }
                            let updated = {
                                let mut object = server_stored.lock().unwrap();
                                object["spec"]["renewTime"] = patch["spec"]["renewTime"].clone();
                                object["metadata"]["resourceVersion"] = "43".into();
                                object.clone()
                            };
                            if scenario == "lost-patch" { continue; }
                            write_reply(&mut stream, 200, &updated).await;
                        } else {
                            if head.starts_with("DELETE ") { server_deletes.fetch_add(1, Ordering::SeqCst); }
                            write_reply(&mut stream, 409, &status(409, "unexpected write")).await;
                            panic!("handoff must not POST/DELETE: {head}");
                        }
                    }
                });
                let runtime = runtime_for(client_for(address).await);
                let bound = shared_types::UserAppOperationLeaseReceipt::Kubernetes { service_type: family, namespace:"lease-test".into(), name, uid:"original-uid".into(), resource_version:"42".into(), token:context.executor_id.clone() };
                let result = runtime.prepare_compute_handoff(&context, scope, (scenario == "missing-optional").then_some(&bound)).await;
                match scenario {
                    "live" | "cas-loser" | "stale-live" => assert!(matches!(result.unwrap(), ComputeHandoff::Held)),
                    "executor" | "token" | "holder" => assert!(matches!(result.unwrap(), ComputeHandoff::Deferred(observed) if matches!(*observed, ComputeLeaseInspection::IdentityChanged(_)))),
                    "lost-patch" => assert!(result.is_err(), "unknown PATCH cannot become permission to revoke"),
                    "stale-attempt" => {
                        let ComputeHandoff::Deferred(observed) = result.unwrap() else { panic!("stale original attempt requires store fencing proof"); };
                        let ComputeLeaseInspection::Discovered { attempt, .. } = *observed else { panic!("stale original attempt requires its actual identity"); };
                        assert_eq!(attempt.operation_id, context.operation_id);
                        assert_eq!(attempt.executor_id, "previous-attempt");
                        assert_eq!(patches.load(Ordering::SeqCst), 0);
                    }
                    "expired" | "missing-optional" => {
                        let ComputeHandoff::Acquired { guard, original_absent } = result.unwrap() else { panic!("exact expired original can be retained"); };
                        assert!(!original_absent);
                        drop(guard); // cancellation/CAS loss does not delete the original object
                    }
                    _ => unreachable!(),
                }
                assert_eq!(deletes.load(Ordering::SeqCst), 0);
                let observed = stored.lock().unwrap().clone();
                assert_eq!(observed["metadata"]["uid"], original["metadata"]["uid"]);
                assert_eq!(observed["metadata"]["annotations"], original["metadata"]["annotations"]);
                assert_eq!(observed["spec"]["holderIdentity"], original["spec"]["holderIdentity"]);
                if ["live", "executor", "token", "holder", "stale-attempt", "stale-live"].contains(&scenario) { assert_eq!(patches.load(Ordering::SeqCst), 0); assert_eq!(observed, original); }
                server.abort();
            }
        }
    }).await.expect("bounded native Lease handoff protocol");
}

/// K8s 的交接只能观察缺席。恢复器随后以原执行身份登记围栏：只创建、不接管，
/// 形状与创建执行者自己的租约一致（持有者 `executor:operation`、四个执行注解、
/// 没有 compute 专用的 token），释放时带 uid + 当前 resourceVersion 前置条件。
#[tokio::test]
async fn absent_compute_fence_is_created_under_the_original_identity_and_never_taken_over() {
    use shared_types::UserAppOperationLeaseReceipt;
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        // 没有租约；有一个仍在续约的；有一个早已过期的（过期也不是接管的理由）。
        for occupied in [None, Some(0), Some(3600)] {
            let context = context_for("fenceapp", "orphan-operation");
            let family = shared_types::compute_lease_family(UserAppOperationScope::Dev).unwrap();
            let name = operation_name(&context.app_id, &family).unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let writes = Arc::new(Mutex::new(Vec::<String>::new()));
            let server_writes = writes.clone();
            let server_name = name.clone();
            let server_context = context.clone();
            let server = tokio::spawn(async move {
                let mut object = occupied.map(|renew_age_secs| {
                    lease_json(
                        "current-holder",
                        "5",
                        Some("other-operation"),
                        renew_age_secs,
                        3,
                    )
                });
                loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let (head, body) = read_request(&mut stream).await;
                    let path = head
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap()
                        .split('?')
                        .next()
                        .unwrap()
                        .to_owned();
                    if head.starts_with("GET ") && path.contains("/configmaps/") {
                        write_reply(&mut stream, 404, &status(404, "not found")).await;
                    } else if head.starts_with("GET ") {
                        match &object {
                            Some(object) => write_reply(&mut stream, 200, object).await,
                            None => write_reply(&mut stream, 404, &status(404, "not found")).await,
                        }
                    } else if head.starts_with("POST ") {
                        assert!(path.ends_with("/leases"), "{path}");
                        if object.is_some() {
                            write_reply(&mut stream, 409, &status(409, "AlreadyExists")).await;
                            continue;
                        }
                        let mut created: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(created["metadata"]["name"], server_name);
                        assert_eq!(
                            created["metadata"]["labels"]["rcoder.io/operation-app"],
                            server_context.app_id
                        );
                        assert_eq!(
                            created["metadata"]["labels"]["rcoder.io/operation-family"],
                            family.to_string()
                        );
                        let annotations = created["metadata"]["annotations"]
                            .as_object()
                            .expect("execution annotations");
                        assert_eq!(
                            annotations["rcoder.io/operation-id"],
                            server_context.operation_id
                        );
                        assert_eq!(
                            annotations["rcoder.io/lifecycle-id"],
                            server_context.lifecycle_id
                        );
                        assert_eq!(
                            annotations["rcoder.io/executor-id"],
                            server_context.executor_id
                        );
                        assert_eq!(
                            annotations["rcoder.io/request-fingerprint"],
                            server_context.request_fingerprint
                        );
                        for compute_only in [
                            "rcoder.io/compute-lease",
                            "rcoder.io/lease-token",
                            "rcoder.io/legacy-operation-id",
                        ] {
                            assert!(
                                annotations.get(compute_only).is_none(),
                                "{compute_only} must not be stamped on a creation fence"
                            );
                        }
                        assert_eq!(
                            annotations
                                .get(SETTLEMENT_REGISTERED)
                                .and_then(serde_json::Value::as_str),
                            Some("true"),
                            "a registered fence carries the marker its crash recovery relies on"
                        );
                        assert!(
                            annotations.get(SETTLEMENT_RETAINED).is_none(),
                            "only a retained original wears the retention marker"
                        );
                        assert_eq!(
                            created["spec"]["holderIdentity"],
                            format!(
                                "{}:{}",
                                server_context.executor_id, server_context.operation_id
                            )
                        );
                        assert_eq!(created["spec"]["leaseTransitions"], 0);
                        assert_eq!(created["spec"]["leaseDurationSeconds"], LEASE_TTL_SECONDS);
                        assert!(created["spec"]["acquireTime"].is_string());
                        created["metadata"]["uid"] = "fence-uid".into();
                        created["metadata"]["resourceVersion"] = "11".into();
                        object = Some(created.clone());
                        write_reply(&mut stream, 201, &created).await;
                    } else if head.starts_with("DELETE ") {
                        server_writes.lock().unwrap().push(head.clone());
                        let params: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        let current = object.as_ref().expect("only an owned fence is deleted");
                        assert_eq!(params["preconditions"]["uid"], current["metadata"]["uid"]);
                        assert_eq!(
                            params["preconditions"]["resourceVersion"],
                            current["metadata"]["resourceVersion"]
                        );
                        let current = object.take().unwrap();
                        write_reply(&mut stream, 200, &current).await;
                    } else {
                        server_writes.lock().unwrap().push(head.clone());
                        panic!("a registered fence never patches or takes over: {head}");
                    }
                }
            });
            let runtime = runtime_for(client_for(address).await);
            let fence = runtime
                .register_absent_compute_k8s_fence(&context, UserAppOperationScope::Dev)
                .await
                .unwrap();
            if occupied.is_some() {
                assert!(
                    fence.is_none(),
                    "a name that is occupied again belongs to its current holder"
                );
                assert!(
                    writes.lock().unwrap().is_empty(),
                    "an occupied name is neither taken over nor deleted"
                );
            } else {
                let fence = fence.expect("the absent name is registered");
                assert_eq!(
                    fence.receipt(),
                    Some(UserAppOperationLeaseReceipt::Kubernetes {
                        service_type: family,
                        namespace: "lease-test".into(),
                        name: name.clone(),
                        uid: "fence-uid".into(),
                        resource_version: "11".into(),
                        token: context.operation_id.clone(),
                    })
                );
                fence
                    .release()
                    .await
                    .expect("the holder releases its own fence");
            }
            let before = writes.lock().unwrap().len();
            assert!(
                runtime
                    .register_absent_compute_k8s_fence(&context, UserAppOperationScope::Prod)
                    .await
                    .unwrap()
                    .is_none(),
                "production compute leases are attempt-specific and never registered"
            );
            assert_eq!(writes.lock().unwrap().len(), before);
            server.abort();
        }
    })
    .await
    .expect("bounded absent fence registration");
}

/// 交接用原 uid/token 续约保留原对象，但开启新的持有代次（leaseTransitions+1）：
/// 上一代的句柄——比如续约停了很久、其实还活着的旧执行者——续约即 Lost、释放
/// 视为已被接管，不会在 guard 放手之后把这份租约重新续活；新一代照常续约与释放。
#[tokio::test]
async fn compute_handoff_retention_leaves_the_previous_holder_generation_behind() {
    use container_runtime_api::UserAppDeploymentRuntime as _;
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        let context = context_for("handoff", "original");
        let scope = UserAppOperationScope::Dev;
        let family = shared_types::compute_lease_family(scope).unwrap();
        let name = operation_name(&context.app_id, &family).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let stored = Arc::new(Mutex::new(
            // The original holder's lease: expired, still on its second holder generation.
            Option::<serde_json::Value>::None,
        ));
        let patches = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let deletes = Arc::new(AtomicUsize::new(0));
        let (server_stored, server_patches, server_deletes) =
            (stored.clone(), patches.clone(), deletes.clone());
        let server_name = name.clone();
        let server_context = context.clone();
        let server = tokio::spawn(async move {
            *server_stored.lock().unwrap() = Some(serde_json::json!({
                "apiVersion":"coordination.k8s.io/v1", "kind":"Lease",
                "metadata":{"namespace":"lease-test","name":server_name,"uid":"original-uid","resourceVersion":"42",
                    "labels":{"rcoder.io/operation-app":server_context.app_id,"rcoder.io/operation-family":family.to_string()},
                    "annotations":{"rcoder.io/application-id":server_context.app_id,"rcoder.io/operation-id":server_context.operation_id,
                        "rcoder.io/lifecycle-id":server_context.lifecycle_id,"rcoder.io/executor-id":server_context.executor_id,
                        "rcoder.io/request-fingerprint":server_context.request_fingerprint,"rcoder.io/compute-lease":"true",
                        "rcoder.io/lease-token":server_context.executor_id}},
                "spec":{"holderIdentity":format!("{}:{}",server_context.executor_id,server_context.operation_id),
                    "renewTime":"2000-01-01T00:00:00.000000Z","acquireTime":"2000-01-01T00:00:00.000000Z",
                    "leaseDurationSeconds":LEASE_TTL_SECONDS,"leaseTransitions":2}
            }));
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (head, bytes) = read_request(&mut stream).await;
                let reply = {
                    let mut object = server_stored.lock().unwrap();
                    if head.starts_with("GET ") && head.contains("/configmaps/") {
                        (404, status(404, "not found"))
                    } else if head.starts_with("GET ") {
                        match object.as_ref() {
                            Some(current) => (200, current.clone()),
                            None => (404, status(404, "not found")),
                        }
                    } else if head.starts_with("PATCH ") {
                        let patch: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                        let current = object.as_mut().expect("patched object exists");
                        assert_eq!(
                            patch["metadata"]["resourceVersion"],
                            current["metadata"]["resourceVersion"],
                            "a patch is anchored on the observed revision"
                        );
                        if server_patches.lock().unwrap().is_empty() {
                            assert_eq!(patch["metadata"]["uid"], "original-uid");
                        }
                        server_patches.lock().unwrap().push(patch.clone());
                        for field in ["renewTime", "acquireTime", "leaseTransitions"] {
                            if let Some(value) = patch["spec"].get(field).filter(|v| !v.is_null()) {
                                current["spec"][field] = value.clone();
                            }
                        }
                        if let Some(annotations) = patch["metadata"]["annotations"].as_object() {
                            for (key, value) in annotations {
                                current["metadata"]["annotations"][key] = value.clone();
                            }
                        }
                        let revision = current["metadata"]["resourceVersion"]
                            .as_str()
                            .unwrap()
                            .parse::<u32>()
                            .unwrap()
                            + 1;
                        current["metadata"]["resourceVersion"] = revision.to_string().into();
                        (200, current.clone())
                    } else if head.starts_with("DELETE ") {
                        let params: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                        let current = object.as_ref().expect("only an owned lease is deleted");
                        assert_eq!(params["preconditions"]["uid"], current["metadata"]["uid"]);
                        assert_eq!(
                            params["preconditions"]["resourceVersion"],
                            current["metadata"]["resourceVersion"]
                        );
                        server_deletes.fetch_add(1, Ordering::SeqCst);
                        (200, object.take().unwrap())
                    } else if head.starts_with("POST ") {
                        assert!(object.is_none(), "created only after the release");
                        let mut created: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                        created["metadata"]["uid"] = "acquired-uid".into();
                        created["metadata"]["resourceVersion"] = "1".into();
                        *object = Some(created.clone());
                        (201, created)
                    } else {
                        panic!("unexpected request: {head}");
                    }
                };
                write_reply(&mut stream, reply.0, &reply.1).await;
            }
        });
        let client = client_for(address).await;
        let runtime = runtime_for(client.clone());
        let bound = shared_types::UserAppOperationLeaseReceipt::Kubernetes {
            service_type: family,
            namespace: "lease-test".into(),
            name: name.clone(),
            uid: "original-uid".into(),
            resource_version: "42".into(),
            token: context.executor_id.clone(),
        };
        assert!(
            !runtime
                .validate_app_operation_receipt(&context, &bound)
                .await
                .unwrap(),
            "the original receipt is not live before the handoff"
        );
        let ComputeHandoff::Acquired {
            guard,
            original_absent,
        } = runtime
            .prepare_creation_settlement_handoff(&context, Some(&bound))
            .await
            .unwrap()
        else {
            panic!("the expired original is retained");
        };
        assert!(!original_absent);
        let retained = patches.lock().unwrap().clone();
        assert_eq!(retained.len(), 1, "one conditional retention");
        assert_eq!(retained[0]["spec"]["leaseTransitions"], 3);
        assert!(retained[0]["spec"]["acquireTime"].is_string());
        assert_eq!(
            stored.lock().unwrap().as_ref().unwrap()["metadata"]["uid"],
            "original-uid",
            "the original object is kept, not replaced"
        );

        // The previous holder generation no longer owns the object.
        let api: Api<Lease> = Api::namespaced(client.clone(), "lease-test");
        assert!(matches!(
            renew_once(&api, &name, "original-uid", &context.executor_id, Some(2)).await,
            RenewOutcome::Lost(_)
        ));
        assert_eq!(patches.lock().unwrap().len(), 1, "a lost handle writes nothing");
        assert!(matches!(
            remove_owned_lease(&api, &name, "original-uid", &context.executor_id, Some(2)).await,
            Ok(LeaseRemoval::TakenOver)
        ));
        assert_eq!(deletes.load(Ordering::SeqCst), 0);
        assert!(runtime.release_app_operation_receipt(&context, &bound).await.is_err());
        assert_eq!(deletes.load(Ordering::SeqCst), 0, "an old receipt alone cannot delete a held creation fence");

        // The retained generation renews and releases as usual.
        assert!(matches!(
            renew_once(&api, &name, "original-uid", &context.executor_id, Some(3)).await,
            RenewOutcome::Renewed
        ));
        guard.release_after_settlement().await.unwrap().unwrap();
        assert_eq!(deletes.load(Ordering::SeqCst), 1);

        // A handle remembers its own generation: once a later holder retained
        // the object, its release no longer deletes it.
        let lease = runtime
            .acquire_application_operation_with_context(
                &context.app_id,
                &ServiceType::UserappBuilder,
                Some(&context),
            )
            .await
            .unwrap();
        stored.lock().unwrap().as_mut().unwrap()["spec"]["leaseTransitions"] = 1.into();
        assert!(
            matches!(
                lease.release().await,
                Ok(())
            )
        );
        assert_eq!(deletes.load(Ordering::SeqCst), 1, "not ours any more");
        assert!(stored.lock().unwrap().is_some());
        server.abort();
    })
    .await
    .expect("bounded holder generation protocol");
}
