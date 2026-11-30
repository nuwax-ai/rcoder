//! OpenSandbox 门面与核心之间的契约（与 E2B 的 `facade` 模块并列）。
//!
//! 门面只做解码、校验和映射，经这里的窄 trait 接触核心；门面拿不到 key 摘要、令牌哈希与密文。
//! 错误用上游的稳定错误码；`message` 面向调用方，内部细节由核心记日志、不进响应。

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::collections::BTreeMap;

use super::SandboxPrincipal;
use super::opensandbox::OpensandboxInstanceState;

/// 上游的错误码（钉版 `services/constants.py` 的 `SandboxErrorCodes` 与鉴权中间件）。
pub mod codes {
    pub const MISSING_API_KEY: &str = "MISSING_API_KEY";
    pub const INVALID_API_KEY: &str = "INVALID_API_KEY";
    pub const FORBIDDEN: &str = "FORBIDDEN";
    pub const MISSING_OR_INVALID_SECURE_ACCESS: &str = "MISSING_OR_INVALID_SECURE_ACCESS";
    pub const SANDBOX_NOT_FOUND: &str = "KUBERNETES::SANDBOX_NOT_FOUND";
    pub const QUOTA_EXCEEDED: &str = "KUBERNETES::QUOTA_EXCEEDED";
    pub const POD_FAILED: &str = "KUBERNETES::POD_FAILED";
    pub const POD_IP_NOT_AVAILABLE: &str = "KUBERNETES::POD_IP_NOT_AVAILABLE";
    pub const API_ERROR: &str = "KUBERNETES::API_ERROR";
    pub const POD_READY_TIMEOUT: &str = "KUBERNETES::POD_READY_TIMEOUT";
    pub const INVALID_STATE: &str = "KUBERNETES::INVALID_STATE";
    pub const INVALID_METADATA_LABEL: &str = "SANDBOX::INVALID_METADATA_LABEL";
    /// 上游的通用校验器（`services/validators.py`）把这两个码写死成 `DOCKER::` 前缀，K8s 后端也一样。
    pub const INVALID_PORT: &str = "DOCKER::INVALID_PORT";
    pub const INVALID_EXPIRATION: &str = "DOCKER::INVALID_EXPIRATION";
    /// 数据面的"路径不在白名单"：上游没有对应的码，沿用 P0 桩的写法。
    pub const NOT_FOUND: &str = "NOT_FOUND";
    pub const INVALID_PARAMETER: &str = "SANDBOX::INVALID_PARAMETER";
    pub const API_NOT_SUPPORTED: &str = "SANDBOX::API_NOT_SUPPORTED";
    pub const INTERNAL_ERROR: &str = "SANDBOX::INTERNAL_ERROR";
    /// 诊断接口的 scope 当前运行时不支持（上游 `services/diagnostics.py`）。
    pub const DIAGNOSTICS_SCOPE_UNSUPPORTED: &str = "DIAGNOSTICS_SCOPE_UNSUPPORTED";
}

/// 仅用于 SDK 初始化的端口：endpoint 查询会成功并签发凭据，实际请求在本地回 400，不拨号。
pub const BOOTSTRAP_ONLY_PORT: u16 = 18080;

/// 控制面鉴权头（钉版 `SANDBOX_API_KEY_HEADER`）。
pub const API_KEY_HEADER: &str = "OPEN-SANDBOX-API-KEY";
/// 数据面的代理凭据头（钉版 `OPEN_SANDBOX_SECURE_ACCESS_HEADER`）。
pub const SECURE_ACCESS_HEADER: &str = "OpenSandbox-Secure-Access";
/// execd 的访问令牌头（钉版 execd `model.ApiAccessTokenHeader`）。
pub const EXECD_TOKEN_HEADER: &str = "X-EXECD-ACCESS-TOKEN";

