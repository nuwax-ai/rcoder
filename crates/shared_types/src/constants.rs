//! 全局常量定义
//!
//! 集中管理所有服务端口、超时等配置常量

use std::sync::OnceLock;

// === Feature 开关 (启动读一次, 进程级不可变) ===

/// 所有 feature 开关集合 (启动时从 env 读一次, 进程级不可变)。
///
/// 收紧在入口读 env ([`FeatureFlags::init`]), 避免散落多处 `std::env::var`;
/// 调用点经 [`FeatureFlags::get`] 或便捷函数 (`per_agent_pvc_enabled` 等) 读单例。
#[derive(Debug, Clone, Copy)]
pub struct FeatureFlags {
    /// 主线 Web/Computer per-agent PVC (per-agent subvolume + 配额 + lazy mv + batch migrate)
    pub per_agent_pvc: bool,
    /// 主线 Web/Computer per-agent RBD (RWO 块盘 + 转发层 + wake-on-forward;
    /// 与 per_agent_pvc(subvolume 变体)互斥 —— 挂根聚合/懒迁移与 RBD 转发路径冲突)
    pub per_agent_rbd: bool,
    /// Userapp per-app PVC (新功能, 独立于主线; 依赖 cephfs-root 派生挂载 + SC Immediate)
    pub userapp_per_app_pvc: bool,
    /// rcoder 嵌入 Rust file-server (替代 nuwax-file-server 独立进程)
    pub embed_file_server: bool,
    /// 启动后台批量迁移 (共享 PVC 老数据 → per-agent, 一次性)
    pub batch_migrate_on_startup: bool,
    /// 迁移与补迁把 `.cache/` 也带上（[`WORKSPACE_MIGRATION_KEEP_CACHE_ENV`]）。
    /// 默认 false：排除 `.cache/`——全量迁移时新旧两份并存，多一份 `.cache` 就多一份在途量
    /// （见 [`WORKSPACE_MIGRATION_FILTERS`]）。
    pub migration_keep_cache: bool,
}

impl FeatureFlags {
    fn from_env() -> Self {
        Self {
            per_agent_pvc: env_flag("RCODER_PER_AGENT_PVC_ENABLED"),
            per_agent_rbd: env_flag("RCODER_PER_AGENT_RBD_ENABLED"),
            userapp_per_app_pvc: env_flag("RCODER_USERAPP_PER_APP_PVC_ENABLED"),
            embed_file_server: env_flag("RCODER_EMBED_FILE_SERVER"),
            batch_migrate_on_startup: env_flag("RCODER_BATCH_MIGRATE_ON_STARTUP"),
            migration_keep_cache: env_flag(WORKSPACE_MIGRATION_KEEP_CACHE_ENV),
        }
    }

    /// 启动时调一次: 读 env 初始化 + eprintln 打印状态 (console, tracing 未就绪也可见)。
    /// 重复调用安全 (幂等, 日志会重复打印 — main 只调一次)。
    pub fn init() {
        let f = FEATURE_FLAGS.get_or_init(Self::from_env);
        // 互斥 fail-fast: 双开必出数据路由错乱(subvolume 挂根聚合读 vs RBD 转发),
        // 启动即死好过运行期静默写错卷。
        if f.per_agent_pvc && f.per_agent_rbd {
            panic!(
                "RCODER_PER_AGENT_PVC_ENABLED 与 RCODER_PER_AGENT_RBD_ENABLED 互斥, \
                 不允许同时开启 (subvolume 聚合路径与 RBD 转发路径冲突)"
            );
        }
        eprintln!(
            "🔧 [FEATURE_FLAGS] per_agent_pvc={} per_agent_rbd={} userapp_per_app_pvc={} embed_file_server={} batch_migrate_on_startup={} migration_keep_cache={}",
            f.per_agent_pvc,
            f.per_agent_rbd,
            f.userapp_per_app_pvc,
            f.embed_file_server,
            f.batch_migrate_on_startup,
            f.migration_keep_cache
        );
    }

    /// 取单例; 未 [`Self::init`] 时 lazy 读 env (测试 / 忘记 init 兜底, 保证永远可用)。
    pub fn get() -> &'static FeatureFlags {
        FEATURE_FLAGS.get_or_init(Self::from_env)
    }
}

static FEATURE_FLAGS: OnceLock<FeatureFlags> = OnceLock::new();

/// 读 bool env (`true`/`1` → true, 其余含未设 → false)。
fn env_flag(key: &str) -> bool {
    parse_env_flag(std::env::var(key).ok().as_deref())
}

/// bool env 取值解析：仅 `true`/`1` 视为开启；未设或未知值一律 false
/// （fail-open：开关判不出来时按未开启处理，保持旧行为）。
fn parse_env_flag(value: Option<&str>) -> bool {
    matches!(value, Some("true") | Some("1"))
}

