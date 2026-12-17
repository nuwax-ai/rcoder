//! deploy-host 宿主机形态下 app Service 的线级用例：真实 `kube::Client` 连本地假 K8s API，
//! 按请求逐条断言发给 apiserver 的内容，再核对 published 注册表里的登记。

use super::*;
use crate::runtime::fake_kube_api::{client, read_request, respond, runtime};

/// 活对象的一个端口：(名称, 容器端口, 已分配的 nodePort——None 表示没分配过)。
type LivePort = (&'static str, i32, Option<i32>);

/// 已分配过 nodePort 的 NodePort Service（没有管理口；末尾是这次更新要去掉的端口）。
const ASSIGNED: &[LivePort] = &[
    ("http", 9080, Some(30165)),
    ("ttyd", 7681, Some(30333)),
    ("dbx", 4224, Some(31677)),
    ("file-server", 60000, Some(31333)),
    ("legacy-entry", 8080, Some(30999)),
];

/// 活对象上有、这次更新不再要的端口（应用早期声明过的入口）。
const REMOVED: &[i32] = &[8080];

/// 没分配过 nodePort 的 ClusterIP Service（端口齐全，含管理口）。
const UNASSIGNED: &[LivePort] = &[
    ("http", 9080, None),
    ("ttyd", 7681, None),
    ("dbx", 4224, None),
    ("file-server", 60000, None),
    ("app-cli-admin", 3010, None),
];

const HOST: std::net::IpAddr = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

fn addr(node_port: i32) -> std::net::SocketAddr {
    std::net::SocketAddr::new(HOST, node_port as u16)
}

fn registered(key: &str, port: u16) -> Option<std::net::SocketAddr> {
    shared_types::published::resolve_published_addr(key, port).ok()
}

/// 假 apiserver 上现存的 Service（uid / resourceVersion 固定）。
fn live_service(name: &str, live_type: &str, ports: &[LivePort]) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": "v1",
        "kind": "Service",
        "metadata": {
            "name": name,
            "namespace": "review-test",
            "uid": "svc-uid-1",
            "resourceVersion": "9"
        },
        "spec": {
            "type": live_type,
            "ports": ports
                .iter()
                .map(|(name, port, node_port)| serde_json::json!({
                    "name": name,
                    "port": port,
                    "targetPort": port,
                    "protocol": "TCP",
                    "nodePort": node_port,
                }))
                .collect::<Vec<_>>(),
        }
    })
}

/// 收一条请求：断言方法，返回（连接, 请求头, 解析成 JSON 的正文——没有正文时为 Null）。
async fn next_request(
    listener: &tokio::net::TcpListener,
    method: &str,
) -> (tokio::net::TcpStream, String, serde_json::Value) {
    let (mut stream, _) = listener.accept().await.expect("accept");
    let (head, body) = read_request(&mut stream).await;
    assert!(head.starts_with(method), "expected {method}: {head}");
    let json = if body.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&body).expect("request body")
    };
    (stream, head, json)
}

async fn serve_live(listener: &tokio::net::TcpListener, live: &serde_json::Value) {
    let (mut stream, head, _) = next_request(listener, "GET ").await;
    assert!(head.contains(live["metadata"]["name"].as_str().expect("name")));
    respond(&mut stream, "200 OK", live).await;
}

