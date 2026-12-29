//! 建 agent StatefulSet 的那一刻打的日志：最终的 requests/limits 和上限的来路。
//!
//! 规格在创建时就定死，pod 重启不变；空闲回收后经不同的入口重建，规格可能不一样
//! （见 `agent_resources`）。事后排查只能靠这一行。

use super::computer_pending_tests::{Case, Fixture, fixture_with_config};
use super::*;
use shared_types::{K8sServiceConfig, ServiceResourceLimits};
use std::sync::{Arc, Mutex};

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// 只收事件里的 message 文本。docker_manager 的测试依赖里没有 tracing-subscriber
#[derive(Clone, Default)]
struct Messages(Arc<Mutex<Vec<String>>>);

impl tracing::Subscriber for Messages {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(2)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct Message(Option<String>);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = Some(format!("{value:?}"));
                }
            }
        }
        let mut message = Message(None);
        event.record(&mut message);
        if let Some(text) = message.0 {
            self.0.lock().unwrap().push(text);
        }
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

/// 一份上限：内存按 Gi 给，其余和 .19 上 computer-agent-runner 的配置一样
fn limits(memory_gib: f64) -> ServiceResourceLimits {
    ServiceResourceLimits {
        memory: Some(memory_gib * GIB),
        cpu: Some(2.0),
        swap: Some(8.0 * GIB),
        storage_size: Some("100Gi".into()),
        ephemeral_storage_limit: Some("10Gi".into()),
    }
}

/// `kubernetes_config` 里只有 computer-agent-runner 一项，上限是 `configured`
fn config_with(configured: ServiceResourceLimits) -> shared_types::KubernetesConfig {
    let mut kubernetes_config = shared_types::KubernetesConfig::default();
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
            resource_limits: configured,
            volumes: vec![],
            volume_mounts: vec![],
            sidecars: vec![],
        },
    );
    kubernetes_config
}

/// 在收日志的环境里对着夹具建一次，返回日志里含 `marked` 的那一行。两种结果各只在一支里打：
/// "StatefulSet created" 是新建成功，"recreated" 是删旧重建成功
async fn creation_log_line<F, Fut>(
    case: Case,
    marked: &str,
    kubernetes_config: shared_types::KubernetesConfig,
    create: F,
) -> String
where
    F: FnOnce(Fixture) -> Fut,
    Fut: Future<Output = ContainerRuntimeResult<()>>,
{
    let logs = Messages::default();
    let guard = tracing::subscriber::set_default(logs.clone());
    let fixture = fixture_with_config(case, kubernetes_config).await;
    let result = create(fixture).await;
    drop(guard);
    result.unwrap();
    let lines = logs.0.lock().unwrap().clone();
    lines
        .iter()
        .find(|line| line.contains(marked))
        .cloned()
        .unwrap_or_else(|| panic!("no log line contains {marked:?}: {lines:?}"))
}

/// 直接调 ensure。pod 模板的 resources 和生产一样由 `passed` 换算；`passed` 为空时不给
/// 模板塞内置默认值（生产会塞），这里只看日志怎么写来路
async fn created_line(
    kubernetes_config: shared_types::KubernetesConfig,
    passed: Option<&ServiceResourceLimits>,
) -> String {
    let spec_resources = passed.and_then(KubernetesRuntime::build_resource_requirements);
    creation_log_line(
        Case::Absent,
        "StatefulSet created",
        kubernetes_config,
        move |fixture| async move {
            let mut spec = fixture.spec.clone();
            spec.containers[0].resources = spec_resources;
            fixture
                .runtime
                .ensure_agent_statefulset(
                    &fixture.identifier,
                    &ServiceType::ComputerAgentRunner,
                    spec,
                    1,
                    passed,
                )
                .await
        },
    )
    .await
}

