//! 模型探测：按 agent 实际使用的协议发一次最小的对话补全，并把失败归类。
//!
//! 只做诊断——探测的结论只决定日志级别、排查提示和超时报错里的原因码，不影响 agent 启动。
//! 请求经 rig-core 的 provider 客户端发出，传输层是带连接/总超时、不跟随跳转的专用 reqwest
//! 客户端（原因见 [`build_probe_client`]）。

use std::borrow::Cow;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use rig_core::completion::CompletionRequest;
use rig_core::error::ProviderError;
use rig_core::http_client;
use rig_core::providers::anthropic::AnthropicConfig;
use rig_core::providers::openai::OpenAIConfig;
use rig_reqwest::ReqwestClient;

use super::cooldown::{ModelProbeCooldown, ProbeSource};
use super::target::{CooldownKey, ModelProbeTarget, ProbeProtocol};

const PROBE_PROMPT: &str = "hi";
/// 输出上限取得很小即可；取 1 时部分推理模型会因低于其最小值直接返回 400。
const PROBE_MAX_TOKENS: u64 = 16;
/// 连接超时；总超时覆盖整个请求，二者都远小于 agent 初始化的 100 秒预算
pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// 日志里保留的原始错误长度上限
const DETAIL_MAX_CHARS: usize = 200;

/// 一次模型探测的结论，会被同一冷却键上的后续启动复用
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ModelProbeReport {
    /// 从发请求到拿到结论的耗时，无论成败
    pub(super) elapsed: Duration,
    /// `None`：接口返回了合法的对话补全结果
    pub(super) failure: Option<ModelProbeFailure>,
    pub(super) measured_at: SystemTime,
}

