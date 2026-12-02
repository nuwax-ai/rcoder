//! 分流反向代理集成测试：真实 hyper 代理 + 两个标记上游，
//! 验证 `x-service-type` header 决定业务归属（Rust/TS 上游）全链路，
//! 以及 start / stop / 重启的生命周期。
//!
//! 这个文件只放一个用例：代理的配置一个进程只能注册一次（`init` 首次生效），放两个的话，
//! 后跑的那个会拿着先跑的那个的配置启动。

mod common;

use common::{MarkerUpstream, config, free_fixed_port, http_get};
use file_server_proxy::{SERVICE_TYPE_HEADER, SERVICE_TYPE_USERAPP};
use tokio::net::TcpListener;

const USERAPP_LIST: &str = "/api/v1/userapp/dev/list";
const LEGACY_PATH: &str = "/api/computer/get-file-list";

#[tokio::test]
async fn service_type_header_decides_upstream_and_lifecycle() {
    let rust = MarkerUpstream::start("upstream-rust").await;
    let ts = MarkerUpstream::start("upstream-ts").await;
    // 代理监听一个事先定好的端口（生产的配法），取临时端口范围之外的一个空端口（见 `common`）
    let port = free_fixed_port(&[]).await;
    let address = format!("127.0.0.1:{port}");
    file_server_proxy::init(config(port, rust.port, ts.port));

    // ── 生命周期: start → status ──
    assert!(file_server_proxy::status().await.is_none(), "初始未运行");
    assert_eq!(
        file_server_proxy::try_start().await.expect("start"),
        address
    );
    assert_eq!(
        file_server_proxy::status().await.as_deref(),
        Some(address.as_str()),
        "运行中"
    );
    // 幂等: 运行中重复 start 返回同一地址
    assert_eq!(
        file_server_proxy::try_start().await.expect("re-start"),
        address
    );
    // try_start 是先 bind 再返回的：返回就能连，不用等 accept 循环

    // ── 分流: 同一路径, header 决定归属 ──
    let no_header = http_get(port, LEGACY_PATH, &[]).await;
    assert!(
        no_header.contains("upstream-ts"),
        "无 header 应走 TS: {no_header}"
    );

    let userapp = http_get(
        port,
        LEGACY_PATH,
        &[(SERVICE_TYPE_HEADER, SERVICE_TYPE_USERAPP)],
    )
    .await;
    assert!(
        userapp.contains("upstream-rust"),
        "x-service-type: userapp 应走 Rust: {userapp}"
    );

    let computer = http_get(port, LEGACY_PATH, &[(SERVICE_TYPE_HEADER, "computer")]).await;
    assert!(
        computer.contains("upstream-ts"),
        "非 userapp 业务声明应走 TS: {computer}"
    );

    // path 判据（Java 未接 header 期的兜底）：/api/v1/userapp/* 无 header 也走 Rust
    let by_path = http_get(port, USERAPP_LIST, &[]).await;
    assert!(
        by_path.contains("upstream-rust"),
        "/api/v1/userapp/* 前缀应走 Rust: {by_path}"
    );

    // 多值 header 透传（append 语义: 同名多值不丢——Cookie 链等场景）
    let multi = http_get(
        port,
        "/health",
        &[
            ("x-probe", "first"),
            ("x-probe", "second"),
            ("x-probe", "third"),
        ],
    )
    .await;
    assert!(
        multi.contains("first") && multi.contains("second") && multi.contains("third"),
        "同名多值 header 应全部透传: {multi}"
    );

    // health 探活走 TS（脚本健康检查依赖此行为）
    let health = http_get(port, "/health", &[]).await;
    assert!(health.contains("upstream-ts"), "/health 应走 TS: {health}");

    // ── 生命周期: stop → 端口释放 → 可重启 ──
    file_server_proxy::stop().await.expect("stop");
    assert!(file_server_proxy::status().await.is_none(), "停止后无状态");
    // stop 返回时端口已释放: 立即重新 bind 必须成功（外部服务如 TS 可立即占用这个端口）
    let rebind = TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("stop 返回后端口应已释放");
    drop(rebind);

    // 重启后还监听配置里的那个端口，分流继续工作
    assert_eq!(
        file_server_proxy::try_start()
            .await
            .expect("re-start after stop"),
        address,
        "重启后还监听配置里的那个端口"
    );
    let again = http_get(
        port,
        LEGACY_PATH,
        &[(SERVICE_TYPE_HEADER, SERVICE_TYPE_USERAPP)],
    )
    .await;
    assert!(
        again.contains("upstream-rust"),
        "重启后 userapp 仍走 Rust: {again}"
    );

    file_server_proxy::stop().await.expect("final stop");
}
