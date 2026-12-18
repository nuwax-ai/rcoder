//! 国际化 (i18n) 模块
//!
//! 基于 rust-i18n 实现多语言支持

// 导入 rust-i18n 生成的运行时翻译函数
use crate::_rust_i18n_translate;

/// 支持的语言列表
pub const SUPPORTED_LOCALES: &[&str] = &["zh-CN", "zh-TW", "en-US"];

/// 默认语言
pub const DEFAULT_LOCALE: &str = "en-US";

/// 获取翻译消息（运行时版本）
///
/// 使用 rust-i18n 提供的运行时翻译函数
///
/// # Arguments
/// * `key` - 翻译 key，如 "error.agent_busy"
/// * `locale` - 语言代码，如 "zh-CN", "en-US"
///
/// # Returns
/// 翻译后的字符串，如果找不到则返回 key 本身
pub fn t(key: &str, locale: &str) -> String {
    // 验证 locale 是否有效，无效则使用默认值
    let locale = if SUPPORTED_LOCALES.contains(&locale) {
        locale
    } else {
        DEFAULT_LOCALE
    };

    // 使用 rust-i18n 运行时翻译函数。完全未命中（含 fallback locale）时
    // rust-i18n 返回 "{locale}.{key}" 形状——locale 前缀会原样漏给前端
    // （2026-09-22 app-105 "en-US.error.backend_error" 事故），此处归一为
    // 裸 key：缺条目是本仓可修的缺陷，泄露 locale 前缀只会更难排查。
    let translated = _rust_i18n_translate(locale, key).to_string();
    if translated == format!("{locale}.{key}") {
        key.to_string()
    } else {
        translated
    }
}

/// 获取默认语言的翻译消息
///
/// # Arguments
/// * `key` - 翻译 key，如 "error.agent_busy"
///
/// # Returns
/// 默认语言的翻译字符串
pub fn t_default(key: &str) -> String {
    t(key, DEFAULT_LOCALE)
}

/// 设置全局语言（用于线程本地存储）
pub fn set_locale(locale: &str) {
    let locale = if SUPPORTED_LOCALES.contains(&locale) {
        locale
    } else {
        DEFAULT_LOCALE
    };
    rust_i18n::set_locale(locale);
}

/// 获取当前语言
pub fn get_locale() -> String {
    rust_i18n::locale().to_string()
}

/// 从 HTTP Accept-Language 头解析语言
///
/// # Arguments
/// * `accept_language` - Accept-Language 头的值
///
/// # Returns
/// 优先级最高的支持语言，如果没有匹配则返回默认语言
pub fn parse_accept_language(accept_language: Option<&str>) -> &'static str {
    match accept_language {
        Some(header) => {
            // 解析 Accept-Language，支持 q 权重（例如: zh-CN,zh;q=0.9,en;q=0.8）
            let mut parts: Vec<(&str, f32, usize)> = header
                .split(',')
                .enumerate()
                .map(|(idx, part)| {
                    let mut lang = "";
                    let mut q = 1.0_f32;

                    for (i, seg) in part.split(';').enumerate() {
                        let seg = seg.trim();
                        if i == 0 {
                            lang = seg;
                            continue;
                        }
                        if let Some(value) = seg.strip_prefix("q=")
                            && let Ok(parsed) = value.parse::<f32>()
                        {
                            q = parsed.clamp(0.0, 1.0);
                        }
                    }

                    (lang, q, idx)
                })
                .collect();

            // 按 q 值降序，同权重按原始顺序
            parts.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.2.cmp(&b.2))
            });

            for (lang, _q, _idx) in parts {
                // 尝试匹配完整语言标签
                match lang {
                    // 简体中文
                    "zh-CN" | "zh-Hans" | "zh-Hans-CN" => return "zh-CN",
                    // 繁体中文 (台湾、香港等)
                    "zh-TW" | "zh-HK" | "zh-Hant" | "zh-Hant-TW" | "zh-Hant-HK" => return "zh-TW",
                    // 英文
                    "en-US" | "en-GB" | "en" => return "en-US",
                    _ => {}
                }
                // 尝试匹配主语言（如 zh-CN -> zh）
                let main_lang = lang.split('-').next().unwrap_or("");
                match main_lang {
                    "zh" => return "zh-CN", // 默认简体
                    "en" => return "en-US",
                    _ => {}
                }
            }
            DEFAULT_LOCALE
        }
        None => DEFAULT_LOCALE,
    }
}