/// 主线 per-agent PVC 开关 (便捷访问, 内部读 [`FeatureFlags`] 单例)。
pub fn per_agent_pvc_enabled() -> bool {
    FeatureFlags::get().per_agent_pvc
}

/// 主线 per-agent RBD 开关 (便捷访问, 内部读 [`FeatureFlags`] 单例)。
pub fn per_agent_rbd_enabled() -> bool {
    FeatureFlags::get().per_agent_rbd
}

/// per-agent workspace 的迁移状态（PVC annotation 投影, 判据层单一事实源）。
///
/// 两阶段迁移的状态机:
/// ```text
/// (无 PVC) ──phase-a──► PVC 存在 + NotMigrated ──cutover──► PVC 存在 + Migrated
///                              │                                │
///                        用户照常共享卷读写               agent 挂 RBD + 请求转发
///                        (预同步期双份共存)               (共享卷保留作回滚)
/// ```
/// `Migrated` 是 agent 卷选择与转发判据的**唯一**开关——不是"PVC 存在"
/// (预同步期 PVC 已存在但用户仍在共享卷, agent 重建若挂 RBD 旧副本即丢写)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceMigrationState {
    /// 未迁移: PVC 可能存在(phase-a 预同步中)或不存在; 用户走共享卷。
    NotMigrated,
    /// 已迁移: cutover 完成; agent 挂 RBD, 请求走转发层。
    Migrated,
}

impl WorkspaceMigrationState {
    /// PVC annotation 值词表（持久化形态）。
    pub fn as_annotation(self) -> Option<&'static str> {
        match self {
            Self::NotMigrated => None, // 不写 annotation = 未迁移（缺省语义）
            Self::Migrated => Some("migrated"),
        }
    }

    /// 从 PVC annotation 值解析; 无法识别的值按 [`Self::NotMigrated`]（fail-safe:
    /// 认不出的一律按未迁移, 不会把用户误切到 RBD）。
    pub fn from_annotation(value: Option<&str>) -> Self {
        match value {
            Some("migrated") => Self::Migrated,
            _ => Self::NotMigrated,
        }
    }
}

/// per-agent workspace PVC 的迁移状态 annotation key。
pub const WORKSPACE_MIGRATION_ANNOTATION: &str = "rcoder.io/workspace-migration";

/// agent 容器的"绑定用户"环境变量：值为这个容器独占的 per-agent 卷所属的 user_id。
///
/// rcoder 只在 per-agent 卷形态 + computer 族时注入；容器内各组件据此切换到
/// "单用户卷"视角（工作区根就是 `/home/user`，没有 `{user_id}` 这一层）。
/// 不存在即共享卷形态。
pub const AGENT_BOUND_USER_ID_ENV: &str = "RCODER_AGENT_BOUND_USER_ID";

/// 读 [`AGENT_BOUND_USER_ID_ENV`]：去掉首尾空白后非空才算绑定了用户。
///
/// 容器里判断"我是不是 per-agent 卷形态"的唯一入口——文件服务器切换单用户
/// 布局、磁盘采样决定采不采，都走这里，不各自解析环境变量。
pub fn agent_bound_user_id() -> Option<String> {
    std::env::var(AGENT_BOUND_USER_ID_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// 迁移同步模式（rclone sync 的两种档）。
///
/// - `Full`：phase-a 预同步（首轮全量, 限速 `--bwlimit` 防 OSD 写风暴）
/// - `Incremental`：cutover 切换增量（只补变化, 不限速求快; agent 已停,
///   数据面冻结, 增量体积极小）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceSyncMode {
    Full,
    Incremental,
}

impl WorkspaceSyncMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Incremental => "incremental",
        }
    }
}

/// 迁移 Job 的 rclone 过滤规则（有序，rclone 先匹配先生效）——与 k8s/migration 脚本同词表。
/// 这是默认规则；要把 `.cache/` 也迁，置 [`WORKSPACE_MIGRATION_KEEP_CACHE_ENV`]，
/// 生效的是 [`WORKSPACE_MIGRATION_FILTERS_KEEPING_CACHE`]（取法见 [`workspace_migration_filters`]）。
///
/// 默认只排除纯缓存：`.cache/`（任何层级）与 npm 的 `_npx/`。其余一律迁，包括 node_modules 与
/// dist：它们不是无引用的"可重建数据"——工具链自己就靠它们（pnpm 只凭
/// `.tools/pnpm/<版本>/bin` 目录存在就当已安装，node_modules 没迁过来就报
/// `spawnSync …/bin/pnpm ENOENT`），项目也要靠它们才能直接跑起来。
///
/// `.cache/` 默认不迁是为了空间：存量迁移期间新旧两份并存，多迁一份 `.cache` 就多一份在途量。
/// 但它不只是缓存——opencode 的安装目录（`.cache/opencode/bin`）、浏览器的用户数据目录
/// （`.cache/chromium/Default`）、下载好的浏览器（`.cache/ms-playwright`）和模型
/// （`.cache/huggingface`）都在里面，丢了不会自己回来，内网用户未必能重新下载；补迁与同步
/// 共用这份规则，迁完后用补迁也补不回来。需要保留的环境用开关整体打开。
pub const WORKSPACE_MIGRATION_FILTERS: &[&str] = &["- .cache/", "- .npm/_npx/"];

