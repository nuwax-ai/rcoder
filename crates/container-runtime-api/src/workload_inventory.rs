//! 受管 agent 工作负载的当前模板快照——`/computer/pod/restart-all` 的数据源。
//!
//! 运行时列出自己管理的工作负载（K8s 下为 StatefulSet，含已缩容到 0 的），给出
//! 模板里的镜像、limits/requests 与身份环境变量。哪些需要重启、怎么重启由调用方决定。

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use shared_types::{ServiceResourceLimits, ServiceType};

use crate::{DriftClass, classify_drift};

/// 模板里写进 agent 容器的身份环境变量名。
pub const IDENTITY_ENV_KEYS: [&str; 5] = [
    "PROJECT_ID",
    "USER_ID",
    "TENANT_ID",
    "SPACE_ID",
    "ISOLATION_TYPE",
];

/// 工作负载的控制器形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadKind {
    StatefulSet,
    Deployment,
}

impl WorkloadKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StatefulSet => "statefulset",
            Self::Deployment => "deployment",
        }
    }
}

/// 模板里挂的数据卷：PVC claim，以及指向它的全部 subPath 挂载。
///
/// 共享卷的沙箱靠 subPath 区分各自目录，builder 在同一个 claim 上有四个
/// subPath 挂载。追平前后要求两者都不变。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceBinding {
    pub claim: String,
    /// 排好序的 subPath，整卷挂载时为空。
    pub sub_paths: Vec<String>,
}

/// PVC 的身份。删掉重建的同名 PVC 是另一个 UID。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeIdentity {
    pub uid: String,
    pub created_at: DateTime<Utc>,
}

/// 平台派生环境变量的差异，只作提示。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvDrift {
    /// 期望有、现有没有的键。
    pub missing: BTreeMap<String, String>,
    /// 两边都有但值不同的键。
    pub changed: BTreeMap<String, EnvValueChange>,
}

/// 一个环境变量从什么变成什么。`None` 表示没有值或值为空。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvValueChange {
    pub current: Option<String>,
    pub desired: Option<String>,
}

impl EnvDrift {
    pub fn is_empty(&self) -> bool {
        self.missing.is_empty() && self.changed.is_empty()
    }

    /// 给人看的差异清单，只有键名。环境变量的值不写进去：它会进操作记录和日志，
    /// 平台注入的环境变量里可能有凭据。和 builder 模板校验的写法一致（只列差异键）。
    pub fn hints(&self) -> Vec<String> {
        let missing = self.missing.keys().map(|name| format!("missing {name}"));
        let changed = self.changed.keys().map(|name| format!("{name} differs"));
        missing.chain(changed).collect()
    }
}

/// 逐项比较期望的平台环境变量和现有模板。只看期望侧：期望没有、现有的键
/// 不算差异（builder 模板允许保留应用自己的条目）。空值和没有值视为相同。
fn present(raw: Option<&String>) -> Option<&str> {
    raw.map(String::as_str).filter(|value| !value.is_empty())
}

pub fn env_drift(
    existing: &BTreeMap<String, String>,
    desired: &BTreeMap<String, String>,
) -> EnvDrift {
    let mut drift = EnvDrift::default();
    for (name, wanted) in desired {
        match existing.get(name) {
            Some(current) if present(Some(current)) == present(Some(wanted)) => {}
            Some(current) => {
                drift.changed.insert(
                    name.clone(),
                    EnvValueChange {
                        current: present(Some(current)).map(ToOwned::to_owned),
                        desired: present(Some(wanted)).map(ToOwned::to_owned),
                    },
                );
            }
            None => {
                if present(Some(wanted)).is_some() {
                    drift.missing.insert(name.clone(), wanted.clone());
                }
            }
        }
    }
    drift
}

