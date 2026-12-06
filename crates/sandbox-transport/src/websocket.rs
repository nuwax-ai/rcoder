//! WebSocket 隧道：真实上游握手代理。

use super::{DataPlaneSpec, TransportError, http_proxy::HOP_BY_HOP};
use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, Request, StatusCode};
use axum::response::Response;
use tokio::io::AsyncWriteExt;

const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const HEAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

impl DataPlaneSpec {
    /// 把客户端的升级请求按 HTTP/1.1 原始字节转给上游，上游的应答原样回传。
    ///
    /// 代理不是握手应答方：上游的 101（含其基于客户端 `Sec-WebSocket-Key` 计算的
    /// `Sec-WebSocket-Accept`）原样回传客户端；随后双向透传，不解 WS 帧
    /// （copy_bidirectional 直通，天然支持 CDP/MCP 等任意子协议）。
    /// 上游不可达或拒绝握手时，调用方拿到明确的失败或上游的真实应答，而不是一个随后黑洞的 101。
    pub async fn tunnel(
        &self,
        request: Request<Body>,
        rest: &str,
    ) -> Result<Response, TransportError> {
        let (parts, _body) = request.into_parts();
        let handshake = self.serialize_upgrade_request(&parts, rest);
        let on_upgrade = hyper::upgrade::on(Request::from_parts(parts, Body::empty()));
        let target = self.target.clone();

        // 连上游 + 转发握手 + 读响应头——全部在应答客户端之前完成。
        let mut upstream =
            match tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::TcpStream::connect(&target))
                .await
            {
                Ok(Ok(stream)) => stream,
                Ok(Err(error)) => return Err(TransportError::Connect(error.to_string())),
                Err(_) => return Err(TransportError::ConnectTimeout),
            };
        if let Err(error) = upstream.write_all(&handshake).await {
            return Err(TransportError::HandshakeWrite(error.to_string()));
        }
        let head = match tokio::time::timeout(HEAD_TIMEOUT, read_response_head(&mut upstream)).await
        {
            Ok(Ok(Some(head))) => head,
            Ok(Ok(None)) | Ok(Err(_)) => return Err(TransportError::HeadUnreadable),
            Err(_) => return Err(TransportError::HeadTimeout),
        };

        // 非 101：上游拒绝升级（如鉴权失败）——缓冲完整响应体后以明文回传。
        // 必须解掉上游的 chunked framing（复审 P2：保留 TE 头透传原始帧会被
        // Hyper 对流式 body 再次 chunked 编码，客户端解码后仍看到帧标记）。
        // 缓冲上限 1MB（上游拒绝响应的合理上界）；超限/畸形按失败处理。
        if head.status != 101 {
            let content_length = head
                .headers
                .iter()
                .find(|(name, _)| name == "content-length")
                .and_then(|(_, value)| value.parse::<u64>().ok());
            let chunked = head.headers.iter().any(|(name, value)| {
                name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked")
            });
            let mut builder = Response::builder()
                .status(StatusCode::from_u16(head.status).unwrap_or(StatusCode::BAD_GATEWAY));
            for (name, value) in &head.headers {
                // 定界头不透传（body 已解帧为明文，由本端重新编码）。
                if HOP_BY_HOP.contains(&name.as_str())
                    || name == "content-length"
                    || name == "transfer-encoding"
                {
                    continue;
                }
                if let (Ok(name), Ok(value)) = (
                    HeaderName::from_bytes(name.as_bytes()),
                    HeaderValue::from_str(value),
                ) {
                    builder = builder.header(name, value);
                }
            }
            let body = read_upstream_error_body(
                upstream,
                head.leftover,
                content_length,
                chunked,
                1024 * 1024,
            )
            .await;
            return match body {
                Some(bytes) => builder
                    .body(Body::from(bytes))
                    .map_err(|_| TransportError::ResponseInvalid),
                None => Err(TransportError::ResponseInvalid),
            };
        }