/// 保留 `.cache/` 时的规则：去掉最前的 `- .cache/`，其余与 [`WORKSPACE_MIGRATION_FILTERS`] 相同。
pub const WORKSPACE_MIGRATION_FILTERS_KEEPING_CACHE: &[&str] = &["- .npm/_npx/"];

/// 置 `true`/`1` 时迁移与补迁把 `.cache/` 也带上；未设或其他值按默认规则迁（同其他开关的 fail-open）。
pub const WORKSPACE_MIGRATION_KEEP_CACHE_ENV: &str = "RCODER_MIGRATION_KEEP_CACHE";

/// 当前进程生效的迁移过滤规则：同步与补迁共用，所以重跑幂等。
pub fn workspace_migration_filters() -> &'static [&'static str] {
    workspace_migration_filters_for(FeatureFlags::get().migration_keep_cache)
}

/// [`workspace_migration_filters`] 的纯函数形态：是否保留 `.cache/` → 规则。
pub fn workspace_migration_filters_for(keep_cache: bool) -> &'static [&'static str] {
    if keep_cache {
        WORKSPACE_MIGRATION_FILTERS_KEEPING_CACHE
    } else {
        WORKSPACE_MIGRATION_FILTERS
    }
}

/// 补迁请求：往**已迁移**用户的 per-agent 卷上，从共享卷只补目标上没有的文件
/// （`rclone copy --ignore-existing`——不覆盖、不删除；与 k8s/migration 的 backfill 同语义）。
///
/// 过滤规则与同步共用（[`workspace_migration_filters`]），所以重跑幂等。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceBackfill {
    /// 范围：用户目录下的相对路径，或两种通配写法——[`WORKSPACE_BACKFILL_ALL`]（整棵树）、
    /// [`WORKSPACE_BACKFILL_PROJECTS`]（顶层非点开头的目录=项目，只取源与目标都有的）。
    /// 空 = 顶层点目录里源与目标都有的（工具链状态：pnpm 的版本切换目录与全局包、编辑器扩展…）。
    pub paths: Vec<String>,
    /// 只补匹配这些模式的条目（相对范围之下任意层级，如 `node_modules/**`）。空 = 范围之内全部。
    pub only: Vec<String>,
}

/// 补迁范围的通配写法：整棵树。切换之后用户删掉的东西都会被补回来，只在明确要这样做时用。
pub const WORKSPACE_BACKFILL_ALL: &str = ".";

/// 补迁范围的通配写法：home 顶层非点开头的目录（项目）里源与目标都有的。
/// 切换后用户删掉的项目不会复活。
pub const WORKSPACE_BACKFILL_PROJECTS: &str = "*";

impl WorkspaceBackfill {
    /// 入口校验（纯函数，供 HTTP 层与运行时层各拦一次）：范围与模式的形态、数量上限。
    /// 错误必须是确定性拒绝——调用方在任何副作用之前就把它拒掉。
    pub fn validate(&self) -> Result<(), String> {
        let paths = crate::validation::WORKSPACE_BACKFILL_MAX_PATHS;
        if self.paths.len() > paths {
            return Err(format!(
                "backfill accepts at most {paths} paths, got {}",
                self.paths.len()
            ));
        }
        let patterns = crate::validation::WORKSPACE_BACKFILL_MAX_ONLY_PATTERNS;
        if self.only.len() > patterns {
            return Err(format!(
                "backfill accepts at most {patterns} only-patterns, got {}",
                self.only.len()
            ));
        }
        for path in &self.paths {
            crate::validation::validate_workspace_backfill_path(path)?;
        }
        for pattern in &self.only {
            crate::validation::validate_workspace_backfill_only_pattern(pattern)?;
        }
        Ok(())
    }
}

/// 补迁 Job 的结果（从 Job 日志里读出来的）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceBackfillReport {
    /// 拷过的范围（相对用户目录）。
    pub copied: Vec<String>,
    /// 源上没有、跳过的范围。
    pub skipped: Vec<String>,
}

/// 迁移同步 Job 的 label（运维识别/清理用）。
pub const WORKSPACE_MIGRATION_JOB_LABEL: &str = "rcoder.io/workspace-migration";

// Userapp K8s 永远 per-app (代码不读开关, 无分裂);
// FeatureFlags.userapp_per_app_pvc 字段保留供启动日志 + chart cephfs-root 派生标记。

// === 端口配置 ===

