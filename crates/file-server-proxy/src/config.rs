//! 分流代理配置与路由策略（纯函数域，无 IO）。

use serde::{Deserialize, Serialize};
use shared_types::file_entry_policy::{self, Method};

pub use shared_types::{SERVICE_TYPE_HEADER, SERVICE_TYPE_USERAPP};

/// userApp 业务路由前缀（header 未接入期的兜底判据）。
pub const USERAPP_PATH_PREFIX: &str = "/api/v1/userapp";

/// 60000（对外入口）与 60001（TS 内部端口）的单一事实源见 shared_types。
pub use shared_types::{AGENT_FILE_SERVER_PORT, NUWAX_FILE_SERVER_INTERNAL_PORT};

/// 等上游响应头的默认上限（秒）——`upstream_response_timeout_secs` 的缺省值。
pub const DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_SECS: u64 = 300;

/// 响应体流空闲的默认上限（秒）——`response_body_idle_secs` 的缺省值。
pub const DEFAULT_RESPONSE_BODY_IDLE_SECS: u64 = 120;

/// 分流代理配置（config.yml 顶层 `file_server_proxy:` 段 / agent_runner env 构造）。
#[derive(Clone, Serialize, Deserialize)]
pub struct FileServerProxyConfig {
    /// 对外监听主机（N03：容器形态 0.0.0.0（K8s NodePort 入口）；原生
    /// standalone 经 env `FILE_SERVER_PROXY_HOST` 收敛到 127.0.0.1——
    /// 默认保持容器行为，原生按需收紧）。旧 config.yml 无此字段 → 0.0.0.0。
    #[serde(default = "default_listen_host")]
    pub listen_host: String,
    /// 对外监听端口（Java/外部入口；K8s NodePort 30779 → 此端口）。
    /// N03：0 = 请求动态分配——绑定后发布 listener.local_addr 真实地址
    /// （状态/日志携带，不返回 ":0"）。
    pub listen_port: u16,
    /// rcoder 主服务端口（userApp 业务上游；容器形态=内嵌 Rust file-server 端口）
    pub rust_upstream_port: u16,
    /// TS nuwax-file-server 内部端口（存量域上游；容器形态为复用面预留，未使用）
    pub ts_upstream_port: u16,
    /// 路由策略（两种部署形态）
    #[serde(default)]
    pub policy: RoutePolicy,
    /// N07：独立入口令牌（env `FILE_SERVER_PROXY_TOKEN`）。Some = 所有请求
    /// 须带 `X-Proxy-Token` 头（缺失/不符 401）；None 且监听非 loopback →
    /// 启动拒绝（fail-fast，不裸奔对外）。凭据不进日志。
    ///
    /// **该机制不会启用**（2026-12 决策）：rcoder 与容器之间的调用都是容器间交互，
    /// 所有部署都不配置 `FILE_SERVER_PROXY_TOKEN`，入口的信任边界是容器间网络。
    /// 代码仅保留存量语义（有配置才校验），新能力不得以它作为鉴权前提。
    #[serde(default)]
    pub auth_token: Option<String>,
    /// N07（修订）：受管形态声明，**默认 true**。本服务的部署形态以受管
    /// 容器为绝对主流（K8s chart / compose / supervisor——0.0.0.0:60000 是
    /// NodePort/端口映射的文件入口前提，网络边界由编排层承担），原"默认
    /// false + 各处显式声明"的门在实战中只挡自己人（09-19 事故：漏配一处
    /// 即 60000 全断）。使用方需要严格模式时显式配 `false` 收紧（无令牌 +
    /// 非 loopback 即拒启）；原生 standalone 的安全收紧走
    /// `FILE_SERVER_PROXY_HOST=127.0.0.1`（地址即声明，优于布尔门）。
    /// env `FILE_SERVER_PROXY_PUBLIC_BIND=1`/`true` 声明通道保留（冗余无害）。
    #[serde(default = "default_public_bind_declared")]
    pub public_bind_declared: bool,
    /// dev 生命周期路径（start/stop/restart/keep-alive 等 7 端点）在**所有策略**下
    /// 导向 Rust 上游（Custom Page 预览协调收口；与 rcoder `preview_coordinator.enabled`
    /// 同源配置渲染）。默认 false=分流行为与历史完全一致。
    #[serde(default)]
    pub coordinated_dev_lifecycle: bool,
    /// ts_first 下，带 computer 域 `x-service-type` 的请求是否交给 Rust。**默认 true**：
    /// rcoder 主 pod 的 TS 读不到 agent 容器里的 per-agent 卷，这类请求必须进 rcoder
    /// 的转发层。agent 容器形态设为 false——容器里的 TS 就在自己那块卷上，这类请求
    /// 按"其余 → TS"走。旧 config.yml 无此字段 → true。
    #[serde(default = "default_computer_domain_requires_rust")]
    pub computer_domain_requires_rust: bool,
    /// 进程角色：决定形态相关的路由（目前只有沙箱文件管理 12 个端点）。缺省
    /// `MainInstance`——rcoder 主实例把这些端点交给 Rust 转发层；受管 agent 容器
    /// 与独立 npm 二进制在不同角色下交给本地 TS。旧 config.yml 无此字段 → 主实例。
    #[serde(default)]
    pub role: ProxyRole,
    /// 等上游响应头的上限（秒）：从请求发出到收到上游响应头，**含请求体上传与上游
    /// 处理时间**；到点本次请求以 502 `file-server upstream timeout` 收尾。
    /// 默认 300。转发的接口里 `pg-command`（库表 apply 预算可到 7200 秒）/
    /// `install-project`（`DEV_COMMAND_TIMEOUT_SECS` 默认 600 秒）的 handler 自身
    /// 允许跑到数百秒以上，超出本上限就会被掐断——
    /// 调大的两条通道：config.yml 同名字段，或 env `FILE_SERVER_UPSTREAM_TIMEOUT_SECS`
    /// （三种形态都认，`init` 时统一施加，env 优先）。旧 config.yml 无此字段 → 300。
    #[serde(default = "default_upstream_response_timeout_secs")]
    pub upstream_response_timeout_secs: u64,
    /// 响应体流空闲上限（秒）：响应体相邻两个字节之间的最大间隔（SSE 豁免）；到点
    /// 本次响应以 `TimedOut` 结束。默认 120；env `FILE_SERVER_RESPONSE_IDLE_SECS` 同上。
    #[serde(default = "default_response_body_idle_secs")]
    pub response_body_idle_secs: u64,
}