        // 101：上游握手头逐字回传（Upgrade/Connection/Sec-WebSocket-Accept 等均
        // 由上游生成，对客户端同样合法——Key 是客户端发的同一个值）。
        // 不用 Response::builder()：body() 返回 Result，固定状态码+空 body 没有
        // 失败可能，为一个不可能失败的分支写 expect 等于白送一个 panic 点。
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
        for (name, value) in &head.headers {
            if let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(value),
            ) {
                // append 而非 insert：与 builder.header() 语义一致（同名头累积）
                response.headers_mut().append(name, value);
            }
        }

        tokio::spawn(async move {
            match on_upgrade.await {
                Ok(client_stream) => {
                    // hyper 的 Upgraded 需 TokioIo 包装才有 tokio AsyncRead/Write
                    let mut client = hyper_util::rt::TokioIo::new(client_stream);
                    let mut server = upstream;
                    // 响应头之后可能已经跟着到达的帧字节——先冲给客户端再进双通。
                    if !head.leftover.is_empty() {
                        let _unused = client.write_all(&head.leftover).await;
                    }
                    match tokio::io::copy_bidirectional(&mut client, &mut server).await {
                        Ok((client_to_server, server_to_client)) => {
                            tracing::debug!(
                                target = %target,
                                client_to_server,
                                server_to_client,
                                "sandbox ws 隧道关闭"
                            );
                        }
                        Err(error) => {
                            tracing::debug!(target = %target, error = %error, "sandbox ws 隧道 IO 结束");
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(error = %error, "sandbox ws 升级失败");
                }
            }
        });

        Ok(response)
    }
}

impl DataPlaneSpec {
    /// 把客户端的升级请求重新序列化为 HTTP/1.1 原始字节。
    /// 请求行用**已解析的 rest**（守卫已去掉路由前缀）；剥除名单里的头（客户端自带的凭据头等）
    /// 剔除后注入守卫给定的凭据——查询参数里的令牌（rest 携带）之外，上游同时得到
    /// 标准头形式。Sec-WebSocket-Key/Protocol/Version 必须原样到达上游。
    fn serialize_upgrade_request(&self, parts: &axum::http::request::Parts, rest: &str) -> Vec<u8> {
        let mut out = format!("GET {rest} HTTP/1.1\r\n").into_bytes();
        for (name, value) in parts.headers.iter() {
            let name = name.as_str();
            if self
                .strip_request_headers
                .iter()
                .any(|stripped| name.eq_ignore_ascii_case(stripped))
            {
                continue;
            }
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(value.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        let (credential_name, credential) = &self.upstream_credential;
        out.extend_from_slice(credential_name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(credential.as_bytes());
        out.extend_from_slice(b"\r\n\r\n");
        out
    }
}

struct UpstreamHead {
    status: u16,
    headers: Vec<(String, String)>,
    /// 响应头结束符之后已读到的字节（101 场景=先到的 WS 帧）。
    leftover: Vec<u8>,
}

/// 从上游 socket 读到首个 `\r\n\r\n` 并解析状态行与头。
/// 返回 `Ok(None)` = 连接 EOF / 头超长 / 畸形（见 [`TransportError::HeadUnreadable`]）。
async fn read_response_head(
    stream: &mut tokio::net::TcpStream,
) -> std::io::Result<Option<UpstreamHead>> {
    use tokio::io::AsyncReadExt as _;
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(position) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            let head_end = position + 4;
            let leftover = buf.split_off(head_end);
            buf.truncate(position);
            return Ok(parse_response_head(&buf, leftover));
        }
        if buf.len() > 16 * 1024 {
            return Ok(None);
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..read]);
    }
}

fn parse_response_head(head: &[u8], leftover: Vec<u8>) -> Option<UpstreamHead> {
    let text = std::str::from_utf8(head).ok()?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next()?;
    let mut fields = status_line.splitn(3, ' ');
    let version = fields.next()?;
    if !version.starts_with("HTTP/1.") {
        return None;
    }
    let status: u16 = fields.next()?.parse().ok()?;
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':')?;
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }
    Some(UpstreamHead {
        status,
        headers,
        leftover,
    })
}