/// gRPC 服务默认端口
///
/// agent_runner gRPC 服务监听端口
pub const GRPC_DEFAULT_PORT: u16 = 50051;

/// HTTP 服务默认端口
///
/// agent_runner HTTP 服务（健康检查等）端口
pub const HTTP_DEFAULT_PORT: u16 = 8086;

/// noVNC 服务端口
///
/// agent_runner noVNC 服务端口（Web VNC 访问）
pub const NOVNC_PORT: u16 = 6080;

/// Xvnc RFB 后端端口
///
/// 容器内 Xvnc 进程监听的 RFB（Remote Frame Buffer）端口，websockify
/// （NOVNC_PORT=6080）代理到此端口。VNC 状态探测必须读到该端口返回的
/// RFB 协议版本串（`RFB 003.00x\n`）才能证明 Xvnc 真在处理连接——
/// 仅 TCP connect 成功（端口 listen）不能排除 Xvnc 卡死/僵尸。
pub const XVNC_RFB_PORT: u16 = 5900;

/// ttyd 本体端口（恒为 7681）
///
/// 容器内 ttyd 进程监听端口。computer/web 两种 ttyd 场景下，agent_runner 的 ws 中间层
/// （`WS_TERMINAL_PORT`=17681）都用此常量 connect 本地 ttyd；ttyd 本身不再对外，
/// Pingora 只连 ws 中间层（17681）。
pub const TTYD_PORT: u16 = 7681;

/// agent_runner WS 终端中间层端口（computer ttyd 场景）
///
/// agent_runner 用 tokio-tungstenite 在浏览器和本地 ttyd 之间做 WS 中间控制层，监听此端口；
/// Pingora 的 TtydProxy（/computer/ttyd/*）路由到此端口。ttyd 本体仍在 TTYD_PORT（7681），
/// 仅 agent_runner 内部连接，不对外暴露（K8s Service 暴露此 17681 而非 ttyd 7681）。
pub const WS_TERMINAL_PORT: u16 = 17681;

/// dbx-web 端口（agent-runner 与 app-runtime 容器恒为 4224）
///
/// DBX 数据库 Web GUI（60+ 数据库），两镜像 supervisor 均恒起（无 CLI 参数，全 env 配置）。
/// 经 Pingora `/api/v1/userapp/proxy/dbx/dev/{user_id}/{app_id}`（UserappBuilder 开发容器）与
/// `/api/v1/userapp/proxy/dbx/prod/{user_id}/{app_id}`（Userapp 运行容器）两阶段代理暴露；
/// dbx 前端运行时自推断 base path（webPath.ts），代理剥前缀直连 root 模式即可。
pub const DBX_PORT: u16 = 4224;

/// 输入法服务端口（agent-runner 容器内 fcitx/ime 桥接服务，恒为 6091）
///
/// agent_runner 镜像 supervisor 恒起；Pingora 的 ImeProxy（computer `/computer/ime/*`
/// 与 userapp `/userapp/ime/{app_id}/*` 两族）按 `{host}:6091` 拨上游——K8s 下
/// host 为 per-app Service FQDN，Service 端口清单须声明（未声明无转发规则）。
pub const IME_PORT: u16 = 6091;

/// userApp 应用统一入口端口（pingap 监听，恒为 9080）
///
/// 容器内 app-cli 编排的 pingap 统一入口：dev 容器（UserappBuilder，manifest 流程
/// `start_dev_manifest` 恒起 pingap）与 prod 运行容器（release 流程 pin 唯一 HTTP 端口）
/// 同值。Pingora 应用流量族 `/api/v1/userapp/proxy/app/{dev,prod}/{user_id}/{app_id}` 免端口——
/// 内部固定拨此端口，调用方无需传端口。
/// 与 app-cli 本地 `PINGAP_PORT`（crates/app-cli/src/proxy/pingap.rs，因 workspace
/// exclude 锁隔离不便引 shared_types）同值互指，两处须同步改。
pub const APP_ENTRY_PORT: u16 = 9080;

/// agent-runner 内嵌 file-server 端口
///
/// agent-runner 内嵌的 file-server 监听端口（Userapp workspace build / package 下载；
/// rcoder 的 prepare 与 agent-runner build 都走它）。四方共用此单一来源,避免各处硬编码
/// `60_000` 漂移:
/// - file-server 自身默认监听端口（可被 `FILE_SERVER_PORT`/`PORT` env 覆盖）
/// - docker_manager 在 K8s Service/containerPort 上暴露该端口
/// - rcoder `userapp_publish` 连接该端口
/// - file-server-proxy 对外入口端口（rcoder 主 pod 与 agent-runner 容器双形态）
pub const AGENT_FILE_SERVER_PORT: u16 = 60_000;

/// TS nuwax-file-server 的容器内部端口（file-server-proxy 的存量域上游；
/// 60000 由代理接管后 TS 恒退此端口，两形态热切换零重启）。
pub const NUWAX_FILE_SERVER_INTERNAL_PORT: u16 = 60_001;

