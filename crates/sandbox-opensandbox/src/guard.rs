//! OpenSandbox 数据面守卫。由宿主作为最外层 layer 挂在 OpenSandbox 的专用监听上。
//!
//! 拦截 `/sandboxes/{id}/port/{port}/…`（端口必须是纯数字），其余请求原样放行给路由树。
//! 命中之后的顺序：跨协议检查 → 代理凭据 → 核心授权 → 18080 本地拒绝 → 方法 + 精确路径白名单
//! → 转发。凭据不对、实例不在，对外都是同一个 401，不区分原因。
//!
//! 与上游的差异（方案 v3 的收紧）：上游把 `/sandboxes/{id}/proxy/{port}/…` 之下的所有路径都
//! 转给 execd；这里只放行公开 API 的白名单。`/internal/init`、`/code`、`/pty`、`/v1/isolated`、
//! `/v1/filesystem/{uid}/{gid}` 与 WebSocket 一律不拨号：在这个 Pod 的态势下它们要么拿不到特权、
//! 要么无法工作，但没必要把口子留着。
//!
//! 怎么送在 sandbox-transport（协议无关）；这里只有 OpenSandbox 的解析、授权和错误文案。

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::Response;
use sandbox_transport::{DataPlaneSpec, TransportError};
use shared_types::sandbox::{
    EXECD_TOKEN_HEADER, OpensandboxError, OpensandboxRoute, OpensandboxTarget,
    SECURE_ACCESS_HEADER, codes,
};

use crate::error::{error, unsupported};
use crate::routes::OpensandboxDeps;

/// 不转给 execd 的请求头。逐跳头由传输层处理；这里是上游代理会剥掉的那几类：
/// 调用方的凭据与 cookie、路由与代理控制的头、客户端自带的 forwarded 头（上游会重建，这里不重建），
/// 以及客户端自己伪造的 execd 令牌——转发时只注入核心给的那一个。
const STRIPPED_REQUEST_HEADERS: &[&str] = &[
    "authorization",
    "cookie",
    "open-sandbox-api-key",
    "opensandbox-secure-access",
    "x-execd-access-token",
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-port",
    "x-forwarded-proto",
    "x-real-ip",
    "opensandbox-access-renew",
    "opensandbox-skip-activity",
];

/// 公开 API 的白名单：(方法, 路径)。`*` 匹配恰好一段非空路径段。对照的是钉版 execd rc.3 的
/// `web/router.go`，去掉 `/code`、`/pty`、`/v1/isolated`、`/v1/filesystem/:uid/:gid` 与
/// `/internal/init`。v1 不含任何 WebSocket 路径。
const ALLOWLIST: &[(&str, &str)] = &[
    ("GET", "/ping"),
    ("GET", "/ready"),
    ("POST", "/command"),
    ("DELETE", "/command"),
    ("GET", "/command/status/*"),
    ("GET", "/command/*/logs"),
    ("POST", "/session"),
    ("POST", "/session/*/run"),
    ("DELETE", "/session/*"),
    ("GET", "/files/info"),
    ("DELETE", "/files"),
    ("POST", "/files/mv"),
    ("POST", "/files/permissions"),
    ("GET", "/files/search"),
    ("POST", "/files/replace"),
    ("POST", "/files/upload"),
    ("GET", "/files/download"),
    ("GET", "/directories/list"),
    ("POST", "/directories"),
    ("DELETE", "/directories"),
    ("GET", "/metrics"),
    ("GET", "/metrics/watch"),
];

const MISSING_SECURE_ACCESS_MESSAGE: &str =
    "This sandbox requires the OpenSandbox-Secure-Access header for access.";

/// 解析出来的数据面路由。
struct DataRoute {
    sandbox_id: String,
    port: u16,
    /// 去掉 `/sandboxes/{id}/port/{port}` 前缀之后的路径与查询串。
    rest: String,
}

/// 从请求里找出数据面目标。路径长得像 `/sandboxes/{id}/port/{port}…` 而端口不是合法端口号时
/// 返回 `Err(())`：由守卫直接回 404，不放行给路由树。
fn resolve_target(uri: &Uri) -> Result<Option<DataRoute>, ()> {
    let path = uri.path();
    let mut segments = path.trim_start_matches('/').split('/');
    if segments.next() != Some("sandboxes") {
        return Ok(None);
    }
    let Some(sandbox_id) = segments.next() else {
        return Ok(None);
    };
    if segments.next() != Some("port") {
        return Ok(None);
    }
    // 长得像数据面的路径，但沙箱 id 是空的：按不存在处理，不放行。
    if sandbox_id.is_empty() {
        return Err(());
    }
    let Some(port_text) = segments.next() else {
        return Ok(None);
    };
    // 只认十进制数字：`+80`、`080`、`0x10` 这些写法按不存在处理
    if !port_text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(());
    }
    let Ok(port) = port_text.parse::<u16>() else {
        return Err(());
    };
    if port == 0 || port_text.len() > 1 && port_text.starts_with('0') {
        return Err(());
    }
    let rest_path = format!("/{}", segments.collect::<Vec<_>>().join("/"));
    let rest = match uri.query() {
        Some(query) => format!("{rest_path}?{query}"),
        None => rest_path,
    };
    Ok(Some(DataRoute {
        sandbox_id: sandbox_id.to_string(),
        port,
        rest,
    }))
}

