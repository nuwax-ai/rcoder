//! 全局中间件与安全响应头（从 router.rs 拆出；层序敏感，语义见各段注释）。

use std::sync::Arc;

use arc_swap::ArcSwap;

use axum::{
    Router, extract::DefaultBodyLimit, http::Request, middleware::Next, response::Response,
};

async fn locale_context_middleware(mut req: Request<axum::body::Body>, next: Next) -> Response {
    let locale = shared_types::parse_accept_language(
        req.headers()
            .get("accept-language")
            .and_then(|v| v.to_str().ok()),
    );

    req.extensions_mut().insert(locale);

    shared_types::scope_request_locale(locale, async move { next.run(req).await }).await
}

/// 统一解析 `x-resource-*` 容器规格 header 并写入 request extensions：
/// handler / 转发层直接读取解析结果，不再各自重复解析；格式或范围错误保留到
/// 各入口按自身响应契约返回（避免无关接口因未知 header 改变行为）。
async fn resource_limit_headers_middleware(
    mut req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let parsed =
        rcoder_engine::service::resource_limits::ResourceLimitHeaders::parse(req.headers());
    req.extensions_mut().insert(parsed);
    next.run(req).await
}

/// 业务面全局中间件链：body 限制 → Trace（traceparent 贯通）→
/// API Key 鉴权（支持热更新）→ locale 注入。
/// HTTP 指标在所有路由合并后统一挂载。
///
/// internal / file-server 同用可选服务 key；预览对等接口保留自身 token。
pub(super) fn apply_global_middleware(
    router: Router,
    api_key_config: Arc<ArcSwap<shared_types::ApiKeyAuthConfig>>,
) -> Router {
    router
        .layer(DefaultBodyLimit::max(50 * 1024 * 1024)) // 50MB body 大小限制
        // HTTP 请求日志（target: tower_http → rcoder.log）+ W3C traceparent 提取
        // （入站 trace 贯通：e2e 注入 traceparent 时请求 span 继承远端 trace）
        .layer(
            tower_http::trace::TraceLayer::new_for_http().make_span_with(
                |req: &Request<axum::body::Body>| {
                    rcoder_telemetry::make_span_with_trace_parent(req)
                },
            ),
        )
        // API Key 鉴权中间件（支持热更新）
        .layer(axum::middleware::from_fn(move |req, next| {
            crate::middleware::api_key_middleware::api_key_middleware_handler(
                Arc::clone(&api_key_config),
                req,
                next,
            )
        }))
        .layer(axum::middleware::from_fn(locale_context_middleware))
        .layer(axum::middleware::from_fn(resource_limit_headers_middleware))
}

/// Axum 安全响应头（包括 internal / file-server，不作用于独立 Pingora 入口）。
pub(super) fn apply_security_headers(router: Router) -> Router {
    router
        // RCoder 经 Java 服务对外提供访问，iframe 嵌入策略由对外服务统一控制。
        // 暂停全局注入 DENY，避免该响应头随转发阻止业务页面嵌入。
        // .layer(tower_http::set_header::SetResponseHeaderLayer::overriding(
        //     axum::http::header::HeaderName::from_static("x-frame-options"),
        //     axum::http::HeaderValue::from_static("DENY"),
        // ))
        .layer(tower_http::set_header::SetResponseHeaderLayer::overriding(
            axum::http::header::HeaderName::from_static("x-content-type-options"),
            axum::http::HeaderValue::from_static("nosniff"),
        ))
        .layer(tower_http::set_header::SetResponseHeaderLayer::overriding(
            axum::http::header::HeaderName::from_static("referrer-policy"),
            axum::http::HeaderValue::from_static("strict-origin-when-cross-origin"),
        ))
        .layer(tower_http::set_header::SetResponseHeaderLayer::overriding(
            axum::http::header::HeaderName::from_static("x-xss-protection"),
            axum::http::HeaderValue::from_static("0"),
        ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request as AxumRequest, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use tower::ServiceExt;

    async fn echo_headers(
        resource_limits: rcoder_engine::service::resource_limits::ResourceLimitHeaders,
    ) -> Response {
        match resource_limits.merged_with(None) {
            Ok(Some(limits)) => format!("memory={:?}", limits.memory).into_response(),
            Ok(None) => "none".into_response(),
            Err(error) => (StatusCode::BAD_REQUEST, error).into_response(),
        }
    }

    #[tokio::test]
    async fn middleware_parses_headers_once_into_extensions() {
        let app = Router::new()
            .route("/echo", get(echo_headers))
            .route("/plain", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(resource_limit_headers_middleware));

        let response = app
            .clone()
            .oneshot(
                AxumRequest::builder()
                    .uri("/echo")
                    .header("x-resource-memory", "6442450944")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        assert_eq!(String::from_utf8_lossy(&body), "memory=Some(6442450944.0)");

        let invalid = app
            .clone()
            .oneshot(
                AxumRequest::builder()
                    .uri("/echo")
                    .header("x-resource-memory", "bad")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

        // 中间件只负责统一解析并写入 extensions；不消费该结果的接口不受影响。
        let unrelated = app
            .oneshot(
                AxumRequest::builder()
                    .uri("/plain")
                    .header("x-resource-memory", "bad")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(unrelated.status(), StatusCode::OK);
    }
}
