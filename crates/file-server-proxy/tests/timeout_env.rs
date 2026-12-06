//! 两个超时上限的 env 通道端到端（经 `init` 读入 → 真实代理生效）。
//!
//! 变量名写错不会报错，只会静默回落默认值，所以要有用例真的从进程环境里读。
//! 配置注册（`init`）每个进程只认第一次，用例把自己作为子进程重跑：父进程**各带
//! 一个** env 启动两次子进程（两个字段接反时，同时带两个会互相掩盖），子进程里做
//! 真正的断言——不改本进程的 env，不需要 unsafe。

use file_server_proxy::{FileServerProxyConfig, RoutePolicy};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const UPSTREAM_ENV: &str = "FILE_SERVER_UPSTREAM_TIMEOUT_SECS";
const IDLE_ENV: &str = "FILE_SERVER_RESPONSE_IDLE_SECS";
const TEST_NAME: &str = "timeout_env_overrides_the_registered_defaults";

#[tokio::test]
async fn timeout_env_overrides_the_registered_defaults() {
    let upstream_env = std::env::var_os(UPSTREAM_ENV).is_some();
    let idle_env = std::env::var_os(IDLE_ENV).is_some();
    if !upstream_env && !idle_env {
        for name in [UPSTREAM_ENV, IDLE_ENV] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST_NAME, "--nocapture"])
                .env(name, "1")
                .output()
                .expect("re-run the test binary as the child process");
            assert!(
                output.status.success(),
                "the child process with {name}=1 must observe the override\n{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
        return;
    }

    // 子进程角色：配置按缺省值注册（300 / 120），父进程只带了其中一个 env（1 秒）。
    let upstream_port = spawn_upstream().await;
    file_server_proxy::init(FileServerProxyConfig {
        listen_host: "127.0.0.1".into(),
        listen_port: 0,
        rust_upstream_port: upstream_port,
        ts_upstream_port: upstream_port,
        policy: RoutePolicy::AllRust,
        ..FileServerProxyConfig::default()
    });
    let address = file_server_proxy::try_start()
        .await
        .expect("start the proxy with the env supplied by the parent process");

    // 挂住不应答的上游要在几秒内以 502 收尾（缺省会等 300 秒）。
    if upstream_env {
        let hanging = get(&address, "/api/git/status").await;
        assert!(hanging.starts_with("HTTP/1.1 502"), "{hanging}");
    }
    // 发了半个响应体就卡住的上游要在几秒内结束（缺省会等 120 秒）。
    if idle_env {
        let stalled = get(&address, "/api/git/tags").await;
        assert!(
            stalled.starts_with("HTTP/1.1 200") && stalled.ends_with("abc"),
            "{stalled}"
        );
    }

    file_server_proxy::stop().await.unwrap();
}

/// 假上游：`/api/git/status` 从头挂着不应答；`/api/git/tags` 发了响应头和 3 个字节
/// （声明 10 个）后卡住。两条连接都攥满 60 秒。
async fn spawn_upstream() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the fake upstream");
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                if buf[..read].starts_with(b"GET /api/git/tags") {
                    drop(
                        socket
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabc",
                            )
                            .await,
                    );
                }
                tokio::time::sleep(Duration::from_secs(60)).await;
            });
        }
    });
    port
}

async fn get(address: &str, path: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect to the proxy");
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut bytes = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut bytes)).await;
    assert!(
        read.is_ok(),
        "{path} must finish within 5s: the 1-second env limit did not take effect"
    );
    String::from_utf8_lossy(&bytes).into_owned()
}
