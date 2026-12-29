//! 受管沙箱清单与规格保留预演（`/computer/pod/restart-all` 的 Docker Compose 侧）。
//!
//! Docker 模式没有控制器：一个沙箱就是一个容器，重启就是停掉旧容器、按当前配置再建一个。
//! 清单按标签列 daemon 上 rcoder 创建的全部容器（含已停止的），逐个 inspect 读镜像、
//! limits、环境变量、挂载和运行状态。故意不读 rcoder 自己的注册表：那是内存里的，
//! rcoder 重启之后是空的，而沙箱还在——大版本升级后的第一次追平正好是这种情况。
//!
//! 预演和创建走同一个映射（[`docker_resource_fields`]），环境变量的期望值和创建走
//! 同一个函数（[`agent_env`]），这样"重建后会不会变"算出来的才是创建时真正会用的值。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use bollard::models::{ContainerInspectResponse, HealthStatusEnum, HostConfig};
use bollard::query_parameters::{InspectContainerOptions, ListContainersOptions};
use chrono::{DateTime, Utc};
use container_runtime_api::{
    AgentContainerRuntime as _, ContainerRuntimeError, ContainerRuntimeResult, EnvDrift,
    IDENTITY_ENV_KEYS, ManagedWorkload, VolumeMount, WorkloadKind, env_drift, platform_env,
    resource_maps_equal,
};
use futures_util::{StreamExt, TryStreamExt, stream};
use shared_types::ServiceType;

use super::docker_runtime::{DockerRuntime, docker_cpus_to_quantity, docker_memory_to_quantity};
use crate::agent_container_starter::{AgentEnvIdentity, agent_env, is_per_creation_log_mount};
use crate::container_creator::DockerResourceFields;
use crate::log_directory::{
    CONTAINER_LOG_NAME_ENV, CONTAINER_LOGS_DIR_ENV, is_log_mount, recorded_log_mounts,
};

#[cfg(test)]
mod tests;

const READER: &str = "Sandbox container inventory";
/// rcoder 进程的环境变量：平台默认的 UserApp 运行时镜像，生产实例的期望镜像。
const PLATFORM_RUNTIME_IMAGE_ENV: &str = "RCODER_RUNTIME_IMAGE_DIGEST";
/// rcoder 创建的容器都带 `service-type` 标签；agent 三类另有 `identifier`，
/// UserApp 生产实例另有 `managed-by` 和 `app-id`。
const SERVICE_TYPE_LABEL: &str = "service-type";
const IDENTIFIER_LABEL: &str = "identifier";
const MANAGED_BY_LABEL: &str = "managed-by";
const APP_MANAGED_BY: &str = "rcoder-app-manager";
/// 同时 inspect 多少个容器。每个 inspect 是一次 daemon 请求，清单大时不必排成一条队。
const INSPECT_CONCURRENCY: usize = 8;

