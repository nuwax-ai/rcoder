//! 哪些工作负载要重启、重启请求长什么样——纯计算，不碰运行时。

use std::collections::{BTreeMap, BTreeSet};

use container_runtime_api::ManagedWorkload;
use shared_types::ServiceType;

use super::super::types::RestartPodRequest;
use super::types::RestartAllPodsRequest;

/// 默认范围：每个用户一个的 computer 容器，和每个 app 一个的开发容器。
pub(super) const DEFAULT_FAMILIES: [ServiceType; 2] = [
    ServiceType::ComputerAgentRunner,
    ServiceType::UserappBuilder,
];

/// 解析后的选项。
#[derive(Debug, Clone)]
pub(super) struct Options {
    pub only_drifted: bool,
    /// 按容器族比较。
    pub families: Vec<ServiceType>,
    /// 本次最多重启几个；`None` 表示不限。
    pub limit: Option<usize>,
    /// 为空表示不过滤。
    pub identifiers: BTreeSet<String>,
}

/// 去掉首尾空白与空项。给了值却一个不剩是错的，直接拒绝：两个筛选字段的空集合都表示
/// "不限制"，把点名的一组悄悄归一化成空，一次点名重启就成了全部工作负载。
fn non_blank_list(raw: &[String], field: &str) -> Result<Vec<String>, String> {
    let items: Vec<String> = raw
        .iter()
        .map(|item| item.trim())
        .filter(|item| !item.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if items.is_empty() && !raw.is_empty() {
        return Err(format!("{field} was given but contains no non-blank value"));
    }
    Ok(items)
}

impl Options {
    pub(super) fn from_request(request: &RestartAllPodsRequest) -> Result<Self, String> {
        let service_types = non_blank_list(&request.service_types, "service_types")?;
        let families = if service_types.is_empty() {
            DEFAULT_FAMILIES.to_vec()
        } else {
            service_types
                .iter()
                .map(|raw| {
                    raw.parse::<ServiceType>()
                        .map(|family| family.family_representative())
                        .map_err(|_| format!("unknown service type {raw:?} in service_types"))
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        Ok(Self {
            only_drifted: request.only_drifted,
            families,
            limit: (request.limit > 0).then_some(request.limit),
            identifiers: non_blank_list(&request.identifiers, "identifiers")?
                .into_iter()
                .collect(),
        })
    }

    fn in_scope(&self, workload: &ManagedWorkload) -> bool {
        self.families
            .iter()
            .any(|family| family.same_container_family(workload.service_type))
    }
}

/// 范围内单个工作负载的判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Selection {
    Restart,
    SkipAligned,
    SkipNotSelected,
    SkipStopped,
}

/// 按创建时间从旧到新排好序的范围内工作负载及各自判定；范围外的不再出现。
/// 没有创建时间的排在最后。`limit` 很小时先轮到最老的。
pub(super) fn select(
    workloads: &[ManagedWorkload],
    options: &Options,
) -> Vec<(ManagedWorkload, Selection)> {
    let mut in_scope: Vec<ManagedWorkload> = workloads
        .iter()
        .filter(|workload| options.in_scope(workload))
        .cloned()
        .collect();
    in_scope.sort_by(|a, b| {
        a.created_at
            .is_none()
            .cmp(&b.created_at.is_none())
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| a.name.cmp(&b.name))
    });
    in_scope
        .into_iter()
        .map(|workload| {
            let selection = if !options.identifiers.is_empty()
                && !options.identifiers.contains(&workload.identifier)
            {
                Selection::SkipNotSelected
            } else if options.only_drifted && !workload.drifted() {
                Selection::SkipAligned
            } else if !workload.running() {
                Selection::SkipStopped
            } else {
                Selection::Restart
            };
            (workload, selection)
        })
        .collect()
}

/// 范围内各容器族当前配置的镜像。
pub(super) fn target_images(selected: &[(ManagedWorkload, Selection)]) -> BTreeMap<String, String> {
    selected
        .iter()
        .map(|(workload, _)| {
            (
                workload.service_type.container_family_key().to_string(),
                workload.desired_image.clone(),
            )
        })
        .collect()
}

pub(super) fn is_builder(workload: &ManagedWorkload) -> bool {
    workload.service_type == ServiceType::UserappBuilder
}

/// 为一个工作负载生成与 `/computer/pod/restart` 同形的请求；资源限制留给调用方按
/// 现有 limits 补上。身份字段取自容器现有的环境变量，读不到返回 `None`。
pub(super) fn restart_request(workload: &ManagedWorkload) -> Option<RestartPodRequest> {
    let env = |key: &str| {
        workload
            .identity_env
            .get(key)
            .map(String::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    };
    match workload.service_type {
        ServiceType::UserappBuilder => Some(RestartPodRequest {
            lifecycle_id: None,
            request_id: None,
            user_id: String::new(),
            project_id: workload.identifier.clone(),
            resource_limits: None,
            pod_id: None,
            tenant_id: None,
            space_id: None,
            isolation_type: None,
            service_type: Some("userapp".to_string()),
            app_id: Some(workload.identifier.clone()),
            app_stage: Some("dev".to_string()),
        }),
        ServiceType::ComputerAgentRunner | ServiceType::WebAgentRunner => {
            let user_id = env("USER_ID")?;
            let (project_id, pod_id) = if workload.service_type.is_computer_family() {
                // 标识就是 user_id 的 per-user 容器；两者不同说明是按 pod_id 共享的容器。
                let pod_id = (user_id != workload.identifier).then(|| workload.identifier.clone());
                (env("PROJECT_ID")?, pod_id)
            } else {
                (workload.identifier.clone(), None)
            };
            Some(RestartPodRequest {
                lifecycle_id: None,
                request_id: None,
                user_id,
                project_id,
                resource_limits: None,
                pod_id,
                tenant_id: env("TENANT_ID"),
                space_id: env("SPACE_ID"),
                isolation_type: env("ISOLATION_TYPE"),
                service_type: Some(workload.service_type.to_string()),
                app_id: None,
                app_stage: None,
            })
        }
        // 清单只给容器族的代表值，这两类不会出现。
        ServiceType::ComputerNormalProject | ServiceType::Userapp => None,
    }
}
