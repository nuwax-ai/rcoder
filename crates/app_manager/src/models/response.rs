//! 应用管理响应模型

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use container_runtime_api::AppPortStatus;

use super::commons::{AccessInfo, AppStatus, ResourceLimits};

/// 条件（K8s conditions 风格，read 时由 DeploymentStatus 派生，用于诊断）
///
/// 与 headline 的 [`AppStatus`] 同源派生、不矛盾：`status` 给 Java 做状态机判断，
/// `conditions[]` 给人/前端做细粒度诊断（如区分 CrashLoopBackOff vs ImagePullBackOff）。
/// `last_transition_time` 在无状态下不持久追踪，通常为 `None`。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
pub struct Condition {
    /// 条件类型：Ready / Available / Progressing / Error
    #[serde(rename = "type")]
    pub r#type: String,
    /// True / False / Unknown
    pub status: String,
    /// 简短机器码（原因）：CrashLoopBackOff / ImagePullBackOff / ScaledDown / Starting ...
    pub reason: Option<String>,
    /// 人读描述
    pub message: Option<String>,
    /// 最近一次状态变迁时间（RFC3339）；无状态下通常为 None
    pub last_transition_time: Option<String>,
}

/// 应用信息
///
/// 仅在 `create_app` 时返回完整字段（rcoder 此时持有请求参数）。
/// 后续读路径（get/start/stop/restart）返回 [`AppRuntimeInfo`]——rcoder 是无状态的应用
/// pod 引擎，业务元数据（name/image/command/env 等）由调用方（Java）持久化。
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AppInfo {
    /// 应用 ID
    pub app_id: String,
    /// 应用名称
    pub name: String,
    /// 应用状态（枚举：`created` 已创建 / `starting` 启动中 / `running` 运行 / `stopped` 已停止 / `error` 异常）
    pub status: AppStatus,
    /// 阶段附加信息（phase=Error 时为失败原因，如 CrashLoopBackOff）
    pub message: Option<String>,
    /// 容器镜像
    pub image: String,
    /// 启动命令
    pub command: Vec<String>,
    /// 副本数
    pub replicas: u32,
    /// 访问信息
    pub access: AccessInfo,
    /// 健康信息
    pub health: HealthInfo,
    /// 资源限制
    pub resources: Option<ResourceLimits>,
    /// 环境变量
    pub env: HashMap<String, String>,
    /// 创建时间（RFC3339）
    pub created_at: String,
    /// 更新时间（RFC3339）
    pub updated_at: String,
}

/// 应用运行时信息（rcoder 实时从集群查询）
///
/// 只含运行时字段（phase/副本/Pod IP/端口状态/访问地址），**不含业务元数据**。
/// 由 [`crate::service::AppService`] 调用 `ContainerRuntime::get_deployment_status` /
/// `list_deployments` 实时组装，rcoder 重启后仍可查询（真正无状态）。
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AppRuntimeInfo {
    /// 应用 ID
    pub app_id: String,
    /// 应用状态（由运行时 phase 映射；枚举：`created` / `starting` / `running` / `stopped` / `error`）
    pub status: AppStatus,
    /// 运行时阶段原始值：Running/Stopped/Starting/Error 等
    pub phase: String,
    /// 阶段附加信息（phase=Error 时为失败原因，如 CrashLoopBackOff / 容器退出码）
    pub message: Option<String>,
    /// 期望副本数
    pub replicas: i32,
    /// 就绪副本数
    pub ready_replicas: i32,
    /// 重启次数
    pub restart_count: u32,
    /// Pod IP（K8s）/ 容器 IP（Docker）
    pub pod_ip: Option<String>,
    /// 所在节点（仅 K8s）
    pub node: Option<String>,
    /// 启动时间（RFC3339）
    pub started_at: Option<String>,
    /// 端口运行时状态（含实际分配的对外端口：K8s NodePort / Docker host_port）
    pub ports: Vec<AppPortStatus>,
    /// 访问信息
    pub access: AccessInfo,
    /// 诊断条件（read 时由 DeploymentStatus 派生，见 [`Condition`]）
    pub conditions: Vec<Condition>,
    /// 乐观锁用（K8s Deployment.resourceVersion；Docker=None）。
    /// update/delete 时作为 `expected_resource_version` 传入校验。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_version: Option<String>,
    /// 健康信息（由 build_runtime_info 经 health_from_status 统一派生；消除 handler 重复派生）
    pub health: HealthInfo,
    /// 是否参与闲置自动回收（None=旧 app/未知；Some(false)=付费永不回收）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recycle_enabled: Option<bool>,
    /// 闲置回收阈值秒数（per-app 覆盖；None=用全局配置）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_timeout_seconds: Option<u64>,
    /// scale0 时是否允许流量自动唤醒。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wake_on_traffic: Option<bool>,
    /// Deployment 创建时间（RFC3339）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
}