/// 方法 + 精确路径白名单。按原始路径比：`/files/%75pload` 这种写法不算命中。
fn is_allowed(method: &Method, path: &str) -> bool {
    let path = path.split('?').next().unwrap_or(path);
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    ALLOWLIST.iter().any(|(allowed_method, allowed_path)| {
        if method.as_str() != *allowed_method {
            return false;
        }
        let pattern = allowed_path
            .trim_start_matches('/')
            .split('/')
            .collect::<Vec<_>>();
        pattern.len() == segments.len()
            && pattern
                .iter()
                .zip(&segments)
                .all(|(want, got)| match *want {
                    "*" => !got.is_empty() && *got != "." && *got != "..",
                    _ => want == got,
                })
    })
}

/// 授权失败怎么回。凭据不对、实例不在，对外都是同一个 401；后端自身故障（存储读失败、
/// 令牌解不开）不是鉴权结论，回 503——fail-closed，但别让排障时把故障当成凭据问题。
fn authorize_failure(failure: OpensandboxError) -> Response {
    if failure.status >= 500 {
        tracing::warn!(
            code = %failure.code,
            "opensandbox 数据面授权时后端故障"
        );
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            codes::INTERNAL_ERROR,
            "Sandbox backend temporarily unavailable.",
        );
    }
    denied()
}

fn denied() -> Response {
    error(
        StatusCode::UNAUTHORIZED,
        codes::MISSING_OR_INVALID_SECURE_ACCESS,
        MISSING_SECURE_ACCESS_MESSAGE,
    )
}

fn has_e2b_routing_headers(headers: &axum::http::HeaderMap) -> bool {
    headers
        .keys()
        .any(|name| name.as_str().starts_with("e2b-sandbox-"))
}

fn is_upgrade(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get_all("connection")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
}