/// 门面可向客户端表达的错误。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, thiserror::Error)]
#[error("{code}: {message}")]
pub struct OpensandboxError {
    /// HTTP 状态码。
    #[serde(skip)]
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

impl OpensandboxError {
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    pub fn unauthorized(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(401, code, message)
    }

    pub fn invalid_parameter(message: impl Into<String>) -> Self {
        Self::new(400, codes::INVALID_PARAMETER, message)
    }

    pub fn not_supported(message: impl Into<String>) -> Self {
        Self::new(400, codes::API_NOT_SUPPORTED, message)
    }

    pub fn not_found(sandbox_id: &str) -> Self {
        Self::new(
            404,
            codes::SANDBOX_NOT_FOUND,
            format!("Sandbox '{sandbox_id}' not found"),
        )
    }

    /// 内部错误：对外的说明不带细节。
    pub fn internal() -> Self {
        Self::new(500, codes::INTERNAL_ERROR, "Internal server error")
    }
}

/// create 的已验证入参（门面 DTO → 域类型）。`template_id` 来自请求的 `image.uri`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpensandboxCreateRequest {
    pub template_id: String,
    /// 存活秒数；`None` 用模板上限。
    pub timeout_seconds: Option<i64>,
    /// `None` 用模板默认规格；给了就按请求数量创建（Guaranteed）。
    pub cpu_millicores: Option<i64>,
    pub memory_mib: Option<i64>,
    /// 租户 env：不进 Pod，创建时经 execd 的文件接口写进沙箱的 `EXECD_ENVS` 文件。
    pub env: BTreeMap<String, String>,
    pub metadata: BTreeMap<String, String>,
}

/// 沙箱对门面的公开投影。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpensandboxSandboxView {
    pub id: String,
    /// 终态的实例与温池里还没被认领的实例对查询都表现为不存在，
    /// 门面不会拿到 Terminated / Failed / WarmReady。
    pub state: OpensandboxInstanceState,
    /// 实际使用的镜像引用。
    pub image: String,
    pub metadata: BTreeMap<String, String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// 进入 Running 的时刻（上游的 `status.lastTransitionAt`）。
    pub ready_at: Option<DateTime<Utc>>,
    /// 仅 Running 实例有。
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpensandboxListQuery {
    /// 生命周期状态名，多个之间是"或"；大小写不敏感。空 = 不按状态过滤。
    pub states: Vec<String>,
    /// 元数据过滤，全部满足才命中。
    pub metadata: Vec<(String, String)>,
    /// 从 1 开始。
    pub page: u32,
    pub page_size: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpensandboxPage {
    pub items: Vec<OpensandboxSandboxView>,
    pub page: u32,
    pub page_size: u32,
    pub total_items: u64,
    /// 按页大小向上取整；上游的 `pagination.totalPages`。
    pub total_pages: u64,
    pub has_next_page: bool,
}

/// endpoint 查询的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpensandboxEndpoint {
    /// 不带 scheme：`<authority>/sandboxes/{id}/port/{port}`。
    pub endpoint: String,
    /// 放在 `OpenSandbox-Secure-Access` 头里的代理凭据。
    pub credential: String,
}

/// 诊断内容的种类（上游 `DiagnosticKind`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpensandboxDiagnosticKind {
    /// 沙箱主容器的日志。
    Logs,
    /// 运行平台的事件（这里是 K8s 事件）。
    Events,
}

impl OpensandboxDiagnosticKind {
    /// 响应里的 `kind`，也是报错文案里的那一个词。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Logs => "logs",
            Self::Events => "events",
        }
    }
}

/// 诊断上下文（上游 `DiagnosticContextResponse`）：只读登记信息，不碰集群。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpensandboxDiagnosticContext {
    pub sandbox_id: String,
    /// 实例登记的状态；已终结的实例也查得到（事后排查用）。
    pub state: OpensandboxInstanceState,
    /// 运行后端用于定位这个沙箱的标识，键由后端定义（`namespace` / `podName` / `podUid`）。
    pub backend_identifiers: BTreeMap<String, String>,
}

