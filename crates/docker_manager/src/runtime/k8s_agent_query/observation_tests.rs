use super::*;
use container_runtime_api::{AgentContainerRuntime, AgentWorkloadObservation};

fn info(status: ContainerRuntimeStatus, ip: &str) -> RuntimeContainerInfo {
    RuntimeContainerInfo {
        container_id: "pod-uid".into(),
        container_name: "computer-user-0".into(),
        container_ip: ip.into(),
        status,
        created_at: Utc::now(),
        env_vars: None,
        service_type: Some(ServiceType::ComputerAgentRunner),
        project_id: None,
        user_id: Some("user".into()),
        pod_id: None,
        app_id: None,
        workload_uid: Some("sts-uid".into()),
    }
}

#[test]
fn pending_and_running_without_address_are_starting() {
    for status in [
        ContainerRuntimeStatus::Pending,
        ContainerRuntimeStatus::Running,
    ] {
        assert!(matches!(
            pod_workload_observation(info(status, ""), false).unwrap(),
            AgentWorkloadObservation::Starting { workload_uid: Some(uid) } if uid == "sts-uid"
        ));
    }
}

#[test]
fn running_with_address_is_running_and_terminal_stays_terminal() {
    assert!(matches!(
        pod_workload_observation(info(ContainerRuntimeStatus::Running, "10.0.0.8"), true).unwrap(),
        AgentWorkloadObservation::Running(value) if value.container_id == "pod-uid"
    ));
    for status in [
        ContainerRuntimeStatus::Failed,
        ContainerRuntimeStatus::Succeeded,
    ] {
        assert!(matches!(
            pod_workload_observation(info(status, "10.0.0.8"), true).unwrap(),
            AgentWorkloadObservation::Terminal(_)
        ));
    }
}

#[test]
fn running_pod_is_not_ready_until_its_ready_condition_passes() {
    assert!(matches!(
        pod_workload_observation(info(ContainerRuntimeStatus::Running, "10.0.0.8"), false).unwrap(),
        AgentWorkloadObservation::Starting { .. }
    ));
}

