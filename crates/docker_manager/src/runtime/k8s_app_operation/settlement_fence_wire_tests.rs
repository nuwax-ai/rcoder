//! 创建收束围栏的崩溃恢复协议（回环 API 夹具）：
//! - 收束 guard 丢失后，只凭旧回执的释放要等 Lease 过期才放行，否则终态清理永远失败；
//! - 过期的恢复围栏只在"同执行身份 + 已过期 + 带标记 + 与观察一致"时被精确删除。
use super::*;
use container_runtime_api::{
    ComputeHandoff, UnboundBuilderCreationAuthority, UserAppDeploymentRuntime as _,
};
use shared_types::{UserAppExecutionContext, UserAppOperationLeaseReceipt, UserAppOperationScope};
use std::sync::Mutex;

const EXPIRED: &str = "2000-01-01T00:00:00.000000Z";

struct Served {
    address: std::net::SocketAddr,
    stored: Arc<Mutex<Option<serde_json::Value>>>,
    patches: Arc<Mutex<Vec<serde_json::Value>>>,
    deletes: Arc<Mutex<Vec<serde_json::Value>>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Served {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// The original creator's compute lease, expired and still on its second
/// holder generation.
fn original_lease(context: &UserAppExecutionContext, family: &ServiceType) -> serde_json::Value {
    serde_json::json!({
        "apiVersion":"coordination.k8s.io/v1", "kind":"Lease",
        "metadata":{"namespace":"lease-test","name":operation_name(&context.app_id, family).unwrap(),
            "uid":"original-uid","resourceVersion":"42",
            "labels":{"rcoder.io/operation-app":context.app_id,"rcoder.io/operation-family":family.to_string()},
            "annotations":{"rcoder.io/application-id":context.app_id,"rcoder.io/operation-id":context.operation_id,
                "rcoder.io/lifecycle-id":context.lifecycle_id,"rcoder.io/executor-id":context.executor_id,
                "rcoder.io/request-fingerprint":context.request_fingerprint,"rcoder.io/compute-lease":"true",
                "rcoder.io/lease-token":context.executor_id}},
        "spec":{"holderIdentity":format!("{}:{}",context.executor_id,context.operation_id),
            "renewTime":EXPIRED,"acquireTime":EXPIRED,
            "leaseDurationSeconds":LEASE_TTL_SECONDS,"leaseTransitions":2}
    })
}

/// A fence the settler registered under the execution's own identity.
fn registered_fence(
    context: &UserAppExecutionContext,
    family: &ServiceType,
    marked: bool,
    renew: &str,
) -> serde_json::Value {
    let mut annotations = serde_json::json!({
        "rcoder.io/operation-id":context.operation_id,
        "rcoder.io/lifecycle-id":context.lifecycle_id,
        "rcoder.io/executor-id":context.executor_id,
        "rcoder.io/request-fingerprint":context.request_fingerprint,
    });
    if marked {
        annotations[SETTLEMENT_REGISTERED] = "true".into();
    }
    serde_json::json!({
        "apiVersion":"coordination.k8s.io/v1", "kind":"Lease",
        "metadata":{"namespace":"lease-test","name":operation_name(&context.app_id, family).unwrap(),
            "uid":"fence-uid","resourceVersion":"5",
            "labels":{"rcoder.io/operation-app":context.app_id,"rcoder.io/operation-family":family.to_string()},
            "annotations":annotations},
        "spec":{"holderIdentity":format!("{}:{}",context.executor_id,context.operation_id),
            "renewTime":renew,"acquireTime":renew,
            "leaseDurationSeconds":LEASE_TTL_SECONDS,"leaseTransitions":0}
    })
}

async fn serve(initial: serde_json::Value) -> Served {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let stored = Arc::new(Mutex::new(Some(initial)));
    let patches = Arc::new(Mutex::new(Vec::new()));
    let deletes = Arc::new(Mutex::new(Vec::new()));
    let (server_stored, server_patches, server_deletes) =
        (stored.clone(), patches.clone(), deletes.clone());
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (head, bytes) = read_request(&mut stream).await;
            let reply = {
                let mut current = server_stored.lock().unwrap();
                let body: serde_json::Value = if bytes.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::from_slice(&bytes).unwrap()
                };
                if head.starts_with("GET ") && head.contains("/configmaps/") {
                    (404, status(404, "not found"))
                } else if head.starts_with("GET ") {
                    match current.as_ref() {
                        Some(object) => (200, object.clone()),
                        None => (404, status(404, "not found")),
                    }
                } else if head.starts_with("PATCH ") {
                    let object = current.as_mut().expect("patched lease exists");
                    assert_eq!(
                        body["metadata"]["resourceVersion"], object["metadata"]["resourceVersion"],
                        "a patch is anchored on the observed revision"
                    );
                    server_patches.lock().unwrap().push(body.clone());
                    for field in ["renewTime", "acquireTime", "leaseTransitions"] {
                        if let Some(value) = body["spec"].get(field).filter(|v| !v.is_null()) {
                            object["spec"][field] = value.clone();
                        }
                    }
                    if let Some(annotations) = body["metadata"]["annotations"].as_object() {
                        for (key, value) in annotations {
                            object["metadata"]["annotations"][key] = value.clone();
                        }
                    }
                    let revision = object["metadata"]["resourceVersion"]
                        .as_str()
                        .unwrap()
                        .parse::<u32>()
                        .unwrap()
                        + 1;
                    object["metadata"]["resourceVersion"] = revision.to_string().into();
                    (200, object.clone())
                } else if head.starts_with("DELETE ") {
                    let object = current.as_ref().expect("only an existing lease is deleted");
                    assert_eq!(body["preconditions"]["uid"], object["metadata"]["uid"]);
                    assert_eq!(
                        body["preconditions"]["resourceVersion"],
                        object["metadata"]["resourceVersion"]
                    );
                    server_deletes.lock().unwrap().push(body.clone());
                    *current = None;
                    (
                        200,
                        serde_json::json!({"apiVersion":"v1","kind":"Status","status":"Success","code":200}),
                    )
                } else {
                    panic!("unexpected request: {head}");
                }
            };
            write_reply(&mut stream, reply.0, &reply.1).await;
        }
    });
    Served {
        address,
        stored,
        patches,
        deletes,
        server,
    }
}

