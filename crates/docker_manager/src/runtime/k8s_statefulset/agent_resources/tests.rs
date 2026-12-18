//! 规格来路的判定，和创建日志里那段说明文字。

use std::sync::Arc;

use shared_types::K8sServiceConfig;

use super::*;
use crate::runtime::k8s_app_helpers::build_decoupled_resources;
use crate::runtime::kubernetes_runtime::KubernetesRuntimeConfig;

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// 和 .19 上一致：配置里写的是 4Gi
fn configured() -> ServiceResourceLimits {
    ServiceResourceLimits {
        memory: Some(4.0 * GIB),
        cpu: Some(2.0),
        swap: Some(8.0 * GIB),
        storage_size: Some("100Gi".into()),
        ephemeral_storage_limit: Some("10Gi".into()),
    }
}

#[test]
fn limits_equal_to_the_service_config_come_from_the_config() {
    let configured = configured();
    assert_eq!(
        classify_resource_limits(Some(&configured), Some(&configured)),
        ResourceLimitsOrigin::ServiceConfig
    );
    assert_eq!(
        ResourceLimitsOrigin::ServiceConfig.to_string(),
        "identical to kubernetes_config"
    );
}

#[test]
fn swap_is_not_compared_because_kubernetes_does_not_apply_it() {
    let configured = configured();
    let mut requested = configured.clone();
    requested.swap = None;
    assert_eq!(
        classify_resource_limits(Some(&requested), Some(&configured)),
        ResourceLimitsOrigin::ServiceConfig
    );
}

#[test]
fn a_request_that_raises_the_memory_is_named_with_both_values() {
    let configured = configured();
    let mut requested = configured.clone();
    requested.memory = Some(6.0 * GIB);
    assert_eq!(
        classify_resource_limits(Some(&requested), Some(&configured)),
        ResourceLimitsOrigin::RequestOverride(vec!["memory 6144Mi (configured 4096Mi)".into()])
    );
    assert_eq!(
        classify_resource_limits(Some(&requested), Some(&configured)).to_string(),
        "request fields override kubernetes_config (memory 6144Mi (configured 4096Mi))"
    );
}

#[test]
fn every_overridden_field_is_listed_in_a_fixed_order() {
    let requested = ServiceResourceLimits {
        memory: Some(8.0 * GIB),
        cpu: Some(4.0),
        swap: None,
        storage_size: None,
        ephemeral_storage_limit: None,
    };
    assert_eq!(
        classify_resource_limits(Some(&requested), Some(&configured())),
        ResourceLimitsOrigin::RequestOverride(vec![
            "memory 8192Mi (configured 4096Mi)".into(),
            "cpu 4 (configured 2)".into(),
            "ephemeral-storage unset (configured 10Gi)".into(),
            "storage unset (configured 100Gi)".into(),
        ])
    );
}

#[test]
fn no_passed_limits_is_the_builtin_default() {
    assert_eq!(
        classify_resource_limits(None, Some(&configured())),
        ResourceLimitsOrigin::Default
    );
    assert_eq!(
        classify_resource_limits(None, None),
        ResourceLimitsOrigin::Default
    );
    assert_eq!(
        ResourceLimitsOrigin::Default.to_string(),
        "built-in default (no limits were passed)"
    );
}

#[test]
fn a_service_missing_from_the_config_cannot_be_compared() {
    assert_eq!(
        classify_resource_limits(Some(&configured()), None),
        ResourceLimitsOrigin::NoServiceConfig
    );
    assert_eq!(
        ResourceLimitsOrigin::NoServiceConfig.to_string(),
        "not in kubernetes_config, cannot compare"
    );
}

const AGENT: &str = "agent requests {cpu=50m ephemeral-storage=512Mi memory=1Gi} limits {cpu=2 ephemeral-storage=10Gi memory=6144Mi}";
const SIDECAR: &str = "log-collector requests {cpu=50m memory=256Mi} limits {cpu=0.2 memory=256Mi}";

fn agent_pod_spec() -> PodSpec {
    let agent = Container {
        name: "agent".into(),
        resources: build_decoupled_resources(
            Some("2".into()),
            Some("6144Mi".into()),
            Some("10Gi".into()),
        ),
        ..Default::default()
    };
    let sidecar = Container {
        name: "log-collector".into(),
        resources: build_decoupled_resources(Some("0.2".into()), Some("256Mi".into()), None),
        ..Default::default()
    };
    let without_resources = Container {
        name: "bare".into(),
        ..Default::default()
    };
    PodSpec {
        containers: vec![agent, sidecar, without_resources],
        ..Default::default()
    }
}

#[test]
fn every_container_is_listed_with_its_final_requests_and_limits() {
    assert_eq!(
        describe_pod_resources(Some(&agent_pod_spec())),
        format!("{AGENT}; {SIDECAR}; bare requests {{none}} limits {{none}}")
    );
}

