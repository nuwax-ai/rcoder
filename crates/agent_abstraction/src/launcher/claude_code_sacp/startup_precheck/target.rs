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
//! 读环境变量、选密钥和拼地址都照 agent 的规则来。预检只看得到环境变量；nuwaxcode 还能从它
//! 自己的 provider / model 配置取地址和密钥，那部分预检看不到，所以下面的结论只在“纯环境变量
//! 配置”下成立：
//!
//! - 地址：只有**未设置**才往后退（`??` 与 SDK 的 `loadOptionalSetting` 都不把空串当未设置），
//!   设成空串的别名会遮住后面的变量，只靠环境变量配置时 agent 的请求就发不出去；预检同样不把它
//!   当“没配”。
//! - 密钥分两步：nuwaxcode 的 loader 用 `??` 链选值，**假值不传给 SDK**；SDK 拿不到选项就读
//!   环境变量，连空串也原样用，没设置才报缺少密钥。所以 `OPENCODE_ANTHROPIC_API_KEY=""` 时
//!   agent 用的是 `ANTHROPIC_API_KEY`。
//! - 值**原样**参与拼接，不 trim。`OPENAI_BASE_URL` 以 `/v1 ` 结尾时 agent 请求的是
//!   `/v1%20/chat/completions`。
//! - 请求地址是 SDK 拼字符串拼出来的，不是从 URL 的路径部分推的：先去掉地址末尾的一个斜杠，
//!   直接接上接口路径，最后交给 URL 解析。地址带查询串或 fragment 时，接口路径会拼进查询串或
//!   fragment 里；预检请求同一个地址（见 [`ModelProbeTarget::request_target`]）。
//!
//! 其它 provider（`xai`、`deepseek` 等读各自的密钥变量）预检不会探测，明确跳过，不按环境变量
//! 去猜：猜错时打的是 agent 根本不用的入口，结论与 agent 无关。地址没配时同样跳过，不去猜
//! 官方默认地址；agent 没有可用密钥时也跳过，不替它猜密钥会不会从别处来。没有 `OPENCODE_MODEL`
//! 时（claude-code-acp 这类只认 `ANTHROPIC_*` 的 agent），只有单独配置了 Anthropic 一族才探测；
//! Claude Code 请求的也是 `{地址}/v1/messages`。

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
const OPENAI_COMPATIBLE_KEY_ENV: &str =
    "OPENCODE_OPENAI_API_KEY / OPENCODE_API_KEY / OPENAI_API_KEY";
const ANTHROPIC_COMPATIBLE_KEY_ENV: &str = "OPENCODE_ANTHROPIC_API_KEY / ANTHROPIC_API_KEY";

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
        // 地址和密钥按原值记录，空串也算设置了：agent 那边只有未设置才往后退
        let present = |key: &str| env.get(key).cloned();
        // nuwaxcode 用 JS 的真值判断读 OPENCODE_MODEL：空串当没设置，全是空白的值却是真的
        let non_empty = |key: &str| env.get(key).filter(|value| !value.is_empty()).cloned();
        // claude-code-acp 读 ANTHROPIC_MODEL；为空或全是空白时没有模型名
        let non_blank = |key: &str| {
            env.get(key)
                .filter(|value| !value.trim().is_empty())
                .cloned()
        };
        Self {
            openai_base_url: present(ENV_OPENAI_BASE_URL),
            openai_api_key: present(ENV_OPENAI_API_KEY),
            opencode_model: non_empty(ENV_OPENCODE_MODEL),
            anthropic_base_url: present(ENV_ANTHROPIC_BASE_URL),
            anthropic_api_key: present(ENV_ANTHROPIC_API_KEY),
            anthropic_model: non_blank(ENV_ANTHROPIC_MODEL),
            opencode_openai_api_base: present(ENV_OPENCODE_OPENAI_API_BASE),
            opencode_openai_api_key: present(ENV_OPENCODE_OPENAI_API_KEY),
            opencode_api_base: present(ENV_OPENCODE_API_BASE),
            opencode_api_key: present(ENV_OPENCODE_API_KEY),
            opencode_anthropic_api_base: present(ENV_OPENCODE_ANTHROPIC_API_BASE),
            opencode_anthropic_api_key: present(ENV_OPENCODE_ANTHROPIC_API_KEY),
        }
    }
}

