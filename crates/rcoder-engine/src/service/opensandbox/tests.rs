//! 核心的用例：存储与运行时都换成替身，create 的预算、失败分类、凭据、回收都不需要集群。
//!
//! 这里是夹具 `Harness` 与配置 / 实例 / Pod 的样例；替身本体在 [`fakes`]。

mod config_tests;
mod create_tests;
mod dataplane_tests;
mod diagnostics_tests;
mod fakes;
mod lifecycle_tests;
mod metadata_tests;
mod ownership_tests;
mod reaper_tests;
mod warm_claim_tests;
mod warm_convergence_tests;
mod warm_pool_tests;

use std::sync::Arc;

use docker_manager::runtime::k8s_sandbox::{SandboxPodParams, SandboxRuntime};
use shared_types::sandbox::{
    OpensandboxControl, OpensandboxCreateRequest, OpensandboxDataPlane, OpensandboxError,
    OpensandboxInstanceRecord, OpensandboxInstanceState, OpensandboxRoute, OpensandboxStore,
    OpensandboxTarget, SandboxPrincipal, WarmPoolOwnership, sha256_hex,
};

use super::{OpensandboxManager, runtime::OpensandboxRuntime, warm::WARM_POOL_TENANT};
// 替身对同级的用例模块可见：它们经 `super::` 取用。
use crate::config::{
    OpensandboxApiKeySeed, OpensandboxCredentialKeySeed, OpensandboxSandboxConfig,
    OpensandboxTemplateSeed,
};
use crate::service::sandbox_token_cipher::SandboxTokenCipher;
pub(super) use fakes::{Execd, FakeRuntime, MemoryStore, PodPlan, Upload, at, at_ms};

const TOKEN_KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const SIGNING_KEY: &str = "signing-key-one-that-is-long-enough-0123456789";
pub(super) const IMAGE: &str = "registry.example/opensandbox-sandbox:v1";

pub(super) struct Harness {
    pub manager: Arc<OpensandboxManager>,
    pub store: Arc<MemoryStore>,
    pub runtime: Arc<FakeRuntime>,
    cipher: SandboxTokenCipher,
    /// tenant-a 的 key。
    pub principal: SandboxPrincipal,
    /// tenant-b 的 key。
    pub stranger: SandboxPrincipal,
}

impl Harness {
    /// 一份合法的配置：预算与宽限由用例定，其余取用例里的固定值。
    pub fn config(
        create_budget_seconds: u64,
        unschedulable_grace_seconds: u64,
    ) -> OpensandboxSandboxConfig {
        OpensandboxSandboxConfig {
            enabled: true,
            endpoint_authority: "rcoder.example:8087".to_string(),
            create_budget_seconds,
            unschedulable_grace_seconds,
            token_key_hex: TOKEN_KEY.into(),
            credential_keys: vec![OpensandboxCredentialKeySeed {
                key_id: "k1".to_string(),
                secret: SIGNING_KEY.into(),
            }],
            active_credential_key_id: "k1".to_string(),
            api_keys: vec![
                key("key-1", "tenant-a", "secret-a"),
                key("key-2", "tenant-b", "secret-b"),
            ],
            templates: vec![template("osb-base", true), template("osb-off", false)],
            ..Default::default()
        }
    }

    pub async fn new(create_budget_seconds: u64, unschedulable_grace_seconds: u64) -> Self {
        Self::with_config(Self::config(
            create_budget_seconds,
            unschedulable_grace_seconds,
        ))
        .await
    }

    /// 开了温池的配置：`osb-base` 保温 `target` 个（`osb-off` 停用、不保温）。
    /// 创建预算取 8 秒，与认领预算的 5 秒区分得开；补池周期 1 秒，退避看得快。
    pub fn warm_config(target: u32) -> OpensandboxSandboxConfig {
        let mut config = Self::config(8, 1);
        config.warm_pool.enabled = true;
        config.warm_pool.replenish_interval_seconds = 1;
        config.templates[0].warm_target = target;
        config
    }

    pub async fn warm(target: u32) -> Self {
        Self::with_config(Self::warm_config(target)).await
    }

    pub async fn with_config(config: OpensandboxSandboxConfig) -> Self {
        let store = Arc::new(MemoryStore::default());
        let runtime = Arc::new(FakeRuntime::default());
        let manager = OpensandboxManager::new(
            store.clone(),
            runtime.clone(),
            &config,
            Arc::new(crate::service::test_support::FixedWarmPoolOwnership(true)),
        )
        .expect("valid config");
        manager.seed_registry(&config).await.expect("seed");
        Self {
            manager: Arc::new(manager),
            store,
            runtime,
            cipher: SandboxTokenCipher::new(TOKEN_KEY, "test").expect("token key"),
            principal: SandboxPrincipal::new("tenant-a", "key-1"),
            stranger: SandboxPrincipal::new("tenant-b", "key-2"),
        }
    }

