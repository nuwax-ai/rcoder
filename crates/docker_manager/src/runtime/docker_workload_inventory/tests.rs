use super::*;
use serde_json::{Value, json};
use shared_types::{
    MultiImageConfig, ServiceImageConfig, ServiceMountConfig, ServiceResourceLimits, ServiceType,
    USERAPP_DOCKER_APP_ID_LABEL,
};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::log_directory::{LOG_MOUNTS_LABEL, LogMountRecord, encode_log_mounts};
use crate::runtime::docker_runtime::DockerRuntime;
use crate::runtime::fake_daemon::{ScriptedDaemon, Step, no_such_container, scripted, step};

const COMPUTER_ID: &str = "c0000000000000000000000000000000000000000000000000000000000000001";
const SECOND_ID: &str = "c0000000000000000000000000000000000000000000000000000000000000003";
const COMPUTER_NAME: &str = "computer-agent-runner-u7";
const COMPUTER_IMAGE: &str = "registry.test/runner:0.1.490";
const DESIRED_IMAGE: &str = "registry.test/runner:0.1.495";
const GIB: i64 = 1024 * 1024 * 1024;

fn labels(entries: &[(&str, &str)]) -> HashMap<String, String> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect()
}

fn computer_labels() -> Value {
    serde_json::to_value(labels(&[
        (IDENTIFIER_LABEL, "u7"),
        (
            SERVICE_TYPE_LABEL,
            ServiceType::ComputerAgentRunner.container_family_key(),
        ),
    ]))
    .unwrap()
}

fn prod_labels() -> Value {
    serde_json::to_value(labels(&[
        (MANAGED_BY_LABEL, APP_MANAGED_BY),
        (USERAPP_DOCKER_APP_ID_LABEL, "app-1"),
        (SERVICE_TYPE_LABEL, "user-app"),
    ]))
    .unwrap()
}

fn host_config(memory: Option<i64>, swap: Option<i64>, nano_cpus: Option<i64>) -> Value {
    json!({"Memory": memory, "MemorySwap": swap, "NanoCpus": nano_cpus})
}

fn container(
    id: &str,
    name: &str,
    labels: Value,
    state: Value,
    host: Value,
    mounts: Value,
    env: Value,
) -> Value {
    json!({
        "Id": id,
        "Name": format!("/{name}"),
        "Created": "2026-11-01T02:03:04.567Z",
        "Image": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "Config": {"Image": COMPUTER_IMAGE, "Labels": labels, "Env": env},
        "HostConfig": host,
        "Mounts": mounts,
        "State": state,
        "NetworkSettings": {"Networks": {}}
    })
}

fn bare(id: &str, name: &str, labels: Value, state: Value) -> Value {
    container(id, name, labels, state, Value::Null, json!([]), json!([]))
}

fn running() -> Value {
    json!({"Status": "running", "Running": true})
}

fn inspect(value: Value) -> ContainerInspectResponse {
    serde_json::from_value(value).expect("ContainerInspectResponse")
}

/// 一个在跑的 computer 容器：带 limits、四个挂载、rcoder 注入的环境变量。
fn computer() -> ContainerInspectResponse {
    inspect(container(
        COMPUTER_ID,
        COMPUTER_NAME,
        computer_labels(),
        running(),
        host_config(Some(4 * GIB), Some(8 * GIB), Some(2_000_000_000)),
        json!([
            {"Type": "bind", "Source": "/host/logs/container/u7-20261101", "Destination": "/app/container-logs", "RW": true},
            {"Type": "bind", "Source": "/host/computer-project-workspace/u7", "Destination": "/home/user", "RW": true},
            {"Type": "bind", "Source": "/host/wallpaper", "Destination": "/app/assets", "RW": false},
            {"Type": "volume", "Name": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
             "Source": "/var/lib/docker/volumes/0123456789abcdef/_data", "Destination": "/data", "RW": true}
        ]),
        json!([
            "PATH=/usr/local/bin:/usr/bin",
            "RUST_LOG=debug",
            "PROJECT_ID=p1",
            "USER_ID=u7",
            "TENANT_ID=",
            "CONTAINER_LOGS_DIR=/app/container-logs",
            "CONTAINER_LOG_NAME=u7-20261101",
            "EMPTY=",
            "NO_EQUALS_SIGN"
        ]),
    ))
}

fn computer_workload() -> ManagedWorkload {
    snapshot(
        &computer(),
        ServiceType::ComputerAgentRunner,
        "u7".into(),
        DESIRED_IMAGE.into(),
    )
}

