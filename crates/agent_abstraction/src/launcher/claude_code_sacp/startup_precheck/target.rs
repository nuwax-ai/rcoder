//! 探测目标：从 agent 的最终环境变量里找出它实际会使用的模型接口。
//!
//! nuwaxcode 按 `OPENCODE_MODEL` 第一段的 provider 选接口，地址和密钥按各 provider 自己的
//! 优先级读环境变量（`packages/opencode/src/provider/provider.ts`）：
//!
//! - `openai-compatible/<模型>`：Chat Completions。地址 `OPENCODE_OPENAI_API_BASE` →
//!   `OPENCODE_API_BASE` → `OPENAI_BASE_URL`，密钥 `OPENCODE_OPENAI_API_KEY` →
//!   `OPENCODE_API_KEY` → `OPENAI_API_KEY`；
//! - `anthropic-compatible/<模型>`：Messages。地址 `OPENCODE_ANTHROPIC_API_BASE` →
//!   `ANTHROPIC_BASE_URL`，密钥 `OPENCODE_ANTHROPIC_API_KEY` → `ANTHROPIC_API_KEY`；
//! - `anthropic/<模型>`：Messages。`ANTHROPIC_BASE_URL` / `ANTHROPIC_API_KEY`。
//!
//! 其它 provider（`openai` 走 Responses API，`xai`、`deepseek` 等读各自的密钥变量）预检不会
//! 探测，明确跳过，不按环境变量去猜：猜错时打的是 agent 根本不用的入口，结论与 agent 无关。
//! 没有 `OPENCODE_MODEL` 时（claude-code-acp 这类只认 `ANTHROPIC_*` 的 agent），只有单独配置了
//! Anthropic 一族才探测。

use std::collections::HashMap;
use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};

use super::super::types::{
    ENV_ANTHROPIC_API_KEY, ENV_ANTHROPIC_BASE_URL, ENV_ANTHROPIC_MODEL, ENV_OPENAI_API_KEY,
    ENV_OPENAI_BASE_URL, ENV_OPENCODE_MODEL,
};
use crate::launcher::model_env::SERVICE_UUID_PLACEHOLDER;

const ENV_OPENCODE_OPENAI_API_BASE: &str = "OPENCODE_OPENAI_API_BASE";
const ENV_OPENCODE_OPENAI_API_KEY: &str = "OPENCODE_OPENAI_API_KEY";
const ENV_OPENCODE_API_BASE: &str = "OPENCODE_API_BASE";
const ENV_OPENCODE_API_KEY: &str = "OPENCODE_API_KEY";
const ENV_OPENCODE_ANTHROPIC_API_BASE: &str = "OPENCODE_ANTHROPIC_API_BASE";
const ENV_OPENCODE_ANTHROPIC_API_KEY: &str = "OPENCODE_ANTHROPIC_API_KEY";

/// `OPENCODE_MODEL` 第一段：Chat Completions
const OPENAI_COMPATIBLE_PROVIDER: &str = "openai-compatible";
/// `OPENCODE_MODEL` 第一段：Messages，读通用的 `ANTHROPIC_*`
const ANTHROPIC_PROVIDER: &str = "anthropic";
/// `OPENCODE_MODEL` 第一段：Messages，读 nuwaxcode 自己的 `OPENCODE_ANTHROPIC_API_*`
const ANTHROPIC_COMPATIBLE_PROVIDER: &str = "anthropic-compatible";

const OPENAI_COMPATIBLE_BASE_URL_ENV: &str =
    "OPENCODE_OPENAI_API_BASE / OPENCODE_API_BASE / OPENAI_BASE_URL";
const ANTHROPIC_COMPATIBLE_BASE_URL_ENV: &str = "OPENCODE_ANTHROPIC_API_BASE / ANTHROPIC_BASE_URL";

/// agent 环境变量里与模型接口有关的几项。预检任务只拿这份快照，不持有整张环境表。
#[derive(Default, PartialEq, Eq)]
pub(super) struct ModelEnvSnapshot {
    openai_base_url: Option<String>,
    openai_api_key: Option<String>,
    opencode_model: Option<String>,
    anthropic_base_url: Option<String>,
    anthropic_api_key: Option<String>,
    anthropic_model: Option<String>,
    opencode_openai_api_base: Option<String>,
    opencode_openai_api_key: Option<String>,
    opencode_api_base: Option<String>,
    opencode_api_key: Option<String>,
    opencode_anthropic_api_base: Option<String>,
    opencode_anthropic_api_key: Option<String>,
}