/// The settler retained the original lease and then died between the terminal
/// CAS and its own release. The renewal stopped, so the lease is still marked
/// and alive for up to one TTL: a receipt-only release must not delete it
/// before expiry (that is what protects a live settlement), but it must go
/// through once the lease has expired — otherwise the terminal lease scanner
/// could never clean it up and the next Restart of that builder would wait
/// on its binding forever.
#[tokio::test]
async fn an_abandoned_creation_fence_is_released_by_receipt_only_once_expired() {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        let context = context_for("abandoned", "original");
        let family = shared_types::compute_lease_family(UserAppOperationScope::Dev).unwrap();
        let name = operation_name(&context.app_id, &family).unwrap();
        let served = serve(original_lease(&context, &family)).await;
        let runtime = runtime_for(client_for(served.address).await);
        let bound = UserAppOperationLeaseReceipt::Kubernetes {
            service_type: family,
            namespace: "lease-test".into(),
            name,
            uid: "original-uid".into(),
            resource_version: "42".into(),
            token: context.executor_id.clone(),
        };
        let ComputeHandoff::Acquired { guard, .. } = runtime
            .prepare_creation_settlement_handoff(&context, Some(&bound))
            .await
            .unwrap()
        else {
            panic!("the expired original is retained");
        };
        assert_eq!(
            served.stored.lock().unwrap().as_ref().unwrap()["metadata"]["annotations"]
                [SETTLEMENT_RETAINED],
            "true",
            "the retention is what tells a receipt-only release to keep its hands off"
        );
        {
            let patches = served.patches.lock().unwrap();
            assert_eq!(patches.len(), 1, "one retention, no replacement object");
            assert_eq!(
                patches[0]["metadata"]["annotations"][SETTLEMENT_RETAINED], "true",
                "the marker travels with the retention itself"
            );
            assert!(
                patches[0]["metadata"]["annotations"]
                    .get(SETTLEMENT_REGISTERED)
                    .is_none()
            );
        }
        drop(guard);

        assert!(
            runtime
                .release_app_operation_receipt(&context, &bound)
                .await
                .is_err(),
            "a live settlement lease is not deleted on a receipt alone"
        );
        assert!(served.deletes.lock().unwrap().is_empty());

        served.stored.lock().unwrap().as_mut().unwrap()["spec"]["renewTime"] = EXPIRED.into();
        runtime
            .release_app_operation_receipt(&context, &bound)
            .await
            .unwrap();
        let deletes = served.deletes.lock().unwrap().clone();
        assert_eq!(deletes.len(), 1);
        assert_eq!(deletes[0]["preconditions"]["uid"], "original-uid");
    })
    .await
    .expect("bounded abandoned fence protocol");
}