/// 校验更新 Service 的 PATCH：前置条件来自活对象（uid / resourceVersion），类型改成
/// NodePort，活对象里已分配的 nodePort 原样带回、没分配过的不带，[`REMOVED`] 里的端口
/// 不再出现。返回按这份 patch 生成的更新后对象；`fill_unassigned` 给还没分配的端口补上
/// nodePort（模拟 apiserver 分配完成）。
fn checked_update(
    patch: serde_json::Value,
    object: &str,
    live_ports: &[LivePort],
    fill_unassigned: bool,
) -> serde_json::Value {
    assert_eq!(patch["metadata"]["uid"], "svc-uid-1");
    assert_eq!(patch["metadata"]["resourceVersion"], "9");
    assert_eq!(patch["spec"]["type"], "NodePort");
    let ports = patch["spec"]["ports"].as_array().expect("ports");
    for port in REMOVED {
        assert!(
            ports.iter().all(|entry| entry["port"] != *port),
            "port {port} was removed from the application and must leave the Service"
        );
    }
    for (name, port, node_port) in live_ports
        .iter()
        .filter(|(_, port, _)| !REMOVED.contains(port))
    {
        let entry = ports
            .iter()
            .find(|entry| entry["port"] == *port)
            .unwrap_or_else(|| panic!("port {port} missing from the update"));
        assert_eq!(entry["name"], *name);
        match node_port {
            Some(assigned) => assert_eq!(
                entry["nodePort"], *assigned,
                "port {port} must keep its nodePort"
            ),
            None => assert!(
                entry.get("nodePort").is_none_or(|value| value.is_null()),
                "port {port} had no nodePort to keep"
            ),
        }
    }
    let admin = ports
        .iter()
        .find(|entry| entry["port"] == 3010)
        .expect("admin port");
    assert!(
        admin.get("nodePort").is_none_or(|value| value.is_null()),
        "a newly exposed port gets its nodePort from the apiserver"
    );
    let mut updated = patch.clone();
    updated["apiVersion"] = serde_json::json!("v1");
    updated["kind"] = serde_json::json!("Service");
    updated["metadata"] = serde_json::json!({
        "name": object,
        "namespace": "review-test",
        "uid": "svc-uid-1",
        "resourceVersion": "10"
    });
    if fill_unassigned {
        for (index, entry) in updated["spec"]["ports"]
            .as_array_mut()
            .expect("ports")
            .iter_mut()
            .enumerate()
        {
            if entry.get("nodePort").is_none_or(|value| value.is_null()) {
                entry["nodePort"] = serde_json::json!(31000 + index as i32);
            }
        }
    }
    updated
}

async fn apply(address: std::net::SocketAddr, app: &str) -> ContainerRuntimeResult<()> {
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        runtime(client(address)).apply_app_service(app, &params(vec![http_port()])),
    )
    .await
    .expect("bounded apply")
}

/// 宿主机形态：Service 不存在 → 创建为 NodePort，写响应里分配的 nodePort 按运行
/// 容器名登记注册表（平台与代理都按这个键查表）。
#[tokio::test]
async fn host_form_apply_registers_the_created_service_node_ports() {
    const APP: &str = "hostwire";
    const SERVICE: &str = "rcoder-app-hostwire-svc";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let (mut stream, head, _) = next_request(&listener, "GET ").await;
        assert!(head.contains(SERVICE), "{head}");
        respond(
            &mut stream,
            "404 Not Found",
            &serde_json::json!({
                "apiVersion":"v1","kind":"Status","status":"Failure",
                "reason":"NotFound","message":"absent","code":404
            }),
        )
        .await;
        let (mut stream, head, mut service) = next_request(&listener, "POST ").await;
        assert!(head.contains("/services"), "{head}");
        assert_eq!(service["metadata"]["name"], SERVICE);
        assert_eq!(service["spec"]["type"], "NodePort");
        for (index, port) in service["spec"]["ports"]
            .as_array_mut()
            .expect("ports")
            .iter_mut()
            .enumerate()
        {
            port["nodePort"] = serde_json::json!(31000 + index);
        }
        service["metadata"]["resourceVersion"] = serde_json::json!("1");
        respond(&mut stream, "201 Created", &service).await;
        service
    });

    apply(address, APP).await.expect("apply app service");

    let created = server.await.expect("wire assertions");
    let container = shared_types::app_runtime_container_name(APP);
    for port in created["spec"]["ports"].as_array().expect("ports") {
        let container_port = u16::try_from(port["port"].as_i64().expect("port")).expect("u16");
        let node_port = i32::try_from(port["nodePort"].as_i64().expect("nodePort")).expect("i32");
        assert_eq!(
            registered(&container, container_port),
            Some(addr(node_port)),
            "port {container_port}"
        );
    }
    assert!(
        registered(SERVICE, 7681).is_none(),
        "the Service name must not become a registry key"
    );
    shared_types::published::unregister(&container);
}

