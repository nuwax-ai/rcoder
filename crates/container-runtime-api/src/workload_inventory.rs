//! 受管沙箱的当前快照——`/computer/pod/restart-all` 的数据源。
//!
//! 运行时列出自己管理的全部工作负载，给出镜像、limits/requests、身份环境变量和数据卷。
//! K8s 上是 StatefulSet（含已缩容到 0 的）和 Deployment，数据卷是 PVC；Docker Compose
//! 上是 rcoder 直接创建的容器，数据在主机目录或 Docker 卷里。两种形态折成同一个
//! [`ManagedWorkload`]：容器的"副本数"是在跑记 1、不在跑记 0。哪些需要追平、
//! 怎么重启由调用方决定。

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

/// 工作负载的形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadKind {
    StatefulSet,
    Deployment,
    /// Docker Compose 模式下 rcoder 直接管理的容器，没有控制器；重建就是换一个容器。
    Container,
}

impl WorkloadKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StatefulSet => "statefulset",
            Self::Deployment => "deployment",
            Self::Container => "container",
        }
    }

    /// 数据卷是不是 PersistentVolumeClaim。只有 K8s 上的工作负载才有 PVC 身份可查。
    pub fn has_persistent_volume_claims(self) -> bool {
        match self {
            Self::StatefulSet | Self::Deployment => true,
            Self::Container => false,
        }
    }
}

/// Docker 容器的一个挂载：主机目录或 Docker 卷挂进容器的某个路径。
///
/// Docker 没有 PVC 的 UID 可查，挂载源就是数据的身份：追平前后逐项比对，
/// 全部一致才说明新容器挂的还是原来的地方。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeMount {
    /// `bind`（主机目录）、`volume`（Docker 卷）或 `tmpfs`。
    pub kind: String,
    /// Docker 卷的卷名；其余挂载为空。
    pub name: String,
    /// 宿主机目录，或 Docker 卷在宿主机上的路径；`tmpfs` 为空。
    pub source: String,
    pub destination: String,
    pub read_write: bool,
    /// 容器的日志目录挂载：rcoder 每建一次容器就给它换一个新目录。日志不是沙箱数据，
    /// 核对"重建后数据还在原来的地方"时跳过它。
    pub log_directory: bool,
}

impl VolumeMount {
    /// 给人看的一行：`<类型>:<源> -> <容器内路径>`。
    pub fn describe(&self) -> String {
        format!("{}:{} -> {}", self.kind, self.source, self.destination)
    }