impl ModelProbeReport {
    pub(super) fn age(&self) -> Duration {
        SystemTime::now()
            .duration_since(self.measured_at)
            .unwrap_or_default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ModelProbeFailure {
    pub(super) kind: ModelFailure,
    /// 去掉密钥、压成单行并截断的原始错误，只用于日志
    pub(super) detail: String,
}

/// 模型探测失败的类别；决定原因码和排查提示
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModelFailure {
    /// 连接被拒绝（ECONNREFUSED）
    ConnectionRefused,
    /// 其它连接失败：网络不可达、TLS 握手失败等
    Connect,
    /// 连接或等待响应超时
    Timeout,
    /// 域名解析失败
    Dns,
    /// 401 / 403：密钥被拒绝
    Auth(u16),
    /// 404：模型名或接口路径不存在
    NotFound,
    /// 429：限流
    RateLimited,
    /// 3xx：接口要求跳转到别的地址。探测不跟随跳转，所以没有验证跳转后的接口
    Redirect(u16),
    /// 其它 4xx / 5xx
    HttpStatus(u16),
    /// 接口有响应，但内容不是合法的对话补全结果
    UnexpectedResponse,
    /// 请求还没发出去就构造失败：base_url 不是合法的 URL，或密钥含不能进请求头的字符
    UnbuildableRequest,
    /// 预检自己的 HTTP 客户端不可用，没法探测；与模型是否可用无关
    ProbeUnavailable,
    /// 其它错误
    Other,
}

impl ModelFailure {
    /// 原因码：HTTP 状态或失败类别名，会出现在日志和超时报错里
    pub(super) fn code(self) -> String {
        match self {
            Self::ConnectionRefused => "connection_refused".to_owned(),
            Self::Connect => "connect_failed".to_owned(),
            Self::Timeout => "timeout".to_owned(),
            Self::Dns => "dns_failed".to_owned(),
            Self::Auth(status) | Self::HttpStatus(status) | Self::Redirect(status) => {
                format!("HTTP {status}")
            }
            Self::NotFound => "HTTP 404".to_owned(),
            Self::RateLimited => "HTTP 429".to_owned(),
            Self::UnexpectedResponse => "unexpected_response".to_owned(),
            Self::UnbuildableRequest => "request_build_failed".to_owned(),
            Self::ProbeUnavailable => "probe_unavailable".to_owned(),
            Self::Other => "other".to_owned(),
        }
    }

    /// 给排查人的可操作提示
    pub(super) fn hint(self) -> &'static str {
        match self {
            Self::ConnectionRefused => {
                "连接被拒绝：base_url 的地址或端口上没有服务监听（agent_runner 进程配置了 HTTP(S)_PROXY 时，被拒的也可能是代理地址）。请核对 base_url 和代理配置，确认模型代理或模型服务已启动、容器网络可达。"
            }
            Self::Connect => {
                "连接模型接口失败（不是被拒绝，常见于网络不可达或 TLS 握手失败）。请检查 base_url、网络/代理和证书，底层错误见 detail。"
            }
            Self::Timeout => {
                "连接或等待响应超时。请检查 base_url、网络连通性和模型代理的响应时延。"
            }
            Self::Dns => "域名解析失败。请检查 base_url 里的主机名和容器内的 DNS 配置。",
            Self::Auth(_) => {
                "模型接口拒绝了密钥（HTTP 401/403）。请检查模型配置里的 api_key 是否正确、是否过期，以及是否有该模型的权限。"
            }
            Self::NotFound => {
                "模型接口返回 HTTP 404：模型名或接口路径不存在。请检查模型名、base_url 的路径和协议类型。"
            }
            Self::RateLimited => {
                "模型接口限流（HTTP 429）。请稍后重试，或检查该密钥的配额与并发限制。"
            }
            Self::Redirect(_) => {
                "模型接口返回 3xx，要求跳转到另一个地址。探测不跟随跳转——跟随会把密钥带到别的地址——所以这次没有验证跳转后的接口；请把 base_url 改成跳转后的最终地址（见 detail 里的 Location）。"
            }
            Self::HttpStatus(400..=499) => {
                "模型接口返回 4xx：地址是通的，请求被服务端拒绝（常见原因是探测请求的参数不被这个接口接受）。这不代表 agent 的请求一定失败，需结合 agent stderr 判断。"
            }
            Self::HttpStatus(500..=599) => {
                "模型接口或其上游返回 5xx。请检查模型代理和模型服务端的日志。"
            }
            Self::HttpStatus(_) => "模型接口返回了非 2xx 且不属于常规错误的状态码，详见 detail。",
            Self::UnexpectedResponse => {
                "模型接口有响应，但内容不是合法的对话补全结果。请检查 base_url 是否指向了正确的接口，或中间代理是否改写了响应。"
            }
            Self::UnbuildableRequest => {
                "模型请求还没发出去就构造失败：base_url 不是合法的 URL，或密钥里含有不能放进请求头的字符。请检查模型配置的 base_url 和 api_key。"
            }
            Self::ProbeUnavailable => {
                "预检自身的 HTTP 客户端不可用，这次没有探测模型；不能据此判断模型是否可用。"
            }
            Self::Other => "模型探测出现其它错误，详见 detail。",
        }
    }
}

impl ModelFailure {
    fn from_status(status: u16) -> Self {
        match status {
            401 | 403 => Self::Auth(status),
            404 => Self::NotFound,
            429 => Self::RateLimited,
            300..=399 => Self::Redirect(status),
            400..=599 => Self::HttpStatus(status),
            // 带着 2xx 的“错误”：接口应答成功，但内容不是一个对话补全结果
            _ => Self::UnexpectedResponse,
        }
    }
}

/// 发一次探测请求。耗时与失败原因都记在报告里，不返回 Result。
pub(super) async fn probe_once(
    target: &ModelProbeTarget,
    http: &reqwest::Client,
) -> ModelProbeReport {
    let started = Instant::now();
    let request = CompletionRequest::new(PROBE_PROMPT).max_tokens(PROBE_MAX_TOKENS);
    let transport = ReqwestClient::from(http.clone());
    let outcome = match target.protocol {
        ProbeProtocol::OpenAiCompatible => {
            OpenAIConfig::new(target.api_key.as_str())
                .with_base_url(target.base_url.as_str())
                .connect(transport)
                .chat(target.model.as_str())
                .call(request)
                .await
        }
        ProbeProtocol::Anthropic => {
            AnthropicConfig::new(target.api_key.as_str())
                .with_base_url(target.base_url.as_str())
                .connect(transport)
                .completion(target.model.as_str())
                .call(request)
                .await
        }
    };
    ModelProbeReport {
        failure: outcome.err().map(|error| ModelProbeFailure {
            kind: classify(&error),
            detail: redact(&describe(&error), &target.api_key),
        }),
        elapsed: started.elapsed(),
        measured_at: SystemTime::now(),
    }
}

fn classify(error: &ProviderError) -> ModelFailure {
    if let Some(status) = error.provider_response_status() {
        return ModelFailure::from_status(status.as_u16());
    }
    match error {
        ProviderError::Http(transport) => classify_transport(transport),
        ProviderError::Url(_) | ProviderError::Request(_) => ModelFailure::UnbuildableRequest,
        ProviderError::Json(_) | ProviderError::Response(_) | ProviderError::Truncated => {
            ModelFailure::UnexpectedResponse
        }
        // rig-core 的枚举对下游 non_exhaustive：没见过的变体原样记为其它错误，detail 里保留原文
        _ => ModelFailure::Other,
    }
}

fn classify_transport(transport: &http_client::Error) -> ModelFailure {
    match transport {
        http_client::Error::Transient(source) | http_client::Error::Permanent(source) => source
            .downcast_ref::<reqwest::Error>()
            .map_or(ModelFailure::Other, classify_reqwest),
        other => other
            .non_success_status()
            .map_or(ModelFailure::Other, |status| {
                ModelFailure::from_status(status.as_u16())
            }),
    }
}

fn classify_reqwest(error: &reqwest::Error) -> ModelFailure {
    if error.is_timeout() {
        return ModelFailure::Timeout;
    }
    if error.is_dns() {
        return ModelFailure::Dns;
    }
    if error.is_connect() {
        return match io_error_kind_in_chain(error) {
            Some(std::io::ErrorKind::ConnectionRefused) => ModelFailure::ConnectionRefused,
            _ => ModelFailure::Connect,
        };
    }
    ModelFailure::Other
}

/// 错误链上第一个 io::Error 的类别，没有则返回 None
fn io_error_kind_in_chain(error: &reqwest::Error) -> Option<std::io::ErrorKind> {
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if let Some(io_error) = cause.downcast_ref::<std::io::Error>() {
            return Some(io_error.kind());
        }
        source = cause.source();
    }
    None
}

