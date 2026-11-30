//! OpenSandbox 兼容门面的核心：实例的生命周期、代理凭据、回收。
//!
//! 关键不变量：
//! - create 同步等到实例 Running 才返回；在此之前 execd 的鉴权链必须被验证过
//!   （带令牌的请求成功、错令牌被拒）。
//! - 实例行先于 Pod 存在，并带创建预算 `create_deadline_us`：进程在创建途中死掉，
//!   回收器按它收敛，不留孤儿 Pod。
//! - 补池器收到停止信号时把在建的保温实例当场收尾，而且只在 Pod 建出来之后才收：建 Pod 的请求
//!   中途放手的话，Pod 可能随后才落库，没有人会再删它。
//! - 销毁先撤销（撤销代次 +1、到期时间置 0），后删 Pod：撤销一落库，此前签发的代理凭据全部失效。
//! - 变更顺序 = 先持久化意图再产生外部副作用；Pod 删除结果未知时留在 Stopping，
//!   由回收器重试，不静默宣称完成。
//! - 租户 env 经沙箱里的 `EXECD_ENVS` 文件下发（见 [`env_file`]），写完才发布实例。
//! - 温池（[`warm`]）不改变对外的契约：保温实例没有主，对租户的每个请求都表现为不存在；
//!   认领是一条 CAS，认领之后的任何失败都回落冷启动。

mod create;
mod credential;
mod diagnostics;
mod env_file;
mod lifecycle;
mod reaper;
pub mod runtime;
mod warm;

const MICROS_PER_SECOND: i64 = 1_000_000;
/// Pod 的 `activeDeadlineSeconds` 在 hard deadline 之外多留的余量（秒）：给删除留时间。
const POD_DEADLINE_GRACE_SECONDS: i64 = 120;

#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::Duration;

use shared_types::sandbox::{
    BOOTSTRAP_ONLY_PORT, OpensandboxApiKeyRecord, OpensandboxControl, OpensandboxCreateRequest,
    OpensandboxDataPlane, OpensandboxDiagnosticContent, OpensandboxDiagnosticContext,
    OpensandboxDiagnosticKind, OpensandboxEndpoint, OpensandboxError, OpensandboxInstanceRecord,
    OpensandboxListQuery, OpensandboxPage, OpensandboxRoute, OpensandboxSandboxView,
    OpensandboxStore, OpensandboxTarget, SandboxPrincipal, SandboxStoreError, WarmPoolOwnership,
    sha256_hex,
};

use crate::config::{OpensandboxSandboxConfig, OpensandboxTemplateSeed};
use crate::service::sandbox_token_cipher::SandboxTokenCipher;
use credential::CredentialSigner;
use docker_manager::runtime::k8s_sandbox::SandboxPodParams;
use rand::RngExt;
use runtime::OpensandboxRuntime;
use warm::WarmSettings;

pub struct OpensandboxManager {
    store: Arc<dyn OpensandboxStore>,
    runtime: Arc<dyn OpensandboxRuntime>,
    cipher: SandboxTokenCipher,
    signer: CredentialSigner,
    namespace: String,
    endpoint_authority: String,
    create_budget: Duration,
    unschedulable_grace: Duration,
    allowed_ports: Vec<u16>,
    /// 温池参数；`targets` 为空 = 没开。
    warm: WarmSettings,
    /// 温池后台收敛的单 owner 门控；create 与认领不受影响。
    warm_pool_ownership: Arc<dyn WarmPoolOwnership>,
    /// 池子里少了一个（被认领、被回收）时叫醒补池器，马上补，不等下一个周期。
    warm_refill: tokio::sync::Notify,
    /// 补池器收到停止信号了：在建的保温实例不再等到就绪，当场收尾。
    warm_stop: tokio::sync::watch::Sender<bool>,
}