impl AppRuntimeInfo {
    /// 运行容器的实例 IP（日志/文件/PG 命令的共用定位口径）：Pod 已调度即有值，
    /// **未就绪、启动中、已失败**（Pod Running 但容器 0/1）都算容器在跑；
    /// 已停止或尚未拿到 IP 时为 None。不触发唤醒、不登记操作。
    pub fn running_instance_ip(&self) -> Option<&str> {
        if matches!(self.status, AppStatus::Stopped) {
            return None;
        }
        self.pod_ip
            .as_deref()
            .map(str::trim)
            .filter(|ip| !ip.is_empty())
            .or_else(|| {
                self.health
                    .instance
                    .as_ref()
                    .map(|instance| instance.ip.trim())
                    .filter(|ip| !ip.is_empty())
            })
    }
}

/// 入口唤醒（[`crate::AppServiceTrait::wake_prod_entry`]）的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProdEntryWake {
    /// 运行容器入口可用（入口基址 `http://` + 按运行形态解析的拨号地址）。
    Running(String),
    /// 唤醒没有带来可用的入口。
    Setback(shared_types::WakeSetback),
}

/// 健康信息
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct HealthInfo {
    /// 健康状态：Running/Starting/Unhealthy 等
    pub status: String,
    /// 实例信息（Pod 详情）
    pub instance: Option<InstanceInfo>,
    /// Probe 探针结果
    pub probes: Option<ProbeInfo>,
}

/// 实例信息
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct InstanceInfo {
    /// 实例名称（Pod 名）
    pub name: String,
    /// 运行阶段
    pub phase: String,
    /// 是否就绪
    pub ready: bool,
    /// 重启次数
    pub restart_count: u32,
    /// 所在节点
    pub node: String,
    /// Pod IP
    pub ip: String,
    /// 启动时间（RFC3339）
    pub started_at: Option<String>,
}

/// Probe 信息
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ProbeInfo {
    /// Liveness 探针状态
    pub liveness: ProbeStatus,
    /// Readiness 探针状态
    pub readiness: ProbeStatus,
}

/// Probe 状态
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ProbeStatus {
    /// 探针结果
    pub status: String,
    /// 最近检查时间（RFC3339）
    pub last_checked: Option<String>,
}

/// 资源使用
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct ResourceStats {
    /// CPU 使用
    pub cpu: CpuStats,
    /// 内存使用
    pub memory: MemoryStats,
    /// 网络使用
    pub network: NetworkStats,
    /// 重启次数
    pub restart_count: u32,
}

/// CPU 使用统计
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct CpuStats {
    /// CPU 使用率 (0-100)
    pub usage_percent: f64,
    /// CPU 使用核数
    pub usage_cores: f64,
    /// CPU 限制核数
    pub limit_cores: f64,
}

/// 内存使用统计
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct MemoryStats {
    /// 内存使用（字节）
    pub usage_bytes: u64,
    /// 内存使用率 (0-100)
    pub usage_percent: f64,
    /// 内存限制（字节）
    pub limit_bytes: u64,
}

/// 网络使用统计
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct NetworkStats {
    /// 网络接收字节数
    pub rx_bytes: u64,
    /// 网络发送字节数
    pub tx_bytes: u64,
}

