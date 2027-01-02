//! computer 域 per-agent RBD 转发拦截层（P1 接线）。
//!
//! 挂载于 file-server 路由前置（与 userapp `computer_intercept` 同层），
//! 决策序（任一不命中即 `next.run` 原样放行——flag 关闭时与现状逐字节一致）：
//!
//! ```text
//! flag 开? → 路径在透传清单? → 三级定位有目标? → 混住判据(PVC 存在)?
//!   → wake(幂等 ensure agent, ≤15s 预算; 再探活 ≤10s) → 全流式转发到容器的文件入口 http://{pod_ip}:60000
//! ```
//!
//! 转发目标是容器的 :60000（file-server-proxy 分流代理），不直连 :8086。由内嵌的 Rust
//! file-server 还是 TS nuwax-file-server 来服务，由容器里的代理按 `FILE_SERVER_PROXY_POLICY`
//! 决定，这一层不感知；就绪探测同样经代理问 `GET /health`，谁在服务就是谁就绪。
//!
//! 放行分支的语义：POST body 类路由无 header 时（Java 未集成的存量流量）
//! 落回 rcoder 本地共享卷直读——共享用户正确；RBD 用户的此类请求在 Java
//! 补 `x-user-id` header 前不被拦截（集成期已知的窗口，见 plan §5.1 协作时序）。
//!
//! 例外——沙箱文件管理族（`/api/sandbox-files/*`，TS 实现、Rust 未实现，主 pod 只
//! 转发）：没有可定位的用户即 400，不放行本地。它没有 userId/cId 会话参数，目标容器
//! 只能靠 `x-user-id` 定位；它在主 pod 的本地终点见 [`sandbox_files_local_routes`]。

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use shared_types::ServiceType;

use crate::app_state::AppState;
use crate::service::computer_container_manager::{
    ComputerContainerManager, ContainerCreateOptions,
};
use crate::service::computer_wake::WakeTouchThrottle as FileWakeTouchThrottle;
use crate::utils::paths::DataPlane;
use crate::utils::paths::{SharedUserDirProbe, probe_shared_user_dir};

use super::{TargetResolution, is_pass_through_path, resolve_target};

/// wake 预算（ensure 等到容器 Running）：单节点实测冷启动（STS 0→1 到文件可服务）5.0-9.5s，
/// 常态 5-6s；多节点预上线集群实测 Pod 创建→容器 Running 就要 9-10s（2026-11-30），故放宽到 15s。
/// 超预算返回 503+Retry-After；K8s 侧创建继续，下一请求幂等 ensure 走快路径。
const WAKE_BUDGET: Duration = Duration::from_secs(15);
/// Retry-After 建议值（秒）：覆盖冷启动尾延 + 调用方退避下限。
const RETRY_AFTER_SECS: &str = "10";
/// 快路径探活预算：稳态容器的文件入口必在线, 只兜 readiness 尾窗（亚秒级）。
const FAST_PATH_PROBE: Duration = Duration::from_millis(750);
/// wake 后探活预算：phase Running → 文件入口 /health 可答（即上游已监听）。单节点实测
/// ~200ms-2s；预上线集群上 start-up.sh 起桌面栈更慢，实测容器启动后 4.2s 才可答
/// （2026-11-30），3s 会卡在边缘，故放宽到 10s。
const WAKE_PROBE: Duration = Duration::from_secs(10);

/// 全新用户（无 PVC、共享目录不存在）首次唤醒的预算：这条 ensure 要走 fresh-init——
/// 建 PVC → STS → 调度 → 挂 RBD → 容器 Running → 文件入口就绪。生产实测冷启动
/// 10–25s（2027-01-01 夜间多次 "readiness observation finished in 10-23s"），会超过
/// 常规 WAKE_BUDGET(15s)；开户类调用（项目模板初始化）是一次性请求，可以等。
/// env `RCODER_COMPUTER_FORWARD_FIRST_WAKE_BUDGET_SECS`（缺省 90；非法/非正值回落
/// 缺省并 warn）。超预算仍按既有 503+Retry-After 降级。
static FIRST_WAKE_BUDGET: std::sync::LazyLock<Duration> = std::sync::LazyLock::new(|| {
    const ENV: &str = "RCODER_COMPUTER_FORWARD_FIRST_WAKE_BUDGET_SECS";
    const DEFAULT_SECS: u64 = 90;
    match std::env::var(ENV).ok().map(|v| v.trim().to_owned()) {
        None => Duration::from_secs(DEFAULT_SECS),
        Some(raw) => match raw.parse::<u64>() {
            Ok(secs) if secs > 0 => Duration::from_secs(secs),
            _ => {
                tracing::warn!(
                    value = %raw,
                    env = ENV,
                    default = DEFAULT_SECS,
                    "[COMPUTER_FORWARD] invalid first wake budget, using default"
                );
                Duration::from_secs(DEFAULT_SECS)
            }
        },
    }
});

/// agent 容器的文件入口：file-server-proxy 监听的 60000。Rust 与 TS 谁来服务由容器内的
/// 代理按策略决定，转发层只认这个入口。
fn file_entry_addr(ip: &str) -> String {
    format!("{}:{}", ip, shared_types::AGENT_FILE_SERVER_PORT)
}

/// 拦截决策（纯逻辑, 供单测）：四道闸门全开才转发。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterceptDecision {
    /// 原样放行到 rcoder 本地 file-server（共享卷直读）。
    PassThrough,
    /// 转发到目标 agent 容器内嵌 file-server。
    Forward,
}

fn decide(
    flag_on: bool,
    path_in_table: bool,
    target_present: bool,
    is_rbd_user: bool,
) -> InterceptDecision {
    if flag_on && path_in_table && target_present && is_rbd_user {
        InterceptDecision::Forward
    } else {
        InterceptDecision::PassThrough
    }
}

/// 无定位来源时必须拒绝、不能放行本地的请求：沙箱文件管理族。
///
/// 它没有 userId/cId 会话参数，主 pod 也不在本地服务它（Rust file-server 未实现，卷在
/// 用户容器里）——放行只会从本地终点拿一个看不出缺什么的 404。其余路径的放行语义不变
/// （共享用户本地直读）；Git JSON 写的拒绝在调用处另有写门禁含义，不归这里。
fn rejects_unlocatable(path: &str) -> bool {
    shared_types::file_entry_policy::is_sandbox_files_path(path)
}

/// 沙箱文件管理族的本地终点：主 pod 不服务它，只在本拦截层里转发。
async fn not_served_on_this_instance() -> Response {
    file_server::error::AppError::Resource(
        "sandbox file manager is served in the user's agent container, not on this instance"
            .to_string(),
    )
    .into_response()
}

/// 沙箱文件管理族在主 pod 的本地终点路由。
///
/// 主路由里必须有一条真实路由，请求才会进入 [`computer_rbd_intercept`]（axum 的层不
/// 覆盖未注册的路径）。没被转发的请求——未开 per-agent RBD、Docker 形态、共享卷用户
/// ——由这里以 file-server 的标准错误信封回答"本实例不服务"。路径前缀的单一事实源是
/// [`shared_types::file_entry_policy::SANDBOX_FILES_PATH_PREFIX`]。
pub fn sandbox_files_local_routes() -> Router {
    Router::new().route(
        &format!(
            "{}/{{*rest}}",
            shared_types::file_entry_policy::SANDBOX_FILES_PATH_PREFIX
        ),
        any(not_served_on_this_instance),
    )
}

/// 沙箱文件管理族在主实例转发时用来验证 agent 容器内 TS 实际接流能力的探针
/// （`/health` 只能证明被路由策略选中的普通服务可达；该端点只在 TS 支持沙箱
/// 文件管理时返回 2xx）。
const SANDBOX_FILES_CAPABILITY_PROBE_PATH: &str = "/api/sandbox-files/config";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SandboxFilesReadiness {
    /// TS 沙箱文件管理能力已就绪（探针 2xx）。
    Ready,
    /// 上游可达但没有这个端点（404/405：TS 版本过旧，或被策略送进了没有该族的
    /// Rust）。其余 4xx（400/401/403 等）说明该路径上有处理器应答——能力在，
    /// 不按“不支持”处理。
    Unsupported,
    /// 上游暂不可达/5xx（启动中或瞬时故障），预算内重试。
    NotReady,
}

/// 主实例侧定位并验证过的目标 agent 容器。
struct SandboxAgentTarget {
    user_id: String,
    addr: String,
    container_id: String,
    workload_uid: Option<String>,
    migration_state: shared_types::WorkspaceMigrationState,
}

/// 沙箱文件管理族没有可定位的用户时返回的错误（与旧终端 404 区分：请求本身不完整）。
fn sandbox_files_missing_user() -> Response {
    (
        axum::http::StatusCode::BAD_REQUEST,
        "sandbox file requests require a locatable user (x-user-id header)",
    )
        .into_response()
}

/// 解析并校验文件服务请求携带的容器规格 header。
///
/// 解析（格式）在 `shared_types`，范围校验与 `/pod/ensure` 共用
/// [`crate::service::resource_limits::validate_resource_limits`]；任一失败 fail-fast
/// 400，不进入快路径/唤醒，避免静默回落配置建成错误规格的容器。
#[allow(clippy::result_large_err)]
fn parse_and_validate_resource_limit_headers(
    req: &Request,
) -> Result<Option<shared_types::ServiceResourceLimits>, Response> {
    let parsed = req
        .extensions()
        .get::<crate::service::resource_limits::ResourceLimitHeaders>()
        .cloned()
        .unwrap_or_else(|| {
            crate::service::resource_limits::ResourceLimitHeaders::parse(req.headers())
        });
    parsed
        .merged_with(None)
        .map_err(|message| invalid_resource_limit_headers(&message))
}

fn invalid_resource_limit_headers(message: &str) -> Response {
    tracing::warn!(
        message,
        "[COMPUTER_FORWARD] invalid resource limit header, rejecting"
    );
    (
        axum::http::StatusCode::BAD_REQUEST,
        format!("invalid resource limit header: {message}"),
    )
        .into_response()
}

/// TS 沙箱文件能力缺失/过旧时返回明确的上游错误（不是笼统的 503 “启动中”）。
fn sandbox_files_unsupported_upstream() -> Response {
    Response::builder()
        .status(axum::http::StatusCode::BAD_GATEWAY)
        .header("Content-Type", "application/json")
        .body(Body::from(
            "{\"success\":false,\"code\":\"ERR_BACKEND_ERROR\",\"message\":\"agent container does not provide sandbox file service (TS missing or too old)\"}",
        ))
        .unwrap_or_else(|_| axum::http::StatusCode::BAD_GATEWAY.into_response())
}

fn retryable_agent_changed() -> Response {
    service_unavailable("agent container changed before dispatch, retry shortly")
}

/// 观察到的容器身份是否仍是同一个、且属于该用户的用户级 Computer agent。
///
/// `pod_id` 容器挂的是共享容器视图而非用户根（`/home/user` 下没有用户根挂载），
/// 沙箱文件族不能投递到那里。
fn sandbox_workload_matches(
    user_id: &str,
    observed: &container_runtime_api::RuntimeContainerInfo,
    container_id: &str,
    workload_uid: Option<&str>,
    container_ip: &str,
) -> bool {
    observed.status == container_runtime_api::ContainerRuntimeStatus::Running
        && observed.container_id == container_id
        && observed.container_ip == container_ip
        && observed.workload_uid.as_deref() == workload_uid
        && observed.service_type.is_none_or(|service_type| {
            service_type.same_container_family(ServiceType::ComputerAgentRunner)
        })
        && observed
            .user_id
            .as_deref()
            .is_none_or(|owner| owner == user_id)
        && observed.pod_id.is_none()
}

/// 已运行/唤醒得到的 agent 信息 → 经未缓存观察复核实际工作负载身份与当前卷状态。
///
/// 返回 `Ok(None)` 表示观察到的已不是同一个运行中工作负载（刚换代/消失），调用方
/// 按可重试错误或慢路径唤醒处理；运行时读失败按 503 fail-closed（不能把旧容器
/// 地址当成目标用户的卷）。
#[allow(clippy::result_large_err)]
async fn verified_sandbox_target(
    state: &AppState,
    user_id: &str,
    info: &shared_types::ContainerBasicInfo,
) -> Result<Option<SandboxAgentTarget>, Response> {
    let observed = state
        .runtime()
        .find_container_for_ensure(user_id, &ServiceType::ComputerAgentRunner)
        .await
        .map_err(|error| {
            tracing::warn!(
                user_id,
                %error,
                "[COMPUTER_FORWARD] sandbox target observation failed, 503"
            );
            service_unavailable("agent container unavailable, retry shortly")
        })?;
    let Some(observed) = observed else {
        return Ok(None);
    };
    if !sandbox_workload_matches(
        user_id,
        &observed,
        &info.container_id,
        info.workload_uid.as_deref(),
        &info.container_ip,
    ) {
        return Ok(None);
    }
    // 卷状态在派发期间必须可确认（fail-closed，和原有 RBD 拦截一致）：共享卷用户
    // 与已迁移独占卷用户都允许转发，但运行时读失败不能靠旧信息猜测挂载归属。
    let migration_state = state
        .runtime()
        .workspace_migration_state(user_id, &ServiceType::ComputerAgentRunner)
        .await
        .map_err(|error| {
            tracing::warn!(
                user_id,
                %error,
                "[COMPUTER_FORWARD] sandbox workspace state check failed, 503 fail-closed"
            );
            service_unavailable("workspace state temporarily unavailable")
        })?;
    let Some(ip) = info
        .container_ip
        .split(':')
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    Ok(Some(SandboxAgentTarget {
        user_id: user_id.to_string(),
        addr: file_entry_addr(ip),
        container_id: info.container_id.clone(),
        workload_uid: info.workload_uid.clone(),
        migration_state,
    }))
}

/// 慢路径：唤醒/复用 agent 并立即复核实际工作负载身份。不持有写准入（fresh-init
/// 需要先关写门禁并排空在途写，见 `k8s_agent_create`；这里尚未登记本次写）。
#[allow(clippy::result_large_err)]
async fn wake_and_verify_sandbox_agent(
    state: &AppState,
    user_id: &str,
    api_limits: Option<shared_types::ServiceResourceLimits>,
) -> Result<SandboxAgentTarget, Response> {
    let info = ensure_woken_agent(state, user_id, api_limits).await?;
    verified_sandbox_target(state, user_id, &info)
        .await?
        .ok_or_else(retryable_agent_changed)
}

/// 沙箱文件请求的写准入。仅在目标已定位/唤醒且卷决策完成后调用（不得在 ensure
/// 之前持有，否则 fresh-init 排空会等请求自身）。门禁中返回可重试 503。
#[allow(clippy::result_large_err)]
fn admit_sandbox_write(
    user_id: &str,
) -> Result<Option<super::migration_gate::WriteAdmissionGuard>, Response> {
    match super::migration_gate::admit_write(user_id) {
        super::migration_gate::WriteAdmission::Admitted(guard) => Ok(Some(guard)),
        super::migration_gate::WriteAdmission::Gated => {
            tracing::info!(
                user_id,
                "[COMPUTER_FORWARD] sandbox write gated during migration, 503"
            );
            Err(service_unavailable(
                "workspace migration in progress, retry shortly",
            ))
        }
    }
}