/// 宿主机形态更新存量 Service（新建之后每次部署都走这里）：
/// - 活对象里已分配的 nodePort 随 patch 带回，没分配过的（ClusterIP 转 NodePort、新加的
///   管理口）留给 apiserver 分配；
/// - 更新期间原登记原样可用——运行中的应用靠它保持可达；
/// - 登记以更新后读回的 nodePort 为准（整条替换）：这次更新去掉的端口不再有映射，
///   Service 名不成为注册表键。
#[tokio::test]
async fn host_form_update_keeps_assigned_node_ports_and_reregisters() {
    const APP: &str = "hostupdate";
    const SERVICE: &str = "rcoder-app-hostupdate-svc";
    const KEY: &str = "rcoder-app-hostupdate";
    let scenarios: [(&str, &[LivePort]); 2] = [("NodePort", ASSIGNED), ("ClusterIP", UNASSIGNED)];
    for (live_type, live_ports) in scenarios {
        let live = live_service(SERVICE, live_type, live_ports);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let server = tokio::spawn(async move {
            serve_live(&listener, &live).await;
            let (mut stream, _, patch) = next_request(&listener, "PATCH ").await;
            assert_eq!(
                registered(KEY, 7681),
                Some(addr(30333)),
                "the existing registration stays in place while the Service is updated"
            );
            let updated = checked_update(patch, SERVICE, live_ports, true);
            respond(&mut stream, "200 OK", &updated).await;
            updated
        });

        shared_types::published::register_node_ports(
            KEY,
            HOST,
            std::collections::HashMap::from([(7681u16, 30333u16), (8080u16, 30999u16)]),
        );
        apply(address, APP).await.expect("apply app service");
        let updated = server.await.expect("wire assertions");

        for entry in updated["spec"]["ports"].as_array().expect("ports") {
            let port = u16::try_from(entry["port"].as_i64().expect("port")).expect("u16");
            let node_port =
                i32::try_from(entry["nodePort"].as_i64().expect("nodePort")).expect("i32");
            assert_eq!(
                registered(KEY, port),
                Some(addr(node_port)),
                "port {port} of a {live_type} Service"
            );
        }
        for port in REMOVED {
            assert!(
                registered(KEY, *port as u16).is_none(),
                "port {port} left the Service, its mapping must go with it"
            );
        }
        assert!(
            registered(SERVICE, 7681).is_none(),
            "the Service name must not become a registry key"
        );
        shared_types::published::unregister(KEY);
    }
}

/// 更新被 apiserver 拒绝（Deployment 可能已经改了、还在跑）：报错，原登记原样保留——
/// 撤掉它会让这个应用的全部入口不可达，直到下次成功的部署或进程重启。
#[tokio::test]
async fn host_form_failed_update_keeps_the_existing_registration() {
    const APP: &str = "hostreject";
    const SERVICE: &str = "rcoder-app-hostreject-svc";
    const KEY: &str = "rcoder-app-hostreject";
    let live = live_service(SERVICE, "NodePort", ASSIGNED);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        serve_live(&listener, &live).await;
        let (mut stream, _, patch) = next_request(&listener, "PATCH ").await;
        checked_update(patch, SERVICE, ASSIGNED, false);
        respond(
            &mut stream,
            "500 Internal Server Error",
            &serde_json::json!({
                "apiVersion":"v1","kind":"Status","status":"Failure",
                "reason":"InternalError","message":"etcdserver: request timed out",
                "code":500
            }),
        )
        .await;
    });

    shared_types::published::register_node_ports(
        KEY,
        HOST,
        std::collections::HashMap::from([
            (7681u16, 30333u16),
            (60000u16, 31333u16),
            (8080u16, 30999u16),
        ]),
    );
    let error = apply(address, APP)
        .await
        .expect_err("a rejected update is reported");
    server.await.expect("wire assertions");
    assert!(
        matches!(
            error,
            ContainerRuntimeError::K8sError(ref message)
                if message.contains("conditioned update service")
        ),
        "{error}"
    );
    for (port, node_port) in [(7681u16, 30333i32), (60000, 31333), (8080, 30999)] {
        assert_eq!(
            registered(KEY, port),
            Some(addr(node_port)),
            "the registration outlives a rejected update"
        );
    }
    shared_types::published::unregister(KEY);
}

