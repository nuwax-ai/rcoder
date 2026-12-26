//! MCP 配置里的环境变量占位符改写：`{env:VAR}` → `${VAR}`。
//!
//! 平台下发的 MCP 配置沿用 OpenCode 的 `{env:VAR}` 写法；agent（Claude Code）只认 `${VAR}`
//! （含 `${VAR:-default}`），在启动 MCP 进程时按实际环境展开。这里只改写模板语法：不读取、
//! 不展开任何环境变量的值，日志里也只出现变量名。
//!
//! 两个调用点共用这一份实现，缺一处就会有一类配置不生效：
//! - file-server 往工作区写 `.mcp.json` 之前改写整棵 JSON；
//! - agent_abstraction 把 stdio MCP 服务交给 agent 之前改写 command / args / env。

use std::collections::BTreeSet;

use serde_json::Value;

const OPENCODE_ENV_PLACEHOLDER_PREFIX: &str = "{env:";

/// 一次改写的汇总：改写了几处、涉及哪些变量名。变量名供调用方记日志，值从不进入这里。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct McpEnvPlaceholderRewrite {
    pub converted: usize,
    pub env_vars: BTreeSet<String>,
}

impl McpEnvPlaceholderRewrite {
    pub fn is_empty(&self) -> bool {
        self.converted == 0
    }

    /// 并入另一个调用点或另一次改写的结果。
    pub fn merge(&mut self, other: Self) {
        self.converted += other.converted;
        self.env_vars.extend(other.env_vars);
    }

    /// 改写一个字符串。没有需要改写的占位符时返回 `None`，调用方不必替换原值。
    pub fn rewrite_str(&mut self, input: &str) -> Option<String> {
        rewrite_mcp_env_placeholder_str(input, self)
    }