// 手写 Debug：派生实现会把四把密钥原样打出来。
impl fmt::Debug for ModelEnvSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelEnvSnapshot")
            .field("openai_base_url", &self.openai_base_url)
            .field("openai_api_key", &set_or_not(&self.openai_api_key))
            .field("opencode_model", &self.opencode_model)
            .field("anthropic_base_url", &self.anthropic_base_url)
            .field("anthropic_api_key", &set_or_not(&self.anthropic_api_key))
            .field("anthropic_model", &self.anthropic_model)
            .field("opencode_openai_api_base", &self.opencode_openai_api_base)
            .field(
                "opencode_openai_api_key",
                &set_or_not(&self.opencode_openai_api_key),
            )
            .field("opencode_api_base", &self.opencode_api_base)
            .field("opencode_api_key", &set_or_not(&self.opencode_api_key))
            .field(
                "opencode_anthropic_api_base",
                &self.opencode_anthropic_api_base,
            )
            .field(
                "opencode_anthropic_api_key",
                &set_or_not(&self.opencode_anthropic_api_key),
            )
            .finish()
    }
}

fn set_or_not(secret: &Option<String>) -> &'static str {
    match secret {
        Some(_) => "[redacted]",
        None => "<unset>",
    }
}

impl ModelEnvSnapshot {
    pub(super) fn from_env(env: &HashMap<String, String>) -> Self {
        let non_empty = |key: &str| {
            env.get(key)
                .map(String::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
        };
        Self {
            openai_base_url: non_empty(ENV_OPENAI_BASE_URL),
            openai_api_key: non_empty(ENV_OPENAI_API_KEY),
            opencode_model: non_empty(ENV_OPENCODE_MODEL),
            anthropic_base_url: non_empty(ENV_ANTHROPIC_BASE_URL),
            anthropic_api_key: non_empty(ENV_ANTHROPIC_API_KEY),
            anthropic_model: non_empty(ENV_ANTHROPIC_MODEL),
            opencode_openai_api_base: non_empty(ENV_OPENCODE_OPENAI_API_BASE),
            opencode_openai_api_key: non_empty(ENV_OPENCODE_OPENAI_API_KEY),
            opencode_api_base: non_empty(ENV_OPENCODE_API_BASE),
            opencode_api_key: non_empty(ENV_OPENCODE_API_KEY),
            opencode_anthropic_api_base: non_empty(ENV_OPENCODE_ANTHROPIC_API_BASE),
            opencode_anthropic_api_key: non_empty(ENV_OPENCODE_ANTHROPIC_API_KEY),
        }
    }
}

/// 探测使用的模型接口协议
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ProbeProtocol {
    /// OpenAI 兼容：`POST {base_url}/chat/completions`
    OpenAiCompatible,
    /// Anthropic Messages：`POST {base_url}/v1/messages`
    Anthropic,
}

impl ProbeProtocol {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => OPENAI_COMPATIBLE_PROVIDER,
            Self::Anthropic => ANTHROPIC_PROVIDER,
        }
    }
}

/// 一次模型探测要打的接口，全部取自 agent 实际拿到的环境变量
#[derive(Clone, PartialEq, Eq)]
pub(super) struct ModelProbeTarget {
    pub(super) protocol: ProbeProtocol,
    pub(super) base_url: String,
    pub(super) model: String,
    pub(super) api_key: String,
}

impl fmt::Debug for ModelProbeTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelProbeTarget")
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &"[redacted]")
            .finish()
    }
}

/// agent 环境里没有可探测的模型接口的原因
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ModelProbeSkip {
    /// 什么都没配，或者有地址但没有模型名
    NoEndpoint,
    /// `OPENCODE_MODEL` 选了这一族，但对应的地址变量一个都没配
    BaseUrlMissing {
        protocol: ProbeProtocol,
        base_url_env: &'static str,
    },
    /// `OPENCODE_MODEL` 选了预检不探测的 provider：走别的协议，或读别的密钥变量
    UnsupportedProvider(String),
}

impl ModelProbeSkip {
    pub(super) fn as_str(&self) -> String {
        match self {
            Self::NoEndpoint => "no model endpoint in agent env".to_owned(),
            Self::BaseUrlMissing {
                protocol,
                base_url_env,
            } => format!(
                "OPENCODE_MODEL selects {} but its base URL is unset (checked in order: {})",
                protocol.as_str(),
                base_url_env
            ),
            Self::UnsupportedProvider(provider) => format!(
                "OPENCODE_MODEL selects provider `{provider}`, which the precheck does not probe"
            ),
        }
    }
}

pub(super) fn resolve(env: &ModelEnvSnapshot) -> Result<ModelProbeTarget, ModelProbeSkip> {
    match env.opencode_model.as_deref() {
        Some(model) => resolve_nuwaxcode_provider(env, model),
        None => resolve_without_opencode_model(env),
    }
}