impl DockerRuntime {
    pub(crate) async fn list_agent_workloads_inner(
        &self,
    ) -> ContainerRuntimeResult<Vec<ManagedWorkload>> {
        let client = self.inner.get_docker_client();
        let listed = client
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: Some(HashMap::from([(
                    "label".into(),
                    vec![SERVICE_TYPE_LABEL.into()],
                )])),
                ..Default::default()
            }))
            .await
            .map_err(|error| {
                ContainerRuntimeError::DockerError(format!(
                    "{READER}: list managed containers: {error}"
                ))
            })?;
        let candidates: Vec<Candidate> = listed
            .iter()
            .filter_map(|summary| {
                let id = summary.id.clone().filter(|id| !id.is_empty())?;
                let (service_type, identifier) = managed_identity(summary.labels.as_ref())?;
                Some(Candidate {
                    id,
                    service_type,
                    identifier,
                })
            })
            .collect();
        // 同一族的容器共用一个期望镜像：每族只解析一次。清单里出现过的族有哪一族
        // 解析不了（比如配置里被停用），整份清单就报错，不让某一族悄悄缺席。
        let families: HashSet<ServiceType> = candidates.iter().map(|c| c.service_type).collect();
        let mut desired: HashMap<ServiceType, String> = HashMap::with_capacity(families.len());
        let mut fresh_logs: HashMap<ServiceType, BTreeSet<String>> =
            HashMap::with_capacity(families.len());
        for family in families {
            desired.insert(family, self.desired_image(&family).await?);
            fresh_logs.insert(
                family,
                fresh_log_destinations(&self.inner.config.multi_image_config, &family),
            );
        }
        let mut workloads = Vec::with_capacity(candidates.len());
        let inspected: Vec<(Candidate, Option<ContainerInspectResponse>)> =
            stream::iter(candidates)
                .map(|candidate| async move {
                    let inspect = self.inspect_optional(&candidate.id).await?;
                    Ok::<_, ContainerRuntimeError>((candidate, inspect))
                })
                .buffer_unordered(INSPECT_CONCURRENCY)
                .try_collect()
                .await?;
        for (candidate, inspect) in inspected {
            // 列表和 inspect 之间被删掉的不在这一轮里，下一次调用会重新盘点。
            let Some(inspect) = inspect else {
                continue;
            };
            let desired_image = desired
                .get(&candidate.service_type)
                .map(String::as_str)
                .unwrap_or_default();
            workloads.push(workload_from_inspect(
                &inspect,
                candidate.service_type,
                candidate.identifier,
                desired_image.to_string(),
                fresh_logs
                    .get(&candidate.service_type)
                    .unwrap_or(&NO_FRESH_LOGS),
            ));
        }
        workloads.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(workloads)
    }

    pub(crate) async fn get_agent_workload_inner(
        &self,
        name: &str,
    ) -> ContainerRuntimeResult<Option<ManagedWorkload>> {
        let Some(inspect) = self.inspect_optional(name).await? else {
            return Ok(None);
        };
        let labels = inspect
            .config
            .as_ref()
            .and_then(|config| config.labels.as_ref());
        let Some((service_type, identifier)) = managed_identity(labels) else {
            // 名字对得上，但不是 rcoder 管理的容器。
            return Ok(None);
        };
        let desired_image = self.desired_image(&service_type).await?;
        // 生产实例没有服务配置，这里得到的是空集。
        let fresh_logs =
            fresh_log_destinations(&self.inner.config.multi_image_config, &service_type);
        Ok(Some(workload_from_inspect(
            &inspect,
            service_type,
            identifier,
            desired_image,
            &fresh_logs,
        )))
    }

    /// 平台派生的环境变量的差异。生产实例的镜像、命令和环境变量来自建应用时的请求，
    /// 不走 agent 的构造函数，不比较。
    pub(crate) async fn agent_env_drift_inner(
        &self,
        workload: &ManagedWorkload,
        params: &container_runtime_api::ContainerCreateParams,
    ) -> ContainerRuntimeResult<Option<EnvDrift>> {
        if workload.service_type == ServiceType::Userapp {
            return Ok(None);
        }
        let service_config = self
            .inner
            .get_service_config(&workload.service_type)
            .await
            .map_err(|error| {
                ContainerRuntimeError::ConfigurationError(format!(
                    "{READER}: configuration of {}: {error}",
                    workload.service_type
                ))
            })?;
        let desired = platform_env(
            agent_env(&service_config, AgentEnvIdentity::from_params(params))
                .into_iter()
                .collect(),
        );
        Ok(Some(env_drift(&workload.env, &desired)))
    }

    /// 读一个容器。404 是"现在没有这个名字的容器"，其它错误原样报出：
    /// 读不到不等于不存在，清单不能悄悄少一个。
    async fn inspect_optional(
        &self,
        reference: &str,
    ) -> ContainerRuntimeResult<Option<ContainerInspectResponse>> {
        match self
            .inner
            .get_docker_client()
            .inspect_container(reference, None::<InspectContainerOptions>)
            .await
        {
            Ok(inspect) => Ok(Some(inspect)),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(None),
            Err(error) => Err(ContainerRuntimeError::DockerError(format!(
                "{READER}: inspect {reference}: {error}"
            ))),
        }
    }

    /// 各服务类型在当前配置下的期望镜像。和重建容器时用的是同一个解析。
    async fn desired_image(&self, service_type: &ServiceType) -> ContainerRuntimeResult<String> {
        Ok(match service_type {
            ServiceType::UserappBuilder => self.current_builder_image().await?.unwrap_or_default(),
            ServiceType::ComputerAgentRunner
            | ServiceType::ComputerNormalProject
            | ServiceType::WebAgentRunner => self
                .inner
                .select_image(service_type, None)
                .await
                .map_err(|error| {
                    ContainerRuntimeError::ConfigurationError(format!(
                        "{READER}: image of {service_type}: {error}"
                    ))
                })?,
            ServiceType::Userapp => std::env::var(PLATFORM_RUNTIME_IMAGE_ENV)
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_default(),
        })
    }
}

/// 列表接口给的摘要上认出的身份。
struct Candidate {
    id: String,
    service_type: ServiceType,
    identifier: String,
}

