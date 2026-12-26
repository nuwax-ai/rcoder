//! agent_runner 内嵌 file-server（阶段三：路由合并 + 前置代理，与 rcoder 主 pod 同构）。
//!
//! 容器内形态：
//!
//! ```text
//! 外部(rcoder computer_forward / userapp_forward / Java) → :60000 file-server-proxy
//!   └─ policy（FILE_SERVER_PROXY_POLICY env）→ 127.0.0.1:{agent_runner HTTP 端口}
//!      或 TS nuwax-file-server(60001)
//! agent_runner HTTP (8086) = 自身路由(/chat /computer/* /health …) + file-server 路由
//!   (/api/project /api/computer /api/git /api/build /api/version …，两族路径零冲突)
//! ```
//!
//! 与独立 listener 方案（内嵌 file-server 单独绑 60002）相比：少一个 listener 与
//! 端口配置；与 rcoder 主 pod（8086 merge + 60000 分流代理）架构完全对称。
//! 60000 proxy 策略由 env `FILE_SERVER_PROXY_POLICY` 控制（对齐主 pod
//! config.yml `file_server_proxy.policy`）：`all_rust`（默认）/ `ts_first` /
//! `all_ts`。容器内 TS nuwax-file-server（60001）由 start-up.sh 拉起；默认的
//! `all_rust` 下它只是热备，`ts_first` 下 computer/git 与 `/api/sandbox-files` 请求交给它。
//!
//! agent_runner 是 per-agent 容器,workspace 在本地 (`/home/user`),直接用
//! file-server 默认的 `LocalWorkspaceResolver`,不需要 Subvolume / cephfs 聚合解析。
//!
//! env 开关 `RCODER_EMBED_FILE_SERVER=true|1` 启用（路由 merge + proxy 拉起）;
//! 配套 start-up.sh 须设 `PROJECT_SOURCE_DIR=/home/user` 等覆盖 file-server 的
//! `/app/...` 默认路径。任何阶段失败只 `warn!`,不阻断 agent_runner 启动。
//!
//! 60000 代理的两个超时上限可用 env 调大（`file_server_proxy::init` 统一读取，启动
//! 日志会打出生效值）：`FILE_SERVER_UPSTREAM_TIMEOUT_SECS`（等上游响应头，含请求体
//! 上传与上游处理，默认 300 秒）与 `FILE_SERVER_RESPONSE_IDLE_SECS`（响应体流空闲，
//! 默认 120 秒，SSE 豁免）。`pg-command`（库表 apply 预算可到 7200 秒）/ `install-project`
//! 的 handler 自身允许跑到 600 秒以上，不调大就会被代理在 300 秒处掐断。
//!
//! 参照 `crates/rcoder/src/file_server_embed.rs`(rcoder 版多一层 SubvolumeWorkspaceResolver,
//! 此处省略)。

use axum::Router;
use file_server::{Config, FileServer};
use file_server_proxy::{FileServerProxyConfig, RoutePolicy};
use tracing::{info, warn};

use file_server_proxy::{AGENT_FILE_SERVER_PORT, NUWAX_FILE_SERVER_INTERNAL_PORT};

/// 构造合并进 agent_runner 主 Router 的 file-server 路由（无独立 listener/端口）。
///
/// 用 **container 路由集**（`file_server_userapp::container_router`：全量业务路由
/// 含 `/api/v1/userapp`——开发容器是 userApp 域本地实现的宿主，rcoder 转发层的上游；
/// userApp 域已拆至 file-server-userapp crate，组装经其完成。曾误用
/// `router_base`（排除 userapp 的 rcoder 主进程集）导致容器内 /api/v1/userapp/*
/// 全 404）。返回 `Err` 时主服务照常启动（缺路由不致命，warn 可见）——
/// 与 rcoder 主服务的降级语义同款。
pub fn merged_router() -> Result<Router, String> {
    let fs_config = Config::load().map_err(|e| format!("load file-server config: {e}"))?;
    let fs_server = FileServer::builder(fs_config)
        .build()
        .map_err(|e| format!("build merged file-server: {e}"))?;
    file_server_userapp::container_router(&fs_server)
        .map_err(|e| format!("build merged file-server router: {e}"))
}