/// 探测使用的模型接口协议。日志里的 `protocol` 就是它，与 `OPENCODE_MODEL` 的 provider 前缀同名
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ProbeProtocol {
    /// OpenAI 兼容的 Chat Completions
    OpenAiCompatible,
    /// OpenAI Responses
    OpenAiResponses,
    /// Anthropic Messages，经 nuwaxcode 的 `anthropic-compatible` provider
    AnthropicCompatible,
    /// Anthropic Messages，经 nuwaxcode 的 `anthropic` provider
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

/// agent 把接口路径接到地址后面的方式。同一个 provider 在不同的环境变量下会走不同的规则
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum UrlRule {
    /// `{地址}/chat/completions`
    ChatCompletions,
    /// `{地址}/responses`
    Responses,
    /// `{地址}/messages`
    Messages,
    /// nuwaxcode 先给不以 `/v1` 或 `/v1/` 结尾的地址补上 `/v1`，再接 `/messages`
    MessagesWithV1,
}

/// 一次模型探测要打的接口，全部取自 agent 实际拿到的环境变量
#[derive(Clone, PartialEq, Eq)]
pub(super) struct ModelProbeTarget {
    pub(super) protocol: ProbeProtocol,
    /// 环境变量里的原值，不 trim：agent 直接拿它拼地址
    pub(super) base_url: String,
    /// 同样是原值
    pub(super) model: String,
    pub(super) api_key: String,
    pub(super) url_rule: UrlRule,
}

impl fmt::Debug for ModelProbeTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelProbeTarget")
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &"[redacted]")
            .field("url_rule", &self.url_rule)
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
    /// 地址原值拼不出带主机的 http / https 地址时返回错误原文——agent 那边同样是请求发不出去。
    pub(super) fn request_target(&self) -> Result<RequestTarget, String> {
        let url = parse_http_url(self.url_rule, &self.base_url)?;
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

/// 用同一套规则判断地址能不能成为预检的 HTTP 目标：先要求显式配置的 base URL 本身是带主机的
/// http / https 地址，再按 SDK 的方式拼接口路径。`build` 的优先级判断和实际请求共用它。
fn parse_http_url(rule: UrlRule, base_url: &str) -> Result<reqwest::Url, String> {
    let base = reqwest::Url::parse(base_url)
        .map_err(|error| format!("invalid model base URL: {error}"))?;
    if !matches!(base.scheme(), "http" | "https") {
        return Err(format!(
            "unsupported URL scheme `{}`: the probe only speaks http and https",
            base.scheme()
        ));
    }
    if !base.has_host() {
        return Err("the model base URL has no host".to_owned());
    }
    reqwest::Url::parse(&agent_url(rule, base_url)).map_err(|error| error.to_string())
}

/// 最终请求是否仍走本次注册的代理基址。只有 origin 和路径前缀都匹配才成立；自定义环境把
/// 地址覆盖到直连入口时，即使 launcher 仍启用了代理，也不能套用代理密钥和上游指纹。
pub(super) fn request_uses_base(target: &ModelProbeTarget, base_url: &str) -> bool {
    if base_url.is_empty() {
        return false;
    }
    let (Ok(expected), Ok(actual)) = (reqwest::Url::parse(base_url), target.request_target())
    else {
        return false;
    };
    if expected.origin().ascii_serialization() != actual.origin {
        return false;
    }
    let prefix = expected.path().trim_end_matches('/');
    if prefix.is_empty() {
        return true;
    }
    let path = actual.path_and_query.split('?').next().unwrap_or_default();
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// 与 SDK 相同的字符串拼接
fn agent_url(rule: UrlRule, base_url: &str) -> String {
    // SDK 的 withoutTrailingSlash 只去一个
    let base = base_url.strip_suffix('/').unwrap_or(base_url);
    match rule {
        UrlRule::ChatCompletions => format!("{base}/chat/completions"),
        UrlRule::Responses => format!("{base}/responses"),
        UrlRule::Messages => format!("{base}/messages"),
        // nuwaxcode 对原值做判断：地址以 `/v1` 或 `/v1/` 结尾就不再补
        UrlRule::MessagesWithV1 => {
            if base_url.ends_with("/v1") || base_url.ends_with("/v1/") {
                format!("{base}/messages")
            } else {
                format!("{base}/v1/messages")
            }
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
    /// 预检无法从启动配置确定凭据：SDK 可能报缺少密钥，或 provider 根本不加载。
    /// 子进程还可能继承父进程环境，Claude Code 也可能使用其它凭据来源，所以这是跳过而不是失败
    NoApiKey { key_env: &'static str },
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
            Self::NoApiKey { key_env } => {
                format!(
                    "the precheck cannot determine a credential from the launch configuration ({key_env})"
                )
            }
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
    // 与 nuwaxcode 的 parseModel 一致：按原值在第一个斜杠处切开
    let (provider, model_id) = model.split_once('/').unwrap_or((model, ""));
    match provider {
        OPENAI_COMPATIBLE_PROVIDER => build(
            ProbeProtocol::OpenAiCompatible,
            UrlRule::ChatCompletions,
            first_set([
                &env.opencode_openai_api_base,
                &env.opencode_api_base,
                &env.openai_base_url,
            ]),
            model_id,
            // 密钥是假值时 nuwaxcode 不加载这个 provider，也不带 Authorization
            first_set([
                &env.opencode_openai_api_key,
                &env.opencode_api_key,
                &env.openai_api_key,
            ])
            .filter(|api_key| !api_key.is_empty())
            .map_or(Credential::Missing, |api_key| {
                Credential::Known(api_key.to_owned())
            }),
            OPENAI_COMPATIBLE_BASE_URL_ENV,
            OPENAI_COMPATIBLE_KEY_ENV,
        ),
        // SDK 直接读 OPENAI_BASE_URL / OPENAI_API_KEY
        OPENAI_PROVIDER => build(
            ProbeProtocol::OpenAiResponses,
            UrlRule::Responses,
            env.openai_base_url.as_deref(),
            model_id,
            sdk_credential(None, env.openai_api_key.as_deref()),
            ENV_OPENAI_BASE_URL,
            ENV_OPENAI_API_KEY,
        ),
        ANTHROPIC_COMPATIBLE_PROVIDER => anthropic_compatible(env, model_id),
        // SDK 直接读 ANTHROPIC_BASE_URL / ANTHROPIC_API_KEY
        ANTHROPIC_PROVIDER => build(
            ProbeProtocol::Anthropic,
            UrlRule::Messages,
            env.anthropic_base_url.as_deref(),
            model_id,
            sdk_credential(None, env.anthropic_api_key.as_deref()),
            ENV_ANTHROPIC_BASE_URL,
            ENV_ANTHROPIC_API_KEY,
        ),
        other => Err(ModelProbeSkip::UnsupportedProvider(other.to_owned())),
    }
}

/// `anthropic-compatible`：地址和密钥都是两步。nuwaxcode 读 `OPENCODE_ANTHROPIC_API_BASE ??
/// ANTHROPIC_BASE_URL`，值非空才补 `/v1` 并交给 SDK，值为空串时什么都不传，SDK 改读
/// `ANTHROPIC_BASE_URL`，这时不会补 `/v1`；密钥同理，选中的值是假值时 SDK 用 `ANTHROPIC_API_KEY`
fn anthropic_compatible(
    env: &ModelEnvSnapshot,
    model_id: &str,
) -> Result<ModelProbeTarget, ModelProbeSkip> {
    let (url_rule, base_url) = match env
        .opencode_anthropic_api_base
        .as_ref()
        .or(env.anthropic_base_url.as_ref())
    {
        Some(base_url) if !base_url.is_empty() => {
            (UrlRule::MessagesWithV1, Some(base_url.as_str()))
        }
        _ => (UrlRule::Messages, env.anthropic_base_url.as_deref()),
    };
    let option = first_set([&env.opencode_anthropic_api_key, &env.anthropic_api_key])
        .filter(|api_key| !api_key.is_empty());
    build(
        ProbeProtocol::AnthropicCompatible,
        url_rule,
        base_url,
        model_id,
        sdk_credential(option, env.anthropic_api_key.as_deref()),
        ANTHROPIC_COMPATIBLE_BASE_URL_ENV,
        ANTHROPIC_COMPATIBLE_KEY_ENV,
    )
}

fn resolve_without_opencode_model(
    env: &ModelEnvSnapshot,
) -> Result<ModelProbeTarget, ModelProbeSkip> {
    match (
        env.anthropic_base_url
            .as_deref()
            .filter(|base_url| !base_url.is_empty()),
        env.openai_base_url
            .as_deref()
            .filter(|base_url| !base_url.is_empty()),
    ) {
        // 只配了 Anthropic 一族：agent 只可能用它（claude-code-acp 读 ANTHROPIC_*，按 `{地址}/v1/messages`
        // 探测，与 anthropic-compatible 同一条规则；这一点是按 Claude Code 的约定推断的，没有抓包确认）
        (Some(base_url), None) => build(
            ProbeProtocol::AnthropicCompatible,
            UrlRule::MessagesWithV1,
            Some(base_url),
            env.anthropic_model.as_deref().unwrap_or_default(),
            env.anthropic_api_key
                .as_deref()
                .map_or(Credential::Missing, |api_key| {
                    Credential::Known(api_key.to_owned())
                }),
            ENV_ANTHROPIC_BASE_URL,
            ENV_ANTHROPIC_API_KEY,
        ),
        // 两族都配、或只有 OpenAI 一族：没有 OPENCODE_MODEL 就不知道 agent 用哪个入口、模型名是什么
        (Some(_), Some(_)) | (None, Some(_)) | (None, None) => Err(ModelProbeSkip::NoEndpoint),
    }
}

/// agent 最终用来发请求的凭据
#[derive(Clone, Debug, PartialEq, Eq)]
enum Credential {
    /// 原值，可能是空串：agent 照样带着它发请求
    Known(String),
    /// 没有可用的密钥
    Missing,
}

/// SDK 的 `loadApiKey`：选项给了（含空串）就用选项，否则读环境变量（空串也原样用），
/// 没设置才是缺少密钥
fn sdk_credential(option: Option<&str>, env: Option<&str>) -> Credential {
    option.or(env).map_or(Credential::Missing, |api_key| {
        Credential::Known(api_key.to_owned())
    })
}

/// 优先级链里第一个设置了值的变量。空串也算设置了，与 SDK 的 `??` 一致
fn first_set<const N: usize>(values: [&Option<String>; N]) -> Option<&str> {
    values.into_iter().flatten().map(String::as_str).next()
}

fn build(
    protocol: ProbeProtocol,
    url_rule: UrlRule,
    base_url: Option<&str>,
    model: &str,
    credential: Credential,
    base_url_env: &'static str,
    key_env: &'static str,
) -> Result<ModelProbeTarget, ModelProbeSkip> {
    let Some(base_url) = base_url else {
        return Err(ModelProbeSkip::BaseUrlMissing {
            protocol,
            base_url_env,
        });
    };
    if carries_credentials(base_url) {
        return Err(ModelProbeSkip::CredentialsInBaseUrl {
            protocol,
            base_url_env,
        });
    }
    // 地址本身发不出请求时，报“请求构造失败”比任何“跳过”都更有用，所以不在下面几条里拦。
    // 已知密钥必须保留：后面的日志还要用它处理原始地址和模型名。
    if parse_http_url(url_rule, base_url).is_err() {
        let api_key = match credential {
            Credential::Known(api_key) => api_key,
            Credential::Missing => String::new(),
        };
        return Ok(ModelProbeTarget {
            protocol,
            base_url: base_url.to_owned(),
            model: model.to_owned(),
            api_key,
            url_rule,
        });
    }
    if model.trim().is_empty() {
        return Err(ModelProbeSkip::NoEndpoint);
    }
    let Credential::Known(api_key) = credential else {
        return Err(ModelProbeSkip::NoApiKey { key_env });
    };
    Ok(ModelProbeTarget {
        protocol,
        base_url: base_url.to_owned(),
        model: model.to_owned(),
        api_key,
        url_rule,
    })
}

fn carries_credentials(base_url: &str) -> bool {
    reqwest::Url::parse(base_url).is_ok_and(|url| {
        !url.username().is_empty() || url.password().is_some_and(|password| !password.is_empty())
    })
}

/// 代理实际使用的上游身份指纹。与 `rcoder-proxy` 的 `handle_api_proxy_upstream` 一致：
/// 真实地址去掉尾部斜杠，真实密钥，以及最终鉴权方式（`api_protocol` 不是 openai 就用
/// Anthropic 的 `x-api-key`，否则用 Bearer）。`wire_api` 也纳入；当前 `rcoder-proxy` 的 API
/// 代理路由本身不读它（它在另一条 `model_probe` 链路里使用），保留它只会保守地少命中。
/// UUID 不参与：同一配置换 UUID 仍应命中冷却。
pub(crate) fn proxy_upstream_fingerprint(
    base_url: &str,
    api_key: &str,
    api_protocol: Option<&str>,
    requires_openai_auth: bool,
    wire_api: Option<&str>,
) -> u64 {
    let use_anthropic_auth = api_protocol
        .map(|protocol| protocol.to_lowercase() != "openai")
        .unwrap_or(!requires_openai_auth);
    let mut hasher = DefaultHasher::new();
    base_url.trim_end_matches('/').hash(&mut hasher);
    api_key.hash(&mut hasher);
    use_anthropic_auth.hash(&mut hasher);
    wire_api.hash(&mut hasher);
    hasher.finish()
}

/// 冷却键：协议、地址规则、地址、模型名、密钥身份和代理上游身份都相同的探测在窗口内复用结果。
///
/// 地址规则必须在键里：同一个 provider、同一个地址，补不补 `/v1` 是两个不同的请求目标。
/// 代理模式还会把服务 UUID 对应的真实上游指纹纳入键；UUID 本身只在能确认上游配置时抹成占位符，
/// 这样同一上游的连续启动仍能命中冷却，切换真实上游则不会复用旧结果。拿不到上游配置时不归一化
/// UUID，按实际探测地址隔离。密钥只以哈希指纹参与比较，不保存明文。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct CooldownKey {
    protocol: ProbeProtocol,
    url_rule: UrlRule,
    base_url: String,
    model: String,
    credential: u64,
    upstream: Option<u64>,
}

impl CooldownKey {
    pub(super) fn new(
        target: &ModelProbeTarget,
        credential_identity: &str,
        service_uuid: Option<&str>,
        upstream_identity: Option<u64>,
    ) -> Self {
        let base_url = match (
            service_uuid.filter(|uuid| !uuid.is_empty()),
            upstream_identity,
        ) {
            (Some(uuid), Some(_)) => target.base_url.replace(uuid, SERVICE_UUID_PLACEHOLDER),
            _ => target.base_url.clone(),
        };
        Self {
            protocol: target.protocol,
            url_rule: target.url_rule,
            base_url,
            model: target.model.clone(),
            credential: credential_fingerprint(credential_identity),
            upstream: upstream_identity,
        }
    }
}

fn credential_fingerprint(credential: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    credential.hash(&mut hasher);
    hasher.finish()
}