/// 取得写准入后再次复核目标仍指向同一物理工作负载且卷状态未变化。迁移一旦开始
/// 会持有写门禁直到排空，因此这里挡住的是准入前已发生、尚未被门禁覆盖的换代。
#[allow(clippy::result_large_err)]
async fn verify_sandbox_target_after_admission(
    state: &AppState,
    target: &SandboxAgentTarget,
) -> Result<(), Response> {
    let observed = state
        .runtime()
        .find_container_for_ensure(&target.user_id, &ServiceType::ComputerAgentRunner)
        .await
        .map_err(|error| {
            tracing::warn!(
                user_id = %target.user_id,
                %error,
                "[COMPUTER_FORWARD] sandbox re-check observation failed, 503"
            );
            service_unavailable("agent container unavailable, retry shortly")
        })?;
    let Some(observed) = observed else {
        return Err(retryable_agent_changed());
    };
    let ip = target
        .addr
        .split(':')
        .next()
        .map(str::trim)
        .unwrap_or_default();
    if !sandbox_workload_matches(
        &target.user_id,
        &observed,
        &target.container_id,
        target.workload_uid.as_deref(),
        ip,
    ) {
        return Err(retryable_agent_changed());
    }
    let migration_state = state
        .runtime()
        .workspace_migration_state(&target.user_id, &ServiceType::ComputerAgentRunner)
        .await
        .map_err(|error| {
            tracing::warn!(
                user_id = %target.user_id,
                %error,
                "[COMPUTER_FORWARD] sandbox re-check workspace state failed, 503"
            );
            service_unavailable("workspace state temporarily unavailable")
        })?;
    if migration_state != target.migration_state {
        return Err(retryable_agent_changed());
    }
    Ok(())
}

/// 探活 agent 容器的 TS 沙箱文件能力（经 60000 代理问 `GET /api/sandbox-files/config`）。
///
/// 普通 `/health` 只能证明该策略选中的普通入口可达；`/api/sandbox-files/config` 在
/// nuwax-file-server（1.6.8）中无参数、无鉴权且固定返回 200，能验证实际接流的 TS
/// 能力。端点不存在（404/405）判不支持；连接失败与 5xx 在预算内重试。
async fn wait_sandbox_files_ready(addr: &str, budget: Duration) -> SandboxFilesReadiness {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return SandboxFilesReadiness::NotReady;
        }
        let response = crate::http_client::probe_client()
            .get(format!(
                "http://{addr}{SANDBOX_FILES_CAPABILITY_PROBE_PATH}"
            ))
            .timeout(remaining)
            .send()
            .await;
        match response {
            Ok(response) if response.status().is_server_error() => {}
            Ok(response) => {
                // 只有“端点不存在”（404/405：TS 版本过旧，或被策略送进了没有该族的
                // Rust）才证明上游没有这组接口。其余非 5xx——2xx，以及 400/401/403
                // 这类来自该路径上处理器的应答——都说明能力在：真实请求带着自己的
                // 参数与请求头由上游如实回答，不按“不支持”拒绝。
                return if matches!(
                    response.status(),
                    axum::http::StatusCode::NOT_FOUND | axum::http::StatusCode::METHOD_NOT_ALLOWED
                ) {
                    SandboxFilesReadiness::Unsupported
                } else {
                    SandboxFilesReadiness::Ready
                };
            }
            // 连接失败/超时：启动中或瞬时故障，预算内重试。
            Err(_) => {}
        }
        if tokio::time::Instant::now() >= deadline {
            return SandboxFilesReadiness::NotReady;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// 沙箱文件族目标就绪：先走已运行快路径（并复核身份）；探活失败或未运行则走唤醒
/// 慢路径。无论共享卷还是独占卷，目标都是该用户自己的用户级 agent 容器（容器内
/// `/home/user` 挂的就是该用户根，TS 从这里解析）。
#[allow(clippy::result_large_err)]
async fn ready_sandbox_agent(
    state: &AppState,
    user_id: &str,
    api_limits: Option<shared_types::ServiceResourceLimits>,
) -> Result<SandboxAgentTarget, Response> {
    if let Some(info) = running_agent_info(state, user_id).await
        && let Some(target) = verified_sandbox_target(state, user_id, &info).await?
    {
        match wait_sandbox_files_ready(&target.addr, FAST_PATH_PROBE).await {
            SandboxFilesReadiness::Ready => {
                ensure_running_agent_registered(state, user_id, &info).await?;
                return Ok(target);
            }
            SandboxFilesReadiness::Unsupported => {
                return Err(sandbox_files_unsupported_upstream());
            }
            SandboxFilesReadiness::NotReady => {}
        }
    }
    let target = wake_and_verify_sandbox_agent(state, user_id, api_limits).await?;
    match wait_sandbox_files_ready(&target.addr, WAKE_PROBE).await {
        SandboxFilesReadiness::Ready => Ok(target),
        SandboxFilesReadiness::Unsupported => Err(sandbox_files_unsupported_upstream()),
        SandboxFilesReadiness::NotReady => Err(service_unavailable(
            "agent container is starting, retry shortly",
        )),
    }
}

/// 主实例的沙箱文件管理族转发（RBD-only 拦截之外独立入口：共享卷、已迁移独占卷、
/// PVC-only、RBD 关闭的用户都要按用户定位到自己的 agent 容器）。不回落主实例本地
/// TS/共享目录，不把用户根猜成主实例路径。
async fn handle_sandbox_files_request(state: Arc<AppState>, req: Request) -> Response {
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let header_snapshot = req
        .headers()
        .get(shared_types::USER_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let (user_id, source) =
        match resolve_target(header_snapshot.as_deref(), req.uri().query(), &path) {
            TargetResolution::Found(target) => (target.user_id, target.source),
            TargetResolution::Absent => return sandbox_files_missing_user(),
            TargetResolution::Invalid => {
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    "invalid user identifier",
                )
                    .into_response();
            }
        };
    let api_limits = match parse_and_validate_resource_limit_headers(&req) {
        Ok(limits) => limits,
        Err(response) => return response,
    };
    let target = match ready_sandbox_agent(&state, &user_id, api_limits).await {
        Ok(target) => target,
        Err(response) => return response,
    };
    let write_admission = if super::migration_gate::is_write_method(&method) {
        match admit_sandbox_write(&user_id) {
            Ok(guard) => guard,
            Err(response) => return response,
        }
    } else {
        None
    };
    if write_admission.is_some()
        && let Err(response) = verify_sandbox_target_after_admission(&state, &target).await
    {
        return response;
    }
    tracing::info!(
        user_id,
        source = ?source,
        "[COMPUTER_FORWARD] sandbox {} -> agent container",
        req.uri().path()
    );
    let response = stream_to_addr(&target.addr, req).await;
    touch_woken_agent_after_forward(
        &state,
        &user_id,
        &target.container_id,
        target.workload_uid.as_deref(),
        &response,
    );
    finish_with_guard(response, write_admission)
}

/// computer 用户请求的数据面归属（[`decide_data_plane`]）所需的运行时输入。
///
/// 标识符非法 → 400。**先读迁移状态**：已迁移用户（绝大多数请求）直接归 per-agent
/// 卷，不触碰共享卷——目录探测是 CephFS 上的 IO，慢 OSD 会拖住它（codex 复核 P2）。
/// 未迁移用户才探测共享目录，并交给 [`resolve_data_plane_with`] 决策（写请求带
/// `is_write`：放行共享卷前核对新鲜的 PVC 迁移状态）。
#[allow(clippy::result_large_err)]
async fn resolve_data_plane(
    state: &AppState,
    user_id: &str,
    per_agent_rbd_enabled: bool,
    is_write: bool,
) -> Result<DataPlane, Response> {
    if let Err(error) = crate::utils::paths::validate_identifier(user_id, "user_id") {
        tracing::warn!(
            user_id,
            %error,
            "[COMPUTER_FORWARD] invalid user identifier, rejecting"
        );
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            "invalid user identifier",
        )
            .into_response());
    }
    if matches!(
        state
            .runtime()
            .workspace_migration_state(user_id, &ServiceType::ComputerAgentRunner)
            .await,
        Ok(shared_types::WorkspaceMigrationState::Migrated)
    ) {
        return Ok(DataPlane::PerAgent {
            fresh_init_pending: false,
        });
    }
    // 共享目录探测与 ensure 的 fresh-init 判定是同一实现（env `COMPUTER_WORKSPACE_DIR`
    // 为根，带超时；未设/共享根不可读/超时 → ProbeFailed，不会把任何人判成新用户）。
    let shared_dir = probe_shared_user_dir(user_id).await;
    resolve_data_plane_with(state, user_id, per_agent_rbd_enabled, shared_dir, is_write).await
}

/// [`resolve_data_plane`] 的决策主体：共享目录探测结果由调用方传入（探测是 IO，
/// 单测直接给定三态；中间件经 [`resolve_data_plane`] 取真实探测）。
///
/// 已迁移用户直接归 per-agent 卷，不读 PVC 与目录（与改造前一致）。未迁移用户读取
/// PVC 存在性（判据缓存，30s TTL），并在两种情形下改用 **PVC 新鲜读数**
/// （`workspace_pvc_fresh_state`，codex 复核 P1，2026-01-02）：
/// - **写请求**：结论可能落到共享卷，而判据缓存是进程内的——另一副本刚完成
///   cutover / 首建 / 回滚时，本副本的缓存仍说"未迁移"，此时"有卷 + 探测失败 →
///   保守共享"就不再是保守，而是把已迁移用户的写放行到旧共享卷（放行标记还会让
///   file-server 跳过目录检查，在共享卷建出用户目录）。新鲜读数说已迁移 → 转发。
/// - **有卷且共享目录不存在或探测不可信**：只有这时才需要卷来历区分"首建中断"
///   （去向只能是 RBD，探测不可信时不得猜共享）与"应留共享"的 phase-a / 回滚卷。
///
/// 其它组合不读，避免给 phase-a 用户的每个读请求加一次 API 读。
///
/// 读取失败按"输入不可得"交给 [`decide_data_plane`]：结论不随该输入变化时照常决策，
/// 否则 503（fail-closed）——猜测会把 RBD 用户的请求落到旧共享卷（读旧数据 + 写丢失）。
#[allow(clippy::result_large_err)]
async fn resolve_data_plane_with(
    state: &AppState,
    user_id: &str,
    per_agent_rbd_enabled: bool,
    shared_dir: SharedUserDirProbe,
    is_write: bool,
) -> Result<DataPlane, Response> {
    use crate::utils::paths::decide_data_plane;
    let migration_state = match state
        .runtime()
        .workspace_migration_state(user_id, &ServiceType::ComputerAgentRunner)
        .await
    {
        Ok(state) => Some(state),
        Err(error) => {
            // fail-closed(终审修正): Migrated 用户遇 API 抖动时静默放行落
            // 共享卷 = 读旧数据 + 写丢失(与 Invalid→400 同理由)——改 503,
            // 调用方重试吸收。
            tracing::warn!(
                user_id,
                %error,
                "[COMPUTER_FORWARD] migration state check failed, 503 fail-closed"
            );
            return Err(service_unavailable(
                "workspace state temporarily unavailable",
            ));
        }
    };
    // 已迁移用户的结论与卷/目录/来历无关（判据表对 Migrated 不读这些输入）。
    if matches!(
        migration_state,
        Some(shared_types::WorkspaceMigrationState::Migrated)
    ) {
        return Ok(DataPlane::PerAgent {
            fresh_init_pending: false,
        });
    }
    let pvc_exists = match state
        .runtime()
        .workspace_pvc_exists(user_id, &ServiceType::ComputerAgentRunner)
        .await
    {
        Ok(exists) => Some(exists),
        Err(error) => {
            tracing::warn!(
                user_id,
                %error,
                "[COMPUTER_FORWARD] workspace PVC check failed (treated as unknown)"
            );
            None
        }
    };
    let needs_fresh = is_write
        || (pvc_exists == Some(true)
            && matches!(
                shared_dir,
                SharedUserDirProbe::Absent | SharedUserDirProbe::ProbeFailed
            ));
    let (pvc_exists, volume_origin) = if needs_fresh {
        match read_fresh_pvc_state(state, user_id).await {
            Ok(Some(shared_types::legacy_workspace::WorkspacePvcState {
                migration_state: shared_types::WorkspaceMigrationState::Migrated,
                ..
            })) => {
                // 判据缓存滞后于另一副本：以新鲜读数为准。
                return Ok(DataPlane::PerAgent {
                    fresh_init_pending: false,
                });
            }
            Ok(Some(fresh)) => (Some(true), Some(fresh.origin)),
            Ok(None) => (Some(false), None),
            Err(response) => return Err(response),
        }
    } else {
        (pvc_exists, None)
    };
    let data_plane = decide_data_plane(
        per_agent_rbd_enabled,
        migration_state,
        pvc_exists,
        volume_origin,
        shared_dir,
    );
    if matches!(data_plane, DataPlane::Unknown) {
        // fail-closed：输入不可得且结论随取值变化（见 decide_data_plane）。
        tracing::warn!(
            user_id,
            ?shared_dir,
            pvc = ?pvc_exists,
            "[COMPUTER_FORWARD] data plane undetermined, 503 fail-closed"
        );
        return Err(service_unavailable(
            "workspace state temporarily unavailable",
        ));
    }
    Ok(data_plane)
}

/// per-agent PVC 的新鲜读数（不经判据缓存）；读取失败 → 503。
#[allow(clippy::result_large_err)]
async fn read_fresh_pvc_state(
    state: &AppState,
    user_id: &str,
) -> Result<Option<shared_types::legacy_workspace::WorkspacePvcState>, Response> {
    state
        .runtime()
        .workspace_pvc_fresh_state(user_id, &ServiceType::ComputerAgentRunner)
        .await
        .map_err(|error| {
            tracing::warn!(
                user_id,
                %error,
                "[COMPUTER_FORWARD] fresh workspace PVC state check failed, 503 fail-closed"
            );
            service_unavailable("workspace state temporarily unavailable")
        })
}

