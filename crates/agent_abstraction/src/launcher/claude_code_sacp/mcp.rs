use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use agent_client_protocol::schema::v1::{McpServer, McpServerStdio};
use agent_config::ContextServerConfig;
use anyhow::{Context, Result};
use mcp_proxy_args::{RewriteOptions, is_mcp_proxy_convert, rewrite_convert_import_args_to_files};
use shared_types::mcp_env::McpEnvPlaceholderRewrite;
use tracing::{debug, info};

use super::env::build_mcp_server_path_env;

/// mcp-proxy 日志目录（通过 set_mcp_proxy_log_dir 设置，替代 env::set_var 避免 UB）
static MCP_PROXY_LOG_DIR_VALUE: OnceLock<String> = OnceLock::new();

/// 从文件内容中解析 D-Bus 会话地址
fn parse_dbus_address_from_content(content: &str) -> Option<String> {
    content
        .lines()
        .find(|line| line.starts_with("DBUS_SESSION_BUS_ADDRESS="))
        .and_then(|line| line.split_once('='))
        .map(|(_, val)| {
            val.trim()
                .trim_end_matches(';')
                .trim_matches('\'')
                .trim_matches('"')
                .to_string()
        })
}

/// 获取 D-Bus 会话地址
/// 优先从环境变量读取，否则从文件读取
fn get_dbus_session_address() -> Option<String> {
    std::env::var("DBUS_SESSION_BUS_ADDRESS").ok().or_else(|| {
        std::fs::read_to_string("/tmp/dbus-session-env")
            .ok()
            .and_then(|content| parse_dbus_address_from_content(&content))
    })
}

/// mcp-proxy 日志目录环境变量名
pub(crate) const ENV_MCP_PROXY_LOG_DIR: &str = "MCP_PROXY_LOG_DIR";

#[cfg(test)]
pub(crate) fn is_mcp_proxy_command(command: &str) -> bool {
    is_mcp_proxy_convert(command, &["convert".to_string()])
}

#[cfg(test)]
pub(crate) fn has_convert_subcommand(args: &[String]) -> bool {
    is_mcp_proxy_convert("mcp-proxy", args)
}

/// 检测当前日志级别是否为 debug
fn is_debug_log_level() -> bool {
    // 优先检查 RUST_LOG 环境变量
    if let Ok(rust_log) = std::env::var("RUST_LOG") {
        let log_lower = rust_log.to_lowercase();
        return log_lower.contains("debug") || log_lower.contains("trace");
    }
    // 使用 tracing 的 enabled! 宏检测
    tracing::enabled!(tracing::Level::DEBUG)
}

/// 设置 mcp-proxy 日志目录（进程内全局，线程安全）
///
/// 替代 `std::env::set_var("MCP_PROXY_LOG_DIR", ...)` 以避免多线程环境下的 UB。
/// 仅首次调用生效，后续调用会被忽略（OnceLock 语义）。
pub fn set_mcp_proxy_log_dir(path: String) {
    match MCP_PROXY_LOG_DIR_VALUE.set(path.clone()) {
        Ok(()) => {
            info!("[MCP] Set MCP_PROXY_LOG_DIR via OnceLock: {}", path);
        }
        Err(_) => {
            debug!(
                "[MCP] MCP_PROXY_LOG_DIR already set, ignoring new value: {}",
                path
            );
        }
    }
}

/// 获取 mcp-proxy 日志目录
///
/// 优先从进程内 OnceLock 读取（由 `set_mcp_proxy_log_dir` 设置），
/// 其次从环境变量 `MCP_PROXY_LOG_DIR` 读取（兼容外部设置）。
pub(crate) fn get_mcp_proxy_log_dir() -> Option<String> {
    MCP_PROXY_LOG_DIR_VALUE
        .get()
        .cloned()
        .or_else(|| std::env::var(ENV_MCP_PROXY_LOG_DIR).ok())
}

/// 检查参数中是否已有 --log-dir 或 --log-file 参数
pub(crate) fn has_log_dir_arg(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| {
            arg == "--log-dir"
                || arg.starts_with("--log-dir=")
                || arg == "--log-file"
                || arg.starts_with("--log-file=")
        })
}

