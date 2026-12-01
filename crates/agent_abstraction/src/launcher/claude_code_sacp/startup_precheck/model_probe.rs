//! 模型探测：按 agent 实际使用的协议发一次最小的对话补全，并把失败归类。
//!
//! 只做诊断——探测的结论只决定日志级别、排查提示和超时报错里的原因码，不影响 agent 启动。
//! 请求经 rig-core 的 provider 客户端发出，打的接口和请求体都与 agent 自己发的一致：接口怎么选
//! 见 [`ProbeProtocol`]，请求的地址由 [`ModelProbeTarget::request_target`] 算出、由下面的传输层
//! 换上去；底层是带连接/总超时、不跟随跳转的专用 reqwest 客户端。
//!
//! 写进日志的服务端文本都经过 [`redact`]：先去掉密钥、压成单行，最后才截断。在那之前截断过的
//! 文本要过 [`cut`]，免得截断点落在密钥中间留下残段。

use std::borrow::Cow;
use std::fmt;
use std::fmt::Write as _;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use rig_core::completion::CompletionRequest;
use rig_core::error::ProviderError;
use rig_core::http_client;
use rig_core::http_client::{
    HttpClientExt, LazyBody, MultipartForm, Request, Response, StreamingResponse, Uri,
};
use rig_core::providers::anthropic::AnthropicConfig;
use rig_core::providers::openai::OpenAIConfig;
use rig_core::providers::openai::Route;
use rig_core::providers::openai::wire::Dialect;
use rig_core::wasm_compat::WasmCompatSend;
use rig_reqwest::ReqwestClient;
use tokio_stream::StreamExt as _;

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
/// 预检最多读多少字节的应答正文。输出上限只有 16 个 token 的对话补全远小于它；超限就停止读取，
/// 免得一个异常的接口把 agent_runner 的内存吃掉
const REPLY_LIMIT_BYTES: usize = 64 * 1024;
/// rig-reqwest 交给预检的非 2xx 错误正文最多有这么长；到了这个长度的字节数只是下限
const RIG_ERROR_BODY_LIMIT: usize = 64 * 1024;

/// `openai-compatible/` 按通用网关的约定发请求，与 agent 用的 AI SDK openai-compatible provider
/// 一致：`{地址}/chat/completions`，输出上限写 `max_tokens`。rig 默认的官方 OpenAI 方言会按
/// 模型名把它改成 `max_completion_tokens`，通用网关不一定认。默认地址不会被用到，探测总会指定地址。
const OPENAI_COMPATIBLE_DIALECT: Dialect = Dialect::gateway(
    "openai-compatible",
    "https://openai-compatible.invalid",
    "OPENAI_API_KEY",
);