/// 容器形态的代理配置：对外监听 `0.0.0.0:{listen_port}`，上游是本进程的 file-server 路由和 TS。
///
/// 与主 pod 有一处不同：`computer_domain_requires_rust` 固定为 false。主 pod 需要那条规则
/// 是因为它的 TS 读不到 agent 容器里的卷；这里 TS 就在该用户的卷上，`ts_first` 下
/// computer/git 请求按"其余 → TS"交给它，带 userApp 标记的仍走 Rust。
///
/// 角色固定为 [`file_server_proxy::ProxyRole::ManagedAgent`]：沙箱文件管理 12 个
/// 端点按官方路由清单在全局策略之前定向到 TS，`all_rust` 下也一样（Rust 没有这个族）。
///
/// 两个超时上限先取缺省值（等上游响应头 300 秒 / 响应体空闲 120 秒），env 覆盖
/// 由 `file_server_proxy::init` 统一施加（见模块说明）。
fn container_proxy_config(
    rust_upstream_port: u16,
    listen_port: u16,
    policy: RoutePolicy,
) -> FileServerProxyConfig {
    FileServerProxyConfig {
        listen_host: "0.0.0.0".to_string(),
        listen_port,
        rust_upstream_port,
        ts_upstream_port: NUWAX_FILE_SERVER_INTERNAL_PORT,
        policy,
        computer_domain_requires_rust: false,
        // 受管 agent 容器：沙箱文件管理 12 个端点固定交给容器内 TS（即使全局
        // 策略是 all_rust），容器里的 TS 就在该用户的卷上。
        role: file_server_proxy::ProxyRole::ManagedAgent,
        ..FileServerProxyConfig::default()
    }
}

/// 启动 60000 前置分流代理（`FILE_SERVER_PROXY_POLICY` 控制路由策略）。
///
/// 上游即本进程的 8086（file-server 路由已 merge），不再有独立内嵌 listener。
/// `rust_upstream_port`: agent_runner HTTP 端口（main 的 `config.port`）。
/// 失败只 `warn!` 不阻断（外部经 60000 的请求会 502，8086 直连路径不受影响）。
pub async fn spawn_file_server_proxy(rust_upstream_port: u16) {
    let listen_port = env_port("FILE_SERVER_PORT", AGENT_FILE_SERVER_PORT);
    let policy = resolve_policy(std::env::var("FILE_SERVER_PROXY_POLICY").ok().as_deref());
    let mut config = container_proxy_config(rust_upstream_port, listen_port, policy);
    // N07：容器形态令牌可选注入（沙箱网络边界内；启用后入口即认证）；
    // 受管嵌入形态显式声明公开绑定合法（0.0.0.0 是容器文件入口的
    // 设计前提，网络边界由容器编排承担——非原生 standalone 场景）
    config.auth_token = std::env::var("FILE_SERVER_PROXY_TOKEN")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    // 沙箱容器无多副本预览协调需求（K8s 共享部署才启用）；env 透传
    // 供未来沙箱形态统一配置，缺省 false 保持历史分流行为。
    config.coordinated_dev_lifecycle = std::env::var("FILE_SERVER_COORDINATED_DEV_LIFECYCLE")
        .ok()
        .is_some_and(|v| v == "true" || v == "1");
    file_server_proxy::init(config);
    match file_server_proxy::try_start().await {
        Ok(address) => {
            info!(
                "file-server 前置代理启动: {address} → 127.0.0.1:{rust_upstream_port} ({})",
                policy.as_str()
            )
        }
        Err(e) => warn!("file-server-proxy (container form) start failed: {e}"),
    }
}

/// 读 u16 端口 env（非法值回落默认并留痕）。
fn env_port(name: &str, default: u16) -> u16 {
    match std::env::var(name) {
        Ok(v) => v.parse().unwrap_or_else(|_| {
            warn!("invalid {name}={v}, fallback to {default}");
            default
        }),
        Err(_) => default,
    }
}