/// Service 已更新但 nodePort 迟迟没分配齐（读回超时）：报错，原登记同样保留。
#[tokio::test]
async fn host_form_incomplete_read_back_keeps_the_existing_registration() {
    const APP: &str = "hostpending";
    const SERVICE: &str = "rcoder-app-hostpending-svc";
    const KEY: &str = "rcoder-app-hostpending";
    let live = live_service(SERVICE, "NodePort", ASSIGNED);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        serve_live(&listener, &live).await;
        let (mut stream, _, patch) = next_request(&listener, "PATCH ").await;
        // 管理口还没有 nodePort：此后每次读回都是这同一个不完整的对象
        let pending = checked_update(patch, SERVICE, ASSIGNED, false);
        respond(&mut stream, "200 OK", &pending).await;
        // 读回预算：每 500ms 读一次，第 11 轮放弃
        for _ in 0..10 {
            let (mut stream, _, _) = next_request(&listener, "GET ").await;
            respond(&mut stream, "200 OK", &pending).await;
        }
    });

    shared_types::published::register_node_ports(
        KEY,
        HOST,
        std::collections::HashMap::from([(7681u16, 30333u16)]),
    );
    let error = apply(address, APP)
        .await
        .expect_err("nodePorts that never complete are reported");
    server.await.expect("wire assertions");
    assert!(
        matches!(
            error,
            ContainerRuntimeError::ConnectionError(ref message)
                if message.contains("incomplete port assignments")
        ),
        "{error}"
    );
    assert_eq!(
        registered(KEY, 7681),
        Some(addr(30333)),
        "the registration outlives an update whose nodePorts never complete"
    );
    shared_types::published::unregister(KEY);
}

/// 用户端口的号撞上平台固定端口：写任何对象之前就拒绝，apiserver 一个请求都收不到，
/// 并且带着"没有派发任何写"的证明（操作按未变更被拒收尾）。等到写 Service 那一步才被拒
/// 的话，Deployment 已经改了。创建和更新走同一个入口，两种写法都要这样。
#[tokio::test]
async fn conflicting_user_port_is_rejected_before_any_request() {
    const APP: &str = "hostconflict";
    // None = 创建；Some = 更新（带活对象的 resourceVersion 和已准入的操作上下文）。
    for version in [None, Some("71")] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let (first_request_tx, first_request_rx) = tokio::sync::oneshot::channel::<String>();
        let mut first_request_tx = Some(first_request_tx);
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (head, _) = read_request(&mut stream).await;
                if let Some(sender) = first_request_tx.take()
                    && sender.send(head).is_err()
                {
                    break;
                }
                respond(
                    &mut stream,
                    "500 Internal Server Error",
                    &serde_json::json!({
                        "apiVersion":"v1","kind":"Status","status":"Failure",
                        "reason":"InternalError","message":"unexpected request","code":500
                    }),
                )
                .await;
            }
        });

        let mut request = params(vec![user_port("web", 7681)]);
        if let Some(version) = version {
            let context = shared_types::UserAppExecutionContext {
                app_id: APP.into(),
                lifecycle_id: "life-one".into(),
                operation_id: "update-one".into(),
                executor_id: "executor-one".into(),
                request_fingerprint: "a".repeat(64),
            };
            request.project_id = Some(APP.into());
            request.mutation_target = Some(shared_types::UserAppMutationTarget {
                context: context.clone(),
                resource: shared_types::AppResourceIdentity {
                    kind: shared_types::AppResourceKind::Deployment,
                    name: shared_types::app_runtime_container_name(APP),
                    uid: "uid-one".into(),
                    resource_version: Some(version.into()),
                },
            });
            request.execution_context = Some(context);
        }
        let error = runtime(client(address))
            .write_app_resources(
                APP,
                &request,
                None,
                None,
                container_runtime_api::HttpExpose::Pingora,
                version,
            )
            .await
            .expect_err("a port number taken by the platform is rejected");
        let reached =
            tokio::time::timeout(std::time::Duration::from_millis(500), first_request_rx).await;
        server.abort();

        assert!(
            matches!(
                error,
                ContainerRuntimeError::CreationAborted { ref progress, ref source }
                    if progress.safe_finish_ok()
                        && matches!(
                            **source,
                            ContainerRuntimeError::ConfigurationError(ref message)
                                if message.contains("'web' cannot use port 7681")
                                    && message.contains("'ttyd' port inside the runtime container")
                        )
            ),
            "version {version:?}: {error}"
        );
        assert!(
            reached.is_err(),
            "version {version:?}: a request reached the apiserver: {:?}",
            reached.ok().and_then(|inner| inner.ok())
        );
    }
}
