//! HTTP / Connect 的流式反向代理。

use super::{DataPlaneSpec, TransportError};
use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, Request, StatusCode, header};
use axum::response::Response;
use futures::StreamExt;

/// 逐跳头，请求与响应两个方向都不转发。
pub(super) const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "host",
    "content-length",
];

/// 数据面反代客户端（进程内单例）。
///
/// 构造失败（TLS 后端初始化失败）时返回错误，由调用方转成应答——不用 `expect`：
/// 客户端构造失败不该让请求级 panic 带塌整个中间件。
fn proxy_client() -> Result<&'static reqwest::Client, TransportError> {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let built = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5))
        // 数据面流不设总超时（长任务/PTY 由沙箱生命周期约束）。
        // 禁止跟随重定向：沙箱侧 3xx 不得让代理进程向授权外的目标发起请求
        // （白名单只覆盖首次连接）；3xx 原样交还客户端。
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| TransportError::ClientInit(error.to_string()))?;
    // 竞争下只保留一个实例（get_or_init 语义），另一个构建结果丢弃
    Ok(CLIENT.get_or_init(|| built))
}

impl DataPlaneSpec {
    /// 转发到 `http://{target}{rest}`。请求体与响应体都是流式；上游的状态码与非逐跳头原样回传。
    pub async fn proxy(
        &self,
        request: Request<Body>,
        rest: &str,
    ) -> Result<Response, TransportError> {
        let (parts, body) = request.into_parts();
        let url = format!("http://{}{rest}", self.target);
        let client = proxy_client()?;
        // method 已是合法的 http::Method（hyper 解析过），直接克隆即可。
        let mut outgoing = client.request(parts.method.clone(), &url);
        for (name, value) in parts.headers.iter() {
            if HOP_BY_HOP.contains(&name.as_str())
                || self.strip_request_headers.contains(&name.as_str())
            {
                continue;
            }
            if let Ok(value) = HeaderValue::from_bytes(value.as_bytes()) {
                outgoing = outgoing.header(name.as_str(), value);
            }
        }
        // 客户端自带的凭据头已在上面剥除，这里注入守卫给定的值，上游不会看到重复头。
        let (credential_name, credential) = &self.upstream_credential;
        outgoing = outgoing.header(*credential_name, credential);

        let stream = body
            .into_data_stream()
            .map(|chunk| chunk.map_err(std::io::Error::other));
        let response = outgoing
            .body(reqwest::Body::wrap_stream(stream))
            .send()
            .await
            .map_err(|error| TransportError::Send(error.to_string()))?;

        let status =
            StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let mut builder = Response::builder().status(status);
        let mut empty_with_length = false;
        for (name, value) in response.headers().iter() {
            if HOP_BY_HOP.contains(&name.as_str()) {
                // 上游声明了空响应体时，`Content-Length: 0` 要原样带给客户端：流式转发会把空体变成
                // chunked，只认 Content-Length 的客户端（openapi-fetch）会把 chunked 空体当成残缺的 JSON。
                if name.as_str() == "content-length" && value.as_bytes() == b"0" {
                    empty_with_length = true;
                }
                continue;
            }
            if let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(name.as_str().as_bytes()),
                HeaderValue::from_bytes(value.as_bytes()),
            ) {
                builder = builder.header(name, value);
            }
        }
        if empty_with_length {
            return builder
                .header(header::CONTENT_LENGTH, "0")
                .body(Body::empty())
                .map_err(|_| TransportError::ResponseInvalid);
        }
        let byte_stream = response
            .bytes_stream()
            .map(|chunk| chunk.map_err(std::io::Error::other));
        builder
            .body(Body::from_stream(byte_stream))
            .map_err(|_| TransportError::ResponseInvalid)
    }
}