fn ready_pod(deleting: bool) -> Pod {
    Pod {
        metadata: k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
            deletion_timestamp: deleting.then(|| {
                k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                    k8s_openapi::jiff::Timestamp::now(),
                )
            }),
            ..Default::default()
        },
        status: Some(k8s_openapi::api::core::v1::PodStatus {
            phase: Some("Running".into()),
            pod_ip: Some("10.0.0.8".into()),
            conditions: Some(vec![k8s_openapi::api::core::v1::PodCondition {
                type_: "Ready".into(),
                status: "True".into(),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn deleting_pod_or_controller_is_never_ready_for_resources() {
    assert!(pod_ready_for_resources(&ready_pod(false), false));
    assert!(!pod_ready_for_resources(&ready_pod(true), false));
    assert!(!pod_ready_for_resources(&ready_pod(false), true));
}

#[test]
fn unknown_pod_state_is_an_error() {
    assert!(
        pod_workload_observation(
            info(ContainerRuntimeStatus::Unknown("paused".into()), "10.0.0.8"),
            true,
        )
        .is_err()
    );
}

fn pod_with_owner(owner_name: &str) -> Pod {
    Pod {
        metadata: k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
            namespace: Some("test-ns".into()),
            owner_references: Some(vec![
                k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
                    api_version: "apps/v1".into(),
                    kind: "StatefulSet".into(),
                    name: owner_name.into(),
                    uid: "sts-uid".into(),
                    controller: Some(true),
                    block_owner_deletion: None,
                },
            ]),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn pod_identity_does_not_trust_labels_when_a_foreign_controller_exists() {
    let labels = std::collections::BTreeMap::from([("rcoder.io/identifier".into(), "user".into())]);
    let mut pod = pod_with_owner("foreign-sts");
    pod.metadata.labels = Some(labels.clone());
    assert!(!computer_pod_identity_matches(
        &pod,
        "test-ns",
        "computer-user",
        &labels
    ));

    pod.metadata.labels = None;
    assert!(computer_pod_identity_matches(
        &pod,
        "test-ns",
        "foreign-sts",
        &labels
    ));
    assert!(!computer_pod_identity_matches(
        &pod,
        "other-ns",
        "foreign-sts",
        &labels
    ));
}

#[test]
fn legacy_pod_without_controller_still_requires_ownership_labels() {
    let labels = std::collections::BTreeMap::from([("rcoder.io/identifier".into(), "user".into())]);
    let mut pod = pod_with_owner("unused");
    pod.metadata.owner_references = None;
    pod.metadata.labels = Some(labels.clone());
    assert!(computer_pod_identity_matches(
        &pod,
        "test-ns",
        "computer-user",
        &labels
    ));
    pod.metadata.labels = None;
    assert!(!computer_pod_identity_matches(
        &pod,
        "test-ns",
        "computer-user",
        &labels
    ));
}

#[cfg(all(feature = "kubernetes", feature = "deploy-host"))]
mod fake_api {
    use super::*;
    use crate::runtime::fake_kube_api::{client, read_request, respond, runtime};
    use serde_json::json;

    fn labels() -> serde_json::Value {
        json!({
            "app.kubernetes.io/name": "computer-agent-runner",
            "app.kubernetes.io/instance": "user",
            "app.kubernetes.io/managed-by": "rcoder-runtime",
            "rcoder.io/identifier": "user",
            "rcoder.io/service-type": "computer-agent-runner"
        })
    }

    fn sts() -> serde_json::Value {
        json!({
            "apiVersion": "apps/v1",
            "kind": "StatefulSet",
            "metadata": {
                "name": "computer-agent-runner-user",
                "namespace": "review-test",
                "uid": "sts-uid",
                "labels": labels()
            },
            "spec": {"replicas": 1}
        })
    }

    fn pod(deleting: bool) -> serde_json::Value {
        json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": "computer-agent-runner-user-0",
                "namespace": "review-test",
                "uid": "pod-uid",
                "labels": labels(),
                "deletionTimestamp": deleting.then_some("2026-12-25T00:00:00Z"),
                "ownerReferences": [{
                    "apiVersion": "apps/v1",
                    "kind": "StatefulSet",
                    "name": "computer-agent-runner-user",
                    "uid": "sts-uid",
                    "controller": true
                }]
            },
            "status": {
                "phase": "Running",
                "podIP": "10.0.0.8",
                "conditions": [{"type": "Ready", "status": "True"}]
            }
        })
    }

    fn not_found() -> serde_json::Value {
        json!({
            "apiVersion": "v1",
            "kind": "Status",
            "status": "Failure",
            "reason": "NotFound",
            "message": "not found",
            "code": 404
        })
    }

    async fn observe_with_replies(
        replies: Vec<(&'static str, serde_json::Value)>,
    ) -> ContainerRuntimeResult<AgentWorkloadObservation> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for (status, body) in replies {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (head, _) = read_request(&mut stream).await;
                assert!(head.starts_with("GET "), "{head}");
                respond(&mut stream, status, &body).await;
            }
        });
        let runtime = runtime(client(address));
        let result = runtime
            .observe_computer_workload("user", &ServiceType::ComputerAgentRunner)
            .await;
        server.await.unwrap();
        result
    }

    #[tokio::test]
    async fn deleting_ready_pod_is_reported_as_starting() {
        let observed = observe_with_replies(vec![
            (
                "200 OK",
                json!({
                    "apiVersion": "v1",
                    "kind": "PodList",
                    "items": [pod(true)]
                }),
            ),
            ("200 OK", sts()),
        ])
        .await
        .unwrap();
        assert!(matches!(
            observed,
            AgentWorkloadObservation::Starting { workload_uid: Some(uid) } if uid == "sts-uid"
        ));
    }

    #[tokio::test]
    async fn controller_disappearing_between_reads_is_starting_not_error() {
        let observed = observe_with_replies(vec![
            (
                "200 OK",
                json!({
                    "apiVersion": "v1",
                    "kind": "PodList",
                    "items": []
                }),
            ),
            (
                "200 OK",
                json!({
                    "apiVersion": "v1",
                    "kind": "PodList",
                    "items": []
                }),
            ),
            ("404 Not Found", not_found()),
            ("200 OK", sts()),
            ("404 Not Found", not_found()),
        ])
        .await
        .unwrap();
        assert!(matches!(
            observed,
            AgentWorkloadObservation::Starting { workload_uid: None }
        ));
    }
}

#[test]
fn controller_without_pod_distinguishes_scaled_zero_from_live_creation() {
    assert!(matches!(
        controller_workload_observation(Some("sts".into()), Some(0), false).unwrap(),
        AgentWorkloadObservation::Absent
    ));
    for (replicas, deleting) in [(Some(1), false), (None, false), (Some(0), true)] {
        assert!(matches!(
            controller_workload_observation(Some("sts".into()), replicas, deleting).unwrap(),
            AgentWorkloadObservation::Starting { workload_uid: Some(uid) } if uid == "sts"
        ));
    }
}
