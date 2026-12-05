//! agent StatefulSet 的规格来路，写进创建日志。
//!
//! 上限在 StatefulSet 创建时就定死，之后 pod 重启不变；空闲回收删掉 StatefulSet 后，下一个
//! 请求碰上哪条入口，就按那条入口取到的规格重建。入口取规格的来源不一样：pod ensure /
//! chat / restart 经 `resolve_resource_limits_from_config`，请求自带的字段盖过
//! `kubernetes_config.services.<type>.resource_limits`；computer-forward 的唤醒只读配置。
//! 同一个 agent 因此可能一次 6Gi、一次 4Gi。创建的那一刻把最终写进 PodSpec 的
//! requests/limits 连同来路一起留下来，事后只看日志就能对上。

use std::fmt;

use k8s_openapi::api::core::v1::{Container, PodSpec, ResourceRequirements};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use shared_types::{ServiceResourceLimits, ServiceType};

use super::KubernetesRuntime;

/// 新建的 agent StatefulSet 的上限从哪来
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResourceLimitsOrigin {
    /// 与 `kubernetes_config.services.<type>.resource_limits` 一致
    ServiceConfig,
    /// 与服务配置不一致。每项是"字段 实际值 (configured 配置值)"。合并时请求自带的字段
    /// 优先，所以只可能是请求带进来的
    RequestOverride(Vec<String>),
    /// 没有传入上限，用的是内置默认值
    Default,
    /// `kubernetes_config.services` 里没有这个服务类型，无从比较
    NoServiceConfig,
}

impl fmt::Display for ResourceLimitsOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ServiceConfig => write!(f, "identical to kubernetes_config"),
            Self::RequestOverride(differences) => write!(
                f,
                "request fields override kubernetes_config ({})",
                differences.join("; ")
            ),
            Self::Default => write!(f, "built-in default (no limits were passed)"),
            Self::NoServiceConfig => write!(f, "not in kubernetes_config, cannot compare"),
        }
    }
}

fn mib(bytes: Option<f64>) -> String {
    bytes.map_or_else(
        || "unset".to_owned(),
        |bytes| format!("{}Mi", (bytes / 1_048_576.0) as i64),
    )
}

fn cores(cpu: Option<f64>) -> String {
    cpu.map_or_else(|| "unset".to_owned(), |cpu| cpu.to_string())
}

fn text(value: &Option<String>) -> String {
    value.clone().unwrap_or_else(|| "unset".to_owned())
}

/// 会进到容器 resources 的字段里，实际值和配置值对不上的那些。swap 不在其中（K8s 不用它）
fn differences(passed: &ServiceResourceLimits, configured: &ServiceResourceLimits) -> Vec<String> {
    let mut differences = Vec::new();
    if passed.memory != configured.memory {
        differences.push(format!(
            "memory {} (configured {})",
            mib(passed.memory),
            mib(configured.memory)
        ));
    }
    if passed.cpu != configured.cpu {
        differences.push(format!(
            "cpu {} (configured {})",
            cores(passed.cpu),
            cores(configured.cpu)
        ));
    }
    if passed.ephemeral_storage_limit != configured.ephemeral_storage_limit {
        differences.push(format!(
            "ephemeral-storage {} (configured {})",
            text(&passed.ephemeral_storage_limit),
            text(&configured.ephemeral_storage_limit)
        ));
    }
    if passed.storage_size != configured.storage_size {
        differences.push(format!(
            "storage {} (configured {})",
            text(&passed.storage_size),
            text(&configured.storage_size)
        ));
    }
    differences
}

/// 这次建容器用的上限（`passed`）相对服务配置（`configured`）的来路
pub(crate) fn classify_resource_limits(
    passed: Option<&ServiceResourceLimits>,
    configured: Option<&ServiceResourceLimits>,
) -> ResourceLimitsOrigin {
    let Some(passed) = passed else {
        return ResourceLimitsOrigin::Default;
    };
    let Some(configured) = configured else {
        return ResourceLimitsOrigin::NoServiceConfig;
    };
    let differences = differences(passed, configured);
    if differences.is_empty() {
        ResourceLimitsOrigin::ServiceConfig
    } else {
        ResourceLimitsOrigin::RequestOverride(differences)
    }
}

fn quantities(values: &Option<std::collections::BTreeMap<String, Quantity>>) -> String {
    match values {
        Some(values) if !values.is_empty() => values
            .iter()
            .map(|(resource, quantity)| format!("{resource}={}", quantity.0))
            .collect::<Vec<_>>()
            .join(" "),
        _ => "none".to_owned(),
    }
}

fn describe_container(prefix: &str, container: &Container) -> String {
    let (requests, limits) = match container.resources.as_ref() {
        Some(ResourceRequirements {
            requests, limits, ..
        }) => (quantities(requests), quantities(limits)),
        None => ("none".to_owned(), "none".to_owned()),
    };
    format!(
        "{prefix}{} requests {{{requests}}} limits {{{limits}}}",
        container.name
    )
}

/// `pod_spec` 里每个容器（含 init 容器）最终的 requests/limits；拿不到模板时写明原因
pub(crate) fn describe_pod_resources(pod_spec: Option<&PodSpec>) -> String {
    let Some(pod_spec) = pod_spec else {
        return "unknown (no pod template)".to_owned();
    };
    pod_spec
        .init_containers
        .iter()
        .flatten()
        .map(|container| describe_container("init ", container))
        .chain(
            pod_spec
                .containers
                .iter()
                .map(|container| describe_container("", container)),
        )
        .collect::<Vec<_>>()
        .join("; ")
}

/// 这次请求建出来的规格和来路，创建日志用
pub(crate) fn describe_agent_resources(
    pod_spec: Option<&PodSpec>,
    origin: &ResourceLimitsOrigin,
) -> String {
    format!(
        "resources: {}; limits origin: {origin}",
        describe_pod_resources(pod_spec)
    )
}

impl KubernetesRuntime {
    /// `pod_spec` 的 requests/limits 是按 `passed` 算出来的；拿 `passed` 和这个服务类型在
    /// `kubernetes_config` 里的配置比
    pub(super) fn agent_resource_limits_origin(
        &self,
        service_type: &ServiceType,
        passed: Option<&ServiceResourceLimits>,
    ) -> ResourceLimitsOrigin {
        let configured = self
            .config
            .kubernetes_config
            .get_service_config(service_type)
            .map(|service| &service.resource_limits);
        classify_resource_limits(passed, configured)
    }
}

#[cfg(all(test, feature = "kubernetes"))]
mod tests;