#[test]
fn init_containers_come_first_and_are_marked() {
    let mut pod_spec = agent_pod_spec();
    pod_spec.init_containers = Some(vec![Container {
        name: "prepare".into(),
        resources: build_decoupled_resources(Some("0.5".into()), Some("128Mi".into()), None),
        ..Default::default()
    }]);
    let described = describe_pod_resources(Some(&pod_spec));
    let expected = format!(
        "init prepare requests {{cpu=50m memory=128Mi}} limits {{cpu=0.5 memory=128Mi}}; {AGENT}; "
    );
    assert!(described.starts_with(&expected), "{described}");
}

#[test]
fn the_creation_note_carries_the_resources_and_the_origin() {
    let note = describe_agent_resources(
        Some(&agent_pod_spec()),
        &ResourceLimitsOrigin::RequestOverride(vec!["memory 6144Mi (configured 4096Mi)".into()]),
    );
    assert_eq!(
        note,
        format!(
            "resources: {AGENT}; {SIDECAR}; bare requests {{none}} limits {{none}}; \
             limits origin: request fields override kubernetes_config (memory 6144Mi (configured 4096Mi))"
        )
    );
    assert_eq!(
        describe_agent_resources(None, &ResourceLimitsOrigin::ServiceConfig),
        "resources: unknown (no pod template); limits origin: identical to kubernetes_config"
    );
}

fn runtime_with(configured: Option<ServiceResourceLimits>) -> KubernetesRuntime {
    drop(rustls::crypto::ring::default_provider().install_default());
    let mut kubernetes_config = shared_types::KubernetesConfig::default();
    if let Some(resource_limits) = configured {
        kubernetes_config.services.insert(
            "computer-agent-runner".into(),
            K8sServiceConfig {
                service_type: ServiceType::ComputerAgentRunner,
                image: None,
                arm64_image: None,
                amd64_image: None,
                default_image: None,
                image_tag_prefix: None,
                enabled: true,
                environment: std::collections::HashMap::new(),
                command: vec![],
                workspace_resolution_path: None,
                resource_limits,
                volumes: vec![],
                volume_mounts: vec![],
                sidecars: vec![],
            },
        );
    }
    KubernetesRuntime {
        client: kube::Client::try_from(kube::Config::new("http://127.0.0.1:1".parse().unwrap()))
            .unwrap(),
        namespace: "agent-resources-test".into(),
        config: KubernetesRuntimeConfig {
            namespace: "agent-resources-test".into(),
            cluster_domain: "cluster.local".into(),
            pod_ttl_seconds: None,
            image_pull_secret: None,
            service_account_name: "test".into(),
            nfs_server: "unused".into(),
            nfs_path: "/unused".into(),
            storage_class: "unused".into(),
            access_mode: "ReadWriteMany".into(),
            docker_manager_config: Default::default(),
            kubernetes_config,
            execution_authority: "k8s:agent-resources-test".into(),
        },
        pod_cache: Default::default(),
        subvolume_path_cache: Default::default(),
        workspace_exists_cache: Default::default(),
        workspace_provisioned: Default::default(),
        event_publisher: Default::default(),
        event_counters: Arc::new(crate::runtime::k8s_event_publisher::PublisherCounters::default()),
    }
}

#[tokio::test]
async fn the_runtime_compares_against_the_config_of_that_service_type() {
    let runtime = runtime_with(Some(configured()));
    let mut requested = configured();
    requested.memory = Some(6.0 * GIB);
    assert_eq!(
        runtime.agent_resource_limits_origin(&ServiceType::ComputerAgentRunner, Some(&requested)),
        ResourceLimitsOrigin::RequestOverride(vec!["memory 6144Mi (configured 4096Mi)".into()])
    );
    assert_eq!(
        runtime
            .agent_resource_limits_origin(&ServiceType::ComputerAgentRunner, Some(&configured())),
        ResourceLimitsOrigin::ServiceConfig
    );
    // 同一家族的类型读同一份配置
    assert_eq!(
        runtime
            .agent_resource_limits_origin(&ServiceType::ComputerNormalProject, Some(&configured())),
        ResourceLimitsOrigin::ServiceConfig
    );
    // 配置里没有的服务类型
    assert_eq!(
        runtime.agent_resource_limits_origin(&ServiceType::WebAgentRunner, Some(&configured())),
        ResourceLimitsOrigin::NoServiceConfig
    );

    let without_service = runtime_with(None);
    assert_eq!(
        without_service
            .agent_resource_limits_origin(&ServiceType::ComputerAgentRunner, Some(&configured())),
        ResourceLimitsOrigin::NoServiceConfig
    );
    assert_eq!(
        without_service.agent_resource_limits_origin(&ServiceType::ComputerAgentRunner, None),
        ResourceLimitsOrigin::Default
    );
}