/// 缓冲并解帧上游错误响应体（非 101 专用）。
/// - `Some(bytes)`：完整明文体——Content-Length 精确截取 / chunked 解帧至
///   终止块（trailer 忽略）/ 无定界读到 EOF。
/// - `None`：超上限、连接中断（CL 不足）、chunked 帧损坏（见 [`TransportError::ResponseInvalid`]）。
async fn read_upstream_error_body(
    mut stream: tokio::net::TcpStream,
    mut buffer: Vec<u8>,
    content_length: Option<u64>,
    chunked: bool,
    cap: usize,
) -> Option<Vec<u8>> {
    use tokio::io::AsyncReadExt as _;
    let needed = content_length.map(|length| length as usize).unwrap_or(cap);
    let cap = cap.max(needed);
    loop {
        if let Some(length) = content_length {
            if buffer.len() >= length as usize {
                buffer.truncate(length as usize);
                return Some(buffer);
            }
        } else if chunked && let Some((plain, _consumed)) = dechunk(&buffer) {
            return Some(plain);
        }
        if buffer.len() > cap {
            return None;
        }
        let mut chunk = vec![0u8; 16 * 1024];
        match stream.read(&mut chunk).await {
            Ok(0) => {
                // EOF：无定界声明时连接关闭即正文边界；其余为畸形。
                if content_length.is_none() && !chunked {
                    return Some(buffer);
                }
                return None;
            }
            Ok(read) => {
                chunk.truncate(read);
                buffer.extend_from_slice(&chunk);
            }
            Err(_) => return None,
        }
    }
}