impl OpensandboxManager {
    /// 组装并校验配置。任何一项不合法都返回错误：`enabled=true` 时由组合根 fail-fast。
    pub fn new(
        store: Arc<dyn OpensandboxStore>,
        runtime: Arc<dyn OpensandboxRuntime>,
        config: &OpensandboxSandboxConfig,
        warm_pool_ownership: Arc<dyn WarmPoolOwnership>,
    ) -> Result<Self, String> {
        let cipher = SandboxTokenCipher::new(&config.token_key_hex, "opensandbox_sandbox")?;
        let keys: Vec<(&str, &str)> = config
            .credential_keys
            .iter()
            .map(|key| (key.key_id.as_str(), key.secret.expose()))
            .collect();
        let signer = CredentialSigner::new(&keys, &config.active_credential_key_id)?;
        let endpoint_authority = validate_endpoint_authority(&config.endpoint_authority)?;
        validate_api_keys(&config.api_keys)?;
        for template in &config.templates {
            validate_template(template)?;
        }
        for port in &config.allowed_ports {
            let valid = (1..=65535).contains(port) && *port as u16 != BOOTSTRAP_ONLY_PORT;
            if !valid {
                return Err(format!(
                    "opensandbox_sandbox.allowed_ports: invalid port {port} (18080 is reserved for SDK bootstrap)"
                ));
            }
        }
        if config.create_budget_seconds == 0 {
            return Err(
                "opensandbox_sandbox.create_budget_seconds must be greater than 0".to_string(),
            );
        }
        let warm = warm::settings(config)?;
        Ok(Self {
            store,
            runtime,
            cipher,
            signer,
            namespace: config.namespace.clone(),
            endpoint_authority,
            create_budget: Duration::from_secs(config.create_budget_seconds),
            unschedulable_grace: Duration::from_secs(config.unschedulable_grace_seconds),
            allowed_ports: config
                .allowed_ports
                .iter()
                .map(|port| *port as u16)
                .collect(),
            warm,
            warm_pool_ownership,
            warm_refill: tokio::sync::Notify::new(),
            warm_stop: tokio::sync::watch::channel(false).0,
        })
    }

    /// 温池开了吗（有模板要保温）。
    pub fn warm_pool_enabled(&self) -> bool {
        self.warm.enabled()
    }

    /// 幂等种子（配置驱动）。在 `recover` 与回收器启动之前调用。
    ///
    /// 只走启动路径，错误直接给运维看：带配置路径与库里的实际情况，不折成对外的错误码。
    /// 任一条种子失败都让启动失败——带着残缺的注册表接请求，创建会以 400 的面目报"模板不存在"。
    pub async fn seed_registry(&self, config: &OpensandboxSandboxConfig) -> Result<(), String> {
        for seed in &config.api_keys {
            self.store
                .seed_api_key(&OpensandboxApiKeyRecord {
                    key_id: seed.key_id.clone(),
                    tenant_id: seed.tenant_id.clone(),
                    public_prefix: seed.secret.chars().take(8).collect(),
                    key_hash: sha256_hex(seed.secret.expose()),
                    created_at_us: chrono::Utc::now().timestamp_micros(),
                })
                .await
                .map_err(|error| {
                    format!("opensandbox_sandbox.api_keys: {:?}: {error}", seed.key_id)
                })?;
        }
        for seed in &config.templates {
            self.store
                .seed_template(&spec_of(seed), seed.enabled)
                .await
                .map_err(|error| {
                    format!(
                        "opensandbox_sandbox.templates: {:?}: {error}",
                        seed.template_id
                    )
                })?;
        }
        Ok(())
    }
}

fn spec_of(seed: &OpensandboxTemplateSeed) -> shared_types::sandbox::OpensandboxTemplateSpec {
    shared_types::sandbox::OpensandboxTemplateSpec {
        template_id: seed.template_id.clone(),
        revision: seed.revision,
        image: seed.image.clone(),
        image_digest: seed.image_digest.clone(),
        execd_port: seed.execd_port,
        runtime_class: seed.runtime_class.clone().filter(|value| !value.is_empty()),
        default_cpu_millicores: seed.default_cpu_millicores,
        default_memory_mib: seed.default_memory_mib,
        max_cpu_millicores: seed.max_cpu_millicores,
        max_memory_mib: seed.max_memory_mib,
        ttl_max_seconds: seed.ttl_max_seconds,
    }
}

/// endpoint 的 authority：非空、不带 scheme、没有首尾空白、不以斜杠结尾、不含查询串与片段。
fn validate_endpoint_authority(authority: &str) -> Result<String, String> {
    let invalid =
        |reason: &str| format!("opensandbox_sandbox.endpoint_authority {authority:?}: {reason}");
    if authority.is_empty() {
        return Err(invalid("must not be empty when OpenSandbox is enabled"));
    }
    let lower = authority.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Err(invalid("must not include a scheme"));
    }
    if authority.trim() != authority {
        return Err(invalid("must not start or end with whitespace"));
    }
    if authority.ends_with('/') {
        return Err(invalid("must not end with '/'"));
    }
    if authority.contains(['?', '#']) || authority.chars().any(char::is_whitespace) {
        return Err(invalid("must be a bare host[:port][/prefix]"));
    }
    Ok(authority.to_string())
}