impl std::fmt::Debug for FileServerProxyConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FileServerProxyConfig")
            .field("listen_host", &self.listen_host)
            .field("listen_port", &self.listen_port)
            .field("rust_upstream_port", &self.rust_upstream_port)
            .field("ts_upstream_port", &self.ts_upstream_port)
            .field("policy", &self.policy)
            .field(
                "auth_token",
                &self.auth_token.as_ref().map(|_| "[redacted]"),
            )
            .field("public_bind_declared", &self.public_bind_declared)
            .field("coordinated_dev_lifecycle", &self.coordinated_dev_lifecycle)
            .field(
                "computer_domain_requires_rust",
                &self.computer_domain_requires_rust,
            )
            .field("role", &self.role)
            .field(
                "upstream_response_timeout_secs",
                &self.upstream_response_timeout_secs,
            )
            .field("response_body_idle_secs", &self.response_body_idle_secs)
            .finish()
    }
}

fn default_listen_host() -> String {
    "0.0.0.0".to_string()
}

fn default_public_bind_declared() -> bool {
    true
}

fn default_computer_domain_requires_rust() -> bool {
    true
}

fn default_upstream_response_timeout_secs() -> u64 {
    DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_SECS
}

fn default_response_body_idle_secs() -> u64 {
    DEFAULT_RESPONSE_BODY_IDLE_SECS
}

/// 解析秒数 env 值：合法的正整数返回 `Some`；缺省、空白、非数字、0 都返回 `None`
/// （0 不是"关闭超时"——上游超时为 0 时每个请求立即 502，空闲预算为 0 时响应体
/// 在第一帧 Pending 就被终止）。
fn parse_timeout_secs(raw: Option<&str>) -> Option<u64> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|secs| *secs > 0)
}

/// 超时上限的 env 覆盖规则（纯函数，env 值由调用方传入）：未设保持 `configured`；
/// 合法正整数覆盖；显式设了非法值（非数字、0、非 UTF-8）保持 `configured` 并留痕。
fn resolve_timeout_secs(name: &str, configured: u64, raw: Option<std::ffi::OsString>) -> u64 {
    let Some(raw) = raw else {
        return configured;
    };
    let Some(text) = raw.to_str() else {
        tracing::warn!("invalid {name} (not valid UTF-8), keeping {configured}");
        return configured;
    };
    match parse_timeout_secs(Some(text)) {
        Some(secs) => secs,
        None if text.trim().is_empty() => configured,
        None => {
            tracing::warn!("invalid {name}={text:?}, keeping {configured}");
            configured
        }
    }
}

impl Default for FileServerProxyConfig {
    fn default() -> Self {
        Self {
            listen_host: std::env::var("FILE_SERVER_PROXY_HOST")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "0.0.0.0".to_string()),
            listen_port: AGENT_FILE_SERVER_PORT,
            rust_upstream_port: 8086,
            ts_upstream_port: NUWAX_FILE_SERVER_INTERNAL_PORT,
            policy: RoutePolicy::default(),
            auth_token: None,
            public_bind_declared: default_public_bind_declared(),
            coordinated_dev_lifecycle: false,
            computer_domain_requires_rust: default_computer_domain_requires_rust(),
            role: ProxyRole::default(),
            upstream_response_timeout_secs: default_upstream_response_timeout_secs(),
            response_body_idle_secs: default_response_body_idle_secs(),
        }
    }
}

/// 进程角色：决定形态相关的分流（沙箱文件管理 12 个端点）。与全局 `RoutePolicy`
/// 正交——角色只给这组端点指定上游，其他路由继续按全局策略与已有例外分派。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyRole {
    /// rcoder 主实例：沙箱文件端点交给 Rust 转发层（按用户定位并转发到其 agent 容器）。
    #[default]
    MainInstance,
    /// 受管 agent 容器：沙箱文件端点固定交给容器内 TS（即使全局策略是 `all_rust`）。
    ManagedAgent,
    /// 独立 npm 二进制：沙箱文件端点交给本地 TS（能力缺失时由代理返回上游不可用）。
    Standalone,
}

impl ProxyRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            ProxyRole::MainInstance => "main_instance",
            ProxyRole::ManagedAgent => "managed_agent",
            ProxyRole::Standalone => "standalone",
        }
    }

    /// 沙箱文件管理官方 12 个端点的上游：主实例进 Rust 转发层，其余形态进 TS。
    const fn sandbox_files_to_rust(self) -> bool {
        matches!(self, ProxyRole::MainInstance)
    }
}

