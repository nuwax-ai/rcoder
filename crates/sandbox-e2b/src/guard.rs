//! E2B 数据面守卫。由宿主作为最外层 layer 挂载。
//!
//! 拦截规则（三选一，命中即短路，不进入 rcoder 路由树）：
//! 1. **头路由**（M1，官方 SDK 兼容）：请求带 `E2b-Sandbox-Id` 头
//!    （+可选 `E2b-Sandbox-Port`，默认 49983）
//! 2. **路径路由**（M1.5，无泛域名场景）：`/sandboxes/{id}/{port}/...`，
//!    第二段纯数字 = 数据面；非数字（timeout/connect/...）= 控制面，放行
//! 3. 其余请求原样放行
//!
//! 两种路由统一走同一授权：沙箱存在、Ready、未到期、token 匹配
//! （`X-Access-Token` 头或 `?access_token=` 查询参数——WS 客户端不便带自定义头）。
//! 端口必须在白名单内（防 SSRF / 任意端口转发）。目标只取受管 Pod。
//!
//! 协议：HTTP/Connect 双向流式透传；WebSocket upgrade → 真实上游握手代理。怎么送在
//! sandbox-transport（协议无关）；这里只负责 E2B 的解析、授权和错误文案。
use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use sandbox_transport::DataPlaneSpec;
use sandbox_transport::TransportError;
use shared_types::request_locale::from_headers;
use shared_types::sandbox::ENVD_PORT;

use crate::routes::SandboxDeps;

/// E2B 的路由头与客户端自带的凭据头，不向上游透传。
const STRIPPED_REQUEST_HEADERS: &[&str] = &["e2b-sandbox-id", "e2b-sandbox-port", "x-access-token"];

/// 从请求解析数据面目标：(sandbox_id, port, 剩余路径与查询)。
/// 返回 None = 不拦截（放行路由树）。
pub(crate) fn resolve_target(
    uri: &Uri,
    headers: &axum::http::HeaderMap,
) -> Option<(String, i32, String)> {
    // 模式 1：头路由（官方 SDK）
    if let Some(id) = headers
        .get("E2b-Sandbox-Id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
    {
        let port = match headers.get("E2b-Sandbox-Port") {
            None => ENVD_PORT,
            // 端口头非法（非数字/越界）不得静默回落默认端口——那会把
            // 恶意构造的端口重定向到 envd；放行给控制面（404）。
            Some(value) => {
                let text = value.to_str().ok()?;
                let Ok(port) = text.trim().parse::<i32>() else {
                    return None;
                };
                if !(1..=65535).contains(&port) {
                    return None;
                }
                port
            }
        };
        let rest = uri
            .path_and_query()
            .map(|value| value.as_str())
            .unwrap_or("/");
        return Some((id.to_string(), port, rest.to_string()));
    }
    // 模式 2：路径路由 /sandboxes/{id}/{port}/...
    let path = uri.path();
    let mut segments = path.trim_start_matches('/').split('/');
    if segments.next() != Some("sandboxes") {
        return None;
    }
    let id = segments.next()?;
    let port_segment = segments.next()?;
    // 第二段非纯数字 = 控制面子路径（timeout/connect/...），不拦截
    if port_segment.is_empty() || !port_segment.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let port: i32 = port_segment.parse().ok()?;
    let rest_path = format!("/{}", segments.collect::<Vec<_>>().join("/"));
    let rest = match uri.query() {
        Some(query) => format!("{rest_path}?{query}"),
        None => rest_path,
    };
    Some((id.to_string(), port, rest))
}

/// 数据面错误响应：message 按错误码 + Accept-Language 解析（默认 en-US，
/// 见 shared_types_i18n）。HTTP 状态语义码保持 status，避免破坏既有客户端。
fn error_response(status: StatusCode, code: &str, locale: &str) -> Response {
    let message = shared_types::error_codes::get_error_message(code, locale);
    (
        status,
        axum::Json(serde_json::json!({ "code": status.as_u16(), "message": message })),
    )
        .into_response()
}

fn is_websocket_upgrade(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get("upgrade")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false)
}