fn validate_api_keys(seeds: &[crate::config::OpensandboxApiKeySeed]) -> Result<(), String> {
    for (index, seed) in seeds.iter().enumerate() {
        if seed.key_id.is_empty() || seed.tenant_id.is_empty() || seed.secret.is_empty() {
            return Err(format!(
                "opensandbox_sandbox.api_keys[{index}]: key_id, tenant_id and secret must not be empty"
            ));
        }
        // 保温实例挂在这个租户名下（不挂任何 key）。真有 API key 配了同一个租户名，
        // 它就能列出、销毁保温实例。
        if seed.tenant_id == warm::WARM_POOL_TENANT {
            return Err(format!(
                "opensandbox_sandbox.api_keys[{index}]: tenant_id {:?} is reserved for the warm pool",
                warm::WARM_POOL_TENANT
            ));
        }
        if seeds[..index]
            .iter()
            .any(|other| other.key_id == seed.key_id)
        {
            return Err(format!(
                "opensandbox_sandbox.api_keys: duplicate key_id {:?}",
                seed.key_id
            ));
        }
        // 两把 key 共用 secret 时，按摘要查出来的是哪一把不确定：租户归属会跟着漂。
        if seeds[..index]
            .iter()
            .any(|other| other.secret == seed.secret)
        {
            return Err(format!(
                "opensandbox_sandbox.api_keys: {:?} shares its secret with another key",
                seed.key_id
            ));
        }
    }
    Ok(())
}

fn validate_template(seed: &OpensandboxTemplateSeed) -> Result<(), String> {
    let invalid = |reason: &str| {
        format!(
            "opensandbox_sandbox.templates: {:?}: {reason}",
            seed.template_id
        )
    };
    if seed.template_id.is_empty() || seed.image.is_empty() {
        return Err(invalid("template_id and image must not be empty"));
    }
    if !(1..=65535).contains(&seed.execd_port) {
        return Err(invalid("execd_port must be a valid port"));
    }
    if seed.default_cpu_millicores <= 0
        || seed.default_cpu_millicores > seed.max_cpu_millicores
        || seed.default_memory_mib <= 0
        || seed.default_memory_mib > seed.max_memory_mib
    {
        return Err(invalid(
            "defaults must be positive and must not exceed the maximums",
        ));
    }
    if seed.ttl_max_seconds < create::MIN_TIMEOUT_SECONDS {
        return Err(invalid(&format!(
            "ttl_max_seconds must be at least {}",
            create::MIN_TIMEOUT_SECONDS
        )));
    }
    Ok(())
}

/// 存储故障一律是内部错误：细节进日志，不进响应。
pub(super) fn store(error: SandboxStoreError) -> OpensandboxError {
    tracing::warn!(error = %error, "opensandbox storage failure");
    OpensandboxError::internal()
}

/// 内部错误：细节进日志，对外是固定的 500。
pub(super) fn internal(context: &str) -> OpensandboxError {
    log_internal(context);
    OpensandboxError::internal()
}

/// 只记日志的内部错误（响应另由调用方给出）。
pub(super) fn log_internal(context: &str) {
    tracing::warn!(context, "opensandbox internal error");
}

pub(super) fn now_us() -> i64 {
    chrono::Utc::now().timestamp_micros()
}

pub(super) fn micros_to_datetime(micros: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp_micros(micros).unwrap_or_default()
}

fn random_id(len: usize) -> String {
    const ALPHABET: &[u8] = b"0123456789abcdef";
    let mut rng = rand::rng();
    (0..len)
        .map(|_| ALPHABET[rng.random_range(0u8..16) as usize] as char)
        .collect()
}

pub(super) fn random_token() -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::rng();
    (0..32)
        .map(|_| ALPHABET[rng.random_range(0u8..36) as usize] as char)
        .collect()
}

