//! OpenSandbox 兼容沙箱的领域类型与存储契约。
//!
//! 行为契约与 E2B 的 [`super::SandboxStore`] 同标准：变更方法的成功响应严格发生在事务提交之后；
//! 存储错误不等价于缺席；状态转移一律带 `instance_revision` 的 CAS。
//!
//! 这些表属于独立的数据库（新组件 `opensandbox`，自己的 ledger），不与 E2B 的表共用 schema。

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use super::SandboxStoreError;

/// 实例的期望状态。对外的状态名与钉版契约的 `SandboxState` 一致（v1 只用到其中五个）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpensandboxInstanceState {
    /// 创建中：Pod 还没就绪。
    Pending,
    Running,
    /// 已撤销、等 Pod 删除完成。
    Stopping,
    Terminated,
    Failed,
}

impl OpensandboxInstanceState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Terminated => "terminated",
            Self::Failed => "failed",
        }
    }

    /// 存储里的状态名 → 枚举。拼不出就是行损坏，不猜默认值。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "running" => Some(Self::Running),
            "stopping" => Some(Self::Stopping),
            "terminated" => Some(Self::Terminated),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }

    pub fn terminal(self) -> bool {
        matches!(self, Self::Terminated | Self::Failed)
    }
}

/// 模板修订的不可变规格。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpensandboxTemplateSpec {
    pub template_id: String,
    pub revision: i64,
    pub image: String,
    pub image_digest: Option<String>,
    /// execd 在沙箱里监听的端口。
    pub execd_port: i32,
    /// `None` = runc；`Some(name)` = RuntimeClass。
    pub runtime_class: Option<String>,
    /// create 不带 `resourceLimits` 时用的规格。
    pub default_cpu_millicores: i64,
    pub default_memory_mib: i64,
    /// 请求可以要到的上限（Guaranteed：申请多少就占多少）。
    pub max_cpu_millicores: i64,
    pub max_memory_mib: i64,
    /// 存活时长上限（秒），也是 hard deadline 的依据。
    pub ttl_max_seconds: i64,
}

/// API key 记录（只持有校验摘要）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpensandboxApiKeyRecord {
    pub key_id: String,
    pub tenant_id: String,
    pub public_prefix: String,
    /// sha256 hex。
    pub key_hash: String,
    pub created_at_us: i64,
}

/// 沙箱实例行（`*_at_us` 为微秒 Unix 时间）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpensandboxInstanceRecord {
    pub sandbox_id: String,
    pub tenant_id: String,
    pub key_id: String,
    pub template_id: String,
    pub template_revision: i64,
    pub image: String,
    pub image_digest: Option<String>,
    pub runtime_class: Option<String>,
    pub cpu_millicores: i64,
    pub memory_mib: i64,
    pub execd_port: i32,
    pub desired_state: OpensandboxInstanceState,
    /// 乐观并发版本：每次状态变更 +1，CAS 写入必须携带读取时的值。
    pub instance_revision: i64,
    pub namespace: String,
    pub pod_name: String,
    pub pod_uid: Option<String>,
    /// sha256 hex of the execd access token。
    pub execd_token_hash: String,
    /// AES-256-GCM 密文（base64）；明文只在数据面转发时由核心解出、注入给 execd。
    pub encrypted_execd_token: Option<String>,
    /// 撤销代次：销毁 / 恢复时 +1，此前签发的代理凭据全部失效。
    pub revoke_generation: i64,
    /// 租户 env（JSON 数组 `[["k","v"],…]`）。不进 Pod，由数据面代理在执行请求里注入。
    pub env: Vec<(String, String)>,
    /// 租户 metadata（JSON 对象）。
    pub metadata: BTreeMap<String, String>,
    pub failure_reason: Option<String>,
    pub created_at_us: i64,
    pub updated_at_us: i64,
    pub ready_at_us: Option<i64>,
    /// `Some(0)` = 已撤销（数据面凭据立即失效）。
    pub expires_at_us: Option<i64>,
    /// 不可延长的硬顶；代理凭据的 `exp` 取它。
    pub hard_deadline_us: Option<i64>,
    /// 创建的总预算；过了它还停在 Pending 的实例由回收器收敛。
    pub create_deadline_us: i64,
    pub terminated_at_us: Option<i64>,
}