fn access_token(headers: &axum::http::HeaderMap, uri: &Uri) -> String {
    if let Some(token) = headers
        .get("X-Access-Token")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
    {
        return token.to_string();
    }
    // WS 客户端不便带自定义头：支持 ?access_token= 查询参数。
    // 值按 RFC 3986 做百分号解码，与服务端"查询参数是百分号编码的"这一
    // 通用约定一致（通用 URL 构造器会对参数值整体 encodeURIComponent）。
    // 如实说明：当前 `random_token()` 的字母表是 [a-z0-9]，编码后不变，
    // 所以对平台签发的 token 这是空操作；保留它是为了字母表将来放宽时
    // 不会变成 401 悬案（请求头路径不编码、查询路径编码，两路在这里对齐）。
    // 只解百分号、不把 '+' 当空格——查询串里 '+' 是字面量，form 体的规则
    // 不适用。解不出 UTF-8 就原样返回：交给后面的哈希比对失败
    // （fail-closed），不在这里放行。
    let query = uri.query().unwrap_or("");
    for pair in query.split('&') {
        let mut parts = pair.splitn(2, '=');
        if parts.next() == Some("access_token")
            && let Some(value) = parts.next()
        {
            return percent_encoding::percent_decode_str(value)
                .decode_utf8()
                .map(|decoded| decoded.into_owned())
                .unwrap_or_else(|_| value.to_string());
        }
    }
    String::new()
}

pub async fn data_plane_guard(
    State(deps): State<SandboxDeps>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let Some((sandbox_id, port, rest)) = resolve_target(request.uri(), request.headers()) else {
        return next.run(request).await;
    };
    let locale = from_headers(request.headers());
    let Some(data_plane) = deps.data_plane() else {
        return error_response(
            StatusCode::NOT_FOUND,
            shared_types::error_codes::ERR_E2B_NOT_ENABLED,
            locale,
        );
    };
    if !deps.allowed_ports.contains(&port) {
        return error_response(
            StatusCode::FORBIDDEN,
            shared_types::error_codes::ERR_E2B_PORT_NOT_ALLOWED,
            locale,
        );
    }
    let token = access_token(request.headers(), request.uri());
    let grant = match data_plane
        .authorize(
            shared_types::sandbox::DataPlaneSelector {
                sandbox_id: &sandbox_id,
                port,
            },
            &token,
        )
        .await
    {
        Ok(grant) => grant,
        Err(_) => {
            return error_response(
                StatusCode::UNAUTHORIZED,
                shared_types::error_codes::ERR_E2B_SANDBOX_UNAVAILABLE,
                locale,
            );
        }
    };
    let pod_ip = match data_plane.target_address(&grant).await {
        Ok(ip) => ip,
        Err(_) => {
            return error_response(
                StatusCode::NOT_FOUND,
                shared_types::error_codes::ERR_E2B_POD_UNREACHABLE,
                locale,
            );
        }
    };
    let spec = DataPlaneSpec {
        target: format!("{pod_ip}:{port}"),
        strip_request_headers: STRIPPED_REQUEST_HEADERS,
        upstream_credential: ("X-Access-Token", token),
    };
    let forwarded = if is_websocket_upgrade(request.headers()) {
        spec.tunnel(request, &rest).await
    } else {
        spec.proxy(request, &rest).await
    };
    match forwarded {
        Ok(response) => response,
        Err(error) => {
            let (status, code) = transport_failure(&error);
            // 客户端都建不起来是进程级故障，单独升级日志级别。
            if matches!(error, TransportError::ClientInit(_)) {
                tracing::error!(
                    sandbox_id = %sandbox_id,
                    target = %spec.target,
                    error = %error,
                    "e2b 数据面转发失败"
                );
            } else {
                tracing::warn!(
                    sandbox_id = %sandbox_id,
                    target = %spec.target,
                    error = %error,
                    "e2b 数据面转发失败"
                );
            }
            error_response(status, code, locale)
        }
    }
}

