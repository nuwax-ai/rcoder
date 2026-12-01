//! 探测目标：从 agent 的最终环境变量里找出它实际会使用的模型接口。
//!
//! nuwaxcode 按 `OPENCODE_MODEL` 第一段的 provider 选接口，地址和密钥按各 provider 自己的
//! 优先级读环境变量（`packages/opencode/src/provider/provider.ts`）：
//!
//! - `openai-compatible/<模型>`：Chat Completions，`POST {地址}/chat/completions`。地址
//!   `OPENCODE_OPENAI_API_BASE` → `OPENCODE_API_BASE` → `OPENCODE_BASE_URL`，密钥
//!   `OPENCODE_OPENAI_API_KEY` → `OPENCODE_API_KEY` → `OPENAI_API_KEY`；
//! - `openai/<模型>`：Responses，`POST {OPENAI_BASE_URL}/responses`，密钥 `OPENAI_API_KEY`。
//!   这个 provider 不读 `OPENCODE_API_*`；
//! - `anthropic-compatible/<模型>`：Messages，地址缺 `/v1` 时补上，`POST {地址}/v1/messages`。
//!   地址 `OPENCODE_ANTHROPIC_API_BASE` → `ANTHROPIC_BASE_URL`，密钥
//!   `OPENCODE_ANTHROPIC_API_KEY` → `ANTHROPIC_API_KEY`；
//! - `anthropic/<模型>`：Messages，地址原样使用，`POST {ANTHROPIC_BASE_URL}/messages`，密钥
//!   `ANTHROPIC_API_KEY`。同样一个不带 `/v1` 的地址，这两个 provider 请求的路径并不相同。
//!
//! 请求地址是 SDK 拼字符串拼出来的，不是从 URL 的路径部分推的：先去掉地址末尾的一个斜杠，直接
//! 接上接口路径，最后交给 URL 解析。地址带查询串或 fragment 时，接口路径会拼进查询串或 fragment
//! 里；预检请求同一个地址（见 [`ModelProbeTarget::request_target`]）。
//!
//! 其它 provider（`xai`、`deepseek` 等读各自的密钥变量）预检不会探测，明确跳过，不按环境变量
//! 去猜：猜错时打的是 agent 根本不用的入口，结论与 agent 无关。地址没配时同样跳过，不去猜
//! 官方默认地址。没有 `OPENCODE_MODEL` 时（claude-code-acp 这类只认 `ANTHROPIC_*` 的 agent），
//! 只有单独配置了 Anthropic 一族才探测；Claude Code 请求的也是 `{地址}/v1/messages`。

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
/// `OPENCODE_MODEL` 第一段：Responses，读通用的 `OPENAI_BASE_URL` / `OPENAI_API_KEY`
const OPENAI_PROVIDER: &str = "openai";
/// `OPENCODE_MODEL` 第一段：Messages，读通用的 `ANTHROPIC_*`
const ANTHROPIC_PROVIDER: &str = "anthropic";
/// `OPENCODE_MODEL` 第一段：Messages，读 nuwaxcode 自己的 `OPENCODE_ANTHROPIC_API_*`
const ANTHROPIC_COMPATIBLE_PROVIDER: &str = "anthropic-compatible";

const OPENAI_COMPATIBLE_BASE_URL_ENV: &str =
    "OPENCODE_OPENAI_API_BASE / OPENCODE_API_BASE / OPENAI_BASE_URL";
const ANTHROPIC_COMPATIBLE_BASE_URL_ENV: &str = "OPENCODE_ANTHROPIC_API_BASE / ANTHROPIC_BASE_URL";

/// `anthropic` provider 的探测拿到 404、或拿到的不是 Messages 应答时追加的提示；
/// `agent_url` 是 agent 实际请求的地址
pub(super) fn anthropic_path_rule_hint(agent_url: &str) -> String {
    format!(
        "nuwaxcode 的 `anthropic` provider 原样使用 ANTHROPIC_BASE_URL，请求 {agent_url}，预检打的\
         也是它。多数 Anthropic 兼容服务的 Messages 接口在 /v1/messages：把模型名的前缀改成 \
         `anthropic-compatible/`（nuwaxcode 会补上 /v1），或把 ANTHROPIC_BASE_URL 改成以 /v1 结尾。"
    )
}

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

/// 探测使用的模型接口协议：请求打到哪里、怎么打。日志里的 `protocol` 就是它。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ProbeProtocol {
    /// OpenAI 兼容：`POST {base_url}/chat/completions`
    OpenAiCompatible,
    /// OpenAI Responses：`POST {base_url}/responses`
    OpenAiResponses,
    /// Anthropic Messages，地址缺 `/v1` 时补上：`POST {base_url}/v1/messages`
    AnthropicCompatible,
    /// Anthropic Messages，地址原样使用：`POST {base_url}/messages`
    Anthropic,
}

