//! Prometheus 指标模块
//!
//! 提供 Prometheus 指标的定义、记录和导出功能。
//! 使用 `metrics` crate 作为 facade，`metrics-exporter-prometheus` 作为后端。

use metrics::{
    Unit, counter, describe_counter, describe_gauge, describe_histogram, gauge, histogram,
};
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use std::time::Duration;
use thiserror::Error;
use tracing::info;

/// Telemetry 模块错误类型
#[derive(Error, Debug)]
pub enum TelemetryError {
    /// Prometheus recorder 安装失败
    #[error("Failed to install Prometheus recorder: {0}")]
    PrometheusInstall(String),
}

// ============= 指标名称常量 =============

/// HTTP 请求总数
pub const HTTP_REQUESTS_TOTAL: &str = "http_requests_total";
/// HTTP 请求耗时
pub const HTTP_REQUEST_DURATION_SECONDS: &str = "http_request_duration_seconds";

/// gRPC 请求总数
pub const GRPC_REQUESTS_TOTAL: &str = "grpc_requests_total";
/// gRPC 请求耗时
pub const GRPC_REQUEST_DURATION_SECONDS: &str = "grpc_request_duration_seconds";

/// Agent 任务总数
pub const AGENT_TASKS_TOTAL: &str = "agent_tasks_total";
/// Agent 任务耗时
pub const AGENT_TASK_DURATION_SECONDS: &str = "agent_task_duration_seconds";
/// 活跃任务数
pub const AGENT_ACTIVE_TASKS: &str = "agent_active_tasks";

/// 容器操作总数（op=ensure/create/destroy，result=ok/fail）
pub const CONTAINER_OPS_TOTAL: &str = "container_ops_total";
// 沙箱镜像追平（/computer/pod/restart-all）
pub const SANDBOX_RECONCILE_STALE: &str = "sandbox_reconcile_stale";
pub const SANDBOX_RECONCILE_RUNNING: &str = "sandbox_reconcile_running";
pub const SANDBOX_RECONCILE_LAST_RUN_TIMESTAMP_SECONDS: &str =
    "sandbox_reconcile_last_run_timestamp_seconds";
pub const SANDBOX_RECONCILE_LAST_RUN_STATUS: &str = "sandbox_reconcile_last_run_status";
/// 操作状态的全集。`last_run_status` 按它整体重设，旧状态的 1 会被清掉。
pub const SANDBOX_RECONCILE_STATUSES: [&str; 6] = [
    "planned",
    "running",
    "succeeded",
    "failed",
    "incomplete",
    "interrupted",
];
/// 容器 ensure（就绪/唤醒/创建）端到端耗时——chat 冷启动观测核心指标
pub const CONTAINER_ENSURE_DURATION_SECONDS: &str = "container_ensure_duration_seconds";
/// 恢复持续失败的 UserApp 操作数（恢复扫描器每次任务结果后整体重设）。
/// 持续非零说明有操作既恢复不了又没人收束，其 app 被受理槽位围栏。
pub const USERAPP_RECOVERY_FAILING: &str = "userapp_recovery_failing_operations";
/// SSE 在线订阅数（客户端连接 gauge，连接建立 +1 / 断开 -1）
pub const SSE_ACTIVE_SUBSCRIPTIONS: &str = "sse_active_subscriptions";
/// SSE 订阅持续时长（sse_subscribe span 整个生命周期，SpanMetricsLayer 记录）
pub const SSE_SUBSCRIPTION_DURATION_SECONDS: &str = "sse_subscription_duration_seconds";

// ============= 初始化 =============

/// Initializing Prometheus 指标系统
///
/// 安装 Prometheus recorder 并返回 handle，用于渲染指标。
///
/// # Returns
///
/// 返回 `PrometheusHandle`，可通过 `render()` 方法获取 Prometheus 格式的指标文本。
///
/// # Errors
///
/// 如果 Prometheus recorder 安装失败，返回 `TelemetryError::PrometheusInstall`。
///
/// # Example
///
/// ```no_run
/// use rcoder_telemetry::prometheus::init_prometheus;
///
/// let handle = init_prometheus().expect("Failed to init prometheus");
/// let metrics_text = handle.render();
/// println!("{}", metrics_text);
/// ```
pub fn init_prometheus() -> Result<PrometheusHandle, TelemetryError> {
    let handle = PrometheusBuilder::new()
        .install_recorder()
        .map_err(|e| TelemetryError::PrometheusInstall(e.to_string()))?;

    // 注册指标描述
    register_metric_descriptions();

    info!("[Prometheus] Metrics system initialization completed");

    Ok(handle)
}