/// 传输失败到 E2B 应答的映射：客户端初始化失败是 500，等上游超时是 504，其余 502。
fn transport_failure(error: &TransportError) -> (StatusCode, &'static str) {
    use TransportError as Failure;
    use shared_types::error_codes as codes;
    match error {
        Failure::ClientInit(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            codes::ERR_E2B_DATA_PLANE_UNREACHABLE,
        ),
        Failure::Send(_) => (
            StatusCode::BAD_GATEWAY,
            codes::ERR_E2B_DATA_PLANE_UNREACHABLE,
        ),
        Failure::Connect(_) | Failure::HandshakeWrite(_) => (
            StatusCode::BAD_GATEWAY,
            codes::ERR_E2B_WS_UPSTREAM_UNREACHABLE,
        ),
        Failure::ConnectTimeout | Failure::HeadTimeout => (
            StatusCode::GATEWAY_TIMEOUT,
            codes::ERR_E2B_WS_UPSTREAM_TIMEOUT,
        ),
        Failure::HeadUnreadable => (
            StatusCode::BAD_GATEWAY,
            codes::ERR_E2B_WS_UPSTREAM_HANDSHAKE,
        ),
        Failure::ResponseInvalid => (StatusCode::BAD_GATEWAY, codes::ERR_PROXY_RESPONSE_FAILED),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderName, HeaderValue};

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

    #[test]
    fn header_mode_routes_to_envd_by_default() {
        let uri: Uri = "/anything/here?x=1".parse().unwrap();
        let resolved = resolve_target(&uri, &headers(&[("e2b-sandbox-id", "abc123")]));
        assert_eq!(
            resolved,
            Some((
                "abc123".to_string(),
                49983,
                "/anything/here?x=1".to_string()
            ))
        );
    }

    #[test]
    fn header_mode_honours_port_header() {
        let uri: Uri = "/mcp".parse().unwrap();
        let resolved = resolve_target(
            &uri,
            &headers(&[("e2b-sandbox-id", "abc123"), ("e2b-sandbox-port", "8788")]),
        );
        assert_eq!(
            resolved,
            Some(("abc123".to_string(), 8788, "/mcp".to_string()))
        );
    }

    #[test]
    fn header_mode_rejects_malformed_port() {
        // 非法端口不得静默回落 49983（等于把恶意端口重定向到 envd）
        for bad in ["", "abc", "99999999999", "-1", "65536"] {
            let uri: Uri = "/x".parse().unwrap();
            assert_eq!(
                resolve_target(
                    &uri,
                    &headers(&[("e2b-sandbox-id", "abc123"), ("e2b-sandbox-port", bad),])
                ),
                None,
                "端口 {bad:?} 应放行给控制面"
            );
        }
    }

    #[test]
    fn path_mode_extracts_id_port_and_rest() {
        let uri: Uri = "/sandboxes/abc123/8788/mcp?session=1".parse().unwrap();
        let resolved = resolve_target(&uri, &headers(&[]));
        assert_eq!(
            resolved,
            Some(("abc123".to_string(), 8788, "/mcp?session=1".to_string()))
        );
    }

    #[test]
    fn path_mode_without_port_falls_through() {
        let uri: Uri = "/sandboxes/abc123".parse().unwrap();
        assert_eq!(resolve_target(&uri, &headers(&[])), None);
    }

    #[test]
    fn control_plane_subpaths_fall_through() {
        // 第二段非纯数字 = 控制面，不得被数据面守卫拦截
        for path in [
            "/sandboxes/abc123/timeout",
            "/sandboxes/abc123/connect",
            "/sandboxes/abc123/pause",
            "/sandboxes/abc123/metrics",
        ] {
            let uri: Uri = path.parse().unwrap();
            assert_eq!(
                resolve_target(&uri, &headers(&[])),
                None,
                "path {path} 应放行"
            );
        }
    }

    #[test]
    fn unrelated_paths_fall_through() {
        for path in ["/health", "/templates", "/computer/chat", "/v2/sandboxes"] {
            let uri: Uri = path.parse().unwrap();
            assert_eq!(
                resolve_target(&uri, &headers(&[])),
                None,
                "path {path} 应放行"
            );
        }
    }

    #[test]
    fn access_token_prefers_header_then_query() {
        let uri: Uri = "/sandboxes/a/49983/health?access_token=fromquery"
            .parse()
            .unwrap();
        let token = access_token(&headers(&[("x-access-token", "fromheader")]), &uri);
        assert_eq!(token, "fromheader");
        let token = access_token(&headers(&[]), &uri);
        assert_eq!(token, "fromquery");
    }

    #[test]
    fn access_token_query_value_is_percent_decoded() {
        // 通用 URL 构造器会把参数值整体 encodeURIComponent：%2F / %3D 之类
        // 必须还原，否则 token 里出现保留字符时永远比对不上。
        let uri: Uri = "/sandboxes/a/49983/health?access_token=a%2Fb%3Dc%20d"
            .parse()
            .unwrap();
        assert_eq!(access_token(&headers(&[]), &uri), "a/b=c d");
    }

    #[test]
    fn access_token_keeps_plus_literal_in_query() {
        // 查询串里 '+' 是字面量，不按 form 体规则变成空格
        let uri: Uri = "/sandboxes/a/49983/health?access_token=a+b"
            .parse()
            .unwrap();
        assert_eq!(access_token(&headers(&[]), &uri), "a+b");
    }

    #[test]
    fn access_token_absent_or_undecodable_yields_empty_or_raw() {
        let none: Uri = "/sandboxes/a/49983/health".parse().unwrap();
        assert_eq!(access_token(&headers(&[]), &none), "");
        // 解不出 UTF-8：原样返回，交给后面的哈希比对失败（fail-closed）
        let broken: Uri = "/sandboxes/a/49983/health?access_token=%FF"
            .parse()
            .unwrap();
        assert_eq!(access_token(&headers(&[]), &broken), "%FF");
    }

    #[test]
    fn port_whitelist_rejects_out_of_list() {
        let allowed = [49983, 8787, 8788];
        assert!(allowed.contains(&8788));
        assert!(!allowed.contains(&9999));
    }
}