fn resolve_nuwaxcode_provider(
    env: &ModelEnvSnapshot,
    model: &str,
) -> Result<ModelProbeTarget, ModelProbeSkip> {
    // 与 nuwaxcode 的 parseModel 一致：第一段是 provider，其余（可含斜杠）是模型名
    let (provider, model_id) = model.trim().split_once('/').unwrap_or((model.trim(), ""));
    match provider {
        OPENAI_COMPATIBLE_PROVIDER => build(
            ProbeProtocol::OpenAiCompatible,
            first_set([
                &env.opencode_openai_api_base,
                &env.opencode_api_base,
                &env.openai_base_url,
            ]),
            model_id,
            first_set([
                &env.opencode_openai_api_key,
                &env.opencode_api_key,
                &env.openai_api_key,
            ]),
            OPENAI_COMPATIBLE_BASE_URL_ENV,
        ),
        ANTHROPIC_COMPATIBLE_PROVIDER => build(
            ProbeProtocol::Anthropic,
            first_set([&env.opencode_anthropic_api_base, &env.anthropic_base_url]),
            model_id,
            first_set([&env.opencode_anthropic_api_key, &env.anthropic_api_key]),
            ANTHROPIC_COMPATIBLE_BASE_URL_ENV,
        ),
        ANTHROPIC_PROVIDER => build(
            ProbeProtocol::Anthropic,
            env.anthropic_base_url.as_deref(),
            model_id,
            env.anthropic_api_key.as_deref(),
            ENV_ANTHROPIC_BASE_URL,
        ),
        other => Err(ModelProbeSkip::UnsupportedProvider(other.to_owned())),
    }
}

fn resolve_without_opencode_model(
    env: &ModelEnvSnapshot,
) -> Result<ModelProbeTarget, ModelProbeSkip> {
    match (
        env.anthropic_base_url.as_deref(),
        env.openai_base_url.as_deref(),
    ) {
        // 只配了 Anthropic 一族：agent 只可能用它（claude-code-acp 读 ANTHROPIC_*）
        (Some(base_url), None) => build(
            ProbeProtocol::Anthropic,
            Some(base_url),
            env.anthropic_model.as_deref().unwrap_or_default(),
            env.anthropic_api_key.as_deref(),
            ENV_ANTHROPIC_BASE_URL,
        ),
        // 两族都配、或只有 OpenAI 一族：没有 OPENCODE_MODEL 就不知道 agent 用哪个入口、模型名是什么
        (Some(_), Some(_)) | (None, Some(_)) | (None, None) => Err(ModelProbeSkip::NoEndpoint),
    }
}

/// 优先级链里第一个有值的变量
fn first_set<const N: usize>(values: [&Option<String>; N]) -> Option<&str> {
    values
        .into_iter()
        .flatten()
        .map(String::as_str)
        .find(|value| !value.trim().is_empty())
}

fn build(
    protocol: ProbeProtocol,
    base_url: Option<&str>,
    model: &str,
    api_key: Option<&str>,
    base_url_env: &'static str,
) -> Result<ModelProbeTarget, ModelProbeSkip> {
    let Some(base_url) = base_url else {
        return Err(ModelProbeSkip::BaseUrlMissing {
            protocol,
            base_url_env,
        });
    };
    let model = model.trim();
    if model.is_empty() {
        return Err(ModelProbeSkip::NoEndpoint);
    }
    Ok(ModelProbeTarget {
        protocol,
        base_url: base_url.trim().to_owned(),
        model: model.to_owned(),
        api_key: api_key.unwrap_or_default().to_owned(),
    })
}

/// 冷却键：协议、地址、模型名和密钥身份都相同的探测在窗口内复用结果。
///
/// 密钥只以哈希指纹参与比较，不保存明文。地址里代理模式专属的 service_uuid 被抹回占位符，
/// 这样同一上游的连续启动（每次 uuid 都不同）仍能命中冷却。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct CooldownKey {
    protocol: ProbeProtocol,
    base_url: String,
    model: String,
    credential: u64,
}

impl CooldownKey {
    pub(super) fn new(
        target: &ModelProbeTarget,
        credential_identity: &str,
        service_uuid: Option<&str>,
    ) -> Self {
        let base_url = match service_uuid.filter(|uuid| !uuid.is_empty()) {
            Some(uuid) => target.base_url.replace(uuid, SERVICE_UUID_PLACEHOLDER),
            None => target.base_url.clone(),
        };
        Self {
            protocol: target.protocol,
            base_url,
            model: target.model.clone(),
            credential: credential_fingerprint(credential_identity),
        }
    }
}

fn credential_fingerprint(credential: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    credential.hash(&mut hasher);
    hasher.finish()
}