/// 一个受管 agent 工作负载的当前模板。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedWorkload {
    /// 工作负载名（K8s：StatefulSet 或 Deployment 名）。
    pub name: String,
    /// 对象的 UID（K8s：`metadata.uid`）。删掉重建的同名对象是一个新的 UID；
    /// 名字、身份和规格都可以原样不变，只有它能认出"换了实例"。
    pub uid: String,
    /// 控制器形态。
    pub kind: WorkloadKind,
    /// 容器族代表值（`rcoder.io/service-type` 标签）。
    pub service_type: ServiceType,
    /// `rcoder.io/identifier` 标签。
    pub identifier: String,
    pub replicas: i32,
    pub ready_replicas: i32,
    /// 按当前模板建出来的副本数（`status.updatedReplicas`）。比 `replicas` 小说明
    /// 滚动更新还没完成，虽然有副本就绪，也不算就绪。状态里没有这一项时为 `None`。
    pub updated_replicas: Option<i32>,
    /// 模板里 agent 容器的镜像。
    pub image: String,
    /// 该服务类型在运行时当前配置下的镜像。
    pub desired_image: String,
    /// agent 容器的 `resources.limits`。
    pub limits: BTreeMap<String, String>,
    /// agent 容器的 `resources.requests`。
    pub requests: BTreeMap<String, String>,
    /// 模板里 agent 容器的身份环境变量（见 [`IDENTITY_ENV_KEYS`]）。
    pub identity_env: BTreeMap<String, String>,
    /// 模板里 agent 容器的字面值环境变量。`valueFrom` 的条目不在此列。
    pub env: BTreeMap<String, String>,
    /// 模板里挂的 PVC。没有 PVC 时为 `None`。
    pub workspace: Option<WorkspaceBinding>,
    pub created_at: Option<DateTime<Utc>>,
}

impl ManagedWorkload {
    /// 镜像是否落后：和期望镜像同仓库、但不是同一个字符串。
    ///
    /// 仓库不同不算落后（见 [`classify_drift`]）；期望镜像取不到时也不算，
    /// 由调用方按 `unknown` 处理。
    pub fn drifted(&self) -> bool {
        classify_drift(&self.image, Some(&self.desired_image)) == DriftClass::DriftedPlatform
    }

    /// 是否有副本在跑（replicas=0 的停止态不算）。
    pub fn running(&self) -> bool {
        self.replicas > 0
    }

    /// 是否就绪：有副本在跑、全部就绪，并且没有还在按旧模板跑的副本。
    pub fn is_ready(&self) -> bool {
        self.running()
            && self.ready_replicas >= self.replicas
            && self
                .updated_replicas
                .is_none_or(|updated| updated >= self.replicas)
    }

    /// 从现有 limits 反推出创建请求用的资源限制，字段一一对应；读不出来的留 `None`，
    /// 由调用方按配置补默认值后再用 [`AgentContainerRuntime::verify_preserved_limits`] 预演。
    pub fn resource_limits(&self) -> ServiceResourceLimits {
        ServiceResourceLimits {
            memory: self
                .limits
                .get("memory")
                .and_then(|value| shared_types::parse_memory_quantity(value))
                .map(|bytes| bytes as f64),
            cpu: self
                .limits
                .get("cpu")
                .and_then(|value| shared_types::parse_cpu_quantity(value)),
            swap: None,
            storage_size: None,
            ephemeral_storage_limit: self.limits.get("ephemeral-storage").cloned(),
        }
    }
}

/// 两张资源表在数值上是否逐项相等（`8Gi` 与 `8589934592` 相等）。
pub fn resource_maps_equal(
    left: &BTreeMap<String, String>,
    right: &BTreeMap<String, String>,
) -> bool {
    left.len() == right.len()
        && left.iter().all(|(key, value)| {
            right
                .get(key)
                .is_some_and(|other| quantity_equal(key, value, other))
        })
}

/// 两张资源表之间数值有变化的项，值写成 `<旧> -> <新>`；缺失的一侧记作 `-`。
pub fn resource_map_changes(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut keys: Vec<&String> = before.keys().chain(after.keys()).collect();
    keys.sort_unstable();
    keys.dedup();
    keys.into_iter()
        .filter_map(|key| {
            let old = before.get(key).map(String::as_str).unwrap_or("-");
            let new = after.get(key).map(String::as_str).unwrap_or("-");
            let changed = match (before.get(key), after.get(key)) {
                (Some(old), Some(new)) => !quantity_equal(key, old, new),
                (None, None) => false,
                _ => true,
            };
            changed.then(|| (key.clone(), format!("{old} -> {new}")))
        })
        .collect()
}