/// 路由策略——同一 crate 服务多种部署形态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutePolicy {
    /// TS 优先模式（存量切流档，测试/生产在跑）：userApp 判据（`/api/v1/userapp*`
    /// 路径前缀 **或** `x-service-type: userapp` header）→ rust 上游（rcoder
    /// 拦截层转发 per-app 容器——per-app RBD 架构下只有容器读得到 app 工作区）；
    /// 其余（无 userApp 标记的存量流量）→ TS nuwax-file-server。
    ///
    /// 另有两条按形态生效、缺省只在 rcoder 主 pod 打开的规则：computer 域
    /// `x-service-type`（开关 `computer_domain_requires_rust`）进 Rust 上游；
    /// 沙箱文件管理的 12 个已登记端点按 [`ProxyRole`] 在全局策略之前分派
    /// （主实例 → Rust 转发层，受管 agent / 独立 npm → TS）。详见
    /// [`FileServerProxyConfig::upstream_port_for`]。
    ///
    /// 历史：曾为「仅路径判据、header 失效」的过渡档（假设 TS 以 service_type
    /// 入参自载 userApp 业务）——共享卷时代 TS 可达 app 卷，per-app RBD 后 TS
    /// 物理不可达，该假设失效，已并入 header 判据（原 userapp_split 档删除）。
    #[default]
    TsFirst,
    /// 全 Rust 模式（切流终态）：一律 rust 上游，全部流量由 Rust 重写的
    /// file-server 承载（TS 热备于 [`NUWAX_FILE_SERVER_INTERNAL_PORT`]，不接流量）
    AllRust,
    /// 全 TS 模式（npm 独立形态的回退/AB 对照档）：一律 ts 上游。
    /// 无路径白名单（TS 本就是全量老路由面，白名单语义不适用）；
    /// TS 没有的 userApp 新接口（/api/v1/userapp/*）在此模式下由 TS 返回 404。
    AllTs,
}

impl RoutePolicy {
    /// 策略的 wire 值（serde/CLI/env/helm 共用词汇表）。
    pub const fn as_str(self) -> &'static str {
        match self {
            RoutePolicy::TsFirst => "ts_first",
            RoutePolicy::AllRust => "all_rust",
            RoutePolicy::AllTs => "all_ts",
        }
    }
}

/// 解析策略值（env/CLI 入口共用；serde 之外的运行时入口）。
///
/// 受认可值与 serde wire 契约一致：`ts_first|all_rust|all_ts`。
/// 非法值返回 Err（带受认可值清单，调用方 exit 前可直接展示）。
pub fn parse_route_policy(value: &str) -> Result<RoutePolicy, String> {
    match value.trim() {
        "ts_first" => Ok(RoutePolicy::TsFirst),
        "all_rust" => Ok(RoutePolicy::AllRust),
        "all_ts" => Ok(RoutePolicy::AllTs),
        other => Err(format!(
            "invalid route policy {other:?}: expected one of ts_first | all_rust | all_ts"
        )),
    }
}

/// 业务域分流的选中上游。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upstream {
    /// rcoder 主服务（userApp 业务）
    Rust(u16),
    /// TS nuwax-file-server（存量域）
    Ts(u16),
}

/// userApp 路径前缀的段边界形式（`/api/v1/userapplication` 不误命中）。
const USERAPP_PATH_PREFIX_SLASH: &str = "/api/v1/userapp/";

/// userApp 业务判定的 path 判据：`/api/v1/userapp` 精确或 `/api/v1/userapp/*`。
/// TS 无此路由（走 TS 也 404），按前缀分流零歧义——Java 同事加
/// `x-service-type` header 前的兜底判据，header 是未来的正名路径。
fn is_userapp_path(path: &str) -> bool {
    path == USERAPP_PATH_PREFIX || path.starts_with(USERAPP_PATH_PREFIX_SLASH)
}

/// userApp 业务判定的 header 判据：`x-service-type` 值为 `userapp`
/// （大小写不敏感 + 前后空白容忍，单一事实源
/// [`shared_types::is_userapp_service_type_value`]）。
fn is_userapp_service_type(header_value: Option<&str>) -> bool {
    header_value.is_some_and(shared_types::is_userapp_service_type_value)
}

/// computer 域判定的 header 判据：`x-service-type` 值为 `computer-agent-runner` /
/// `computer-normal-project`（归一后比较，单一事实源
/// [`shared_types::is_computer_domain_service_type_value`]）。这个判据本身只回答
/// "是不是 computer 域"；要不要因此进 Rust 由
/// [`FileServerProxyConfig::computer_domain_requires_rust`] 决定。
fn is_computer_domain_service_type(header_value: Option<&str>) -> bool {
    header_value.is_some_and(shared_types::is_computer_domain_service_type_value)
}

/// dev 生命周期精确端点集合（`/api/build/*` 下由预览协调器收口的子集；
/// build/parse 等其余 build 端点不受影响）。
pub const COORDINATED_DEV_PATHS: [&str; 7] = [
    "/api/build/start-dev",
    "/api/build/stop-dev",
    "/api/build/restart-dev",
    "/api/build/keep-alive",
    "/api/build/list-dev",
    "/api/build/port-pool-status",
    "/api/build/get-dev-log",
];

/// dev 生命周期端点判定（容忍尾斜杠；非前缀匹配——`/api/build/start-dev-2` 不命中）。
pub fn is_coordinated_dev_path(path: &str) -> bool {
    let trimmed = path.trim_end_matches('/');
    COORDINATED_DEV_PATHS.contains(&trimmed)
}