/// 像文案键的字面量：带点的全小写标识符（`error.xxx`、`hint.xxx`），或裸的 `success`。
#[cfg(test)]
pub(crate) fn looks_like_message_key(literal: &str) -> bool {
    literal == "success"
        || (literal.starts_with(|c: char| c.is_ascii_lowercase())
            && literal.contains('.')
            && literal
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.'))
}

/// 这门语言自己的条目，而且非空。`t()` 缺条目时回英文或裸键，空条目回空串，这几种在这里都算没有。
#[cfg(test)]
pub(crate) fn catalog_has_entry(locale: &str, key: &str) -> bool {
    matches!(
        crate::_rust_i18n_backend().translate(locale, key),
        Some(text) if !text.is_empty()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_translate_zh_cn() {
        let msg = t("error.agent_busy", "zh-CN");
        assert_eq!(msg, "Agent 正在执行任务");
    }

    #[test]
    fn test_translate_zh_tw() {
        let msg = t("error.agent_busy", "zh-TW");
        assert_eq!(msg, "Agent 正在執行任務");
    }

    #[test]
    fn test_translate_en_us() {
        let msg = t("error.agent_busy", "en-US");
        assert_eq!(msg, "Agent is busy processing");
    }

    #[test]
    fn test_fallback_locale() {
        let msg = t("error.agent_busy", "invalid-locale");
        // 应该回退到默认语言 en-US
        assert_eq!(msg, "Agent is busy processing");
    }

    /// 事故回归闸（2026-09-22 app-105）：① ERR_BACKEND_ERROR 的 i18n 条目
    /// 三语齐备（此前缺条目导致 key 泄漏给前端）；② 完全未命中时回退为裸
    /// key——不允许 rust-i18n 的 "{locale}.{key}" 形状漏出。
    #[test]
    fn backend_error_entry_resolves_and_miss_falls_back_to_bare_key() {
        for locale in ["en-US", "zh-CN", "zh-TW"] {
            let msg = t("error.backend_error", locale);
            assert_ne!(
                msg, "error.backend_error",
                "locale {locale} must have a real entry"
            );
            assert!(
                !msg.contains("error.backend_error"),
                "locale {locale} leaked the key: {msg}"
            );
        }
        // 完全未命中（含 fallback en-US 也无此 key）→ 裸 key，无 locale 前缀
        let miss = t("error.definitely_missing_key_xyz", "en-US");
        assert_eq!(miss, "error.definitely_missing_key_xyz");
        let miss_zh = t("error.definitely_missing_key_xyz", "zh-CN");
        assert_eq!(miss_zh, "error.definitely_missing_key_xyz");
    }

    /// 语言文件的顶层键。三份文件都是平铺的 `key: "文案"`，这里只认这一种写法：
    /// 出现缩进的续行或嵌套时当场失败，那种写法要先扩这个函数。
    fn catalog_keys(source: &str) -> Vec<&str> {
        source
            .lines()
            .filter_map(|line| {
                let line = line.trim_end();
                let content = line.trim_start();
                if content.is_empty() || content.starts_with('#') {
                    return None;
                }
                assert!(
                    !line.starts_with([' ', '\t']),
                    "locale files must stay flat, indented line: {line:?}"
                );
                let (key, _) = line
                    .split_once(':')
                    .unwrap_or_else(|| panic!("locale file line is not `key: value`: {line:?}"));
                Some(key)
            })
            .collect()
    }

    /// 三份语言文件的键集合必须相同。`t()` 在某个语言缺条目时走 en-US 兜底，回的是一段
    /// 非空的英文——"文案非空""不是裸 key"这类断言拦不住缺条目：缺条目的语言不报错，用户直接看到英文。
    #[test]
    fn every_catalog_carries_the_same_keys() {
        let catalogs = [
            ("en-US", include_str!("../locales/en-US.yml")),
            ("zh-CN", include_str!("../locales/zh-CN.yml")),
            ("zh-TW", include_str!("../locales/zh-TW.yml")),
        ]
        .map(|(locale, source)| (locale, catalog_keys(source)));

        let mut covered: Vec<&str> = catalogs.iter().map(|(locale, _)| *locale).collect();
        let mut supported = SUPPORTED_LOCALES.to_vec();
        covered.sort_unstable();
        supported.sort_unstable();
        assert_eq!(
            covered, supported,
            "every supported locale needs its catalog file listed here"
        );

        // 取出来的每个键都是 rust-i18n 在这门语言里自己的非空条目（不走兜底）：取键取错、
        // 文件里写了嵌套、带引号的键或空值，在这里暴露，不会被"集合相同"蒙过去
        for (locale, keys) in &catalogs {
            for key in keys {
                assert!(
                    catalog_has_entry(locale, key),
                    "{locale} catalog has no non-empty entry for {key:?}"
                );
                // 形状规则要认得每一个键，不然按字面量形状扫源码的用例会扫漏它
                assert!(
                    looks_like_message_key(key),
                    "{key:?} in {locale} is not recognised as a message key"
                );
            }
        }

        let (reference_locale, reference) = &catalogs[0];
        for (locale, keys) in &catalogs[1..] {
            let missing: Vec<&str> = reference
                .iter()
                .filter(|key| !keys.contains(key))
                .copied()
                .collect();
            let extra: Vec<&str> = keys
                .iter()
                .filter(|key| !reference.contains(key))
                .copied()
                .collect();
            assert!(
                missing.is_empty() && extra.is_empty(),
                "{locale} vs {reference_locale}: missing {missing:?}, extra {extra:?}"
            );
        }
    }

    #[test]
    fn test_parse_accept_language() {
        // 直接匹配
        assert_eq!(parse_accept_language(Some("zh-CN")), "zh-CN");
        assert_eq!(parse_accept_language(Some("zh-TW")), "zh-TW");
        assert_eq!(parse_accept_language(Some("en-US")), "en-US");

        // 带权重
        assert_eq!(parse_accept_language(Some("zh-CN,zh;q=0.9")), "zh-CN");
        assert_eq!(parse_accept_language(Some("en-US,en;q=0.9")), "en-US");
        assert_eq!(parse_accept_language(Some("en;q=0.8,zh-TW;q=0.9")), "zh-TW");
        assert_eq!(
            parse_accept_language(Some("zh-CN;q=0.7,en-US;q=0.8")),
            "en-US"
        );

        // 繁体中文变体
        assert_eq!(parse_accept_language(Some("zh-HK")), "zh-TW");
        assert_eq!(parse_accept_language(Some("zh-Hant")), "zh-TW");
        assert_eq!(parse_accept_language(Some("zh-Hant-TW")), "zh-TW");

        // 简体中文变体
        assert_eq!(parse_accept_language(Some("zh-Hans")), "zh-CN");

        // 主语言匹配
        assert_eq!(parse_accept_language(Some("zh")), "zh-CN");
        assert_eq!(parse_accept_language(Some("en")), "en-US");

        // 无语言头 -> 默认 en-US
        assert_eq!(parse_accept_language(None), DEFAULT_LOCALE);

        // 不支持的语言 -> 默认 en-US
        assert_eq!(parse_accept_language(Some("fr")), DEFAULT_LOCALE);
    }
}
