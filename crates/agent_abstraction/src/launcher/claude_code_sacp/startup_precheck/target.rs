//! 探测目标：从 agent 的最终环境变量里找出它实际会使用的模型接口。
//!
//! nuwaxcode 按 `OPENCODE_MODEL` 的 provider 前缀选协议：`openai-compatible/<模型>` 走
//! `OPENAI_BASE_URL` 下的 Chat Completions，`anthropic/<模型>` 走 `ANTHROPIC_BASE_URL` 下的
//! Messages；claude-code-acp 只认 `ANTHROPIC_*`。因此只配置了一族变量时协议同样确定。
//! 两族都配置、模型名又没有可识别的前缀时无法区分，按 OpenAI 兼容探测并标记为猜测。

use std::collections::HashMap;
use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};

use super::super::types::{
    ENV_ANTHROPIC_API_KEY, ENV_ANTHROPIC_BASE_URL, ENV_ANTHROPIC_MODEL, ENV_OPENAI_API_KEY,
    ENV_OPENAI_BASE_URL, ENV_OPENCODE_MODEL,
};
use crate::launcher::model_env::SERVICE_UUID_PLACEHOLDER;

/// `OPENCODE_MODEL` 里选择 OpenAI 兼容协议的 provider 前缀
const OPENAI_COMPATIBLE_PROVIDER: &str = "openai-compatible";
/// `OPENCODE_MODEL` 里选择 Anthropic Messages 协议的 provider 前缀
const ANTHROPIC_PROVIDER: &str = "anthropic";

/// agent 环境变量里与模型接口有关的几项。预检任务只拿这份快照，不持有整张环境表。
#[derive(Default, PartialEq, Eq)]
pub(super) struct ModelEnvSnapshot {
    openai_base_url: Option<String>,
    openai_api_key: Option<String>,
    opencode_model: Option<String>,
    anthropic_base_url: Option<String>,
    anthropic_api_key: Option<String>,
    anthropic_model: Option<String>,
}

// 手写 Debug：派生实现会把两把密钥原样打出来。
impl fmt::Debug for ModelEnvSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelEnvSnapshot")
            .field("openai_base_url", &self.openai_base_url)
            .field("openai_api_key", &set_or_not(&self.openai_api_key))
            .field("opencode_model", &self.opencode_model)
            .field("anthropic_base_url", &self.anthropic_base_url)
            .field("anthropic_api_key", &set_or_not(&self.anthropic_api_key))
            .field("anthropic_model", &self.anthropic_model)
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
    /// 两族变量都在、模型名没有可识别的 provider 前缀：协议是猜的
    pub(super) protocol_guessed: bool,
}

impl fmt::Debug for ModelProbeTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelProbeTarget")
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &"[redacted]")
            .field("protocol_guessed", &self.protocol_guessed)
            .finish()
    }
}

/// agent 环境里找不到可探测的模型接口的原因
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModelProbeSkip {
    /// 有地址但没有模型名，或者两族变量都没有地址
    NoEndpoint,
    /// `OPENCODE_MODEL` 选了这一族，但没配对应的 base_url
    BaseUrlMissing(ProbeProtocol),
}

impl ModelProbeSkip {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::NoEndpoint => "no model endpoint in agent env",
            Self::BaseUrlMissing(protocol) => match protocol {
                ProbeProtocol::OpenAiCompatible => {
                    "OPENCODE_MODEL selects openai-compatible but OPENAI_BASE_URL is unset"
                }
                ProbeProtocol::Anthropic => {
                    "OPENCODE_MODEL selects anthropic but ANTHROPIC_BASE_URL is unset"
                }
            },
        }
    }
}

pub(super) fn resolve(env: &ModelEnvSnapshot) -> Result<ModelProbeTarget, ModelProbeSkip> {
    let ModelEnvSnapshot {
        openai_base_url,
        openai_api_key,
        opencode_model,
        anthropic_base_url,
        anthropic_api_key,
        anthropic_model,
    } = env;
    let (selected_provider, selected_model) = opencode_model
        .as_deref()
        .map_or((None, None), split_provider_prefix);

    // OPENCODE_MODEL 的 provider 前缀明确选了协议：以它为准
    match selected_provider {
        Some(OPENAI_COMPATIBLE_PROVIDER) => {
            return build(
                ProbeProtocol::OpenAiCompatible,
                openai_base_url.as_deref(),
                selected_model,
                openai_api_key,
                false,
            );
        }
        Some(ANTHROPIC_PROVIDER) => {
            return build(
                ProbeProtocol::Anthropic,
                anthropic_base_url.as_deref(),
                selected_model,
                anthropic_api_key,
                false,
            );
        }
        // 其它 provider 或没有前缀：只取它的模型名，协议按配置了哪一族变量判定
        Some(_) | None => {}
    }

    match (openai_base_url.as_deref(), anthropic_base_url.as_deref()) {
        (Some(base_url), None) => build(
            ProbeProtocol::OpenAiCompatible,
            Some(base_url),
            selected_model,
            openai_api_key,
            false,
        ),
        (None, Some(base_url)) => build(
            ProbeProtocol::Anthropic,
            Some(base_url),
            anthropic_model.as_deref().or(selected_model),
            anthropic_api_key,
            false,
        ),
        (Some(base_url), Some(_)) => build(
            ProbeProtocol::OpenAiCompatible,
            Some(base_url),
            selected_model,
            openai_api_key,
            true,
        ),
        (None, None) => Err(ModelProbeSkip::NoEndpoint),
    }
}

fn build(
    protocol: ProbeProtocol,
    base_url: Option<&str>,
    model: Option<&str>,
    api_key: &Option<String>,
    protocol_guessed: bool,
) -> Result<ModelProbeTarget, ModelProbeSkip> {
    let model = model.map(str::trim).filter(|model| !model.is_empty());
    match (base_url, model) {
        (Some(base_url), Some(model)) => Ok(ModelProbeTarget {
            protocol,
            base_url: base_url.trim().to_owned(),
            model: model.to_owned(),
            api_key: api_key.clone().unwrap_or_default(),
            protocol_guessed,
        }),
        (Some(_), None) => Err(ModelProbeSkip::NoEndpoint),
        (None, _) => Err(ModelProbeSkip::BaseUrlMissing(protocol)),
    }
}

/// 把 `<provider>/<模型>` 拆成 provider 与模型名；没有斜杠时整体都是模型名。
fn split_provider_prefix(model: &str) -> (Option<&str>, Option<&str>) {
    match model.trim().split_once('/') {
        Some((provider, rest)) if !rest.trim().is_empty() => (Some(provider), Some(rest)),
        _ => (None, Some(model.trim())),
    }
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