impl FileServerProxyConfig {
    /// N07（修订）受管声明 env **三态**解析（独立进程形态与 rcoder 内嵌
    /// 形态共用）：`"1"`/`"true"`（trim、大小写不敏感）→ `Ok(Some(true))` 放行；
    /// `"0"`/`"false"` → `Ok(Some(false))` 显式收紧；未设/空串 → `Ok(None)`
    /// （用形态默认——受管放行 true）。
    ///
    /// PX-10: 其它**显式**值（`flase`/`yes`/非规范词）一律 `Err`——非法显式
    /// 设置与未设置必须区分, 调用方 fail-fast, 不得静默落回公开缺省。
    pub fn env_public_bind_setting(value: Option<&str>) -> Result<Option<bool>, String> {
        let Some(raw) = value.map(str::trim) else {
            return Ok(None);
        };
        if raw.is_empty() {
            return Ok(None);
        }
        if raw == "1" || raw.eq_ignore_ascii_case("true") {
            Ok(Some(true))
        } else if raw == "0" || raw.eq_ignore_ascii_case("false") {
            Ok(Some(false))
        } else {
            Err(format!(
                "invalid explicit value {raw:?} (expected 1/true/0/false; empty or unset selects the managed default)"
            ))
        }
    }

    /// Read explicit settings without treating invalid UTF-8 as an unset value.
    pub fn public_bind_env_setting() -> Result<Option<bool>, String> {
        Self::public_bind_os_setting(std::env::var_os("FILE_SERVER_PROXY_PUBLIC_BIND"))
    }

    fn public_bind_os_setting(value: Option<std::ffi::OsString>) -> Result<Option<bool>, String> {
        let raw = value
            .map(|raw| {
                raw.into_string()
                    .map_err(|_| "FILE_SERVER_PROXY_PUBLIC_BIND must be valid UTF-8".to_owned())
            })
            .transpose()?;
        Self::env_public_bind_setting(raw.as_deref())
    }

    /// 叠加 env 声明（env 优先）：`FILE_SERVER_PROXY_PUBLIC_BIND` 显式值
    /// （true/false）覆盖 config 值；未设保持 config 值不变（含默认 true）；
    /// 非法显式值返回 Err（PX-10: 调用方必须让错误生效, 不得静默公开）。
    pub fn apply_public_bind_env(&mut self) -> Result<(), String> {
        if let Some(declared) = Self::public_bind_env_setting()? {
            self.public_bind_declared = declared;
        }
        Ok(())
    }

    /// 非空环境令牌优先；空值或未设置保留配置，不创建新凭据。
    /// 该机制不启用（见 [`Self::auth_token`]），这里只保持存量语义。
    pub fn resolve_auth_token(
        configured: Option<String>,
        environment: Option<std::ffi::OsString>,
    ) -> Result<Option<String>, String> {
        let environment = environment
            .map(|value| {
                value
                    .into_string()
                    .map_err(|_| "FILE_SERVER_PROXY_TOKEN must be valid UTF-8".to_owned())
            })
            .transpose()?;
        Ok(environment
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .or(configured))
    }

    pub fn apply_auth_token_env(&mut self) -> Result<(), String> {
        self.auth_token = Self::resolve_auth_token(
            self.auth_token.clone(),
            std::env::var_os("FILE_SERVER_PROXY_TOKEN"),
        )?;
        Ok(())
    }

    /// 两个超时上限的 env 覆盖，三种部署形态共用（`init` 时统一施加，与令牌同一条通道）：
    /// `FILE_SERVER_UPSTREAM_TIMEOUT_SECS` / `FILE_SERVER_RESPONSE_IDLE_SECS`。
    /// 未设保持配置里的值；合法正整数覆盖；非法值保持原值并留痕（见 [`resolve_timeout_secs`]）。
    pub fn apply_timeout_env(&mut self) {
        self.upstream_response_timeout_secs = resolve_timeout_secs(
            "FILE_SERVER_UPSTREAM_TIMEOUT_SECS",
            self.upstream_response_timeout_secs,
            std::env::var_os("FILE_SERVER_UPSTREAM_TIMEOUT_SECS"),
        );
        self.response_body_idle_secs = resolve_timeout_secs(
            "FILE_SERVER_RESPONSE_IDLE_SECS",
            self.response_body_idle_secs,
            std::env::var_os("FILE_SERVER_RESPONSE_IDLE_SECS"),
        );
    }

    /// 两个超时上限都必须大于 0。config.yml 能写出 0（env 通道不会）：上游超时为 0 时
    /// 每个请求立即 502，空闲预算为 0 时响应体在第一帧 Pending 就被终止——这种配置
    /// 在启动时拒绝，不让它变成一串查不出原因的 502。
    pub fn validate_timeouts(&self) -> Result<(), String> {
        if self.upstream_response_timeout_secs == 0 {
            return Err(
                "file-server proxy upstream_response_timeout_secs must be greater than zero \
                 (0 would time out every request; omit the field for the default)"
                    .into(),
            );
        }
        if self.response_body_idle_secs == 0 {
            return Err(
                "file-server proxy response_body_idle_secs must be greater than zero \
                 (0 would cut every streaming response; omit the field for the default)"
                    .into(),
            );
        }
        Ok(())
    }