    /// 同一份存储与运行时、换一份配置再组装一个管理器（用例里对照改过的配置项）。
    pub fn reassemble(&self, config: &OpensandboxSandboxConfig) -> OpensandboxManager {
        OpensandboxManager::new(
            self.store.clone(),
            self.runtime.clone(),
            config,
            Arc::new(crate::service::test_support::FixedWarmPoolOwnership(true)),
        )
        .expect("valid config")
    }

    pub fn reassemble_with_ownership(
        &self,
        config: &OpensandboxSandboxConfig,
        ownership: Arc<dyn WarmPoolOwnership>,
    ) -> OpensandboxManager {
        OpensandboxManager::new(self.store.clone(), self.runtime.clone(), config, ownership)
            .expect("valid config")
    }

    pub fn request(template_id: &str) -> OpensandboxCreateRequest {
        OpensandboxCreateRequest {
            template_id: template_id.to_string(),
            timeout_seconds: Some(600),
            cpu_millicores: None,
            memory_mib: None,
            env: [("K".to_string(), "V".to_string())].into_iter().collect(),
            metadata: [("team".to_string(), "core".to_string())]
                .into_iter()
                .collect(),
        }
    }

    pub async fn create(
        &self,
        request: OpensandboxCreateRequest,
    ) -> Result<String, OpensandboxError> {
        self.manager
            .create(&self.principal, request)
            .await
            .map(|view| view.id)
    }

    pub async fn create_ok(&self) -> String {
        self.create(Self::request("osb-base"))
            .await
            .expect("create succeeds")
    }

    /// 不经过 create，直接造一个 Running 实例和它的 Pod（给续期 / 销毁 / 数据面的用例用）。
    pub async fn running(
        &self,
        sandbox_id: &str,
        tenant: &str,
        key_id: &str,
    ) -> OpensandboxInstanceRecord {
        let execd_token = format!("token-{sandbox_id}");
        let pod_name = format!("osb-{sandbox_id}");
        self.runtime
            .create_pod(&pod_params(&pod_name, &execd_token))
            .await
            .expect("fake pod");
        let now = chrono::Utc::now().timestamp_micros();
        self.store
            .insert_instance(&OpensandboxInstanceRecord {
                sandbox_id: sandbox_id.to_string(),
                tenant_id: tenant.to_string(),
                key_id: Some(key_id.to_string()),
                pod_name,
                execd_token_hash: sha256_hex(&execd_token),
                encrypted_execd_token: Some(self.cipher.encrypt(&execd_token).expect("encrypt")),
                env: vec![("K".to_string(), "V".to_string())],
                hard_deadline_us: Some(now + 3_600_000_000),
                ..instance(sandbox_id, tenant, key_id)
            })
            .await
            .expect("insert");
        self.store
            .mark_running(sandbox_id, 1, Some("uid-1"), now, now + 600_000_000)
            .await
            .expect("running");
        self.row(sandbox_id).await
    }

    /// 直接落一个 Pending 行和它的 Pod（模拟创建方还在预算内）。
    pub async fn pending(&self, sandbox_id: &str) -> OpensandboxInstanceRecord {
        let pod_name = format!("osb-{sandbox_id}");
        self.runtime
            .create_pod(&pod_params(&pod_name, "token"))
            .await
            .expect("fake pod");
        self.store
            .insert_instance(&OpensandboxInstanceRecord {
                pod_name,
                ..instance(sandbox_id, "tenant-a", "key-1")
            })
            .await
            .expect("insert");
        self.row(sandbox_id).await
    }

    pub async fn row(&self, sandbox_id: &str) -> OpensandboxInstanceRecord {
        self.store
            .get_instance(sandbox_id)
            .await
            .unwrap()
            .expect("row exists")
    }

    /// 存储里只有一行时取它（终态的也算）。
    pub async fn row_of_only(&self) -> OpensandboxInstanceRecord {
        let rows = self.store.all_rows();
        assert_eq!(
            rows.len(),
            1,
            "exactly one instance is expected, got {rows:?}"
        );
        rows.into_iter().next().unwrap()
    }

    /// 对 Running 实例签发的 44772 端口代理凭据。
    pub async fn credential(&self, sandbox_id: &str, port: u16) -> String {
        self.manager
            .endpoint(&self.principal, sandbox_id, port)
            .await
            .expect("endpoint")
            .credential
    }

    pub async fn authorize(
        &self,
        sandbox_id: &str,
        port: u16,
        credential: &str,
    ) -> Result<OpensandboxTarget, OpensandboxError> {
        self.manager
            .authorize(OpensandboxRoute { sandbox_id, port }, credential)
            .await
    }
}

/// 温池里已经就绪的实例，按 id 排序。
pub(super) fn warm_rows(h: &Harness) -> Vec<OpensandboxInstanceRecord> {
    let mut rows: Vec<OpensandboxInstanceRecord> = h
        .store
        .all_rows()
        .into_iter()
        .filter(|row| {
            row.tenant_id == WARM_POOL_TENANT
                && row.desired_state == OpensandboxInstanceState::WarmReady
        })
        .collect();
    rows.sort_by(|a, b| a.sandbox_id.cmp(&b.sandbox_id));
    rows
}

