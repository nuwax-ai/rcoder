//! 配置子段定义（从 config/mod.rs 拆出——AppConfig 的嵌套子 struct 群）。
//!
//! 各子段与其私有 serde default fn **整体同档**（字段级 `#[serde(default = "...")]`
//! 绑定不因拆分变化）；DockerConfig 的镜像选择/校验方法群（四级兜底）随 struct 同档。

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthCheckConfig {
    /// 是否启用健康检查
    pub enabled: bool,
    /// 检查间隔（秒）
    pub interval_seconds: u64,
    /// 超时时间（秒）
    pub timeout_seconds: u64,
    /// 健康阈值
    pub healthy_threshold: u32,
    /// 不健康阈值
    pub unhealthy_threshold: u32,
}

impl Default for HealthCheckConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_seconds: 5,
            timeout_seconds: 1,
            healthy_threshold: 2,
            unhealthy_threshold: 3,
        }
    }
}

/// 代理 HTTP 客户端配置（用于协议转换时连接上游 API）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyHttpClientConfig {
    /// 请求超时（秒），默认 600（10 分钟，AI 请求可能很长）
    #[serde(default = "default_http_request_timeout_seconds")]
    pub request_timeout_seconds: u64,
    /// 连接建立超时（秒），默认 10
    #[serde(default = "default_http_connect_timeout_seconds")]
    pub connect_timeout_seconds: u64,
    /// 连接池空闲超时（秒），默认 90
    #[serde(default = "default_http_pool_idle_timeout_seconds")]
    pub pool_idle_timeout_seconds: u64,
}

fn default_http_request_timeout_seconds() -> u64 {
    600
}
fn default_http_connect_timeout_seconds() -> u64 {
    10
}
fn default_http_pool_idle_timeout_seconds() -> u64 {
    90
}

impl Default for ProxyHttpClientConfig {
    fn default() -> Self {
        Self {
            request_timeout_seconds: 600,
            connect_timeout_seconds: 10,
            pool_idle_timeout_seconds: 90,
        }
    }
}

/// 反向代理配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyConfig {
    /// 代理服务监听端口
    pub listen_port: u16,
    /// 默认后端服务端口
    pub default_backend_port: u16,
    /// 后端服务主机地址
    pub backend_host: String,
    /// 端口参数名称
    pub port_param: String,
    /// 健康检查配置
    pub health_check: HealthCheckConfig,
    /// HTTP 客户端配置（用于协议转换时连接上游 API）
    #[serde(default)]
    pub http_client: ProxyHttpClientConfig,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            listen_port: 8088,
            default_backend_port: 8086,
            backend_host: "127.0.0.1".to_string(),
            port_param: "port".to_string(),
            health_check: HealthCheckConfig::default(),
            http_client: ProxyHttpClientConfig::default(),
        }
    }
}

/// 日志清理配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogCleanupConfig {
    /// 日志目录路径
    #[serde(default = "default_log_dir")]
    pub log_dir: String,
    /// 日志保留天数，默认10天
    #[serde(default = "default_log_retention_days")]
    pub log_retention_days: u64,
    /// 日志清理的周期（秒），默认 86400 秒（1 天）。日志清理任务每隔一个清扫间隔检查一次是否
    /// 到期；设为 0 表示每次检查都运行。
    #[serde(default = "default_log_cleanup_interval_seconds")]
    pub cleanup_interval_seconds: u64,
}

fn default_log_dir() -> String {
    shared_types::paths::CONTAINER_LOG_ROOT.to_string()
}

fn default_log_retention_days() -> u64 {
    10
}

fn default_log_cleanup_interval_seconds() -> u64 {
    24 * 60 * 60
}

impl Default for LogCleanupConfig {
    fn default() -> Self {
        Self {
            log_dir: default_log_dir(),
            log_retention_days: default_log_retention_days(),
            cleanup_interval_seconds: default_log_cleanup_interval_seconds(),
        }
    }
}

/// 容器清理配置（配置文件格式，使用秒作为单位）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrphanReconcileMode {
    /// Record runtime resources without issuing cleanup writes.
    Observe,
    /// Retire only empty, unreferenced, precisely captured managed resources.
    #[default]
    Reclaim,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanupConfigSettings {
    /// 是否启用容器清理功能（默认禁用，更安全）
    #[serde(default = "default_cleanup_enabled")]
    pub enabled: bool,
    /// Reverse inventory never deletes live orphan Pods. Reclaim additionally
    /// retires only empty managed controllers and Services after observation.
    #[serde(default)]
    pub orphan_reconcile_mode: OrphanReconcileMode,
    /// Total reverse-inventory scan budget, independent of physical Stop.
    #[serde(default = "default_orphan_scan_budget_seconds")]
    pub orphan_scan_budget_seconds: u64,
    /// 闲置超时时间（秒），默认600秒（10分钟）
    #[serde(default = "default_idle_timeout_seconds")]
    pub idle_timeout_seconds: u64,
    /// 清理检查间隔（秒），默认300秒（5分钟）
    #[serde(default = "default_cleanup_interval_seconds")]
    pub cleanup_interval_seconds: u64,
    /// Docker容器停止超时时间（秒），默认30秒
    #[serde(default = "default_docker_stop_timeout_seconds")]
    pub docker_stop_timeout_seconds: u64,
    /// 容器最小保护时间（秒），默认300秒（5分钟）
    #[serde(default = "default_container_protection_seconds")]
    pub container_protection_seconds: u64,
    /// 长期闲置超时时间（秒），超过此值才真正销毁容器 + 删 project（默认 3600 = 1 小时）。
    /// 短期闲置（idle_timeout ~ long_idle_timeout）只标记 Idle、保留容器复用。
    #[serde(default = "default_long_idle_timeout_seconds")]
    pub long_idle_timeout_seconds: u64,
    /// 日志清理配置
    #[serde(default)]
    pub log_cleanup: LogCleanupConfig,
}

