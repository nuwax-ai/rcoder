//! app Service 的期望 spec（端口与类型）与 deploy-host 宿主机形态的 nodePort 登记。

use super::*;
use container_runtime_api::AppPortSpec;

fn http_port() -> AppPortSpec {
    AppPortSpec {
        name: "http".into(),
        port: 9080,
        expose_type: ExposeType::Http,
        strip_prefix: None,
    }
}

fn params(ports: Vec<AppPortSpec>) -> ContainerCreateParams {
    let mut params = ContainerCreateParams::builder()
        .project_id("app1")
        .user_id("owner-one")
        .service_type(shared_types::ServiceType::Userapp)
        .build();
    params.ports = Some(ports);
    params
}

fn names(ports: &[ServicePort]) -> Vec<&str> {
    ports
        .iter()
        .map(|port| port.name.as_deref().unwrap_or(""))
        .collect()
}

/// 容器形态：ClusterIP；固定端口只有工具族与文件入口三项——平台的日志、热部署、
/// 部署状态调用拨 Pod IP、不经 Service，不声明 app-cli 管理口。
#[cfg(not(feature = "deploy-host"))]
#[test]
fn container_form_service_is_cluster_ip_with_tool_ports() {
    let spec = app_service_spec("app1", &params(vec![http_port()]));
    assert_eq!(spec.type_.as_deref(), Some("ClusterIP"));
    let ports = spec.ports.expect("ports");
    assert_eq!(names(&ports), ["http", "ttyd", "dbx", "file-server"]);
    assert!(
        !ports
            .iter()
            .any(|port| port.port == shared_types::APP_CLI_ADMIN_PORT as i32),
        "the admin port is dialed by Pod IP in the container form"
    );
    assert_eq!(spec.publish_not_ready_addresses, Some(true));
}

/// 宿主机形态：NodePort（rcoder 进程在集群外，经节点地址触达），并多声明 app-cli 管理口。
#[cfg(feature = "deploy-host")]
#[test]
fn host_form_service_is_node_port_with_the_admin_port() {
    let spec = app_service_spec("app1", &params(vec![http_port()]));
    assert_eq!(spec.type_.as_deref(), Some("NodePort"));
    let ports = spec.ports.expect("ports");
    assert_eq!(
        names(&ports),
        ["http", "ttyd", "dbx", "file-server", "app-cli-admin"]
    );
    let admin = &ports[4];
    assert_eq!(admin.port, i32::from(shared_types::APP_CLI_ADMIN_PORT));
    assert_eq!(
        admin.target_port,
        Some(IntOrString::Int(i32::from(
            shared_types::APP_CLI_ADMIN_PORT
        )))
    );
    assert_eq!(spec.publish_not_ready_addresses, Some(true));
}

/// 用户端口占了固定端口名：保留用户端口，同名的固定端口不再声明（端口名必须唯一）。
#[test]
fn user_port_named_like_a_builtin_keeps_its_name_and_port() {
    let user_ttyd = AppPortSpec {
        name: "ttyd".into(),
        port: 9999,
        expose_type: ExposeType::Tcp,
        strip_prefix: None,
    };
    let spec = app_service_spec("app1", &params(vec![user_ttyd, http_port()]));
    let ports = spec.ports.expect("ports");
    let user = ports
        .iter()
        .find(|port| port.name.as_deref() == Some("ttyd"))
        .expect("user port keeps its name");
    assert_eq!(user.port, 9999);
    assert!(
        !ports
            .iter()
            .any(|port| port.port == shared_types::TTYD_PORT as i32),
        "the builtin that lost its name is not exposed"
    );
    let mut unique = names(&ports);
    unique.sort_unstable();
    let total = unique.len();
    unique.dedup();
    assert_eq!(unique.len(), total);
}

/// 用户 ports 为空时仍建 Service（只含固定端口）。
#[test]
fn service_is_built_from_builtin_ports_without_user_ports() {
    let spec = app_service_spec("app1", &params(vec![]));
    let ports = spec.ports.expect("ports");
    assert_eq!(&names(&ports)[..3], ["ttyd", "dbx", "file-server"]);
}

/// 线级用例（真实 client 连本地假 K8s API）：只有 deploy-host 宿主机形态登记注册表，
/// 才需要走到真实的请求/应答。
#[cfg(all(feature = "kubernetes", feature = "deploy-host"))]
#[path = "k8s_app_expose_wire_tests.rs"]
mod wire;
