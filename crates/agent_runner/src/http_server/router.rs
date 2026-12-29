//! HTTP 路由定义
//!
//! 定义所有 HTTP 端点和路由

use axum::{
    Json, Router,
    routing::{get, post},
};
use dashmap::DashMap;
use std::sync::Arc;
use tower_http::limit::RequestBodyLimitLayer;
use utoipa::OpenApi;
use utoipa_swagger_ui::SwaggerUi;

use crate::api_key_manager::ApiKeyManager;
use crate::config::AppConfig;
use crate::handler::__path_ready_check;
use crate::handler::ready_check;
use crate::service::AgentSessionService;
use crate::service::local_agent_service::LocalAgentHttpService;

/// HTTP 应用状态
#[derive(Clone)]
pub struct AppState {
    pub config: AppConfig,
    pub agent_session_service: Arc<AgentSessionService>,
    pub api_key_manager: Arc<ApiKeyManager>,
    pub shared_api_key_manager: Arc<DashMap<String, shared_types::ModelProviderConfig>>,
    pub project_uuid_map: Arc<DashMap<String, String>>,
    /// P0-1: agent management state
    pub agent_mgmt_http_state: Option<super::handlers::agent_mgmt_handler::AgentMgmtHttpState>,
}

impl AppState {
    pub fn new(
        config: AppConfig,
        agent_session_service: Arc<AgentSessionService>,
        shared_api_key_manager: Arc<DashMap<String, shared_types::ModelProviderConfig>>,
        project_uuid_map: Option<Arc<DashMap<String, String>>>,
    ) -> Self {
        Self {
            config,
            agent_session_service: agent_session_service.clone(),
            api_key_manager: Arc::new(ApiKeyManager::from_shared(shared_api_key_manager.clone())),
            shared_api_key_manager,
            // 注入共享实例（gRPC 双开时跨协议清理可见）；None = 单 HTTP 形态自建
            project_uuid_map: project_uuid_map.unwrap_or_else(|| Arc::new(DashMap::new())),
            agent_mgmt_http_state: None,
        }
    }

    /// P0-1: 设置 agent management 状态(在 main.rs 中注册)
    pub fn with_agent_mgmt(
        mut self,
        registry: Arc<crate::agent_mgmt::AgentRegistry>,
        path_manager: crate::agent_mgmt::PathManager,
    ) -> Self {
        self.agent_mgmt_http_state = Some(
            super::handlers::agent_mgmt_handler::AgentMgmtHttpState::new(registry, path_manager),
        );
        self
    }

    /// 创建 LocalAgentHttpService 实例用于 RCoder 模式
    pub fn create_local_agent_service(&self) -> Arc<LocalAgentHttpService> {
        Arc::new(LocalAgentHttpService::new(
            self.agent_session_service.clone(),
            self.shared_api_key_manager.clone(),
            self.project_uuid_map.clone(),
            self.config.projects_dir.clone(),
        ))
    }
}

/// 创建 HTTP 路由
///
/// 组合 Computer Agent 路由和 RCoder Agent 路由；启用 `RCODER_EMBED_FILE_SERVER` 时
/// 并入 file-server 路由。
pub fn create_router(state: Arc<AppState>) -> Router {
    // 内嵌 file-server 路由（RCODER_EMBED_FILE_SERVER=true；路径族 /api/* 与
    // agent_runner 自身路由零冲突）。构造失败降级空 Router（warn 可见，与
    // rcoder 主服务的 merged_router 同款语义）
    let file_server_routes = if shared_types::FeatureFlags::get().embed_file_server {
        match crate::file_server_embed::merged_router() {
            Ok(fs_router) => fs_router,
            Err(e) => {
                tracing::warn!("file-server routes not mounted on agent_runner: {e}");
                Router::new()
            }
        }
    } else {
        Router::new()
    };

    create_router_with_file_server(state, file_server_routes)
}

/// agent_runner 自身接口（chat/status 等 JSON 请求体）的请求体上限。
const AGENT_BODY_LIMIT_BYTES: usize = 200 * 1024 * 1024;

