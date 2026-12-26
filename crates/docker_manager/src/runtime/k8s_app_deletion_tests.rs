//! deploy-host 宿主机形态：运行容器 Service 确认删除后撤销它在 published 注册表的登记。

use super::*;
use crate::runtime::fake_kube_api::{client, read_request, respond, runtime};

/// 宿主机形态：app Service 确认删除后撤登记（键 = 运行容器名），别的应用的登记不受影响——
/// 残留映射会指向日后复用那个 nodePort 的别的 Service。
#[tokio::test]
async fn host_form_deleting_the_app_service_drops_its_registry_entry() {
    const APP: &str = "hostdelete";
    const KEY: &str = "rcoder-app-hostdelete";
    const BYSTANDER: &str = "rcoder-app-bystander";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let not_found = serde_json::json!({
            "apiVersion":"v1","kind":"Status","status":"Failure",
            "reason":"NotFound","message":"absent","code":404
        });
        for step in 0..2 {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let (head, _body) = read_request(&mut stream).await;
            assert!(
                head.contains("/services/rcoder-app-hostdelete-svc"),
                "{head}"
            );
            if step == 0 {
                assert!(head.starts_with("DELETE "), "{head}");
                respond(
                    &mut stream,
                    "200 OK",
                    &serde_json::json!({
                        "apiVersion":"v1","kind":"Status","status":"Success","code":200
                    }),
                )
                .await;
            } else {
                assert!(head.starts_with("GET "), "{head}");
                respond(&mut stream, "404 Not Found", &not_found).await;
            }
        }
    });

    let ports = std::collections::HashMap::from([(7681u16, 31001u16)]);
    let host = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
    shared_types::published::register_node_ports(KEY, host, ports.clone());
    shared_types::published::register_node_ports(BYSTANDER, host, ports);
    let snapshot = AppDeletionSnapshot {
        app_id: APP.into(),
        operation_id: "operation-1".into(),
        resources: vec![AppResourceIdentity {
            kind: Kind::Service,
            name: "rcoder-app-hostdelete-svc".into(),
            uid: "service-uid-1".into(),
            resource_version: Some("7".into()),
        }],
        directories: None,
    };

    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        runtime(client(address)).delete_captured(&snapshot, false),
    )
    .await
    .expect("bounded delete")
    .expect("delete captured service");
    server.await.expect("wire assertions");

    assert!(
        shared_types::published::resolve_published_addr(KEY, 7681).is_err(),
        "the deleted Service must leave no registry entry"
    );
    assert!(
        shared_types::published::resolve_published_addr(BYSTANDER, 7681).is_ok(),
        "another application's entry must survive"
    );
    shared_types::published::unregister(BYSTANDER);
}
