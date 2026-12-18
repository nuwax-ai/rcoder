//! 分流代理配置与路由策略（纯函数域，无 IO）。

use serde::{Deserialize, Serialize};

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
    /// ts_first 下，`/api/sandbox-files/*`（沙箱文件管理，云电脑管理界面）是否交给 Rust。
    /// 这个族由 TS nuwax-file-server 实现，Rust file-server 没有。**默认 true**：rcoder
    /// 主 pod 的 TS 读不到用户容器里的卷，这类请求必须进 rcoder 的 computer 转发层
    /// （按 `x-user-id` 定位并转发到用户容器，由容器里的 TS 服务）。agent 容器与 npm
    /// 独立形态设为 false——那里的 TS 就在沙箱卷上，交给它服务；交给 Rust 只会 404。
    /// 旧 config.yml 无此字段 → true。
    #[serde(default = "default_sandbox_files_requires_rust")]
    pub sandbox_files_requires_rust: bool,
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
            .field(
                "sandbox_files_requires_rust",
                &self.sandbox_files_requires_rust,
            )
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

fn default_sandbox_files_requires_rust() -> bool {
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
            sandbox_files_requires_rust: default_sandbox_files_requires_rust(),
            upstream_response_timeout_secs: default_upstream_response_timeout_secs(),
            response_body_idle_secs: default_response_body_idle_secs(),
        }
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
    /// `x-service-type`（开关 `computer_domain_requires_rust`）与 `/api/sandbox-files*`
    /// 前缀（开关 `sandbox_files_requires_rust`）也进 Rust 上游，详见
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