    /// 是不是匿名卷。Docker 给匿名卷起的名字就是 64 位十六进制的卷 ID。
    pub fn is_anonymous(&self) -> bool {
        self.kind == "volume"
            && self.name.len() == 64
            && self.name.bytes().all(|byte| byte.is_ascii_hexdigit())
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

/// 每次创建都会变、没有可比值的键。它们在期望模板里不出现，比较时跳过。
pub const PER_CREATION_ENV_KEYS: [&str; 1] = ["APP_CLI_DEPLOY_TOKEN"];

/// 期望模板里属于平台的环境变量：去掉身份变量，再去掉每次创建都会变的凭据。
/// 身份变量单独比（换了身份就是另一个沙箱），不进差异提示。
pub fn platform_env(env: BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut entries = env;
    for key in IDENTITY_ENV_KEYS {
        entries.remove(key);
    }
    for key in PER_CREATION_ENV_KEYS {
        entries.remove(key);
    }
    entries
}

/// 一个受管沙箱的当前快照。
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
    /// 模板里挂的 PVC。没有 PVC（含 Docker 容器）时为 `None`。
    pub workspace: Option<WorkspaceBinding>,
    /// Docker 容器的全部挂载，按容器内路径排好序。K8s 上的工作负载为空。
    pub mounts: Vec<VolumeMount>,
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
    /// Docker 容器没有滚动更新，就绪只看它自己：在跑、没暂停、健康检查通过。
    pub fn is_ready(&self) -> bool {
        self.running()
            && self.ready_replicas >= self.replicas
            && self
                .updated_replicas
                .is_none_or(|updated| updated >= self.replicas)
    }

    /// 数据卷是不是 PVC：只有 K8s 上的工作负载才有 claim 身份可查。
    /// Docker 容器的数据身份在 [`Self::mounts`] 里。
    pub fn has_persistent_volume_claims(&self) -> bool {
        self.kind.has_persistent_volume_claims()
    }

    /// 重启之后要不要等 agent 回答状态查询。computer 和 web 两类 agent 沙箱要：
    /// 容器起来不等于 agent 能用了。userapp 两类不要：它们的重启操作自己等到实例可用才成功。
    pub fn answers_status_queries(&self) -> bool {
        matches!(
            self.kind,
            WorkloadKind::StatefulSet | WorkloadKind::Container
        ) && (self.service_type.is_computer_family()
            || self.service_type == ServiceType::WebAgentRunner)
    }

    /// 重建后必须原样保留的挂载：Docker 容器的全部挂载，去掉每次重建都换新目录的
    /// 日志挂载。K8s 上的工作负载恒为空。
    pub fn data_mounts(&self) -> Vec<&VolumeMount> {
        self.mounts
            .iter()
            .filter(|mount| !mount.log_directory)
            .collect()
    }

    /// 重建会丢数据的匿名卷：Docker 重建容器时会给它换一个新的空卷，原来卷里的
    /// 数据不会跟过来。K8s 上的工作负载恒为空。
    pub fn anonymous_volumes(&self) -> Vec<&VolumeMount> {
        self.mounts
            .iter()
            .filter(|mount| mount.is_anonymous())
            .collect()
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
            // Docker 容器的 `memory_swap`：内存加 swap 的总上限。K8s 的 limits 没有这一项。
            swap: self
                .limits
                .get("swap")
                .and_then(|value| shared_types::parse_memory_quantity(value))
                .map(|bytes| bytes as f64),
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
            mounts: Vec::new(),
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
    fn only_agent_sandboxes_wait_for_the_agent_to_answer() {
        let mut workload = workload("repo/runner:1", "repo/runner:2", 1);
        assert!(workload.answers_status_queries(), "computer agent");
        workload.kind = WorkloadKind::Container;
        assert!(workload.answers_status_queries(), "Docker web agent");
        workload.service_type = ServiceType::UserappBuilder;
        assert!(
            !workload.answers_status_queries(),
            "the builder restart operation waits for readiness itself"
        );
        // K8s 上生产实例是 Deployment；Docker 上它和 agent 一样是普通容器，按服务类型区分。
        workload.kind = WorkloadKind::Deployment;
        workload.service_type = ServiceType::Userapp;
        assert!(!workload.answers_status_queries());
        assert!(workload.has_persistent_volume_claims());
        workload.kind = WorkloadKind::Container;
        assert!(
            !workload.answers_status_queries(),
            "a Docker production instance has no agent to answer"
        );
        assert!(!workload.has_persistent_volume_claims());
    }

    #[test]
    fn docker_swap_and_anonymous_volumes_are_recognized() {
        let bind = VolumeMount {
            kind: "bind".into(),
            name: String::new(),
            source: "/host/workspace".into(),
            destination: "/home/user".into(),
            read_write: true,
            log_directory: false,
        };
        let named = VolumeMount {
            kind: "volume".into(),
            name: "rcoder_cache".into(),
            source: "/var/lib/docker/volumes/rcoder_cache/_data".into(),
            destination: "/cache".into(),
            read_write: true,
            log_directory: false,
        };
        let anonymous = VolumeMount {
            kind: "volume".into(),
            name: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            source: "/var/lib/docker/volumes/0123456789abcdef/_data".into(),
            destination: "/data".into(),
            read_write: true,
            log_directory: false,
        };
        assert!(!bind.is_anonymous());
        assert!(!named.is_anonymous(), "a chosen name is not anonymous");
        assert!(anonymous.is_anonymous());
        assert_eq!(bind.describe(), "bind:/host/workspace -> /home/user");

        let logs = VolumeMount {
            kind: "bind".into(),
            name: String::new(),
            source: "/host/logs/container/runner-20261223-1200".into(),
            destination: "/app/container-logs".into(),
            read_write: true,
            log_directory: true,
        };
        let limits: BTreeMap<String, String> = [
            ("memory".to_string(), "4Gi".to_string()),
            ("swap".to_string(), "8Gi".to_string()),
            ("cpu".to_string(), "2".to_string()),
        ]
        .into_iter()
        .collect();
        let current = ManagedWorkload {
            limits,
            mounts: vec![named, anonymous, bind, logs],
            ..workload("runner:1", "runner:2", 1)
        };
        assert_eq!(
            current.resource_limits().swap,
            Some(8.0 * 1024.0 * 1024.0 * 1024.0)
        );
        // 没有 swap 这一项时是 None：K8s 的 limits 从不带它。
        assert_eq!(
            workload("runner:1", "runner:2", 1).resource_limits().swap,
            None
        );
        let anonymous = current.anonymous_volumes();
        assert_eq!(anonymous.len(), 1);
        assert_eq!(anonymous[0].destination, "/data");
        assert!(
            workload("runner:1", "runner:2", 1)
                .anonymous_volumes()
                .is_empty()
        );
        // 数据挂载不含每次重建都换新目录的日志挂载，匿名卷照常算在里面（由调用方拦）。
        let data: Vec<&str> = current
            .data_mounts()
            .iter()
            .map(|mount| mount.destination.as_str())
            .collect();
        assert_eq!(data, vec!["/cache", "/data", "/home/user"]);
    }

    #[test]
    fn platform_env_drops_identity_and_per_creation_keys_only() {
        let env: BTreeMap<String, String> = [
            ("PROJECT_ID".to_string(), "p1".to_string()),
            ("USER_ID".to_string(), "u1".to_string()),
            ("APP_CLI_DEPLOY_TOKEN".to_string(), "secret".to_string()),
            ("RUST_LOG".to_string(), "info".to_string()),
        ]
        .into_iter()
        .collect();

        let platform = platform_env(env);

        assert_eq!(
            platform.keys().cloned().collect::<Vec<_>>(),
            vec!["RUST_LOG"]
        );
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
        assert_eq!(WorkloadKind::Container.as_str(), "container");
        assert!(WorkloadKind::StatefulSet.has_persistent_volume_claims());
        assert!(WorkloadKind::Deployment.has_persistent_volume_claims());
        assert!(
            !WorkloadKind::Container.has_persistent_volume_claims(),
            "a Docker container has no PersistentVolumeClaim to look up"
        );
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