    /// 分流规则纯函数（先按 [`ProxyRole`] 处理形态相关的沙箱文件端点，再按
    /// [`RoutePolicy`] 分派）：
    ///
    /// 沙箱文件管理的 12 个已登记端点（官方 route 清单的 method + path 精确匹配）在
    /// 全局策略分派**之前**按角色定向：[`ProxyRole::MainInstance`] → Rust 转发层
    /// （按用户定位并转发到其 agent 容器，主实例的本地 TS 读不到用户卷）；
    /// [`ProxyRole::ManagedAgent`] / [`ProxyRole::Standalone`] → 本地 TS（Rust 没有这个族，
    /// 即使全局策略是 `all_rust` 也不能交给 Rust）。该判定不受 `x-service-type` 影响；
    /// 未登记的沙箱路径、错配方法继续走下面的全局策略。
    ///
    /// - [`RoutePolicy::TsFirst`]：`/api/v1/userapp*` 前缀、`x-service-type: userapp`
    ///   header → Rust 上游，其余 → TS 上游。另有一条只在
    ///   [`Self::computer_domain_requires_rust`] 为 true 时生效的规则：computer 域
    ///   `x-service-type`（`computer-agent-runner` / `computer-normal-project`）→ Rust。
    ///   rcoder 主 pod 需要它：per-agent RBD 下用户工作区只在 agent 容器里，主 pod 的
    ///   TS 读不到，这些请求必须进 rcoder 的转发层。agent 容器里不成立：TS 就在自己
    ///   那块卷上，交给它服务
    /// - [`RoutePolicy::AllRust`]：一律 Rust 上游
    /// - [`RoutePolicy::AllTs`]：一律 TS 上游
    ///
    /// 例外（优先于策略）：`coordinated_dev_lifecycle` 开启时，dev 生命周期 7 端点
    /// 在**所有策略**下导向 Rust 上游——TS 无身份协调（多副本下误重建/误停），
    /// 这些端点必须由 Rust 协调器受理。
    pub fn upstream_port_for(&self, path: &str, service_type_header: Option<&str>) -> Upstream {
        self.upstream_port_for_method(&Method::GET, path, service_type_header)
    }

    /// 带方法的完整分流入口（[`Self::upstream_port_for`] 的 GET 便捷包装保留给只
    /// 关心路径的旧调用点；代理运行时与沙箱端点判定必须走这里）。
    pub fn upstream_port_for_method(
        &self,
        method: &Method,
        path: &str,
        service_type_header: Option<&str>,
    ) -> Upstream {
        if self.coordinated_dev_lifecycle && is_coordinated_dev_path(path) {
            return Upstream::Rust(self.rust_upstream_port);
        }
        // 沙箱文件管理的 12 个登记端点在全局策略之前按角色定向：生产 agent 策略是
        // all_rust 也必须能把这族交给容器内 TS（Rust 没有这个族）。
        if file_entry_policy::is_registered_sandbox_files_route(method, path) {
            return if self.role.sandbox_files_to_rust() {
                Upstream::Rust(self.rust_upstream_port)
            } else {
                Upstream::Ts(self.ts_upstream_port)
            };
        }
        let to_rust = match self.policy {
            RoutePolicy::TsFirst => {
                is_userapp_path(path)
                    || is_userapp_service_type(service_type_header)
                    || (self.computer_domain_requires_rust
                        && is_computer_domain_service_type(service_type_header))
            }
            RoutePolicy::AllRust => true,
            RoutePolicy::AllTs => false,
        };
        if to_rust {
            Upstream::Rust(self.rust_upstream_port)
        } else {
            Upstream::Ts(self.ts_upstream_port)
        }
    }
}

