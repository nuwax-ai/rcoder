//! 受管 agent 工作负载的当前模板快照——`/computer/pod/restart-all` 的数据源。
//!
//! 运行时列出自己管理的工作负载（K8s 下为 StatefulSet，含已缩容到 0 的），给出
//! 模板里的镜像、limits/requests 与身份环境变量。哪些需要重启、怎么重启由调用方决定。

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use shared_types::{ServiceResourceLimits, ServiceType};

/// 模板里写进 agent 容器的身份环境变量名。
pub const IDENTITY_ENV_KEYS: [&str; 5] = [
    "PROJECT_ID",
    "USER_ID",
    "TENANT_ID",
    "SPACE_ID",
    "ISOLATION_TYPE",
];

/// 一个受管 agent 工作负载的当前模板。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedWorkload {
    /// 工作负载名（K8s：StatefulSet 名）。
    pub name: String,
    /// 对象的 UID（K8s：`metadata.uid`）。删掉重建的同名对象是一个新的 UID；
    /// 名字、身份和规格都可以原样不变，只有它能认出"换了实例"。
    pub uid: String,
    /// 容器族代表值（`rcoder.io/service-type` 标签）。
    pub service_type: ServiceType,
    /// `rcoder.io/identifier` 标签。
    pub identifier: String,
    pub replicas: i32,
    pub ready_replicas: i32,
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
    pub created_at: Option<DateTime<Utc>>,
}

impl ManagedWorkload {
    /// 模板镜像是否落后于当前配置。
    pub fn drifted(&self) -> bool {
        self.image != self.desired_image
    }

    /// 是否有副本在跑（replicas=0 的停止态不算）。
    pub fn running(&self) -> bool {
        self.replicas > 0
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
            service_type: ServiceType::ComputerAgentRunner,
            identifier: "7".into(),
            replicas,
            ready_replicas: 0,
            image: image.into(),
            desired_image: desired.into(),
            limits: BTreeMap::new(),
            requests: BTreeMap::new(),
            identity_env: BTreeMap::new(),
            created_at: None,
        }
    }

    #[test]
    fn drift_is_image_difference_and_running_means_replicas() {
        assert!(workload("runner:1", "runner:2", 1).drifted());
        assert!(!workload("runner:2", "runner:2", 1).drifted());
        assert!(workload("runner:1", "runner:2", 1).running());
        assert!(!workload("runner:1", "runner:2", 0).running());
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