/// 诊断内容（上游 `DiagnosticResult`）：已经是截断之后的正文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpensandboxDiagnosticContent {
    pub sandbox_id: String,
    pub kind: OpensandboxDiagnosticKind,
    /// 归一化之后（去首尾空白、转小写）的 scope。
    pub scope: String,
    pub content: String,
    pub truncated: bool,
    /// 关于完整性的非致命提示；空的不出现在响应里。
    pub warnings: Vec<String>,
}

/// 协议无关的生命周期操作。
#[async_trait]
pub trait OpensandboxControl: Send + Sync {
    async fn authenticate(&self, api_key: &str) -> Result<SandboxPrincipal, OpensandboxError>;
    /// 同步等到实例 Running 才返回。
    async fn create(
        &self,
        principal: &SandboxPrincipal,
        request: OpensandboxCreateRequest,
    ) -> Result<OpensandboxSandboxView, OpensandboxError>;
    async fn get(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
    ) -> Result<OpensandboxSandboxView, OpensandboxError>;
    async fn list(
        &self,
        principal: &SandboxPrincipal,
        query: OpensandboxListQuery,
    ) -> Result<OpensandboxPage, OpensandboxError>;
    /// 撤销实例：204，Pod 随后删除。已在撤销中的实例也是 204。
    async fn kill(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
    ) -> Result<(), OpensandboxError>;
    /// 按绝对时刻 CAS 续期，返回生效的时刻。
    async fn renew_expiration(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
        expires_at: DateTime<Utc>,
    ) -> Result<DateTime<Utc>, OpensandboxError>;
    /// 签发代理凭据。`port` 必须是真实可拨号的端口或 [`BOOTSTRAP_ONLY_PORT`]。
    async fn endpoint(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
        port: u16,
    ) -> Result<OpensandboxEndpoint, OpensandboxError>;
    /// RFC 7396 合并 metadata：非 `None` 增加 / 覆盖，`None` 删除，缺省不动。返回合并后的沙箱。
    /// 只对 Running 的实例生效。
    async fn patch_metadata(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
        patch: &BTreeMap<String, Option<String>>,
    ) -> Result<OpensandboxSandboxView, OpensandboxError>;
    /// 诊断上下文：只读登记信息，实例处于任何状态都能查。
    async fn diagnostic_context(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
    ) -> Result<OpensandboxDiagnosticContext, OpensandboxError>;
    /// 诊断内容。`scope` 是调用方给的原值；当前运行时不支持的 scope → 400。
    async fn diagnostics(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
        kind: OpensandboxDiagnosticKind,
        scope: &str,
    ) -> Result<OpensandboxDiagnosticContent, OpensandboxError>;
}

/// 数据面路由：实际请求里的沙箱 id 与端口。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpensandboxRoute<'a> {
    pub sandbox_id: &'a str,
    pub port: u16,
}

/// 授权通过后的去向。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpensandboxTarget {
    /// 转发到沙箱：`address` 是 `ip:port`；`execd_token` 是要注入给 execd 的
    /// `X-EXECD-ACCESS-TOKEN`。租户 env 不在这里：它已经在创建时写进了沙箱
    /// （见 rcoder-engine 的 `opensandbox::env_file`），execd 自己叠加。
    Upstream {
        address: String,
        execd_token: String,
    },
    /// 只用于 SDK 初始化的端口：凭据有效，但本地回 400，不拨号。
    LocalOnly,
}

/// 数据面。凭据与路由逐项核对通过后才解析实例；任何失败都是同一个 401，不区分原因。
#[async_trait]
pub trait OpensandboxDataPlane: Send + Sync {
    async fn authorize(
        &self,
        route: OpensandboxRoute<'_>,
        credential: &str,
    ) -> Result<OpensandboxTarget, OpensandboxError>;
}