fn non_empty(value: Option<&String>) -> Option<&str> {
    value.map(String::as_str).filter(|value| !value.is_empty())
}

/// 从标签认出受管容器和它的身份。认不出返回 `None`，它就不在清单里。
///
/// agent 三类带 `identifier` 和 `service-type`（生产实例也带 `service-type`，按族排除）；
/// UserApp 生产实例带 `managed-by=rcoder-app-manager` 和 `app-id`。
pub(super) fn managed_identity(
    labels: Option<&HashMap<String, String>>,
) -> Option<(ServiceType, String)> {
    let labels = labels?;
    if labels.get(MANAGED_BY_LABEL).map(String::as_str) == Some(APP_MANAGED_BY) {
        let app_id = non_empty(labels.get(shared_types::USERAPP_DOCKER_APP_ID_LABEL))?;
        return (labels.get(SERVICE_TYPE_LABEL).map(String::as_str)
            == Some(ServiceType::Userapp.container_family_key()))
        .then(|| (ServiceType::Userapp, app_id.to_string()));
    }
    let family = labels
        .get(SERVICE_TYPE_LABEL)
        .and_then(|value| value.parse::<ServiceType>().ok())?;
    match family {
        ServiceType::Userapp => None,
        ServiceType::ComputerAgentRunner
        | ServiceType::ComputerNormalProject
        | ServiceType::WebAgentRunner
        | ServiceType::UserappBuilder => {
            let identifier = non_empty(labels.get(IDENTIFIER_LABEL))?;
            Some((family.family_representative(), identifier.to_string()))
        }
    }
}

/// 用创建路径的同一个映射预演 `resolved`，要求算出的资源字段与容器现有的逐项相等；
/// 不等时返回原因，调用方不得重启它。
pub(super) fn verify_preserved_limits(
    workload: &ManagedWorkload,
    resolved: &shared_types::ServiceResourceLimits,
) -> Result<(), String> {
    let projected = limit_map(crate::container_creator::docker_resource_fields(resolved));
    if resource_maps_equal(&projected, &workload.limits) {
        Ok(())
    } else {
        Err(format!(
            "rebuilding with these resource limits would change the container limits: current {:?}, projected {projected:?}",
            workload.limits
        ))
    }
}

static NO_FRESH_LOGS: BTreeSet<String> = BTreeSet::new();