#[cfg(test)]
mod coordinated_dev_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn non_unicode_public_bind_is_not_an_unset_setting() {
        use std::os::unix::ffi::OsStringExt as _;
        assert!(
            FileServerProxyConfig::public_bind_os_setting(Some(std::ffi::OsString::from_vec(
                vec![0xff]
            )))
            .is_err()
        );
        assert_eq!(
            FileServerProxyConfig::public_bind_os_setting(None).unwrap(),
            None
        );
        assert_eq!(
            FileServerProxyConfig::public_bind_os_setting(Some("false".into())).unwrap(),
            Some(false)
        );
    }

    fn config(policy: RoutePolicy, coordinated: bool) -> FileServerProxyConfig {
        FileServerProxyConfig {
            policy,
            coordinated_dev_lifecycle: coordinated,
            ..FileServerProxyConfig::default()
        }
    }

    #[test]
    fn dev_lifecycle_paths_go_rust_in_all_policies_when_enabled() {
        for policy in [
            RoutePolicy::TsFirst,
            RoutePolicy::AllRust,
            RoutePolicy::AllTs,
        ] {
            let cfg = config(policy, true);
            for path in COORDINATED_DEV_PATHS {
                assert!(
                    matches!(cfg.upstream_port_for(path, None), Upstream::Rust(_)),
                    "{policy:?} {path} must route to rust"
                );
                // 尾斜杠容忍
                assert!(
                    matches!(
                        cfg.upstream_port_for(&format!("{path}/"), None),
                        Upstream::Rust(_)
                    ),
                    "{policy:?} {path}/ must route to rust"
                );
            }
        }
    }

    #[test]
    fn other_paths_keep_policy_semantics_when_enabled() {
        // build 域其余端点不受影响
        let ts_first = config(RoutePolicy::TsFirst, true);
        assert!(matches!(
            ts_first.upstream_port_for("/api/build/build", None),
            Upstream::Ts(_)
        ));
        assert!(matches!(
            ts_first.upstream_port_for("/api/project/list", None),
            Upstream::Ts(_)
        ));
        assert!(matches!(
            ts_first.upstream_port_for("/api/v1/userapp/dev/list", None),
            Upstream::Rust(_)
        ));
        // 前缀不误命中
        assert!(matches!(
            ts_first.upstream_port_for("/api/build/start-dev-2", None),
            Upstream::Ts(_)
        ));
        // AllTs 下非 dev 端点仍全走 TS（回退通道语义保留）
        let all_ts = config(RoutePolicy::AllTs, true);
        assert!(matches!(
            all_ts.upstream_port_for("/api/build/build", None),
            Upstream::Ts(_)
        ));
    }

    #[test]
    fn disabled_flag_keeps_legacy_routing_exactly() {
        let ts_first = config(RoutePolicy::TsFirst, false);
        for path in COORDINATED_DEV_PATHS {
            assert!(
                matches!(ts_first.upstream_port_for(path, None), Upstream::Ts(_)),
                "{path} must stay on ts when coordination disabled"
            );
        }
    }

    /// rcoder 主 pod 形态：computer 域（Java 下发的容器运行时类型）在 ts_first 下进 Rust 上游，
    /// 转发层必须可见——per-agent RBD 的用户工作区只在 agent 容器里，主 pod 的 TS 读不到。
    #[test]
    fn ts_first_routes_computer_domain_service_type_to_rust() {
        let ts_first = config(RoutePolicy::TsFirst, false);
        for (path, header) in [
            ("/api/computer/get-file-list", "computer-agent-runner"),
            ("/api/computer/files-update", "computer-normal-project"),
            ("/api/git/commit", "taskAgent"),
            ("/api/computer/static/6/c1/f.txt", "normalProject"),
        ] {
            assert!(
                matches!(
                    ts_first.upstream_port_for(path, Some(header)),
                    Upstream::Rust(_)
                ),
                "{path} + x-service-type={header} must route to rust"
            );
        }
        // userApp / pageApp / 无 header 仍走 TS（存量域不变）
        for (path, header) in [
            ("/api/project/list", Some("pageApp")),
            ("/api/project/list", Some("web-agent-runner")),
            ("/api/project/list", None),
        ] {
            assert!(
                matches!(ts_first.upstream_port_for(path, header), Upstream::Ts(_)),
                "{path} + header={header:?} must stay on ts"
            );
        }
    }

    /// agent 容器形态（`computer_domain_requires_rust = false`）：rcoder 把 RBD 用户的文件
    /// 请求转发到容器 :60000，由这里的代理按请求分流——computer 域和 git 交给 TS，
    /// 带 userApp 标记的仍交给 Rust。
    #[test]
    fn computer_domain_requests_go_to_ts_when_the_form_does_not_require_rust() {
        let container = FileServerProxyConfig {
            computer_domain_requires_rust: false,
            ..config(RoutePolicy::TsFirst, false)
        };
        for (path, header) in [
            ("/api/computer/get-file-list", "computer-agent-runner"),
            ("/api/computer/files-update", "computer-normal-project"),
            ("/api/git/commit", "taskAgent"),
            ("/api/computer/static/6/c1/f.txt", "normalProject"),
        ] {
            assert!(
                matches!(
                    container.upstream_port_for(path, Some(header)),
                    Upstream::Ts(_)
                ),
                "{path} + x-service-type={header} must route to ts in the agent container"
            );
        }
        for (path, header) in [
            ("/api/v1/userapp/dev/list", None),
            ("/api/project/list", Some("userapp")),
        ] {
            assert!(
                matches!(container.upstream_port_for(path, header), Upstream::Rust(_)),
                "{path} + header={header:?} must still route to rust"
            );
        }
    }

    #[test]
    fn the_switch_only_matters_for_ts_first() {
        for (policy, to_rust) in [(RoutePolicy::AllRust, true), (RoutePolicy::AllTs, false)] {
            let container = FileServerProxyConfig {
                computer_domain_requires_rust: false,
                ..config(policy, false)
            };
            assert_eq!(
                matches!(
                    container.upstream_port_for(
                        "/api/computer/get-file-list",
                        Some("computer-agent-runner")
                    ),
                    Upstream::Rust(_)
                ),
                to_rust,
                "{policy:?} ignores the switch"
            );
        }
    }

    /// 加这个字段之前写下的 config.yml 没有它：读出来必须是 true，主 pod 的分流不变。
    #[test]
    fn a_config_without_the_field_keeps_computer_domain_on_rust() {
        let parsed: FileServerProxyConfig = serde_json::from_str(
            r#"{"listen_port":60000,"rust_upstream_port":8086,"ts_upstream_port":60001,"policy":"ts_first"}"#,
        )
        .expect("a config written before the switch existed still parses");
        assert!(parsed.computer_domain_requires_rust);
        assert!(matches!(
            parsed.upstream_port_for("/api/computer/get-file-list", Some("computer-agent-runner")),
            Upstream::Rust(_)
        ));
        assert!(FileServerProxyConfig::default().computer_domain_requires_rust);
    }
}

/// 两个超时上限的契约：config.yml 不写这两个字段时缺省值与旧行为一致（300 / 120），
/// 显式值要能读进来（主 pod config.yml 与容器 env 是同一份契约）。
#[cfg(test)]
mod timeout_configuration_tests {
    use super::*;

    #[test]
    fn timeouts_default_to_the_documented_values() {
        let parsed: FileServerProxyConfig = serde_json::from_str(
            r#"{"listen_port":60000,"rust_upstream_port":8086,"ts_upstream_port":60001,"policy":"ts_first"}"#,
        )
        .expect("a config written before the timeouts existed still parses");
        assert_eq!(
            parsed.upstream_response_timeout_secs,
            DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_SECS
        );
        assert_eq!(
            parsed.response_body_idle_secs,
            DEFAULT_RESPONSE_BODY_IDLE_SECS
        );
        assert_eq!(
            FileServerProxyConfig::default().upstream_response_timeout_secs,
            DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_SECS
        );
        assert_eq!(
            FileServerProxyConfig::default().response_body_idle_secs,
            DEFAULT_RESPONSE_BODY_IDLE_SECS
        );
    }