/// `openai/` 走 OpenAI 自己的 Responses 约定（agent 用的 AI SDK openai provider 也是它）
const OFFICIAL_OPENAI_DIALECT: Dialect = rig_core::providers::openai::wire::OPENAI;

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
    /// 应答超过了预检读取的上限，没有读完也没有解析
    ReplyTooLarge,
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
            Self::ReplyTooLarge => "reply_too_large".to_owned(),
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
                "模型接口返回 4xx：地址是通的，请求被服务端拒绝。常见原因有两个，detail 里是服务端的原话：一是模型名不存在或不被这个接口支持；二是探测请求的参数不被接口接受，这不代表 agent 的请求一定失败。请先核对模型名，再结合 agent stderr 判断。"
            }
            Self::HttpStatus(500..=599) => {
                "模型接口或其上游返回 5xx。请检查模型代理和模型服务端的日志。"
            }
            Self::HttpStatus(_) => "模型接口返回了非 2xx 且不属于常规错误的状态码，详见 detail。",
            Self::UnexpectedResponse => {
                "模型接口有响应，但内容不是合法的对话补全结果（detail 里是应答中的错误字段）。有的网关在密钥无效、模型或路径不存在时也回 200，把错误放在正文里：请对照 detail 核对 api_key、模型名和 base_url 指向的接口；也可能是中间代理改写了响应。"
            }
            Self::ReplyTooLarge => {
                "应答超过了预检的读取上限（64 KiB），预检没有读完、没有解析，不能据此判断模型是否可用。输出上限只有 16 个 token 的对话补全不应这么大：可能是网关在应答里带了大量附加内容，或者这个地址返回的不是对话补全。请结合 agent stderr 判断。"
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
    let request_target = match target.request_target() {
        Ok(request_target) => request_target,
        Err(reason) => {
            return ModelProbeReport {
                failure: Some(ModelProbeFailure {
                    kind: ModelFailure::UnbuildableRequest,
                    detail: redact(&reason, &target.api_key),
                }),
                elapsed: started.elapsed(),
                measured_at: SystemTime::now(),
            };
        }
    };
    let request = CompletionRequest::new(PROBE_PROMPT).max_tokens(PROBE_MAX_TOKENS);
    let api_key = target.api_key.as_str();
    let request_url = format!("{}{}", request_target.origin, request_target.path_and_query);
    // rig 只负责按协议拼出请求头和请求体：地址给它协议和主机，路径与查询串换成 agent 实际请求的
    let origin = request_target.origin.as_str();
    let model = target.model.as_str();
    let transport = ProbeTransport {
        inner: ReqwestClient::from(http.clone()),
        path_and_query: request_target.path_and_query,
        last_reply: Arc::default(),
    };
    let last_reply = Arc::clone(&transport.last_reply);
    let outcome = match target.protocol {
        ProbeProtocol::OpenAiCompatible => {
            OpenAIConfig::with_key(&OPENAI_COMPATIBLE_DIALECT, api_key)
                .with_base_url(origin)
                .connect(transport)
                .chat(model)
                .call(request)
                .await
        }
        ProbeProtocol::OpenAiResponses => {
            OpenAIConfig::with_key(&OFFICIAL_OPENAI_DIALECT, api_key)
                .with_base_url(origin)
                .with_route(Route::Responses)
                .connect(transport)
                .completion(model)
                .call(request)
                .await
        }
        ProbeProtocol::AnthropicCompatible | ProbeProtocol::Anthropic => {
            AnthropicConfig::new(api_key)
                .with_base_url(origin)
                .connect(transport)
                .completion(model)
                .call(request)
                .await
        }
    };
    ModelProbeReport {
        failure: outcome.err().map(|error| {
            let kind = classify(&error);
            let raw = match (
                kind,
                last_reply.lock().ok().and_then(|mut slot| slot.take()),
            ) {
                (ModelFailure::ReplyTooLarge, Some(reply)) => describe_too_large(&reply),
                // rig 的解析错误里没有正文；有的网关把错误放在 200 的正文里，错误字段要从正文里取
                (ModelFailure::UnexpectedResponse, Some(reply)) => reply_summary(
                    reply.status,
                    reply.content_type.as_deref(),
                    &reply.body,
                    api_key,
                ),
                _ => describe(&error, &request_url, api_key),
            };
            ModelProbeFailure {
                kind,
                detail: redact(&raw, &target.api_key),
            }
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

pub(super) fn classify_transport(transport: &http_client::Error) -> ModelFailure {
    match transport {
        http_client::Error::Transient(source) | http_client::Error::Permanent(source) => {
            if source.is::<RequestTargetError>() {
                return ModelFailure::UnbuildableRequest;
            }
            if source.is::<ReplyTooLargeError>() {
                return ModelFailure::ReplyTooLarge;
            }
            source
                .downcast_ref::<reqwest::Error>()
                .map_or(ModelFailure::Other, classify_reqwest)
        }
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

fn describe(error: &ProviderError, request_url: &str, secret: &str) -> String {
    if let Some(status) = error.provider_response_status() {
        let headers = || error.provider_response_headers();
        if status.is_redirection() {
            let location = headers()
                .and_then(|headers| headers.get("location"))
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|location| !location.is_empty())
                // 跳转目标相对于这次请求的地址解析
                .map(|location| safe_location(location, request_url));
            return location.map_or_else(
                || format!("HTTP {status}"),
                |location| format!("HTTP {status} Location: {location}"),
            );
        }
        // 非 2xx 的正文同样只记摘要：JSON 取错误字段，其它只记类型和大小
        let body = error.provider_response_body().unwrap_or_default();
        if body.trim().is_empty() {
            return format!("HTTP {status}");
        }
        let content_type = headers()
            .and_then(|headers| headers.get("content-type"))
            .and_then(|value| value.to_str().ok());
        return reply_summary(status, content_type, body.as_bytes(), secret);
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
        upstream_identity: Option<u64>,
    ) -> Option<(ProbeSource, Arc<ModelProbeReport>)> {
        let http = self.http.as_ref().ok()?;
        let key = CooldownKey::new(target, credential_identity, service_uuid, upstream_identity);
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

/// 探测的传输层：包住生产的 reqwest 客户端，做三件事。
///
/// - 把请求的路径和查询串换成 agent 实际请求的（[`ModelProbeTarget::request_target`]）。rig 拼地址
///   的规则和 agent 的 SDK 并不相同：尾斜杠去几个、查询串和 fragment 怎么接、`anthropic/` 根本
///   不补 `/v1`。地址只给它协议和主机，路径以这边算出来的为准。
/// - 成功的应答逐块读、设上限（[`REPLY_LIMIT_BYTES`]），超限就停止读取。非 2xx 的应答仍由
///   rig-reqwest 按“状态 + 响应头 + 有界的错误正文”报成错误，这边不碰。
/// - 记下最近一次应答。接口回 200 但内容不是对话补全时，rig 的错误里没有正文，而错误字段要从
///   正文里取（有的网关把错误放在 200 的正文里）。
#[derive(Clone)]
struct ProbeTransport {
    inner: ReqwestClient,
    /// agent 实际请求的路径和查询串
    path_and_query: String,
    last_reply: Arc<Mutex<Option<RecordedReply>>>,
}

#[derive(Clone)]
struct RecordedReply {
    status: http_client::StatusCode,
    /// 响应头 Content-Type 的原文；写进日志前截短
    content_type: Option<String>,
    /// 响应头 Content-Length
    declared_length: Option<u64>,
    /// 读到的应答正文的原样字节
    body: http_client::Bytes,
}

impl HttpClientExt for ProbeTransport {
    fn send(
        &self,
        mut req: Request<http_client::Bytes>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody>>> + WasmCompatSend + 'static
    {
        let transport = self.clone();
        async move {
            retarget(&mut req, &transport.path_and_query).map_err(http_client::Error::permanent)?;
            let response = transport.inner.send_streaming(req).await?;
            let (parts, mut stream) = response.into_parts();
            let reply = RecordedReply {
                status: parts.status,
                content_type: header_text(&parts.headers, "content-type"),
                declared_length: header_text(&parts.headers, "content-length")
                    .and_then(|value| value.parse().ok()),
                body: http_client::Bytes::new(),
            };
            // Content-Length 已经超过上限的不读正文；没有长度可提前判断的（分块、读到连接关闭）
            // 边读边数。超限就丢弃正文流，即停止读取。
            let mut body = Vec::new();
            let mut stopped = reply
                .declared_length
                .is_some_and(|length| length > REPLY_LIMIT_BYTES as u64);
            if !stopped {
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk?;
                    if body.len() + chunk.len() > REPLY_LIMIT_BYTES {
                        stopped = true;
                        break;
                    }
                    body.extend_from_slice(&chunk);
                }
            }
            drop(stream);
            let bytes = http_client::Bytes::from(body);
            let recorded = RecordedReply {
                body: bytes.clone(),
                ..reply
            };
            if let Ok(mut slot) = transport.last_reply.lock() {
                *slot = Some(recorded);
            }
            if stopped {
                return Err(http_client::Error::permanent(ReplyTooLargeError));
            }
            // 读到的字节原样放回去给 rig 解析
            let replayed: LazyBody = Box::pin(async move { Ok(bytes) });
            Ok(Response::from_parts(parts, replayed))
        }
    }

    fn send_multipart(
        &self,
        req: Request<MultipartForm>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody>>> + WasmCompatSend + 'static
    {
        let inner = self.inner.clone();
        async move { inner.send_multipart(req).await }
    }

    fn send_streaming(
        &self,
        mut req: Request<http_client::Bytes>,
    ) -> impl Future<Output = http_client::Result<StreamingResponse>> + WasmCompatSend {
        let inner = self.inner.clone();
        let path_and_query = self.path_and_query.clone();
        async move {
            retarget(&mut req, &path_and_query).map_err(http_client::Error::permanent)?;
            inner.send_streaming(req).await
        }
    }
}

fn header_text(headers: &http_client::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// 应答超过了预检读取的上限
#[derive(Debug)]
struct ReplyTooLargeError;

impl fmt::Display for ReplyTooLargeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the reply is larger than the {REPLY_LIMIT_BYTES} bytes the probe reads"
        )
    }
}

impl std::error::Error for ReplyTooLargeError {}

/// 把请求的路径和查询串换成 agent 实际请求的，协议与主机不动。请求缺了协议或主机时失败：
/// 那样拼出来的是一个相对地址，发出去就不知道打到哪里了。
pub(super) fn retarget(
    req: &mut Request<http_client::Bytes>,
    path_and_query: &str,
) -> Result<(), RequestTargetError> {
    let mut uri = req.uri().clone().into_parts();
    let builder = match (uri.scheme.take(), uri.authority.take()) {
        (Some(scheme), Some(authority)) => Uri::builder()
            .scheme(scheme)
            .authority(authority)
            .path_and_query(path_and_query),
        _ => return Err(RequestTargetError),
    };
    // 路径来自解析成功的 URL，走到这里的构造失败同样按“地址放不上去”处理
    builder
        .build()
        .map(|uri| *req.uri_mut() = uri)
        .map_err(|_| RequestTargetError)
}

/// 请求的地址换不上：rig 拼出的请求没有协议或主机，agent 的请求路径放不上去
#[derive(Debug)]
pub(super) struct RequestTargetError;

impl fmt::Display for RequestTargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the request rig built has no scheme or authority")
    }
}

impl std::error::Error for RequestTargetError {}

fn describe_too_large(reply: &RecordedReply) -> String {
    reply.declared_length.map_or_else(
        || {
            format!(
                "HTTP {}, body larger than the {REPLY_LIMIT_BYTES} bytes the probe reads",
                reply.status
            )
        },
        |length| {
            format!(
                "HTTP {}, body larger than the {REPLY_LIMIT_BYTES} bytes the probe reads \
                 (Content-Length {length})",
                reply.status
            )
        },
    )
}

/// 一条应答的摘要，供日志使用：状态，加上正文里的错误字段（白名单）；没有可记的字段时只记
/// 类型、大小或键名。正文其余内容可能是任何东西（错误页、别的接口的数据），不进日志。
///
/// rig 解析不了的 2xx 应答和它报出来的非 2xx 应答都走这里：有的网关把错误放在 200 的正文里，
/// 所以不能只看状态码。
fn reply_summary(
    status: http_client::StatusCode,
    content_type: Option<&str>,
    body: &[u8],
    secret: &str,
) -> String {
    let content_type = || {
        content_type.map_or_else(
            || "no content type".to_owned(),
            |value| cut(value, 60, secret),
        )
    };
    if body.is_empty() {
        return format!("HTTP {status}, empty body");
    }
    match ReplyBody::of(body, secret) {
        ReplyBody::ErrorFields(fields) => format!("HTTP {status}, {fields}"),
        ReplyBody::Object(keys) => format!(
            "HTTP {status}, body is a JSON object without error fields (keys: {})",
            keys.join(", ")
        ),
        ReplyBody::Other(bytes) => {
            // rig 交来的非 2xx 正文被它截在 64 KiB，到了这个长度只能说“至少”
            let size = if bytes >= RIG_ERROR_BODY_LIMIT {
                format!("at least {bytes} bytes")
            } else {
                format!("{bytes} bytes")
            };
            format!(
                "HTTP {status}, body: {size} of {}, not a JSON object",
                content_type()
            )
        }
    }
}

/// 应答正文，按能安全写进日志的程度分类
enum ReplyBody {
    /// JSON 对象，在常见键名下带着错误字段
    ErrorFields(String),
    /// JSON 对象，但没有这些字段：只留键名
    Object(Vec<String>),
    /// 其它（HTML 错误页、数组、空正文……）：只留字节数
    Other(usize),
}

/// 服务端常用来放错误原因的键名；只有这些键的字符串和数字值会进日志。
/// 没被覆盖的应答（`errors[]`、只有 `title` 的 problem+json 等）会落到键名摘要，
/// 等有真实样本再补
const ERROR_FIELD_NAMES: [&str; 7] = [
    "type",
    "code",
    "message",
    "msg",
    "error",
    "detail",
    "error_description",
];
const NESTED_ERROR_FIELD_NAMES: [&str; 4] = ["type", "code", "message", "param"];
/// 列出多少个键名
const MAX_LISTED_KEYS: usize = 8;

impl ReplyBody {
    fn of(body: &[u8], secret: &str) -> Self {
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
            return Self::Other(body.len());
        };
        let Some(object) = value.as_object() else {
            return Self::Other(body.len());
        };
        let mut fields = Vec::new();
        for name in ERROR_FIELD_NAMES {
            if let Some(text) = object.get(name).and_then(scalar_text) {
                fields.push(format!("{name}={}", escape_controls(&text)));
            }
        }
        if let Some(error) = object.get("error").and_then(serde_json::Value::as_object) {
            for name in NESTED_ERROR_FIELD_NAMES {
                if let Some(text) = error.get(name).and_then(scalar_text) {
                    fields.push(format!("error.{name}={}", escape_controls(&text)));
                }
            }
        }
        if !fields.is_empty() {
            return Self::ErrorFields(fields.join(" "));
        }
        Self::Object(
            object
                .keys()
                .take(MAX_LISTED_KEYS)
                .map(|key| cut(&escape_controls(key), 24, secret))
                .collect(),
        )
    }
}

/// 字符串和数字原样取出；别的类型不进日志
fn scalar_text(value: &serde_json::Value) -> Option<Cow<'_, str>> {
    match value {
        serde_json::Value::String(text) => Some(Cow::Borrowed(text)),
        serde_json::Value::Number(number) => Some(Cow::Owned(number.to_string())),
        _ => None,
    }
}

/// 把服务端文本里不是空白的控制字符写成 `\u{…}`：它们不能借日志换行，或往终端里塞转义序列。
/// 空白留给随后的脱敏压成单个空格
fn escape_controls(text: &str) -> Cow<'_, str> {
    if !text
        .chars()
        .any(|character| character.is_control() && !character.is_whitespace())
    {
        return Cow::Borrowed(text);
    }
    let mut escaped = String::with_capacity(text.len() + 16);
    for character in text.chars() {
        if character.is_control() && !character.is_whitespace() {
            let _ = write!(escaped, "\\u{{{:x}}}", character as u32);
        } else {
            escaped.push(character);
        }
    }
    Cow::Owned(escaped)
}

/// 按字符截断服务端给的文本。
///
/// 截断点恰好落在一个密钥中间时，把这个密钥完整地留在待截文本里：之后的脱敏只认整串密钥，
/// 留一半就等于把残段写进日志。文本只是恰好以密钥开头的几个字符结尾时不算，照常截断。
pub(super) fn cut(text: &str, max_chars: usize, secret: &str) -> String {
    let mut end = text
        .char_indices()
        .nth(max_chars)
        .map_or(text.len(), |(index, _)| index);
    // 跨过截断点的密钥一定从截断点之前、密钥长度减一字节的窗口里开始
    let mut window = end.saturating_sub(secret.len().saturating_sub(1));
    while !text.is_char_boundary(window) {
        window += 1;
    }
    if let Some(start) = text[window..]
        .find(secret)
        .map(|offset| window + offset)
        .filter(|start| *start < end)
    {
        end = start + secret.len();
    }
    text[..end].to_owned()
}

/// 跳转目标只留协议、主机和路径。它由服务端给出：userinfo 和查询串可能带着凭据，fragment
/// 不会发给服务端。
///
/// 相对地址（含 `//user:password@host?query` 这种只有主机和查询串的）按这次请求的地址解析，
/// 统一从解析结果里取，不按字符串猜。解析不出来、或解析结果没有主机（如 `mailto:`）时只给占位
/// 或协议名，不回显原文。
fn safe_location(location: &str, request_url: &str) -> String {
    match reqwest::Url::parse(request_url)
        .ok()
        .and_then(|base| base.join(location).ok())
    {
        Some(url) if url.has_host() => {
            format!("{}{}", url.origin().ascii_serialization(), url.path())
        }
        Some(url) => format!("{}:…", url.scheme()),
        None => "(unparseable location)".to_owned(),
    }
}
