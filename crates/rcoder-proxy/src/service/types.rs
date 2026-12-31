//! 类型定义模块
//!
//! 包含代理服务使用的所有类型定义、常量和指标统计结构。

use dashmap::DashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

/// 每端口指标统计
pub struct PerPortMetrics {
    pub requests: AtomicU64,
    pub successes: AtomicU64,
    pub failures: AtomicU64,
    pub total_response_time_ns: AtomicU64,
}

impl Default for PerPortMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl PerPortMetrics {
    pub fn new() -> Self {
        Self {
            requests: AtomicU64::new(0),
            successes: AtomicU64::new(0),
            failures: AtomicU64::new(0),
            total_response_time_ns: AtomicU64::new(0),
        }
    }
}

/// 端口指标快照
pub struct PortSnapshot {
    pub port: u16,
    pub requests: u64,
    pub successes: u64,
    pub failures: u64,
    pub total_response_time_ns: u64,
}

/// 代理指标统计
pub struct ProxyMetrics {
    pub total_requests: AtomicU64,
    pub total_responses: AtomicU64,
    pub successful_responses: AtomicU64,
    pub failed_responses: AtomicU64,
    pub total_response_time_ns: AtomicU64,
    // 每端口统计（使用 DashMap 避免死锁和 TOCTOU 竞态）
    port_map: DashMap<u16, Arc<PerPortMetrics>>,
    // 活跃连接数（请求进行中）
    pub active_connections: AtomicU64,
    /// 已按预期客户端断开降级的下游 ConnectionClosed 计数（有界 counter：
    /// 单调 u64，不按用户/项目/operation ID 展开标签）。日志采样节奏由
    /// [`Self::note_client_disconnected`] 决定（首条 + 每 100 条采样）。
    pub client_disconnected_suppressed: AtomicU64,
    /// UserApp app/dbx 客户端在响应头建立前取消的计数。每次取消仍完整
    /// 输出 ERROR；该 counter 只用于诊断，不控制采样或日志级别。
    pub client_cancelled_before_response: AtomicU64,
}

impl Default for ProxyMetrics {
    fn default() -> Self {
        Self {
            total_requests: AtomicU64::new(0),
            total_responses: AtomicU64::new(0),
            successful_responses: AtomicU64::new(0),
            failed_responses: AtomicU64::new(0),
            total_response_time_ns: AtomicU64::new(0),
            port_map: DashMap::new(),
            active_connections: AtomicU64::new(0),
            client_disconnected_suppressed: AtomicU64::new(0),
            client_cancelled_before_response: AtomicU64::new(0),
        }
    }
}

