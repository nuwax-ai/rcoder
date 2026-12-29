//! 沙箱数据面的传输层：把已经授权的请求转给沙箱 Pod。
//!
//! 只管"怎么送"。目标地址、要剥除的请求头、要注入的上游凭据，都由协议守卫在
//! [`DataPlaneSpec`] 里给全；鉴权、端口白名单、错误文案都留给守卫。OpenSandbox 门面的
//! 数据面用这一份。
//!
//! - HTTP / Connect：流式反向代理，请求体与响应体都不缓冲。
//! - WebSocket：把客户端的升级请求按 HTTP/1.1 原始字节转给上游，上游的应答原样回传；
//!   101 之后双向直通，不解 WS 帧。

mod http_proxy;
mod websocket;

/// 一次数据面转发的全部参数。
#[derive(Debug, Clone)]
pub struct DataPlaneSpec {
    /// 上游地址，形如 `<沙箱 Pod 的 IP>:<端口>`。
    pub target: String,
    /// 不向上游透传的请求头（小写名）：客户端自带的凭据头，以及守卫指定的其它头。
    pub strip_request_headers: &'static [&'static str],
    /// 注入给上游的凭据头。头名按写出的大小写原样发出；值已由守卫校验或换取。
    pub upstream_credential: (&'static str, String),
}

/// 传输失败。按出错的步骤分开列，守卫才能回不同的应答（进程级故障、超时、上游不可达），
/// 日志里也看得出是哪一步出的问题。
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    /// 反向代理客户端初始化失败（TLS 后端）。
    #[error("proxy client init failed: {0}")]
    ClientInit(String),
    /// 连不上上游。
    #[error("upstream connect failed: {0}")]
    Connect(String),
    /// 连接上游超时。
    #[error("upstream connect timed out")]
    ConnectTimeout,
    /// 向上游写 WebSocket 握手失败。
    #[error("upstream handshake write failed: {0}")]
    HandshakeWrite(String),
    /// 上游在应答响应头之前断开，或响应头畸形、超长。
    #[error("upstream closed or sent a malformed response head")]
    HeadUnreadable,
    /// 等上游的响应头超时。
    #[error("timed out waiting for the upstream response head")]
    HeadTimeout,
    /// 请求发出后失败（连接被拒、上游中途断开）。
    #[error("upstream request failed: {0}")]
    Send(String),
    /// 上游的应答无法原样回给客户端（响应头非法，或拒绝响应的响应体读不完整）。
    #[error("upstream response could not be relayed")]
    ResponseInvalid,
}