/// computer 域 RBD 转发拦截（axum middleware）。
///
/// 沙箱文件管理的 12 个登记端点在 RBD/K8s 闸门之前独立处理：它们始终经用户自己的
/// agent 容器内 TS 服务，不受 RBD 开关或普通 Computer/Git 的迁移判据影响。其余路径
/// 保持原有 RBD 行为。
pub async fn computer_rbd_intercept(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    // userapp 标记请求让行（userapp 转发层优先——同用户可能同时存在 computer
    // agent 与 userapp 容器, PVC 名前缀不同但判据链不该被交叉触发）。
    // 这段判定先于 RBD 闸门，保证 RBD 关闭时行为也不变。
    if req
        .headers()
        .get(shared_types::SERVICE_TYPE_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(shared_types::is_userapp_service_type_value)
    {
        return next.run(req).await;
    }
    let path = req.uri().path().to_string();
    if shared_types::file_entry_policy::is_registered_sandbox_files_route(req.method(), &path) {
        return handle_sandbox_files_request(state, req).await;
    }
    if !shared_types::per_agent_rbd_enabled() {
        return next.run(req).await;
    }
    // Docker Compose 形态硬短路: RBD 判据层在非 K8s runtime 下无意义
    // (trait 默认 state=NotMigrated 恒放行是行为兜底, 这里是显式防线——
    // 即便 env 误设也不会让后续闸门逻辑在 Docker 形态下有任何行为面)。
    // 双判定: cfg! 编译期(Docker 构建恒真零开销) + RuntimeType 运行时
    // (CONTAINER_RUNTIME=docker)——k8s 镜像混装 docker runtime 也挡死。
    if !shared_types::is_kubernetes_runtime()
        || !docker_manager::runtime_selection::RuntimeType::from_env().is_kubernetes()
    {
        return next.run(req).await;
    }
    if !is_pass_through_path(&path) {
        return next.run(req).await;
    }
    // 定位优先级（复审第四轮 P1 重排）：已有定位来源（header/query/静态
    // 路径）的请求不做任何 body 缓冲；无定位的 Git JSON **写**才需要从
    // body 提取 userId——Git handler 允许 JSON 携带 userId/cId，不提取会让
    // 已迁移用户的 Git 写绕过转发与写门禁直达旧共享卷。
    // 体积分级：缓冲上限 2MB（对齐平台常规请求体量级）；超限且仍无定位的
    // Git 写明确 400（codex：可控错误优于静默写共享卷——Java 侧补
    // x-user-id header 后任意体积恢复，不破坏大请求契约）。
    let mut req = req;
    let is_write = super::migration_gate::is_write_method(req.method());
    let is_git_json_write = is_write
        && path.starts_with("/api/git/")
        && req
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().contains("application/json"));
    let header_snapshot = req
        .headers()
        .get(shared_types::USER_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let mut resolved = resolve_target(header_snapshot.as_deref(), req.uri().query(), &path);
    if matches!(resolved, TargetResolution::Absent) && is_git_json_write {
        match extract_git_json_user(req).await {
            Ok((parts, body, locator)) => {
                // 工作区类型分流（复审第五轮 P1）：pageApp/userApp 按 projectId
                // 定位（非本转发层职责）——不注入 userId 直接放行；仅
                // computer 域（normalProject/taskAgent/缺省）要求可定位 userId。
                if matches!(locator, GitJsonLocator::NonComputer) {
                    return next.run(Request::from_parts(parts, body)).await;
                }
                req = Request::from_parts(parts, body);
                let header = req
                    .headers()
                    .get(shared_types::USER_ID_HEADER)
                    .and_then(|v| v.to_str().ok());
                resolved = resolve_target(header, req.uri().query(), &path);
            }
            Err(response) => return response,
        }
    }
    let target = match resolved {
        TargetResolution::Found(target) => target,
        TargetResolution::Absent => {
            if is_git_json_write {
                // 无定位来源的 Git JSON 写（含 >2MB 未缓冲）：拒绝——放行会
                // 让已迁移用户写旧共享卷且不经过写门禁。
                tracing::warn!(
                    path,
                    "[COMPUTER_FORWARD] unlocatable git json write, rejecting (send x-user-id header)"
                );
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    "git write requires locatable user (x-user-id header or userId in body <=2MB)",
                )
                    .into_response();
            }
            if rejects_unlocatable(&path) {
                // 沙箱文件管理族没有会话参数，主 pod 也不在本地服务它：定位不到目标
                // 容器就无处可去。放行只会从本地终点拿一个看不出缺什么的 404。
                tracing::warn!(
                    path,
                    "[COMPUTER_FORWARD] unlocatable sandbox file request, rejecting (send x-user-id header)"
                );
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    "sandbox file requests require a locatable user (x-user-id header)",
                )
                    .into_response();
            }
            return next.run(req).await;
        }
        TargetResolution::Invalid => {
            // 有定位来源但值非法: 显式 400——静默放行会让 RBD 用户请求落
            // 本地共享卷读到空数据(看似成功的错误响应)
            tracing::warn!(
                path,
                "[COMPUTER_FORWARD] invalid user identifier in request, rejecting"
            );
            return (
                axum::http::StatusCode::BAD_REQUEST,
                "invalid user identifier",
            )
                .into_response();
        }
    };
    // ① 写准入先于一切判据读取（原序；codex 复核 P1）：检查与计数在 migration_gate
    // 的同一把短锁内完成，与编排的 begin 互斥——此后任何 cutover / fresh-init 的
    // 排空都会等本请求归零，本请求也不会拿着"切换前读到"的旧判定跨过整个 cutover
    // 去写共享卷。
    let write_admission = if is_write {
        match super::migration_gate::admit_write(&target.user_id) {
            super::migration_gate::WriteAdmission::Admitted(guard) => Some(guard),
            super::migration_gate::WriteAdmission::Gated => {
                tracing::info!(
                    user_id = %target.user_id,
                    "[COMPUTER_FORWARD] write gated during migration, 503"
                );
                return service_unavailable("workspace migration in progress, retry shortly");
            }
        }
    } else {
        None
    };
    // ② 数据面归属（持凭据决策；终审 F1 + 第四轮 P1 原子化）。开关开启时，尚无
    // PVC 且共享目录不存在的全新用户也归 per-agent 卷——本次请求转发前由唤醒
    // ensure 完成 fresh-init，模板/项目内容随请求写进 RBD 卷，共享目录不会被创建。
    // 此前只认 Migrated，新用户的 init-project-template 被放行到本地 file-server，
    // `create_dir_all` 把用户固定在了共享卷。判据不可得且结论有分歧 → 503；
    // 写请求放行共享卷前核对新鲜的 PVC 迁移状态（判据缓存可能滞后于另一副本）。
    let data_plane = match resolve_data_plane(
        &state,
        &target.user_id,
        shared_types::per_agent_rbd_enabled(),
        is_write,
    )
    .await
    {
        Ok(plane) => plane,
        Err(response) => return response,
    };
    let fresh_init_pending = matches!(
        data_plane,
        DataPlane::PerAgent {
            fresh_init_pending: true
        }
    );
    let is_per_agent = matches!(data_plane, DataPlane::PerAgent { .. });
    // 混住判据（扩：含应生于 RBD 的全新用户）。
    // 只有 PVC 存在(phase-a 预同步中/已切流未完成)不够——那期间用户仍在
    // 共享卷读写, 转发会把请求送进 RBD 旧副本(读到过时数据)。
    if decide(true, true, true, is_per_agent) == InterceptDecision::PassThrough {
        // 放行本地：凭据副本进 request extension——本地路径的 file-server handler
        // （git 同步写等 spawn_blocking 线程）持有至副作用结束；HTTP 取消不中止
        // 已启动的写（复审第五轮 P1）。响应流持有另一份（finish_with_guard）。
        if let Some(guard) = &write_admission {
            req.extensions_mut().insert(guard.clone());
        }
        // 标记"转发层已判定 **该用户** 的数据面在共享卷"（写请求的新鲜 PVC 状态已核对）：
        // file-server 的纵深防御据此放行（如回滚到共享卷、本就没有共享目录的用户），
        // 只拦未经转发层判定、或最终路径归属与被判定用户不一致的请求。
        let response = shared_types::data_plane_decision::scope_decided_shared(
            target.user_id.clone(),
            next.run(req),
        )
        .await;
        return finish_with_guard(response, write_admission);
    }
    if fresh_init_pending {
        tracing::info!(
            user_id = %target.user_id,
            path,
            "[COMPUTER_FORWARD] brand-new computer user -> per-agent volume (wake ensures fresh-init)"
        );
    }
    tracing::info!(
        user_id = %target.user_id,
        source = ?target.source,
        fresh_init_pending,
        "[COMPUTER_FORWARD] {} -> agent container",
        req.uri().path()
    );
    // 全新用户（真新用户 / 首建中断待续接）：等待 fresh-init 期间**不能持有**写凭据——
    // 唤醒 ensure 会关写门禁并排空该用户的在途写，自持凭据会让排空永远等不到归零
    // （自等待 10s 后放弃，每次重试都失败）。凭据在发送请求体之前、核验 agent 实际
    // 挂载之后重新取得（见 forward_to_agent / admit_after_fresh_init）。其它用户带着
    // 凭据进入快路径；落到慢路径时由 forward_to_agent 在唤醒前归还（同理）。
    let (plan, write_admission) = if fresh_init_pending {
        drop(write_admission);
        (
            WakePlan {
                wake_budget: *FIRST_WAKE_BUDGET,
                probe_budget: WAKE_PROBE,
                admission: BodyAdmission::ReacquireAfterWake { is_write },
            },
            None,
        )
    } else {
        (
            WakePlan {
                wake_budget: WAKE_BUDGET,
                probe_budget: WAKE_PROBE,
                admission: BodyAdmission::Held,
            },
            write_admission,
        )
    };
    forward_to_agent(&state, &target.user_id, req, plan, write_admission).await
}

/// 把在途写 guard 注入响应 body 流：流终结/放弃（客户端断开）时释放——
/// 流式正文的发送期写仍算在途，排空边界覆盖真实副作用结束（第四轮 P1）。
fn finish_with_guard(
    response: Response,
    guard: Option<super::migration_gate::WriteAdmissionGuard>,
) -> Response {
    let Some(guard) = guard else {
        return response;
    };
    let (parts, body) = response.into_parts();
    let stream = Body::into_data_stream(body);
    struct GuardedStream<S> {
        inner: S,
        _guard: Option<super::migration_gate::WriteAdmissionGuard>,
    }
    impl<S> futures::Stream for GuardedStream<S>
    where
        S: futures::Stream + Unpin,
    {
        type Item = S::Item;
        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            futures::Stream::poll_next(std::pin::Pin::new(&mut self.inner), cx)
        }
    }
    let guarded = GuardedStream {
        inner: stream,
        _guard: Some(guard),
    };
    Response::from_parts(parts, Body::from_stream(guarded))
}

/// 转发请求体的写准入来源（发送正文前取得，随响应流持有到正文发完）。
#[derive(Debug, Clone, Copy)]
enum BodyAdmission {
    /// 快路径（agent 在运行，不需要 ensure）：沿用读取任何判据**之前**取得的凭据
    /// （读请求为 `None`）。
    Held,
    /// 慢路径（需要唤醒）：唤醒前归还写凭据；唤醒后核对实际转发目标并重新取得写准入。
    ReacquireAfterWake { is_write: bool },
}

/// 发送请求体之前的准入（[`BodyAdmission`]）：快路径原样返回已持有的凭据；慢路径走
/// [`admit_after_fresh_init`]（调用方已在唤醒前归还凭据，`held` 必为 `None`）。
/// `target_ip` 是即将接收请求体的 agent 地址（Pod IP）。
#[allow(clippy::result_large_err)]
async fn acquire_body_admission(
    state: &AppState,
    user_id: &str,
    admission: BodyAdmission,
    held: Option<super::migration_gate::WriteAdmissionGuard>,
    target_ip: &str,
) -> Result<Option<super::migration_gate::WriteAdmissionGuard>, Response> {
    match admission {
        BodyAdmission::Held => Ok(held),
        BodyAdmission::ReacquireAfterWake { is_write } => {
            debug_assert!(held.is_none(), "全新用户在唤醒前已归还写凭据");
            admit_after_fresh_init(state, user_id, is_write, target_ip).await
        }
    }
}

/// 慢路径唤醒之后、发送请求体之前的准入（codex 复核 P1，两轮）：
///
/// 1. **先重新取得写准入**：自此这笔写重新处于编排 begin / drain 的保护之内；门禁已关 → 503。
/// 2. **再核对实际转发目标**（取得准入之后，二者之间不留空档）：地址 `target_ip` 对应的
///    agent Pod 必须把该用户的 per-agent PVC 挂为工作区卷（`pod_mounts_workspace_pvc`）。
///    ensure 选卷以它自己读到的状态为准，决策与唤醒之间状态可能变化（并发 phase-a /
///    回滚 / 其它写入者建出了共享目录），此时 agent 可能建在共享卷上；卷级查询
///    （VolumeAttachment）不够——迁移 Job 或旧 Pod 持有卷时共享卷 agent 也能通过。
///    任一不满足 → 503（归还凭据），不转发。
#[allow(clippy::result_large_err)]
async fn admit_after_fresh_init(
    state: &AppState,
    user_id: &str,
    is_write: bool,
    target_ip: &str,
) -> Result<Option<super::migration_gate::WriteAdmissionGuard>, Response> {
    let guard = if is_write {
        match super::migration_gate::admit_write(user_id) {
            super::migration_gate::WriteAdmission::Admitted(guard) => Some(guard),
            super::migration_gate::WriteAdmission::Gated => {
                tracing::info!(
                    user_id,
                    "[COMPUTER_FORWARD] write gated after the wake, 503"
                );
                return Err(service_unavailable(
                    "workspace migration in progress, retry shortly",
                ));
            }
        }
    } else {
        None
    };
    match state
        .runtime()
        .pod_mounts_workspace_pvc(target_ip, user_id, &ServiceType::ComputerAgentRunner)
        .await
    {
        Ok(true) => Ok(guard),
        Ok(false) => {
            tracing::warn!(
                user_id,
                target_ip,
                "[COMPUTER_FORWARD] the agent about to receive the request does not mount the \
                 per-agent volume after the wake, 503"
            );
            Err(service_unavailable(
                "agent container is not on its per-agent volume, retry shortly",
            ))
        }
        Err(error) => {
            tracing::warn!(
                user_id,
                target_ip,
                %error,
                "[COMPUTER_FORWARD] target pod mount check failed, 503 fail-closed"
            );
            Err(service_unavailable(
                "workspace state temporarily unavailable",
            ))
        }
    }
}

/// agent 地址里的 Pod IP（`container_ip` 可能带端口）——即将接收请求体的 Pod。
fn target_ip_of(info: &shared_types::ContainerBasicInfo) -> &str {
    info.container_ip
        .split(':')
        .next()
        .unwrap_or(info.container_ip.as_str())
        .trim()
}

/// 转发路径的预算与准入形态。
#[derive(Debug, Clone, Copy)]
struct WakePlan {
    /// 唤醒（幂等 ensure）的时间预算：常规 [`WAKE_BUDGET`]；全新用户的首次唤醒
    /// （ensure 内含 fresh-init：建 PVC、挂 RBD）用 [`FIRST_WAKE_BUDGET`]。
    wake_budget: Duration,
    /// ensure 返回后等文件入口可答的预算（生产 [`WAKE_PROBE`]；单测可缩短）。
    probe_budget: Duration,
    admission: BodyAdmission,
}