/// 注册指标描述（元数据）
fn register_metric_descriptions() {
    // HTTP 指标
    describe_counter!(
        HTTP_REQUESTS_TOTAL,
        Unit::Count,
        "Total number of HTTP requests"
    );
    describe_histogram!(
        HTTP_REQUEST_DURATION_SECONDS,
        Unit::Seconds,
        "HTTP request duration in seconds"
    );

    // gRPC 指标
    describe_counter!(
        GRPC_REQUESTS_TOTAL,
        Unit::Count,
        "Total number of gRPC requests"
    );
    describe_histogram!(
        GRPC_REQUEST_DURATION_SECONDS,
        Unit::Seconds,
        "gRPC request duration in seconds"
    );

    // Agent 指标
    describe_counter!(
        AGENT_TASKS_TOTAL,
        Unit::Count,
        "Total number of agent tasks"
    );
    describe_histogram!(
        AGENT_TASK_DURATION_SECONDS,
        Unit::Seconds,
        "Agent task duration in seconds"
    );
    describe_gauge!(
        AGENT_ACTIVE_TASKS,
        Unit::Count,
        "Current number of active agent tasks"
    );

    // 容器操作指标
    describe_counter!(
        CONTAINER_OPS_TOTAL,
        Unit::Count,
        "Total number of container operations"
    );
    describe_gauge!(
        SANDBOX_RECONCILE_STALE,
        Unit::Count,
        "Sandboxes still running an image behind the platform image (last inventory)"
    );
    describe_gauge!(
        SANDBOX_RECONCILE_RUNNING,
        Unit::Count,
        "1 while an image reconcile execution is running"
    );
    describe_gauge!(
        SANDBOX_RECONCILE_LAST_RUN_TIMESTAMP_SECONDS,
        Unit::Seconds,
        "Unix time of the last image reconcile operation update"
    );
    describe_gauge!(
        SANDBOX_RECONCILE_LAST_RUN_STATUS,
        Unit::Count,
        "1 for the status of the last image reconcile operation, 0 for the others"
    );
    describe_histogram!(
        CONTAINER_ENSURE_DURATION_SECONDS,
        Unit::Seconds,
        "Container ensure (ready/wake/create) end-to-end duration"
    );

    // SSE 订阅指标
    describe_gauge!(
        SSE_ACTIVE_SUBSCRIPTIONS,
        Unit::Count,
        "Current number of active SSE client subscriptions"
    );
    describe_histogram!(
        SSE_SUBSCRIPTION_DURATION_SECONDS,
        Unit::Seconds,
        "SSE subscription lifetime duration (sse_subscribe span)"
    );

    // UserApp 恢复指标
    describe_gauge!(
        USERAPP_RECOVERY_FAILING,
        Unit::Count,
        "UserApp operations whose recovery keeps failing (their app stays fenced)"
    );
}

// ============= HTTP 指标 =============

/// 记录 HTTP 请求
///
/// # Arguments
///
/// * `method` - HTTP 方法（GET, POST 等）
/// * `path` - 请求路径
/// * `status` - 响应状态码
pub fn record_http_request(method: &str, path: &str, status: u16) {
    counter!(
        HTTP_REQUESTS_TOTAL,
        "method" => method.to_string(),
        "path" => path.to_string(),
        "status" => status.to_string()
    )
    .increment(1);
}

/// 记录 HTTP 请求耗时
///
/// # Arguments
///
/// * `method` - HTTP 方法
/// * `path` - 请求路径
/// * `duration` - 请求耗时
pub fn record_http_duration(method: &str, path: &str, duration: Duration) {
    histogram!(
        HTTP_REQUEST_DURATION_SECONDS,
        "method" => method.to_string(),
        "path" => path.to_string()
    )
    .record(duration.as_secs_f64());
}

// ============= gRPC 指标 =============

/// 记录 gRPC 请求
///
/// # Arguments
///
/// * `method` - gRPC 方法名（如 "Chat", "SubscribeProgress"）
/// * `status` - 状态（"ok", "error"）
pub fn record_grpc_request(method: &str, status: &str) {
    counter!(
        GRPC_REQUESTS_TOTAL,
        "method" => method.to_string(),
        "status" => status.to_string()
    )
    .increment(1);
}

