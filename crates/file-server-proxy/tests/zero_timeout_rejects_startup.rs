//! 0 秒的超时上限在启动时被拒。独立文件 = 独立进程：配置注册（`init`）每个进程
//! 只认第一次，和其它会调用 `init` 的集成测试不能同进程。
//!
//! config.yml 写得出 0（env 通道给不出）：上游超时为 0 时每个请求立即 502，空闲
//! 预算为 0 时响应体在第一帧 Pending 就被终止。这种配置要在绑定端口之前拒绝，
//! 不能留下"监听正常但请求全失败"的半死状态。两个字段的逐一校验在
//! `config::timeout_configuration_tests::zero_timeouts_are_rejected_before_start`，
//! 这里只证明启动路径真的调用了它。

use file_server_proxy::FileServerProxyConfig;

#[tokio::test]
async fn a_zero_timeout_is_rejected_before_the_listener_opens() {
    file_server_proxy::init(FileServerProxyConfig {
        listen_host: "127.0.0.1".into(),
        listen_port: 0,
        upstream_response_timeout_secs: 0,
        ..FileServerProxyConfig::default()
    });
    match file_server_proxy::try_start().await {
        Err(error) => {
            assert!(
                error.contains("upstream_response_timeout_secs must be greater than zero"),
                "{error}"
            );
        }
        Ok(_) => {
            drop(file_server_proxy::stop().await);
            panic!("a zero timeout must not start the proxy");
        }
    }
    assert!(
        file_server_proxy::status().await.is_none(),
        "a rejected configuration must not leave a listener behind"
    );
}