fn default_orphan_scan_budget_seconds() -> u64 {
    30
}

fn default_cleanup_enabled() -> bool {
    true // 默认启用容器清理功能
}

fn default_idle_timeout_seconds() -> u64 {
    600 // 10分钟
}

fn default_cleanup_interval_seconds() -> u64 {
    300 // 5分钟
}

fn default_docker_stop_timeout_seconds() -> u64 {
    30
}

fn default_container_protection_seconds() -> u64 {
    300 // 5分钟
}

fn default_long_idle_timeout_seconds() -> u64 {
    3600 // 1小时 — 短期闲置保留复用，长期闲置才销毁
}

impl Default for CleanupConfigSettings {
    fn default() -> Self {
        Self {
            enabled: default_cleanup_enabled(),
            orphan_reconcile_mode: OrphanReconcileMode::default(),
            orphan_scan_budget_seconds: default_orphan_scan_budget_seconds(),
            idle_timeout_seconds: default_idle_timeout_seconds(),
            cleanup_interval_seconds: default_cleanup_interval_seconds(),
            docker_stop_timeout_seconds: default_docker_stop_timeout_seconds(),
            container_protection_seconds: default_container_protection_seconds(),
            long_idle_timeout_seconds: default_long_idle_timeout_seconds(),
            log_cleanup: LogCleanupConfig::default(),
        }
    }
}

/// Userapp 闲置自动回收 + 流量唤醒配置（配置文件格式，秒为单位）
///
/// 默认 `enabled=true`：免费用户 app 闲置超阈值自动 scale0 回收；付费 app 经
/// `CreateAppRequest.recycle_enabled=false`（注解 `rcoder.io/recycle-enabled=false`）opt-out 永不回收。
/// UserApp 镜像漂移治理（spec sandbox-image-version-drift）：R3 只读对账
/// 台账与 R4 观察兜底（K8s 专有；Docker 豁免 watch，仅台账）。全部只读或
/// 有界收敛，不影响运行中工作负载。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserAppImageDriftConfig {
    /// 只读漂移台账扫描（默认 true；纯日志，无副作用）
    #[serde(default = "default_true")]
    pub inventory_enabled: bool,
    /// 台账扫描间隔（秒），默认 3600
    #[serde(default = "default_drift_inventory_interval_seconds")]
    pub inventory_interval_seconds: u64,
    /// 拉取失败观察兜底（默认 true；仅平台仓库内旧模板 + 持续拉取失败才
    /// 有界对齐一次）
    #[serde(default = "default_true")]
    pub watch_enabled: bool,
    /// 拉取失败持续判定窗口（秒），默认 120
    #[serde(default = "default_drift_pull_failure_window_seconds")]
    pub pull_failure_window_seconds: u64,
    /// 同一 app 收敛尝试冷却（秒），默认 3600
    #[serde(default = "default_drift_recovery_cooldown_seconds")]
    pub recovery_cooldown_seconds: u64,
}

fn default_true() -> bool {
    true
}
fn default_drift_inventory_interval_seconds() -> u64 {
    3600
}
fn default_drift_pull_failure_window_seconds() -> u64 {
    120
}
fn default_drift_recovery_cooldown_seconds() -> u64 {
    3600
}

