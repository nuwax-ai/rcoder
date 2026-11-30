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

/// 实例的期望状态。对外的状态名与钉版契约的 `SandboxState` 一致（温池那一项不对外，见下）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpensandboxInstanceState {
    /// 创建中：Pod 还没就绪。
    Pending,
    Running,
    /// 温池里已经就绪、等着被 create 认领的实例。只属于系统租户、不挂任何 API key，
    /// 对租户的每个请求都表现为不存在；认领后回到 Pending，再进 Running。
    WarmReady,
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
            Self::WarmReady => "warm_ready",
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
            "warm_ready" => Some(Self::WarmReady),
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

impl OpensandboxTemplateSpec {
    /// 同号修订的核对（修订行不可变）。`stored` 是库里已有的同号修订：
    /// 内容一致 → `None`（幂等重放）；不一致 → 给运维看的逐字段说明。
    /// 不一致意味着配置改了却没升修订号。
    pub fn drift_from(&self, stored: &Self) -> Option<String> {
        let text = |name: &str, configured: Option<&str>, stored: Option<&str>| {
            (configured != stored).then(|| {
                format!(
                    "{name}: configuration {:?}, database {:?}",
                    configured.unwrap_or_default(),
                    stored.unwrap_or_default()
                )
            })
        };
        let number = |name: &str, configured: i64, stored: i64| {
            (configured != stored)
                .then(|| format!("{name}: configuration {configured}, database {stored}"))
        };
        let differences: Vec<String> = [
            text(
                "image",
                Some(self.image.as_str()),
                Some(stored.image.as_str()),
            ),
            text(
                "image_digest",
                self.image_digest.as_deref(),
                stored.image_digest.as_deref(),
            ),
            number(
                "execd_port",
                i64::from(self.execd_port),
                i64::from(stored.execd_port),
            ),
            text(
                "runtime_class",
                self.runtime_class.as_deref(),
                stored.runtime_class.as_deref(),
            ),
            number(
                "default_cpu_millicores",
                self.default_cpu_millicores,
                stored.default_cpu_millicores,
            ),
            number(
                "default_memory_mib",
                self.default_memory_mib,
                stored.default_memory_mib,
            ),
            number(
                "max_cpu_millicores",
                self.max_cpu_millicores,
                stored.max_cpu_millicores,
            ),
            number("max_memory_mib", self.max_memory_mib, stored.max_memory_mib),
            number(
                "ttl_max_seconds",
                self.ttl_max_seconds,
                stored.ttl_max_seconds,
            ),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!differences.is_empty()).then(|| {
            format!(
                "template revision {} is immutable, but the configuration differs from the stored revision ({}); \
                 bump the template revision to publish the change",
                self.revision,
                differences.join("; ")
            )
        })
    }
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
    /// 归属的 API key。`None` = 温池里还没被认领的实例：它不属于任何人，认领时才写进来。
    pub key_id: Option<String>,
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
    /// 租户 env（JSON 数组 `[["k","v"],…]`）。不进 Pod：实例就绪时（冷启动创建后、温池认领后）
    /// 写进沙箱里的 `EXECD_ENVS` 文件。
    pub env: Vec<(String, String)>,
    /// 租户 metadata（JSON 对象）。
    pub metadata: BTreeMap<String, String>,
    pub failure_reason: Option<String>,
    pub created_at_us: i64,
    pub updated_at_us: i64,
    pub ready_at_us: Option<i64>,
    /// `Some(0)` = 已撤销（数据面凭据立即失效）。温池实例上是闲置到期时刻。
    pub expires_at_us: Option<i64>,
    /// 不可延长的硬顶；代理凭据的 `exp` 取它。温池实例上是"闲置窗口 + 模板存活上限"：
    /// Pod 自己的截止时间由它推出，认领时两者一起换成认领时刻起的值。
    pub hard_deadline_us: Option<i64>,
    /// 创建的总预算；过了它还停在 Pending 的实例由回收器收敛。
    pub create_deadline_us: i64,
    pub terminated_at_us: Option<i64>,
}

/// 认领温池实例时要写进这一行的租户数据（一条 CAS 全部写入）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimWarm {
    pub sandbox_id: String,
    pub expected_revision: i64,
    pub tenant_id: String,
    pub key_id: String,
    pub env: Vec<(String, String)>,
    pub metadata: BTreeMap<String, String>,
    pub expires_at_us: i64,
    pub hard_deadline_us: i64,
    /// 认领之后的步骤（env 文件、Pod 截止时间、mark_running）要在它之前走完，否则由回收器收敛。
    pub create_deadline_us: i64,
}

