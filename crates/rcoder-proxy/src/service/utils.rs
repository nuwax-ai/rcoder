//! 工具函数模块
//!
//! 包含代理服务使用的通用工具函数。

use pingora_core::Result as PingoraResult;
use pingora_http::RequestHeader;
use tracing::error;

/// 规范化路径（去除尾部斜杠）
///
/// # 规则
/// - `"/"` → `"/"`（保留根路径）
/// - `"/foo/"` → `"/foo"`
/// - `"/foo/bar/"` → `"/foo/bar"`
pub fn normalize_path(raw: &str) -> &str {
    if raw.len() > 1 {
        raw.trim_end_matches('/')
    } else {
        raw
    }
}

/// 统一的 URI 重写方法，消除重复代码
pub fn rewrite_uri(original_uri: &http::Uri, target_path: String) -> PingoraResult<http::Uri> {
    let new_uri_str = if let Some(query) = original_uri.query() {
        format!("{}?{}", target_path, query)
    } else {
        target_path
    };

    new_uri_str.parse().map_err(|e| {
        error!("URI rewrite failed: {} - {}", new_uri_str, e);
        pingora_core::Error::new(pingora_core::ErrorType::HTTPStatus(400))
    })
}

/// 设置通用请求头
pub fn set_common_headers(upstream_request: &mut RequestHeader) -> PingoraResult<()> {
    upstream_request.insert_header("X-Forwarded-Proto", "http")?;
    Ok(())
}

/// 原样返回 header value。脱敏已移除：日志只有部署方自己可见。
pub fn mask_header_value(value: &str) -> String {
    value.to_string()
}

/// 返回适合日志记录的 URL origin，不包含用户信息、路径、query 或 fragment。
///
/// 配置解析失败时不回显原始输入，防止格式错误的 URL 将敏感内容带入日志。
pub fn url_origin_for_log(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .filter(|parsed| matches!(parsed.scheme(), "http" | "https"))
        .map(|parsed| parsed.origin().ascii_serialization())
        .unwrap_or_else(|| "<invalid-url>".to_string())
}

/// 原样返回 URL（脱敏已移除）。
pub fn mask_url(url: &str) -> String {
    url.to_string()
}

/// 原样返回域名（脱敏已移除）。
pub fn mask_domain(domain: &str) -> String {
    domain.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_path() {
        assert_eq!(normalize_path("/"), "/");
        assert_eq!(normalize_path("/foo"), "/foo");
        assert_eq!(normalize_path("/foo/"), "/foo");
        assert_eq!(normalize_path("/foo/bar/"), "/foo/bar");
        assert_eq!(normalize_path("/foo/bar"), "/foo/bar");
    }

    /// 脱敏已移除：header 值原样返回。
    #[test]
    fn test_mask_header_value() {
        for value in ["short", "1234567890", "12345678901", "abcdefghijklmnop"] {
            assert_eq!(mask_header_value(value), value);
        }
    }

    #[test]
    fn url_origin_for_log_omits_sensitive_url_components() {
        assert_eq!(
            url_origin_for_log(
                "https://user:secret@api.example.com:8443/tenant-a/v1?token=secret#x"
            ),
            "https://api.example.com:8443"
        );
        assert_eq!(
            url_origin_for_log("not a url?token=secret"),
            "<invalid-url>"
        );
        assert_eq!(url_origin_for_log("file:///tmp/secret"), "<invalid-url>");
    }

    /// 脱敏已移除：域名原样返回。
    #[test]
    fn test_mask_domain() {
        for domain in [
            "localhost",
            "short",
            "api.openai.com",
            "anthropic-code-api.nuwax.com",
        ] {
            assert_eq!(mask_domain(domain), domain);
        }
    }

    /// 脱敏已移除：URL 原样返回。
    #[test]
    fn test_mask_url() {
        let url = "https://anthropic-code-api.nuwax.com/api/v1/chat?x=1";
        assert_eq!(mask_url(url), url);
    }

    #[test]
    fn test_rewrite_uri() {
        let uri: http::Uri = "/original/path?query=1".parse().unwrap();
        let new_uri = rewrite_uri(&uri, "/new/path".to_string()).unwrap();
        assert_eq!(new_uri.path(), "/new/path");
        assert_eq!(new_uri.query(), Some("query=1"));

        let uri_no_query: http::Uri = "/original/path".parse().unwrap();
        let new_uri = rewrite_uri(&uri_no_query, "/new/path".to_string()).unwrap();
        assert_eq!(new_uri.path(), "/new/path");
        assert_eq!(new_uri.query(), None);
    }
}