impl Default for UserAppImageDriftConfig {
    fn default() -> Self {
        Self {
            inventory_enabled: true,
            inventory_interval_seconds: default_drift_inventory_interval_seconds(),
            watch_enabled: true,
            pull_failure_window_seconds: default_drift_pull_failure_window_seconds(),
            recovery_cooldown_seconds: default_drift_recovery_cooldown_seconds(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserAppRecycleConfig {
    /// 是否启用定时闲置回收（默认 true；不关闭显式启动或流量唤醒）
    #[serde(default = "default_userapp_recycle_enabled")]
    pub enabled: bool,
    /// 闲置超时阈值（秒），默认 3600（1 小时）
    #[serde(default = "default_userapp_idle_timeout_seconds")]
    pub idle_timeout_seconds: u64,
    /// 回收扫描间隔（秒），默认 3600（1 小时）
    #[serde(default = "default_userapp_scan_interval_seconds")]
    pub scan_interval_seconds: u64,
    /// 流量唤醒 hold-and-wait 上限（秒），默认 60；超时返回 503+Retry-After
    #[serde(default = "default_userapp_wake_timeout_seconds")]
    pub wake_timeout_seconds: u64,
    /// dev 入口连接恢复总预算（秒），默认 15，clamp 5-60：dev 域名流量对
    /// 拒连/超时在预算内重试并等待端口就绪（服务重启窗口）；不含 wake 语义
    #[serde(default = "default_userapp_dev_entry_wait_timeout_seconds")]
    pub dev_entry_wait_timeout_seconds: u64,
    /// 新建 app 最小保护期（秒），默认 300；龄期小于此值不回收
    #[serde(default = "default_userapp_protection_seconds")]
    pub protection_seconds: u64,
    /// 从未访问工作负载的弃置龄期（秒），默认 86400（24h）：健康运行但
    /// 无任何访问记录超过该龄期即回收（app-184 反例；龄期不替代近期闲置
    /// 证据，仅闭合从未访问的永久 grace）
    #[serde(default = "default_userapp_never_accessed_timeout_seconds")]
    pub never_accessed_timeout_seconds: u64,
}

fn default_userapp_never_accessed_timeout_seconds() -> u64 {
    86400
}

fn default_userapp_recycle_enabled() -> bool {
    true // 默认免费用户自动回收
}

const DEFAULT_USERAPP_IDLE_TIMEOUT_SECONDS: u64 = 60 * 60;

fn default_userapp_idle_timeout_seconds() -> u64 {
    DEFAULT_USERAPP_IDLE_TIMEOUT_SECONDS
}

fn default_userapp_scan_interval_seconds() -> u64 {
    3600 // 1 小时
}

fn default_userapp_wake_timeout_seconds() -> u64 {
    60
}

fn default_userapp_dev_entry_wait_timeout_seconds() -> u64 {
    15
}

fn default_userapp_protection_seconds() -> u64 {
    300 // 5 分钟
}

/// 从环境变量读取 bool 覆盖 target;解析失败 warn 不阻塞(Fail Fast 仅记日志,沿用默认)。
pub(super) fn env_override_bool(key: &str, target: &mut bool) {
    if let Ok(val) = std::env::var(key)
        && let Ok(v) = val.parse::<bool>()
    {
        *target = v;
        info!(" {key}: {v}");
    } else if let Ok(val) = std::env::var(key) {
        warn!(" parse {key} failed: {val}");
    }
}

/// 从环境变量读取 u64 覆盖 target。
pub(super) fn env_override_u64(key: &str, target: &mut u64) {
    if let Ok(val) = std::env::var(key)
        && let Ok(v) = val.parse::<u64>()
    {
        *target = v;
        info!(" {key}: {v}");
    } else if let Ok(val) = std::env::var(key) {
        warn!(" parse {key} failed: {val}");
    }
}

impl Default for UserAppRecycleConfig {
    fn default() -> Self {
        Self {
            enabled: default_userapp_recycle_enabled(),
            idle_timeout_seconds: default_userapp_idle_timeout_seconds(),
            scan_interval_seconds: default_userapp_scan_interval_seconds(),
            wake_timeout_seconds: default_userapp_wake_timeout_seconds(),
            dev_entry_wait_timeout_seconds: default_userapp_dev_entry_wait_timeout_seconds(),
            protection_seconds: default_userapp_protection_seconds(),
            never_accessed_timeout_seconds: default_userapp_never_accessed_timeout_seconds(),
        }
    }
}

/// deploy-host 宿主机形态 Reach 寻址配置（Docker 容器如何被宿主机拨号）。
///
/// 仅 deploy-host 形态消费：`reach` 决定容器端口寻址策略——
/// `direct` = 容器 IPv4 直拨、零端口发布；`published` = 端口发布到宿主机
/// 经映射表拨 loopback；`auto` = 按生效 Docker socket 特征检测
/// （OrbStack/原生 Linux→direct、Docker Desktop→published、未知→published
/// 安全默认）；`tunnel` 为 R2/R3 契约占位（配置可写，启动显式拒绝）。
/// 模式进程级一次：容器创建前决定（Docker 创建后不能补绑端口）。
/// Docker/K8s 容器形态忽略此段；env `RCODER_DEPLOY_HOST_REACH` 优先于本段。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DeployHostConfig {
    /// Reach 寻址模式（auto|direct|published|tunnel 占位），默认 auto
    pub reach: shared_types::deploy_host_reach::ReachSetting,
}

impl Default for DeployHostConfig {
    fn default() -> Self {
        Self {
            reach: shared_types::deploy_host_reach::ReachSetting::Auto,
        }
    }
}

/// Docker 配置
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DockerConfig {
    /// 多镜像配置
    pub multi_image_config: Option<shared_types::MultiImageConfig>,
    /// 网络模式
    pub network_mode: Option<String>,
    /// 工作目录
    pub work_dir: Option<String>,
    /// 自动清理
    pub auto_cleanup: Option<bool>,
    /// 容器存活时间（秒）
    pub container_ttl_seconds: Option<u64>,
    /// 网络基础名称（不含 project name 前缀）
    /// Docker Compose 会自动添加 project name 前缀，实际网络名称为 {project_name}_{network_base_name}
    /// 例如: network_base_name="agent-network" 时，实际网络为 "rcoder_agent-network"
    pub network_base_name: Option<String>,
    /// 🔧 Docker API 调用超时时间（秒）
    pub api_timeout_seconds: Option<u64>,
    /// 🔧 快速操作超时时间（秒）
    pub api_timeout_quick_seconds: Option<u64>,
    /// 🔧 状态缓存 TTL（秒）
    pub cache_status_ttl_seconds: Option<u64>,
    /// 🔧 网络缓存 TTL（秒）
    pub cache_network_ttl_seconds: Option<u64>,
    /// 🔧 缓存最大容量
    pub cache_max_capacity: Option<u64>,
}

impl Default for DockerConfig {
    fn default() -> Self {
        Self {
            multi_image_config: Some(shared_types::create_default_multi_image_config()),
            network_mode: Some("bridge".to_string()),
            work_dir: Some("/app".to_string()),
            auto_cleanup: Some(true),
            container_ttl_seconds: Some(3600),
            network_base_name: Some("agent-network".to_string()),
            // 🔧 新增字段默认值
            api_timeout_seconds: Some(10),
            api_timeout_quick_seconds: Some(5),
            cache_status_ttl_seconds: Some(10),
            cache_network_ttl_seconds: Some(15),
            cache_max_capacity: Some(10000),
        }
    }
}

impl DockerConfig {
    /// 获取多镜像配置，如果没有配置多镜像配置，会从传统配置自动转换
    pub fn get_multi_image_config(&self) -> shared_types::MultiImageConfig {
        if let Some(ref multi_config) = self.multi_image_config {
            multi_config.clone()
        } else {
            // 从传统配置创建多镜像配置
            self.create_legacy_multi_config()
        }
    }

    /// 从传统配置创建多镜像配置
    fn create_legacy_multi_config(&self) -> shared_types::MultiImageConfig {
        info!("Config created from legacy config");

        // 创建基于传统配置的多镜像配置
        let mut services = std::collections::HashMap::new();

        // 为 RCoder 服务使用默认配置
        let rcoder_service = {
            info!("Using default config");
            shared_types::default_rcoder_service_config()
        };

        services.insert("web-agent-runner".to_string(), rcoder_service);

        // 为 AgentRunner 服务使用默认配置
        services.insert(
            "agent-runner".to_string(),
            shared_types::default_agent_runner_service_config(),
        );

        shared_types::MultiImageConfig {
            services,
            global_defaults: shared_types::GlobalImageDefaults {
                image: None,
                arm64_image: None,
                amd64_image: None,
                default_image: None,
                registry_prefix: None,
            },
            selection_strategy: shared_types::ImageSelectionStrategy::ServiceOnly,
            cache_config: shared_types::ImageCacheConfig {
                enabled: true,
                ttl_seconds: shared_types::IMAGE_CACHE_DEFAULT_TTL_SECS,
                // rcoder 主进程面向多 project，缓存容量高于 crate 默认值
                max_entries: 100,
            },
        }
    }

    /// 验证多镜像配置
    pub fn validate_multi_image_config(&self) -> Result<(), String> {
        let multi_config = self.get_multi_image_config();
        match multi_config.validate() {
            Ok(()) => {
                tracing::info!("[CONFIG] Multi-image config validation passed");
                Ok(())
            }
            Err(e) => {
                tracing::error!("[CONFIG] Multi-image config validation failed: {}", e);
                // 打印每个服务的配置详情
                for (service_key, service_config) in &multi_config.services {
                    tracing::error!(
                        "[CONFIG]   Service '{}': service_type={}, image={:?}, arm64_image={:?}, amd64_image={:?}, default_image={:?}, enabled={}",
                        service_key,
                        service_config.service_type,
                        service_config.image,
                        service_config.arm64_image,
                        service_config.amd64_image,
                        service_config.default_image,
                        service_config.enabled
                    );
                }
                Err(e.to_string())
            }
        }
    }

    /// 检查是否使用多镜像配置
    pub fn is_using_multi_image_config(&self) -> bool {
        self.multi_image_config.is_some()
    }

    /// 应用环境变量覆盖
    pub fn apply_env_overrides(&mut self) -> anyhow::Result<()> {
        // 应用网络模式
        if let Ok(val) = std::env::var("RCODER_NETWORK_MODE") {
            info!("RCODER_NETWORK_MODE overridden");
            self.network_mode = Some(val);
        }

        // 应用网络基础名称
        if let Ok(val) = std::env::var("RCODER_NETWORK_BASE_NAME") {
            info!("RCODER_NETWORK_BASE_NAME: {}", val);
            self.network_base_name = Some(val);
        }

        // 应用工作目录
        if let Ok(val) = std::env::var("RCODER_WORK_DIR") {
            info!("RCODER_WORK_DIR overridden");
            self.work_dir = Some(val);
        }

        // 应用自动清理
        if let Ok(val) = std::env::var("RCODER_AUTO_CLEANUP") {
            info!("RCODER_AUTO_CLEANUP overridden");
            self.auto_cleanup = Some(val.parse().unwrap_or(true));
        }

        // 应用容器存活时间
        if let Ok(val) = std::env::var("RCODER_CONTAINER_TTL") {
            info!("RCODER_CONTAINER_TTL overridden");
            match val.parse() {
                Ok(seconds) => self.container_ttl_seconds = Some(seconds),
                Err(e) => {
                    tracing::warn!(
                        "[CONFIG] Failed to parse RCODER_CONTAINER_TTL '{}': {}, using default",
                        val,
                        e
                    );
                }
            }
        }

        // 🔧 应用 API 超时配置
        if let Ok(val) = std::env::var("RCODER_API_TIMEOUT_SECONDS") {
            info!("RCODER_API_TIMEOUT_SECONDS overridden");
            match val.parse() {
                Ok(seconds) => self.api_timeout_seconds = Some(seconds),
                Err(e) => {
                    tracing::warn!(
                        "[CONFIG] Failed to parse RCODER_API_TIMEOUT_SECONDS '{}': {}, using default",
                        val,
                        e
                    );
                }
            }
        }

        // 🔧 应用快速操作超时配置
        if let Ok(val) = std::env::var("RCODER_API_TIMEOUT_QUICK_SECONDS") {
            info!("RCODER_API_TIMEOUT_QUICK_SECONDS overridden");
            match val.parse() {
                Ok(seconds) => self.api_timeout_quick_seconds = Some(seconds),
                Err(e) => {
                    tracing::warn!(
                        "[CONFIG] Failed to parse RCODER_API_TIMEOUT_QUICK_SECONDS '{}': {}, using default",
                        val,
                        e
                    );
                }
            }
        }

        // 🔧 应用状态缓存 TTL 配置
        if let Ok(val) = std::env::var("RCODER_CACHE_STATUS_TTL_SECONDS") {
            info!("RCODER_CACHE_STATUS_TTL_SECONDS overridden");
            match val.parse() {
                Ok(seconds) => self.cache_status_ttl_seconds = Some(seconds),
                Err(e) => {
                    tracing::warn!(
                        "[CONFIG] Failed to parse RCODER_CACHE_STATUS_TTL_SECONDS '{}': {}, using default",
                        val,
                        e
                    );
                }
            }
        }

        // 🔧 应用网络缓存 TTL 配置
        if let Ok(val) = std::env::var("RCODER_CACHE_NETWORK_TTL_SECONDS") {
            info!("RCODER_CACHE_NETWORK_TTL_SECONDS overridden");
            match val.parse() {
                Ok(seconds) => self.cache_network_ttl_seconds = Some(seconds),
                Err(e) => {
                    tracing::warn!(
                        "[CONFIG] Failed to parse RCODER_CACHE_NETWORK_TTL_SECONDS '{}': {}, using default",
                        val,
                        e
                    );
                }
            }
        }

        // 🔧 应用缓存最大容量配置
        if let Ok(val) = std::env::var("RCODER_CACHE_MAX_CAPACITY") {
            info!("RCODER_CACHE_MAX_CAPACITY overridden");
            match val.parse() {
                Ok(capacity) => self.cache_max_capacity = Some(capacity),
                Err(e) => {
                    tracing::warn!(
                        "[CONFIG] Failed to parse RCODER_CACHE_MAX_CAPACITY '{}': {}, using default",
                        val,
                        e
                    );
                }
            }
        }

        Ok(())
    }

    /// Get configuration summary
    pub fn get_summary(&self) -> String {
        format!(
            "Docker config: network_mode={}, network_base_name={}, work_dir={}, auto_cleanup={}, container_ttl={}, api_timeout={}s, quick_timeout={}s, status_cache={}s, network_cache={}s, cache_max_capacity={}",
            self.network_mode.as_deref().unwrap_or("default"),
            self.network_base_name.as_deref().unwrap_or("agent-network"),
            self.work_dir.as_deref().unwrap_or("/app"),
            self.auto_cleanup.unwrap_or(true),
            self.container_ttl_seconds.unwrap_or(3600),
            self.api_timeout_seconds.unwrap_or(10),
            self.api_timeout_quick_seconds.unwrap_or(5),
            self.cache_status_ttl_seconds.unwrap_or(10),
            self.cache_network_ttl_seconds.unwrap_or(15),
            self.cache_max_capacity.unwrap_or(10000)
        )
    }
}

// ============================================================
// E2B 兼容沙箱（M1：单副本；启用需 kubernetes + pg）
// ============================================================

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct E2bSandboxConfig {
    /// 总开关：false 时完全不装配（无路由、无任务、无存储连接）。
    pub enabled: bool,
    /// 沙箱 Pod 所在 namespace（独立于业务 runner）。
    pub namespace: String,
    /// token 加密密钥（64 位 hex = 32 字节 AES-256-GCM key）。
    /// 生产经环境注入；缺失且 enabled=true 时启动 fail-fast。
    pub token_key_hex: String,
    pub default_ttl_seconds: i64,
    pub max_ttl_seconds: i64,
    pub reaper_interval_seconds: u64,
    /// create 等待 Pod Ready 的上限（秒）。
    pub create_ready_timeout_seconds: u64,
    /// envd /init 重试次数（同 token + 新 timestamp，源码实证幂等）。
    pub envd_init_retries: u32,
    /// create 响应里的 domain 字段（SDK 侧主要用 E2B_DOMAIN，此值用于展示）。
    pub public_domain: String,
    /// 温池总开关（M4）：false 时不启动补池器，create 走冷启动。
    pub warm_pool_enabled: bool,
    /// 补池器巡检周期（秒）。
    pub warm_pool_interval_seconds: u64,
    /// 温池实例未被认领的最长闲置秒数（Pod activeDeadline 与 expires 同源）。
    pub warm_idle_ttl_seconds: i64,
    /// 温池实例的 PriorityClass（默认 None = 不设置）。Class 必须存在且 rcoder 有 use 权限；
    /// 认领后的实例会沿用这个低优先级（Pod 的 priorityClassName 不可变）。
    pub warm_pool_priority_class_name: Option<String>,
    /// Volume 使用的 StorageClass（默认 cephfs，RWX 多沙箱并发挂载）。
    pub volume_storage_class: String,
    /// Volume 最大容量（GiB）。
    pub volume_max_size_gib: i32,
    /// 数据面端口白名单：路径/头路由只代理这些沙箱内端口
    /// （49983 envd / 8787 CDP / 8788 MCP）。任意端口默认 403，防 SSRF 与
    /// 任意端口转发；模板需要新端口须显式加白。
    pub allowed_ports: Vec<i32>,
    pub api_keys: Vec<E2bSandboxApiKeySeed>,
    pub templates: Vec<E2bSandboxTemplateSeed>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct E2bSandboxApiKeySeed {
    pub key_id: String,
    pub tenant_id: String,
    /// 明文 key（仅用于计算哈希入库与运维对照；库中只存 sha256）。
    pub secret: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct E2bSandboxTemplateSeed {
    pub template_id: String,
    /// 修订号：镜像/envd/规格变更必须 +1（修订行不可变，同号冲突被忽略）。
    #[serde(default = "default_template_revision")]
    pub revision: i64,
    pub display_name: Option<String>,
    pub enabled: bool,
    pub image: String,
    pub image_digest: Option<String>,
    pub envd_version: String,
    /// None/空 = runc；如 kata-clh-runtime-rs。
    pub runtime_class: Option<String>,
    pub cpu_millicores: i64,
    pub memory_mib: i64,
    pub default_user: String,
    pub default_workdir: String,
    #[serde(default)]
    pub default_env: std::collections::BTreeMap<String, String>,
    pub ttl_max_seconds: i64,
    #[serde(default)]
    pub warm_target: i64,
}

fn default_template_revision() -> i64 {
    1
}

impl Default for E2bSandboxConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            namespace: "nuwax-e2b".to_string(),
            token_key_hex: String::new(),
            default_ttl_seconds: 300,
            max_ttl_seconds: 3600,
            reaper_interval_seconds: 10,
            create_ready_timeout_seconds: 90,
            envd_init_retries: 5,
            public_domain: String::new(),
            warm_pool_enabled: false,
            warm_pool_interval_seconds: 30,
            warm_idle_ttl_seconds: 3600,
            warm_pool_priority_class_name: None,
            volume_storage_class: "cephfs".to_string(),
            volume_max_size_gib: 10,
            allowed_ports: vec![49983, 8787, 8788, 49999],
            api_keys: Vec::new(),
            templates: Vec::new(),
        }
    }
}

// ============================================================
// OpenSandbox 兼容沙箱（v1：冷启动；启用需 kubernetes + pg）
// ============================================================

/// 配置里的密钥对环境变量的引用前缀：`env:NAME` 取环境变量 `NAME` 的值。
const SECRET_ENV_PREFIX: &str = "env:";

/// 配置里的密钥：照常从配置读入、可以当 `&str` 用，但序列化时被字段上的
/// `skip_serializing` 省略，`Debug` 输出里也不出现明文。配置对象会整份落盘或进日志。
///
/// 值可以写成对环境变量的引用 `env:NAME`：Helm chart 把明文放在 Secret 里、经环境变量注入，
/// 配置文件（ConfigMap）里只留变量名。引用在加载配置时换成变量的值，见
/// [`OpensandboxSandboxConfig::resolve_secrets`]——所以启用了这一段的配置，只能在带齐这些环境变量的
/// 环境里加载（容器内）；在别处拿同一份配置跑管理子命令，会因缺变量被拒。
#[derive(Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(transparent)]
pub struct ConfigSecret(String);

impl ConfigSecret {
    /// 显式取出明文：只在真正要用它的地方调用，免得 `{:?}` 悄悄带出去。
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 这一段写的是不是对环境变量的引用；是的话取出变量名。
    fn env_reference(&self) -> Option<&str> {
        self.0.strip_prefix(SECRET_ENV_PREFIX)
    }

    /// 把 `env:NAME` 换成 `lookup(NAME)`。不是引用的原样保留（空串也保留，留不留给后面的校验去报）。
    /// 变量没设或设成了空串、值的首尾带空白、引用本身写坏了，都返回原因。原因里只带变量名：
    /// 写错了的可能是把明文密钥写在了 `env:` 后面，原文不能回显。
    fn resolve_env(&mut self, lookup: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
        let Some(name) = self.env_reference() else {
            return Ok(());
        };
        if name.is_empty() {
            return Err("\"env:\" is followed by no variable name; expected env:NAME".to_string());
        }
        if let Some(position) = name
            .bytes()
            .position(|byte| !(byte.is_ascii_alphanumeric() || byte == b'_'))
        {
            return Err(format!(
                "the variable name after \"env:\" has a character that is not an ASCII letter, \
                 digit or underscore at byte {}; expected env:NAME",
                position + 1
            ));
        }
        match lookup(name).filter(|value| !value.is_empty()) {
            // API key 是按原值算哈希的：首尾多一个换行，启动照常成功，调用方却全部 401
            Some(value) if value.trim() != value => Err(format!(
                "environment variable {name} starts or ends with whitespace"
            )),
            Some(value) => {
                self.0 = value;
                Ok(())
            }
            None => Err(format!("environment variable {name} is not set or empty")),
        }
    }
}

impl std::fmt::Debug for ConfigSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_empty() {
            "ConfigSecret(<empty>)"
        } else {
            "ConfigSecret(<set>)"
        })
    }
}