fn create_router_with_file_server(state: Arc<AppState>, file_server_routes: Router) -> Router {
    use super::handlers::{
        computer_cancel, computer_chat, computer_container_status, computer_permission_resolve,
        computer_progress, computer_status, computer_stop, computer_vnc_status, devcomputer_chat,
        devcomputer_handlers, pod_count, rcoder_progress,
    };
    use shared_types::http_handlers;

    // 创建 LocalAgentHttpService 实例
    let local_agent_service = state.create_local_agent_service();

    // Computer Agent 路由
    let computer_routes = Router::new()
        .route("/computer/chat", post(computer_chat::handle_computer_chat))
        .route(
            "/computer/agent/stop",
            post(computer_stop::handle_computer_stop),
        )
        .route(
            "/computer/agent/status",
            post(computer_status::handle_computer_status),
        )
        .route(
            "/computer/agent/session/cancel",
            post(computer_cancel::handle_computer_cancel),
        )
        .route(
            "/computer/agent/permission/resolve",
            post(computer_permission_resolve::handle_computer_permission_resolve),
        )
        .route(
            "/computer/agent/container-status",
            get(computer_container_status::handle_computer_container_status),
        )
        .route(
            "/computer/agent/vnc-status",
            get(computer_vnc_status::handle_computer_vnc_status),
        )
        .route(
            "/computer/progress/{session_id}",
            get(computer_progress::handle_computer_progress),
        )
        .route("/computer/pod/count", get(pod_count::handle_pod_count))
        .route(
            "/computer/notify-resolved",
            post(computer_permission_resolve::handle_computer_permission_resolve),
        )
        .with_state(state.clone());

    // DevComputer 调试路由 — 共享 /computer/* 容器和处理逻辑
    // chat 需要注入 auto_reload（devcomputer_chat.rs）；progress 需要独立的 #[utoipa::path]
    // 属性才能保住自己的 OpenAPI 条目（devcomputer_handlers.rs），流式逻辑仍无副本
    // 其余路由直接复用 computer_* handler
    let devcomputer_routes = Router::new()
        .route(
            "/devcomputer/chat",
            post(devcomputer_chat::handle_devcomputer_chat),
        )
        .route(
            "/devcomputer/agent/stop",
            post(computer_stop::handle_computer_stop),
        )
        .route(
            "/devcomputer/agent/status",
            post(computer_status::handle_computer_status),
        )
        .route(
            "/devcomputer/agent/session/cancel",
            post(computer_cancel::handle_computer_cancel),
        )
        .route(
            "/devcomputer/agent/permission/resolve",
            post(computer_permission_resolve::handle_computer_permission_resolve),
        )
        .route(
            "/devcomputer/progress/{session_id}",
            get(devcomputer_handlers::devcomputer_progress),
        )
        .route(
            "/devcomputer/notify-resolved",
            post(computer_permission_resolve::handle_computer_permission_resolve),
        )
        .with_state(state.clone());

    // RCoder Agent 路由（使用 LocalAgentHttpService）
    let rcoder_routes = Router::new()
        .route(
            "/chat",
            post(http_handlers::handle_chat::<LocalAgentHttpService>),
        )
        .route(
            "/agent/session/cancel",
            post(http_handlers::handle_cancel::<LocalAgentHttpService>),
        )
        .route(
            "/agent/stop",
            post(http_handlers::handle_stop::<LocalAgentHttpService>),
        )
        .route(
            "/agent/status/{project_id}",
            get(http_handlers::handle_status::<LocalAgentHttpService>),
        )
        .route(
            "/agent/progress/{session_id}",
            get(rcoder_progress::handle_rcoder_progress),
        )
        .with_state(local_agent_service);

    // 通用路由
    let api_routes = Router::new()
        .route("/health", get(health_check)) // liveness: 纯进程活, 恒 200
        .route("/ready", get(ready_check)) // readiness: gRPC 就绪才 200, 否则 503
        .with_state(state.clone());

    // P0-1: Agent 管理路由(仅在 agent_mgmt_http_state 被设置时启用)
    let agent_mgmt_routes = if let Some(am_state) = state.agent_mgmt_http_state.clone() {
        create_agent_mgmt_router(am_state)
    } else {
        Router::new()
    };

    // agent_runner 自身路由（chat/status 等 JSON 接口）受 AGENT_BODY_LIMIT_BYTES 约束。
    // 内嵌 file-server 的路由不进这层：上传上限由 file-server 配置的
    // request_body_max_bytes 决定，与 rcoder 主 pod 里的同组路由一致。
    let agent_routes = Router::new()
        .merge(computer_routes)
        .merge(devcomputer_routes)
        .merge(rcoder_routes)
        .merge(api_routes)
        .merge(agent_mgmt_routes)
        .merge(create_swagger_ui())
        .layer(RequestBodyLimitLayer::new(AGENT_BODY_LIMIT_BYTES));

    // 最外层 hotpath::axum! 剖析层（feature 关闭时原样返回 router）：
    // 按路由模板统计延迟/4xx/5xx，覆盖全部路由；须在所有 merge 之后包裹。
    hotpath::axum!(Router::new().merge(agent_routes).merge(file_server_routes))
}

/// liveness 检查端点（/health）：纯"进程活"立即 200，不检查 gRPC。
/// 供 K8s livenessProbe —— 进程活着就别重启; gRPC 是否就绪由 /ready (readinessProbe) 管。
/// 极快（~1ms, 无 TCP 探测）, cpu 饱和也扛得住 liveness timeout, 避免启动期误杀。
#[utoipa::path(
    get,
    path = "/health",
    responses(
        (status = 200, description = "进程存活（liveness）", body = shared_types::HttpResult<shared_types::HealthCheckResponse>)
    ),
    tag = "system"
)]
pub async fn health_check() -> Json<shared_types::HttpResult<shared_types::HealthCheckResponse>> {
    use crate::handler::health_handler::build_health_response;
    // liveness 只关心进程存活: 本端点能响应即证明 agent_runner 进程活着 → 200。
    // gRPC 就绪状态交由 /ready (readinessProbe) 负责, 这里不检查, 避免启动期 liveness 误杀。
    Json(build_health_response("agent-runner", true, true))
}