/// wake（幂等 ensure agent 容器, ≤`wake_budget`）+ 全流式转发到其文件入口 :60000。
/// 请求体发送前经 [`acquire_body_admission`]：快路径沿用决策前的凭据；慢路径在唤醒前
/// 归还凭据、唤醒后核对实际转发目标并重新取得。凭据随响应流持有到正文发完。
async fn forward_to_agent(
    state: &AppState,
    user_id: &str,
    req: Request,
    plan: WakePlan,
    held: Option<super::migration_gate::WriteAdmissionGuard>,
) -> Response {
    let WakePlan {
        wake_budget,
        probe_budget,
        admission,
    } = plan;
    let api_limits = match parse_and_validate_resource_limit_headers(&req) {
        Ok(limits) => limits,
        Err(response) => return response,
    };
    // ① 快路径: 容器 Running 且文件入口探活成功 → 直接转发（稳态分享请求
    // 毫秒级; 跳过 ensure——ensure 即使命中 pod_cache 也要走锁与状态比对）。
    // 探活兜 readiness 尾窗（phase Running ≠ 入口可答, 实测差 ~200ms）;
    // 失败自然落入慢路径 wake。
    if let Some(info) = running_agent_info(state, user_id).await
        && let Some(ip) = info
            .container_ip
            .split(':')
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let addr = file_entry_addr(ip);
        if let Some(ready_addr) = wait_file_server_ready(&addr, FAST_PATH_PROBE).await {
            // 已运行但没有任何登记（修复前遗留的无登记容器，或上次唤醒登记失败后
            // 重试直接命中快路径）：补写合成登记，否则它永远不进闲置回收。
            if let Err(response) = ensure_running_agent_registered(state, user_id, &info).await {
                return response;
            }
            let guard =
                match acquire_body_admission(state, user_id, admission, held, target_ip_of(&info))
                    .await
                {
                    Ok(guard) => guard,
                    Err(response) => return response,
                };
            let response = stream_to_addr(&ready_addr, req).await;
            touch_woken_agent_after_forward(
                state,
                user_id,
                &info.container_id,
                info.workload_uid.as_deref(),
                &response,
            );
            return finish_with_guard(response, guard);
        }
    }
    // ② 慢路径: wake（幂等 ensure + 补合成登记, ≤wake_budget）。
    // 唤醒前归还写凭据（codex 复核 P2，第三轮）：ensure 可能进入"未迁移"分支——关门并
    // 排空该用户的在途写（全新用户的首建、另一副本刚回滚而本副本缓存仍说已迁移）。
    // 自持凭据会让排空自等待 10s 后放弃并 503。唤醒后统一核对实际转发目标并重新取得。
    let (admission, held) = if matches!(admission, BodyAdmission::Held) {
        let is_write = held.is_some();
        drop(held);
        (BodyAdmission::ReacquireAfterWake { is_write }, None)
    } else {
        (admission, held)
    };
    let info = match ensure_woken_agent_with_budget(state, user_id, api_limits, wake_budget).await {
        Ok(info) => info,
        Err(response) => return response,
    };
    let Some(ip) = info
        .container_ip
        .split(':')
        .next()
        .filter(|s| !s.is_empty())
    else {
        return service_unavailable("agent container address not ready");
    };
    let addr = file_entry_addr(ip);
    // ensure 等的是 phase Running; 入口可答晚 ~200ms-2s（readinessProbe
    // period=1s），预上线集群上实测晚 4.2s。预算内探活, 探不到按 503 降级（预览页重试吸收）。
    match wait_file_server_ready(&addr, probe_budget).await {
        Some(ready_addr) => {
            let guard =
                match acquire_body_admission(state, user_id, admission, held, target_ip_of(&info))
                    .await
                {
                    Ok(guard) => guard,
                    Err(response) => return response,
                };
            let response = stream_to_addr(&ready_addr, req).await;
            touch_woken_agent_after_forward(
                state,
                user_id,
                &info.container_id,
                info.workload_uid.as_deref(),
                &response,
            );
            finish_with_guard(response, guard)
        }
        None => service_unavailable("agent container is starting, retry shortly"),
    }
}

/// 唤醒路径统一解析最终限额：请求 header 规格作为 `api_limits` 传入，缺失字段回落配置。
#[allow(clippy::result_large_err)]
fn resolve_wake_resource_limits(
    state: &AppState,
    user_id: &str,
    api_limits: Option<shared_types::ServiceResourceLimits>,
) -> Result<Option<shared_types::ServiceResourceLimits>, Response> {
    crate::service::resource_limits::resolve_resource_limits_from_config(
        state,
        &ServiceType::ComputerAgentRunner,
        api_limits,
    )
    .map_err(|error| {
        tracing::error!(
            user_id,
            %error,
            "[COMPUTER_FORWARD] computer-agent-runner 的 resource_limits 未配置, \
             拒绝 wake（与 pod_handler 同口径 fail-fast）"
        );
        service_unavailable("agent container resource limits not configured")
    })
}

/// 唤醒路径的 ensure + 补合成登记。
///
/// limits 经统一解析取得（[`crate::service::resource_limits::resolve_resource_limits_from_config`]，
/// 与 /computer/chat、/pod/ensure 同一真源）：K8s 下 `kubernetes_config` 未配置即拒绝
/// （传 None 会让 k8s_agent_create 回落 DEFAULT_AGENT_* 常量，同一用户两条创建路径拿到
/// 不同 limits）；Docker 形态读 `docker_config`——此前只认 `kubernetes_config`，Compose
/// 下唤醒一律 503。
///
/// ensure 成功后立即写入用户级合成项目登记（[`AppState::register_woken_computer_agent`]），
/// 否则容器不在闲置回收（只扫描登记表）的视野里，会一直运行。登记失败返回 503 且
/// **不停止容器**：容器已经拉起，停掉只会多一个中断并发请求的分支并可能与重试竞争；
/// 下一次请求幂等复用容器后再次登记。
// Err 是直接可回给客户端的 axum Response（≥128 字节）；同文 extract_git_json_user 的写法。
#[allow(clippy::result_large_err)]
async fn ensure_woken_agent(
    state: &AppState,
    user_id: &str,
    api_limits: Option<shared_types::ServiceResourceLimits>,
) -> Result<shared_types::ContainerBasicInfo, Response> {
    ensure_woken_agent_with_budget(state, user_id, api_limits, WAKE_BUDGET).await
}

/// [`ensure_woken_agent`] 的预算参数化形态：全新用户首次唤醒（ensure 内含
/// fresh-init，建 PVC + 挂 RBD，冷启动更长）传 [`FIRST_WAKE_BUDGET`]。
#[allow(clippy::result_large_err)]
async fn ensure_woken_agent_with_budget(
    state: &AppState,
    user_id: &str,
    api_limits: Option<shared_types::ServiceResourceLimits>,
    wake_budget: Duration,
) -> Result<shared_types::ContainerBasicInfo, Response> {
    let resource_limits = resolve_wake_resource_limits(state, user_id, api_limits)?;
    let options = ContainerCreateOptions {
        user_id: user_id.to_string(),
        // ComputerAgentRunner 的容器标识只取 user_id（container_identifier）；
        // project_id 在此族无消费者，占位同值防御空串校验。
        project_id: user_id.to_string(),
        resource_limits: resource_limits.clone(),
        pod_id: None,
        isolation_type: None,
        tenant_id: None,
        space_id: None,
        service_type: ServiceType::ComputerAgentRunner,
    };
    let info = match tokio::time::timeout(
        wake_budget,
        ComputerContainerManager::ensure_container_for_user_with_type(&options, state.runtime()),
    )
    .await
    {
        Ok(Ok((info, _created))) => info,
        Ok(Err(error)) => {
            tracing::warn!(user_id, %error, "[COMPUTER_FORWARD] wake ensure failed");
            return Err(service_unavailable("agent container unavailable"));
        }
        Err(_) => {
            tracing::info!(
                user_id,
                "[COMPUTER_FORWARD] wake budget exceeded, 503+retry"
            );
            return Err(service_unavailable(
                "agent container is starting, retry shortly",
            ));
        }
    };
    register_agent_for_idle_reclamation(state, user_id, &info, resource_limits).await?;
    Ok(info)
}

/// 登记失败返回 503 且不停止容器（调用方重试：慢路径再次 ensure + 登记，快路径补登记）。
#[allow(clippy::result_large_err)]
async fn register_agent_for_idle_reclamation(
    state: &AppState,
    user_id: &str,
    info: &shared_types::ContainerBasicInfo,
    resource_limits: Option<shared_types::ServiceResourceLimits>,
) -> Result<(), Response> {
    if let Err(error) = state
        .register_woken_computer_agent(
            user_id,
            ServiceType::ComputerAgentRunner,
            resource_limits,
            info,
        )
        .await
    {
        tracing::error!(
            user_id,
            error = %format!("{error:#}"),
            "[COMPUTER_FORWARD] agent registration failed, 503 (container kept)"
        );
        return Err(service_unavailable(
            "agent container registration unavailable, retry shortly",
        ));
    }
    Ok(())
}

/// 用户级内部唤醒登记是否已覆盖该容器（类型/归属/物理代次均匹配）。
///
/// 文件访问的活跃刷新只作用于内部唤醒登记：即使已有真实会话登记，快路径也要保证
/// 内部登记存在，否则持续文件访问不会刷新任何活跃时间，容器仍会在最后一次会话后
/// 按原阈值被回收。
fn file_wake_registration_covers(
    state: &AppState,
    user_id: &str,
    container: &shared_types::ContainerBasicInfo,
) -> bool {
    state.internal_wake_registration_covers(
        user_id,
        &container.container_id,
        container.workload_uid.as_deref(),
    )
}

/// 快路径补登记：合成登记缺失/指向旧容器时写入（与真实会话登记并存，幂等）。
///
/// 这里不创建容器，但登记经创建参数做身份映射，限额仍与唤醒/`/pod/ensure` 同一真源
/// （配置缺失时同样 fail-fast，不按猜测的限额登记）。
#[allow(clippy::result_large_err)]
async fn ensure_running_agent_registered(
    state: &AppState,
    user_id: &str,
    info: &shared_types::ContainerBasicInfo,
) -> Result<(), Response> {
    if file_wake_registration_covers(state, user_id, info) {
        return Ok(());
    }
    let resource_limits = crate::service::resource_limits::resolve_resource_limits_from_config(
        state,
        &ServiceType::ComputerAgentRunner,
        None,
    )
    .map_err(|error| {
        tracing::error!(
            user_id,
            %error,
            "[COMPUTER_FORWARD] computer-agent-runner 的 resource_limits 未配置, 拒绝补登记"
        );
        service_unavailable("agent container resource limits not configured")
    })?;
    register_agent_for_idle_reclamation(state, user_id, info, resource_limits).await
}

/// 文件访问刷新合成登记的活跃时间：每个用户 60 秒最多一次（本副本进程内）。
/// 节流器与资源查询的续活共用同一实现（[`crate::service::computer_wake`]），
/// 转发层保留自己的实例，行为不变。
static FILE_WAKE_TOUCH_THROTTLE: std::sync::LazyLock<FileWakeTouchThrottle> =
    std::sync::LazyLock::new(|| FileWakeTouchThrottle {
        last: std::sync::Mutex::new(std::collections::HashMap::new()),
    });

/// 转发得到响应后按实际转发使用的工作负载代次刷新内部唤醒登记活跃时间
/// （5xx 不刷新——入口故障不能延长容器寿命）。旧容器迟到响应因代次不匹配不会
/// 续命接替者；节流按 (user, container_id, workload_uid) 计键。
fn touch_woken_agent_after_forward(
    state: &AppState,
    user_id: &str,
    container_id: &str,
    workload_uid: Option<&str>,
    response: &Response,
) {
    if response.status().is_server_error() {
        return;
    }
    let key = format!("{user_id}\0{container_id}\0{workload_uid:?}");
    if !FILE_WAKE_TOUCH_THROTTLE.allow(&key, std::time::Instant::now()) {
        return;
    }
    if !state.touch_internal_wake_registration(user_id, container_id, workload_uid) {
        tracing::debug!(
            user_id,
            container_id,
            "[COMPUTER_FORWARD] no matching internal wake registration to refresh"
        );
    }
}

/// 容器是否在运行（按状态类型归一）。
///
/// `ContainerBasicInfo.status` 是各运行时自己的字符串：Docker 给 Docker 原生的小写
/// `running`，K8s 经 `From<ContainerRuntimeStatus> for String` 也是小写。比较字面量
/// `"Running"` 会让快路径在两种运行时都永远不命中（每个请求都多走一次 ensure；在
/// Docker 形态下还会落到只认 `kubernetes_config` 的唤醒分支）。
fn is_running_status(status: &str) -> bool {
    docker_manager::types::ContainerStatus::from(status.to_string()).is_running()
}

/// 容器 Running 时的容器信息（None = 不在跑/查询失败, 走 wake 慢路径）。
async fn running_agent_info(
    state: &AppState,
    user_id: &str,
) -> Option<shared_types::ContainerBasicInfo> {
    let info = state
        .runtime()
        .get_container_info_by_identifier(user_id, &ServiceType::ComputerAgentRunner)
        .await
        .ok()??;
    is_running_status(&info.status).then_some(info)
}

/// 探活 agent 容器的文件入口 :60000（file-server-proxy）：经它问一次 `GET /health`，
/// 2xx 才算就绪（250ms 间隔）。返回 Some(addr)=可转发; None=预算内未就绪。
///
/// 不能只探 TCP：代理随 agent_runner 一起起，端口先于上游可用。经代理问，由策略选中的
/// 上游——内嵌 Rust file-server 或 TS nuwax-file-server——来答，谁在服务就是谁就绪。
///
/// 探活和转发（`stream_to_addr`）都不带 `X-Proxy-Token`：受管 agent 容器不设
/// `FILE_SERVER_PROXY_TOKEN`，文件入口是内部访问。agent 容器上设了这个变量的话，代理连 `/health`
/// 也回 401，这里永远探不到就绪，每个文件请求都会多走一次唤醒、最后 503。
async fn wait_file_server_ready(addr: &str, budget: Duration) -> Option<String> {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        // 请求必须带自身超时: 无超时时 SYN 被丢(pod 刚删无 endpoint,
        // Cilium drop 而非 RST)会让单次请求挂满内核 tcp_syn_retries
        // (~127s)——预算检查在请求之后, 750ms/10s 预算全部失效。
        // 剩余预算即本次请求的超时上限。
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let answered = crate::http_client::probe_client()
            .get(format!("http://{addr}/health"))
            .timeout(remaining)
            .send()
            .await
            .is_ok_and(|response| response.status().is_success());
        if answered {
            return Some(addr.to_string());
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// 全流式转发（与 userapp_forward::upstream 内核同语义的 computer 域实现：
/// 该内核私有且耦合 userapp 凭据/错误族, 待后续统一抽取; hop-by-hop 剥离
/// 按 RFC 9110 静态表 ∪ Connection 动态列举）。
async fn stream_to_addr(addr: &str, req: Request) -> Response {
    let target = format!("http://{addr}{}", req.uri());
    let (mut parts, body) = req.into_parts();
    parts.headers.remove("host");
    parts.headers.remove("x-api-key");
    let listed = connection_listed(&parts.headers);
    let mut outbound = crate::http_client::forward_client().request(parts.method.clone(), &target);
    for (name, value) in &parts.headers {
        if is_hop_by_hop(name.as_str(), &listed) {
            continue;
        }
        outbound = outbound.header(name, value);
    }
    let upstream = match outbound
        .body(reqwest::Body::wrap_stream(body.into_data_stream()))
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(error) => {
            tracing::warn!(addr, %error, "[COMPUTER_FORWARD] upstream request failed");
            return service_unavailable("agent container file-server unreachable, retry shortly");
        }
    };
    let status = upstream.status();
    let resp_listed = connection_listed(upstream.headers());
    let mut builder = Response::builder().status(status);
    for (name, value) in upstream.headers() {
        if is_hop_by_hop(name.as_str(), &resp_listed) {
            continue;
        }
        builder = builder.header(name, value);
    }
    builder
        .body(Body::from_stream(upstream.bytes_stream()))
        .unwrap_or_else(|error| {
            tracing::error!(addr, %error, "[COMPUTER_FORWARD] build upstream response failed");
            axum::http::StatusCode::BAD_GATEWAY.into_response()
        })
}

fn service_unavailable(message: &str) -> Response {
    Response::builder()
        .status(axum::http::StatusCode::SERVICE_UNAVAILABLE)
        .header("Retry-After", RETRY_AFTER_SECS)
        .header("Content-Type", "application/json")
        .body(Body::from(format!(
            "{{\"success\":false,\"code\":\"CONTAINER_STARTING\",\"message\":\"{message}\"}}"
        )))
        .unwrap_or_else(|_| axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response())
}

/// 逐跳头静态表（RFC 9110 §7.6.1）。
const HOP_BY_HOP: [&str; 10] = [
    "connection",
    "host",
    "content-length",
    "transfer-encoding",
    "keep-alive",
    "upgrade",
    "te",
    "trailer",
    "proxy-authenticate",
    "proxy-authorization",
];

fn is_hop_by_hop(name: &str, connection_listed: &[String]) -> bool {
    let lower = name.to_ascii_lowercase();
    HOP_BY_HOP.contains(&lower.as_str())
        || connection_listed
            .iter()
            .any(|listed| listed.eq_ignore_ascii_case(name))
}

fn connection_listed(headers: &HeaderMap) -> Vec<String> {
    headers
        .get("connection")
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_ascii_lowercase)
                .collect()
        })
        .unwrap_or_default()
}

