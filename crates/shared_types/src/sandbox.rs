//! 沙箱门面与核心共用的契约：调用主体、存储错误、温池所有权。
//!
//! 行为契约（与 userapp lifecycle 同标准）：
//! - 变更方法的成功响应严格发生在事务提交之后；失败响应不暗示事务未提交。
//! - 存储错误不等价于缺席：解析失败、数据库不可用必须返回 `Err`。
//! - 数据库事务内不做 K8s/HTTP 工作；外部资源释放遵循"先持久化证据 → 条件释放"。
//!
//! OpenSandbox 门面的领域类型与存储契约在 [`opensandbox`]，门面契约在 [`opensandbox_facade`]。

mod opensandbox;
mod opensandbox_facade;

pub use opensandbox::{
    ClaimWarm, OpensandboxApiKeyRecord, OpensandboxInstanceRecord, OpensandboxInstanceState,
    OpensandboxStore, OpensandboxTemplateSpec,
};
pub use opensandbox_facade::codes;
pub use opensandbox_facade::{
    API_KEY_HEADER, BOOTSTRAP_ONLY_PORT, EXECD_TOKEN_HEADER, OpensandboxControl,
    OpensandboxCreateRequest, OpensandboxDataPlane, OpensandboxDiagnosticContent,
    OpensandboxDiagnosticContext, OpensandboxDiagnosticKind, OpensandboxEndpoint, OpensandboxError,
    OpensandboxListQuery, OpensandboxPage, OpensandboxRoute, OpensandboxSandboxView,
    OpensandboxTarget, SECURE_ACCESS_HEADER,
};

use async_trait::async_trait;

/// 已通过鉴权的调用主体：只带租户与 key 的标识。
///
/// 字段私有，只由核心在鉴权边界（[`OpensandboxControl::authenticate`]）构造；门面拿到后原样传回核心。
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

#[derive(Debug, thiserror::Error)]
pub enum SandboxStoreError {
    #[error("sandbox store unavailable: {0}")]
    Unavailable(String),
    #[error("sandbox record corrupt: {0}")]
    Corrupt(String),
    #[error("sandbox operation conflict: {0}")]
    Conflict(String),
    #[error("sandbox invalid operation: {0}")]
    InvalidOperation(String),
}

/// 温池后台收敛的所有权。只有 owner 可以按本进程配置补池、裁超额或排旧修订；
/// create 与温池认领不走这道门，owner 不可用时仍须正常回落冷启动。
///
/// 拿不到锁、锁所在的库连不上，都不能让启动失败：这个进程只是不补池。
#[async_trait]
pub trait WarmPoolOwnership: Send + Sync {
    fn is_owner(&self) -> bool;

    /// 放开所有权：之后 [`Self::is_owner`] 恒为 false。关池后的排水做完就放（不必一直占着），
    /// 常驻的补池器到关机时才放。
    async fn release(&self) -> Result<(), String> {
        Ok(())
    }
}

/// sha256 hex（token/api key 摘要的唯一哈希入口）。
pub fn sha256_hex(input: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let out = hasher.finalize();
    let mut hex = String::with_capacity(out.len() * 2);
    for b in out {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}