impl std::ops::Deref for ConfigSecret {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl From<String> for ConfigSecret {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for ConfigSecret {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

/// 代理凭据的签名密钥。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OpensandboxCredentialKeySeed {
    /// 密钥标识，进凭据串。只能用字母、数字、下划线、横线：凭据串用点分段。
    pub key_id: String,
    /// 任意长度的随机串（至少 32 字节）。只用于签名与校验，不出现在日志或响应里。
    #[serde(default, skip_serializing)]
    pub secret: ConfigSecret,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OpensandboxApiKeySeed {
    pub key_id: String,
    pub tenant_id: String,
    /// 明文 key（仅用于计算哈希入库；库中只存 sha256）。
    #[serde(default, skip_serializing)]
    pub secret: ConfigSecret,
}

/// 镜像模板（配置驱动）。create 请求的 `image.uri` 就是在这里登记的 `template_id`。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct OpensandboxTemplateSeed {
    pub template_id: String,
    /// 修订号：镜像、digest、规格、上限、runtime_class 任何一项变更都必须 +1。
    /// 修订行不可变——同号但内容与库里已有的修订不同，rcoder 启动直接失败（而不是沿用旧镜像）。
    pub revision: i64,
    pub display_name: Option<String>,
    pub enabled: bool,
    /// 完整的镜像引用。
    pub image: String,
    pub image_digest: Option<String>,
    /// None/空 = runc；如 kata-clh-runtime-rs。
    pub runtime_class: Option<String>,
    /// execd 在沙箱里监听的端口。
    pub execd_port: i32,
    pub default_cpu_millicores: i64,
    pub default_memory_mib: i64,
    /// 请求可以要到的上限（Guaranteed：申请多少就占多少）。
    pub max_cpu_millicores: i64,
    pub max_memory_mib: i64,
    /// 存活时长上限（秒），也是实例 hard deadline 的依据。
    pub ttl_max_seconds: i64,
    /// 温池里为这个模板保持几个已经就绪的实例（按模板默认规格建，一直占着资源）。
    /// 0 = 不保温；大于 0 需要 `opensandbox_sandbox.warm_pool.enabled = true`。
    pub warm_target: u32,
}

impl Default for OpensandboxTemplateSeed {
    fn default() -> Self {
        Self {
            template_id: String::new(),
            revision: 1,
            display_name: None,
            enabled: true,
            image: String::new(),
            image_digest: None,
            runtime_class: None,
            execd_port: 44772,
            default_cpu_millicores: 1000,
            default_memory_mib: 2048,
            max_cpu_millicores: 4000,
            max_memory_mib: 8192,
            ttl_max_seconds: 3600,
            warm_target: 0,
        }
    }
}

/// OpenSandbox 的温池。开了之后还要在模板上给 `warm_target` 才会真的保温；
/// 每个保温实例都按 Guaranteed 占着模板默认规格，用不用都占，所以默认不开。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct OpensandboxWarmPoolConfig {
    pub enabled: bool,
    /// 保温实例闲置多久没被认领就回收（秒）。下限 60。
    pub idle_ttl_seconds: i64,
    /// 补池器的周期（秒）；认领成功之后它会立刻补一轮，不等下一个周期。
    pub replenish_interval_seconds: u64,
    /// 温池实例的 PriorityClass（默认 None = 不设置）。Class 必须存在且 rcoder 有 use 权限；
    /// 认领后的实例会沿用这个低优先级（Pod 的 priorityClassName 不可变）。
    pub priority_class_name: Option<String>,
}

impl Default for OpensandboxWarmPoolConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            idle_ttl_seconds: 600,
            replenish_interval_seconds: 10,
            priority_class_name: None,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct OpensandboxSandboxConfig {
    /// 总开关：false 时完全不装配（无监听、无任务、无存储连接）。
    pub enabled: bool,
    /// 专用监听端口：lifecycle 与数据面都挂在它上面，E2B 仍在主端口（默认 8087）。
    pub listen_port: u16,
    /// endpoint 里返回的 authority（不带 scheme），指向专用监听的对外地址。
    /// 不从请求的 Host 推导：那会让凭据绑定到调用方自己声称的地址上。
    pub endpoint_authority: String,
    /// create 的总预算（秒）：落库、建 Pod、排队、探测到回包都算在内。
    pub create_budget_seconds: u64,
    /// Pod 被调度器判为放不上、持续这么多秒就算失败（不把刚有沙箱退出的瞬时争用打成失败）。
    pub unschedulable_grace_seconds: u64,
    /// 独立数据库的名字；连接参数复用主 PG 配置。
    pub postgres_database: String,
    pub reaper_interval_seconds: u64,
    /// 沙箱 Pod 所在 namespace（v1 与 E2B 共用沙箱命名空间）。
    pub namespace: String,
    /// 真实可拨号的沙箱内端口。18080 不算：它只用于 SDK 初始化，由核心单独签发凭据、本地回 400。
    pub allowed_ports: Vec<i32>,
    /// execd 访问令牌的加密密钥（64 位 hex = 32 字节 AES-256-GCM key）。缺失且 enabled=true 时启动失败。
    /// 可以写成 `env:NAME`：值取自环境变量 `NAME`（见 [`OpensandboxSandboxConfig::resolve_secrets`]）。
    #[serde(skip_serializing)]
    pub token_key_hex: ConfigSecret,
    /// 代理凭据的签名密钥：`active_credential_key_id` 那把用来签发，全部都可用来校验（轮换时先加新钥再切）。
    pub credential_keys: Vec<OpensandboxCredentialKeySeed>,
    pub active_credential_key_id: String,
    pub api_keys: Vec<OpensandboxApiKeySeed>,
    pub templates: Vec<OpensandboxTemplateSeed>,
    pub warm_pool: OpensandboxWarmPoolConfig,
}

impl Default for OpensandboxSandboxConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            listen_port: 8089,
            endpoint_authority: String::new(),
            create_budget_seconds: 25,
            unschedulable_grace_seconds: 5,
            postgres_database: "rcoder_opensandbox".to_string(),
            reaper_interval_seconds: 10,
            namespace: "nuwax-e2b".to_string(),
            allowed_ports: vec![44772],
            token_key_hex: ConfigSecret::default(),
            credential_keys: Vec::new(),
            active_credential_key_id: String::new(),
            api_keys: Vec::new(),
            templates: Vec::new(),
            warm_pool: OpensandboxWarmPoolConfig::default(),
        }
    }
}