/// 为 mcp-proxy convert 命令追加诊断参数
///
/// 当检测到以下条件时，自动追加 `--diagnostic` 参数：
/// 1. 命令是 `mcp-proxy`
/// 2. 参数包含 `convert` 子命令
/// 3. 当前日志级别是 debug
///
/// 只有配置了 `MCP_PROXY_LOG_DIR` 环境变量时才追加 `--log-dir` 参数
///
/// 重复检查逻辑：
/// 1. 如果参数中已有 --diagnostic，跳过注入
/// 2. 如果参数中已有 --log-dir 或 --log-file，不追加 --log-dir（避免覆盖用户配置）
pub(crate) fn enhance_mcp_proxy_args(command: &str, args: Vec<String>) -> Vec<String> {
    // 检查是否为 mcp-proxy convert 命令
    if !is_mcp_proxy_convert(command, &args) {
        return args;
    }

    // 检查日志级别是否为 debug
    if !is_debug_log_level() {
        debug!("[MCP] mcp-proxy convert detected, but not debug, skip diagnostic params");
        return args;
    }

    // 检查是否已有 --diagnostic 参数
    let has_diagnostic = args
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| arg == "--diagnostic");
    if has_diagnostic {
        debug!("[MCP] mcp-proxy already has --diagnostic params, skipping");
        return args;
    }

    let mut enhanced_args = args;

    // 追加 --diagnostic 参数
    insert_before_double_dash(&mut enhanced_args, "--diagnostic".to_string());
    info!("[MCP] added --diagnostic params to mcp-proxy");

    // 🔒 关键检查：如果用户已配置 --log-dir 或 --log-file，不覆盖
    if has_log_dir_arg(&enhanced_args) {
        debug!("[MCP] already has config params, skip --log-dir");
        return enhanced_args;
    }

    // 只有配置了 MCP_PROXY_LOG_DIR 环境变量时才追加 --log-dir 参数
    if let Some(log_dir) = get_mcp_proxy_log_dir() {
        let insertion_index = enhanced_args
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(enhanced_args.len());
        enhanced_args.splice(
            insertion_index..insertion_index,
            ["--log-dir".to_string(), log_dir.clone()],
        );
        info!(
            "[MCP] adding mcp-proxy convert --log-dir {} params",
            log_dir
        );
    }

    enhanced_args
}

fn insert_before_double_dash(args: &mut Vec<String>, value: String) {
    let insertion_index = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    args.insert(insertion_index, value);
}

/// 将配置中的 Context 服务器转换为 SACP 协议的 McpServer
pub fn convert_context_servers_sacp(
    configs: &HashMap<String, ContextServerConfig>,
) -> Result<Vec<McpServer>> {
    let rewrite_options = RewriteOptions::new(std::env::temp_dir().join("mcp-proxy-import-cache"));
    convert_context_servers_sacp_with_options(configs, &rewrite_options)
}

