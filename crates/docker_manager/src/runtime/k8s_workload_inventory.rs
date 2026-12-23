//! 受管 agent 工作负载清单与规格保留预演（`/computer/pod/restart-all` 的 K8s 侧）。
//!
//! 清单分两次 LIST：按标签 `app.kubernetes.io/managed-by=rcoder-runtime` 列 StatefulSet
//! （含已缩容到 0 的），按 `app.kubernetes.io/managed-by=rcoder-app-manager` 列 UserApp
//! 生产实例的 Deployment。读对象的 UID、模板里主容器的镜像、limits/requests、环境变量
//! 和数据卷绑定。预演用创建路径的同一个正向函数（[`KubernetesRuntime::build_resource_requirements`]），
//! 保证批量重启传入的资源限制能原样保留 limits。

#![cfg(feature = "kubernetes")]

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use container_runtime_api::{
    AgentContainerRuntime as _, ContainerRuntimeError, ContainerRuntimeResult, EnvDrift,
    IDENTITY_ENV_KEYS, ManagedWorkload, VolumeIdentity, WorkloadKind, WorkspaceBinding, env_drift,
    resource_maps_equal,
};
use k8s_openapi::api::{apps::v1::Deployment, apps::v1::StatefulSet, core::v1::Container};
use kube::api::ListParams;
use shared_types::{ServiceResourceLimits, ServiceType};
use tracing::warn;

use super::k8s_agent_retirement::{require_complete_list_for, scope};
use super::k8s_deployment::{APP_CONTAINER_NAME, APP_MANAGED_BY};
use super::kubernetes_runtime::{KubernetesRuntime, RUNTIME_MANAGED_LABEL};

#[cfg(test)]
mod tests;

const AGENT_CONTAINER: &str = "agent";
const READER: &str = "Agent workload inventory";
/// rcoder 进程的环境变量：平台默认的 UserApp 运行时镜像，生产实例的期望镜像。
const PLATFORM_RUNTIME_IMAGE_ENV: &str = "RCODER_RUNTIME_IMAGE_DIGEST";
/// 数据卷在模板里的卷名：StatefulSet 是 `workspace`，生产实例是 `app-workspace`。
const WORKSPACE_VOLUME_NAMES: [&str; 2] = ["workspace", "app-workspace"];

impl KubernetesRuntime {
    pub(crate) async fn list_agent_workloads_inner(
        &self,
    ) -> ContainerRuntimeResult<Vec<ManagedWorkload>> {
        let mut workloads = self.list_statefulset_workloads().await?;
        workloads.extend(self.list_deployment_workloads().await?);
        Ok(workloads)
    }