impl OpensandboxSandboxConfig {
    /// 把三个密钥位置（`token_key_hex`、`credential_keys[].secret`、`api_keys[].secret`）上的
    /// `env:NAME` 换成 `lookup(NAME)` 的值。直接写明文的不动。
    ///
    /// Helm chart 就是这么交付密钥的：config.yml（ConfigMap）里只写变量名，值在 Secret 里、
    /// 经环境变量注入。引用指不到变量就失败，并点名是哪个字段、哪个变量——不让门面带着
    /// 空的签名密钥起来，也不在报错里带出任何值。
    pub fn resolve_secrets(
        &mut self,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<(), String> {
        self.token_key_hex
            .resolve_env(lookup)
            .map_err(|reason| format!("opensandbox_sandbox.token_key_hex: {reason}"))?;
        for (index, key) in self.credential_keys.iter_mut().enumerate() {
            key.secret.resolve_env(lookup).map_err(|reason| {
                format!("opensandbox_sandbox.credential_keys[{index}]: {reason}")
            })?;
        }
        for (index, key) in self.api_keys.iter_mut().enumerate() {
            key.secret
                .resolve_env(lookup)
                .map_err(|reason| format!("opensandbox_sandbox.api_keys[{index}]: {reason}"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod log_cleanup_tests {
    use super::LogCleanupConfig;

    /// 旧配置里没有这一项：按默认 1 天
    #[test]
    fn the_log_cleanup_interval_defaults_to_one_day() {
        let config: LogCleanupConfig = serde_yaml::from_str("{}").unwrap();
        assert_eq!(config.cleanup_interval_seconds, 24 * 60 * 60);
        assert_eq!(config.log_retention_days, 10);
    }

    #[test]
    fn an_explicit_log_cleanup_interval_is_honoured() {
        let config: LogCleanupConfig =
            serde_yaml::from_str("cleanup_interval_seconds: 3600").unwrap();
        assert_eq!(config.cleanup_interval_seconds, 3600);
    }
}

#[cfg(test)]
mod opensandbox_config_tests {
    use super::{
        OpensandboxApiKeySeed, OpensandboxCredentialKeySeed, OpensandboxSandboxConfig,
        OpensandboxTemplateSeed,
    };

    /// 存量配置文件里没有这一段：照常解析，按"未启用"处理。
    /// 这一条拦的是漏写 `#[serde(default)]`——那会让所有存量部署启动即失败。
    #[test]
    fn a_config_file_without_the_opensandbox_section_parses_as_disabled() {
        let config: super::super::AppConfig =
            serde_yaml::from_str("projects_dir: /tmp/rcoder\nport: 8087\n").unwrap();
        assert!(!config.opensandbox_sandbox.enabled);
        assert_eq!(config.opensandbox_sandbox.listen_port, 8089);
        // 主服务的默认端口不能被它占用
        assert_ne!(config.opensandbox_sandbox.listen_port, config.port);
    }

    #[test]
    fn a_partial_section_takes_the_remaining_values_from_the_defaults() {
        let config: super::super::AppConfig = serde_yaml::from_str(
            "projects_dir: /tmp/rcoder\nport: 8087\nopensandbox_sandbox:\n  enabled: true\n  endpoint_authority: rcoder.example:8089\n",
        )
        .unwrap();
        let section = &config.opensandbox_sandbox;
        assert!(section.enabled);
        assert_eq!(section.endpoint_authority, "rcoder.example:8089");
        assert_eq!(
            (
                section.listen_port,
                section.create_budget_seconds,
                section.unschedulable_grace_seconds,
                section.reaper_interval_seconds,
            ),
            (8089, 25, 5, 10)
        );
        assert_eq!(section.postgres_database, "rcoder_opensandbox");
        assert_eq!(section.namespace, "nuwax-e2b");
        assert_eq!(section.allowed_ports, vec![44772]);
        assert!(section.credential_keys.is_empty());
        assert!(section.api_keys.is_empty());
        assert!(section.templates.is_empty());
        // 温池默认关闭；默认值与 E2B 的那一套一一对应
        let warm = &section.warm_pool;
        assert!(!warm.enabled);
        assert_eq!(
            (warm.idle_ttl_seconds, warm.replenish_interval_seconds),
            (600, 10)
        );
        assert_eq!(OpensandboxTemplateSeed::default().warm_target, 0);
    }

    #[test]
    fn the_warm_pool_section_and_template_targets_parse() {
        let config: super::super::AppConfig = serde_yaml::from_str(
            "projects_dir: /tmp/rcoder\nport: 8087\nopensandbox_sandbox:\n  enabled: true\n  endpoint_authority: rcoder.example:8089\n  warm_pool:\n    enabled: true\n    idle_ttl_seconds: 1800\n  templates:\n    - template_id: osb-base\n      image: registry/base:v1\n      warm_target: 2\n",
        )
        .unwrap();
        let section = &config.opensandbox_sandbox;
        assert!(section.warm_pool.enabled);
        assert_eq!(section.warm_pool.idle_ttl_seconds, 1800);
        assert_eq!(section.warm_pool.replenish_interval_seconds, 10);
        assert_eq!(section.templates[0].warm_target, 2);
    }

    /// 配置对象会被整份序列化（落盘、进日志）：密钥与明文 key 不能跟着出去。
    #[test]
    fn secrets_are_never_serialized_with_the_section() {
        let section = OpensandboxSandboxConfig {
            token_key_hex: "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899"
                .into(),
            credential_keys: vec![OpensandboxCredentialKeySeed {
                key_id: "k1".to_string(),
                secret: "signing-secret-value".into(),
            }],
            api_keys: vec![OpensandboxApiKeySeed {
                key_id: "key-1".to_string(),
                tenant_id: "tenant-a".to_string(),
                secret: "plain-api-key-value".into(),
            }],
            ..Default::default()
        };
        let text = serde_yaml::to_string(&section).unwrap();
        let debug = format!("{section:?}");
        for secret in [
            "aabbccddeeff",
            "signing-secret-value",
            "plain-api-key-value",
        ] {
            assert!(!text.contains(secret), "{secret} 泄露进了序列化结果");
            assert!(!debug.contains(secret), "{secret} 泄露进了 Debug 输出");
        }
        assert!(text.contains("key_id: k1"), "非密字段照常输出");
        assert!(text.contains("tenant_id: tenant-a"));

        // 从配置读入后照常可用
        let parsed: OpensandboxSandboxConfig = serde_yaml::from_str(
            "token_key_hex: aabb\ncredential_keys:\n  - key_id: k1\n    secret: signing-secret-value\n",
        )
        .unwrap();
        assert_eq!(parsed.token_key_hex.expose(), "aabb");
        assert_eq!(
            parsed.credential_keys[0].secret.expose(),
            "signing-secret-value"
        );
    }
}