/// 记录 gRPC 请求耗时
///
/// # Arguments
///
/// * `method` - gRPC 方法名
/// * `duration` - 请求耗时
pub fn record_grpc_duration(method: &str, duration: Duration) {
    histogram!(
        GRPC_REQUEST_DURATION_SECONDS,
        "method" => method.to_string()
    )
    .record(duration.as_secs_f64());
}

// ============= Agent 指标 =============

/// 记录 Agent 任务
///
/// # Arguments
///
/// * `project_id` - 项目 ID
/// * `status` - 任务状态（"success", "error", "timeout"）
pub fn record_agent_task(project_id: &str, status: &str) {
    counter!(
        AGENT_TASKS_TOTAL,
        "project_id" => project_id.to_string(),
        "status" => status.to_string()
    )
    .increment(1);
}

/// 记录 Agent 任务耗时
///
/// # Arguments
///
/// * `project_id` - 项目 ID
/// * `duration` - 任务耗时
pub fn record_agent_task_duration(project_id: &str, duration: Duration) {
    histogram!(
        AGENT_TASK_DURATION_SECONDS,
        "project_id" => project_id.to_string()
    )
    .record(duration.as_secs_f64());
}

/// 设置活跃任务数
///
/// # Arguments
///
/// * `count` - 当前活跃任务数
pub fn set_active_tasks(count: u64) {
    gauge!(AGENT_ACTIVE_TASKS).set(count as f64);
}

/// 增加活跃任务数
pub fn inc_active_tasks() {
    gauge!(AGENT_ACTIVE_TASKS).increment(1.0);
}

/// 减少活跃任务数
pub fn dec_active_tasks() {
    gauge!(AGENT_ACTIVE_TASKS).decrement(1.0);
}

// ============= 容器操作指标 =============

/// 记录容器操作结果（op=ensure/create/destroy，result=ok/fail）
pub fn record_container_op(op: &str, result: &str) {
    counter!(
        CONTAINER_OPS_TOTAL,
        "op" => op.to_string(),
        "result" => result.to_string()
    )
    .increment(1);
}

// ============= 沙箱镜像追平指标 =============

/// 恢复持续失败的 UserApp 操作数。每次任务结果后整体重设；恢复成功即离开计数。
pub fn set_userapp_recovery_failing(count: u64) {
    gauge!(USERAPP_RECOVERY_FAILING).set(count as f64);
}

/// 镜像落后且在运行的沙箱数。每次盘点后整体重设。
pub fn set_sandbox_reconcile_stale(count: u64) {
    gauge!(SANDBOX_RECONCILE_STALE).set(count as f64);
}

/// 是否有追平正在执行。
pub fn set_sandbox_reconcile_running(running: bool) {
    gauge!(SANDBOX_RECONCILE_RUNNING).set(u8::from(running) as f64);
}

/// 最近一次操作的状态和时间。传入的 `status` 必须是
/// [`SANDBOX_RECONCILE_STATUSES`] 之一，否则不改指标。
pub fn record_sandbox_reconcile_run(status: &str, at: std::time::SystemTime) {
    if !SANDBOX_RECONCILE_STATUSES.contains(&status) {
        return;
    }
    let seconds = at
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as f64)
        .unwrap_or(0.0);
    gauge!(SANDBOX_RECONCILE_LAST_RUN_TIMESTAMP_SECONDS).set(seconds);
    for known in SANDBOX_RECONCILE_STATUSES {
        gauge!(SANDBOX_RECONCILE_LAST_RUN_STATUS, "status" => known.to_string())
            .set(u8::from(known == status) as f64);
    }
}

// ============= SSE 订阅指标 =============

/// SSE 订阅 +1（客户端连接建立时调用）
pub fn inc_sse_subscription() {
    gauge!(SSE_ACTIVE_SUBSCRIPTIONS).increment(1.0);
}

/// SSE 订阅 -1（客户端断开/流结束时调用；RAII guard 保证调用）
pub fn dec_sse_subscription() {
    gauge!(SSE_ACTIVE_SUBSCRIPTIONS).decrement(1.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    // 注意：这些测试需要先初始化 metrics recorder
    // 在实际测试中，可能需要使用 mock recorder

    #[test]
    fn test_metric_names() {
        assert_eq!(HTTP_REQUESTS_TOTAL, "http_requests_total");
        assert_eq!(GRPC_REQUESTS_TOTAL, "grpc_requests_total");
        assert_eq!(AGENT_ACTIVE_TASKS, "agent_active_tasks");
    }
}
