//! 语言检测工具
//!
//! 从 HTTP 请求中提取语言偏好
//! 优先级：HTTP Header > 环境变量 > 默认值 (en-US)

use axum::http::HeaderMap;

/// 从 HTTP 请求头获取语言
///
/// 语言检测优先级：
/// 1. HTTP Accept-Language Header
/// 2. 环境变量 DEFAULT_LOCALE
/// 3. 硬编码默认值 "en-US"
///
/// 实现在 `shared_types::request_locale::from_headers`，与协议门面共用一份。
///
/// # Arguments
/// * `headers` - HTTP 请求头
///
/// # Returns
/// 语言代码，如 "zh-CN", "en-US"
pub fn get_locale_from_headers(headers: &HeaderMap) -> &'static str {
    shared_types::request_locale::from_headers(headers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header::HeaderName;

    #[test]
    fn test_get_locale_from_headers_zh_cn() {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("accept-language"),
            "zh-CN".parse().unwrap(),
        );
        assert_eq!(get_locale_from_headers(&headers), "zh-CN");
    }

    #[test]
    fn test_get_locale_from_headers_zh_tw() {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("accept-language"),
            "zh-TW".parse().unwrap(),
        );
        assert_eq!(get_locale_from_headers(&headers), "zh-TW");
    }

    #[test]
    fn test_get_locale_from_headers_zh_hk() {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("accept-language"),
            "zh-HK".parse().unwrap(),
        );
        assert_eq!(get_locale_from_headers(&headers), "zh-TW");
    }

    #[test]
    fn test_get_locale_from_headers_en_us() {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("accept-language"),
            "en-US".parse().unwrap(),
        );
        assert_eq!(get_locale_from_headers(&headers), "en-US");
    }

    #[test]
    fn test_get_locale_from_headers_none() {
        let headers = HeaderMap::new();
        // 无 Header 且无环境变量时，应返回默认值 en-US
        assert_eq!(get_locale_from_headers(&headers), "en-US");
    }

    #[test]
    fn test_get_locale_from_headers_unsupported() {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("accept-language"),
            "fr-FR".parse().unwrap(),
        );
        // 不支持的语言应返回默认值
        assert_eq!(get_locale_from_headers(&headers), "en-US");
    }
}