/// 解析路由策略 env 值（纯函数，可测）。
///
/// 缺省或非法值均回落 `AllRust`（锚定容器现行为，零变化）。
/// 非 `all_rust` 档 `info!` 留痕——切档操作可见。
fn resolve_policy(env_value: Option<&str>) -> RoutePolicy {
    let Some(raw) = env_value else {
        return RoutePolicy::AllRust;
    };
    match file_server_proxy::parse_route_policy(raw) {
        Ok(policy) => {
            if policy != RoutePolicy::AllRust {
                info!("file-server-proxy 策略已切换: {raw} (非默认 all_rust)");
            }
            policy
        }
        Err(msg) => {
            warn!("{msg}, fallback to all_rust");
            RoutePolicy::AllRust
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use file_server_proxy::{
        DEFAULT_RESPONSE_BODY_IDLE_SECS, DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_SECS, Upstream,
    };

    #[test]
    fn resolve_policy_default() {
        // 缺省 = AllRust（容器现行为零变化）
        assert_eq!(resolve_policy(None), RoutePolicy::AllRust);
    }

    #[test]
    fn resolve_policy_three_wires() {
        assert_eq!(resolve_policy(Some("all_rust")), RoutePolicy::AllRust);
        assert_eq!(resolve_policy(Some("ts_first")), RoutePolicy::TsFirst);
        assert_eq!(resolve_policy(Some("all_ts")), RoutePolicy::AllTs);
    }

    #[test]
    fn resolve_policy_illegal_fallback() {
        assert_eq!(resolve_policy(Some("bogus")), RoutePolicy::AllRust);
        assert_eq!(resolve_policy(Some("")), RoutePolicy::AllRust);
    }

    #[test]
    fn resolve_policy_wrong_case_fallback() {
        // wire 值是小写 snake_case；错误大小写回落 AllRust（parse_route_policy Err）
        assert_eq!(resolve_policy(Some("AllRust")), RoutePolicy::AllRust);
    }

    /// 秒数 env 的解析与回落在 file-server-proxy 的 `parse_timeout_secs` 单测中覆盖
    /// （容器/原生形态同一份实现）；这里只钉容器形态的配置自带缺省值。
    /// 容器形态的配置自带两个超时缺省值（300 / 120）——不读 env 时与历史行为一致。
    #[test]
    fn container_form_carries_the_documented_default_timeouts() {
        let config = container_proxy_config(8086, AGENT_FILE_SERVER_PORT, RoutePolicy::AllRust);

        assert_eq!(
            config.upstream_response_timeout_secs,
            DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_SECS
        );
        assert_eq!(
            config.response_body_idle_secs,
            DEFAULT_RESPONSE_BODY_IDLE_SECS
        );
    }

    fn routed_to(config: &FileServerProxyConfig, path: &str, header: Option<&str>) -> &'static str {
        match config.upstream_port_for(path, header) {
            Upstream::Rust(_) => "rust",
            Upstream::Ts(_) => "ts",
        }
    }

    fn routed_to_method(
        config: &FileServerProxyConfig,
        method: &shared_types::file_entry_policy::Method,
        path: &str,
    ) -> &'static str {
        match config.upstream_port_for_method(method, path, None) {
            Upstream::Rust(_) => "rust",
            Upstream::Ts(_) => "ts",
        }
    }

    /// 容器形态下 `ts_first` 把 computer/git 交给 TS：这里 TS 就在该用户的卷上，
    /// 主 pod 那条"computer 域交给 Rust"的规则不成立。
    #[test]
    fn container_form_leaves_computer_domain_to_ts_under_ts_first() {
        let config = container_proxy_config(8086, AGENT_FILE_SERVER_PORT, RoutePolicy::TsFirst);

        assert!(!config.computer_domain_requires_rust);
        assert_eq!(config.role, file_server_proxy::ProxyRole::ManagedAgent);
        for (path, header) in [
            ("/api/computer/get-file-list", Some("computer-agent-runner")),
            ("/api/computer/static/6/c1/f.txt", Some("normalProject")),
            ("/api/git/commit", Some("taskAgent")),
            ("/api/sandbox-files/list", None),
            ("/health", None),
        ] {
            assert_eq!(routed_to(&config, path, header), "ts", "{path} {header:?}");
        }
        assert_eq!(routed_to(&config, "/api/v1/userapp/dev/list", None), "rust");
        assert_eq!(
            routed_to_method(
                &config,
                &shared_types::file_entry_policy::Method::POST,
                "/api/sandbox-files/upload"
            ),
            "ts"
        );
    }

    /// 容器形态在全局 `all_rust` 下仍把沙箱文件 12 个端点交给 TS；其他路径照旧走
    /// 全局策略（Rust）。
    #[test]
    fn container_form_routes_sandbox_files_to_ts_under_all_rust() {
        let config = container_proxy_config(8086, AGENT_FILE_SERVER_PORT, RoutePolicy::AllRust);

        for (method, path) in [
            (
                shared_types::file_entry_policy::Method::GET,
                "/api/sandbox-files/list",
            ),
            (
                shared_types::file_entry_policy::Method::GET,
                "/api/sandbox-files/config",
            ),
            (
                shared_types::file_entry_policy::Method::GET,
                "/api/sandbox-files/download",
            ),
            (
                shared_types::file_entry_policy::Method::POST,
                "/api/sandbox-files/mkdir",
            ),
            (
                shared_types::file_entry_policy::Method::POST,
                "/api/sandbox-files/upload",
            ),
            (
                shared_types::file_entry_policy::Method::POST,
                "/api/sandbox-files/download-multi",
            ),
        ] {
            assert_eq!(
                routed_to_method(&config, &method, path),
                "ts",
                "{method} {path}"
            );
        }
        // 未登记路径/错配方法跟全局策略走
        assert_eq!(
            routed_to_method(
                &config,
                &shared_types::file_entry_policy::Method::POST,
                "/api/sandbox-files/list"
            ),
            "rust"
        );
        assert_eq!(
            routed_to(
                &config,
                "/api/computer/fs/roots",
                Some("computer-agent-runner")
            ),
            "rust"
        );
        assert_eq!(
            routed_to(&config, "/api/git/commit", Some("taskAgent")),
            "rust"
        );
    }

    #[test]
    fn container_form_under_the_default_policy_still_sends_everything_to_rust() {
        let config = container_proxy_config(8086, AGENT_FILE_SERVER_PORT, RoutePolicy::AllRust);

        assert_eq!(
            routed_to(
                &config,
                "/api/computer/get-file-list",
                Some("computer-agent-runner")
            ),
            "rust"
        );
        assert_eq!(config.listen_port, AGENT_FILE_SERVER_PORT);
        assert!(config.public_bind_declared);
    }
}