/// 解析 chunked 流：成功抵达终止块返回 (明文, 消费字节数)；未完结/畸形返回 None。
fn dechunk(buffer: &[u8]) -> Option<(Vec<u8>, usize)> {
    let mut plain = Vec::new();
    let mut pos = 0usize;
    loop {
        let line_end = buffer[pos..].windows(2).position(|w| w == b"\r\n")? + pos;
        let size_text = &buffer[pos..line_end];
        // chunk 扩展（";ext=..."）取分号前；u8 切片无稳定 split_once。
        let size_hex_end = size_text
            .iter()
            .position(|b| *b == b';')
            .unwrap_or(size_text.len());
        let size_hex = &size_text[..size_hex_end];
        let size = usize::from_str_radix(std::str::from_utf8(size_hex).ok()?.trim(), 16).ok()?;
        pos = line_end + 2;
        if size == 0 {
            // 终止块（忽略 trailer：仅要求其后是行界或恰在此结束）。
            if buffer.len() == pos {
                return Some((plain, pos));
            }
            if buffer[pos..].starts_with(b"\r\n") {
                return Some((plain, pos + 2));
            }
            // trailer 行存在：需要更多数据或后续行——不完整则 None 继续读。
            return None;
        }
        if buffer.len() < pos + size + 2 {
            return None;
        }
        plain.extend_from_slice(&buffer[pos..pos + size]);
        pos += size;
        if &buffer[pos..pos + 2] != b"\r\n" {
            return None;
        }
        pos += 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> DataPlaneSpec {
        DataPlaneSpec {
            target: "10.42.0.7:44772".to_string(),
            strip_request_headers: &[
                "x-sandbox-route-id",
                "x-sandbox-route-port",
                "x-access-token",
            ],
            upstream_credential: ("X-Access-Token", "verified-token".to_string()),
        }
    }

    fn headers(pairs: &[(&str, &str)]) -> axum::http::HeaderMap {
        let mut map = axum::http::HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    fn upgrade_parts(uri: &str, pairs: &[(&str, &str)]) -> axum::http::request::Parts {
        let request: Request<()> = Request::builder()
            .method(axum::http::Method::GET)
            .uri(uri)
            .body(())
            .unwrap();
        let (mut parts, ()) = request.into_parts();
        parts.headers = headers(pairs);
        parts
    }

    #[test]
    fn serialize_upgrade_request_keeps_handshake_and_strips_routing_headers() {
        let parts = upgrade_parts(
            "/sandboxes/abc123/44772/mcp?session=1",
            &[
                ("x-sandbox-route-id", "abc123"),
                ("x-sandbox-route-port", "44772"),
                ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
                ("sec-websocket-version", "13"),
                ("x-access-token", "client-side-token"),
            ],
        );
        let raw = spec().serialize_upgrade_request(&parts, "/mcp?session=1");
        let text = String::from_utf8(raw.clone()).unwrap();
        // 请求行必须是已解析的 rest（去掉沙箱路由前缀），不是原始 URI
        assert!(
            text.starts_with("GET /mcp?session=1 HTTP/1.1\r\n"),
            "请求行必须用解析后的 rest：{text:?}"
        );
        assert!(!text.contains("/sandboxes/"), "路由前缀不得透传上游");
        assert!(text.contains("sec-websocket-key: dGhlIHNhbXBsZSBub25jZQ=="));
        // 客户端 token 剔除、网关校验值注入（恰好一次；头名大小写不敏感）
        assert!(!text.contains("client-side-token"));
        assert_eq!(
            text.to_lowercase()
                .matches("x-access-token: verified-token")
                .count(),
            1
        );
        assert!(!text.contains("x-sandbox-route"), "路由头不得透传");
        // 凭据头按给出的大小写原样写出，并且是头区的最后一行
        assert!(raw.ends_with(b"X-Access-Token: verified-token\r\n\r\n"));
    }

    #[test]
    fn chunked_decode_roundtrip() {
        // 完整 chunked 流 → 明文 + 消费长度
        let (plain, consumed) = dechunk(b"5\r\nhello\r\n0\r\n\r\n").unwrap();
        assert_eq!(plain, b"hello");
        assert_eq!(consumed, b"5\r\nhello\r\n0\r\n\r\n".len());
        // 空体
        let (plain, _) = dechunk(b"0\r\n\r\n").unwrap();
        assert!(plain.is_empty());
        // 多块 + 大小写 hex + chunk 扩展
        let (plain, _) = dechunk(b"3;ext=1\r\nabc\r\n4\r\nABCD\r\n0\r\n\r\n").unwrap();
        assert_eq!(plain, b"abcABCD");
        // 不完整/畸形
        assert!(dechunk(b"5\r\nhel").is_none());
        assert!(dechunk(b"zz\r\n").is_none());
        assert!(dechunk(b"5\r\nhelloXX").is_none());
    }

    #[test]
    fn parse_response_head_101_with_leftover_frames() {
        let head_bytes = b"HTTP/1.1 101 Switching Protocols\r\n\
                           Upgrade: websocket\r\n\
                           Connection: Upgrade\r\n\
                           Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";
        let head = parse_response_head(head_bytes, b"\x81\x05hello".to_vec()).unwrap();
        assert_eq!(head.status, 101);
        let accept = head
            .headers
            .iter()
            .find(|(name, _)| name == "sec-websocket-accept")
            .unwrap();
        assert_eq!(accept.1, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        assert_eq!(head.leftover, b"\x81\x05hello");
    }

    #[test]
    fn parse_response_head_non_101_and_garbage() {
        let head_bytes = b"HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json";
        let head = parse_response_head(head_bytes, Vec::new()).unwrap();
        assert_eq!(head.status, 401);
        assert!(head.leftover.is_empty());

        assert!(parse_response_head(b"garbage", Vec::new()).is_none());
        assert!(parse_response_head(b"HTTP/2.0 101 x", Vec::new()).is_none());
        assert!(parse_response_head(b"HTTP/1.1 abc x", Vec::new()).is_none());
    }
}
