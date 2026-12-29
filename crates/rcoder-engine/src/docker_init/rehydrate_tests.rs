//! deploy-host K8s 启动回填：运行容器 Service 的 nodePort 整表登记。

use super::{node_port_map, register_app_service_node_ports};
use k8s_openapi::api::core::v1::{Service, ServicePort, ServiceSpec};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use std::collections::BTreeMap;
use std::collections::HashMap;

fn service(name: &str, app_id: Option<&str>, type_: &str, ports: Vec<ServicePort>) -> Service {
    let mut labels = BTreeMap::new();
    labels.insert(
        "app.kubernetes.io/managed-by".to_string(),
        "rcoder-app-manager".into(),
    );
    if let Some(app_id) = app_id {
        labels.insert("rcoder.io/app-id".to_string(), app_id.to_string());
    }
    Service {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            labels: Some(labels),
            ..Default::default()
        },
        spec: Some(ServiceSpec {
            type_: Some(type_.to_string()),
            ports: Some(ports),
            ..Default::default()
        }),
        status: None,
    }
}

fn port(name: &str, port: i32, node_port: Option<i32>) -> ServicePort {
    ServicePort {
        name: Some(name.to_string()),
        port,
        node_port,
        ..Default::default()
    }
}

fn resolve(app_id: &str, port: u16) -> Option<std::net::SocketAddr> {
    shared_types::published::resolve_published_addr(
        &shared_types::app_runtime_container_name(app_id),
        port,
    )
    .ok()
}

/// 宿主机 K8s 重启后：运行容器按 nodePort 整表登记，键 = 运行容器名（创建链登记的
/// 同一个键，平台与代理都按它查表）；ClusterIP 的 Service 不可达，不登记、如实计数。
#[test]
fn application_services_register_their_node_ports_under_the_runtime_container_name() {
    const NODE: std::net::IpAddr = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
    let reachable = service(
        "rcoder-app-hostapp-svc",
        Some("hostapp"),
        "NodePort",
        vec![
            port("http", 9080, Some(31080)),
            port("ttyd", 7681, Some(31781)),
            port("dbx", 4224, Some(31224)),
            port("file-server", 60000, Some(32000)),
            port("app-cli-admin", 3010, Some(31010)),
        ],
    );
    let cluster_ip = service(
        "rcoder-app-legacyapp-svc",
        Some("legacyapp"),
        "ClusterIP",
        vec![port("http", 9080, None)],
    );
    let unlabelled = service(
        "rcoder-app-orphan-svc",
        None,
        "NodePort",
        vec![port("http", 9080, Some(1))],
    );

    let counts = register_app_service_node_ports(vec![reachable, cluster_ip, unlabelled], NODE);

    assert_eq!(counts, (1, 1));
    for (port, node_port) in [
        (shared_types::APP_ENTRY_PORT, 31080),
        (shared_types::TTYD_PORT, 31781),
        (shared_types::DBX_PORT, 31224),
        (shared_types::AGENT_FILE_SERVER_PORT, 32000),
        (shared_types::APP_CLI_ADMIN_PORT, 31010),
    ] {
        assert_eq!(
            resolve("hostapp", port),
            Some(std::net::SocketAddr::new(NODE, node_port)),
            "port {port}"
        );
    }
    assert!(
        resolve("legacyapp", shared_types::APP_CLI_ADMIN_PORT).is_none(),
        "a ClusterIP Service has no host address to register"
    );
    shared_types::published::unregister(&shared_types::app_runtime_container_name("hostapp"));
}

/// 同应用的另一条同标签 Service（如预留的 `<app>-nodeport`）不是登记来源：列在主 Service
/// 之后也不能覆盖主 Service 的整张映射；同名但正在删除的对象同样跳过。
#[test]
fn only_the_primary_application_service_registers_its_node_ports() {
    const NODE: std::net::IpAddr = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
    let primary = service(
        "rcoder-app-sharedapp-svc",
        Some("sharedapp"),
        "NodePort",
        vec![
            port("http", 9080, Some(31080)),
            port("app-cli-admin", 3010, Some(31010)),
        ],
    );
    let extra = service(
        "rcoder-app-sharedapp-nodeport",
        Some("sharedapp"),
        "NodePort",
        vec![port("tcp", 8080, Some(31880))],
    );
    let mut terminating = service(
        "rcoder-app-sharedapp-svc",
        Some("sharedapp"),
        "NodePort",
        vec![port("http", 9080, Some(39999))],
    );
    terminating.metadata.deletion_timestamp = Some(
        k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(k8s_openapi::jiff::Timestamp::now()),
    );

    let counts = register_app_service_node_ports(vec![primary, extra, terminating], NODE);

    assert_eq!(counts, (1, 0));
    assert_eq!(
        resolve("sharedapp", shared_types::APP_ENTRY_PORT),
        Some(std::net::SocketAddr::new(NODE, 31080)),
        "the extra Service must not replace the primary mapping"
    );
    assert_eq!(
        resolve("sharedapp", shared_types::APP_CLI_ADMIN_PORT),
        Some(std::net::SocketAddr::new(NODE, 31010))
    );
    assert!(
        resolve("sharedapp", 8080).is_none(),
        "ports of the extra Service stay under its own responsibility"
    );
    shared_types::published::unregister(&shared_types::app_runtime_container_name("sharedapp"));
}

/// nodePort 整表：全部端口都分配了才有映射；缺一个、没有端口都不登记（绝不登记半张表）。
#[test]
fn node_port_map_requires_every_port_to_be_assigned() {
    let spec = ServiceSpec {
        type_: Some("NodePort".to_string()),
        ports: Some(vec![
            port("a", 3010, Some(31010)),
            port("b", 7681, Some(31781)),
        ]),
        ..Default::default()
    };
    let mut expected = HashMap::new();
    expected.insert(3010u16, 31010u16);
    expected.insert(7681u16, 31781u16);
    assert_eq!(node_port_map(Some(&spec)), Some(expected));

    let pending = ServiceSpec {
        ports: Some(vec![port("a", 3010, Some(31010)), port("b", 7681, None)]),
        ..Default::default()
    };
    assert_eq!(node_port_map(Some(&pending)), None);
    let empty = ServiceSpec::default();
    assert_eq!(node_port_map(Some(&empty)), None);
    assert_eq!(node_port_map(None), None);
}
