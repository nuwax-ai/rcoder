use std::future::Future;

use crate::i18n::{DEFAULT_LOCALE, SUPPORTED_LOCALES};
use crate::parse_accept_language;

tokio::task_local! {
    static REQUEST_LOCALE: &'static str;
}

/// 在当前异步任务作用域内设置请求语言
pub async fn scope_request_locale<F>(locale: &'static str, fut: F) -> F::Output
where
    F: Future,
{
    REQUEST_LOCALE.scope(locale, fut).await
}

/// 获取当前请求语言（若未设置则回退默认语言）
pub fn current_request_locale() -> &'static str {
    REQUEST_LOCALE
        .try_with(|locale| *locale)
        .unwrap_or(DEFAULT_LOCALE)
}

/// 进程内只读一次环境变量 `DEFAULT_LOCALE`。
static ENV_DEFAULT_LOCALE: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

fn env_default_locale() -> &'static str {
    ENV_DEFAULT_LOCALE.get_or_init(|| {
        std::env::var("DEFAULT_LOCALE")
            .ok()
            // 只返回已知语言的 'static 字面量，不把 String 泄漏成 'static
            .and_then(|locale| {
                SUPPORTED_LOCALES
                    .iter()
                    .copied()
                    .find(|known| *known == locale)
            })
            .unwrap_or(DEFAULT_LOCALE)
    })
}

/// 按请求头解析语言：`Accept-Language` → 环境变量 `DEFAULT_LOCALE` → 默认 `en-US`。
///
/// http-server 的 handler 与各协议门面共用这一份，错误文案的语言才不会分叉。
pub fn from_headers(headers: &axum::http::HeaderMap) -> &'static str {
    if let Some(header) = headers
        .get("Accept-Language")
        .and_then(|value| value.to_str().ok())
    {
        // parse_accept_language 返回的总是支持的语言或默认值
        return parse_accept_language(Some(header));
    }
    env_default_locale()
}
