//! MCP 配置环境变量占位符改写: 将 `{env:VAR}` 转为 Claude Code 兼容的 `${VAR}`。

use std::collections::BTreeSet;

use serde_json::Value;

const OPENCODE_ENV_PLACEHOLDER_PREFIX: &str = "{env:";

/// 将 MCP 配置字符串值中的 `{env:VAR}` 占位符改写为 Claude Code 支持的 `${VAR}`。
///
/// 仅改写模板语法，不展开实际环境变量值；不处理 object key；不改动
/// `${VAR}` / `${VAR:-default}` / `$VAR` / `${env:VAR}`；非法占位符保持原样并记录 warn。
pub(super) fn rewrite_mcp_env_placeholders(value: &mut Value) {
    let mut converted = 0usize;
    let mut env_vars = BTreeSet::new();
    rewrite_mcp_env_placeholders_inner(value, &mut converted, &mut env_vars);
    if converted > 0 {
        let env_vars: Vec<String> = env_vars.into_iter().collect();
        tracing::info!(
            converted_placeholders = converted,
            env_vars = ?env_vars,
            "Rewrote MCP env placeholders to Claude Code template syntax"
        );
    }
}

fn rewrite_mcp_env_placeholders_inner(
    value: &mut Value,
    converted: &mut usize,
    env_vars: &mut BTreeSet<String>,
) {
    match value {
        Value::String(text) => {
            if let Some(rewritten) = rewrite_mcp_env_placeholder_str(text, converted, env_vars) {
                *text = rewritten;
            }
        }
        Value::Array(items) => {
            for item in items {
                rewrite_mcp_env_placeholders_inner(item, converted, env_vars);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                rewrite_mcp_env_placeholders_inner(item, converted, env_vars);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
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
    converted: &mut usize,
    env_vars: &mut BTreeSet<String>,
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
        // 已是 Claude Code 支持的 `${env:VAR}` 写法，原样保留，不误伤内部的 `{env:`。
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
            *converted += 1;
            env_vars.insert(name.to_string());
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
    use super::super::{HookConfigInput, write_agent_hook_configs};
    use super::rewrite_mcp_env_placeholders;
    use serde_json::{Value, json};
    use tokio::fs;

    #[tokio::test]
    async fn write_agent_hook_configs_rewrites_mcp_env_placeholders() {
        let temp = tempfile::tempdir().expect("create temp directory");
        let tmp = temp.path();
        let mcp = json!({
            "stdio": {
                "command": "{env:PROBE_CMD}",
                "args": [
                    "probe.mjs",
                    "{env:PROBE_SET}",
                    "${PROBE_SET}",
                    "${PROBE_SET:-fallback}",
                    "$PROBE_SET",
                    "${env:RAW}",
                    "{env:A}{env:_B2}",
                    "{env: {env:AFTER_INVALID}"
                ],
                "env": {
                    "FROM_OPENCODE": "{env:PROBE_SET}",
                    "FROM_CLAUDE": "${PROBE_SET}",
                    "{env:KEY}": "{env:PROBE_SET}"
                }
            },
            "remote": {
                "type": "http",
                "url": "https://example.test/{env:API_HOST}/mcp",
                "headers": {
                    "Authorization": "Bearer {env:API_TOKEN}",
                    "X-Claude": "${API_TOKEN}",
                    "{env:HEADER}": "{env:API_TOKEN}"
                }
            },
            "invalid": {
                "args": ["{env:}", "{env:1ABC}", "{env:VAR:-default}"]
            }
        });
        let hooks = r#"{"Stop":[{"hooks":[{"type":"command","command":"echo {env:HOOK_VAR}"}]}]}"#;
        let perms = r#"{"allow":["{env:PERM_VAR}"]}"#;

        write_agent_hook_configs(
            tmp,
            HookConfigInput {
                mcp_servers_config: Some(mcp.to_string()),
                hooks_config: Some(hooks.to_string()),
                permissions_config: Some(perms.to_string()),
                hook_scripts: None,
            },
        )
        .await
        .expect("write hook configs");

        let mcp_data: Value = serde_json::from_str(
            &fs::read_to_string(tmp.join(".mcp.json"))
                .await
                .expect("read .mcp.json"),
        )
        .expect("parse .mcp.json");
        assert_eq!(
            mcp_data,
            json!({
                "mcpServers": {
                    "stdio": {
                        "command": "${PROBE_CMD}",
                        "args": [
                            "probe.mjs",
                            "${PROBE_SET}",
                            "${PROBE_SET}",
                            "${PROBE_SET:-fallback}",
                            "$PROBE_SET",
                            "${env:RAW}",
                            "${A}${_B2}",
                            "{env: ${AFTER_INVALID}"
                        ],
                        "env": {
                            "FROM_OPENCODE": "${PROBE_SET}",
                            "FROM_CLAUDE": "${PROBE_SET}",
                            "{env:KEY}": "${PROBE_SET}"
                        }
                    },
                    "remote": {
                        "type": "http",
                        "url": "https://example.test/${API_HOST}/mcp",
                        "headers": {
                            "Authorization": "Bearer ${API_TOKEN}",
                            "X-Claude": "${API_TOKEN}",
                            "{env:HEADER}": "${API_TOKEN}"
                        }
                    },
                    "invalid": {
                        "args": ["{env:}", "{env:1ABC}", "{env:VAR:-default}"]
                    }
                }
            })
        );

        // hooksConfig / permissionsConfig 不参与 MCP 占位符转换。
        let settings: Value = serde_json::from_str(
            &fs::read_to_string(tmp.join(".claude").join("settings.json"))
                .await
                .expect("read settings"),
        )
        .expect("parse settings");
        assert_eq!(
            settings["hooks"]["Stop"][0]["hooks"][0]["command"],
            json!("echo {env:HOOK_VAR}")
        );
        assert_eq!(settings["permissions"]["allow"][0], json!("{env:PERM_VAR}"));
    }

    #[tokio::test]
    async fn write_agent_hook_configs_invalid_mcp_json_keeps_existing() {
        let temp = tempfile::tempdir().expect("create temp directory");
        let tmp = temp.path();
        let old_content = "{\"mcpServers\":{\"old\":{\"command\":\"x\"}}}\n";
        fs::write(tmp.join(".mcp.json"), old_content)
            .await
            .expect("write old .mcp.json");

        write_agent_hook_configs(
            tmp,
            HookConfigInput {
                mcp_servers_config: Some("{not valid json".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("invalid mcp json should not fail write");

        assert_eq!(
            fs::read_to_string(tmp.join(".mcp.json"))
                .await
                .expect("read preserved .mcp.json"),
            old_content
        );
    }

    #[test]
    fn rewrite_mcp_env_placeholders_handles_nested_invalid_placeholder() {
        let mut value = json!({"args": ["{env: {env:OK}", "prefix-{env:BAD.-suffix"]});
        rewrite_mcp_env_placeholders(&mut value);
        assert_eq!(
            value,
            json!({"args": ["{env: ${OK}", "prefix-{env:BAD.-suffix"]})
        );
    }
}