    #[test]
    fn explicit_timeout_values_are_honoured() {
        let parsed: FileServerProxyConfig = serde_json::from_str(
            r#"{"listen_port":60000,"rust_upstream_port":8086,"ts_upstream_port":60001,
                "policy":"all_rust","upstream_response_timeout_secs":1800,
                "response_body_idle_secs":600}"#,
        )
        .expect("explicit timeout values parse");
        assert_eq!(parsed.upstream_response_timeout_secs, 1800);
        assert_eq!(parsed.response_body_idle_secs, 600);
    }

    /// env 覆盖规则（env 值由调用方传入）：未设与空白保持原值，合法正整数覆盖，
    /// 非法与 0 保持原值——0 不是"关闭超时"，那会让每个请求立即失败。
    #[test]
    fn timeout_env_values_override_only_when_valid() {
        for (environment, expected) in [
            (None, 300),
            (Some(""), 300),
            (Some("   "), 300),
            (Some(" 1800 "), 1800),
            (Some("1"), 1),
            (Some("0"), 300),
            (Some("abc"), 300),
            (Some("-1"), 300),
            (Some("1e3"), 300),
            (Some("99999999999999999999999"), 300),
        ] {
            assert_eq!(
                resolve_timeout_secs(
                    "FILE_SERVER_UPSTREAM_TIMEOUT_SECS",
                    300,
                    environment.map(std::ffi::OsString::from),
                ),
                expected,
                "env={environment:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_timeout_env_keeps_the_configured_value() {
        use std::os::unix::ffi::OsStringExt;
        assert_eq!(
            resolve_timeout_secs(
                "FILE_SERVER_UPSTREAM_TIMEOUT_SECS",
                300,
                Some(std::ffi::OsString::from_vec(vec![0xff, 0xfe])),
            ),
            300
        );
    }

    /// 0 在 config.yml 里写得出来，启动前必须被拒：上游超时为 0 每个请求立即 502，
    /// 空闲预算为 0 响应体在第一帧 Pending 就被终止。
    #[test]
    fn zero_timeouts_are_rejected_before_start() {
        let mut config = FileServerProxyConfig::default();
        config.validate_timeouts().expect("defaults are positive");

        config.upstream_response_timeout_secs = 0;
        let error = config
            .validate_timeouts()
            .expect_err("zero upstream timeout");
        assert!(error.contains("upstream_response_timeout_secs"), "{error}");

        config.upstream_response_timeout_secs = DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_SECS;
        config.response_body_idle_secs = 0;
        let error = config.validate_timeouts().expect_err("zero idle budget");
        assert!(error.contains("response_body_idle_secs"), "{error}");
    }
}

#[cfg(test)]
mod token_configuration_tests {
    use super::*;

    #[test]
    fn explicit_token_precedence_preserves_config_without_generating_credentials() {
        for (configured, environment, expected) in [
            (None, None, None),
            (None, Some(""), None),
            (Some("configured"), None, Some("configured")),
            (Some("configured"), Some("  "), Some("configured")),
            (Some("configured"), Some(" supplied "), Some("supplied")),
        ] {
            assert_eq!(
                FileServerProxyConfig::resolve_auth_token(
                    configured.map(str::to_owned),
                    environment.map(std::ffi::OsString::from)
                )
                .expect("valid token setting"),
                expected.map(str::to_owned)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn invalid_unicode_token_is_an_error_without_echoing_secret() {
        use std::os::unix::ffi::OsStringExt;
        let error = FileServerProxyConfig::resolve_auth_token(
            Some("configured-secret".into()),
            Some(std::ffi::OsString::from_vec(vec![0xff, 0xfe])),
        )
        .expect_err("invalid Unicode token");
        assert_eq!(error, "FILE_SERVER_PROXY_TOKEN must be valid UTF-8");
        assert!(!error.contains("configured-secret"));
    }

    #[test]
    fn config_debug_redacts_token() {
        let config = FileServerProxyConfig {
            auth_token: Some("secret-value".into()),
            ..Default::default()
        };
        let debug = format!("{config:?}");
        assert!(debug.contains("[redacted]"));
        assert!(!debug.contains("secret-value"));
    }
}

/// 沙箱文件管理族（TS 实现、Rust 未实现）的定向由进程角色决定，且对所有全局策略生效：
/// 主实例按 Rust 转发层，受管 agent / 独立 npm 交给本地 TS。
#[cfg(test)]
mod sandbox_files_route_tests {
    use super::*;

    const FAMILY: &str = "/api/sandbox-files/list";
    const UPLOAD: &str = "/api/sandbox-files/upload";

    fn config(role: ProxyRole, policy: RoutePolicy) -> FileServerProxyConfig {
        FileServerProxyConfig {
            role,
            policy,
            ..FileServerProxyConfig::default()
        }
    }

    /// 主实例（任意全局策略，含 all_rust / all_ts）：12 个沙箱端点都进 Rust 转发层，
    /// 不依赖 `x-service-type` 的取值；未登记路径/错配方法不受影响。
    #[test]
    fn main_pod_routes_registered_sandbox_endpoints_to_rust_before_policy() {
        for policy in [
            RoutePolicy::AllRust,
            RoutePolicy::TsFirst,
            RoutePolicy::AllTs,
        ] {
            let cfg = config(ProxyRole::MainInstance, policy);
            for header in [None, Some("computer-agent-runner"), Some("taskAgent")] {
                assert!(
                    matches!(
                        cfg.upstream_port_for_method(&Method::GET, FAMILY, header),
                        Upstream::Rust(_)
                    ),
                    "{policy:?} header={header:?}"
                );
            }
            assert!(matches!(
                cfg.upstream_port_for_method(&Method::POST, UPLOAD, None),
                Upstream::Rust(_)
            ));
            // 未登记路径 / 错配方法继续走全局策略（主实例角色只覆盖清单内 12 条）
            let expected_unregistered = match policy {
                RoutePolicy::AllRust => Upstream::Rust(cfg.rust_upstream_port),
                RoutePolicy::TsFirst | RoutePolicy::AllTs => Upstream::Ts(cfg.ts_upstream_port),
            };
            assert_eq!(
                cfg.upstream_port_for_method(&Method::POST, FAMILY, None),
                expected_unregistered,
                "{policy:?}"
            );
            assert_eq!(
                cfg.upstream_port_for_method(&Method::GET, "/api/sandbox-files/create-file", None),
                expected_unregistered,
                "{policy:?}"
            );
        }
    }

    /// 受管 agent 容器：`all_rust` 下也必须把这 12 个端点交给 TS（否则第二跳仍 404）；
    /// 其他路径维持原全局策略，`x-service-type` 不影响这组端点的定向。
    #[test]
    fn managed_agent_routes_registered_sandbox_endpoints_to_ts_even_under_all_rust() {
        let cfg = config(ProxyRole::ManagedAgent, RoutePolicy::AllRust);
        for method in [Method::GET, Method::HEAD] {
            assert!(matches!(
                cfg.upstream_port_for_method(&method, FAMILY, None),
                Upstream::Ts(_)
            ));
        }
        assert!(matches!(
            cfg.upstream_port_for_method(&Method::POST, UPLOAD, None),
            Upstream::Ts(_)
        ));
        for header in [
            Some("computer-agent-runner"),
            Some("taskAgent"),
            Some("userapp"),
        ] {
            assert!(
                matches!(
                    cfg.upstream_port_for_method(&Method::GET, FAMILY, header),
                    Upstream::Ts(_)
                ),
                "header={header:?}"
            );
        }
        // 普通 Computer / Git / userApp 路径保持 all_rust 下的既有去向
        assert!(matches!(
            cfg.upstream_port_for("/api/computer/fs/roots", Some("computer-agent-runner")),
            Upstream::Rust(_)
        ));
        assert!(matches!(
            cfg.upstream_port_for("/api/git/commit", Some("taskAgent")),
            Upstream::Rust(_)
        ));
        // 未登记方法/路径不走沙箱定向
        assert!(matches!(
            cfg.upstream_port_for_method(&Method::POST, FAMILY, None),
            Upstream::Rust(_)
        ));
    }

    /// 受管 agent 的 ts_first：非沙箱路径沿用原有规则（computer 域还是交给 TS），
    /// userApp 标记仍进 Rust。
    #[test]
    fn managed_agent_ts_first_keeps_existing_rules_for_other_paths() {
        let cfg = config(ProxyRole::ManagedAgent, RoutePolicy::TsFirst);
        assert!(matches!(
            cfg.upstream_port_for("/api/v1/userapp/dev/list", Some("userapp")),
            Upstream::Rust(_)
        ));
        assert!(matches!(
            cfg.upstream_port_for("/api/sandbox-files-other/list", None),
            Upstream::Ts(_)
        ));
    }

    /// 独立 npm 二进制：沙箱端点同样交给本地 TS（即使默认 all_rust）。
    #[test]
    fn standalone_routes_registered_sandbox_endpoints_to_local_ts() {
        for policy in two_policies() {
            let cfg = config(ProxyRole::Standalone, policy);
            assert!(matches!(
                cfg.upstream_port_for_method(&Method::GET, FAMILY, None),
                Upstream::Ts(_)
            ));
            assert!(matches!(
                cfg.upstream_port_for_method(&Method::POST, UPLOAD, None),
                Upstream::Ts(_)
            ));
            assert_eq!(
                matches!(
                    cfg.upstream_port_for("/api/computer/fs/roots", None),
                    Upstream::Rust(_)
                ),
                policy == RoutePolicy::AllRust,
                "{policy:?} keeps non-sandbox paths on its global policy"
            );
        }
    }

    fn two_policies() -> [RoutePolicy; 2] {
        [RoutePolicy::AllRust, RoutePolicy::TsFirst]
    }

    /// 段边界：前缀相同的不同族不受这条规则影响。
    #[test]
    fn lookalike_prefixes_keep_their_policy_result() {
        for role in [
            ProxyRole::MainInstance,
            ProxyRole::ManagedAgent,
            ProxyRole::Standalone,
        ] {
            let cfg = config(role, RoutePolicy::TsFirst);
            assert!(matches!(
                cfg.upstream_port_for_method(&Method::GET, "/api/sandbox-files-other/list", None),
                Upstream::Ts(_)
            ));
        }
    }

    /// 旧 config.yml 没有 role 字段：读出来是主实例（沙箱端点进 Rust 转发层），
    /// 不因为旧字段消失或默认值变化而把请求送到主实例本地 TS。
    #[test]
    fn a_config_without_the_role_defaults_to_main_instance() {
        let parsed: FileServerProxyConfig = serde_json::from_str(
            r#"{"listen_port":60000,"rust_upstream_port":8086,"ts_upstream_port":60001,"policy":"ts_first"}"#,
        )
        .expect("a config written before the role existed still parses");
        assert_eq!(parsed.role, ProxyRole::MainInstance);
        assert!(matches!(
            parsed.upstream_port_for_method(&Method::GET, FAMILY, None),
            Upstream::Rust(_)
        ));
        assert_eq!(
            FileServerProxyConfig::default().role,
            ProxyRole::MainInstance
        );
    }
}
