//! 哪些沙箱要追平、按什么顺序——纯计算，不碰运行时。
//!
//! 盘点先给每个沙箱一个分类（见 [`classify`]），计划再按分类、保护期、就绪和任务状态
//! 决定它的动作。判断"要不要追平"的口径只有 [`Options::needs`] 一处：计划、动手前的复核、
//! 追平后的回读核对都用它，三处不会各说各话。

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use container_runtime_api::{DriftClass, ManagedWorkload, WorkloadKind, classify_drift};
use rcoder_engine::sandbox_reconcile::busy::BusyVerdict;
use shared_types::{
    ReconcileAction, ReconcileBusyState, ReconcileItemRecord, ReconcileWorkloadState, ServiceType,
};

use super::super::types::RestartPodRequest;
use super::types::RestartAllPodsRequest;

/// 已停止的沙箱不动它的理由：下次启动自然用当前镜像。
pub(super) const NOT_RUNNING_REASON: &str =
    "not running; the next start applies the current image and configuration";

/// 默认范围：rcoder 创建的全部沙箱。
pub(super) const DEFAULT_FAMILIES: [ServiceType; 4] = [
    ServiceType::ComputerAgentRunner,
    ServiceType::WebAgentRunner,
    ServiceType::UserappBuilder,
    ServiceType::Userapp,
];

/// 解析后的选项。
#[derive(Debug, Clone)]
pub(super) struct Options {
    pub only_drifted: bool,
    pub include_env_drift: bool,
    pub skip_busy: bool,
    pub continue_on_failure: bool,
    /// 范围，按容器族比较。
    pub families: Vec<ServiceType>,
    /// 本次最多追平几个；`None` 表示不限。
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
    pub fn from_request(request: &RestartAllPodsRequest) -> Result<Self, String> {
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
            include_env_drift: request.include_env_drift,
            skip_busy: request.skip_busy,
            continue_on_failure: request.continue_on_failure,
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

    /// 这个沙箱现在算不算需要追平：镜像落后；选了把环境变量差异算进去时，有差异也算。
    /// 判断不了的永远不算，也不去动它。
    pub fn needs(&self, entry: &Entry) -> bool {
        match entry.state {
            ReconcileWorkloadState::Stale | ReconcileWorkloadState::StaleStopped => true,
            ReconcileWorkloadState::Current => {
                !self.only_drifted || (self.include_env_drift && !entry.env_hints.is_empty())
            }
            ReconcileWorkloadState::Unknown => false,
        }
    }
}

/// 盘点里的一个沙箱：工作负载的快照、分类和环境变量提示。
#[derive(Debug, Clone)]
pub(super) struct Entry {
    pub workload: ManagedWorkload,
    pub state: ReconcileWorkloadState,
    pub state_reason: Option<String>,
    /// 平台环境变量的差异，只有键名。
    pub env_hints: Vec<String>,
    /// 环境变量比不了的原因。比不了不等于没有差异：它不会让沙箱被追平，
    /// 但会原样出现在结果的提示里。
    pub env_unavailable: Option<String>,
}

impl Entry {
    pub fn name(&self) -> &str {
        &self.workload.name
    }

