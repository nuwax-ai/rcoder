//! 门面（协议适配层）与核心（编排服务）之间的契约。
//!
//! 核心实现这组窄接口；门面只做解码、校验和映射，并且只接触这里定义的类型：
//! 调用主体 [`SandboxPrincipal`] 不带 key 摘要，实例投影 [`SandboxView`] 不带令牌哈希与密文。
//! 明文 envd 令牌只在 E2B 的 create / get / connect 三处经 [`E2bDetail`] 下发。

use async_trait::async_trait;

use super::{CreateSandboxParams, SandboxInstanceState, SandboxTemplateSummary};

/// 门面可向客户端表达的服务错误。
#[derive(Debug, thiserror::Error)]
pub enum SandboxApiError {
    #[error("unauthorized")]
    Unauthorized,
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid: {0}")]
    Invalid(String),
    #[error("conflict: {0}")]
    Conflict(String),
    /// 参数/状态错误带错误码：HTTP 边缘按 Accept-Language 翻译
    /// （en 默认）；动态细节（模板名/数值）由构造点记日志，不进响应。
    #[error("invalid: code {0}")]
    InvalidCode(&'static str),
    #[error("conflict: code {0}")]
    ConflictCode(&'static str),
    #[error("capability not supported: {0}")]
    NotSupported(&'static str),
    #[error("unavailable: {0}")]
    Unavailable(String),
}

/// 已通过鉴权的调用主体：只带租户与 key 的标识。
///
/// 字段私有，只由核心在鉴权边界（[`SandboxControl::authenticate`]）构造；门面拿到后原样传回核心。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxPrincipal {
    tenant_id: String,
    key_id: String,
}

impl SandboxPrincipal {
    pub fn new(tenant_id: impl Into<String>, key_id: impl Into<String>) -> Self {
        Self {
            tenant_id: tenant_id.into(),
            key_id: key_id.into(),
        }
    }

    pub fn tenant_id(&self) -> &str {
        &self.tenant_id
    }

    pub fn key_id(&self) -> &str {
        &self.key_id
    }
}

/// 沙箱实例对门面的公开投影（不含令牌哈希与密文）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxView {
    pub sandbox_id: String,
    pub template_id: String,
    /// 沙箱内守护进程的版本（E2B 是 envd）。
    pub daemon_version: String,
    /// 调用方透传的元数据（JSON 字符串原样）。
    pub metadata: Option<String>,
    pub state: SandboxInstanceState,
    pub cpu_millicores: i64,
    pub memory_mib: i64,
    pub created_at_us: i64,
    pub expires_at_us: Option<i64>,
}

impl SandboxView {
    pub fn from_record(record: &super::SandboxInstanceRecord) -> Self {
        Self {
            sandbox_id: record.sandbox_id.clone(),
            template_id: record.template_id.clone(),
            daemon_version: record.envd_version.clone(),
            metadata: record.metadata.clone(),
            state: record.desired_state,
            cpu_millicores: record.cpu_millicores,
            memory_mib: record.memory_mib,
            created_at_us: record.created_at_us,
            expires_at_us: record.expires_at_us,
        }
    }
}

/// E2B 的 create / get / connect 响应载荷：公开投影 + 明文 envd 访问令牌。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct E2bDetail {
    pub sandbox: SandboxView,
    pub envd_access_token: String,
}

/// 卷对门面的公开投影。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxVolumeView {
    pub volume_id: String,
    pub name: String,
    pub size_gib: i32,
    pub created_at_us: i64,
}

impl SandboxVolumeView {
    pub fn from_record(record: &super::SandboxVolumeRecord) -> Self {
        Self {
            volume_id: record.volume_id.clone(),
            name: record.name.clone(),
            size_gib: record.size_gib,
            created_at_us: record.created_at_us,
        }
    }
}

/// 数据面授权的入参：实际请求里解析出的沙箱与端口。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataPlaneSelector<'a> {
    pub sandbox_id: &'a str,
    pub port: i32,
}

/// 数据面授权通过后核心交回的凭据。门面只把它原样传给
/// [`SandboxDataPlane::target_address`]，不读也不改。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataPlaneGrant {
    pod_name: String,
}

impl DataPlaneGrant {
    pub fn new(pod_name: String) -> Self {
        Self { pod_name }
    }

    pub fn pod_name(&self) -> &str {
        &self.pod_name
    }
}

/// 协议无关的生命周期操作；返回值不含秘密。
#[async_trait]
pub trait SandboxControl: Send + Sync {
    async fn authenticate(&self, api_key: &str) -> Result<SandboxPrincipal, SandboxApiError>;
    /// 幂等销毁：终态重复调用返回成功；不属于该主体的实例按不存在处理。
    async fn kill(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
    ) -> Result<(), SandboxApiError>;
    async fn list_templates(&self) -> Result<Vec<SandboxTemplateSummary>, SandboxApiError>;
}

/// E2B 专属操作。create / get / connect 的响应带明文 envd 令牌，connect 另有 Ready 检查——
/// 这些是 E2B 的线格式约定，不并入通用接口。
#[async_trait]
pub trait SandboxE2b: Send + Sync {
    async fn create(
        &self,
        principal: &SandboxPrincipal,
        params: &CreateSandboxParams,
    ) -> Result<E2bDetail, SandboxApiError>;
    async fn get(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
    ) -> Result<E2bDetail, SandboxApiError>;
    /// 仅 Ready 的实例可连接，否则返回 `ERR_E2B_NOT_READY`。
    async fn connect(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
    ) -> Result<E2bDetail, SandboxApiError>;
    /// 不分页，固定取前 100 条非终态实例；返回值不含令牌。
    async fn list(&self, principal: &SandboxPrincipal)
    -> Result<Vec<SandboxView>, SandboxApiError>;
    /// `seconds` 是从当前时刻起的相对存活时长。
    async fn set_timeout(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
        seconds: i64,
    ) -> Result<(), SandboxApiError>;
}

/// 持久卷。只有 E2B 门面注入。
#[async_trait]
pub trait SandboxVolumes: Send + Sync {
    async fn create(
        &self,
        principal: &SandboxPrincipal,
        name: &str,
        size_gib: i32,
    ) -> Result<SandboxVolumeView, SandboxApiError>;
    async fn list(
        &self,
        principal: &SandboxPrincipal,
    ) -> Result<Vec<SandboxVolumeView>, SandboxApiError>;
    async fn delete(
        &self,
        principal: &SandboxPrincipal,
        volume_id: &str,
    ) -> Result<(), SandboxApiError>;
}

/// 数据面。授权与解析拨号地址分两步：前者的失败一律是"未授权"，后者是"目标不可达"，
/// 门面据此回不同的状态码。
#[async_trait]
pub trait SandboxDataPlane: Send + Sync {
    async fn authorize(
        &self,
        selector: DataPlaneSelector<'_>,
        credential: &str,
    ) -> Result<DataPlaneGrant, SandboxApiError>;
    async fn target_address(&self, grant: &DataPlaneGrant) -> Result<String, SandboxApiError>;
}