/// 分页响应
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PaginatedResponse<T> {
    /// 数据条目
    pub items: Vec<T>,
    /// 分页信息
    pub pagination: Pagination,
}

/// 分页信息
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct Pagination {
    /// 当前页码
    pub page: u32,
    /// 每页数量
    pub page_size: u32,
    /// 总条目数
    pub total: u64,
    /// 总页数
    pub total_pages: u32,
}

/// 文件上传结果
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UploadResult {
    /// 文件路径（单文件=target；压缩包=解压目录，app 根相对）
    pub file_path: String,
    /// 文件大小（字节；单文件=文件大小，压缩包=压缩包大小）
    pub file_size: u64,
    /// 上传时间（RFC3339）
    pub uploaded_at: String,
    /// 压缩包解压文件数（仅压缩包上传时返回；单文件为 None）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extracted_count: Option<usize>,
}

/// 文件信息
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FileInfo {
    /// 文件路径（app 根相对）
    pub path: String,
    /// 文件大小（字节）
    pub size: u64,
    /// 是否目录
    pub is_dir: bool,
    /// 最后修改时间（RFC3339）
    pub modified_at: String,
}

#[cfg(test)]
mod running_instance_ip_tests {
    use super::*;

    /// 只填与实例定位有关的字段，其余取可反序列化的最小值。
    fn runtime(status: &str, pod_ip: Option<&str>, instance_ip: Option<&str>) -> AppRuntimeInfo {
        let instance = instance_ip.map(|ip| {
            serde_json::json!({
                "name": "rcoder-app-appx",
                "phase": "Running",
                "ready": false,
                "restart_count": 0,
                "node": "node-1",
                "ip": ip,
                "started_at": null,
            })
        });
        serde_json::from_value(serde_json::json!({
            "app_id": "appx",
            "status": status,
            "phase": "Running",
            "message": null,
            "replicas": 1,
            "ready_replicas": 0,
            "restart_count": 0,
            "pod_ip": pod_ip,
            "node": null,
            "started_at": null,
            "ports": [],
            "access": {
                "external": {"http": null, "tcp": []},
                "internal": {"domain": "svc.ns.svc.cluster.local", "short_domain": "svc.ns", "ports": []}
            },
            "conditions": [],
            "health": {"status": "Running", "instance": instance, "probes": null}
        }))
        .expect("runtime info deserializes")
    }

    /// (status, pod_ip, health.instance.ip, 期望)：容器在跑即取值（未就绪/启动中/
    /// 已失败都算），stopped 即使残留 IP 也算不在跑；pod_ip 优先，缺失或空白时
    /// 回退到 health.instance.ip，并去掉首尾空白。
    #[test]
    fn running_instance_ip_requires_a_running_workload_and_prefers_pod_ip() {
        let cases = [
            (
                "running",
                Some("10.0.0.1"),
                Some("10.0.0.9"),
                Some("10.0.0.1"),
            ),
            ("starting", Some("10.0.0.2"), Some(""), Some("10.0.0.2")),
            ("error", Some("10.0.0.3"), None, Some("10.0.0.3")),
            ("created", Some("10.0.0.4"), None, Some("10.0.0.4")),
            ("running", None, Some("10.0.0.5"), Some("10.0.0.5")),
            ("running", Some(""), Some("10.0.0.6"), Some("10.0.0.6")),
            ("running", Some("  "), Some(" 10.0.0.7 "), Some("10.0.0.7")),
            ("running", None, Some(""), None),
            ("running", None, None, None),
            ("stopped", Some("10.0.0.8"), Some("10.0.0.8"), None),
            ("stopped", None, Some("10.0.0.9"), None),
        ];
        for (status, pod_ip, instance_ip, expected) in cases {
            assert_eq!(
                runtime(status, pod_ip, instance_ip).running_instance_ip(),
                expected,
                "status={status} pod_ip={pod_ip:?} instance_ip={instance_ip:?}"
            );
        }
    }
}