impl ProbeProtocol {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => OPENAI_COMPATIBLE_PROVIDER,
            Self::OpenAiResponses => OPENAI_PROVIDER,
            Self::AnthropicCompatible => ANTHROPIC_COMPATIBLE_PROVIDER,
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

/// agent 实际发出的那个请求用到的地址，拆成两份
pub(super) struct RequestTarget {
    /// 协议、主机和端口。rig 只用它们拼出一个请求，路径随后换成 `path_and_query`
    pub(super) origin: String,
    /// agent 实际请求的路径和查询串，如 `/api/anthropic/v1/messages`、`/gateway?tenant=demo/messages`
    pub(super) path_and_query: String,
}

impl ModelProbeTarget {
    /// 按 nuwaxcode 和它用的 AI SDK 拼地址的规则，算出 agent 实际请求的地址。预检发的请求和
    /// 日志里的地址都出自这里。
    ///
    /// SDK 是字符串拼接：去掉地址末尾的一个斜杠，直接接上接口路径，再交给 URL 解析
    /// （`@ai-sdk/anthropic`、`@ai-sdk/openai`、`@ai-sdk/openai-compatible` 都是这个顺序）。
    /// 只有 `anthropic-compatible` 多一步：nuwaxcode 先给不以 `/v1` 或 `/v1/` 结尾的地址补上
    /// `/v1`。地址不是带主机的 http / https 地址时返回错误原文。
    pub(super) fn request_target(&self) -> Result<RequestTarget, String> {
        let url = reqwest::Url::parse(&agent_url(self.protocol, &self.base_url))
            .map_err(|error| error.to_string())?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(format!(
                "unsupported URL scheme `{}`: the probe only speaks http and https",
                url.scheme()
            ));
        }
        let path_and_query = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_owned(),
        };
        Ok(RequestTarget {
            origin: url.origin().ascii_serialization(),
            path_and_query,
        })
    }
}

/// 与 SDK 相同的字符串拼接
fn agent_url(protocol: ProbeProtocol, base_url: &str) -> String {
    // SDK 的 withoutTrailingSlash 只去一个
    let base = base_url.strip_suffix('/').unwrap_or(base_url);
    match protocol {
        ProbeProtocol::OpenAiCompatible => format!("{base}/chat/completions"),
        ProbeProtocol::OpenAiResponses => format!("{base}/responses"),
        ProbeProtocol::Anthropic => format!("{base}/messages"),
        // nuwaxcode 对原始值做判断：不以 `/v1` 或 `/v1/` 结尾才补，补完再交给 SDK
        ProbeProtocol::AnthropicCompatible => {
            let rooted = if base_url.ends_with("/v1") || base_url.ends_with("/v1/") {
                base_url.to_owned()
            } else {
                format!("{}/v1", base_url.strip_suffix('/').unwrap_or(base_url))
            };
            format!("{}/messages", rooted.strip_suffix('/').unwrap_or(&rooted))
        }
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
    /// `OPENCODE_MODEL` 选了预检不探测的 provider：读别的密钥变量，地址无法从环境变量确定
    UnsupportedProvider(String),
    /// 地址里带着用户名或密码。预检无法从环境变量确定 agent 会怎么请求这种地址，不猜
    CredentialsInBaseUrl {
        protocol: ProbeProtocol,
        base_url_env: &'static str,
    },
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
            Self::CredentialsInBaseUrl {
                protocol,
                base_url_env,
            } => format!(
                "the base URL for {} carries a username or password ({}); the precheck does not \
                 probe such an address",
                protocol.as_str(),
                base_url_env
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
        OPENAI_PROVIDER => build(
            ProbeProtocol::OpenAiResponses,
            env.openai_base_url.as_deref(),
            model_id,
            env.openai_api_key.as_deref(),
            ENV_OPENAI_BASE_URL,
        ),
        ANTHROPIC_COMPATIBLE_PROVIDER => build(
            ProbeProtocol::AnthropicCompatible,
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
        // 只配了 Anthropic 一族：agent 只可能用它（claude-code-acp 读 ANTHROPIC_*，请求
        // {地址}/v1/messages，与 anthropic-compatible 同一条路径）
        (Some(base_url), None) => build(
            ProbeProtocol::AnthropicCompatible,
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
    let base_url = base_url.trim();
    if carries_credentials(base_url) {
        return Err(ModelProbeSkip::CredentialsInBaseUrl {
            protocol,
            base_url_env,
        });
    }
    Ok(ModelProbeTarget {
        protocol,
        base_url: base_url.to_owned(),
        model: model.to_owned(),
        api_key: api_key.unwrap_or_default().to_owned(),
    })
}

fn carries_credentials(base_url: &str) -> bool {
    reqwest::Url::parse(base_url).is_ok_and(|url| {
        !url.username().is_empty() || url.password().is_some_and(|password| !password.is_empty())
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