/// 建 StatefulSet 的那一刻要留下一行：最终写进 PodSpec 的 requests/limits，连同上限的来路。
/// 规格在创建时就定死，事后只看日志就要能对上它是怎么来的。
#[tokio::test]
async fn creating_a_statefulset_logs_the_final_resources_and_the_limits_origin() {
    let configured = limits(4.0);
    let requested = limits(6.0);

    // 接口带进来的 6Gi 盖过了配置里的 4Gi（pod ensure / chat / restart 这条路）
    let line = created_line(config_with(configured.clone()), Some(&requested)).await;
    assert!(
        line.contains(
            "resources: agent requests {cpu=50m ephemeral-storage=512Mi memory=1Gi} \
             limits {cpu=2 ephemeral-storage=10Gi memory=6144Mi}; \
             limits origin: request fields override kubernetes_config (memory 6144Mi (configured 4096Mi))"
        ),
        "{line}"
    );
    // 和配置一致（computer-forward 唤醒这条路）
    let line = created_line(config_with(configured.clone()), Some(&configured)).await;
    assert!(
        line.contains(
            "resources: agent requests {cpu=50m ephemeral-storage=512Mi memory=1Gi} \
             limits {cpu=2 ephemeral-storage=10Gi memory=4096Mi}; \
             limits origin: identical to kubernetes_config"
        ),
        "{line}"
    );
    // 没有传入上限
    let line = created_line(config_with(configured), None).await;
    assert!(
        line.contains(
            "resources: agent requests {none} limits {none}; \
             limits origin: built-in default (no limits were passed)"
        ),
        "{line}"
    );
}

/// 创建流程走的入口：上限取自建 pod 模板的那同一份参数。这里要是取错，日志里的来路就是错的
#[tokio::test]
async fn the_creation_flow_reports_the_limits_it_built_the_pod_spec_from() {
    let configured = limits(4.0);
    let requested = limits(6.0);
    let params = container_runtime_api::ContainerCreateParams::builder()
        .service_type(ServiceType::ComputerAgentRunner)
        .resource_limits(requested.clone())
        .build();

    let line = creation_log_line(
        Case::Absent,
        "StatefulSet created",
        config_with(configured),
        move |fixture| async move {
            let mut spec = fixture.spec.clone();
            spec.containers[0].resources =
                KubernetesRuntime::build_resource_requirements(&requested);
            fixture
                .runtime
                .ensure_agent_statefulset_for(
                    &fixture.identifier,
                    &ServiceType::ComputerAgentRunner,
                    &params,
                    spec,
                )
                .await
        },
    )
    .await;

    assert!(
        line.contains(
            "limits {cpu=2 ephemeral-storage=10Gi memory=6144Mi}; \
             limits origin: request fields override kubernetes_config (memory 6144Mi (configured 4096Mi))"
        ),
        "{line}"
    );
}

/// 删旧重建（StatefulSet 在，但属于另一个容器家族）同样留这一行：重建出来的规格也是新建的
#[tokio::test]
async fn recreating_a_statefulset_logs_the_final_resources_and_the_limits_origin() {
    let configured = limits(4.0);
    let requested = limits(6.0);
    let params = container_runtime_api::ContainerCreateParams::builder()
        .service_type(ServiceType::ComputerAgentRunner)
        .resource_limits(requested.clone())
        .build();

    let line = creation_log_line(
        Case::ForeignFamily,
        "recreated",
        config_with(configured),
        move |fixture| async move {
            let mut spec = fixture.spec.clone();
            spec.containers[0].resources =
                KubernetesRuntime::build_resource_requirements(&requested);
            fixture
                .runtime
                .ensure_agent_statefulset_for(
                    &fixture.identifier,
                    &ServiceType::ComputerAgentRunner,
                    &params,
                    spec,
                )
                .await
        },
    )
    .await;

    assert!(
        line.contains(
            "resources: agent requests {cpu=50m ephemeral-storage=512Mi memory=1Gi} \
             limits {cpu=2 ephemeral-storage=10Gi memory=6144Mi}; \
             limits origin: request fields override kubernetes_config (memory 6144Mi (configured 4096Mi))"
        ),
        "{line}"
    );
}