// === K8s 配置 ===

/// K8s 集群域名环境变量名
pub const K8S_CLUSTER_DOMAIN_ENV: &str = "RCODER_K8S_CLUSTER_DOMAIN";

/// K8s 默认集群域名
pub const K8S_DEFAULT_CLUSTER_DOMAIN: &str = "cluster.local";

/// 获取 K8s 集群域名
///
/// 从环境变量 `RCODER_K8S_CLUSTER_DOMAIN` 获取，如果未设置则返回默认值 "cluster.local"
pub fn get_k8s_cluster_domain() -> String {
    std::env::var(K8S_CLUSTER_DOMAIN_ENV).unwrap_or_else(|_| K8S_DEFAULT_CLUSTER_DOMAIN.to_string())
}

/// 判断是否是 K8s 运行时（通过 features flag）
///
/// 返回 `true` 表示当前是 K8s 运行时，`false` 表示 Docker 运行时
pub fn is_kubernetes_runtime() -> bool {
    cfg!(feature = "kubernetes")
}

/// 判断是否是 deploy-host 宿主机运行形态（通过 feature flag）
///
/// 与 [`is_kubernetes_runtime`] 对偶的编译期判定：宿主机原生运行的控制平面，
/// agent 寻址一律经 published-port 注册表（[`crate::published`]) 拨 loopback。
pub fn is_deploy_host() -> bool {
    cfg!(feature = "deploy-host")
}

/// 构建 K8s Service FQDN
///
/// # 参数
/// - `container_name`: 容器名称
/// - `namespace`: K8s namespace
/// - `cluster_domain`: K8s 集群域名
///
/// # 返回
/// K8s Service FQDN，格式如 `container-svc.namespace.svc.cluster.local`
pub fn build_k8s_service_fqdn(
    container_name: &str,
    namespace: &str,
    cluster_domain: &str,
) -> String {
    format!(
        "{}-svc.{}.svc.{}",
        container_name, namespace, cluster_domain
    )
}

/// 构建后端地址
///
/// 根据运行环境自动选择后端地址：
/// - K8s 环境：使用 K8s Service FQDN（格式：`container-svc.namespace.svc.cluster.local`）
/// - Docker 环境：使用容器 IP（格式：`192.168.1.100`）
///
/// # 参数
/// - `container_name`: 容器名称（用于 K8s Service FQDN 构建）
/// - `container_ip`: 容器 IP（Docker 环境使用）
/// - `namespace`: K8s namespace
/// - `cluster_domain`: K8s 集群域名
///
/// # 返回
/// 后端地址，格式如 `host`（不含端口）
pub fn build_backend_addr(
    container_name: &str,
    container_ip: &str,
    namespace: &str,
    cluster_domain: &str,
) -> String {
    if is_deploy_host() {
        // 宿主机形态：返回注册表查表键（地址经 build_grpc_addr/build_http_addr
        // 查 published-port 组装 127.0.0.1:host_port）。macOS 宿主机无法路由
        // 容器网段 IP，也无法解析集群内 FQDN，发布端口是唯一可达路径。
        container_name.to_string()
    } else if is_kubernetes_runtime() {
        // K8s 环境：使用 K8s Service FQDN
        build_k8s_service_fqdn(container_name, namespace, cluster_domain)
    } else {
        // Docker 环境：使用容器 IP
        container_ip.to_string()
    }
}

/// Missing deploy-host reach registration or port binding.
#[derive(Debug, thiserror::Error)]
#[error("container address not ready: {container}:{port}")]
pub struct ReachNotReady {
    pub container: String,
    pub port: u16,
}

impl From<ReachNotReady> for crate::AppError {
    fn from(error: ReachNotReady) -> Self {
        Self::with_message(crate::error_codes::ERR_BACKEND_ERROR, error.to_string())
    }
}

/// 构建 gRPC 地址
///
/// 根据运行环境自动选择 gRPC 地址：
/// - K8s 环境：使用 K8s Service FQDN（格式：`container-svc.namespace.svc.cluster.local:50051`）
/// - Docker 环境：使用容器 IP（格式：`192.168.1.100:50051`）
///
/// # 参数
/// - `container_name`: 容器名称（用于 K8s Service FQDN 构建）
/// - `container_ip`: 容器 IP（Docker 环境使用）
/// - `namespace`: K8s namespace
/// - `cluster_domain`: K8s 集群域名
///
/// # 返回
/// gRPC 地址，格式如 `host:port`
pub fn build_grpc_addr(
    container_name: &str,
    container_ip: &str,
    namespace: &str,
    cluster_domain: &str,
) -> Result<String, ReachNotReady> {
    let backend_addr = build_backend_addr(container_name, container_ip, namespace, cluster_domain);
    #[cfg(feature = "deploy-host")]
    if is_deploy_host() {
        return crate::published::resolve_published_addr(&backend_addr, GRPC_DEFAULT_PORT)
            .map(|addr| addr.to_string());
    }
    Ok(format!("{}:{}", backend_addr, GRPC_DEFAULT_PORT))
}