    async fn list_statefulset_workloads(&self) -> ContainerRuntimeResult<Vec<ManagedWorkload>> {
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
                    self.desired_image(&service_type).await?,
                )),
                None => warn!(
                    name,
                    "managed StatefulSet has no agent container; left out of the workload inventory"
                ),
            }
        }
        Ok(workloads)
    }

    async fn list_deployment_workloads(&self) -> ContainerRuntimeResult<Vec<ManagedWorkload>> {
        let selector = format!("app.kubernetes.io/managed-by={APP_MANAGED_BY}");
        let listed = self
            .deployments_api()
            .list(&ListParams::default().labels(&selector))
            .await
            .map_err(|error| {
                ContainerRuntimeError::K8sError(format!("{READER}: list Deployments: {error}"))
            })?;
        require_complete_list_for(&listed.metadata, "Deployment", READER)?;
        let desired_image = self.platform_runtime_image();
        let mut workloads = Vec::new();
        for deployment in listed.items {
            let name = deployment.metadata.name.clone().unwrap_or_default();
            match deployment_to_workload(&deployment, desired_image.clone()) {
                Some(workload) => workloads.push(workload),
                None => warn!(
                    name,
                    "managed Deployment has no app identity or app container; left out of the workload inventory"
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

    /// 按名字读单个工作负载。StatefulSet 在前，找不到再读 Deployment。
    pub(crate) async fn get_agent_workload_inner(
        &self,
        name: &str,
    ) -> ContainerRuntimeResult<Option<ManagedWorkload>> {
        match self.statefulsets().get_opt(name).await {
            Ok(Some(sts)) => {
                let Some((service_type, identifier)) = scope(&sts.metadata) else {
                    return Ok(None);
                };
                if agent_container(&sts).is_none() {
                    return Ok(None);
                }
                let desired = self.desired_image(&service_type).await?;
                return Ok(Some(workload_from_statefulset(
                    &sts,
                    service_type,
                    &identifier,
                    desired,
                )));
            }
            Ok(None) => {}
            Err(error) => {
                return Err(kube_error(
                    format!("{READER}: read StatefulSet {name}"),
                    error,
                ));
            }
        }
        let deployment = match self.deployments_api().get_opt(name).await {
            Ok(deployment) => deployment,
            Err(error) => {
                return Err(kube_error(
                    format!("{READER}: read Deployment {name}"),
                    error,
                ));
            }
        };
        Ok(deployment.and_then(|deployment| {
            deployment_to_workload(&deployment, self.platform_runtime_image())
        }))
    }

    /// PVC 的身份。
    pub(crate) async fn persistent_volume_claim_identity_inner(
        &self,
        claim: &str,
    ) -> ContainerRuntimeResult<Option<VolumeIdentity>> {
        let pvc = match self.pvcs().get_opt(claim).await {
            Ok(Some(pvc)) => pvc,
            Ok(None) => return Ok(None),
            Err(error) => {
                return Err(super::builder_completion::k8s_error(
                    format!("{READER}: read PersistentVolumeClaim {claim}: {error}"),
                    error,
                ));
            }
        };
        let uid = pvc.metadata.uid.clone().filter(|uid| !uid.is_empty());
        let created_at = pvc.metadata.creation_timestamp.as_ref().and_then(|time| {
            DateTime::from_timestamp(time.0.as_second(), time.0.subsec_nanosecond() as u32)
        });
        match (uid, created_at) {
            (Some(uid), Some(created_at)) => Ok(Some(VolumeIdentity { uid, created_at })),
            _ => Err(ContainerRuntimeError::K8sError(format!(
                "{READER}: PersistentVolumeClaim {claim} has no identity"
            ))),
        }
    }

    /// 平台派生环境变量的差异。生产实例的 Deployment 不走 agent 的构造函数。
    pub(crate) fn agent_env_drift_inner(
        &self,
        workload: &ManagedWorkload,
        params: &container_runtime_api::ContainerCreateParams,
    ) -> ContainerRuntimeResult<Option<EnvDrift>> {
        if workload.kind == WorkloadKind::Deployment {
            return Ok(None);
        }
        let pod_spec = self.build_agent_pod_spec(
            &workload.identifier,
            &workload.service_type,
            params,
            // 数据卷不参与比较，这个参数随便传。
            false,
        )?;
        let Some(container) = pod_spec
            .containers
            .iter()
            .find(|c| c.name == AGENT_CONTAINER)
        else {
            return Ok(None);
        };
        let desired = platform_env(container.env.as_deref().unwrap_or(&[]));
        Ok(Some(env_drift(&workload.env, &desired)))
    }

    /// 各服务类型在当前配置下的期望镜像。
    async fn desired_image(&self, service_type: &ServiceType) -> ContainerRuntimeResult<String> {
        Ok(match service_type {
            ServiceType::UserappBuilder => self.current_builder_image().await?.unwrap_or_default(),
            ServiceType::ComputerAgentRunner
            | ServiceType::ComputerNormalProject
            | ServiceType::WebAgentRunner => self.select_image(service_type),
            ServiceType::Userapp => self.platform_runtime_image(),
        })
    }

    fn platform_runtime_image(&self) -> String {
        std::env::var(PLATFORM_RUNTIME_IMAGE_ENV)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_default()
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

fn timestamp(
    time: Option<&k8s_openapi::apimachinery::pkg::apis::meta::v1::Time>,
) -> Option<DateTime<Utc>> {
    time.and_then(|time| {
        DateTime::from_timestamp(time.0.as_second(), time.0.subsec_nanosecond() as u32)
    })
}

/// 模板里的字面值环境变量。`valueFrom` 的条目没有可比的值，不列入。
fn literal_env<'a>(
    env: impl IntoIterator<Item = &'a k8s_openapi::api::core::v1::EnvVar>,
) -> BTreeMap<String, String> {
    env.into_iter()
        .filter(|entry| entry.value_from.is_none())
        .filter_map(|entry| {
            entry
                .value
                .clone()
                .filter(|value| !value.is_empty())
                .map(|value| (entry.name.clone(), value))
        })
        .collect()
}

/// 期望模板里属于平台的环境变量：去掉身份变量，再去掉每次创建都会变的凭据。
fn platform_env(env: &[k8s_openapi::api::core::v1::EnvVar]) -> BTreeMap<String, String> {
    let mut entries = literal_env(env.iter());
    for key in IDENTITY_ENV_KEYS {
        entries.remove(key);
    }
    // canonical_env 剔除的每次请求/创建会变的键，这里同样不比较。
    entries.remove("APP_CLI_DEPLOY_TOKEN");
    entries
}

/// 模板里的数据卷：优先名为 workspace / app-workspace 的 PVC，其次第一个 PVC。
fn workspace_binding(pod_spec: &k8s_openapi::api::core::v1::PodSpec) -> Option<WorkspaceBinding> {
    let volumes = pod_spec.volumes.as_ref()?;
    let claims = |name: &str| {
        volumes
            .iter()
            .find(|volume| volume.name == name)
            .and_then(|volume| {
                volume
                    .persistent_volume_claim
                    .as_ref()
                    .map(|claim| (volume.name.clone(), claim.claim_name.clone()))
            })
    };
    let (volume, claim) = WORKSPACE_VOLUME_NAMES
        .iter()
        .find_map(|name| claims(name))
        .or_else(|| {
            volumes.iter().find_map(|volume| {
                volume
                    .persistent_volume_claim
                    .as_ref()
                    .map(|claim| (volume.name.clone(), claim.claim_name.clone()))
            })
        })?;
    let mut sub_paths: Vec<String> = pod_spec
        .containers
        .iter()
        .flat_map(|container| container.volume_mounts.iter().flatten())
        .filter(|mount| mount.name == volume)
        .filter_map(|mount| mount.sub_path.clone())
        .collect();
    sub_paths.sort();
    sub_paths.dedup();
    Some(WorkspaceBinding { claim, sub_paths })
}

fn kube_error(context: String, error: kube::Error) -> ContainerRuntimeError {
    ContainerRuntimeError::K8sError(format!("{context}: {error}"))
}

/// UserApp 生产实例的 Deployment → 工作负载。没有 app 标识或 app 容器时返回 `None`。
fn deployment_to_workload(
    deployment: &Deployment,
    desired_image: String,
) -> Option<ManagedWorkload> {
    let app_id = deployment
        .metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get("rcoder.io/app-id"))
        .map(String::as_str)
        .filter(|value| !value.is_empty())?;
    let pod_spec = deployment
        .spec
        .as_ref()
        .and_then(|spec| spec.template.spec.as_ref())?;
    let container = pod_spec
        .containers
        .iter()
        .find(|container| container.name == APP_CONTAINER_NAME)?;
    Some(workload_from_template(
        &deployment.metadata,
        deployment.spec.as_ref().and_then(|spec| spec.replicas),
        deployment
            .status
            .as_ref()
            .and_then(|status| status.ready_replicas),
        deployment
            .status
            .as_ref()
            .and_then(|status| status.updated_replicas),
        Some(pod_spec),
        container,
        WorkloadKind::Deployment,
        ServiceType::Userapp,
        app_id,
        desired_image,
    ))
}

pub(super) fn workload_from_statefulset(
    sts: &StatefulSet,
    service_type: ServiceType,
    identifier: &str,
    desired_image: String,
) -> ManagedWorkload {
    let pod_spec = sts
        .spec
        .as_ref()
        .and_then(|spec| spec.template.spec.as_ref());
    let container = pod_spec.and_then(|spec| {
        spec.containers
            .iter()
            .find(|container| container.name == AGENT_CONTAINER)
    });
    let placeholder = Container::default();
    workload_from_template(
        &sts.metadata,
        sts.spec.as_ref().and_then(|spec| spec.replicas),
        sts.status.as_ref().and_then(|status| status.ready_replicas),
        sts.status
            .as_ref()
            .and_then(|status| status.updated_replicas),
        pod_spec,
        container.unwrap_or(&placeholder),
        WorkloadKind::StatefulSet,
        service_type,
        identifier,
        desired_image,
    )
}

#[allow(clippy::too_many_arguments)]
fn workload_from_template(
    metadata: &k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta,
    replicas: Option<i32>,
    ready_replicas: Option<i32>,
    updated_replicas: Option<i32>,
    pod_spec: Option<&k8s_openapi::api::core::v1::PodSpec>,
    container: &Container,
    kind: WorkloadKind,
    service_type: ServiceType,
    identifier: &str,
    desired_image: String,
) -> ManagedWorkload {
    let resources = container
        .resources
        .as_ref()
        .map(|resources| {
            (
                resource_map(resources.limits.as_ref()),
                resource_map(resources.requests.as_ref()),
            )
        })
        .unwrap_or_default();
    let env = literal_env(container.env.iter().flatten());
    let identity_env = env
        .iter()
        .filter(|(name, _)| IDENTITY_ENV_KEYS.contains(&name.as_str()))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    ManagedWorkload {
        name: metadata.name.clone().unwrap_or_default(),
        uid: metadata.uid.clone().unwrap_or_default(),
        kind,
        service_type,
        identifier: identifier.to_string(),
        replicas: replicas.unwrap_or(1),
        ready_replicas: ready_replicas.unwrap_or(0),
        updated_replicas,
        image: container.image.clone().unwrap_or_default(),
        desired_image,
        limits: resources.0,
        requests: resources.1,
        identity_env,
        env,
        workspace: pod_spec.and_then(workspace_binding),
        created_at: timestamp(metadata.creation_timestamp.as_ref()),
    }
}
