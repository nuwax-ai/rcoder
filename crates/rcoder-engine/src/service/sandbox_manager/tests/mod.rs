//! E2B 编排核心里"没人推进的实例"的用例：补池器停手时收掉在建的保温实例，回收器收掉创建途中被丢下的实例。
//!
//! 存储与 K8s 都是替身（见 [`fakes`]），补池器、回收器与 kill 走的是真实的调用链。
//!
//! 都是 2026-11-30 在 31.45 上验 OpenSandbox 温池的滚动发布时带出来的：rcoder 关机不等 detached 的后台任务，
//! 任务手上的半成品会留在库里和集群里（`specs/p1b-e2e/VERIFY-WARM.md` §8.4）。

mod claim_budget_tests;
mod claim_fallback_tests;
mod fakes;
mod ownership_tests;
mod reaper_tests;
mod shutdown_tests;
mod warm_pool_tests;

use std::sync::Arc;
use std::time::{Duration, Instant};

use shared_types::sandbox::{
    SandboxInstanceRecord, SandboxInstanceState, SandboxStore, SandboxTemplateSpec,
    SandboxTemplateSummary, WarmPoolOwnership,
};

use super::{SandboxManager, WARM_POOL_KEY_ID, WARM_POOL_TENANT};
use crate::config::E2bSandboxConfig;
use crate::service::test_support::{FixedWarmPoolOwnership, MutableWarmPoolOwnership};
use fakes::{FakeApiServer, MemoryStore};

const TOKEN_KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const NAMESPACE: &str = "sbx-test";
pub(super) const MICROS_PER_SECOND: i64 = 1_000_000;

/// 一个开了温池的编排核心：模板 [`TEMPLATE`] 保温 1 个，创建预算由用例定。
pub(super) struct Harness {
    pub store: Arc<MemoryStore>,
    pub api: FakeApiServer,
    pub manager: Arc<SandboxManager>,
}

pub(super) const TEMPLATE: &str = "tpl";

impl Harness {
    pub async fn new(create_ready_timeout_seconds: u64) -> Self {
        Self::with_options(create_ready_timeout_seconds, true, None).await
    }

    /// 定制温池开关与优先级类；模板规格仍由 [`Self::seed_template`] 写入。
    pub async fn with_options(
        create_ready_timeout_seconds: u64,
        warm_pool_enabled: bool,
        priority_class_name: Option<String>,
    ) -> Self {
        Self::with_ownership(
            create_ready_timeout_seconds,
            warm_pool_enabled,
            priority_class_name,
            Arc::new(FixedWarmPoolOwnership(true)),
        )
        .await
    }

    /// 可控所有权：用例可以在运行中模拟 owner 丢失与重新接手。
    pub async fn with_mutable_ownership(
        create_ready_timeout_seconds: u64,
        warm_pool_enabled: bool,
    ) -> (Self, Arc<MutableWarmPoolOwnership>) {
        let ownership = Arc::new(MutableWarmPoolOwnership::default());
        ownership.set(true);
        let harness = Self::with_ownership(
            create_ready_timeout_seconds,
            warm_pool_enabled,
            None,
            ownership.clone(),
        )
        .await;
        (harness, ownership)
    }

    async fn with_ownership(
        create_ready_timeout_seconds: u64,
        warm_pool_enabled: bool,
        priority_class_name: Option<String>,
        warm_pool_ownership: Arc<dyn WarmPoolOwnership>,
    ) -> Self {
        let store = Arc::new(MemoryStore::default());
        let api = FakeApiServer::start(NAMESPACE).await;
        let config = E2bSandboxConfig {
            enabled: true,
            namespace: NAMESPACE.to_string(),
            token_key_hex: TOKEN_KEY.to_string(),
            create_ready_timeout_seconds,
            warm_pool_enabled,
            // 补池器允许的最小周期；第一个周期立刻就跑。
            warm_pool_interval_seconds: 10,
            warm_idle_ttl_seconds: 60,
            warm_pool_priority_class_name: priority_class_name,
            templates: Vec::new(),
            ..Default::default()
        };
        let manager = SandboxManager::new(store.clone(), api.k8s(), &config, warm_pool_ownership)
            .expect("valid config");
        let harness = Self {
            store,
            api,
            manager: Arc::new(manager),
        };
        harness.seed_template(TEMPLATE, 1, true, 1).await;
        harness
    }

    /// 写一个模板头与它的（不可变）修订规格。同号重复写入沿用第一条，和 PG 一样。
    pub async fn seed_template(
        &self,
        template_id: &str,
        revision: i64,
        enabled: bool,
        warm_target: i64,
    ) {
        self.store
            .seed_template(
                &SandboxTemplateSummary {
                    template_id: template_id.to_string(),
                    display_name: None,
                    enabled,
                    current_revision: revision,
                },
                &SandboxTemplateSpec {
                    template_id: template_id.to_string(),
                    revision,
                    image: "envd:test".to_string(),
                    image_digest: None,
                    envd_version: "0.1.0".to_string(),
                    runtime_class: None,
                    cpu_millicores: 1000,
                    memory_mib: 1024,
                    default_user: "user".to_string(),
                    default_workdir: "/home/user".to_string(),
                    default_env: Vec::new(),
                    ttl_max_seconds: 600,
                    warm_target,
                },
            )
            .await
            .expect("seed the template");
    }

    pub fn row(&self, sandbox_id: &str) -> Option<SandboxInstanceRecord> {
        self.store.row(sandbox_id)
    }
}

/// 不经编排核心，直接造一行保温实例的样子（系统租户、占位 key）；创建时刻由用例定。
pub(super) fn warm_row(
    sandbox_id: &str,
    created_at_us: i64,
    desired_state: SandboxInstanceState,
) -> SandboxInstanceRecord {
    SandboxInstanceRecord {
        sandbox_id: sandbox_id.to_string(),
        tenant_id: WARM_POOL_TENANT.to_string(),
        key_id: WARM_POOL_KEY_ID.to_string(),
        template_id: TEMPLATE.to_string(),
        template_revision: 1,
        image: "envd:test".to_string(),
        image_digest: None,
        envd_version: "0.1.0".to_string(),
        runtime_class: None,
        cpu_millicores: 1000,
        memory_mib: 1024,
        desired_state,
        observed_state: None,
        instance_revision: 1,
        namespace: NAMESPACE.to_string(),
        pod_name: format!("e2b-warm-{sandbox_id}"),
        pod_uid: None,
        token_hash: "hash".to_string(),
        encrypted_token: None,
        token_generation: 1,
        env: Vec::new(),
        metadata: None,
        idempotency_key: None,
        failure_reason: None,
        created_at_us,
        updated_at_us: created_at_us,
        ready_at_us: None,
        // 补池器落行时就把闲置到期时间写下（Provisioning 与 WarmReady 都有）
        expires_at_us: Some(created_at_us + 3_600 * MICROS_PER_SECOND),
        hard_deadline_us: None,
        deleted_at_us: None,
    }
}

/// 等条件成立，最多 5 秒。
pub(super) async fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 叫停一个后台任务（回收器 / 补池器）并等它退出，最多 5 秒。
pub(super) async fn stop(
    shutdown: tokio::sync::broadcast::Sender<()>,
    task: tokio::task::JoinHandle<()>,
) {
    shutdown.send(()).expect("the background task is listening");
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the background task stops on the shutdown signal")
        .expect("the background task never panics");
}
