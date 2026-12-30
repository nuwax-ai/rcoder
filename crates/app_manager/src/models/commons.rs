//! 共享数据类型与枚举（请求/响应两侧均引用，独立成模块避免循环依赖）

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// 资源限制
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ResourceLimits {
    /// CPU: "1", "500m", "0.5"
    pub cpu: Option<String>,
    /// 内存: "512Mi", "1Gi"
    pub memory: Option<String>,
    /// 存储: "100Gi"（仅 K8s 有效，per-app PVC 容量）。create=首次容量（缺省
    /// 100Gi）；update=扩容目标（**仅扩不缩**，缩容请求返回 400；在线生效不
    /// 重建 Pod）。与 ephemeral_storage 解耦，不影响临时盘上限。Docker 模式
    /// 无 PVC 容量语义（no-op）
    pub storage: Option<String>,
    /// 临时存储限制（overlay 可写层，K8s ephemeral-storage）
    /// 未指定时默认 50Gi（与 PVC storage 解耦）
    pub ephemeral_storage: Option<String>,
}

impl ResourceLimits {
    /// 将请求级 `ServiceResourceLimits`（`x-resource-*` header / `/computer/pod/ensure`
    /// 的 `resource_limits`）转换为 Userapp 业务容器资源模型。
    ///
    /// 字段映射：`cpu`（核数 → 十进制字符串）、`memory`（字节 → 整数字节 quantity）、
    /// `storage_size` → `storage`、`ephemeral_storage_limit` → `ephemeral_storage`。
    /// Userapp 资源模型没有 swap 字段，swap 不参与业务容器资源写入。
    pub fn from_service_limits(limits: &shared_types::ServiceResourceLimits) -> Self {
        Self {
            cpu: limits.cpu.map(|cpu| format!("{cpu}")),
            memory: limits.memory.map(|bytes| format!("{bytes:.0}")),
            storage: limits.storage_size.clone(),
            ephemeral_storage: limits.ephemeral_storage_limit.clone(),
        }
    }

    /// 是否没有任何可应用字段（例如只携带 swap 的 header）。
    pub fn is_empty(&self) -> bool {
        self.cpu.is_none()
            && self.memory.is_none()
            && self.storage.is_none()
            && self.ephemeral_storage.is_none()
    }
}

/// 合并请求体显式 `resources` 与 `x-resource-*` header 派生的资源限制：
/// 请求体显式字段优先，header 仅填充请求体缺失字段。
pub fn merge_header_resource_limits(
    body: Option<ResourceLimits>,
    header: Option<ResourceLimits>,
) -> Option<ResourceLimits> {
    match (body, header) {
        (None, None) => None,
        (Some(body), None) => Some(body),
        (None, Some(header)) => Some(header),
        (Some(body), Some(header)) => Some(ResourceLimits {
            cpu: body.cpu.or(header.cpu),
            memory: body.memory.or(header.memory),
            storage: body.storage.or(header.storage),
            ephemeral_storage: body.ephemeral_storage.or(header.ephemeral_storage),
        }),
    }
}

/// 合并请求体与 header 资源限制，并返回 `storage` 是否仅来自 header。
///
/// header 派生的 `storage` 是“只扩不缩”的目标：缩小时视为 no-op，不因权限
/// 收敛阻塞应用启动/更新；请求体显式 `resources.storage` 仍保持既有缩容 400 语义。
pub fn merge_request_resource_limits(
    body: Option<&ResourceLimits>,
    header: Option<&ResourceLimits>,
) -> (Option<ResourceLimits>, bool) {
    let storage_from_header = body.and_then(|value| value.storage.as_ref()).is_none()
        && header.and_then(|value| value.storage.as_ref()).is_some();
    (
        merge_header_resource_limits(body.cloned(), header.cloned()),
        storage_from_header,
    )
}

/// 端口配置
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PortConfig {
    /// 端口名称: "http", "postgres"
    pub name: String,
    /// 容器端口
    pub port: u16,
    /// 暴露类型（枚举：`http` HTTP 访问 / `tcp` TCP 直连）
    pub expose_type: ExposeType,
    /// [HTTP 端口] 是否 strip `/apps/{app_id}` 前缀（EG URLRewrite）。
    /// - `None`/`true`（默认）：EG strip 前缀，后端收到 `/api`（与 Docker Pingora 一致）
    /// - `false`：保留完整路径 `/apps/{id}/api`，由 app 自行处理
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strip_prefix: Option<bool>,
}

/// 暴露类型
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ExposeType {
    /// HTTP 服务（通过 Gateway）
    Http,
    /// TCP 服务（通过 NodePort）
    Tcp,
}

/// 健康检查配置
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct HealthCheckConfig {
    /// 检查类型
    pub check_type: HealthCheckType,
    /// readiness 探针路径(Http 类型时)。
    pub path: Option<String>,
    /// liveness 探针路径(Http 类型时);None = 复用 `path`。
    /// 设了不同值 → K8s liveness 用本字段、readiness 用 `path`(两探针语义拆分)。
    #[serde(default)]
    pub liveness_path: Option<String>,
    /// 检查端口
    pub port: Option<u16>,
}

/// 健康检查类型
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum HealthCheckType {
    Http,
    Tcp,
    Exec,
    None,
}

/// 应用状态
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum AppStatus {
    Created,
    Starting,
    Running,
    Stopped,
    Error,
}

/// 访问信息
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AccessInfo {
    /// 外部访问（HTTP 地址 / TCP NodePort）
    pub external: ExternalAccess,
    /// 内部访问（集群内 FQDN / 端口）
    pub internal: InternalAccess,
}

/// 外部访问
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ExternalAccess {
    /// HTTP 访问地址
    pub http: Option<String>,
    /// TCP 端口列表
    pub tcp: Vec<TcpPortMapping>,
}

/// TCP 端口映射
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TcpPortMapping {
    /// 端口名称
    pub name: String,
    /// NodePort 端口号
    pub node_port: u16,
    /// 访问地址
    pub access_url: String,
}

/// 内部访问
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct InternalAccess {
    /// 集群内完整域名（FQDN）
    pub domain: String,
    /// 简写域名
    pub short_domain: String,
    /// 内部端口列表
    pub ports: Vec<InternalPort>,
}

/// 内部端口
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct InternalPort {
    /// 端口名称
    pub name: String,
    /// 端口号
    pub port: u16,
}