/// 构建 HTTP 地址
///
/// 根据运行环境自动选择 HTTP 地址：
/// - K8s 环境：使用 K8s Service FQDN（格式：`container-svc.namespace.svc.cluster.local:8086`）
/// - Docker 环境：使用容器 IP（格式：`192.168.1.100:8086`）
///
/// # 参数
/// - `container_name`: 容器名称（用于 K8s Service FQDN 构建）
/// - `container_ip`: 容器 IP（Docker 环境使用）
/// - `namespace`: K8s namespace
/// - `cluster_domain`: K8s 集群域名
///
/// # 返回
/// HTTP 地址，格式如 `host:port`
pub fn build_http_addr(
    container_name: &str,
    container_ip: &str,
    namespace: &str,
    cluster_domain: &str,
) -> Result<String, ReachNotReady> {
    let backend_addr = build_backend_addr(container_name, container_ip, namespace, cluster_domain);
    #[cfg(feature = "deploy-host")]
    if is_deploy_host() {
        return crate::published::resolve_published_addr(&backend_addr, HTTP_DEFAULT_PORT)
            .map(|addr| addr.to_string());
    }
    Ok(format!("{}:{}", backend_addr, HTTP_DEFAULT_PORT))
}

/// 构建指定容器端口的后端地址：deploy-host 经 published-port 注册表解析
/// `127.0.0.1:{host_port}`，K8s 形态拼 FQDN，Docker 容器形态用容器 IP。
/// 与 [`build_grpc_addr`]/[`build_http_addr`] 同一收敛语义，供非标准端口
/// （file-server 60000 等）的直连点统一走查表。
pub fn build_container_port_addr(
    container_name: &str,
    container_ip: &str,
    namespace: &str,
    cluster_domain: &str,
    port: u16,
) -> Result<String, ReachNotReady> {
    let backend_addr = build_backend_addr(container_name, container_ip, namespace, cluster_domain);
    #[cfg(feature = "deploy-host")]
    if is_deploy_host() {
        return crate::published::resolve_published_addr(&backend_addr, port)
            .map(|addr| addr.to_string());
    }
    Ok(format!("{}:{}", backend_addr, port))
}

/// 运行容器 file-server 的拨号地址（`host:port`）：即 [`runtime_port_addr`] 在 file-server
/// 端口上的取值，供 prod 容器 HTTP（文件转发、PG 命令通道）在各形态共用；运行容器入口的
/// 监听探测也拨它。
pub fn runtime_file_server_addr(
    container_name: &str,
    container_ip: &str,
) -> Result<String, ReachNotReady> {
    runtime_port_addr(container_name, container_ip, AGENT_FILE_SERVER_PORT)
}

/// 运行容器某个平台端口（file-server、app-cli 管理口等）的拨号地址（`host:port`）：
/// - deploy-host 宿主机形态：经 published 注册表解析（Docker Published 拨
///   `127.0.0.1:{host_port}`、宿主机 K8s 拨 `{node}:{node_port}`、Direct 拨容器 IP）——容器
///   网段对宿主机不一定可路由，发布端口是唯一保证可达的路径；
/// - 容器 / K8s 形态：容器 IP 直拨（pod 网络内直达）。
///
/// `container_name` 是注册表键（[`app_runtime_container_name`]），`container_ip` 取自运行态
/// 观测。与 dev 侧 `dev_file_server_addr`（`build_container_port_addr`）同一收敛语义。
pub fn runtime_port_addr(
    container_name: &str,
    container_ip: &str,
    port: u16,
) -> Result<String, ReachNotReady> {
    #[cfg(feature = "deploy-host")]
    if is_deploy_host() {
        return crate::published::resolve_published_addr(container_name, port)
            .map(|addr| addr.to_string());
    }
    let _ = container_name;
    Ok(format!("{container_ip}:{port}"))
}

/// 运行容器（`ServiceType::Userapp`）的确定性容器名：published 注册表的键，也是各形态
/// 确定性命名构造（K8s Service 名、Docker 容器名）的基名。
pub fn app_runtime_container_name(app_id: &str) -> String {
    format!(
        "{}-{app_id}",
        crate::ServiceType::Userapp.container_prefix()
    )
}

/// 运行容器的主 Service 名：创建、更新、撤销登记与启动回填共用的登记来源。
pub fn app_service_name(app_id: &str) -> String {
    format!("{}-svc", app_runtime_container_name(app_id))
}