fn describe(error: &ProviderError) -> String {
    if let Some(status) = error.provider_response_status() {
        if status.is_redirection() {
            let location = error
                .provider_response_headers()
                .and_then(|headers| headers.get("location"))
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|location| !location.is_empty());
            return location.map_or_else(
                || format!("HTTP {status}"),
                |location| format!("HTTP {status} Location: {location}"),
            );
        }
        // 服务端的错误体最有信息量（如 {"error":{"message":...}}）；没有则只留状态码
        return error
            .provider_response_body()
            .map(str::trim)
            .filter(|body| !body.is_empty())
            .map_or_else(|| format!("HTTP {status}"), str::to_owned);
    }
    match error {
        ProviderError::Http(transport) => describe_transport(transport),
        _ => error.to_string(),
    }
}

fn describe_transport(transport: &http_client::Error) -> String {
    match transport {
        http_client::Error::Transient(source) | http_client::Error::Permanent(source) => {
            error_chain(source.as_ref())
        }
        other => other.to_string(),
    }
}

/// 把错误链从外到内用 ": " 连起来（reqwest → hyper-util → io），底层原因在最右
fn error_chain(root: &(dyn std::error::Error + 'static)) -> String {
    let mut text = root.to_string();
    let mut source = root.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

/// 去掉可能被服务端原样回显的密钥，压成单行并截断
pub(super) fn redact(text: &str, secret: &str) -> String {
    let text = if secret.is_empty() {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(text.replace(secret, "[redacted]"))
    };
    let mut flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > DETAIL_MAX_CHARS {
        flat = flat.chars().take(DETAIL_MAX_CHARS).collect();
        flat.push('…');
    }
    flat
}

/// 进程内复用的模型探测资源：HTTP 客户端与冷却缓存。只构建一次。
pub(super) struct ModelProbeRuntime {
    http: Result<reqwest::Client, String>,
    cooldown: ModelProbeCooldown,
}

impl ModelProbeRuntime {
    pub(super) fn production() -> Self {
        Self {
            http: build_probe_client().map_err(|error| error.to_string()),
            cooldown: ModelProbeCooldown::new(super::MODEL_PROBE_COOLDOWN),
        }
    }

    #[cfg(test)]
    pub(super) fn for_tests(http: reqwest::Client, cooldown: ModelProbeCooldown) -> Self {
        Self {
            http: Ok(http),
            cooldown,
        }
    }

    /// 返回 None 表示预检自己的 HTTP 客户端不可用，这次没法探测。
    pub(super) async fn probe(
        &self,
        target: &ModelProbeTarget,
        credential_identity: &str,
        service_uuid: Option<&str>,
    ) -> Option<(ProbeSource, Arc<ModelProbeReport>)> {
        let http = self.http.as_ref().ok()?;
        let key = CooldownKey::new(target, credential_identity, service_uuid);
        Some(self.cooldown.probe(key, target, http).await)
    }

    pub(super) fn probe_unavailable_reason(&self) -> Option<&str> {
        self.http.as_ref().err().map(String::as_str)
    }
}

pub(super) fn build_probe_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        // 诊断请求一律不跟随跳转：reqwest 跨源跳转只摘掉 Authorization / Cookie 这几个头，
        // Anthropic 的 x-api-key 不在其中，跟着走等于把密钥发给另一个地址。3xx 当作结论记录。
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
}