/// OpenSandbox 存储契约（PG 实现：rcoder-storage；组件 `OpenSandbox`）。
#[async_trait]
pub trait OpensandboxStore: Send + Sync {
    /// 幂等种子：同 `key_id` 换 secret 后必须让新 secret 生效。
    async fn seed_api_key(&self, record: &OpensandboxApiKeyRecord)
    -> Result<(), SandboxStoreError>;
    /// 修订行不可变：同号已存在且内容与 `spec` 不同 → `Conflict`（配置改了却没升修订号）；
    /// 内容一致是幂等重放。头行以配置为准，允许推进 / 回退 `current_revision` 与 `enabled`。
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
    /// 保温的 Pod 就绪：`Pending → WarmReady`，写 pod_uid 与闲置到期时刻。CAS，且只能从 Pending 进入。
    async fn mark_warm_ready(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        pod_uid: Option<&str>,
        idle_expires_at_us: i64,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError>;
    /// 认领温池实例：`WarmReady → Pending`，一次写入全部租户数据。CAS，且只能从 WarmReady 进入；
    /// 版本号变了（被并发的 create 抢先、或已被回收）返回 `Conflict`。
    async fn claim_warm(
        &self,
        claim: &ClaimWarm,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError>;
    /// 全部 WarmReady 实例。
    async fn list_warm_ready(&self) -> Result<Vec<OpensandboxInstanceRecord>, SandboxStoreError>;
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
    /// 整体替换 metadata（合并由调用方在最新一行上做完）。CAS，仅 Running。
    async fn replace_metadata(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        metadata: &BTreeMap<String, String>,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError>;
    /// 撤销：状态置 Stopping、`expires_at_us=0`、撤销代次 +1。CAS，仅 Pending / Running / WarmReady。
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
    use super::{OpensandboxInstanceState, OpensandboxTemplateSpec};

    fn spec() -> OpensandboxTemplateSpec {
        OpensandboxTemplateSpec {
            template_id: "osb-base".to_string(),
            revision: 1,
            image: "image:v1".to_string(),
            image_digest: None,
            execd_port: 44772,
            runtime_class: None,
            default_cpu_millicores: 1000,
            default_memory_mib: 2048,
            max_cpu_millicores: 4000,
            max_memory_mib: 8192,
            ttl_max_seconds: 3600,
        }
    }

    /// 修订行核对：原样重放没有差异；每一项差异都在说明里点名，没变的字段不出现。
    #[test]
    fn template_drift_names_the_fields_that_differ() {
        let stored = spec();
        assert_eq!(spec().drift_from(&stored), None, "identical replay");

        let mut configured = spec();
        configured.image_digest = Some("sha256:abc".to_string());
        configured.execd_port = 44773;
        configured.runtime_class = Some("kata-clh-runtime-rs".to_string());
        configured.default_cpu_millicores = 500;
        configured.default_memory_mib = 1024;
        configured.max_cpu_millicores = 8000;
        configured.max_memory_mib = 16384;
        configured.ttl_max_seconds = 7200;
        let drift = configured.drift_from(&stored).expect("eight fields differ");
        assert!(
            drift.starts_with("template revision 1 is immutable"),
            "{drift}"
        );
        for (field, shown) in [
            ("image_digest", r#"configuration "sha256:abc", database """#),
            ("execd_port", "configuration 44773, database 44772"),
            (
                "runtime_class",
                r#"configuration "kata-clh-runtime-rs", database """#,
            ),
            ("default_cpu_millicores", "configuration 500, database 1000"),
            ("default_memory_mib", "configuration 1024, database 2048"),
            ("max_cpu_millicores", "configuration 8000, database 4000"),
            ("max_memory_mib", "configuration 16384, database 8192"),
            ("ttl_max_seconds", "configuration 7200, database 3600"),
        ] {
            assert!(
                drift.contains(&format!("{field}: {shown}")),
                "{field} not named in: {drift}"
            );
        }
        assert!(!drift.contains("image:"), "image did not change: {drift}");
        assert!(
            drift.ends_with("bump the template revision to publish the change"),
            "{drift}"
        );
    }

    #[test]
    fn state_names_round_trip_and_unknown_is_rejected() {
        for state in [
            OpensandboxInstanceState::Pending,
            OpensandboxInstanceState::Running,
            OpensandboxInstanceState::WarmReady,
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
            OpensandboxInstanceState::WarmReady,
            OpensandboxInstanceState::Stopping,
        ] {
            assert!(!state.terminal());
        }
    }
}