/// 运行容器 file-server 基址（`http://` + [`runtime_file_server_addr`]）。
pub fn runtime_file_server_base(
    container_name: &str,
    container_ip: &str,
) -> Result<String, ReachNotReady> {
    runtime_file_server_addr(container_name, container_ip).map(|addr| format!("http://{addr}"))
}

/// 服务 bind 地址单一事实源：env `RCODER_BIND_HOST` 永远优先；deploy-host
/// 默认 127.0.0.1（宿主机安全边界），其余形态 0.0.0.0。listener（http-server
/// server.rs）与本机自拨（rcoder-proxy dispatch HealthCheck）共用，保证
/// 自拨永远打到实际监听地址。
pub fn service_bind_host() -> String {
    if let Some(explicit) = std::env::var("RCODER_BIND_HOST")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        return explicit;
    }
    #[cfg(feature = "deploy-host")]
    if is_deploy_host() {
        return "127.0.0.1".to_owned();
    }
    "0.0.0.0".to_owned()
}

/// 本机自拨目标：bind 地址为通配（0.0.0.0/::）时回落 loopback——通配地址
/// 不能作为 connect 目标；其余（含 deploy-host 默认 127.0.0.1）原样返回。
pub fn local_probe_host() -> String {
    let bind = service_bind_host();
    if bind == "0.0.0.0" || bind == "::" || bind.is_empty() {
        "127.0.0.1".to_owned()
    } else {
        bind
    }
}

// === gRPC 超时配置 ===

/// gRPC 连接超时（秒）
pub const GRPC_CONNECT_TIMEOUT_SECS: u64 = 3;

/// gRPC 消息大小限制（字节）
///
/// 设置为 128MB（tonic 默认 4MB 不够大）
/// 用于处理大型文件传输（如截图、PDF 等）
///
/// 注意：客户端和服务端都需要配置此限制
pub const GRPC_MAX_MESSAGE_SIZE: usize = 128 * 1024 * 1024; // 128MB

/// gRPC 请求超时（秒）
///
/// 用于 Channel 级别的兜底超时（连接池里的所有请求）。设为 5 分钟避免
/// 极端慢请求被误杀；具体 RPC 的超时由各 handler 单独控制。
pub const GRPC_REQUEST_TIMEOUT_SECS: u64 = 300;

/// gRPC Chat RPC 超时（秒）
///
/// Chat RPC 实际是"启动 + 接受"语义：agent_runner 收到请求后会先确保 agent 进程
/// 就绪（某些 agent 如 codex-acp 启动慢，需要加载配置、初始化上下文服务等），
/// 然后才返回 session_id。所以这个超时必须覆盖 agent 启动时间。
///
/// 历史值：300s（5 分钟）—— 太长，agent_runner 卡死时客户端会傻等
/// 当前值：120s（2 分钟）—— 平衡：覆盖慢启动 agent，又能及时检测真正卡死
///
/// 进度推送不依赖这个超时，走 SubscribeProgress 流（长连接，独立超时）。
pub const GRPC_CHAT_TIMEOUT_SECS: u64 = 120;

/// ACP 创建的总预算：替代旧执行、初始化、历史恢复及新会话均共享该 deadline。
pub const DEFAULT_ACP_SESSION_CREATE_TIMEOUT_SECS: u64 = 100;

/// CancelSession 请求超时（秒）
///
/// 取消会话应该是快速操作（仅发送取消信号），10 秒足够
pub const GRPC_CANCEL_SESSION_TIMEOUT_SECS: u64 = 10;

/// StopAgent 请求超时（秒）
///
/// 停止 Agent 需要等待当前操作完成和进程退出，30 秒合理
pub const GRPC_STOP_AGENT_TIMEOUT_SECS: u64 = 30;

/// ResolvePermission 请求超时（秒）
///
/// 权限解析是简单的状态更新操作，10 秒足够
pub const GRPC_RESOLVE_PERMISSION_TIMEOUT_SECS: u64 = 10;

/// GetContainerStatus 请求超时（秒）
///
/// 状态/资源查询是轻量操作（活跃计数 + /proc 采样），10 秒足够；
/// 采集失败在响应字段层降级，不用超时掩盖
pub const GRPC_CONTAINER_STATUS_TIMEOUT_SECS: u64 = 10;

// === SSE 配置 ===

/// SSE Keep-alive 间隔（秒）
pub const SSE_KEEPALIVE_INTERVAL_SECS: u64 = 15;

// === Session 配置 ===

/// Session 等待超时（秒）
///
/// 等待 session 在缓存中出现的最大时间
pub const SESSION_WAIT_TIMEOUT_SECS: u64 = 30;

/// Session 消息缓冲区大小
pub const SESSION_MESSAGE_BUFFER_SIZE: usize = 100;

// === Agent 通道配置 ===

