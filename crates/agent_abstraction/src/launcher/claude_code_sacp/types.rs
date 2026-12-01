use std::collections::HashMap;
use std::sync::Arc;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::schema::v1::{PromptRequest, SessionId};
use agent_config::ContextServerConfig;
use tokio::sync::mpsc;

use super::super::lifecycle::AgentLifecycleGuard;
use crate::acp::CancelNotificationRequestWrapper;

/// 使用 v1 稳定协议版本（与所有 ACP v1 agent 兼容）
pub(crate) const VERSION: ProtocolVersion = ProtocolVersion::V1;

/// 环境变量键名常量
pub(crate) const ENV_ANTHROPIC_API_KEY: &str = "ANTHROPIC_API_KEY";
pub(crate) const ENV_ANTHROPIC_BASE_URL: &str = "ANTHROPIC_BASE_URL";
pub(crate) const ENV_ANTHROPIC_MODEL: &str = "ANTHROPIC_MODEL";
pub(crate) const ENV_DISABLE_NONESSENTIAL: &str = "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC";
pub(crate) const ENV_AGENT_SDK_SKIP_VERSION_CHECK: &str = "CLAUDE_AGENT_SDK_SKIP_VERSION_CHECK";
/// 双保险：显式禁用错误上报（Sentry/Datadog），防止 claude 版本变化导致总开关覆盖不全
pub(crate) const ENV_DISABLE_ERROR_REPORTING: &str = "DISABLE_ERROR_REPORTING";
/// 双保险：显式禁用 GrowthBook 特性开关轮询（cdn.growthbook.io）
pub(crate) const ENV_DISABLE_GROWTHBOOK: &str = "DISABLE_GROWTHBOOK";
pub(crate) const ENV_RUST_LOG: &str = "RUST_LOG";
pub(crate) const ENV_AGENT_WORKING_DIR: &str = "AGENT_WORKING_DIR";
pub(crate) const ENV_AGENT_PROJECT_ID: &str = "AGENT_PROJECT_ID";

/// OpenAI 环境变量常量
pub(crate) const ENV_OPENAI_API_KEY: &str = "OPENAI_API_KEY";
pub(crate) const ENV_OPENAI_BASE_URL: &str = "OPENAI_BASE_URL";
/// nuwaxcode 使用 OPENCODE_MODEL 而不是 OPENAI_MODEL
pub(crate) const ENV_OPENCODE_MODEL: &str = "OPENCODE_MODEL";

/// Codex 环境变量常量（nuwax-codex-acp 使用这些变量）
pub(crate) const ENV_CODEX_API_KEY: &str = "CODEX_API_KEY";
pub(crate) const ENV_CODEX_BASE_URL: &str = "CODEX_BASE_URL";

/// nuwaxcode 权限模式环境变量
/// 当 agent_mode=ask 时，通过此环境变量覆盖 nuwaxcode 的默认权限配置
pub(crate) const ENV_OPENCODE_PERMISSION: &str = "OPENCODE_PERMISSION";

/// 代理模式下环境变量里的占位符，启动前被替换成本 agent 进程专属的 service_uuid
pub(crate) const SERVICE_UUID_PLACEHOLDER: &str = "{SERVICE_UUID}";

/// Agent 配置参数 (与旧版兼容)
#[derive(Debug, Clone)]
pub struct SacpAgentLaunchConfig {
    /// 命令路径
    pub command: String,
    /// 命令参数
    pub args: Vec<String>,
    /// 环境变量
    pub env: HashMap<String, String>,
    /// Context 服务器配置 (MCP servers)
    pub context_servers: HashMap<String, ContextServerConfig>,
}

/// Agent 连接信息（SACP 版本）
pub struct SacpLauncherConnectionInfo {
    /// 会话 ID
    pub session_id: SessionId,
    /// 发送 Prompt 消息的通道（有界通道，提供背压保护）
    pub prompt_tx: mpsc::Sender<PromptRequest>,
    /// 发送取消请求的通道（有界通道，提供背压保护）
    pub cancel_tx: mpsc::Sender<CancelNotificationRequestWrapper>,
    /// 生命周期守卫（自动清理资源）
    pub lifecycle_guard: Arc<AgentLifecycleGuard>,
}