    /// 改写 JSON 树里所有字符串值：数组元素和对象的值。不处理 object key。
    pub fn rewrite_value(&mut self, value: &mut Value) {
        match value {
            Value::String(text) => {
                if let Some(rewritten) = self.rewrite_str(text) {
                    *text = rewritten;
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.rewrite_value(item);
                }
            }
            Value::Object(map) => {
                for item in map.values_mut() {
                    self.rewrite_value(item);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }
}

/// 改写 JSON 树里所有字符串值中的 `{env:VAR}`。
///
/// 不改动 `${VAR}` / `${VAR:-default}` / `$VAR` / `${env:VAR}`；非法占位符保持原样并记 warn。
pub fn rewrite_mcp_env_placeholders(value: &mut Value) -> McpEnvPlaceholderRewrite {
    let mut rewrite = McpEnvPlaceholderRewrite::default();
    rewrite.rewrite_value(value);
    rewrite
}

fn is_valid_mcp_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn rewrite_mcp_env_placeholder_str(
    input: &str,
    rewrite: &mut McpEnvPlaceholderRewrite,
) -> Option<String> {
    if !input.contains(OPENCODE_ENV_PLACEHOLDER_PREFIX) {
        return None;
    }

    let bytes = input.as_bytes();
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut changed = false;

    while let Some(offset) = input[cursor..].find(OPENCODE_ENV_PLACEHOLDER_PREFIX) {
        let start = cursor + offset;
        // 带 `$` 前缀的 `${env:VAR}` 保持原样，不误伤内部的 `{env:`。
        if start > 0 && bytes[start - 1] == b'$' {
            let next_cursor = start + OPENCODE_ENV_PLACEHOLDER_PREFIX.len();
            output.push_str(&input[cursor..next_cursor]);
            cursor = next_cursor;
            continue;
        }

        output.push_str(&input[cursor..start]);
        let name_start = start + OPENCODE_ENV_PLACEHOLDER_PREFIX.len();
        let Some(close_offset) = input[name_start..].find('}') else {
            tracing::warn!("Invalid MCP env placeholder without closing brace, keeping as-is");
            output.push_str(&input[start..]);
            cursor = input.len();
            break;
        };
        let close = name_start + close_offset;
        let name = &input[name_start..close];
        if is_valid_mcp_env_var_name(name) {
            output.push_str("${");
            output.push_str(name);
            output.push('}');
            rewrite.converted += 1;
            rewrite.env_vars.insert(name.to_string());
            changed = true;
        } else {
            let placeholder = &input[start..=close];
            tracing::warn!(
                placeholder = %placeholder,
                "Invalid MCP env placeholder, keeping as-is"
            );
            // 仅保留前缀并继续扫描，避免畸形占位符吞掉后续合法占位符。
            output.push_str(OPENCODE_ENV_PLACEHOLDER_PREFIX);
            cursor = name_start;
            continue;
        }
        cursor = close + 1;
    }
    output.push_str(&input[cursor..]);

    changed.then_some(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_opencode_placeholders_are_rewritten() {
        let mut value = json!({
            "command": "{env:PROBE_CMD}",
            "args": [
                "probe.mjs",
                "{env:PROBE_SET}",
                "${PROBE_SET}",
                "${PROBE_SET:-fallback}",
                "$PROBE_SET",
                "${env:RAW}",
                "{env:A}{env:_B2}",
                "{env: {env:AFTER_INVALID}",
                "prefix-{env:NESTED}"
            ],
            "env": {
                "FROM_OPENCODE": "{env:PROBE_SET}",
                "FROM_CLAUDE": "${PROBE_SET}",
                "{env:KEY}": "{env:PROBE_SET}",
                "COUNT": 3,
                "FLAG": true,
                "NOTHING": null
            }
        });

        let rewrite = rewrite_mcp_env_placeholders(&mut value);

        assert_eq!(
            value,
            json!({
                "command": "${PROBE_CMD}",
                "args": [
                    "probe.mjs",
                    "${PROBE_SET}",
                    "${PROBE_SET}",
                    "${PROBE_SET:-fallback}",
                    "$PROBE_SET",
                    "${env:RAW}",
                    "${A}${_B2}",
                    "{env: ${AFTER_INVALID}",
                    "prefix-${NESTED}"
                ],
                "env": {
                    "FROM_OPENCODE": "${PROBE_SET}",
                    "FROM_CLAUDE": "${PROBE_SET}",
                    // object key 不改写
                    "{env:KEY}": "${PROBE_SET}",
                    "COUNT": 3,
                    "FLAG": true,
                    "NOTHING": null
                }
            })
        );
        assert_eq!(rewrite.converted, 8);
        // object key `{env:KEY}` 不改写，所以不出现在变量名里
        assert_eq!(
            rewrite.env_vars.into_iter().collect::<Vec<_>>(),
            vec![
                "A",
                "AFTER_INVALID",
                "NESTED",
                "PROBE_CMD",
                "PROBE_SET",
                "_B2"
            ]
        );
    }

    #[test]
    fn invalid_placeholders_are_kept_and_do_not_swallow_later_ones() {
        let mut rewrite = McpEnvPlaceholderRewrite::default();
        let mut value = json!({
            "invalid": ["{env:}", "{env:1ABC}", "{env:VAR:-default}", "{env:BAD.-suffix}", "{env:OPEN", "{env:CLOSED} tail {env:AFTER}"]
        });
        rewrite.rewrite_value(&mut value);
        assert_eq!(
            value,
            json!({
                "invalid": ["{env:}", "{env:1ABC}", "{env:VAR:-default}", "{env:BAD.-suffix}", "{env:OPEN", "${CLOSED} tail ${AFTER}"]
            })
        );
        assert_eq!(rewrite.converted, 2);
        assert_eq!(
            rewrite.env_vars.into_iter().collect::<Vec<_>>(),
            vec!["AFTER", "CLOSED"]
        );
    }

    #[test]
    fn rewrite_str_returns_none_when_there_is_nothing_to_do() {
        let mut rewrite = McpEnvPlaceholderRewrite::default();
        assert!(rewrite.is_empty());
        assert_eq!(rewrite.rewrite_str("plain value"), None);
        assert_eq!(rewrite.rewrite_str("${ALREADY_TEMPLATE}"), None);
        assert_eq!(rewrite.rewrite_str("${env:RAW}"), None);
        // 非法占位符不算一次改写：字符串原样保留，也不计入汇总
        assert_eq!(rewrite.rewrite_str("{env:1BAD}"), None);
        assert_eq!(
            rewrite.rewrite_str("x {env:1BAD} y {env:OK}"),
            Some("x {env:1BAD} y ${OK}".to_string())
        );
        assert_eq!(rewrite.converted, 1);
        assert_eq!(
            rewrite
                .env_vars
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["OK"]
        );
        assert_eq!(
            rewrite.rewrite_str("Bearer {env:API_TOKEN}"),
            Some("Bearer ${API_TOKEN}".to_string())
        );
        assert_eq!(rewrite.converted, 2);
        assert_eq!(
            rewrite
                .env_vars
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["API_TOKEN", "OK"]
        );
    }

    #[test]
    fn merge_combines_counts_and_names() {
        let mut left = McpEnvPlaceholderRewrite::default();
        let mut right = McpEnvPlaceholderRewrite::default();
        left.rewrite_str("{env:A} {env:B}");
        right.rewrite_str("{env:B} {env:C}");
        left.merge(right);
        assert_eq!(left.converted, 4);
        assert_eq!(
            left.env_vars.into_iter().collect::<Vec<_>>(),
            vec!["A", "B", "C"]
        );
    }
}
