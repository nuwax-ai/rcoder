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

fn user_port(name: &str, port: u16) -> AppPortSpec {
    AppPortSpec {
        name: name.into(),
        port,
        expose_type: ExposeType::Tcp,
        strip_prefix: None,
    }
}

/// 测试侧的期望 spec：与 `apply_app_service` 相同的两步（`app_service_ports` →
/// `app_service_spec_from_ports`，不算告警）。
fn app_service_spec(params: &ContainerCreateParams) -> ContainerRuntimeResult<ServiceSpec> {
    app_service_ports(params).map(|service| app_service_spec_from_ports(service.ports))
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
    let spec = app_service_spec(&params(vec![http_port()])).expect("service spec");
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
    let spec = app_service_spec(&params(vec![http_port()])).expect("service spec");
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
    let spec = app_service_spec(&params(vec![user_ttyd, http_port()])).expect("service spec");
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
    let spec = app_service_spec(&params(vec![])).expect("service spec");
    let ports = spec.ports.expect("ports");
    assert_eq!(&names(&ports)[..3], ["ttyd", "dbx", "file-server"]);
}

/// 用户端口的号与某个固定端口相同、名字不同：同号端口进不了同一个 Service，拒绝并点明
/// 撞的是哪个平台端口。容器形态的 Service 不声明管理口，3010 不在其中。
#[test]
fn user_port_numbered_like_a_builtin_is_rejected() {
    #[cfg(not(feature = "deploy-host"))]
    let reserved: &[(&str, u16, &str)] = &[
        ("web", 7681, "ttyd"),
        ("database", 4224, "dbx"),
        ("files", 60000, "file-server"),
    ];
    #[cfg(feature = "deploy-host")]
    let reserved: &[(&str, u16, &str)] = &[
        ("web", 7681, "ttyd"),
        ("database", 4224, "dbx"),
        ("files", 60000, "file-server"),
        ("admin", 3010, "app-cli-admin"),
    ];
    for (name, number, builtin) in reserved {
        let error = app_service_spec(&params(vec![user_port(name, *number)]))
            .expect_err("two ports with one number cannot share a Service");
        assert!(
            matches!(
                &error,
                ContainerRuntimeError::ConfigurationError(message)
                    if message.contains(&format!("'{name}' cannot use port {number}"))
                        && message.contains(&format!("'{builtin}'"))
            ),
            "{error}"
        );
    }
}

/// 用户端口连名带号都占了固定端口的：按撞名处理，保留用户端口、固定端口不再声明，
/// Service 里这个端口号只出现一次。容器形态的 Service 不声明管理口，3010 不在其中。
#[test]
fn user_port_named_and_numbered_like_a_builtin_is_kept() {
    #[cfg(not(feature = "deploy-host"))]
    let colliding: &[(&str, u16)] = &[("ttyd", 7681), ("dbx", 4224), ("file-server", 60000)];
    #[cfg(feature = "deploy-host")]
    let colliding: &[(&str, u16)] = &[
        ("ttyd", 7681),
        ("dbx", 4224),
        ("file-server", 60000),
        ("app-cli-admin", 3010),
    ];
    for (name, number) in colliding {
        let spec = app_service_spec(&params(vec![user_port(name, *number)]))
            .expect("the user port wins its name");
        let ports = spec.ports.expect("ports");
        assert_eq!(names(&ports)[0], *name);
        let with_that_number: Vec<_> = ports
            .iter()
            .filter(|port| port.port == i32::from(*number))
            .collect();
        assert_eq!(with_that_number.len(), 1);
        assert_eq!(with_that_number[0].name.as_deref(), Some(*name));
    }
}

/// 被用户端口按撞名挤掉的固定端口由 `app_service_ports` 一次算出、记录在
/// `skipped_builtins`：校验入口只用 `ports` 判合法，告警只留给写 Service 的
/// `apply_app_service` 打一次。
#[test]
fn occupied_builtins_are_reported_for_the_single_warning() {
    let AppServicePorts {
        ports,
        skipped_builtins,
    } = app_service_ports(&params(vec![
        user_port("ttyd", 9000),
        user_port("dbx", 4224),
    ]))
    .expect("name collisions are kept, not rejected");
    assert_eq!(skipped_builtins, [("ttyd", 9000), ("dbx", 4224)]);
    let user_ttyd: Vec<_> = ports
        .iter()
        .filter(|port| port.name.as_deref() == Some("ttyd"))
        .collect();
    assert_eq!(user_ttyd.len(), 1);
    assert_eq!(user_ttyd[0].port, 9000);
}

/// 两个用户端口同号：同样进不了 Service（更新请求的端口不经创建时的校验）。
#[test]
fn user_ports_sharing_a_number_are_rejected() {
    let error = app_service_spec(&params(vec![
        user_port("api", 8080),
        user_port("web", 8080),
    ]))
    .expect_err("two ports with one number cannot share a Service");
    assert!(
        matches!(
            &error,
            ContainerRuntimeError::ConfigurationError(message)
                if message.contains("'api' and 'web' both use port 8080")
        ),
        "{error}"
    );
}

/// 线级用例（真实 client 连本地假 K8s API）：只有 deploy-host 宿主机形态登记注册表，
/// 才需要走到真实的请求/应答。
#[cfg(all(feature = "kubernetes", feature = "deploy-host"))]
#[path = "k8s_app_expose_wire_tests.rs"]
mod wire;
