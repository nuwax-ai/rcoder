//! 进程内直连集成测试（feature `embed-file-server`，独立文件=独立进程——
//! 直连 router 是进程级全局，与 loopback 转发测试并跑会互相污染）。
//!
//! 铁证设计：**不启动任何 rust 上游监听**——rust_upstream_port 上无人听，
//! rust 域请求仍能 200（由进程内 router 直连服务）；存量路径走真实 TS 上游。
//! TS 上游与代理的端口由内核分配；"上游不存在"的那个端口是一个事先定好的数，取临时端口范围之外（见 `common`）。
#![cfg(feature = "embed-file-server")]

mod common;

use common::{IN_PROCESS_UNLISTENED_UPSTREAM_PORT, MarkerUpstream, config, http_get, proxy_port};
use file_server_proxy::{SERVICE_TYPE_HEADER, SERVICE_TYPE_USERAPP};

const USERAPP_LIST: &str = "/api/v1/userapp/dev/list";
const LEGACY_PATH: &str = "/api/computer/get-file-list";

/// 直连 router（marker）：任意路径回 200 + `in-process-router`。
fn marker_router() -> axum::Router {
    async fn marker() -> &'static str {
        "in-process-router"
    }
    axum::Router::new().fallback(axum::routing::any(marker))
}

#[tokio::test]
async fn in_process_router_serves_rust_domain_without_upstream_listener() {
    let ts = MarkerUpstream::start("upstream-ts").await;
    // rust 上游的端口上故意没人听：直连的铁证（这个端口取临时端口范围之外、本文件专用，见 `common`）
    let rust = IN_PROCESS_UNLISTENED_UPSTREAM_PORT;
    file_server_proxy::set_in_process_router(marker_router());

    // TsFirst：userApp 判据（路径前缀或 header）→ rust（直连）；其余 → TS
    file_server_proxy::init(config(0, rust, ts.port));
    let port = proxy_port(&file_server_proxy::try_start().await.expect("start"));

    // rust 域：上游端口无人听，仍由直连 router 服务（进程内 oneshot 铁证）
    let userapp = http_get(port, USERAPP_LIST, &[]).await;
    assert!(
        userapp.contains("in-process-router"),
        "/api/v1/userapp/* 应由直连 router 服务: {userapp}"
    );

    // ts_first 语义：无 userApp 标记的存量路径 → TS
    let legacy = http_get(port, LEGACY_PATH, &[]).await;
    assert!(legacy.contains("upstream-ts"), "存量路径应走 TS: {legacy}");
    // userApp 标记的存量路径 → rust 直连（per-app RBD 架构下 TS 读不到 app 卷）
    let legacy_marked = http_get(
        port,
        LEGACY_PATH,
        &[(SERVICE_TYPE_HEADER, SERVICE_TYPE_USERAPP)],
    )
    .await;
    assert!(
        legacy_marked.contains("in-process-router"),
        "userApp 标记的存量路径应由直连 router 服务: {legacy_marked}"
    );

    // 清除直连后回 loopback 转发路径：rust 域请求上游无人听 → 502（无直连兜底）
    file_server_proxy::clear_in_process_router();
    let after_clear = http_get(port, USERAPP_LIST, &[]).await;
    assert!(
        after_clear.contains("502"),
        "清除直连后 rust 域应走上游转发（无人听=502）: {after_clear}"
    );

    file_server_proxy::stop().await.expect("stop");
}