pub(crate) fn convert_context_servers_sacp_with_options(
    configs: &HashMap<String, ContextServerConfig>,
    rewrite_options: &RewriteOptions,
) -> Result<Vec<McpServer>> {
    let dbus_address = get_dbus_session_address();
    configs
        .iter()
        .filter(|(_, c)| c.enabled)
        .map(|(name, c)| -> Result<McpServer> {
            let command = c
                .command
                .as_ref()
                .with_context(|| format!("enabled MCP server {name} is missing command"))?;
            // 平台配置里的 `{env:VAR}` 改成 agent 认识的 `${VAR}`，agent 启动 MCP 进程时按实际
            // 环境展开。只改写交给 agent 的三处字符串；下面的 mcp-proxy 识别与参数整理仍按
            // 原始配置进行。
            let mut placeholders = McpEnvPlaceholderRewrite::default();
            let launch_command = placeholders
                .rewrite_str(command)
                .unwrap_or_else(|| command.to_owned());
            let mut server = McpServerStdio::new(name, PathBuf::from(launch_command));

            // 固定顺序：先将内联 fallback JSON 原子改写为文件，再增强诊断参数。
            let original_args = c.args.clone().unwrap_or_default();
            let rewritten =
                rewrite_convert_import_args_to_files(command, &original_args, rewrite_options)
                    .with_context(|| {
                        format!("failed to rewrite MCP fallback arguments for {name}")
                    })?;
            let mut final_args = enhance_mcp_proxy_args(command, rewritten.args);
            for arg in &mut final_args {
                if let Some(rewritten) = placeholders.rewrite_str(arg) {
                    *arg = rewritten;
                }
            }

            if !final_args.is_empty() {
                server = server.args(final_args);
            }

            let mut env_vars: Vec<agent_client_protocol::schema::v1::EnvVariable> =
                if let Some(env) = &c.env {
                    env.iter()
                        .map(|(k, v)| {
                            agent_client_protocol::schema::v1::EnvVariable::new(
                                k.clone(),
                                v.clone(),
                            )
                        })
                        .collect()
                } else {
                    Vec::new()
                };
            for variable in &mut env_vars {
                if let Some(rewritten) = placeholders.rewrite_str(&variable.value) {
                    variable.value = rewritten;
                }
            }
            if !placeholders.is_empty() {
                info!(
                    server = %name,
                    converted_placeholders = placeholders.converted,
                    env_vars = ?placeholders.env_vars,
                    "Rewrote MCP env placeholders to template syntax for the agent"
                );
            }

            // 注入 D-Bus 会话地址
            if let Some(ref addr) = dbus_address
                && !env_vars
                    .iter()
                    .any(|e| e.name == "DBUS_SESSION_BUS_ADDRESS")
            {
                env_vars.push(agent_client_protocol::schema::v1::EnvVariable::new(
                    "DBUS_SESSION_BUS_ADDRESS".to_string(),
                    addr.clone(),
                ));
            }

            // 注入镜像源环境变量（npx/bunx/uvx 子进程使用）
            for (key, val) in crate::mirror_env::collect_mirror_env_vars() {
                if !env_vars.iter().any(|e| e.name == key) {
                    env_vars.push(agent_client_protocol::schema::v1::EnvVariable::new(
                        key, val,
                    ));
                }
            }

            // 注入 PATH 环境变量（关键！）
            // Claude Code SDK 用 MCP server 的 env 替换整个子进程环境。
            // 如果 env 中没有 PATH，mcp-proxy convert --config 模式下
            // 无法找到 uvx/npx 等命令来启动 MCP 子服务。
            if !env_vars.iter().any(|e| e.name == "PATH") {
                let path_value = build_mcp_server_path_env();
                if !path_value.is_empty() {
                    env_vars.push(agent_client_protocol::schema::v1::EnvVariable::new(
                        "PATH".to_string(),
                        path_value,
                    ));
                }
            }

            // 注入 HOME 环境变量（uvx/npx 等工具需要 HOME 来定位缓存目录）
            #[cfg(not(windows))]
            if !env_vars.iter().any(|e| e.name == "HOME")
                && let Ok(home) = std::env::var("HOME")
            {
                env_vars.push(agent_client_protocol::schema::v1::EnvVariable::new(
                    "HOME".to_string(),
                    home,
                ));
            }

            // Windows: 注入 USERPROFILE 和 PATHEXT
            #[cfg(windows)]
            {
                if !env_vars.iter().any(|e| e.name == "USERPROFILE") {
                    if let Ok(profile) = std::env::var("USERPROFILE") {
                        env_vars.push(agent_client_protocol::schema::v1::EnvVariable::new(
                            "USERPROFILE".to_string(),
                            profile,
                        ));
                    }
                }
                if !env_vars.iter().any(|e| e.name == "PATHEXT") {
                    if let Ok(pathext) = std::env::var("PATHEXT") {
                        env_vars.push(agent_client_protocol::schema::v1::EnvVariable::new(
                            "PATHEXT".to_string(),
                            pathext,
                        ));
                    }
                }
            }

            if !env_vars.is_empty() {
                server = server.env(env_vars);
            }

            Ok(McpServer::Stdio(server))
        })
        .collect()
}