fn quantity_equal(kind: &str, left: &str, right: &str) -> bool {
    if kind == "cpu" {
        match (
            shared_types::parse_cpu_quantity(left),
            shared_types::parse_cpu_quantity(right),
        ) {
            (Some(left), Some(right)) => (left - right).abs() <= left.abs().max(right.abs()) * 1e-9,
            _ => left == right,
        }
    } else if let (Some(left), Some(right)) = (
        shared_types::parse_memory_quantity(left),
        shared_types::parse_memory_quantity(right),
    ) {
        left == right
    } else {
        left == right
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workload(image: &str, desired: &str, replicas: i32) -> ManagedWorkload {
        ManagedWorkload {
            name: "runner".into(),
            uid: "uid-runner".into(),
            kind: WorkloadKind::StatefulSet,
            service_type: ServiceType::ComputerAgentRunner,
            identifier: "7".into(),
            replicas,
            ready_replicas: 0,
            updated_replicas: None,
            image: image.into(),
            desired_image: desired.into(),
            limits: BTreeMap::new(),
            requests: BTreeMap::new(),
            identity_env: BTreeMap::new(),
            env: BTreeMap::new(),
            workspace: None,
            created_at: None,
        }
    }

    #[test]
    fn drift_is_image_difference_and_running_means_replicas() {
        assert!(workload("repo/runner:1", "repo/runner:2", 1).drifted());
        assert!(!workload("repo/runner:2", "repo/runner:2", 1).drifted());
        assert!(workload("repo/runner:1", "repo/runner:2", 1).running());
        assert!(!workload("repo/runner:1", "repo/runner:2", 0).running());
    }

    #[test]
    fn ready_requires_every_replica_ready_and_current() {
        let mut current = workload("repo/runner:2", "repo/runner:2", 2);
        current.ready_replicas = 2;
        assert!(
            current.is_ready(),
            "no updated_replicas in the status: readiness is enough"
        );
        current.updated_replicas = Some(1);
        assert!(
            !current.is_ready(),
            "one replica still runs the previous template"
        );
        current.updated_replicas = Some(2);
        assert!(current.is_ready());
        current.ready_replicas = 1;
        assert!(!current.is_ready());
        current.replicas = 0;
        current.ready_replicas = 0;
        current.updated_replicas = Some(0);
        assert!(!current.is_ready(), "a stopped workload is not ready");
    }

    #[test]
    fn a_foreign_repository_or_a_missing_target_is_not_drift() {
        assert!(!workload("other/runner:1", "repo/runner:2", 1).drifted());
        assert!(!workload("repo/runner:1", "", 1).drifted());
    }

    #[test]
    fn env_drift_reports_missing_and_changed_desired_keys_only() {
        let existing: BTreeMap<String, String> = [
            ("SAME".to_string(), "1".to_string()),
            ("CHANGED".to_string(), "old".to_string()),
            ("EMPTY_NOW".to_string(), String::new()),
            ("UNSET_NOW".to_string(), String::new()),
            ("EXTRA".to_string(), "keep".to_string()),
        ]
        .into_iter()
        .collect();
        let desired: BTreeMap<String, String> = [
            ("SAME".to_string(), "1".to_string()),
            ("CHANGED".to_string(), "new".to_string()),
            ("EMPTY_NOW".to_string(), String::new()),
            ("UNSET_NOW".to_string(), "value".to_string()),
            ("MISSING".to_string(), "wanted".to_string()),
            ("WANTED_EMPTY".to_string(), String::new()),
        ]
        .into_iter()
        .collect();

        let drift = env_drift(&existing, &desired);

        assert_eq!(
            drift.changed.keys().cloned().collect::<Vec<_>>(),
            vec!["CHANGED".to_string(), "UNSET_NOW".to_string()]
        );
        assert_eq!(
            drift.missing.keys().cloned().collect::<Vec<_>>(),
            vec!["MISSING".to_string()]
        );
        assert_eq!(
            drift.hints(),
            vec![
                "missing MISSING".to_string(),
                "CHANGED differs".to_string(),
                "UNSET_NOW differs".to_string(),
            ]
        );
        assert!(env_drift(&existing, &existing).is_empty());
    }

    #[test]
    fn workload_kind_has_stable_names() {
        assert_eq!(WorkloadKind::StatefulSet.as_str(), "statefulset");
        assert_eq!(WorkloadKind::Deployment.as_str(), "deployment");
    }

    #[test]
    fn resource_limits_come_from_the_limit_entries_only() {
        let mut limits = BTreeMap::new();
        limits.insert("cpu".to_string(), "2".to_string());
        limits.insert("memory".to_string(), "8Gi".to_string());
        limits.insert("ephemeral-storage".to_string(), "10Gi".to_string());
        limits.insert("hugepages-2Mi".to_string(), "1Gi".to_string());
        let current = ManagedWorkload {
            limits,
            requests: [("memory".to_string(), "1Gi".to_string())]
                .into_iter()
                .collect(),
            ..workload("runner:1", "runner:2", 1)
        };

        let limits = current.resource_limits();

        assert_eq!(limits.cpu, Some(2.0));
        assert_eq!(limits.memory, Some(8.0 * 1024.0 * 1024.0 * 1024.0));
        assert_eq!(limits.ephemeral_storage_limit.as_deref(), Some("10Gi"));
        assert_eq!(limits.swap, None);
        assert_eq!(limits.storage_size, None);
    }

    #[test]
    fn unparseable_limit_entries_are_left_unset() {
        let current = ManagedWorkload {
            limits: [
                ("cpu".to_string(), "plenty".to_string()),
                ("memory".to_string(), "big".to_string()),
            ]
            .into_iter()
            .collect(),
            ..workload("runner:1", "runner:2", 1)
        };

        let limits = current.resource_limits();

        assert_eq!(limits.cpu, None);
        assert_eq!(limits.memory, None);
    }

    #[test]
    fn resource_tables_compare_by_value_not_spelling() {
        let left: BTreeMap<String, String> = [
            ("cpu".to_string(), "2".to_string()),
            ("memory".to_string(), "8192Mi".to_string()),
        ]
        .into_iter()
        .collect();
        let right: BTreeMap<String, String> = [
            ("cpu".to_string(), "2000m".to_string()),
            ("memory".to_string(), "8Gi".to_string()),
        ]
        .into_iter()
        .collect();
        assert!(resource_maps_equal(&left, &right));

        let mut fewer = right.clone();
        fewer.remove("cpu");
        assert!(!resource_maps_equal(&left, &fewer));
        let mut other_cpu = right.clone();
        other_cpu.insert("cpu".to_string(), "1".to_string());
        assert!(!resource_maps_equal(&left, &other_cpu));
    }

    #[test]
    fn changes_report_only_entries_whose_value_moved() {
        let before: BTreeMap<String, String> = [
            ("cpu".to_string(), "50m".to_string()),
            ("memory".to_string(), "64Mi".to_string()),
            ("ephemeral-storage".to_string(), "512Mi".to_string()),
            ("hugepages-2Mi".to_string(), "1Gi".to_string()),
        ]
        .into_iter()
        .collect();
        let after: BTreeMap<String, String> = [
            ("cpu".to_string(), "50m".to_string()),
            ("memory".to_string(), "1Gi".to_string()),
            ("ephemeral-storage".to_string(), "512Mi".to_string()),
        ]
        .into_iter()
        .collect();

        let changes = resource_map_changes(&before, &after);

        assert_eq!(changes["memory"], "64Mi -> 1Gi");
        assert_eq!(changes["hugepages-2Mi"], "1Gi -> -");
        assert_eq!(changes.len(), 2);
        assert!(resource_map_changes(&before, &before).is_empty());
    }
}