/// 不经过补池器，直接造一个保温就绪的实例（给认领、回收的用例用）：规格与 Pod 截止时间
/// 都按补池器建出来的样子。
pub(super) async fn warm_ready(
    h: &Harness,
    sandbox_id: &str,
    revision: i64,
) -> OpensandboxInstanceRecord {
    let execd_token = format!("token-{sandbox_id}");
    let now = chrono::Utc::now().timestamp_micros();
    let record = OpensandboxInstanceRecord {
        tenant_id: WARM_POOL_TENANT.to_string(),
        key_id: None,
        template_revision: revision,
        pod_name: format!("osb-{sandbox_id}"),
        execd_token_hash: sha256_hex(&execd_token),
        encrypted_execd_token: Some(h.cipher.encrypt(&execd_token).expect("encrypt")),
        hard_deadline_us: Some(now + (600 + 3_600) * 1_000_000),
        ..instance(sandbox_id, WARM_POOL_TENANT, "none")
    };
    let params = super::pod_params(
        &record,
        h.manager.create_budget,
        h.manager.warm.priority_class_name.clone(),
    );
    h.runtime.create_pod(&params).await.expect("fake pod");
    h.store.insert_instance(&record).await.expect("insert");
    h.store
        .mark_warm_ready(
            sandbox_id,
            1,
            Some(&format!("uid-{sandbox_id}")),
            now + 600_000_000,
        )
        .await
        .expect("warm ready");
    h.row(sandbox_id).await
}

/// 保温建到一半的样子：系统租户、Pending 行、Pod 已经建出来了（补池器的请求还在等就绪，
/// 或者创建它的进程已经没了）。
pub(super) async fn still_starting(h: &Harness, sandbox_id: &str) -> OpensandboxInstanceRecord {
    let execd_token = format!("token-{sandbox_id}");
    let record = OpensandboxInstanceRecord {
        tenant_id: WARM_POOL_TENANT.to_string(),
        key_id: None,
        pod_name: format!("osb-{sandbox_id}"),
        execd_token_hash: sha256_hex(&execd_token),
        encrypted_execd_token: Some(h.cipher.encrypt(&execd_token).expect("encrypt")),
        ..instance(sandbox_id, WARM_POOL_TENANT, "none")
    };
    h.runtime
        .create_pod(&super::pod_params(
            &record,
            h.manager.create_budget,
            h.manager.warm.priority_class_name.clone(),
        ))
        .await
        .expect("fake pod");
    h.store.insert_instance(&record).await.expect("insert");
    h.row(sandbox_id).await
}

fn key(key_id: &str, tenant_id: &str, secret: &str) -> OpensandboxApiKeySeed {
    OpensandboxApiKeySeed {
        key_id: key_id.to_string(),
        tenant_id: tenant_id.to_string(),
        secret: secret.into(),
    }
}

fn template(template_id: &str, enabled: bool) -> OpensandboxTemplateSeed {
    OpensandboxTemplateSeed {
        template_id: template_id.to_string(),
        image: IMAGE.to_string(),
        enabled,
        ..Default::default()
    }
}

fn instance(sandbox_id: &str, tenant: &str, key_id: &str) -> OpensandboxInstanceRecord {
    let now = chrono::Utc::now().timestamp_micros();
    OpensandboxInstanceRecord {
        sandbox_id: sandbox_id.to_string(),
        tenant_id: tenant.to_string(),
        key_id: Some(key_id.to_string()),
        template_id: "osb-base".to_string(),
        template_revision: 1,
        image: IMAGE.to_string(),
        image_digest: None,
        runtime_class: None,
        cpu_millicores: 1000,
        memory_mib: 2048,
        execd_port: 44772,
        desired_state: OpensandboxInstanceState::Pending,
        instance_revision: 1,
        namespace: "nuwax-e2b".to_string(),
        pod_name: String::new(),
        pod_uid: None,
        execd_token_hash: String::new(),
        encrypted_execd_token: None,
        revoke_generation: 1,
        env: Vec::new(),
        metadata: Default::default(),
        failure_reason: None,
        created_at_us: now,
        updated_at_us: now,
        ready_at_us: None,
        expires_at_us: None,
        hard_deadline_us: None,
        create_deadline_us: now + 25_000_000,
        terminated_at_us: None,
    }
}

fn pod_params(pod_name: &str, execd_token: &str) -> SandboxPodParams {
    SandboxPodParams {
        name: pod_name.to_string(),
        image: IMAGE.to_string(),
        runtime_class: None,
        cpu_millicores: 1000,
        memory_mib: 2048,
        runtime: SandboxRuntime::ExecD {
            access_token_hash: sha256_hex(execd_token),
        },
        max_lifetime_seconds: 3_600,
        env: Vec::new(),
        volume_mounts: Vec::new(),
        priority_class_name: None,
    }
}