impl ProxyMetrics {
    pub fn record_request(&self) {
        self.total_requests.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_request_port(&self, port: u16) {
        let arc = self.get_or_create_port_metrics(port);
        arc.requests.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_response(&self, status_text: &str, duration: std::time::Duration) {
        self.total_responses.fetch_add(1, Ordering::Relaxed);
        self.total_response_time_ns.fetch_add(
            duration.as_nanos().min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
        // 粗略判断成功：2xx
        let is_success = status_text.starts_with('2');
        if is_success {
            self.successful_responses.fetch_add(1, Ordering::Relaxed);
        } else {
            self.failed_responses.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn record_response_port(
        &self,
        port: u16,
        status_text: &str,
        duration: std::time::Duration,
    ) {
        let arc = self.get_or_create_port_metrics(port);
        arc.total_response_time_ns.fetch_add(
            duration.as_nanos().min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
        let is_success = status_text.starts_with('2');
        if is_success {
            arc.successes.fetch_add(1, Ordering::Relaxed);
        } else {
            arc.failures.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn avg_response_time_ms(&self) -> f64 {
        let total_resp = self.total_responses.load(Ordering::Relaxed);
        if total_resp == 0 {
            0.0
        } else {
            let ns = self.total_response_time_ns.load(Ordering::Relaxed);
            (ns as f64) / 1_000_000.0 / (total_resp as f64)
        }
    }

    pub fn inc_active(&self) {
        self.active_connections.fetch_add(1, Ordering::Relaxed);
    }

    pub fn dec_active(&self) {
        // 饱和减
        let mut current = self.active_connections.load(Ordering::Relaxed);
        while current > 0 {
            let res = self.active_connections.compare_exchange(
                current,
                current - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
            match res {
                Ok(_) => break,
                Err(new_cur) => current = new_cur,
            }
        }
    }

    pub fn active(&self) -> u64 {
        self.active_connections.load(Ordering::Relaxed)
    }

    /// 记录一次按预期客户端断开降级的下游断开，返回本次是否采样输出
    /// 常规 info 摘要（首条 + 每 100 条；其余仅 debug 级）。
    pub fn note_client_disconnected(&self) -> bool {
        let count = self
            .client_disconnected_suppressed
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        count == 1 || count.is_multiple_of(100)
    }

    /// 记录一次 UserApp 客户端在响应头建立前取消。返回累计次数，仅用于
    /// 结构化 ERROR 的诊断字段；不采样、不改变日志级别。
    pub fn note_client_cancelled_before_response(&self) -> u64 {
        self.client_cancelled_before_response
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }

    /// 获取或创建端口指标
    ///
    /// 使用 DashMap entry API 实现，避免 TOCTOU 竞态条件
    fn get_or_create_port_metrics(&self, port: u16) -> Arc<PerPortMetrics> {
        if let Some(metrics) = self.port_map.get(&port) {
            return Arc::clone(metrics.value());
        }
        self.port_map
            .entry(port)
            .or_insert_with(|| Arc::new(PerPortMetrics::new()))
            .clone()
    }

    /// 获取端口指标快照
    pub fn port_snapshots(&self) -> Vec<PortSnapshot> {
        self.port_map
            .iter()
            .map(|entry| {
                let port = *entry.key();
                let m = entry.value();
                PortSnapshot {
                    port,
                    requests: m.requests.load(Ordering::Relaxed),
                    successes: m.successes.load(Ordering::Relaxed),
                    failures: m.failures.load(Ordering::Relaxed),
                    total_response_time_ns: m.total_response_time_ns.load(Ordering::Relaxed),
                }
            })
            .collect()
    }
}

/// 健康状态枚举
#[derive(Clone, Copy, Debug)]
pub enum HealthState {
    Healthy,
    Unhealthy,
    Timeout,
}

impl HealthState {
    pub fn as_str(&self) -> &'static str {
        match self {
            HealthState::Healthy => "healthy",
            HealthState::Unhealthy => "unhealthy",
            HealthState::Timeout => "timeout",
        }
    }
}

/// 健康信息
#[derive(Clone, Debug)]
pub struct HealthInfo {
    pub status: HealthState,
    pub last_check: SystemTime,
}

/// 请求追踪上下文
/// 连接恢复的目标阶段——两阶段恢复语义不同：
/// - `Prod`：走 wake control（应用流量 stopped/starting 等待拉起；工具族仅
///   stopped 拉起，starting 不等待直接重用运行中 Pod；工具族唤醒失败后运行
///   容器已经在时同样直接重用，连不上再按唤醒失败收尾）；
/// - `Dev`：无唤醒语义（流量只 ensure 容器，服务编排由显式操作驱动），
///   仅重解析地址 + 等待端口就绪。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectRecoveryStage {
    Dev,
    Prod,
}

impl ConnectRecoveryStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dev => shared_types::UserappStage::Dev.as_str(),
            Self::Prod => shared_types::UserappStage::Prod.as_str(),
        }
    }
}

/// UserApp 连接恢复上下文（dev/prod 共用结构，按 [`ConnectRecoveryStage`]
/// 分支恢复行为）：拒连/超时在 deadline 内重试；上游建连成功即清除。
#[derive(Clone)]
pub struct AppConnectRecovery {
    pub app_id: String,
    pub stage: ConnectRecoveryStage,
    pub deadline: tokio::time::Instant,
    pub retry_requested: bool,
    /// prod：首次重试前核对集群真实运行态（wake）；dev 恒 true（无该环节）。
    pub runtime_checked: bool,
    pub unavailable_response: bool,
    /// dev 失败分档证据（V2-08：等待期内提前采集，终局只读不再加管理面
    /// 等待）：app-cli 业务快照状态，Starting → starting 文案，其余/无 →
    /// Generic。操作 kind 白名单级证据随 P1 的 app-cli 快照扩展收窄。
    pub dev_evidence_status: Option<shared_types::UserAppReadinessStatus>,
    /// 工具族唤醒没等到就绪、改走直连时留下的原唤醒失败：请求最终没连上就按它
    /// 收尾；连上即随本上下文丢弃。
    pub deferred_wake_failure: Option<shared_types::WakeFailure>,
}

/// UserApp app 代理路由上下文（URI 改写前捕获；失败出口/响应阶段读取，
/// 不再从改写后的 `/` 猜测路由）。
#[derive(Debug, Clone)]
pub struct UserAppRouteCtx {
    pub app_id: String,
    pub stage: shared_types::UserappStage,
}

#[derive(Clone)]
pub struct TrackingCtx {
    pub start: std::time::Instant,
    pub target_port: Option<u16>,
    /// VNC 目标 IP（用于 VNC WebSocket 代理）
    pub vnc_target_ip: Option<String>,
    /// 上游目标主机（用于日志）
    pub upstream_host: Option<String>,
    /// 是否使用 TLS
    pub use_tls: bool,
    /// 连接协议（HTTP/1.1 或 HTTP/2）
    pub http_version: Option<String>,
    /// 连接是否被重用
    pub connection_reused: bool,
    /// API 代理服务名称（用于错误响应体日志）
    pub api_service_name: Option<String>,
    /// 上游响应状态码（用于判断是否需要捕获错误响应体）
    pub upstream_status: Option<u16>,
    /// 错误响应体缓冲（仅在 4xx/5xx 时收集）
    pub error_body_buf: Vec<u8>,
    /// 预览路由覆盖上游（跨 Pod 转发=宿主 Pod:peer_api_port；
    /// 宿主侧 internal 路由=127.0.0.1:vite_port）。None=非预览路径。
    /// 由 upstream_peer 阶段的 resolve_route 决策写入（pingora 阶段序
    /// upstream_peer 先于 upstream_request_filter——决策必须发生在 peer
    /// 选择时，否则非宿主副本在连接 127.0.0.1:vite_port 时即失败）。
    pub preview_peer: Option<(String, u16)>,
    /// 预览跨 Pod 转发的路径重写要素 (instance_id, preview_port)——与
    /// preview_peer 同点（upstream_peer 阶段）产出，upstream_request_filter
    /// 阶段消费为 `/internal/preview-forward/{instance}/{port}{path}` + 令牌头。
    /// 用 `take()` 一次性消费（request 阶段不再 load slot 二次读取令牌）。
    pub preview_rewrite: Option<(String, u16)>,
    /// 预览内部令牌——peer 阶段从 deps 取出写入，request 阶段直接消费
    /// （避免 ArcSwap 二次 load；token 与决策同批次、同值保证一致性）。
    pub preview_internal_token: Option<String>,
    /// 预览转发校验已过的 vite 端口（internal/preview-forward 路由用，
    /// request_filter 校验通过后记录，后续阶段免重复校验）。
    pub preview_forward_port: Option<u16>,
    /// 预览跨 Pod 转发的原始入口端口（`/proxy/{port}`；宿主 410 后失效缓存用）。
    pub preview_origin_port: Option<u16>,
    /// UserApp app 代理路由（request_filter 阶段捕获；错误页/来源识别只覆盖该域）
    pub userapp_route: Option<UserAppRouteCtx>,
    /// DBX 代理路由（request_filter 阶段捕获）；仅用于客户端取消诊断，
    /// 不复用 app 错误页/唤醒语义。
    pub dbx_route: Option<UserAppRouteCtx>,
    /// 已知流式路由标记（request_filter 阶段捕获）：`"app"`（UserApp app
    /// dev/prod 预览，含 HMR/WS/SSE）或 `"dbx"`（数据库流式接口——生产
    /// 431 条 Downstream ConnectionClosed 的来源族）。客户端断开日志分类
    /// （suppress_error_log）只对带本标记的路由生效；其余路由保持完整
    /// ERROR 可诊断性。
    pub streaming_route: Option<&'static str>,
    /// Captured wake failure; later readiness advice must not replace its identity.
    pub wake_failure: Option<shared_types::WakeFailure>,
    /// Request-scoped x-resource-* limits parsed from a Prod UserApp proxy
    /// request; applied only when this request causes a(same-flight) wake.
    pub wake_resource_limits: Option<shared_types::ServiceResourceLimits>,
    /// Fresh UID-rechecked evidence; never copied from the advisor TTL cache.
    pub failure_hint: Option<crate::error_page::UserAppProxyFailureHint>,
    pub fresh_failure_evidence: bool,
    pub failure_hint_at: Option<tokio::time::Instant>,
    /// 已确认来源的 Pingap 自产错误正文替换（response_filter 决定；body filter
    /// 首块输出新正文并丢弃原错误体，不拼接）。None = 不替换。
    pub replace_error_body: Option<bytes::Bytes>,
    /// 替换正文是否已输出（body filter 只发一次）
    pub error_replacement_emitted: bool,
    /// Request-scoped deadline and retry state for prod UserApp connections.
    pub app_connect_recovery: Option<AppConnectRecovery>,
    /// Keep prod app request counting stable across retries, including route failures.
    pub prod_request_recorded: bool,
    /// Only one handler metric increment and active gauge increment per request.
    pub prod_metrics_counted: bool,
    /// dev 族同款守卫：连接恢复的重试/周期重解析会重跑 upstream handler，
    /// 请求计数与活跃 gauge 每请求只计一次。
    pub dev_request_recorded: bool,
    pub dev_metrics_counted: bool,
}

impl Default for TrackingCtx {
    fn default() -> Self {
        Self::new()
    }
}

impl TrackingCtx {
    pub fn new() -> Self {
        Self {
            start: std::time::Instant::now(),
            userapp_route: None,
            dbx_route: None,
            streaming_route: None,
            wake_failure: None,
            wake_resource_limits: None,
            failure_hint: None,
            fresh_failure_evidence: false,
            failure_hint_at: None,
            replace_error_body: None,
            error_replacement_emitted: false,
            target_port: None,
            vnc_target_ip: None,
            upstream_host: None,
            use_tls: false,
            http_version: None,
            connection_reused: false,
            api_service_name: None,
            upstream_status: None,
            error_body_buf: Vec::new(),
            preview_peer: None,
            preview_rewrite: None,
            preview_internal_token: None,
            preview_forward_port: None,
            preview_origin_port: None,
            app_connect_recovery: None,
            prod_request_recorded: false,
            prod_metrics_counted: false,
            dev_request_recorded: false,
            dev_metrics_counted: false,
        }
    }
}

// ============================================================================
// 端口常量
// ============================================================================

/// 音频服务端口（rcoder-proxy 专用，shared_types 未定义）。容器形态代理直连
/// pod IP，不经 Service；deploy-host 宿主机形态经发布端口 / Service nodePort
/// 拨上游，对应清单里要有这两个端口（`docker_manager::deploy_host_ports` 另有同名常量）。
pub const AUDIO_HTTP_PORT: u16 = 6090; // 音频静态文件服务
pub const AUDIO_WS_PORT: u16 = 6089; // 音频 WebSocket 流

// 注：跨 crate 共享的端口常量（NOVNC_PORT、WS_TERMINAL_PORT、TTYD_PORT、IME_PORT 等）
// 统一定义在 `shared_types::constants`，本 crate 直接引用，不在本地重复定义。
// （IME_PORT 已提升 shared_types——K8s Service 端口清单消费同值。）

/// 预览路由依赖（rcoder 装配后经 ArcSwap 槽回填；None 槽=预览路由未启用）。
///
/// rcoder 主进程装配协调器晚于 Pingora 启动——与 dev_ensure/app_runtime_ip
/// 槽同款回填模式（PortProxy 与 PingoraProxyService 共享同一 Arc）。
pub struct PreviewRouteDeps {
    pub coordination: Arc<dyn shared_types::PreviewCoordination>,
    /// 对等副本主 API 端口（跨 Pod stop/verify/log 派发 → axum 内部端点）。
    pub peer_api_port: u16,
    /// 对等副本 Pingora 代理端口（跨 Pod 预览转发 `/internal/preview-forward`
    /// 的宿主面——该路由注册在 Pingora 路由表，非 axum 主 API）。
    pub peer_proxy_port: u16,
    /// 内部令牌（转发 hop 注入；宿主侧校验，不符 404）。
    pub internal_token: String,
}