/// 服务配置里每次创建都换新目录的日志挂载，按容器内路径列出。容器内路径里带变量的不收：
/// 对不上真实的挂载点，宁可在核对数据时多比一条，也不靠猜去掉一条。
fn fresh_log_destinations(
    config: &shared_types::MultiImageConfig,
    service_type: &ServiceType,
) -> BTreeSet<String> {
    config
        .get_service_config(service_type)
        .map(|service| {
            service
                .mounts
                .iter()
                .filter(|mount| {
                    is_per_creation_log_mount(mount) && !mount.container_path.contains('{')
                })
                .map(|mount| mount.container_path.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// inspect 结果 → 工作负载快照。`fresh_log_mounts` 是这个服务配置里每次创建都换新目录的
/// 日志挂载的容器内路径。
pub(super) fn workload_from_inspect(
    inspect: &ContainerInspectResponse,
    service_type: ServiceType,
    identifier: String,
    desired_image: String,
    fresh_log_mounts: &BTreeSet<String>,
) -> ManagedWorkload {
    let (replicas, ready_replicas) = replicas(inspect);
    let config = inspect.config.as_ref();
    let env = literal_env(config.and_then(|config| config.env.as_ref()));
    let identity_env = IDENTITY_ENV_KEYS
        .iter()
        .filter_map(|key| {
            env.get(*key)
                .map(|value| ((*key).to_string(), value.clone()))
        })
        .collect();
    // 日志挂载每次重建都换一个新目录，不是数据。认它有两条线索：创建时记在容器 label 上的
    // 记录（判据和 builder 重启换源是同一个）；服务配置里带 {log_dir_name} 的挂载——
    // 日志目录落在可回收日志根之外的（web agent 的 /app/logs 就是）不会进记录，但同样是
    // 每次创建一个新目录。
    let records = recorded_log_mounts(config.and_then(|config| config.labels.as_ref()));
    let logs_dir = env.get(CONTAINER_LOGS_DIR_ENV).map(String::as_str);
    let log_name = env.get(CONTAINER_LOG_NAME_ENV).map(String::as_str);
    let mut mounts: Vec<VolumeMount> = inspect
        .mounts
        .iter()
        .flatten()
        .map(|mount| {
            let destination = mount.destination.clone().unwrap_or_default();
            let source = mount.source.clone().unwrap_or_default();
            VolumeMount {
                log_directory: fresh_log_mounts.contains(&destination)
                    || is_log_mount(
                        &destination,
                        &source,
                        records.as_deref(),
                        logs_dir,
                        log_name,
                    ),
                kind: mount.typ.clone().unwrap_or_default(),
                name: mount.name.clone().unwrap_or_default(),
                source,
                destination,
                read_write: mount.rw.unwrap_or(false),
            }
        })
        .collect();
    mounts.sort_by(|left, right| left.destination.cmp(&right.destination));
    let created_at = inspect
        .created
        .as_deref()
        .and_then(|created| DateTime::parse_from_rfc3339(created).ok())
        .map(|created| created.with_timezone(&Utc));
    ManagedWorkload {
        name: inspect
            .name
            .as_deref()
            .unwrap_or_default()
            .trim_start_matches('/')
            .to_string(),
        // 容器 ID 就是物理身份：删掉重建的同名容器是一个新的 ID。
        uid: inspect.id.clone().unwrap_or_default(),
        kind: WorkloadKind::Container,
        service_type,
        identifier,
        replicas,
        ready_replicas,
        // 一个容器只有一份配置，没有"还在按旧模板跑的副本"。
        updated_replicas: Some(replicas),
        image: config
            .and_then(|config| config.image.clone())
            .unwrap_or_default(),
        desired_image,
        limits: current_limits(inspect.host_config.as_ref()),
        // Docker 没有 requests。
        requests: BTreeMap::new(),
        identity_env,
        env,
        // Docker 没有 PVC，数据身份在挂载里。
        workspace: None,
        mounts,
        created_at,
    }
}

/// 容器的运行状态折成"副本数"，和 K8s 同一个口径：在跑的记 1，其余记 0
/// （相当于缩容到 0，下次启动自然用新镜像）。就绪 = 在跑、没暂停、不在重启循环里、
/// 健康检查没报 starting 或 unhealthy；没配健康检查的容器在跑就算就绪。
pub(super) fn replicas(inspect: &ContainerInspectResponse) -> (i32, i32) {
    let Some(state) = inspect.state.as_ref() else {
        return (0, 0);
    };
    if state.running != Some(true) {
        return (0, 0);
    }
    let health = state
        .health
        .as_ref()
        .and_then(|health| health.status.as_ref());
    let failing_health = matches!(
        health,
        Some(HealthStatusEnum::STARTING | HealthStatusEnum::UNHEALTHY)
    );
    let settled = state.paused != Some(true) && state.restarting != Some(true) && !failing_health;
    (1, i32::from(settled))
}

/// `Config.Env` 的字面值。空值和没有值视为相同，所以空值不收——和 K8s 模板同一口径。
pub(super) fn literal_env(raw: Option<&Vec<String>>) -> BTreeMap<String, String> {
    raw.into_iter()
        .flatten()
        .filter_map(|entry| {
            let (name, value) = entry.split_once('=')?;
            (!value.is_empty()).then(|| (name.to_string(), value.to_string()))
        })
        .collect()
}

/// 容器现有的三个资源字段 → limits 表。
fn current_limits(host: Option<&HostConfig>) -> BTreeMap<String, String> {
    limit_map(DockerResourceFields {
        memory: host.and_then(|host| host.memory),
        memory_swap: host.and_then(|host| host.memory_swap),
        nano_cpus: host.and_then(|host| host.nano_cpus),
    })
}

/// Docker 的三个资源字段 → 与 K8s limits 同一张表、同一个词表（`8Gi`、`2`），
/// 这样反推创建参数和预演比对都不用分运行时。
///
/// 0 是 Docker 的"没设"，不收；负值（`-1` 是不限 swap）原样保留——预演永远算不出它，
/// 自然对不上，这种容器不会被重启。
pub(super) fn limit_map(fields: DockerResourceFields) -> BTreeMap<String, String> {
    let set = |value: Option<i64>| value.filter(|value| *value != 0);
    let mut limits = BTreeMap::new();
    if let Some(memory) = set(fields.memory) {
        limits.insert("memory".to_string(), docker_memory_to_quantity(memory));
    }
    if let Some(swap) = set(fields.memory_swap) {
        limits.insert("swap".to_string(), docker_memory_to_quantity(swap));
    }
    if let Some(nano_cpus) = set(fields.nano_cpus) {
        limits.insert("cpu".to_string(), docker_cpus_to_quantity(nano_cpus));
    }
    limits
}
