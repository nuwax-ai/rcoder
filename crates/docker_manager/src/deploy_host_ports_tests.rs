//! [`published_ports_for`] 的端口清单：rcoder 进程会拨的每个平台端口都得在清单里，
//! 否则 Published 模式下容器没有这个端口的宿主机映射，拨号只能报地址未就绪。

use super::*;

#[test]
fn runtime_container_publishes_the_ports_the_platform_dials() {
    let ports = published_ports_for(&ServiceType::Userapp);
    for port in [
        TTYD_PORT,
        APP_CLI_ADMIN_PORT,
        FILE_SERVER_PORT,
        DBX_PORT,
        HTTP_PORT,
        GRPC_PORT,
    ] {
        assert!(
            ports.contains(&port),
            "runtime container must publish port {port}"
        );
    }
}

#[test]
fn builder_keeps_its_own_platform_ports() {
    let ports = published_ports_for(&ServiceType::UserappBuilder);
    for port in [
        APP_CLI_ADMIN_PORT,
        APP_ENTRY_PORT,
        IME_PORT,
        FILE_SERVER_PORT,
        DBX_PORT,
    ] {
        assert!(ports.contains(&port), "builder must publish port {port}");
    }
}

#[test]
fn computer_family_publishes_ime_and_runtime_ttyd() {
    for service_type in [
        ServiceType::ComputerAgentRunner,
        ServiceType::ComputerNormalProject,
    ] {
        let ports = published_ports_for(&service_type);
        for port in [IME_PORT, TTYD_PORT, NOVNC_PORT] {
            assert!(
                ports.contains(&port),
                "{service_type} must publish port {port}"
            );
        }
    }
}

#[test]
fn port_lists_have_no_duplicates() {
    for service_type in [
        ServiceType::Userapp,
        ServiceType::UserappBuilder,
        ServiceType::ComputerAgentRunner,
        ServiceType::ComputerNormalProject,
    ] {
        let ports = published_ports_for(&service_type);
        let mut unique = ports.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(ports.len(), unique.len(), "{service_type}");
    }
}