/// P0-1: 构建 agent_mgmt 子路由(导出供集成测试使用)
pub fn create_agent_mgmt_router(
    state: super::handlers::agent_mgmt_handler::AgentMgmtHttpState,
) -> Router {
    use super::handlers::agent_mgmt_handler::{
        check_agent, get_agent, install_agent, install_from_npm, install_from_url, list_agents,
        uninstall_agent,
    };
    Router::new()
        .route("/agent-mgmt/agents/list", post(list_agents))
        .route("/agent-mgmt/agents/get", post(get_agent))
        .route("/agent-mgmt/agents/check", post(check_agent))
        .route("/agent-mgmt/agents/install", post(install_agent))
        .route(
            "/agent-mgmt/agents/install-from-url",
            post(install_from_url),
        )
        .route(
            "/agent-mgmt/agents/install-from-npm",
            post(install_from_npm),
        )
        .route("/agent-mgmt/agents/uninstall", post(uninstall_agent))
        .with_state(state)
}

/// 创建 Swagger UI
fn create_swagger_ui() -> SwaggerUi {
    use super::handlers::{
        agent_mgmt_handler::{
            __path_check_agent, __path_get_agent, __path_install_from_npm, __path_install_from_url,
            __path_list_agents, __path_uninstall_agent,
        },
        computer_cancel::__path_handle_computer_cancel,
        computer_chat::__path_handle_computer_chat,
        computer_progress::__path_handle_computer_progress,
        computer_status::__path_handle_computer_status,
        computer_stop::__path_handle_computer_stop,
        devcomputer_chat::__path_handle_devcomputer_chat,
        devcomputer_handlers::__path_devcomputer_progress,
        pod_count::__path_handle_pod_count,
        rcoder_progress::__path_handle_rcoder_progress,
    };

    #[derive(OpenApi)]
    #[openapi(
        paths(
            // Computer Agent 端点
            handle_computer_chat,
            handle_computer_status,
            handle_computer_stop,
            handle_computer_cancel,
            handle_computer_progress,
            // DevComputer Agent 端点
            handle_devcomputer_chat,
            devcomputer_progress,
            // RCoder Agent 端点
            handle_rcoder_progress,
            // Pod 管理端点
            handle_pod_count,
            // 健康检查
            health_check,
            ready_check,
            // Agent Management 端点
            list_agents,
            get_agent,
            check_agent,
            install_from_url,
            install_from_npm,
            uninstall_agent,
        ),
        components(schemas(
            // Computer Agent 类型
            shared_types::ComputerChatRequest,
            shared_types::ChatResponse,
            shared_types::ComputerAgentStatusRequest,
            shared_types::ComputerAgentStatusResponse,
            shared_types::ComputerAgentStopRequest,
            shared_types::ComputerAgentStopResponse,
            shared_types::ComputerAgentCancelRequest,
            shared_types::ComputerAgentCancelResponse,
            // RCoder Agent 类型
            shared_types::RcoderChatRequest,
            shared_types::RcoderAgentCancelRequest,
            shared_types::RcoderAgentCancelResponse,
            shared_types::RcoderAgentStopRequest,
            shared_types::RcoderAgentStopResponse,
            shared_types::AgentStatusResponse,
            // 通用类型
            shared_types::HealthResponse,
            // Pod 管理类型
            shared_types::PodCountResponse,
            shared_types::PodCountByServiceType,
            // Agent Management 类型
            shared_types::RoutingParams,
            shared_types::ListAgentsRequest,
            shared_types::ListAgentsResponse,
            shared_types::GetAgentRequest,
            shared_types::CheckAgentRequest,
            shared_types::CheckAgentResponse,
            shared_types::AgentIdentity,
            shared_types::InstallFromUrlRequest,
            shared_types::InstallFromPackageManagerRequest,
            shared_types::InstallAgentResponse,
            shared_types::UninstallAgentRequest,
            shared_types::UninstallAgentResponse,
            shared_types::PlatformEntry,
            shared_types::AgentInfo,
            shared_types::AgentDetailInfo,
            shared_types::InstallType,
            shared_types::AgentInstallStatus,
            shared_types::InstallAction,
            shared_types::SystemInfo,
            shared_types::StaticCheckResult,
        )),
        tags(
            (name = "Computer Agent", description = "Computer Agent HTTP API"),
            (name = "DevComputer", description = "DevComputer 调试接口（与 /computer 共享容器，自动注入 auto_reload 配置）"),
            (name = "RCoder Agent", description = "RCoder Agent HTTP API"),
            (name = "pod", description = "Pod 容器管理接口"),
            (name = "system", description = "系统管理接口"),
            (name = "agent-mgmt", description = "Agent 二进制安装/卸载/检查接口，支持多平台 URL 安装和版本管理"),
        )
    )]
    struct ApiDoc;

    SwaggerUi::new("/api/docs").url("/api-docs/openapi.json", ApiDoc::openapi())
}

#[cfg(test)]
mod body_limit_tests;