/// 缓冲上限：对齐平台常规请求体量级。超限或无定位 userId 的 Git 写在
/// 调用方被明确 400（不静默写共享卷）。
const GIT_JSON_BUFFER_CAP: usize = 2 * 1024 * 1024;

/// 缓冲 Git JSON 请求提取 userId 并注入定位 header（复审 P1 + 第四轮 P1）。
/// body 读取失败（连接截断/**超 2MB 上限**）返回 Err(400)——半截 body 放行
/// 下游只会得到更晚也更迷惑的失败；超限错误给出 header 契约提示。
/// 无可定位 userId 时原样重建（body 保持字节不变）。
/// Git JSON 定位结果：computer 域用户（已注入 header）或非 computer
/// 工作区（pageApp/userApp——按 projectId 定位，转发层放行）。
enum GitJsonLocator {
    ComputerUser,
    NonComputer,
}

// Err 载荷是 axum Response（≥128 字节）：中间件内以 Result<_, Response>
// 表达短路返回是 axum 惯用形态，装箱会扩散到所有调用点，收益为负。
#[allow(clippy::result_large_err)]
async fn extract_git_json_user(
    req: Request,
) -> Result<(axum::http::request::Parts, Body, GitJsonLocator), Response> {
    let (mut parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, GIT_JSON_BUFFER_CAP).await {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!(error = %error, "[COMPUTER_FORWARD] git json body exceeds buffer cap or unreadable");
            return Err((
                axum::http::StatusCode::BAD_REQUEST,
                "git write body exceeds 2MB and carries no locatable userId; send x-user-id header for large requests",
            )
                .into_response());
        }
    };
    let parsed = serde_json::from_slice::<serde_json::Value>(&bytes).ok();
    // 工作区类型分流：四值词表 userApp/pageApp/normalProject/taskAgent
    // （大小写不敏感，缺省 taskAgent）——userApp/pageApp 不以 userId 定位。
    let non_computer = parsed
        .as_ref()
        .and_then(|value| value.get("workspaceType"))
        .and_then(|value| value.as_str())
        .map(|text| {
            matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "pageapp" | "userapp"
            )
        })
        .unwrap_or(false);
    if non_computer {
        return Ok((parts, Body::from(bytes), GitJsonLocator::NonComputer));
    }
    let user_id = parsed
        .and_then(|value| value.get("userId").cloned())
        .and_then(|value| match value {
            serde_json::Value::String(text) => Some(text),
            serde_json::Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    if let Some(user_id) = user_id {
        match axum::http::HeaderValue::from_str(&user_id) {
            Ok(header_value) => {
                parts
                    .headers
                    .insert(shared_types::USER_ID_HEADER, header_value);
            }
            Err(error) => {
                // 非法 userId 显式 400（对齐 resolve_target 的 Invalid 语义——
                // 静默放行等于让该写绕过转发落共享卷）。
                tracing::warn!(
                    user_id = %user_id,
                    error = %error,
                    "[COMPUTER_FORWARD] git json userId invalid, rejecting"
                );
                return Err((
                    axum::http::StatusCode::BAD_REQUEST,
                    "invalid user identifier",
                )
                    .into_response());
            }
        }
    }
    Ok((parts, Body::from(bytes), GitJsonLocator::ComputerUser))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decision_all_gates_required() {
        assert_eq!(decide(true, true, true, true), InterceptDecision::Forward);
        // 任一闸门关闭 → 放行（flag 关 = 现状逐字节一致的关键）
        assert_eq!(
            decide(false, true, true, true),
            InterceptDecision::PassThrough
        );
        assert_eq!(
            decide(true, false, true, true),
            InterceptDecision::PassThrough
        );
        assert_eq!(
            decide(true, true, false, true),
            InterceptDecision::PassThrough
        );
        assert_eq!(
            decide(true, true, true, false),
            InterceptDecision::PassThrough
        );
    }

    /// 全新用户等待 fresh-init 之后、发送请求体之前的准入（codex 复核 P1，两轮）：
    /// 实际转发目标的 Pod 不挂 per-agent 卷 → 503，不转发；挂了 → 写请求取得写准入，
    /// 且这笔准入重新处于排空边界之内。
    #[tokio::test]
    async fn a_fresh_write_is_readmitted_only_after_the_target_pod_mounts_its_volume() {
        use crate::computer_forward::orchestrate::tests::backfill_orchestration::{
            Scenario, harness_of,
        };
        use std::sync::atomic::Ordering;
        let user = "readmit-u1";
        let harness = harness_of(&Scenario::default()).await;
        let target_ip = "10.42.0.7";

        // 地址对应的 Pod 不挂该用户的 per-agent 卷（如 ensure 把 agent 建在了共享卷上，
        // 或卷被别的 Pod 持有）：拒绝，且不留住在途写。
        let response = admit_after_fresh_init(&harness.state, user, true, target_ip)
            .await
            .expect_err("目标 Pod 不挂 per-agent 卷必须 503");
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            shared_types::migration_gate::drain_user_writes(user, Duration::from_millis(40)).await,
            0,
            "拒绝后在途写必须归零"
        );
        assert!(
            harness
                .probe
                .calls()
                .contains(&format!("mount:{target_ip}")),
            "核验的必须是实际转发目标的地址"
        );

        // 目标 Pod 挂着卷：写准入重新取得，并计入在途写——排空要等它归零。
        harness
            .probe
            .target_mounts_pvc
            .store(true, Ordering::SeqCst);
        let guard = admit_after_fresh_init(&harness.state, user, true, target_ip)
            .await
            .unwrap()
            .expect("写请求取得写准入");
        assert_eq!(
            shared_types::migration_gate::drain_user_writes(user, Duration::from_millis(40)).await,
            1,
            "持凭据期间在途写为 1，排空等不到归零"
        );
        drop(guard);
        assert_eq!(
            shared_types::migration_gate::drain_user_writes(user, Duration::from_millis(40)).await,
            0
        );

        // 读请求不登记写准入。
        assert!(
            admit_after_fresh_init(&harness.state, user, false, target_ip)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// 慢路径上持有写凭据的请求在唤醒前归还凭据（codex 复核 P2，第三轮）：ensure 可能进入
    /// "未迁移"分支关门并排空该用户的在途写（另一副本刚回滚而本副本缓存仍说已迁移），
    /// 自持凭据会让排空自等待 10s 后放弃并 503。探针在 ensure 的观察点断言排空不被本请求
    /// 阻塞——若凭据未归还，该断言会失败。
    #[tokio::test]
    async fn a_write_on_the_slow_path_releases_its_admission_before_the_wake() {
        use crate::computer_forward::orchestrate::tests::backfill_orchestration::{
            Scenario, harness_of,
        };
        use std::sync::atomic::Ordering;
        let user = "slowpath-u1";
        let harness = harness_of(&Scenario {
            ensure_checks_write_gate: true,
            ..Default::default()
        })
        .await;
        harness
            .probe
            .target_mounts_pvc
            .store(true, Ordering::SeqCst);
        let super::super::migration_gate::WriteAdmission::Admitted(guard) =
            super::super::migration_gate::admit_write(user)
        else {
            panic!("写准入必须成功");
        };
        let request = Request::builder()
            .method(axum::http::Method::POST)
            .uri("/api/computer/upload-file")
            .header(shared_types::USER_ID_HEADER, user)
            .body(Body::from("payload"))
            .unwrap();
        let response = forward_to_agent(
            &harness.state,
            user,
            request,
            WakePlan {
                wake_budget: WAKE_BUDGET,
                probe_budget: Duration::from_millis(50),
                admission: BodyAdmission::Held,
            },
            Some(guard),
        )
        .await;
        // 探针地址不可答（stub IP）：按既有的 503 降级返回；关键是 ensure 已完成且未被本请求阻塞。
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(harness.probe.calls().contains(&"ensure".to_string()));
        assert_eq!(
            shared_types::migration_gate::drain_user_writes(user, Duration::from_millis(40)).await,
            0,
            "请求结束后在途写归零"
        );
    }

    /// 唤醒之后恰逢编排开始（门禁已关）：写请求被 503，不带着写进入——准入先于挂载核验。
    #[tokio::test]
    async fn a_fresh_write_is_gated_when_a_migration_started_after_the_wake() {
        use crate::computer_forward::orchestrate::tests::backfill_orchestration::{
            Scenario, harness_of,
        };
        use std::sync::atomic::Ordering;
        let user = "readmit-u2";
        let harness = harness_of(&Scenario::default()).await;
        harness
            .probe
            .target_mounts_pvc
            .store(true, Ordering::SeqCst);
        let held = shared_types::migration_gate::begin_guarded(user).expect("gate free");
        let response = admit_after_fresh_init(&harness.state, user, true, "10.42.0.8")
            .await
            .expect_err("门禁已关必须 503");
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(
            !harness
                .probe
                .calls()
                .iter()
                .any(|call| call.starts_with("mount:")),
            "门禁已关时不再做挂载核验"
        );
        drop(held);
    }

    /// 已迁移用户不触碰共享卷：迁移状态先读，探测（本进程未设 env，会得到
    /// ProbeFailed）根本不参与结论。
    #[tokio::test]
    async fn a_migrated_user_is_forwarded_without_probing_the_shared_volume() {
        use crate::computer_forward::orchestrate::tests::backfill_orchestration::{
            Scenario, harness_of,
        };
        let migrated = harness_of(&Scenario {
            migrated: true,
            ..Default::default()
        })
        .await;
        assert_eq!(
            resolve_data_plane(&migrated.state, "plane-u9", true, true)
                .await
                .unwrap(),
            DataPlane::PerAgent {
                fresh_init_pending: false
            }
        );
        assert!(!migrated.probe.calls().contains(&"fresh".to_string()));
        // 未迁移用户在共享卷不可探测时 fail-closed（503），不猜"新用户"。
        let fresh = harness_of(&Scenario::default()).await;
        let response = resolve_data_plane(&fresh.state, "plane-u9", true, true)
            .await
            .expect_err("探测不可信必须 503");
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
    }

    /// 首次唤醒预算缺省 90s，且必须大于常规 15s（建 PVC + 挂 RBD 的冷启动更长）。
    #[test]
    fn first_wake_budget_defaults_above_the_regular_budget() {
        assert_eq!(*FIRST_WAKE_BUDGET, Duration::from_secs(90));
        assert!(*FIRST_WAKE_BUDGET > WAKE_BUDGET);
    }

    /// 数据面归属随运行时真实状态：已迁移 → per-agent；有 PVC 未迁移且来历不是
    /// fresh-init → 共享（phase-a 预同步中/回滚后，共享卷仍是数据面）；无 PVC 且共享
    /// 目录不存在 → per-agent 且 fresh-init 待完成。
    #[tokio::test]
    async fn resolve_data_plane_follows_runtime_state() {
        use crate::computer_forward::orchestrate::tests::backfill_orchestration::{
            Scenario, harness_of,
        };
        let user = "plane-u1";

        let migrated = harness_of(&Scenario {
            migrated: true,
            ..Default::default()
        })
        .await;
        assert_eq!(
            resolve_data_plane_with(
                &migrated.state,
                user,
                true,
                SharedUserDirProbe::Absent,
                false
            )
            .await
            .unwrap(),
            DataPlane::PerAgent {
                fresh_init_pending: false
            }
        );
        // 已迁移用户的结论与目录无关（探测失败也照旧转发）。
        assert_eq!(
            resolve_data_plane_with(
                &migrated.state,
                user,
                true,
                SharedUserDirProbe::ProbeFailed,
                false
            )
            .await
            .unwrap(),
            DataPlane::PerAgent {
                fresh_init_pending: false
            }
        );

        let syncing = harness_of(&Scenario {
            pvc_exists: true,
            ..Default::default()
        })
        .await;
        assert_eq!(
            resolve_data_plane_with(
                &syncing.state,
                user,
                true,
                SharedUserDirProbe::Absent,
                false
            )
            .await
            .unwrap(),
            DataPlane::LegacyShared
        );

        let fresh = harness_of(&Scenario::default()).await;
        assert_eq!(
            resolve_data_plane_with(&fresh.state, user, true, SharedUserDirProbe::Absent, false)
                .await
                .unwrap(),
            DataPlane::PerAgent {
                fresh_init_pending: true
            }
        );
    }

    /// 探测不可信（共享卷未挂载/env 未设/超时）时，无卷用户的请求 503——不猜"新用户"，
    /// 与 ensure 拒绝 fresh-init 同口径；有卷的 phase-a / 存量卷（无 fresh-init 来源标）
    /// 读到新鲜卷来历后保守共享。
    #[tokio::test]
    async fn an_untrusted_shared_probe_is_fail_closed_for_users_without_a_volume() {
        use crate::computer_forward::orchestrate::tests::backfill_orchestration::{
            Scenario, harness_of,
        };
        let user = "plane-u3";
        let fresh = harness_of(&Scenario::default()).await;
        let response = resolve_data_plane_with(
            &fresh.state,
            user,
            true,
            SharedUserDirProbe::ProbeFailed,
            false,
        )
        .await
        .expect_err("无卷 + 探测失败必须 fail-closed");
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );

        let with_volume = harness_of(&Scenario {
            pvc_exists: true,
            ..Default::default()
        })
        .await;
        assert_eq!(
            resolve_data_plane_with(
                &with_volume.state,
                user,
                true,
                SharedUserDirProbe::ProbeFailed,
                false
            )
            .await
            .unwrap(),
            DataPlane::LegacyShared
        );
        assert!(
            with_volume.probe.calls().contains(&"fresh".to_string()),
            "探测不可信时读请求也读新鲜卷来历：只有确认不是 fresh-init 卷才保守共享"
        );
    }

    /// 首建中断（fresh-init 卷、标记未落）遇到共享目录探测失败/超时：去向只能是 RBD，
    /// 不得猜"共享"放行本地（codex 复核 P1，第三轮）——否则一次探测超时就会让它在
    /// 共享卷建出目录，重现最初的落错卷。读写都按未知态 503，等待重试。
    #[tokio::test]
    async fn an_interrupted_first_init_with_an_untrusted_probe_is_retried_not_sent_to_shared() {
        use crate::computer_forward::orchestrate::tests::backfill_orchestration::{
            Scenario, harness_of,
        };
        let user = "plane-u6";
        let interrupted = harness_of(&Scenario {
            pvc_exists: true,
            fresh_init_volume: true,
            ..Default::default()
        })
        .await;
        for is_write in [true, false] {
            let response = resolve_data_plane_with(
                &interrupted.state,
                user,
                true,
                SharedUserDirProbe::ProbeFailed,
                is_write,
            )
            .await
            .expect_err("fresh-init 卷 + 探测不可信必须 503");
            assert_eq!(
                response.status(),
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            );
        }
        // 卷没有 fresh-init 来源标（phase-a / 回滚）时同样探测失败：保守共享。
        let unlabeled = harness_of(&Scenario {
            pvc_exists: true,
            ..Default::default()
        })
        .await;
        assert_eq!(
            resolve_data_plane_with(
                &unlabeled.state,
                user,
                true,
                SharedUserDirProbe::ProbeFailed,
                true
            )
            .await
            .unwrap(),
            DataPlane::LegacyShared
        );
    }

    /// 首建中断（卷带 fresh-init 来源标、迁移标记未落、共享目录不存在）：请求仍
    /// 转发给 agent（唤醒 ensure 重放标记完成�接），不得判成共享卷——否则重试
    /// 被放行到本地、再被 file-server 纵深防御拒绝，用户卡在"无 agent、无目录"。
    /// 卷来历只在"有卷且共享目录不存在"时读取：已迁移用户与无卷用户的读请求都不发这次读。
    #[tokio::test]
    async fn an_interrupted_first_init_is_forwarded_for_resume_through_the_runtime() {
        use crate::computer_forward::orchestrate::tests::backfill_orchestration::{
            Scenario, harness_of,
        };
        let user = "plane-u2";

        let interrupted = harness_of(&Scenario {
            pvc_exists: true,
            fresh_init_volume: true,
            ..Default::default()
        })
        .await;
        assert_eq!(
            resolve_data_plane_with(
                &interrupted.state,
                user,
                true,
                SharedUserDirProbe::Absent,
                false
            )
            .await
            .unwrap(),
            DataPlane::PerAgent {
                fresh_init_pending: true
            }
        );
        assert!(
            interrupted.probe.calls().contains(&"fresh".to_string()),
            "有卷 + 共享目录不存在必须读卷来历"
        );

        // 同形但卷无 fresh-init 来源标（phase-a 残留/存量卷）：保持共享，与 ensure 一致。
        let unlabeled = harness_of(&Scenario {
            pvc_exists: true,
            ..Default::default()
        })
        .await;
        assert_eq!(
            resolve_data_plane_with(
                &unlabeled.state,
                user,
                true,
                SharedUserDirProbe::Absent,
                false
            )
            .await
            .unwrap(),
            DataPlane::LegacyShared
        );

        let fresh = harness_of(&Scenario::default()).await;
        resolve_data_plane_with(&fresh.state, user, true, SharedUserDirProbe::Absent, false)
            .await
            .unwrap();
        assert!(
            !fresh.probe.calls().contains(&"fresh".to_string()),
            "无卷用户的读请求不读新鲜状态"
        );
        // 目录非空（存量）时读请求不读新鲜状态，即使有卷。
        let legacy = harness_of(&Scenario {
            pvc_exists: true,
            fresh_init_volume: true,
            ..Default::default()
        })
        .await;
        assert_eq!(
            resolve_data_plane_with(
                &legacy.state,
                user,
                true,
                SharedUserDirProbe::NonEmpty,
                false
            )
            .await
            .unwrap(),
            DataPlane::LegacyShared
        );
        assert!(!legacy.probe.calls().contains(&"fresh".to_string()));
    }

    /// 写请求放行共享卷之前必须核对新鲜的 PVC 迁移状态（codex 复核 P1）：判据缓存是
    /// 进程内 30s TTL——另一副本刚完成 cutover / 首建时，本副本仍缓存"有卷、未迁移"。
    /// 此时若共享目录探测超时（ProbeFailed），"有卷 + 探测失败 → 共享"会把已迁移用户
    /// 的写放行到旧共享卷。新鲜读数说已迁移 → 转发。
    #[tokio::test]
    async fn a_write_never_falls_back_to_the_shared_volume_on_a_stale_cache() {
        use crate::computer_forward::orchestrate::tests::backfill_orchestration::{
            Scenario, harness_of,
        };
        let user = "plane-u4";
        let stale = harness_of(&Scenario {
            pvc_exists: true,
            fresh_migrated: true,
            ..Default::default()
        })
        .await;
        // 读请求在目录可探测时保留原有的 ≤30s 滞后（读旧数据，不丢写），不读新鲜状态。
        assert_eq!(
            resolve_data_plane_with(
                &stale.state,
                user,
                true,
                SharedUserDirProbe::NonEmpty,
                false
            )
            .await
            .unwrap(),
            DataPlane::LegacyShared
        );
        assert!(!stale.probe.calls().contains(&"fresh".to_string()));
        // 探测不可信时读请求也以新鲜读数为准（需要卷来历区分首建中断）。
        assert_eq!(
            resolve_data_plane_with(
                &stale.state,
                user,
                true,
                SharedUserDirProbe::ProbeFailed,
                false
            )
            .await
            .unwrap(),
            DataPlane::PerAgent {
                fresh_init_pending: false
            }
        );
        assert_eq!(
            resolve_data_plane_with(
                &stale.state,
                user,
                true,
                SharedUserDirProbe::ProbeFailed,
                true
            )
            .await
            .unwrap(),
            DataPlane::PerAgent {
                fresh_init_pending: false
            },
            "已迁移用户（缓存滞后）的写必须转发，不得落共享卷"
        );
        assert!(stale.probe.calls().contains(&"fresh".to_string()));
        // 目录非空同样：切流后旧目录尚未删除的那段时间里，写不能落回旧目录。
        assert_eq!(
            resolve_data_plane_with(&stale.state, user, true, SharedUserDirProbe::NonEmpty, true)
                .await
                .unwrap(),
            DataPlane::PerAgent {
                fresh_init_pending: false
            }
        );
    }

    /// 新鲜读数与缓存一致的写请求照常放行；缓存说有卷而卷已不在（或相反）以新鲜读数为准；
    /// 新鲜读数读不到 → 503（写不带着未知状态落盘）。
    #[tokio::test]
    async fn a_write_follows_the_fresh_pvc_state() {
        use crate::computer_forward::orchestrate::tests::backfill_orchestration::{
            Scenario, harness_of,
        };
        let user = "plane-u5";
        // 有卷、未迁移、目录不存在、来源不是 fresh-init：共享卷（如回滚后的用户）。
        let rolled_back = harness_of(&Scenario {
            pvc_exists: true,
            ..Default::default()
        })
        .await;
        assert_eq!(
            resolve_data_plane_with(
                &rolled_back.state,
                user,
                true,
                SharedUserDirProbe::Absent,
                true
            )
            .await
            .unwrap(),
            DataPlane::LegacyShared
        );
        // 缓存说有卷，新鲜读数说卷已不在：以新鲜读数为准 → 真新用户。
        let gone = harness_of(&Scenario {
            pvc_exists: true,
            fresh_pvc_gone: true,
            ..Default::default()
        })
        .await;
        assert_eq!(
            resolve_data_plane_with(&gone.state, user, true, SharedUserDirProbe::Absent, true)
                .await
                .unwrap(),
            DataPlane::PerAgent {
                fresh_init_pending: true
            }
        );
        // 新鲜读数读不到：写请求 503。
        let failing = harness_of(&Scenario {
            pvc_exists: true,
            fresh_fails: true,
            ..Default::default()
        })
        .await;
        let response =
            resolve_data_plane_with(&failing.state, user, true, SharedUserDirProbe::Absent, true)
                .await
                .expect_err("新鲜读数不可得的写必须 503");
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
    }

    /// 标识符非法 → 400（在探测与任何运行时读之前拒绝）。
    #[tokio::test]
    async fn an_invalid_user_identifier_is_rejected_before_any_probe() {
        use crate::computer_forward::orchestrate::tests::backfill_orchestration::{
            Scenario, harness_of,
        };
        let harness = harness_of(&Scenario::default()).await;
        let response = resolve_data_plane(&harness.state, "../evil", true, true)
            .await
            .expect_err("path traversal in user id must be rejected");
        assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
        assert!(harness.probe.calls().is_empty(), "不得触达运行时");
    }

    #[test]
    fn hop_by_hop_static_and_dynamic() {
        let mut headers = HeaderMap::new();
        headers.insert("connection", "X-Custom, keep-alive".parse().unwrap());
        let listed = connection_listed(&headers);
        assert!(is_hop_by_hop("te", &listed));
        assert!(is_hop_by_hop("x-custom", &listed)); // Connection 动态列举
        assert!(!is_hop_by_hop("content-type", &listed));
        assert!(!is_hop_by_hop("x-app-id", &listed));
    }

    #[test]
    fn the_forward_target_is_the_container_file_entry() {
        // 60000 = file-server-proxy 分流代理。不直连 :8086：Rust 还是 TS 来服务由它决定。
        assert_eq!(file_entry_addr("10.42.2.62"), "10.42.2.62:60000");
        assert_eq!(shared_types::AGENT_FILE_SERVER_PORT, 60_000);
    }

    /// 沙箱文件管理族没有可定位的用户时必须拒绝：它只能经转发到达用户容器，主 pod
    /// 不在本地服务它。其余路径保持"无定位即放行本地"（共享用户本地直读）。
    #[test]
    fn sandbox_file_requests_cannot_fall_back_to_the_local_route() {
        for path in [
            "/api/sandbox-files",
            "/api/sandbox-files/list",
            "/api/sandbox-files/upload",
        ] {
            assert!(rejects_unlocatable(path), "{path}");
        }
        for path in [
            "/api/computer/get-file-list",
            "/api/git/status",
            "/api/sandbox-files-other/list",
        ] {
            assert!(!rejects_unlocatable(path), "{path}");
        }
    }

    /// 主 pod 为这一族登记的本地终点：任何方法都以 file-server 的标准错误信封回答
    /// 404（本实例不服务），不会落成本地实现；族外路径不登记。
    #[tokio::test]
    async fn the_family_has_a_local_terminal_route_that_never_serves() {
        use axum::http::{Method, StatusCode};
        use tower::ServiceExt;

        let router = sandbox_files_local_routes();
        for (method, path) in [
            (Method::GET, "/api/sandbox-files/list"),
            (Method::POST, "/api/sandbox-files/upload"),
        ] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["success"], false, "{path}");
            assert!(
                body["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("agent container")),
                "{path}: {body}"
            );
        }
        let outside = router
            .oneshot(
                Request::builder()
                    .uri("/api/sandbox-files-other/list")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(outside.status(), StatusCode::NOT_FOUND);
    }

    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const HEALTH_OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
    const BAD_GATEWAY: &str =
        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    const NOT_FOUND: &str =
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    const METHOD_NOT_ALLOWED: &str =
        "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    const BAD_REQUEST: &str =
        "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    const UNAUTHORIZED: &str =
        "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    /// 起一个 HTTP 服务：读完请求头后按 `reply` 应答，并记下第一条请求行；
    /// `reply = None` 表示接受连接后挂着不应答。返回地址和记录请求行的地方。
    async fn serve(reply: Option<&'static str>) -> (String, Arc<Mutex<Option<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let request_line: Arc<Mutex<Option<String>>> = Arc::default();
        let recorded = Arc::clone(&request_line);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let recorded = Arc::clone(&recorded);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let mut read = 0;
                    while read < buf.len() && !buf[..read].ends_with(b"\r\n\r\n") {
                        match socket.read(&mut buf[read..]).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => read += n,
                        }
                    }
                    if recorded.lock().unwrap().is_none() {
                        *recorded.lock().unwrap() = String::from_utf8_lossy(&buf[..read])
                            .lines()
                            .next()
                            .map(str::to_owned);
                    }
                    match reply {
                        Some(reply) => {
                            drop(socket.write_all(reply.as_bytes()).await);
                        }
                        // 上游挂起：把连接攥到探测方按预算放弃之后
                        None => tokio::time::sleep(Duration::from_secs(30)).await,
                    }
                    drop(socket.shutdown().await);
                });
            }
        });
        (addr, request_line)
    }

    /// 就绪 = 经入口问 /health 拿到 2xx。
    #[tokio::test]
    async fn ready_once_the_file_entry_answers_health() {
        let (addr, request_line) = serve(Some(HEALTH_OK)).await;

        assert_eq!(
            wait_file_server_ready(&addr, Duration::from_secs(5))
                .await
                .as_deref(),
            Some(addr.as_str())
        );
        assert_eq!(
            request_line.lock().unwrap().as_deref(),
            Some("GET /health HTTP/1.1")
        );
    }

    /// 代理在、上游没起来时代理答 502：端口是通的，但不算就绪——只探 TCP 会在这里误判。
    #[tokio::test]
    async fn not_ready_while_the_entry_answers_502() {
        let (addr, _) = serve(Some(BAD_GATEWAY)).await;

        assert_eq!(
            wait_file_server_ready(&addr, Duration::from_millis(600)).await,
            None
        );
    }

    #[tokio::test]
    async fn not_ready_when_nothing_listens_on_the_entry() {
        // 端口空着：绑定后立刻放掉，得到一个确定没人监听的地址。
        let addr = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().to_string()
        };

        assert_eq!(
            wait_file_server_ready(&addr, Duration::from_millis(300)).await,
            None
        );
    }

    /// 沙箱能力探针：TS 在 `/api/sandbox-files/config` 返回 2xx 才算就绪；端点不存在
    /// （404/405：版本过旧/不是 TS）立即判 Unsupported；其余 4xx 说明该路径上有
    /// 处理器应答（能力在，不误判为不支持）；502/挂起按预算判 NotReady。
    #[tokio::test]
    async fn sandbox_probe_checks_the_ts_sandbox_capability_not_plain_health() {
        let (addr, request_line) = serve(Some(HEALTH_OK)).await;
        assert_eq!(
            wait_sandbox_files_ready(&addr, Duration::from_secs(5)).await,
            SandboxFilesReadiness::Ready
        );
        assert_eq!(
            request_line.lock().unwrap().as_deref(),
            Some("GET /api/sandbox-files/config HTTP/1.1")
        );

        let (missing, _) = serve(Some(NOT_FOUND)).await;
        assert_eq!(
            wait_sandbox_files_ready(&missing, Duration::from_secs(5)).await,
            SandboxFilesReadiness::Unsupported
        );

        let (wrong_method, _) = serve(Some(METHOD_NOT_ALLOWED)).await;
        assert_eq!(
            wait_sandbox_files_ready(&wrong_method, Duration::from_secs(5)).await,
            SandboxFilesReadiness::Unsupported,
            "端点不接受 GET 同样说明这组接口不在"
        );

        // 反例：处理器应答的 400（如缺参）/401（如入口令牌）不代表 TS 没有这组端点。
        for answered in [BAD_REQUEST, UNAUTHORIZED] {
            let (addr, _) = serve(Some(answered)).await;
            assert_eq!(
                wait_sandbox_files_ready(&addr, Duration::from_secs(5)).await,
                SandboxFilesReadiness::Ready,
                "{answered:?} 来自该路径上的处理器，必须转发真实请求而不是判 502"
            );
        }

        let (bad, _) = serve(Some(BAD_GATEWAY)).await;
        assert_eq!(
            wait_sandbox_files_ready(&bad, Duration::from_millis(350)).await,
            SandboxFilesReadiness::NotReady
        );
    }

    #[test]
    fn sandbox_workload_identity_requires_the_same_user_level_running_container() {
        use container_runtime_api::{ContainerRuntimeStatus, RuntimeContainerInfo};
        let observed = RuntimeContainerInfo {
            container_id: "c1".to_string(),
            container_name: "computer-agent-runner-u1".to_string(),
            container_ip: "10.0.0.5".to_string(),
            status: ContainerRuntimeStatus::Running,
            created_at: chrono::Utc::now(),
            env_vars: None,
            service_type: Some(ServiceType::ComputerAgentRunner),
            project_id: None,
            user_id: Some("u1".to_string()),
            pod_id: None,
            app_id: None,
            workload_uid: Some("w1".to_string()),
        };
        assert!(sandbox_workload_matches(
            "u1",
            &observed,
            "c1",
            Some("w1"),
            "10.0.0.5"
        ));
        assert!(
            !sandbox_workload_matches("u2", &observed, "c1", Some("w1"), "10.0.0.5"),
            "other user's workload must not be used"
        );
        assert!(
            !sandbox_workload_matches("u1", &observed, "c2", Some("w1"), "10.0.0.5"),
            "replaced pod is not the same workload generation"
        );
        assert!(
            !sandbox_workload_matches("u1", &observed, "c1", Some("w2"), "10.0.0.5"),
            "different workload object is a mismatch"
        );
        let pod_scoped = RuntimeContainerInfo {
            pod_id: Some("pod-1".to_string()),
            ..observed.clone()
        };
        assert!(
            !sandbox_workload_matches("u1", &pod_scoped, "c1", Some("w1"), "10.0.0.5"),
            "pod_id shared container does not mount the user root"
        );
    }

    /// 上游挂起时，一次探测不能超过剩余预算（SYN 被丢的场景同理）。对端会攥 30 秒，
    /// 探测若不按预算放弃，外层这个 2 秒兜底会先到。
    #[tokio::test]
    async fn a_hanging_entry_does_not_hold_a_probe_past_the_budget() {
        let (addr, _) = serve(None).await;

        let probed = tokio::time::timeout(
            Duration::from_secs(2),
            wait_file_server_ready(&addr, Duration::from_millis(400)),
        )
        .await;

        assert_eq!(probed, Ok(None));
    }

    // ── 回收缺口回归：转发层唤醒必须补合成登记（否则闲置回收只扫登记表、看不见它） ──

    use crate::computer_forward::orchestrate::tests::backfill_orchestration::{
        Scenario, harness_of,
    };
    use shared_types::ProjectStore as _;

    #[tokio::test]
    async fn wake_registers_a_user_synthetic_project_for_idle_reclamation() {
        let harness = harness_of(&Scenario {
            migrated: true,
            ..Default::default()
        })
        .await;
        let info = ensure_woken_agent(&harness.state, "wake-u1", None)
            .await
            .expect("唤醒 + 登记应该成功");
        assert_eq!(info.container_id, "stub");

        let project_id = shared_types::internal_wake_project_id("wake-u1");
        let registered = harness
            .state
            .projects
            .get(&project_id)
            .expect("唤醒的容器必须有合成登记, 闲置回收才看得见它");
        assert_eq!(registered.user_id(), Some("wake-u1"));
        assert_eq!(registered.internal_wake_user_id(), Some("wake-u1"));
        assert_eq!(
            registered.service_type(),
            Some(ServiceType::ComputerAgentRunner)
        );
        assert_eq!(
            registered
                .container_info()
                .map(|container| container.container_id)
                .as_deref(),
            Some("stub"),
            "登记必须指向刚唤醒的容器"
        );

        // 再次唤醒（容器已在跑）幂等：不新增第二条登记。
        ensure_woken_agent(&harness.state, "wake-u1", None)
            .await
            .expect("再次唤醒应该成功");
        assert_eq!(
            harness
                .state
                .projects
                .find_projects_by_user_id("wake-u1", &ServiceType::ComputerAgentRunner)
                .len(),
            1,
            "同一用户同一容器只有一条合成登记"
        );
    }

    /// 旧合成键（`file-wake-*`）上的普通/历史项目不再阻挡内部唤醒登记：
    /// 内部登记写入独立类型化键，旧记录按普通项目原样保留（不迁移/不认领/不覆盖）。
    #[tokio::test]
    async fn legacy_same_name_project_does_not_block_internal_wake_registration() {
        let harness = harness_of(&Scenario {
            migrated: true,
            ..Default::default()
        })
        .await;
        let legacy_id = shared_types::file_wake_project_id("wake-conflict");
        let mut legacy = shared_types::ProjectAndContainerInfo::new(legacy_id.clone());
        legacy.set_user_id(Some("other-user".to_string()));
        legacy.set_service_type(Some(ServiceType::ComputerAgentRunner));
        harness
            .state
            .projects
            .insert(legacy_id.clone(), Arc::new(legacy))
            .expect("预置旧键上的普通项目");

        ensure_woken_agent(&harness.state, "wake-conflict", None)
            .await
            .expect("旧同名项目不得让内部唤醒登记永久 503");

        let internal_id = shared_types::internal_wake_project_id("wake-conflict");
        let internal = harness
            .state
            .projects
            .get(&internal_id)
            .expect("内部唤醒登记必须写入独立键");
        assert_eq!(internal.internal_wake_user_id(), Some("wake-conflict"));
        let legacy = harness
            .state
            .projects
            .get(&legacy_id)
            .expect("旧记录按普通项目保留");
        assert_eq!(legacy.internal_wake_user_id(), None);
        assert_eq!(legacy.user_id(), Some("other-user"));
    }

    /// 公共登记入口不得占住内部键：pod 保活/状态自愈等不经 chat 白名单的路径都经
    /// `AppState::insert_project`，未带类型标记的记录写入保留键必须在这里被拒绝，
    /// 否则该用户的文件唤醒登记会一直冲突（可重试 503 永不收敛）。
    #[tokio::test]
    async fn public_registration_cannot_occupy_the_internal_wake_key() {
        let harness = harness_of(&Scenario::default()).await;
        let key = shared_types::internal_wake_project_id("wake-squat");
        let mut squatter = shared_types::ProjectAndContainerInfo::new(key.clone());
        squatter.set_user_id(Some("wake-squat".to_string()));
        squatter.set_service_type(Some(ServiceType::ComputerAgentRunner));
        let error = harness
            .state
            .insert_project(key.clone(), Arc::new(squatter))
            .expect_err("untyped record must not occupy the reserved internal key");
        assert!(
            format!("{error:#}").contains("reserved internal wake key"),
            "{error:#}"
        );
        assert!(
            harness.state.get_project(&key).is_none(),
            "rejected registration must not be stored"
        );

        // 带类型标记的内部记录不受影响（含 clear_project_container_field 的读-改-写）。
        ensure_woken_agent(&harness.state, "wake-squat", None)
            .await
            .expect("wake + typed registration");
        let registered = harness
            .state
            .get_project(&key)
            .expect("typed internal record is stored");
        assert_eq!(registered.internal_wake_user_id(), Some("wake-squat"));
        harness
            .state
            .insert_project(key.clone(), registered.clone())
            .expect("rewriting the typed internal record stays allowed");
    }

    /// 内部键若被非本类型/归属的记录占用（异常数据），拒绝登记且不覆盖、不停容器。
    #[tokio::test]
    async fn internal_wake_identity_conflict_returns_503_and_keeps_the_container() {
        let harness = harness_of(&Scenario {
            migrated: true,
            ..Default::default()
        })
        .await;
        let internal_id = shared_types::internal_wake_project_id("wake-conflict-b");
        let mut conflicting = shared_types::ProjectAndContainerInfo::new(internal_id.clone());
        conflicting.set_user_id(Some("wake-conflict-b".to_string()));
        conflicting.set_service_type(Some(ServiceType::ComputerAgentRunner));
        harness
            .state
            .projects
            .insert(internal_id.clone(), Arc::new(conflicting))
            .expect("预置占位记录");

        let response = ensure_woken_agent(&harness.state, "wake-conflict-b", None)
            .await
            .expect_err("被非内部记录占用时必须拒绝");
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(
            harness
                .probe
                .agent_present
                .load(std::sync::atomic::Ordering::SeqCst)
        );
        assert!(harness.probe.calls().iter().all(|call| call != "stop"));
        assert_eq!(
            harness
                .state
                .projects
                .get(&internal_id)
                .and_then(|project| project.internal_wake_user_id().map(str::to_owned)),
            None,
            "占位记录不得被覆盖成内部登记"
        );
    }

    /// 迟到响应按实际转发使用的物理代次条件刷新；换代后旧容器响应不得续命新登记。
    #[tokio::test]
    async fn delayed_old_generation_response_does_not_refresh_the_successor() {
        let harness = harness_of(&Scenario {
            migrated: true,
            ..Default::default()
        })
        .await;
        ensure_woken_agent(&harness.state, "wake-gen-u", None)
            .await
            .expect("唤醒");
        let project_id = shared_types::internal_wake_project_id("wake-gen-u");
        let old = harness.state.projects.get(&project_id).expect("内部登记");
        let mut takeover = (*old).clone();
        let mut container = takeover.container_info().expect("container");
        container.container_id = "new-pod-uid".to_string();
        container.workload_uid = Some("new-workload-uid".to_string());
        takeover.set_container(Some(container));
        harness
            .state
            .projects
            .insert(project_id.clone(), Arc::new(takeover))
            .expect("模拟新代次接管");
        let before = harness
            .state
            .projects
            .get(&project_id)
            .expect("内部登记")
            .last_activity();

        tokio::time::sleep(Duration::from_millis(10)).await;
        let ok = Response::builder().status(200).body(Body::empty()).unwrap();
        touch_woken_agent_after_forward(&harness.state, "wake-gen-u", "stub", None, &ok);
        assert_eq!(
            harness
                .state
                .projects
                .get(&project_id)
                .expect("内部登记")
                .last_activity(),
            before,
            "旧代次的迟到响应不得续命新工作负载"
        );
        touch_woken_agent_after_forward(
            &harness.state,
            "wake-gen-u",
            "new-pod-uid",
            Some("new-workload-uid"),
            &ok,
        );
        assert!(
            harness
                .state
                .projects
                .get(&project_id)
                .expect("内部登记")
                .last_activity()
                > before
        );
    }

    #[test]
    fn file_wake_touch_throttle_allows_once_per_user_per_window() {
        let throttle = FileWakeTouchThrottle {
            last: Mutex::new(Default::default()),
        };
        let t0 = std::time::Instant::now();
        assert!(throttle.allow("u-throttle-a", t0));
        assert!(!throttle.allow("u-throttle-a", t0 + Duration::from_secs(59)));
        assert!(throttle.allow("u-throttle-b", t0));
        assert!(throttle.allow("u-throttle-a", t0 + Duration::from_secs(60)));
    }

    #[tokio::test]
    async fn forwarded_file_access_refreshes_the_wake_registration_activity() {
        let harness = harness_of(&Scenario {
            migrated: true,
            ..Default::default()
        })
        .await;
        ensure_woken_agent(&harness.state, "wake-touch-1", None)
            .await
            .expect("唤醒");
        let project_id = shared_types::internal_wake_project_id("wake-touch-1");
        let before = harness
            .state
            .projects
            .get(&project_id)
            .expect("合成登记")
            .last_activity();

        tokio::time::sleep(Duration::from_millis(10)).await;
        let ok = Response::builder().status(200).body(Body::empty()).unwrap();
        touch_woken_agent_after_forward(&harness.state, "wake-touch-1", "stub", None, &ok);
        let after = harness
            .state
            .projects
            .get(&project_id)
            .expect("合成登记")
            .last_activity();
        assert!(after > before, "成功的文件访问必须刷新合成登记活跃时间");

        // 60 秒窗口内第二次访问不再写入。
        tokio::time::sleep(Duration::from_millis(10)).await;
        touch_woken_agent_after_forward(&harness.state, "wake-touch-1", "stub", None, &ok);
        assert_eq!(
            harness
                .state
                .projects
                .get(&project_id)
                .expect("合成登记")
                .last_activity(),
            after,
            "节流窗口内不得重复刷新"
        );

        // 5xx 响应不刷新活跃时间（入口故障不能延长容器寿命）。
        ensure_woken_agent(&harness.state, "wake-touch-2", None)
            .await
            .expect("唤醒");
        let other_id = shared_types::internal_wake_project_id("wake-touch-2");
        let before_error = harness
            .state
            .projects
            .get(&other_id)
            .expect("合成登记")
            .last_activity();
        tokio::time::sleep(Duration::from_millis(10)).await;
        let failed = Response::builder().status(502).body(Body::empty()).unwrap();
        touch_woken_agent_after_forward(&harness.state, "wake-touch-2", "stub", None, &failed);
        assert_eq!(
            harness
                .state
                .projects
                .get(&other_id)
                .expect("合成登记")
                .last_activity(),
            before_error,
            "5xx 响应不得刷新活跃时间"
        );
    }

    /// 反例（评审发现）：修复前遗留的无登记运行中容器 / 上次唤醒登记失败后重试走快路径，
    /// 都必须补上合成登记（快路径不能直接转发就不管登记）。
    #[tokio::test]
    async fn fast_path_backfills_registration_for_an_unregistered_running_agent() {
        let harness = harness_of(&Scenario {
            migrated: true,
            agent_running: true,
            ..Default::default()
        })
        .await;
        let info = harness
            .state
            .runtime()
            .get_container_info_by_identifier("legacy-u", &ServiceType::ComputerAgentRunner)
            .await
            .expect("查容器")
            .expect("运行中的桩容器");
        assert!(
            !file_wake_registration_covers(&harness.state, "legacy-u", &info),
            "初始没有合成登记（模拟修复前的遗留容器）"
        );
        ensure_running_agent_registered(&harness.state, "legacy-u", &info)
            .await
            .expect("快路径应补写合成登记");
        let project_id = shared_types::internal_wake_project_id("legacy-u");
        let registered = harness
            .state
            .projects
            .get(&project_id)
            .expect("补登记后必须有合成项目");
        assert_eq!(registered.user_id(), Some("legacy-u"));
        assert_eq!(registered.internal_wake_user_id(), Some("legacy-u"));
        assert_eq!(
            registered
                .container_info()
                .map(|container| container.container_id)
                .as_deref(),
            Some("stub")
        );
        // 已覆盖后再调一次不重复写（幂等）。
        ensure_running_agent_registered(&harness.state, "legacy-u", &info)
            .await
            .expect("重复快路径");
        assert_eq!(
            harness
                .state
                .projects
                .find_projects_by_user_id("legacy-u", &ServiceType::ComputerAgentRunner)
                .len(),
            1
        );
    }

    /// 已有真实会话登记时，快路径仍要补合成登记（与真实登记并存）：文件访问的活跃刷新
    /// 只作用于合成登记，否则持续分享不会刷新任何活跃时间。
    #[tokio::test]
    async fn fast_path_registers_synthetic_even_when_a_real_registration_exists() {
        let harness = harness_of(&Scenario {
            migrated: true,
            agent_running: true,
            ..Default::default()
        })
        .await;
        let info = harness
            .state
            .runtime()
            .get_container_info_by_identifier("chat-u", &ServiceType::ComputerAgentRunner)
            .await
            .expect("查容器")
            .expect("运行中的桩容器");
        let mut real = shared_types::ProjectAndContainerInfo::new("chat-project".to_string());
        real.set_user_id(Some("chat-u".to_string()));
        real.set_service_type(Some(ServiceType::ComputerAgentRunner));
        real.set_container(Some(info.clone()));
        harness
            .state
            .projects
            .insert("chat-project".to_string(), Arc::new(real))
            .expect("预置真实会话登记");

        ensure_running_agent_registered(&harness.state, "chat-u", &info)
            .await
            .expect("快路径补合成登记");
        let synthetic_id = shared_types::internal_wake_project_id("chat-u");
        let synthetic = harness
            .state
            .get_project(&synthetic_id)
            .expect("已有真实会话登记时也必须补合成登记");
        assert_eq!(
            synthetic
                .container_info()
                .map(|container| container.container_id)
                .as_deref(),
            Some("stub")
        );
        assert!(
            harness.state.get_project("chat-project").is_some(),
            "真实会话登记必须保留"
        );
        // 文件访问刷新合成登记活跃时间。
        let before = synthetic.last_activity();
        tokio::time::sleep(Duration::from_millis(10)).await;
        let ok = Response::builder().status(200).body(Body::empty()).unwrap();
        touch_woken_agent_after_forward(&harness.state, "chat-u", "stub", None, &ok);
        assert!(
            harness
                .state
                .get_project(&synthetic_id)
                .expect("合成登记")
                .last_activity()
                > before,
            "文件访问必须刷新合成登记活跃时间"
        );
    }

    /// 共享卷用户与已迁移独占卷用户（含唤醒的冷启动）都定位到该用户自己的用户级
    /// agent 容器；不依赖 RBD 开关（本用例直接覆盖两种卷状态下的定位/唤醒）。
    #[tokio::test]
    async fn sandbox_shared_and_migrated_users_wake_their_own_user_level_agent() {
        for migrated in [false, true] {
            let harness = harness_of(&Scenario {
                migrated,
                ..Default::default()
            })
            .await;
            let target = wake_and_verify_sandbox_agent(&harness.state, "sandbox-u1", None)
                .await
                .expect("唤醒并复核目标 agent");
            assert_eq!(target.user_id, "sandbox-u1");
            assert_eq!(target.addr, "192.0.2.1:60000");
            assert_eq!(
                target.migration_state,
                if migrated {
                    shared_types::WorkspaceMigrationState::Migrated
                } else {
                    shared_types::WorkspaceMigrationState::NotMigrated
                }
            );
            assert!(
                harness.probe.calls().iter().any(|call| call == "ensure"),
                "冷启动应经 ensure 拉起/复用用户级 agent: {:?}",
                harness.probe.calls()
            );
        }
    }

    /// 首个写请求冷唤醒时，fresh-init 的写门禁排空必须先于本请求的写准入完成
    /// （否则 ensure 会等待请求自身持有的写登记直到超时）。
    #[tokio::test]
    async fn fresh_init_ensure_drains_before_the_sandbox_write_admission() {
        let harness = harness_of(&Scenario {
            ensure_checks_write_gate: true,
            ..Default::default()
        })
        .await;
        wake_and_verify_sandbox_agent(&harness.state, "fresh-write-u", None)
            .await
            .expect("ensure 不应被请求自身写登记阻塞");
        let guard = admit_sandbox_write("fresh-write-u").expect("ensure 完成后取得写准入");
        assert!(guard.is_some());
    }

    /// 迁移门禁进行中：沙箱写请求返回可重试 503；门禁解除后可正常取得写准入。
    #[test]
    fn sandbox_write_admission_is_gated_during_migration() {
        let token = shared_types::migration_gate::begin_guarded("sandbox-gate-u")
            .expect("take migration gate");
        let refused = admit_sandbox_write("sandbox-gate-u")
            .expect_err("migration gate must reject the sandbox write");
        assert_eq!(
            refused.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        drop(token);
        let guard = admit_sandbox_write("sandbox-gate-u").expect("gate released");
        assert!(guard.is_some());
    }

    /// 主实例接入点：沙箱登记端点在 RBD/K8s 闸门之前处理；缺失用户标识直接 400，
    /// 其他路径仍按原逻辑交给后续处理（RBD 关闭时不进转发）。
    #[tokio::test]
    async fn sandbox_routes_are_handled_before_the_rbd_gate() {
        use axum::Router;
        use axum::http::{Request as AxumRequest, StatusCode};
        use tower::ServiceExt;

        let harness = harness_of(&Scenario::default()).await;
        let app = Router::new()
            .route(
                "/api/sandbox-files/list",
                axum::routing::get(|| async { "local terminal" }),
            )
            .route(
                "/api/computer/fs/roots",
                axum::routing::get(|| async { "next handler" }),
            )
            .layer(axum::middleware::from_fn_with_state(
                harness.state.clone(),
                computer_rbd_intercept,
            ));

        let response = app
            .clone()
            .oneshot(
                AxumRequest::builder()
                    .uri("/api/sandbox-files/list")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&bytes);
        assert!(
            body.contains("sandbox file requests require a locatable user"),
            "{body}"
        );

        let passthrough = app
            .oneshot(
                AxumRequest::builder()
                    .uri("/api/computer/fs/roots")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(passthrough.status(), StatusCode::OK);
    }

    /// `ContainerBasicInfo.status` 是各运行时自己的字符串：Docker 给 Docker 原生的小写
    /// `running`，K8s 经 `From<ContainerRuntimeStatus> for String` 也是小写。按字面量
    /// `"Running"` 比较会让快路径在两种运行时都永远不命中（Compose 实测：每个请求都
    /// 落到只认 kubernetes_config 的唤醒分支并返回 503）。
    #[test]
    fn running_status_matches_every_runtime_spelling() {
        for running in ["running", "Running", "RUNNING"] {
            assert!(is_running_status(running), "{running}");
        }
        for not_running in ["exited", "created", "paused", "restarting", "dead", ""] {
            assert!(!is_running_status(not_running), "{not_running}");
        }
    }

    /// 容器在跑时快路径必须能取到容器信息（不再因状态字面量误判而落到慢路径）。
    #[tokio::test]
    async fn running_agent_info_takes_the_fast_path_for_a_running_container() {
        let running = harness_of(&Scenario {
            agent_running: true,
            ..Default::default()
        })
        .await;
        let info = running_agent_info(&running.state, "fast-u")
            .await
            .expect("running stub container must be visible to the fast path");
        assert_eq!(info.container_id, "stub");

        let stopped = harness_of(&Scenario {
            agent_running: false,
            ..Default::default()
        })
        .await;
        assert!(
            running_agent_info(&stopped.state, "fast-u").await.is_none(),
            "a stopped container must fall back to the wake path"
        );
    }

    /// 唤醒 ensure 的资源限额经统一解析取得（与 /pod/ensure 同一真源）：Docker 形态
    /// 读 docker_config，不读 K8s 段——此前只认 kubernetes_config，Compose 下唤醒一律
    /// 503 "resource limits not configured"。两种运行时形态下断言都确定，不依赖本机环境。
    #[tokio::test]
    async fn wake_uses_the_runtime_aware_limit_source() {
        let harness = harness_of(&Scenario::default()).await;
        let limits = crate::service::resource_limits::resolve_resource_limits_from_config(
            &harness.state,
            &ServiceType::ComputerAgentRunner,
            None,
        )
        .expect("limit resolution must follow the runtime, never a K8s-only lookup");
        let summarize = |limits: &Option<shared_types::ServiceResourceLimits>| {
            limits.as_ref().map(|l| (l.memory, l.cpu))
        };
        // 夹具的 K8s 段给了专属限额（512MiB / 1 核），Docker 段是 AppConfig 默认值——两段
        // 取值不同，才能分辨限额到底来自哪一段。
        let k8s_section = summarize(
            &harness
                .state
                .config
                .kubernetes_config
                .as_ref()
                .and_then(|kc| kc.get_service_config(&ServiceType::ComputerAgentRunner))
                .map(|sc| sc.resource_limits.clone()),
        );
        if docker_manager::runtime_selection::RuntimeType::from_env().is_kubernetes() {
            assert_eq!(
                summarize(&limits),
                k8s_section,
                "K8s 形态应取 kubernetes_config 段的限额"
            );
        } else {
            assert_ne!(
                summarize(&limits),
                k8s_section,
                "Docker 形态只读 docker_config，不得回退到 kubernetes_config: {limits:?}"
            );
        }
        ensure_woken_agent(&harness.state, "limits-u", None)
            .await
            .expect("资源限额来源必须与当前运行时形态一致，唤醒不得被阻断");
    }

    fn header_request(uri: &str, headers: &[(&str, &str)]) -> Request {
        let mut builder = Request::builder().method("GET").uri(uri);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder.body(Body::empty()).unwrap()
    }

    /// header 规格进入 wake 的统一解析：字段优先、没带的回落配置，并经过 swap 规整。
    #[tokio::test]
    async fn wake_merges_header_resource_limits_with_config() {
        let harness = harness_of(&Scenario {
            migrated: true,
            ..Default::default()
        })
        .await;
        let baseline = crate::service::resource_limits::resolve_resource_limits_from_config(
            &harness.state,
            &ServiceType::ComputerAgentRunner,
            None,
        )
        .expect("config limits")
        .expect("fixture configures limits");

        let header_limits = shared_types::ServiceResourceLimits {
            memory: Some(8_589_934_592.0),
            cpu: Some(4.0),
            swap: Some(4_294_967_296.0),
            storage_size: Some("50Gi".to_string()),
            ephemeral_storage_limit: None,
        };
        let merged = resolve_wake_resource_limits(&harness.state, "header-u", Some(header_limits))
            .expect("merged limits")
            .expect("some limits");
        assert_eq!(merged.memory, Some(8_589_934_592.0));
        assert_eq!(merged.cpu, Some(4.0));
        assert_eq!(merged.storage_size.as_deref(), Some("50Gi"));
        assert_eq!(
            merged.swap,
            Some(17_179_869_184.0),
            "swap < memory 应规整为 memory × 2"
        );
        assert_eq!(
            merged.ephemeral_storage_limit,
            baseline.ephemeral_storage_limit
        );

        let without_header = resolve_wake_resource_limits(&harness.state, "header-u", None)
            .expect("config limits")
            .expect("some limits");
        assert_eq!(without_header.memory, baseline.memory);
        assert_eq!(without_header.cpu, baseline.cpu);
        assert_eq!(without_header.storage_size, baseline.storage_size);
    }

    #[tokio::test]
    async fn valid_header_reaches_wake_on_both_file_entry_paths() {
        for sandbox in [false, true] {
            let harness = harness_of(&Scenario {
                migrated: true,
                ..Default::default()
            })
            .await;
            let request = if sandbox {
                header_request(
                    "/api/sandbox-files/list",
                    &[
                        (shared_types::USER_ID_HEADER, "valid-header-u"),
                        (shared_types::RESOURCE_MEMORY_HEADER, "6442450944"),
                        (shared_types::RESOURCE_STORAGE_HEADER, "50Gi"),
                    ],
                )
            } else {
                header_request(
                    "/api/computer/get-file-list",
                    &[
                        (shared_types::RESOURCE_MEMORY_HEADER, "6442450944"),
                        (shared_types::RESOURCE_STORAGE_HEADER, "50Gi"),
                    ],
                )
            };
            let _outcome = tokio::time::timeout(Duration::from_secs(1), async {
                if sandbox {
                    handle_sandbox_files_request(harness.state.clone(), request).await
                } else {
                    forward_to_agent(
                        &harness.state,
                        "valid-header-u",
                        request,
                        WakePlan {
                            wake_budget: WAKE_BUDGET,
                            probe_budget: Duration::from_millis(50),
                            admission: BodyAdmission::Held,
                        },
                        None,
                    )
                    .await
                }
            })
            .await;
            assert!(
                harness.probe.calls().iter().any(|call| call == "ensure"),
                "sandbox={sandbox}: valid header must reach wake, calls={:?}",
                harness.probe.calls()
            );
        }
    }

    #[tokio::test]
    async fn parse_and_validate_resource_limit_headers_accepts_valid_and_rejects_out_of_range() {
        let valid = header_request(
            "/api/computer/get-file-list",
            &[
                ("X-Resource-Memory", "6442450944"),
                ("x-resource-cpu", "4.5"),
                ("x-resource-storage", " 100Gi "),
            ],
        );
        let limits = parse_and_validate_resource_limit_headers(&valid)
            .expect("valid headers")
            .expect("some limits");
        assert_eq!(limits.memory, Some(6_442_450_944.0));
        assert_eq!(limits.cpu, Some(4.5));
        assert_eq!(limits.storage_size.as_deref(), Some("100Gi"));

        for (header, value, expected) in [
            (
                shared_types::RESOURCE_MEMORY_HEADER,
                "abc",
                "must be a finite",
            ),
            (
                shared_types::RESOURCE_MEMORY_HEADER,
                "100000000",
                "at least 512MB",
            ),
            (
                shared_types::RESOURCE_CPU_HEADER,
                "129",
                "cannot exceed 128",
            ),
            (shared_types::RESOURCE_CPU_HEADER, "0", "greater than 0"),
            (shared_types::RESOURCE_SWAP_HEADER, "100", "at least 512MB"),
            (
                shared_types::RESOURCE_STORAGE_HEADER,
                "50Mi",
                "at least 1Gi",
            ),
        ] {
            let request = header_request("/api/computer/get-file-list", &[(header, value)]);
            let response = parse_and_validate_resource_limit_headers(&request)
                .expect_err("invalid header must be rejected");
            assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(text.contains(expected), "{header}={value}: {text}");
        }
    }

    #[tokio::test]
    async fn forward_to_agent_rejects_invalid_header_before_wake() {
        let harness = harness_of(&Scenario {
            migrated: true,
            ..Default::default()
        })
        .await;
        let request = header_request(
            "/api/computer/get-file-list",
            &[(shared_types::RESOURCE_MEMORY_HEADER, "bad")],
        );
        let response = forward_to_agent(
            &harness.state,
            "bad-header-u",
            request,
            WakePlan {
                wake_budget: WAKE_BUDGET,
                probe_budget: Duration::from_millis(50),
                admission: BodyAdmission::Held,
            },
            None,
        )
        .await;
        assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
        assert!(
            harness.probe.calls().is_empty(),
            "{:?}",
            harness.probe.calls()
        );
    }

    #[tokio::test]
    async fn sandbox_files_rejects_invalid_header_before_wake() {
        let harness = harness_of(&Scenario {
            migrated: true,
            ..Default::default()
        })
        .await;
        let request = header_request(
            "/api/sandbox-files/list",
            &[
                (shared_types::USER_ID_HEADER, "bad-sandbox-header-u"),
                (shared_types::RESOURCE_CPU_HEADER, "-1"),
            ],
        );
        let response = handle_sandbox_files_request(harness.state.clone(), request).await;
        assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
        assert!(
            harness.probe.calls().is_empty(),
            "{:?}",
            harness.probe.calls()
        );
    }
}