/// Pod 的 activeDeadlineSeconds：不可续期的硬顶，再多留创建预算与一段余量。
///
/// 保温实例的 hard deadline 是"闲置窗口 + 模板存活上限"，所以它的 Pod 在保温时就拿到了
/// "闲置窗口 + 存活上限 + 预算 + 余量"；认领时再往下调（见 [`warm`]）。
pub(super) fn pod_lifetime_seconds(
    record: &OpensandboxInstanceRecord,
    create_budget: Duration,
) -> i64 {
    let hard_deadline_us = record.hard_deadline_us.unwrap_or(record.create_deadline_us);
    let pod_start_us = record.created_at_us;
    hard_deadline_us.saturating_sub(pod_start_us) / MICROS_PER_SECOND
        + create_budget.as_secs() as i64
        + POD_DEADLINE_GRACE_SECONDS
}

/// Pod 规格。访问令牌只以 sha256 校验子进 Pod：execd 拿摘要去验请求头里的明文，
/// Pod 规格里因此没有能直接拿来调 execd 的凭据。
pub(super) fn pod_params(
    record: &OpensandboxInstanceRecord,
    create_budget: Duration,
    priority_class_name: Option<String>,
) -> SandboxPodParams {
    SandboxPodParams {
        name: record.pod_name.clone(),
        image: record.image.clone(),
        runtime_class: record.runtime_class.clone(),
        cpu_millicores: record.cpu_millicores,
        memory_mib: record.memory_mib,
        runtime: docker_manager::runtime::k8s_sandbox::SandboxRuntime::ExecD {
            access_token_hash: record.execd_token_hash.clone(),
        },
        max_lifetime_seconds: pod_lifetime_seconds(record, create_budget),
        // 租户的 env 不进 Pod，只告诉 execd 去哪里读 env 文件（见 `env_file`）。
        env: vec![(
            env_file::EXECD_ENVS_VAR.to_string(),
            env_file::EXECD_ENV_FILE.to_string(),
        )],
        volume_mounts: Vec::new(),
        priority_class_name,
    }
}

#[async_trait::async_trait]
impl OpensandboxControl for OpensandboxManager {
    async fn authenticate(&self, api_key: &str) -> Result<SandboxPrincipal, OpensandboxError> {
        lifecycle::authenticate(self, api_key).await
    }

    async fn create(
        &self,
        principal: &SandboxPrincipal,
        request: OpensandboxCreateRequest,
    ) -> Result<OpensandboxSandboxView, OpensandboxError> {
        create::create(self, principal, request).await
    }

    async fn get(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
    ) -> Result<OpensandboxSandboxView, OpensandboxError> {
        lifecycle::get(self, principal, sandbox_id).await
    }

    async fn list(
        &self,
        principal: &SandboxPrincipal,
        query: OpensandboxListQuery,
    ) -> Result<OpensandboxPage, OpensandboxError> {
        lifecycle::list(self, principal, query).await
    }

    async fn kill(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
    ) -> Result<(), OpensandboxError> {
        lifecycle::kill(self, principal, sandbox_id).await
    }

    async fn renew_expiration(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
        expires_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<chrono::DateTime<chrono::Utc>, OpensandboxError> {
        lifecycle::renew_expiration(self, principal, sandbox_id, expires_at).await
    }

    async fn endpoint(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
        port: u16,
    ) -> Result<OpensandboxEndpoint, OpensandboxError> {
        lifecycle::endpoint(self, principal, sandbox_id, port).await
    }

    async fn patch_metadata(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
        patch: &std::collections::BTreeMap<String, Option<String>>,
    ) -> Result<OpensandboxSandboxView, OpensandboxError> {
        lifecycle::patch_metadata(self, principal, sandbox_id, patch).await
    }

    async fn diagnostic_context(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
    ) -> Result<OpensandboxDiagnosticContext, OpensandboxError> {
        diagnostics::context(self, principal, sandbox_id).await
    }

    async fn diagnostics(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
        kind: OpensandboxDiagnosticKind,
        scope: &str,
    ) -> Result<OpensandboxDiagnosticContent, OpensandboxError> {
        diagnostics::content(self, principal, sandbox_id, kind, scope).await
    }
}

#[async_trait::async_trait]
impl OpensandboxDataPlane for OpensandboxManager {
    async fn authorize(
        &self,
        route: OpensandboxRoute<'_>,
        credential: &str,
    ) -> Result<OpensandboxTarget, OpensandboxError> {
        lifecycle::authorize(self, route, credential).await
    }
}