/// Agent Prompt 通道容量
///
/// 控制 Agent Prompt 请求队列的大小，提供背压保护
/// - 足够处理突发请求（1000 个）
/// - 通道满时异步等待，防止 OOM
/// - 可通过环境变量 AGENT_PROMPT_CHANNEL_CAPACITY 覆盖
///
/// ## P2 优化
///
/// 从 100 增加到 1000，以更好地处理高并发场景。
pub const AGENT_PROMPT_CHANNEL_CAPACITY: usize = 1000;

/// Agent 取消通道容量
///
/// 控制 Agent 取消请求队列的大小
/// - 取消请求通常较少，使用相同容量保持一致性
/// - 可通过环境变量 AGENT_CANCEL_CHANNEL_CAPACITY 覆盖
///
/// ## P2 优化
///
/// 从 100 增加到 1000，与 Prompt 通道保持一致。
pub const AGENT_CANCEL_CHANNEL_CAPACITY: usize = 1000;

// === 内置 ACP Agent ===

/// 默认 ACP agent 标识符
///
/// 当请求未指定 agent_id 时，使用此默认值。
pub const DEFAULT_AGENT_ID: &str = "claude-code-acp-ts";

/// 内置 ACP agent 标识符列表
///
/// 容器构建时已预装，chat 接口跳过自动安装逻辑。
pub const BUILTIN_AGENT_IDS: &[&str] = &[DEFAULT_AGENT_ID, "nuwaxcode"];

/// 判断是否为内置 agent
pub fn is_builtin_agent(agent_id: &str) -> bool {
    BUILTIN_AGENT_IDS.contains(&agent_id)
}

#[cfg(test)]
mod migration_state_tests {
    use super::*;

    #[test]
    fn annotation_roundtrip() {
        assert_eq!(
            WorkspaceMigrationState::Migrated.as_annotation(),
            Some("migrated")
        );
        assert_eq!(WorkspaceMigrationState::NotMigrated.as_annotation(), None);
    }

    #[test]
    fn from_annotation_fails_safe_to_not_migrated() {
        // 认不出的一律按未迁移——不会把用户误切到 RBD
        assert_eq!(
            WorkspaceMigrationState::from_annotation(Some("migrated")),
            WorkspaceMigrationState::Migrated
        );
        assert_eq!(
            WorkspaceMigrationState::from_annotation(None),
            WorkspaceMigrationState::NotMigrated
        );
        assert_eq!(
            WorkspaceMigrationState::from_annotation(Some("MIGRATED")),
            WorkspaceMigrationState::NotMigrated
        );
        assert_eq!(
            WorkspaceMigrationState::from_annotation(Some("garbage")),
            WorkspaceMigrationState::NotMigrated
        );
    }
}

#[cfg(test)]
mod feature_flag_tests {
    use super::*;

    #[test]
    fn unset_or_unknown_flag_value_stays_off() {
        // fail-open：未设/未知值一律按未开启处理（保持旧行为），仅 true/1 开启
        assert!(!parse_env_flag(None));
        for unknown in ["", "false", "0", "yes", "TRUE", "on", "garbage"] {
            assert!(
                !parse_env_flag(Some(unknown)),
                "{unknown:?} must be treated as disabled"
            );
        }
        assert!(parse_env_flag(Some("true")));
        assert!(parse_env_flag(Some("1")));
    }

    #[test]
    fn migration_filters_keep_cache_only_when_asked() {
        // 默认：排除 .cache/（存量迁移期间新旧两份并存，省下这份在途量），规则排在最前
        assert_eq!(
            workspace_migration_filters_for(false),
            ["- .cache/", "- .npm/_npx/"]
        );
        // 要求保留时：去掉最前的 `- .cache/`，其余与默认规则逐项相同（两份规则不会各自走样）
        assert_eq!(workspace_migration_filters_for(true), ["- .npm/_npx/"]);
        assert!(
            workspace_migration_filters_for(true)
                .iter()
                .all(|rule| !rule.contains(".cache"))
        );
        assert_eq!(
            &WORKSPACE_MIGRATION_FILTERS[1..],
            WORKSPACE_MIGRATION_FILTERS_KEEPING_CACHE
        );
        // 环境变量名写进了启动打印与部署文档，钉住，避免改名后部署侧无人察觉
        assert_eq!(
            WORKSPACE_MIGRATION_KEEP_CACHE_ENV,
            "RCODER_MIGRATION_KEEP_CACHE"
        );
    }
}

#[cfg(all(test, not(feature = "deploy-host")))]
mod tests {
    use super::*;

    #[test]
    fn runtime_file_server_base_uses_container_ip_without_deploy_host() {
        assert_eq!(
            runtime_file_server_base("rcoder-app-x", "10.1.2.3").expect("base"),
            format!("http://10.1.2.3:{}", AGENT_FILE_SERVER_PORT)
        );
        assert_eq!(
            runtime_file_server_addr("rcoder-app-x", "10.1.2.3").expect("address"),
            format!("10.1.2.3:{}", AGENT_FILE_SERVER_PORT)
        );
    }
}