/// After a crash between registering a fence and the CAS, the fence is the
/// current object while the SQL binding still names the deleted original.
/// It is disposable only when the runtime can prove it is this execution's
/// own expired, marked fence, observed at exactly that revision.
#[tokio::test]
async fn only_an_expired_marked_fence_of_this_execution_is_cleared() {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        // (marked, expired, observation is stale, expected to be cleared)
        for (marked, expired, stale, expected) in [
            (true, true, false, true),
            (true, false, false, false),
            (false, true, false, false),
            (true, true, true, false),
        ] {
            let context = context_for("stale-binding", "orphan");
            let family = shared_types::compute_lease_family(UserAppOperationScope::Dev).unwrap();
            let renew = if expired {
                EXPIRED.to_owned()
            } else {
                lease_now().0.to_string()
            };
            let object = registered_fence(&context, &family, marked, &renew);
            let served = serve(object.clone()).await;
            let runtime = runtime_for(client_for(served.address).await);
            let current = UserAppOperationLeaseReceipt::Kubernetes {
                service_type: family,
                namespace: "lease-test".into(),
                name: object["metadata"]["name"].as_str().unwrap().into(),
                uid: "fence-uid".into(),
                resource_version: "5".into(),
                token: context.operation_id.clone(),
            };
            let observed = match runtime
                .observe_unbound_builder_creation_authority(&context)
                .await
                .unwrap()
            {
                UnboundBuilderCreationAuthority::ExpiredOriginal { receipt, .. } => receipt,
                UnboundBuilderCreationAuthority::ActiveOriginal => current.clone(),
                other => panic!("a fence belongs to its own execution: {other:?}"),
            };
            assert_eq!(observed, current, "the observation is the fence itself");
            let observed = if stale {
                let mut stale = observed;
                if let UserAppOperationLeaseReceipt::Kubernetes {
                    resource_version, ..
                } = &mut stale
                {
                    *resource_version = "4".into();
                }
                stale
            } else {
                observed
            };
            assert_eq!(
                runtime
                    .clear_expired_registered_creation_fence(&context, &observed)
                    .await
                    .unwrap(),
                expected,
                "marked={marked} expired={expired} stale={stale}"
            );
            let deletes = served.deletes.lock().unwrap().clone();
            assert_eq!(
                deletes.len(),
                usize::from(expected),
                "marked={marked} expired={expired} stale={stale}: nothing else is deleted"
            );
            if expected {
                assert_eq!(deletes[0]["preconditions"]["uid"], "fence-uid");
                assert_eq!(deletes[0]["preconditions"]["resourceVersion"], "5");
            }
            assert_eq!(
                served.stored.lock().unwrap().is_some(),
                !expected,
                "marked={marked} expired={expired} stale={stale}: the lease is kept unless cleared"
            );
        }
    })
    .await
    .expect("bounded expired fence clearing");
}
