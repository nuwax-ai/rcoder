//! 容器活跃状态 gRPC 查询（agent 健康检查链共享）。
//!
//! cleanup scanner 与 container_status_checker 周期任务原先各持一份
//! ~20 行逐字实现（GetContainerStatusRequest → is_active || active_tasks > 0），
//! 收敛为单一事实源。timeout 仅覆盖 RPC 本身；get_client 的覆盖由调用方
//! 按需再包外层超时（scanner 的"状态未知"语义依赖外层包裹）。

use std::sync::Arc;
use std::time::Duration;

use tokio::time;

use super::GrpcChannelPool;
use shared_types::grpc::{GetContainerStatusRequest, GetContainerStatusResponse};

/// 查询容器内 agent 活跃状态，返回完整响应（调用方各自打上下文日志）。
///
/// `pub`：http-server 的 `/computer/agent/status` 资源字段透传
/// （cpu_percent/memory_mb）复用同一事实源，避免引擎内外的逐字复制。
///
/// `expected_session_id`：可选执行身份（http-server 状态聚合传入其已确认
/// 并要报告的会话）。agent_runner 侧 registry 当前会话与其不符时不采集
/// 资源（字段缺省），保证状态与资源聚合自同一执行；引擎内既有调用方
/// （idle 判定）不关心资源，传 `None` 行为不变。
pub async fn query_container_status(
    pool: &Arc<GrpcChannelPool>,
    grpc_addr: &str,
    user_id: &str,
    project_id: &str,
    expected_session_id: Option<&str>,
    query_timeout: Duration,
) -> anyhow::Result<GetContainerStatusResponse> {
    query_container_status_with_options(
        pool,
        grpc_addr,
        user_id,
        project_id,
        expected_session_id,
        query_timeout,
        false, // 旧调用方零开销:默认不拉进程明细
    )
    .await
}

/// 资源接口向 agent 要状态时的可选项。缺省值等于"什么都不多要"。
#[derive(Debug, Clone, Copy, Default)]
pub struct ContainerStatusOptions<'a> {
    /// 可选的执行身份，见 [`query_container_status`]。
    pub expected_session_id: Option<&'a str>,
    /// 要不要容器内进程明细。false 时旧调用方零开销。
    pub include_processes: bool,
    /// 要不要工作区文件系统用量（`workspace_disk`）。缺省 false：活跃性探测、
    /// 孤儿对账这些内部调用不填，不承担采样的等待。
    pub include_workspace_disk: bool,
}

impl ContainerStatusOptions<'_> {
    /// 只多要进程明细，其余保持缺省。
    const fn with_processes(include_processes: bool) -> Self {
        Self {
            expected_session_id: None,
            include_processes,
            include_workspace_disk: false,
        }
    }
}

/// 带进程明细选项的查询(include_processes=true 时响应携带容器内进程明细)。
///
/// 磁盘采样固定不要求。要磁盘的调用方走 [`query_container_status_for_resources`]。
pub async fn query_container_status_with_options(
    pool: &Arc<GrpcChannelPool>,
    grpc_addr: &str,
    user_id: &str,
    project_id: &str,
    expected_session_id: Option<&str>,
    query_timeout: Duration,
    include_processes: bool,
) -> anyhow::Result<GetContainerStatusResponse> {
    let options = ContainerStatusOptions {
        expected_session_id,
        ..ContainerStatusOptions::with_processes(include_processes)
    };
    query_container_status_for_resources(
        pool,
        grpc_addr,
        user_id,
        project_id,
        query_timeout,
        options,
    )
    .await
}

/// 组装发给 agent 的请求。单独拿出来是为了能对着它断言"谁要了什么"。
fn status_request(
    user_id: &str,
    project_id: &str,
    options: ContainerStatusOptions<'_>,
) -> GetContainerStatusRequest {
    GetContainerStatusRequest {
        user_id: user_id.to_string(),
        project_id: project_id.to_string(),
        expected_session_id: options.expected_session_id.map(str::to_owned),
        include_processes: Some(options.include_processes),
        include_workspace_disk: Some(options.include_workspace_disk),
    }
}

/// 资源接口用的查询：进程明细和工作区磁盘都按 `options` 向 agent 声明。
pub async fn query_container_status_for_resources(
    pool: &Arc<GrpcChannelPool>,
    grpc_addr: &str,
    user_id: &str,
    project_id: &str,
    query_timeout: Duration,
    options: ContainerStatusOptions<'_>,
) -> anyhow::Result<GetContainerStatusResponse> {
    let mut client = pool.get_client(grpc_addr).await?;
    let request = tonic::Request::new(status_request(user_id, project_id, options));
    let response = time::timeout(query_timeout, client.get_container_status(request)).await??;
    Ok(response.into_inner())
}

/// 活跃判定（与 gRPC 响应字段语义绑定的单一事实源）：
/// 有活跃任务或 agent 自报 is_active 即视为活跃（不应清理）。
pub(crate) fn is_agent_active(status: &GetContainerStatusResponse) -> bool {
    status.is_active || status.active_tasks > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 内部探测走的入口：不拉进程明细，也不要求磁盘采样。活跃性探测、孤儿对账、
    /// 空闲清理都靠这条路径，agent 不能为它们多花一次采样的时间。
    #[test]
    fn internal_probes_never_ask_for_a_disk_sample() {
        let request = status_request("u_1", "p_1", ContainerStatusOptions::default());
        assert_eq!(request.include_workspace_disk, Some(false));
        assert_eq!(request.include_processes, Some(false));
        assert_eq!(request.expected_session_id, None);
    }

    /// 只要进程明细的入口同样不要磁盘：磁盘只能由资源接口显式要求。
    #[test]
    fn asking_for_processes_does_not_turn_on_the_disk_sample() {
        let request = status_request("u_1", "p_1", ContainerStatusOptions::with_processes(true));
        assert_eq!(request.include_processes, Some(true));
        assert_eq!(request.include_workspace_disk, Some(false));
    }

    /// 资源接口显式要求时，两个开关互不影响——关掉进程明细也还能要磁盘。
    #[test]
    fn the_resource_endpoints_control_processes_and_disk_independently() {
        let request = status_request(
            "u_1",
            "p_1",
            ContainerStatusOptions {
                expected_session_id: Some("session-1"),
                include_processes: false,
                include_workspace_disk: true,
            },
        );
        assert_eq!(request.include_processes, Some(false));
        assert_eq!(request.include_workspace_disk, Some(true));
        assert_eq!(request.expected_session_id.as_deref(), Some("session-1"));
    }
}