pub async fn data_plane_guard(
    State(deps): State<OpensandboxDeps>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let route = match resolve_target(request.uri()) {
        Ok(Some(route)) => route,
        Ok(None) => return next.run(request).await,
        Err(()) => return error(StatusCode::NOT_FOUND, codes::NOT_FOUND, "Not Found"),
    };
    // 两套沙箱协议各有各的监听。E2B 的路由头出现在 OpenSandbox 的入口上，两边都不认：直接拒绝，
    // 免得同一请求被两套规则各解释一遍。
    if has_e2b_routing_headers(request.headers()) {
        return error(
            StatusCode::BAD_REQUEST,
            codes::INVALID_PARAMETER,
            "ambiguous routing: E2B sandbox headers on the OpenSandbox entry",
        );
    }
    let Some(credential) = request
        .headers()
        .get(SECURE_ACCESS_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
    else {
        return denied();
    };
    let target = match deps
        .core
        .data_plane
        .authorize(
            OpensandboxRoute {
                sandbox_id: &route.sandbox_id,
                port: route.port,
            },
            credential,
        )
        .await
    {
        Ok(target) => target,
        Err(failure) => return authorize_failure(failure),
    };
    let OpensandboxTarget::Upstream {
        address,
        execd_token,
    } = target
    else {
        // 只用于 SDK 初始化的端口：验过凭据后在本地拒绝，没有上游目标，零拨号。
        return unsupported("egress");
    };
    if is_upgrade(request.headers()) {
        return unsupported("WebSocket");
    }
    if !is_allowed(request.method(), &route.rest) {
        return error(
            StatusCode::NOT_FOUND,
            codes::NOT_FOUND,
            "path is not in the OpenSandbox public API allowlist",
        );
    }
    let spec = DataPlaneSpec {
        target: address,
        strip_request_headers: STRIPPED_REQUEST_HEADERS,
        upstream_credential: (EXECD_TOKEN_HEADER, execd_token),
    };
    match spec.proxy(request, &route.rest).await {
        Ok(response) => response,
        Err(failure) => {
            let status = match failure {
                TransportError::ClientInit(_) => StatusCode::INTERNAL_SERVER_ERROR,
                TransportError::ConnectTimeout | TransportError::HeadTimeout => {
                    StatusCode::GATEWAY_TIMEOUT
                }
                _ => StatusCode::BAD_GATEWAY,
            };
            // 客户端都建不起来是进程级故障，单独升级日志级别。
            if matches!(failure, TransportError::ClientInit(_)) {
                tracing::error!(
                    sandbox_id = %route.sandbox_id,
                    port = route.port,
                    error = %failure,
                    "opensandbox 数据面转发失败"
                );
            } else {
                tracing::warn!(
                    sandbox_id = %route.sandbox_id,
                    port = route.port,
                    error = %failure,
                    "opensandbox 数据面转发失败"
                );
            }
            match status {
                StatusCode::GATEWAY_TIMEOUT => error(
                    status,
                    codes::INTERNAL_ERROR,
                    "Sandbox did not respond in time",
                ),
                _ => error(status, codes::INTERNAL_ERROR, "Sandbox is unreachable"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{authorize_failure, is_allowed, resolve_target};
    use axum::http::{Method, StatusCode};
    use shared_types::sandbox::{OpensandboxError, codes};

    fn route(path: &str) -> Result<Option<(String, u16, String)>, ()> {
        resolve_target(&path.parse().unwrap())
            .map(|route| route.map(|route| (route.sandbox_id, route.port, route.rest)))
    }

    #[test]
    fn backend_failures_are_not_reported_as_authorization_failures() {
        let unauthorized = OpensandboxError::unauthorized(
            codes::MISSING_OR_INVALID_SECURE_ACCESS,
            "This sandbox requires the OpenSandbox-Secure-Access header for access.",
        );
        assert_eq!(
            authorize_failure(unauthorized).status(),
            StatusCode::UNAUTHORIZED
        );
        let internal = OpensandboxError::internal();
        assert_eq!(
            authorize_failure(internal).status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn data_plane_paths_resolve_to_sandbox_port_and_rest() {
        assert_eq!(
            route("/sandboxes/abc123/port/44772/ping").unwrap(),
            Some(("abc123".to_string(), 44772, "/ping".to_string()))
        );
        assert_eq!(
            route("/sandboxes/abc123/port/44772/files/download?path=/tmp/a%20b").unwrap(),
            Some((
                "abc123".to_string(),
                44772,
                "/files/download?path=/tmp/a%20b".to_string()
            ))
        );
    }

    #[test]
    fn other_paths_are_left_to_the_router() {
        for path in [
            "/v1/sandboxes",
            "/v1/sandboxes/abc123",
            "/sandboxes/abc123",
            "/sandboxes/abc123/port",
            "/sandboxes",
            "/health",
            // E2B 的路径路由（第二段是端口）：不归这个守卫管
            "/sandboxes/abc123/49983/health",
        ] {
            assert_eq!(route(path).unwrap(), None, "{path}");
        }
    }

    #[test]
    fn malformed_ports_are_not_found() {
        for path in [
            "/sandboxes/abc123/port/abc/ping",
            "/sandboxes/abc123/port/0/ping",
            "/sandboxes/abc123/port/65536/ping",
            "/sandboxes/abc123/port/-1/ping",
            "/sandboxes/abc123/port/+44772/ping",
            "/sandboxes//port/44772/ping",
        ] {
            assert_eq!(route(path), Err(()), "{path}");
        }
    }

    #[test]
    fn the_allowlist_is_method_and_exact_path() {
        for (method, path) in [
            ("GET", "/ping"),
            ("POST", "/command"),
            ("POST", "/session/abc/run"),
            ("DELETE", "/session/abc"),
            ("GET", "/command/status/abc"),
            ("GET", "/command/abc/logs"),
            ("GET", "/files/download"),
            ("POST", "/files/upload"),
            ("GET", "/metrics/watch"),
        ] {
            assert!(
                is_allowed(&Method::from_bytes(method.as_bytes()).unwrap(), path),
                "{method} {path}"
            );
        }
        for (method, path) in [
            ("POST", "/ping"),
            ("GET", "/command"),
            ("DELETE", "/session"),
            ("POST", "/session//run"),
            ("POST", "/session/a/b/run"),
            ("GET", "/internal/init"),
            ("POST", "/internal/init"),
            ("POST", "/code"),
            ("POST", "/pty"),
            ("POST", "/v1/isolated/session"),
            ("GET", "/v1/filesystem/0/0/files/info"),
            ("GET", "/metrics/"),
            ("GET", "/files/%75pload"),
            ("GET", "/ping/"),
            ("GET", "/"),
            ("GET", "/command/status/.."),
            ("GET", "/command/./logs"),
            ("GET", "/files/.."),
        ] {
            assert!(
                !is_allowed(&Method::from_bytes(method.as_bytes()).unwrap(), path),
                "{method} {path}"
            );
        }
        // 查询串不参与匹配
        assert!(is_allowed(&Method::GET, "/files/download?path=/tmp/a"));
    }
}