    /// 给人看的全部环境变量提示：差异，加上比不了的原因。
    pub fn env_notes(&self) -> Vec<String> {
        let mut notes = self.env_hints.clone();
        if let Some(reason) = &self.env_unavailable {
            notes.push(format!("environment could not be compared: {reason}"));
        }
        notes
    }
}

/// 给一个工作负载分类。期望镜像取不到，或者仓库和平台的不同，都是判断不了。
pub(super) fn classify(workload: ManagedWorkload, env_hints: Vec<String>) -> Entry {
    let target = (!workload.desired_image.is_empty()).then_some(workload.desired_image.as_str());
    let (state, state_reason) = match classify_drift(&workload.image, target) {
        DriftClass::Aligned => (ReconcileWorkloadState::Current, None),
        DriftClass::DriftedPlatform if workload.running() => (ReconcileWorkloadState::Stale, None),
        DriftClass::DriftedPlatform => (ReconcileWorkloadState::StaleStopped, None),
        DriftClass::Foreign => (
            ReconcileWorkloadState::Unknown,
            Some(format!(
                "image repository differs from the platform image ({} vs {})",
                workload.image, workload.desired_image
            )),
        ),
        DriftClass::UnknownTarget => (
            ReconcileWorkloadState::Unknown,
            Some("platform image reference is missing".to_string()),
        ),
    };
    Entry {
        workload,
        state,
        state_reason,
        env_hints,
        env_unavailable: None,
    }
}

/// 计划里的顺序：先三类 agent 沙箱，再生产实例（重启会短暂不可用）；
/// 同一形态里按创建时间从旧到新，没有创建时间的排在最后。
pub(super) fn sort_entries(entries: &mut [Entry]) {
    entries.sort_by(|a, b| {
        rank(a.workload.kind)
            .cmp(&rank(b.workload.kind))
            .then_with(|| {
                a.workload
                    .created_at
                    .is_none()
                    .cmp(&b.workload.created_at.is_none())
            })
            .then_with(|| a.workload.created_at.cmp(&b.workload.created_at))
            .then_with(|| a.workload.name.cmp(&b.workload.name))
    });
}

/// K8s 的 StatefulSet 和 Docker 的容器都是 agent 沙箱，排在同一档。
fn rank(kind: WorkloadKind) -> u8 {
    match kind {
        WorkloadKind::StatefulSet | WorkloadKind::Container => 0,
        WorkloadKind::Deployment => 1,
    }
}

/// 范围内各服务类型当前配置的镜像。
pub(super) fn target_images(entries: &[Entry]) -> BTreeMap<String, String> {
    entries
        .iter()
        .filter(|entry| !entry.workload.desired_image.is_empty())
        .map(|entry| {
            (
                entry
                    .workload
                    .service_type
                    .container_family_key()
                    .to_string(),
                entry.workload.desired_image.clone(),
            )
        })
        .collect()
}

/// 条目的起点：盘点时的事实，动作和结局由 `action` 决定。
pub(super) fn item(
    entry: &Entry,
    action: ReconcileAction,
    busy: Option<ReconcileBusyState>,
) -> ReconcileItemRecord {
    ReconcileItemRecord {
        name: entry.workload.name.clone(),
        service_type: entry.workload.service_type.to_string(),
        kind: entry.workload.kind.as_str().to_string(),
        identifier: entry.workload.identifier.clone(),
        image: entry.workload.image.clone(),
        desired_image: entry.workload.desired_image.clone(),
        state: entry.state,
        state_reason: entry.state_reason.clone(),
        env_hints: entry.env_notes(),
        created_at: entry.workload.created_at,
        ready: entry.workload.is_ready(),
        claim: entry
            .workload
            .workspace
            .as_ref()
            .map(|binding| binding.claim.clone()),
        sub_paths: entry
            .workload
            .workspace
            .as_ref()
            .map(|binding| binding.sub_paths.clone())
            .unwrap_or_default(),
        mounts: entry
            .workload
            .data_mounts()
            .iter()
            .map(|mount| mount.describe())
            .collect(),
        action,
        outcome: action.outcome(),
        reason: None,
        busy,
        image_before: None,
        image_after: None,
        requests_changed: BTreeMap::new(),
        started_at: None,
        finished_at: None,
    }
}

fn skipped(
    entry: &Entry,
    action: ReconcileAction,
    reason: impl Into<String>,
) -> ReconcileItemRecord {
    let mut record = item(entry, action, None);
    record.reason = Some(reason.into());
    record
}

fn busy_state(verdict: &BusyVerdict) -> ReconcileBusyState {
    match verdict {
        BusyVerdict::Idle => ReconcileBusyState::Idle,
        BusyVerdict::Busy(_) => ReconcileBusyState::Busy,
        BusyVerdict::Unknown(_) => ReconcileBusyState::Unknown,
    }
}

/// 创建未满保护期。
pub(super) fn is_protected(
    workload: &ManagedWorkload,
    protection: chrono::Duration,
    now: DateTime<Utc>,
) -> bool {
    workload
        .created_at
        .is_some_and(|created| now.signed_duration_since(created) < protection)
}

/// 做出计划。`busy` 是盘点时查到的任务状态，按工作负载名取。
///
/// 返回的每个条目都带着动作：将要追平的是 `Reconcile`，结局先记 `Pending`；其余是各种跳过，
/// 原因写在 `reason` 里。达到 `limit` 之后没轮到的也记 `Reconcile` + `Pending`。
pub(super) fn plan(
    entries: &[Entry],
    options: &Options,
    busy: &BTreeMap<String, BusyVerdict>,
    protection: chrono::Duration,
    now: DateTime<Utc>,
) -> Vec<ReconcileItemRecord> {
    let mut budget = options.limit;
    let mut items = Vec::with_capacity(entries.len());
    for entry in entries {
        if !options.in_scope(&entry.workload) {
            continue;
        }
        if !options.identifiers.is_empty()
            && !options.identifiers.contains(&entry.workload.identifier)
        {
            items.push(skipped(
                entry,
                ReconcileAction::SkipNotSelected,
                "not listed in identifiers",
            ));
            continue;
        }
        if !options.needs(entry) {
            let (action, reason): (ReconcileAction, String) = match entry.state {
                ReconcileWorkloadState::Current => (
                    ReconcileAction::SkipAligned,
                    "image already matches the current configuration".to_string(),
                ),
                ReconcileWorkloadState::StaleStopped => {
                    (ReconcileAction::SkipStopped, NOT_RUNNING_REASON.to_string())
                }
                ReconcileWorkloadState::Unknown => (
                    ReconcileAction::SkipUnknownState,
                    entry
                        .state_reason
                        .clone()
                        .unwrap_or_else(|| "image state is unknown".to_string()),
                ),
                // `needs` 对 Stale 恒为真，走不到这里。
                ReconcileWorkloadState::Stale => (
                    ReconcileAction::SkipUnknownState,
                    "image state is unknown".to_string(),
                ),
            };
            items.push(skipped(entry, action, reason));
            continue;
        }
        if !entry.workload.running() {
            items.push(skipped(
                entry,
                ReconcileAction::SkipStopped,
                NOT_RUNNING_REASON,
            ));
            continue;
        }
        if let Some(volume) = entry.workload.anonymous_volumes().first() {
            items.push(skipped(
                entry,
                ReconcileAction::SkipAnonymousVolume,
                format!(
                    "the container has an anonymous volume at {}; Docker would give the rebuilt \
                     container a new empty volume and its data would not carry over",
                    volume.destination
                ),
            ));
            continue;
        }
        if is_protected(&entry.workload, protection, now) {
            items.push(skipped(
                entry,
                ReconcileAction::SkipProtected,
                format!("created less than {} seconds ago", protection.num_seconds()),
            ));
            continue;
        }
        if !entry.workload.is_ready() {
            let workload = &entry.workload;
            let reason = if workload.kind == WorkloadKind::Container {
                // 在跑但没就绪，只有三种可能：被暂停、在重启循环里、健康检查没过。
                "the container is running but not ready (paused, restarting or failing its health check)"
                    .to_string()
            } else if workload.ready_replicas < workload.replicas {
                format!(
                    "{} of {} replicas ready",
                    workload.ready_replicas, workload.replicas
                )
            } else {
                // 副本都就绪了，但还有按旧模板跑的：滚动没完成。
                format!(
                    "{} replicas ready but only {} built from the current template",
                    workload.replicas,
                    workload.updated_replicas.unwrap_or_default()
                )
            };
            items.push(skipped(entry, ReconcileAction::SkipNotReady, reason));
            continue;
        }
        let verdict = busy
            .get(entry.name())
            .cloned()
            .unwrap_or(BusyVerdict::Unknown(
                "task state was not probed".to_string(),
            ));
        if options.skip_busy {
            match &verdict {
                BusyVerdict::Busy(reason) => {
                    let mut record = skipped(entry, ReconcileAction::SkipBusy, reason);
                    record.busy = Some(ReconcileBusyState::Busy);
                    items.push(record);
                    continue;
                }
                BusyVerdict::Unknown(reason) => {
                    // 未知不等于没有任务。
                    let mut record = skipped(entry, ReconcileAction::SkipUnknownBusy, reason);
                    record.busy = Some(ReconcileBusyState::Unknown);
                    items.push(record);
                    continue;
                }
                BusyVerdict::Idle => {}
            }
        }
        let budget_left = budget.is_none_or(|left| left > 0);
        if !budget_left {
            items.push(item(
                entry,
                ReconcileAction::Reconcile,
                Some(busy_state(&verdict)),
            ));
            continue;
        }
        budget = budget.map(|left| left - 1);
        items.push(item(
            entry,
            ReconcileAction::Reconcile,
            Some(busy_state(&verdict)),
        ));
    }
    items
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
        ServiceType::Userapp => Some(RestartPodRequest {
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
            app_stage: Some("prod".to_string()),
        }),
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
        ServiceType::ComputerAgentRunner
        | ServiceType::ComputerNormalProject
        | ServiceType::WebAgentRunner => {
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
    }
}
