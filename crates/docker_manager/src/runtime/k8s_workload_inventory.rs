//! 受管 agent 工作负载清单与规格保留预演（`/computer/pod/restart-all` 的 K8s 侧）。
//!
//! 清单按标签 `app.kubernetes.io/managed-by=rcoder-runtime` 列 StatefulSet（含已缩容到
//! 0 的），读对象的 UID、模板里 agent 容器的镜像、limits/requests 与身份环境变量。预演用创建路径的
//! 同一个正向函数（[`KubernetesRuntime::build_resource_requirements`]），保证批量重启
//! 传入的资源限制能原样保留 limits。

#![cfg(feature = "kubernetes")]

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use container_runtime_api::{
    ContainerRuntimeError, ContainerRuntimeResult, IDENTITY_ENV_KEYS, ManagedWorkload,
    resource_maps_equal,
};
use k8s_openapi::api::{apps::v1::StatefulSet, core::v1::Container};
use kube::api::ListParams;
use shared_types::{ServiceResourceLimits, ServiceType};
use tracing::warn;

use super::k8s_agent_retirement::{require_complete_list_for, scope};
use super::kubernetes_runtime::{KubernetesRuntime, RUNTIME_MANAGED_LABEL};

#[cfg(test)]
mod tests;

const AGENT_CONTAINER: &str = "agent";
const READER: &str = "Agent workload inventory";

impl KubernetesRuntime {
    pub(crate) async fn list_agent_workloads_inner(
        &self,
    ) -> ContainerRuntimeResult<Vec<ManagedWorkload>> {
        let listed = self
            .statefulsets()
            .list(&ListParams::default().labels(RUNTIME_MANAGED_LABEL))
            .await
            .map_err(|error| {
                ContainerRuntimeError::K8sError(format!("{READER}: list StatefulSets: {error}"))
            })?;
        // 分页未取全就不是完整清单：漏掉的可能是待对齐的工作负载。
        require_complete_list_for(&listed.metadata, "StatefulSet", READER)?;
        let mut workloads = Vec::new();
        for sts in listed.items {
            let Some((service_type, identifier)) = scope(&sts.metadata) else {
                continue;
            };
            let name = sts.metadata.name.clone().unwrap_or_default();
            match agent_container(&sts) {
                Some(_) => workloads.push(workload_from_statefulset(
                    &sts,
                    service_type,
                    &identifier,
                    self.select_image(&service_type),
                )),
                None => warn!(
                    name,
                    "managed StatefulSet has no agent container; left out of the workload inventory"
                ),
            }
        }
        Ok(workloads)
    }

    pub(crate) fn verify_preserved_limits_inner(
        &self,
        workload: &ManagedWorkload,
        resolved: &ServiceResourceLimits,
    ) -> Result<(), String> {
        let projected = Self::build_resource_requirements(resolved);
        let projected_limits = resource_map(
            projected
                .as_ref()
                .and_then(|resources| resources.limits.as_ref()),
        );
        if resource_maps_equal(&projected_limits, &workload.limits) {
            Ok(())
        } else {
            Err(format!(
                "rebuilding with these resource limits would change the container limits: current {:?}, projected {projected_limits:?}",
                workload.limits
            ))
        }
    }
}

fn agent_container(sts: &StatefulSet) -> Option<&Container> {
    sts.spec
        .as_ref()?
        .template
        .spec
        .as_ref()?
        .containers
        .iter()
        .find(|container| container.name == AGENT_CONTAINER)
}

fn resource_map(
    quantities: Option<&BTreeMap<String, k8s_openapi::apimachinery::pkg::api::resource::Quantity>>,
) -> BTreeMap<String, String> {
    quantities
        .map(|map| {
            map.iter()
                .map(|(key, value)| (key.clone(), value.0.clone()))
                .collect()
        })
        .unwrap_or_default()
}

fn workload_from_statefulset(
    sts: &StatefulSet,
    service_type: ServiceType,
    identifier: &str,
    desired_image: String,
) -> ManagedWorkload {
    let agent = agent_container(sts);
    let resources = agent
        .and_then(|container| container.resources.as_ref())
        .map(|resources| {
            (
                resource_map(resources.limits.as_ref()),
                resource_map(resources.requests.as_ref()),
            )
        })
        .unwrap_or_default();
    let identity_env = agent
        .and_then(|container| container.env.as_ref())
        .map(|env| {
            env.iter()
                .filter(|entry| IDENTITY_ENV_KEYS.contains(&entry.name.as_str()))
                .filter_map(|entry| {
                    entry
                        .value
                        .clone()
                        .filter(|value| !value.is_empty())
                        .map(|value| (entry.name.clone(), value))
                })
                .collect()
        })
        .unwrap_or_default();
    ManagedWorkload {
        name: sts.metadata.name.clone().unwrap_or_default(),
        uid: sts.metadata.uid.clone().unwrap_or_default(),
        service_type,
        identifier: identifier.to_string(),
        replicas: sts
            .spec
            .as_ref()
            .and_then(|spec| spec.replicas)
            .unwrap_or(1),
        ready_replicas: sts
            .status
            .as_ref()
            .and_then(|status| status.ready_replicas)
            .unwrap_or(0),
        image: agent
            .and_then(|container| container.image.clone())
            .unwrap_or_default(),
        desired_image,
        limits: resources.0,
        requests: resources.1,
        identity_env,
        created_at: sts.metadata.creation_timestamp.as_ref().map(|time| {
            DateTime::from_timestamp(time.0.as_second(), time.0.subsec_nanosecond() as u32)
                .unwrap_or_else(Utc::now)
        }),
    }
}