/// OpenSandbox 存储契约（PG 实现：rcoder-storage；组件 `OpenSandbox`）。
#[async_trait]
pub trait OpensandboxStore: Send + Sync {
    /// 幂等种子：同 `key_id` 换 secret 后必须让新 secret 生效。
    async fn seed_api_key(&self, record: &OpensandboxApiKeyRecord)
    -> Result<(), SandboxStoreError>;
    /// 修订行不可变；头行以配置为准，允许推进 `current_revision` / `enabled`。
    async fn seed_template(
        &self,
        spec: &OpensandboxTemplateSpec,
        enabled: bool,
    ) -> Result<(), SandboxStoreError>;
    async fn find_api_key_by_hash(
        &self,
        key_hash: &str,
    ) -> Result<Option<OpensandboxApiKeyRecord>, SandboxStoreError>;
    async fn get_template(
        &self,
        template_id: &str,
    ) -> Result<Option<OpensandboxTemplateSpec>, SandboxStoreError>;
    async fn list_templates(&self) -> Result<Vec<OpensandboxTemplateSpec>, SandboxStoreError>;

    /// 创建意图持久化（Pending 行）。
    async fn insert_instance(
        &self,
        record: &OpensandboxInstanceRecord,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError>;
    async fn get_instance(
        &self,
        sandbox_id: &str,
    ) -> Result<Option<OpensandboxInstanceRecord>, SandboxStoreError>;
    /// 进入 Running：写 pod_uid、ready / expires 时间。CAS，且只能从 Pending 进入。
    async fn mark_running(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        pod_uid: Option<&str>,
        ready_at_us: i64,
        expires_at_us: i64,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError>;
    /// 续期：只改 `expires_at_us`（不越过 hard deadline，由调用方校验）。CAS，仅 Running。
    async fn set_expires(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        expires_at_us: i64,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError>;
    /// 撤销：状态置 Stopping、`expires_at_us=0`、撤销代次 +1。CAS，仅 Pending / Running。
    /// `failure_reason` 非空表示这是被放弃的创建：Pod 删除完成后终态落 Failed，否则落 Terminated。
    async fn revoke(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        failure_reason: Option<&str>,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError>;
    /// 终态化（Terminated / Failed）：写 `terminated_at_us` 与原因。CAS，非终态均可。
    async fn finish(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        state: OpensandboxInstanceState,
        failure_reason: Option<&str>,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError>;
    /// 某个租户的全部非终态实例（分页与过滤由调用方做）。
    async fn list_tenant_active(
        &self,
        tenant_id: &str,
    ) -> Result<Vec<OpensandboxInstanceRecord>, SandboxStoreError>;
    /// 全部非终态实例（回收器与重启恢复用；不按租户过滤）。
    async fn list_non_terminal(&self) -> Result<Vec<OpensandboxInstanceRecord>, SandboxStoreError>;
}

#[cfg(test)]
mod tests {
    use super::OpensandboxInstanceState;

    #[test]
    fn state_names_round_trip_and_unknown_is_rejected() {
        for state in [
            OpensandboxInstanceState::Pending,
            OpensandboxInstanceState::Running,
            OpensandboxInstanceState::Stopping,
            OpensandboxInstanceState::Terminated,
            OpensandboxInstanceState::Failed,
        ] {
            assert_eq!(OpensandboxInstanceState::parse(state.as_str()), Some(state));
        }
        // 库里出现不认识的状态名不能猜成某个已知状态
        assert_eq!(OpensandboxInstanceState::parse("paused"), None);
        assert_eq!(OpensandboxInstanceState::parse(""), None);
        assert_eq!(OpensandboxInstanceState::parse("RUNNING"), None);
    }

    #[test]
    fn only_terminated_and_failed_are_terminal() {
        assert!(OpensandboxInstanceState::Terminated.terminal());
        assert!(OpensandboxInstanceState::Failed.terminal());
        for state in [
            OpensandboxInstanceState::Pending,
            OpensandboxInstanceState::Running,
            OpensandboxInstanceState::Stopping,
        ] {
            assert!(!state.terminal());
        }
    }
}
