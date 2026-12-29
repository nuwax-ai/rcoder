//! MCP 配置环境变量占位符改写（`{env:VAR}` → `${VAR}`）在 `.mcp.json` 上的接入点。
//!
//! 实现在 [`shared_types::mcp_env`]，与 agent_abstraction 把 stdio MCP 服务交给 agent 之前的
//! 改写共用同一份；这里只负责在写 `.mcp.json` 时记一条汇总日志（只有变量名，没有值）。

use serde_json::Value;

pub(super) fn rewrite_mcp_env_placeholders(value: &mut Value) {
    let rewrite = shared_types::mcp_env::rewrite_mcp_env_placeholders(value);
    if !rewrite.is_empty() {
        let env_vars: Vec<String> = rewrite.env_vars.into_iter().collect();
        tracing::info!(
            converted_placeholders = rewrite.converted,
            env_vars = ?env_vars,
            "Rewrote MCP env placeholders to template syntax"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::super::{HookConfigInput, write_agent_hook_configs};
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
}
