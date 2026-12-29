//! 运行容器 file-server 拨号地址（[`super::prod_file_server_addr`]）在各运行形态下的取值。
use super::prod_file_server_addr;

/// 没有 `host`（容器还没定位到）就没有地址。
#[test]
fn a_missing_host_has_no_address() {
    assert_eq!(prod_file_server_addr("appa", None), None);
    assert_eq!(prod_file_server_addr("appa", Some("")), None);
}

/// 容器 / K8s 形态：`host` 原样加 file-server 端口——K8s 是 Service FQDN，Docker 是容器 IPv4。
#[cfg(not(feature = "deploy-host"))]
#[test]
fn container_forms_dial_the_given_host() {
    for host in ["10.0.0.5", "rcoder-app-appa-svc.test.svc.cluster.local"] {
        assert_eq!(
            prod_file_server_addr("appa", Some(host)),
            Some(format!("{host}:{}", shared_types::AGENT_FILE_SERVER_PORT)),
            "{host}"
        );
    }
}

/// 宿主机形态：只按容器名查 published 注册表，传进来的 `host` 是什么都与结果无关；
/// 没登记、没映射 file-server 端口时不猜地址。
#[cfg(feature = "deploy-host")]
#[test]
fn host_form_dials_the_registered_address_by_container_name() {
    use shared_types::published;

    let app_id = "addrfixture";
    let container = format!(
        "{}-{app_id}",
        shared_types::ServiceType::Userapp.container_prefix()
    );
    published::unregister(&container);
    assert_eq!(
        prod_file_server_addr(app_id, Some("10.0.0.5")),
        None,
        "an unregistered container must not guess a local port"
    );

    published::register(
        &container,
        std::collections::HashMap::from([(shared_types::AGENT_FILE_SERVER_PORT, 32210)]),
    );
    for host in ["10.0.0.5", container.as_str()] {
        assert_eq!(
            prod_file_server_addr(app_id, Some(host)),
            Some("127.0.0.1:32210".to_owned()),
            "published port is looked up by container name, not by {host}"
        );
    }

    published::register_direct(&container, "10.0.0.5".parse().expect("fixture address"));
    assert_eq!(
        prod_file_server_addr(app_id, Some("172.20.0.9")),
        Some(format!("10.0.0.5:{}", shared_types::AGENT_FILE_SERVER_PORT)),
        "direct reach dials the registered container IP with the container port"
    );

    published::register(
        &container,
        std::collections::HashMap::from([(9080u16, 32211u16)]),
    );
    assert_eq!(
        prod_file_server_addr(app_id, Some("10.0.0.5")),
        None,
        "the file-server port is not mapped"
    );
    published::unregister(&container);
}