/// 沙箱文件管理族判定的 path 判据（单一事实源
/// [`shared_types::file_entry_policy::is_sandbox_files_path`]）。要不要因此进 Rust 由
/// [`FileServerProxyConfig::sandbox_files_requires_rust`] 决定。
fn is_sandbox_files_path(path: &str) -> bool {
    shared_types::file_entry_policy::is_sandbox_files_path(path)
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

    /// 分流规则纯函数（按 [`RoutePolicy`] 分派）：
    /// - [`RoutePolicy::TsFirst`]：`/api/v1/userapp*` 前缀、`x-service-type: userapp`
    ///   header → Rust 上游，其余 → TS 上游。另有一条只在
    ///   [`Self::computer_domain_requires_rust`] 为 true 时生效的规则：computer 域
    ///   `x-service-type`（`computer-agent-runner` / `computer-normal-project`）→ Rust。
    ///   rcoder 主 pod 需要它：per-agent RBD 下用户工作区只在 agent 容器里，主 pod 的
    ///   TS 读不到，这些请求必须进 rcoder 的转发层（[RBD 用户]→容器 / [共享用户]→本地
    ///   共享卷）。agent 容器里不成立：TS 就在自己那块卷上，交给它服务
    ///   同理，[`Self::sandbox_files_requires_rust`] 为 true 时 `/api/sandbox-files*` →
    ///   Rust：这个族由 TS 实现、Rust 没有，主 pod 只负责把它转发到用户容器；agent
    ///   容器与 npm 独立形态不启用，交给就在沙箱卷上的 TS。该族按路径直接由这个开关
    ///   决定，不受上面两条 header 规则影响
    /// - [`RoutePolicy::AllRust`]：一律 Rust 上游
    /// - [`RoutePolicy::AllTs`]：一律 TS 上游
    ///
    /// 例外（优先于策略）：`coordinated_dev_lifecycle` 开启时，dev 生命周期 7 端点
    /// 在**所有策略**下导向 Rust 上游——TS 无身份协调（多副本下误重建/误停），
    /// 这些端点必须由 Rust 协调器受理。
    pub fn upstream_port_for(&self, path: &str, service_type_header: Option<&str>) -> Upstream {
        if self.coordinated_dev_lifecycle && is_coordinated_dev_path(path) {
            return Upstream::Rust(self.rust_upstream_port);
        }
        let to_rust = match self.policy {
            RoutePolicy::TsFirst => {
                // 沙箱文件管理族按路径确定性地归自己的开关：不能走后面的 OR——带
                // computer 域头时会被 computer_domain_requires_rust 先送进没有这个族
                // 实现的 Rust（npm 独立形态两个开关取值正好相反）。
                if is_sandbox_files_path(path) {
                    self.sandbox_files_requires_rust
                } else {
                    is_userapp_path(path)
                        || is_userapp_service_type(service_type_header)
                        || (self.computer_domain_requires_rust
                            && is_computer_domain_service_type(service_type_header))
                }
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

/// 沙箱文件管理族（TS 实现、Rust 未实现）在 ts_first 下的去向由形态决定：rcoder 主 pod
/// 按路径进 Rust 转发层，agent 容器与 npm 独立形态交给就在沙箱卷上的 TS。
#[cfg(test)]
mod sandbox_files_route_tests {
    use super::*;

    const FAMILY: &str = "/api/sandbox-files/list";

    fn config(sandbox_files_requires_rust: bool) -> FileServerProxyConfig {
        FileServerProxyConfig {
            sandbox_files_requires_rust,
            ..FileServerProxyConfig::default()
        }
    }

    /// 主 pod 形态：按路径进 Rust，不依赖 `x-service-type` 的取值。
    #[test]
    fn main_pod_routes_the_family_to_rust_by_path() {
        let cfg = config(true);
        for header in [None, Some("computer-agent-runner"), Some("taskAgent")] {
            assert!(
                matches!(cfg.upstream_port_for(FAMILY, header), Upstream::Rust(_)),
                "header={header:?}"
            );
        }
        assert!(matches!(
            cfg.upstream_port_for("/api/sandbox-files", None),
            Upstream::Rust(_)
        ));
    }

    /// agent 容器 / npm 独立形态：按路径交给 TS（Rust 没有这个族），带什么 header 都一样；
    /// userApp 标记在别的路径上仍进 Rust。
    #[test]
    fn forms_with_a_local_typescript_leave_the_family_to_it() {
        let cfg = config(false);
        for header in [
            None,
            Some("computer-agent-runner"),
            Some("taskAgent"),
            Some("userapp"),
        ] {
            assert!(
                matches!(cfg.upstream_port_for(FAMILY, header), Upstream::Ts(_)),
                "header={header:?}"
            );
        }
        assert!(matches!(
            cfg.upstream_port_for("/api/v1/userapp/dev/list", Some("userapp")),
            Upstream::Rust(_)
        ));
    }

    /// 段边界：前缀相同的不同族不受这条规则影响。
    #[test]
    fn lookalike_prefixes_keep_their_policy_result() {
        assert!(matches!(
            config(true).upstream_port_for("/api/sandbox-files-other/list", None),
            Upstream::Ts(_)
        ));
    }

    /// 开关只作用于 ts_first。
    #[test]
    fn the_switch_only_matters_for_ts_first() {
        for (policy, to_rust) in [(RoutePolicy::AllRust, true), (RoutePolicy::AllTs, false)] {
            let cfg = FileServerProxyConfig {
                policy,
                sandbox_files_requires_rust: !to_rust,
                ..FileServerProxyConfig::default()
            };
            assert_eq!(
                matches!(cfg.upstream_port_for(FAMILY, None), Upstream::Rust(_)),
                to_rust,
                "{policy:?} ignores the switch"
            );
        }
    }

    /// 加这个字段之前写下的 config.yml（主 pod）没有它：读出来必须是 true。
    #[test]
    fn a_config_without_the_field_routes_the_family_to_rust() {
        let parsed: FileServerProxyConfig = serde_json::from_str(
            r#"{"listen_port":60000,"rust_upstream_port":8086,"ts_upstream_port":60001,"policy":"ts_first"}"#,
        )
        .expect("a config written before the switch existed still parses");
        assert!(parsed.sandbox_files_requires_rust);
        assert!(matches!(
            parsed.upstream_port_for(FAMILY, None),
            Upstream::Rust(_)
        ));
        assert!(FileServerProxyConfig::default().sandbox_files_requires_rust);
    }
}