/// 按测试配置（三个 agent 族都启用）把 inspect 结果折成快照。
fn snapshot(
    inspect: &ContainerInspectResponse,
    service_type: ServiceType,
    identifier: String,
    desired_image: String,
) -> ManagedWorkload {
    workload_from_inspect(
        inspect,
        service_type,
        identifier,
        desired_image,
        &fresh_log_destinations(&multi_image_config(true), &service_type),
    )
}

fn table(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect()
}

/// 三个 agent 族都启用、镜像都是 `DESIRED_IMAGE`；web 的 `RUST_LOG` 和另两族不同。
fn multi_image_config(computer_enabled: bool) -> MultiImageConfig {
    let service = |service_type: ServiceType, rust_log: &str, enabled, log_mount: Option<&str>| {
        (
            service_type.container_family_key().to_string(),
            ServiceImageConfig {
                service_type,
                image: Some(DESIRED_IMAGE.into()),
                enabled,
                environment: [("RUST_LOG".to_string(), rust_log.to_string())]
                    .into_iter()
                    .collect(),
                // 和 docker/config.yml 一样：每次创建都换新目录的日志挂载。builder 没有。
                mounts: log_mount
                    .map(|container_path| ServiceMountConfig {
                        container_path: container_path.into(),
                        host_path: "{resolved_path}/{log_dir_name}".into(),
                        read_only: false,
                        mount_type: "bind".into(),
                        resolve_from: Some("/app/logs".into()),
                    })
                    .into_iter()
                    .collect(),
                ..shared_types::default_agent_runner_service_config()
            },
        )
    };
    MultiImageConfig {
        services: [
            service(ServiceType::WebAgentRunner, "info", true, Some("/app/logs")),
            service(
                ServiceType::ComputerAgentRunner,
                "debug",
                computer_enabled,
                Some("/app/container-logs"),
            ),
            service(ServiceType::UserappBuilder, "debug", true, None),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    }
}

fn runtime_with(daemon: &ScriptedDaemon, multi_image_config: MultiImageConfig) -> DockerRuntime {
    runtime_at(daemon.address, multi_image_config)
}

fn runtime_at(
    address: std::net::SocketAddr,
    multi_image_config: MultiImageConfig,
) -> DockerRuntime {
    let (actor, containers) = crate::ContainerStateActor::new();
    tokio::spawn(actor.run());
    let manager = Arc::new(crate::DockerManager {
        docker: bollard::Docker::connect_with_http(
            &format!("http://{address}"),
            5,
            bollard::API_DEFAULT_VERSION,
        )
        .unwrap(),
        config: crate::DockerManagerConfig {
            multi_image_config,
            ..Default::default()
        },
        containers,
        main_network_name: Arc::new(tokio::sync::RwLock::new("test".into())),
        api_cache: Arc::new(crate::api_cache::DockerApiCache::new(600, 600, 100)),
    });
    let covered = PathBuf::from("/covered");
    let resolver =
        crate::HostPathResolver::from_mount_table(vec![(covered.clone(), covered)]).unwrap();
    DockerRuntime::with_log_path_resolver(manager, resolver)
}

fn runtime(daemon: &ScriptedDaemon) -> DockerRuntime {
    runtime_with(daemon, multi_image_config(true))
}

/// 按请求行应答的假 daemon：并发发出的 inspect 到达顺序不定，剧本不能靠先后。
struct DispatchDaemon {
    address: std::net::SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for DispatchDaemon {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl DispatchDaemon {
    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

async fn dispatch(
    answer: impl Fn(&str) -> Option<(u16, Value)> + Send + Sync + 'static,
) -> DispatchDaemon {
    let answer = Arc::new(answer);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut head = Vec::new();
            let mut byte = [0_u8; 1];
            while !head.ends_with(b"\r\n\r\n")
                && stream.read(&mut byte).await.is_ok_and(|read| read == 1)
            {
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap();
            let content_length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let mut body = vec![0_u8; content_length];
            if stream.read_exact(&mut body).await.is_err() {
                continue;
            }
            let request = head.lines().next().unwrap().to_owned();
            recorded.lock().unwrap().push(request.clone());
            let (status, body) = answer(&request).unwrap_or((500, no_such_container()));
            let body = body.to_string();
            let response = format!(
                "HTTP/1.1 {status} Response\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _written = stream.write_all(response.as_bytes()).await;
        }
    });
    DispatchDaemon {
        address,
        requests,
        server,
    }
}

fn summary(id: &str, labels: Value) -> Value {
    json!({"Id": id, "Names": ["/name"], "Labels": labels, "State": "running"})
}

fn list_step(containers: Value) -> Step {
    step("GET", "/containers/json", 200, containers)
}

#[test]
fn only_containers_with_rcoder_labels_are_in_the_inventory() {
    let agent = Some((ServiceType::ComputerAgentRunner, "u7".to_string()));
    let computer = labels(&[
        (IDENTIFIER_LABEL, "u7"),
        (SERVICE_TYPE_LABEL, "computer-agent-runner"),
    ]);
    assert_eq!(managed_identity(Some(&computer)), agent);

    // 常规项目和 Computer 共用一个容器，身份归到族代表值上。
    let normal = labels(&[
        (IDENTIFIER_LABEL, "u7"),
        (SERVICE_TYPE_LABEL, "computer-normal-project"),
    ]);
    assert_eq!(managed_identity(Some(&normal)), agent);

    let builder = labels(&[
        (IDENTIFIER_LABEL, "app-1"),
        (SERVICE_TYPE_LABEL, "user-app-builder"),
    ]);
    assert_eq!(
        managed_identity(Some(&builder)),
        Some((ServiceType::UserappBuilder, "app-1".to_string()))
    );

    let prod = labels(&[
        (MANAGED_BY_LABEL, APP_MANAGED_BY),
        (USERAPP_DOCKER_APP_ID_LABEL, "app-1"),
        (SERVICE_TYPE_LABEL, "user-app"),
    ]);
    assert_eq!(
        managed_identity(Some(&prod)),
        Some((ServiceType::Userapp, "app-1".to_string()))
    );
    // 生产实例的 service-type 对不上就不是它。
    let mut wrong_family = prod.clone();
    wrong_family.insert(SERVICE_TYPE_LABEL.into(), "web-agent-runner".into());
    assert_eq!(managed_identity(Some(&wrong_family)), None);

    let mut unmanaged_prod = prod;
    unmanaged_prod.remove(MANAGED_BY_LABEL);
    // 没有 managed-by 的 user-app 容器不属于任何一族。
    assert_eq!(managed_identity(Some(&unmanaged_prod)), None);

    for foreign in [
        labels(&[(SERVICE_TYPE_LABEL, "web-agent-runner")]),
        labels(&[
            (SERVICE_TYPE_LABEL, "web-agent-runner"),
            (IDENTIFIER_LABEL, ""),
        ]),
        labels(&[
            (IDENTIFIER_LABEL, "x"),
            (SERVICE_TYPE_LABEL, "something-else"),
        ]),
        labels(&[
            (MANAGED_BY_LABEL, "someone-else"),
            (SERVICE_TYPE_LABEL, "user-app"),
        ]),
        labels(&[("com.docker.compose.service", "mysql")]),
        HashMap::new(),
    ] {
        assert_eq!(managed_identity(Some(&foreign)), None, "{foreign:?}");
    }
    assert_eq!(managed_identity(None), None);
}

#[test]
fn inspect_maps_to_a_container_workload() {
    let workload = computer_workload();

    assert_eq!(workload.name, COMPUTER_NAME);
    assert_eq!(workload.uid, COMPUTER_ID);
    assert_eq!(workload.kind, WorkloadKind::Container);
    assert_eq!(workload.service_type, ServiceType::ComputerAgentRunner);
    assert_eq!(workload.identifier, "u7");
    assert_eq!((workload.replicas, workload.ready_replicas), (1, 1));
    assert_eq!(workload.updated_replicas, Some(1));
    assert!(workload.running() && workload.is_ready());
    assert!(workload.answers_status_queries());
    assert_eq!(workload.image, COMPUTER_IMAGE);
    assert_eq!(workload.desired_image, DESIRED_IMAGE);
    assert!(workload.drifted());
    assert_eq!(
        workload.created_at.map(|created| created.to_rfc3339()),
        Some("2026-11-01T02:03:04.567+00:00".to_string())
    );
    assert_eq!(
        workload.limits,
        table(&[("cpu", "2"), ("memory", "4Gi"), ("swap", "8Gi")])
    );
    assert_eq!(workload.resource_limits().swap, Some(8.0 * GIB as f64));
    assert!(workload.requests.is_empty());
    assert!(workload.workspace.is_none() && !workload.has_persistent_volume_claims());
    assert_eq!(
        workload.identity_env,
        table(&[("PROJECT_ID", "p1"), ("USER_ID", "u7")])
    );
    // 空值和没有等号的条目都不收。
    assert!(!workload.env.contains_key("TENANT_ID"));
    assert!(!workload.env.contains_key("EMPTY"));
    assert!(!workload.env.contains_key("NO_EQUALS_SIGN"));
    assert_eq!(workload.env["CONTAINER_LOG_NAME"], "u7-20261101");

    // 挂载按容器内路径排好序；日志目录挂载认得出来，数据挂载里没有它。
    let data: Vec<String> = workload
        .data_mounts()
        .iter()
        .map(|mount| mount.describe())
        .collect();
    assert_eq!(
        data,
        vec![
            "bind:/host/wallpaper -> /app/assets",
            "volume:/var/lib/docker/volumes/0123456789abcdef/_data -> /data",
            "bind:/host/computer-project-workspace/u7 -> /home/user",
        ]
    );
    let logs: Vec<_> = workload
        .mounts
        .iter()
        .filter(|mount| mount.log_directory)
        .collect();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].destination, "/app/container-logs");
    // 匿名卷照常算在数据挂载里：由计划拦住它。
    assert_eq!(workload.anonymous_volumes().len(), 1);
    assert!(!workload.mounts[0].read_write, "/app/assets is read-only");
}

#[test]
fn running_state_decides_replicas_and_readiness() {
    let state = |value: Value| {
        replicas(&inspect(bare(
            COMPUTER_ID,
            COMPUTER_NAME,
            computer_labels(),
            value,
        )))
    };

    // 在跑、没配健康检查：就绪。
    assert_eq!(state(running()), (1, 1));
    assert_eq!(
        state(json!({"Status": "running", "Running": true, "Health": {"Status": "healthy"}})),
        (1, 1)
    );
    // 在跑但健康检查还没通过，或已经不健康：不算就绪。
    assert_eq!(
        state(json!({"Status": "running", "Running": true, "Health": {"Status": "starting"}})),
        (1, 0)
    );
    assert_eq!(
        state(json!({"Status": "running", "Running": true, "Health": {"Status": "unhealthy"}})),
        (1, 0)
    );
    // 暂停的容器进程还在，但不可用。
    assert_eq!(
        state(json!({"Status": "paused", "Running": true, "Paused": true})),
        (1, 0)
    );
    assert_eq!(
        state(json!({"Status": "running", "Running": true, "Restarting": true})),
        (1, 0)
    );
    // 不在跑的一律是 0：退出、建了没启动、被删除中。
    for status in ["exited", "created", "dead", "removing"] {
        assert_eq!(
            state(json!({"Status": status, "Running": false})),
            (0, 0),
            "{status}"
        );
    }
    assert_eq!(state(Value::Null), (0, 0));
}

#[test]
fn preserved_limits_are_checked_through_the_creation_mapping() {
    let current = computer_workload();
    // 从现有 limits 反推、再经创建映射算回去：逐项相等。
    assert_eq!(
        verify_preserved_limits(&current, &current.resource_limits()),
        Ok(())
    );

    let drifted_swap = ServiceResourceLimits {
        swap: Some(2.0 * GIB as f64),
        ..current.resource_limits()
    };
    let reason = verify_preserved_limits(&current, &drifted_swap).unwrap_err();
    assert!(reason.contains("swap"), "{reason}");

    // 配置里没有 swap 时建出来的容器：MemorySwap 是 0（没设），limits 表里没有这一项。
    let no_swap = snapshot(
        &inspect(container(
            COMPUTER_ID,
            COMPUTER_NAME,
            computer_labels(),
            running(),
            host_config(Some(4 * GIB), Some(0), Some(2_000_000_000)),
            json!([]),
            json!([]),
        )),
        ServiceType::ComputerAgentRunner,
        "u7".into(),
        DESIRED_IMAGE.into(),
    );
    assert_eq!(no_swap.limits, table(&[("cpu", "2"), ("memory", "4Gi")]));
    // 现在的配置会给它加上 swap：重建会改 limits，不放行。
    assert!(verify_preserved_limits(&no_swap, &current.resource_limits()).is_err());
    assert_eq!(
        verify_preserved_limits(&no_swap, &no_swap.resource_limits()),
        Ok(())
    );

    // -1 是"不限 swap"，创建路径永远算不出这个值：对不上，不重启。
    let unlimited = snapshot(
        &inspect(container(
            COMPUTER_ID,
            COMPUTER_NAME,
            computer_labels(),
            running(),
            host_config(Some(4 * GIB), Some(-1), Some(0)),
            json!([]),
            json!([]),
        )),
        ServiceType::ComputerAgentRunner,
        "u7".into(),
        DESIRED_IMAGE.into(),
    );
    assert_eq!(
        unlimited.limits,
        table(&[("memory", "4Gi"), ("swap", "-1")])
    );
    assert!(verify_preserved_limits(&unlimited, &unlimited.resource_limits()).is_err());

    // 没有任何限制的容器：空表对空表；配置里有默认值时照旧对不上。
    let bare = snapshot(
        &inspect(bare(
            COMPUTER_ID,
            COMPUTER_NAME,
            computer_labels(),
            running(),
        )),
        ServiceType::ComputerAgentRunner,
        "u7".into(),
        DESIRED_IMAGE.into(),
    );
    assert!(bare.limits.is_empty());
    assert_eq!(
        verify_preserved_limits(&bare, &ServiceResourceLimits::default()),
        Ok(())
    );
    assert!(verify_preserved_limits(&bare, &current.resource_limits()).is_err());
}

#[tokio::test]
async fn listing_skips_containers_vanished_after_the_list_call() {
    let foreign = "f0000000000000000000000000000000000000000000000000000000000000002";
    let daemon = scripted(vec![
        list_step(json!([
            summary(COMPUTER_ID, computer_labels()),
            summary(
                foreign,
                serde_json::to_value(labels(&[(SERVICE_TYPE_LABEL, "something-else")])).unwrap()
            ),
            summary("", computer_labels()),
        ])),
        step(
            "GET",
            format!("/containers/{COMPUTER_ID}/json"),
            404,
            no_such_container(),
        ),
    ])
    .await;

    let listed = runtime(&daemon).list_agent_workloads_inner().await.unwrap();

    // 列表和 inspect 之间被删掉的容器不在这一轮；认不出身份的根本不去 inspect。
    assert!(listed.is_empty());
    daemon.assert_followed(2);
}

#[tokio::test]
async fn listing_reads_every_managed_container_in_any_inspect_order() {
    let second = bare(
        SECOND_ID,
        "computer-agent-runner-u8",
        serde_json::to_value(labels(&[
            (IDENTIFIER_LABEL, "u8"),
            (SERVICE_TYPE_LABEL, "computer-agent-runner"),
        ]))
        .unwrap(),
        json!({"Status": "exited", "Running": false}),
    );
    let daemon = dispatch(move |request| {
        if request.contains("/containers/json") {
            Some((
                200,
                json!([
                    summary(COMPUTER_ID, computer_labels()),
                    summary(SECOND_ID, computer_labels())
                ]),
            ))
        } else if request.contains(&format!("/containers/{COMPUTER_ID}/json")) {
            Some((
                200,
                bare(COMPUTER_ID, COMPUTER_NAME, computer_labels(), running()),
            ))
        } else if request.contains(&format!("/containers/{SECOND_ID}/json")) {
            Some((200, second.clone()))
        } else {
            None
        }
    })
    .await;

    let listed = runtime_at(daemon.address, multi_image_config(true))
        .list_agent_workloads_inner()
        .await
        .unwrap();

    assert_eq!(listed.len(), 2);
    assert!(
        listed
            .iter()
            .all(|workload| workload.desired_image == DESIRED_IMAGE)
    );
    let by_name = |name: &str| {
        listed
            .iter()
            .find(|workload| workload.name == name)
            .expect("listed")
    };
    assert!(by_name(COMPUTER_NAME).is_ready());
    let exited = by_name("computer-agent-runner-u8");
    assert!(
        !exited.running() && !exited.is_ready(),
        "an exited container is not ready"
    );
    assert_eq!((exited.replicas, exited.updated_replicas), (0, Some(0)));
    assert_eq!(
        daemon.requests().len(),
        3,
        "one list and one inspect per container"
    );
}

#[tokio::test]
async fn an_unreadable_container_fails_the_whole_inventory() {
    let daemon = scripted(vec![list_step(json!([summary(
        COMPUTER_ID,
        computer_labels()
    )]))])
    .await;

    let error = runtime(&daemon)
        .list_agent_workloads_inner()
        .await
        .expect_err("an inspect failure is not an empty inventory");

    // 没有剧本的请求 daemon 答 500：清单不能悄悄少一个待追平的沙箱。
    assert!(
        matches!(error, ContainerRuntimeError::DockerError(_)),
        "{error:?}"
    );
    assert!(error.to_string().contains(READER), "{error}");
    assert!(error.to_string().contains(COMPUTER_ID), "{error}");
}

#[tokio::test]
async fn a_service_disabled_in_the_configuration_fails_the_inventory() {
    let daemon = scripted(vec![
        list_step(json!([summary(COMPUTER_ID, computer_labels())])),
        step(
            "GET",
            "/containers/",
            200,
            bare(COMPUTER_ID, COMPUTER_NAME, computer_labels(), running()),
        ),
    ])
    .await;

    let error = runtime_with(&daemon, multi_image_config(false))
        .list_agent_workloads_inner()
        .await
        .expect_err("a disabled service has no desired image");

    assert!(
        matches!(error, ContainerRuntimeError::ConfigurationError(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn reading_one_container_by_name_classifies_it() {
    let daemon = scripted(vec![
        step(
            "GET",
            COMPUTER_NAME,
            200,
            bare(COMPUTER_ID, COMPUTER_NAME, computer_labels(), running()),
        ),
        step("GET", COMPUTER_NAME, 404, no_such_container()),
        step(
            "GET",
            "rcoder-app-1",
            200,
            bare(COMPUTER_ID, "rcoder-app-1", prod_labels(), running()),
        ),
        step(
            "GET",
            "database",
            200,
            bare(
                COMPUTER_ID,
                "database",
                serde_json::to_value(labels(&[("com.docker.compose.service", "mysql")])).unwrap(),
                running(),
            ),
        ),
    ])
    .await;
    let runtime = runtime(&daemon);

    let found = runtime
        .get_agent_workload_inner(COMPUTER_NAME)
        .await
        .unwrap()
        .expect("managed");
    assert_eq!(
        (found.kind, found.identifier.as_str()),
        (WorkloadKind::Container, "u7")
    );
    assert_eq!(found.desired_image, DESIRED_IMAGE);
    assert_eq!(
        runtime
            .get_agent_workload_inner(COMPUTER_NAME)
            .await
            .unwrap(),
        None
    );

    let prod = runtime
        .get_agent_workload_inner("rcoder-app-1")
        .await
        .unwrap()
        .expect("prod app");
    assert_eq!(
        (prod.service_type, prod.identifier.as_str()),
        (ServiceType::Userapp, "app-1")
    );
    // 生产实例的期望镜像取平台运行时镜像的环境变量；没配就是取不到，由调用方按 unknown 处理。
    let platform_image = std::env::var(PLATFORM_RUNTIME_IMAGE_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_default();
    assert_eq!(prod.desired_image, platform_image);
    assert!(!prod.answers_status_queries());

    // 名字读得到、但不是 rcoder 建的容器：不算受管工作负载。
    assert_eq!(
        runtime.get_agent_workload_inner("database").await.unwrap(),
        None
    );
    daemon.assert_followed(4);
}

#[tokio::test]
async fn env_drift_compares_with_what_creation_injects_now() {
    let daemon = scripted(vec![]).await;
    let runtime = runtime(&daemon);
    let params = |service_type, project_id: &str| {
        container_runtime_api::ContainerCreateParams::builder()
            .user_id("u7")
            .project_id(project_id)
            .service_type(service_type)
            .build()
    };

    // 创建会注入：服务配置里的 RUST_LOG、身份变量、DEPLOY_MODE。现有容器只差 DEPLOY_MODE。
    let drift = runtime
        .agent_env_drift_inner(
            &computer_workload(),
            &params(ServiceType::ComputerAgentRunner, "p1"),
        )
        .await
        .unwrap()
        .expect("agent containers are compared");
    assert_eq!(drift.hints(), vec!["missing DEPLOY_MODE".to_string()]);
    // 只看期望侧：镜像自带的 PATH、挂载派生的 CONTAINER_LOG_* 都不报。
    assert!(drift.changed.is_empty());

    // web 的服务配置里 RUST_LOG 是 info：报键名，不报值。身份变量换了不报——那是另一个沙箱的事。
    let drift = runtime
        .agent_env_drift_inner(
            &snapshot(
                &computer(),
                ServiceType::WebAgentRunner,
                "p1".into(),
                DESIRED_IMAGE.into(),
            ),
            &params(ServiceType::WebAgentRunner, "another-project"),
        )
        .await
        .unwrap()
        .expect("agent containers are compared");
    assert_eq!(
        drift.hints(),
        vec![
            "missing DEPLOY_MODE".to_string(),
            "RUST_LOG differs".to_string()
        ]
    );

    // 生产实例不走 agent 的构造函数。
    let prod = snapshot(
        &inspect(bare(COMPUTER_ID, "rcoder-app-1", prod_labels(), running())),
        ServiceType::Userapp,
        "app-1".into(),
        String::new(),
    );
    assert_eq!(
        runtime
            .agent_env_drift_inner(&prod, &params(ServiceType::ComputerAgentRunner, "p1"))
            .await
            .unwrap(),
        None
    );
    // 比较是纯本地计算，不访问 daemon。
    daemon.assert_no_request();
}

#[test]
fn log_mounts_follow_the_same_rule_as_the_builder_restart() {
    const LOG_SOURCE: &str = "/host/logs/container/u7-20261101";
    let mounts_of = |container_labels: Value, env: Value| {
        let response = inspect(container(
            COMPUTER_ID,
            COMPUTER_NAME,
            container_labels,
            running(),
            Value::Null,
            json!([
                {"Type": "bind", "Source": LOG_SOURCE, "Destination": "/app/container-logs", "RW": true},
                {"Type": "bind", "Source": "/host/computer-project-workspace/u7", "Destination": "/home/user", "RW": true}
            ]),
            env,
        ));
        workload_from_inspect(
            &response,
            ServiceType::ComputerAgentRunner,
            "u7".into(),
            DESIRED_IMAGE.into(),
            &BTreeSet::new(),
        )
        .mounts
        .iter()
        .map(|mount| format!("{}={}", mount.destination, mount.log_directory))
        .collect::<Vec<_>>()
    };
    let recorded = |target: &str, source: &str| {
        let mut value = computer_labels();
        value[LOG_MOUNTS_LABEL] = json!(encode_log_mounts(&[LogMountRecord {
            target: target.into(),
            source: source.into(),
        }]));
        value
    };
    let no_env = json!(["PATH=/usr/bin"]);

    // 带记录的容器：挂载点和源都对得上才是日志挂载，不需要环境变量。
    assert_eq!(
        mounts_of(recorded("/app/container-logs", LOG_SOURCE), no_env.clone()),
        vec!["/app/container-logs=true", "/home/user=false"]
    );
    // 记录之外有人动过这条 bind：它可能是数据，不当日志挂载跳过。
    assert_eq!(
        mounts_of(
            recorded("/app/container-logs", "/host/logs/container/other-1"),
            no_env.clone()
        ),
        vec!["/app/container-logs=false", "/home/user=false"]
    );
    // 升级之前建的容器没有记录：创建时写的两个环境变量要一起对上。
    assert_eq!(
        mounts_of(
            computer_labels(),
            json!([
                "CONTAINER_LOGS_DIR=/app/container-logs",
                "CONTAINER_LOG_NAME=u7-20261101"
            ])
        ),
        vec!["/app/container-logs=true", "/home/user=false"]
    );
    for env in [
        json!([
            "CONTAINER_LOGS_DIR=/app/container-logs",
            "CONTAINER_LOG_NAME=someone-else"
        ]),
        json!([
            "CONTAINER_LOGS_DIR=/app/other",
            "CONTAINER_LOG_NAME=u7-20261101"
        ]),
        no_env.clone(),
    ] {
        assert_eq!(
            mounts_of(computer_labels(), env),
            vec!["/app/container-logs=false", "/home/user=false"]
        );
    }

    // web agent 的日志挂在 /app/logs，没有那两个环境变量：只认记录。
    let web = {
        let mut value = serde_json::to_value(labels(&[
            (IDENTIFIER_LABEL, "p1"),
            (
                SERVICE_TYPE_LABEL,
                ServiceType::WebAgentRunner.container_family_key(),
            ),
        ]))
        .unwrap();
        value[LOG_MOUNTS_LABEL] = json!(encode_log_mounts(&[LogMountRecord {
            target: "/app/logs".into(),
            source: "/host/logs/page-logs/web-p1-20261101".into(),
        }]));
        value
    };
    let response = inspect(container(
        COMPUTER_ID,
        COMPUTER_NAME,
        web,
        running(),
        Value::Null,
        json!([
            {"Type": "bind", "Source": "/host/logs/page-logs/web-p1-20261101", "Destination": "/app/logs", "RW": true},
            {"Type": "bind", "Source": "/host/project_workspace/p1", "Destination": "/app/project_workspace/p1", "RW": true}
        ]),
        no_env,
    ));
    let workload = workload_from_inspect(
        &response,
        ServiceType::WebAgentRunner,
        "p1".into(),
        DESIRED_IMAGE.into(),
        &BTreeSet::new(),
    );
    assert_eq!(
        workload
            .mounts
            .iter()
            .map(|mount| (mount.destination.as_str(), mount.log_directory))
            .collect::<Vec<_>>(),
        vec![("/app/logs", true), ("/app/project_workspace/p1", false)]
    );

    // builder 的持久数据目录即使在记录里、环境变量也对得上，也永远不算日志挂载。
    let builder = {
        let mut value = serde_json::to_value(labels(&[
            (IDENTIFIER_LABEL, "app-1"),
            (
                SERVICE_TYPE_LABEL,
                ServiceType::UserappBuilder.container_family_key(),
            ),
        ]))
        .unwrap();
        value[LOG_MOUNTS_LABEL] = json!(encode_log_mounts(&[LogMountRecord {
            target: "/home/user/data".into(),
            source: "/host/userapp-workspace/dev/userapp/data/app-1".into(),
        }]));
        value
    };
    let response = inspect(container(
        COMPUTER_ID,
        COMPUTER_NAME,
        builder,
        running(),
        Value::Null,
        json!([
            {"Type": "bind", "Source": "/host/userapp-workspace/dev/userapp/data/app-1", "Destination": "/home/user/data", "RW": true}
        ]),
        json!([
            "CONTAINER_LOGS_DIR=/home/user/data",
            "CONTAINER_LOG_NAME=app-1"
        ]),
    ));
    let workload = workload_from_inspect(
        &response,
        ServiceType::UserappBuilder,
        "app-1".into(),
        DESIRED_IMAGE.into(),
        &BTreeSet::new(),
    );
    assert!(!workload.mounts[0].log_directory);
}

#[test]
fn a_fresh_log_mount_outside_the_reclaim_root_is_known_from_the_service_configuration() {
    // web agent 的 /app/logs：每次创建一个新目录，但目录不在可回收日志根里，创建时的记录是空的。
    let web_labels = {
        let mut value = serde_json::to_value(labels(&[
            (IDENTIFIER_LABEL, "p1"),
            (
                SERVICE_TYPE_LABEL,
                ServiceType::WebAgentRunner.container_family_key(),
            ),
        ]))
        .unwrap();
        value[LOG_MOUNTS_LABEL] = json!(encode_log_mounts(&[]));
        value
    };
    let response = inspect(container(
        COMPUTER_ID,
        COMPUTER_NAME,
        web_labels,
        running(),
        Value::Null,
        json!([
            {"Type": "bind", "Source": "/host/logs/page-logs/web-p1-20261101", "Destination": "/app/logs", "RW": true},
            {"Type": "bind", "Source": "/host/project_workspace/p1", "Destination": "/app/project_workspace/p1", "RW": true}
        ]),
        json!([]),
    ));
    let shown = |fresh: &BTreeSet<String>| {
        workload_from_inspect(
            &response,
            ServiceType::WebAgentRunner,
            "p1".into(),
            DESIRED_IMAGE.into(),
            fresh,
        )
        .mounts
        .iter()
        .map(|mount| format!("{}={}", mount.destination, mount.log_directory))
        .collect::<Vec<_>>()
    };
    let config = multi_image_config(true);
    assert_eq!(
        fresh_log_destinations(&config, &ServiceType::WebAgentRunner),
        BTreeSet::from(["/app/logs".to_string()])
    );
    assert_eq!(
        fresh_log_destinations(&config, &ServiceType::ComputerAgentRunner),
        BTreeSet::from(["/app/container-logs".to_string()])
    );
    assert!(
        fresh_log_destinations(&config, &ServiceType::UserappBuilder).is_empty(),
        "the builder has no per-creation log mount"
    );
    assert!(
        fresh_log_destinations(&config, &ServiceType::Userapp).is_empty(),
        "a production instance has no service configuration"
    );
    // 记录是空的、环境变量也没有：只有服务配置认得出它。
    assert_eq!(
        shown(&fresh_log_destinations(
            &config,
            &ServiceType::WebAgentRunner
        )),
        vec!["/app/logs=true", "/app/project_workspace/p1=false"]
    );
    // 配置里没有这样的挂载时不猜：空的记录就是没有日志挂载，两个都当数据比。
    assert_eq!(
        shown(&BTreeSet::new()),
        vec!["/app/logs=false", "/app/project_workspace/p1=false"]
    );

    // 容器内路径里带变量的配置挂载对不上真实挂载点，不收。
    let mut templated = config;
    let key = ServiceType::WebAgentRunner
        .container_family_key()
        .to_string();
    let service = templated.services.get_mut(&key).unwrap();
    service.mounts[0].container_path = "/app/{project_id}/logs".into();
    assert!(fresh_log_destinations(&templated, &ServiceType::WebAgentRunner).is_empty());
}
