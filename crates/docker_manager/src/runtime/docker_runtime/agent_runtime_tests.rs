//! Real local Bollard HTTP regression; no Docker daemon or AI response fixture.
use super::*;
use crate::{ContainerQueryResult, ContainerStatus, DockerContainerInfo, DockerManagerConfig};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const APP: &str = "lazy-test";
const OLD_ID: &str = "old-builder-id";

struct Fixture {
    runtime: DockerRuntime,
    manager: Arc<DockerManager>,
    requests: Arc<Mutex<Vec<String>>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn fixture(service_type: ServiceType, replies: Vec<(u16, Value)>) -> Fixture {
    fixture_with_hook(service_type, replies, None).await
}

/// 变体：可在指定应答序号（0 起）返回后执行一次回调，用于构造"探测期间
/// 世界发生变化"的交错用例。
async fn fixture_with_hook(
    service_type: ServiceType,
    replies: Vec<(u16, Value)>,
    after_reply: Option<Box<dyn FnMut(usize) + Send + 'static>>,
) -> Fixture {
    let (address, requests, server) = daemon(replies, after_reply).await;
    let manager = manager_at(address).await;
    let name =
        crate::utils::DockerUtils::generate_container_name(service_type.container_prefix(), APP)
            .unwrap();
    let mut old =
        DockerContainerInfo::new(OLD_ID.into(), name.clone(), APP.into(), "old-image".into());
    old.service_type = Some(service_type.family_representative());
    old.status = ContainerStatus::Running;
    manager.containers.insert(APP.into(), old).await;
    let cached = Arc::new(ContainerQueryResult::new(
        OLD_ID.into(),
        name.clone(),
        ContainerStatus::Running,
        true,
        "192.0.2.10".into(),
        chrono::Utc::now(),
    ));
    manager
        .api_cache
        .insert_status(name, Some(cached.clone()))
        .await;
    manager
        .api_cache
        .insert_status(OLD_ID.into(), Some(cached))
        .await;
    manager
        .api_cache
        .insert_network(
            OLD_ID.into(),
            Some(Arc::new(HashMap::from([(
                "test".into(),
                "192.0.2.10".into(),
            )]))),
        )
        .await;
    Fixture {
        runtime: DockerRuntime::new(manager.clone()),
        manager,
        requests,
        server,
    }
}

/// 只读的假 daemon：按顺序应答，记下每个请求行
async fn daemon(
    replies: Vec<(u16, Value)>,
    mut after_reply: Option<Box<dyn FnMut(usize) + Send + 'static>>,
) -> (
    std::net::SocketAddr,
    Arc<Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let server = tokio::spawn(async move {
        for (index, (status, response)) in replies.into_iter().enumerate() {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            let request = String::from_utf8(request).unwrap();
            let request = request.lines().next().unwrap().to_owned();
            assert!(
                request.starts_with("GET "),
                "read-only discovery: {request}"
            );
            recorded.lock().unwrap().push(request);
            let body = response.to_string();
            stream.write_all(format!("HTTP/1.1 {status} Response\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
            if let Some(hook) = after_reply.as_mut() {
                hook(index);
            }
        }
    });
    (address, requests, server)
}

/// 连到假 daemon 的管理器，内存注册表和缓存都是空的：rcoder 刚重启时的样子
async fn manager_at(address: std::net::SocketAddr) -> Arc<DockerManager> {
    let (actor, containers) = crate::container_state_actor::ContainerStateActor::new();
    tokio::spawn(actor.run());
    Arc::new(DockerManager {
        docker: bollard::Docker::connect_with_http(
            &format!("http://{address}"),
            5,
            bollard::API_DEFAULT_VERSION,
        )
        .unwrap(),
        config: DockerManagerConfig::default(),
        containers,
        main_network_name: Arc::new(tokio::sync::RwLock::new("test".into())),
        api_cache: Arc::new(crate::api_cache::DockerApiCache::new(600, 600, 100)),
    })
}

fn context() -> shared_types::UserAppExecutionContext {
    shared_types::UserAppExecutionContext {
        app_id: APP.into(),
        lifecycle_id: "current-life".into(),
        operation_id: "read-only-verification".into(),
        executor_id: "reader".into(),
        request_fingerprint: "a".repeat(64),
    }
}

fn inspect(id: &str, status: &str) -> Value {
    let mut labels = context().resource_metadata();
    labels.insert("identifier".into(), APP.into());
    labels.insert(
        "service-type".into(),
        ServiceType::UserappBuilder.to_string(),
    );
    json!({
        "Id": id, "Name": format!("/rcoder-app-builder-{APP}"),
        "Created": "2026-01-01T00:00:00Z", "Config": {"Labels": labels},
        "State": {"Status": status, "Running": status == "running"},
        "NetworkSettings": {"Networks": {"test": {"IPAddress": "192.0.2.20"}}}
    })
}

#[tokio::test]
async fn userapp_builder_find_ignores_long_lived_running_caches_when_docker_returns_404() {
    let f = fixture(
        ServiceType::UserappBuilder,
        vec![(404, json!({"message":"not found"}))],
    )
    .await;
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        f.runtime.find_container(APP, &ServiceType::UserappBuilder),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        result.is_none(),
        "real absence must win over both 600-second Running caches: {result:?}"
    );
    let requests = f.requests.lock().unwrap().clone();
    assert_eq!(
        requests.len(),
        1,
        "exactly one actual Docker HTTP observation"
    );
    assert!(requests[0].contains(&format!("/containers/rcoder-app-builder-{APP}/json")));
    // Observing absence does not authorize deleting another registration or a volume.
    assert_eq!(
        f.manager.containers.get(APP).await.unwrap().container_id,
        OLD_ID
    );
}

#[tokio::test]
async fn userapp_builder_find_keeps_real_http_errors_instead_of_cached_running_or_stopped() {
    for status in [403, 500] {
        let f = fixture(
            ServiceType::UserappBuilder,
            vec![(status, json!({"message":"observation failed"}))],
        )
        .await;
        let result = f
            .runtime
            .find_container(APP, &ServiceType::UserappBuilder)
            .await;
        assert!(
            result.is_err(),
            "HTTP{status} must propagate, not become cached Running/Stopped: {result:?}"
        );
        assert_eq!(f.requests.lock().unwrap().len(), 1);
        assert_eq!(
            f.manager.containers.get(APP).await.unwrap().container_id,
            OLD_ID
        );
    }
}

#[tokio::test]
async fn userapp_builder_find_observes_actual_retained_exit_without_waking_it() {
    let f = fixture(
        ServiceType::UserappBuilder,
        vec![(200, inspect(OLD_ID, "exited"))],
    )
    .await;
    let observed = f
        .runtime
        .find_container(APP, &ServiceType::UserappBuilder)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed.container_id, OLD_ID);
    assert_ne!(observed.status, ContainerRuntimeStatus::Running);
    assert_eq!(
        f.requests.lock().unwrap().len(),
        1,
        "no start, stop, or delete on discovery"
    );
}

#[tokio::test]
async fn builder_compute_absence_requires_two_404s_and_empty_label_list_despite_caches() {
    let f = fixture(
        ServiceType::UserappBuilder,
        vec![
            (404, json!({"message": "not found"})),
            (200, json!([])),
            (404, json!({"message": "not found"})),
        ],
    )
    .await;
    assert!(f.runtime.builder_compute_absent(&context()).await.unwrap());
    let requests = f.requests.lock().unwrap().clone();
    assert_eq!(
        requests.len(),
        3,
        "absence requires both direct inspections and the complete label-filtered list"
    );
    assert!(requests[0].contains(&format!("/containers/rcoder-app-builder-{APP}/json")));
    assert_builder_presence_list_query(&requests[1]);
    assert!(requests[2].contains(&format!("/containers/rcoder-app-builder-{APP}/json")));
    assert_eq!(
        f.manager.containers.get(APP).await.unwrap().container_id,
        OLD_ID
    );
}

fn assert_builder_presence_list_query(request: &str) {
    let target = request.split_whitespace().nth(1).unwrap();
    let url = reqwest::Url::parse(&format!("http://docker{target}")).unwrap();
    assert!(url.path().ends_with("/containers/json"));
    let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(query.get("all").map(String::as_str), Some("true"));
    let filters: HashMap<String, Vec<String>> =
        serde_json::from_str(query.get("filters").unwrap()).unwrap();
    let labels = filters.get("label").unwrap();
    assert_eq!(labels.len(), 2);
    assert!(labels.contains(&format!(
        "service-type={}",
        ServiceType::UserappBuilder.container_family_key()
    )));
    assert!(labels.contains(&format!("identifier={APP}")));
}

#[tokio::test]
async fn builder_compute_absence_retains_renamed_same_app_containers_in_every_state() {
    for state in [
        "running",
        "exited",
        "paused",
        "restarting",
        "dead",
        "removing",
    ] {
        let f = fixture(
            ServiceType::UserappBuilder,
            vec![
                (404, json!({"message": "not found"})),
                (
                    200,
                    json!([{
                        "Id": OLD_ID,
                        "Names": [format!("/retained-renamed-{APP}")],
                        "State": state,
                        "Labels": {
                            "service-type": ServiceType::UserappBuilder.container_family_key(),
                            "identifier": APP
                        }
                    }]),
                ),
            ],
        )
        .await;
        assert!(
            !f.runtime.builder_compute_absent(&context()).await.unwrap(),
            "{state}: a renamed physical builder is not absent"
        );
        let requests = f.requests.lock().unwrap().clone();
        assert_eq!(
            requests.len(),
            2,
            "a residual must prevent absence immediately"
        );
        assert_builder_presence_list_query(&requests[1]);
    }
}

#[tokio::test]
async fn builder_compute_absence_propagates_label_list_errors() {
    for status in [403, 500] {
        let f = fixture(
            ServiceType::UserappBuilder,
            vec![
                (404, json!({"message": "not found"})),
                (status, json!({"message": "list failed"})),
            ],
        )
        .await;
        let result = f.runtime.builder_compute_absent(&context()).await;
        assert!(matches!(result, Err(ContainerRuntimeError::DockerError(_))));
        let requests = f.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        assert_builder_presence_list_query(&requests[1]);
    }
}

#[tokio::test]
async fn builder_compute_absence_rechecks_canonical_name_after_empty_list() {
    let f = fixture(
        ServiceType::UserappBuilder,
        vec![
            (404, json!({"message": "not found"})),
            (200, json!([])),
            (200, inspect(&"b".repeat(64), "running")),
        ],
    )
    .await;
    assert!(!f.runtime.builder_compute_absent(&context()).await.unwrap());
    let requests = f.requests.lock().unwrap().clone();
    assert_eq!(
        requests.len(),
        3,
        "no new CID IP lookup or compute mutation"
    );
    assert_builder_presence_list_query(&requests[1]);
    assert!(requests[2].contains(&format!("/containers/rcoder-app-builder-{APP}/json")));
}

#[tokio::test]
async fn builder_compute_absence_propagates_canonical_recheck_error() {
    let f = fixture(
        ServiceType::UserappBuilder,
        vec![
            (404, json!({"message": "not found"})),
            (200, json!([])),
            (500, json!({"message": "recheck failed"})),
        ],
    )
    .await;
    let result = f.runtime.builder_compute_absent(&context()).await;
    assert!(matches!(result, Err(ContainerRuntimeError::DockerError(_))));
    assert_eq!(f.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn builder_compute_absence_keeps_every_existing_object_without_network_lookup() {
    let mut cases: Vec<_> = [
        "created",
        "running",
        "paused",
        "restarting",
        "exited",
        "removing",
        "dead",
    ]
    .into_iter()
    .map(|status| (status, inspect(OLD_ID, status)))
    .collect();
    let mut dead_flag = inspect(OLD_ID, "exited");
    dead_flag["State"]["Dead"] = true.into();
    cases.push(("dead-flag", dead_flag));
    // Existence is conservative: missing ownership or network metadata does not
    // turn a present object into evidence that compute is physically absent.
    cases.push(("missing-metadata", json!({})));
    for (case, response) in cases {
        let f = fixture(ServiceType::UserappBuilder, vec![(200, response)]).await;
        assert!(
            !f.runtime.builder_compute_absent(&context()).await.unwrap(),
            "{case}: an existing object must retain the recovery fence"
        );
        let requests = f.requests.lock().unwrap().clone();
        assert_eq!(
            requests.len(),
            1,
            "{case}: no IP enrichment or control writes"
        );
        assert!(requests[0].starts_with("GET "));
        assert!(requests[0].contains(&format!("/containers/rcoder-app-builder-{APP}/json")));
    }
}

#[tokio::test]
async fn builder_compute_absence_preserves_real_http_observation_errors() {
    for status in [403, 500] {
        let f = fixture(
            ServiceType::UserappBuilder,
            vec![(status, json!({"message": "observation failed"}))],
        )
        .await;
        let result = f.runtime.builder_compute_absent(&context()).await;
        assert!(
            matches!(result, Err(ContainerRuntimeError::DockerError(_))),
            "HTTP{status} must not become absence or cached presence: {result:?}"
        );
        assert_eq!(f.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn builder_compute_absence_rejects_invalid_context_before_http() {
    let f = fixture(ServiceType::UserappBuilder, vec![]).await;
    let mut invalid = context();
    invalid.operation_id.clear();
    let result = f.runtime.builder_compute_absent(&invalid).await;
    assert!(matches!(
        result,
        Err(ContainerRuntimeError::ConfigurationError(_))
    ));
    assert!(f.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn userapp_builder_find_returns_current_physical_instance_not_actor_cached_id() {
    let current = inspect("current-builder-id", "running");
    let f = fixture(
        ServiceType::UserappBuilder,
        vec![(200, current.clone()), (200, current)],
    )
    .await;
    let observed = f
        .runtime
        .find_container(APP, &ServiceType::UserappBuilder)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed.container_id, "current-builder-id");
    assert_eq!(observed.container_ip, "192.0.2.20");
    let requests = f.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].contains(&format!("/containers/rcoder-app-builder-{APP}/json")));
    assert!(requests[1].contains("/containers/current-builder-id/json"));
    assert_eq!(
        f.manager.containers.get(APP).await.unwrap().container_id,
        OLD_ID
    );
}

#[tokio::test]
async fn same_name_fresh_observation_does_not_authorize_foreign_builder_capture() {
    for case in ["family", "identifier", "lifecycle", "missing-labels"] {
        let mut current = inspect("foreign-builder-id", "running");
        match case {
            "family" => {
                current["Config"]["Labels"]["service-type"] = "computer-agent-runner".into()
            }
            "identifier" => current["Config"]["Labels"]["identifier"] = "different-app".into(),
            "lifecycle" => {
                current["Config"]["Labels"]["rcoder.io/lifecycle-id"] = "different-life".into()
            }
            "missing-labels" => current["Config"]["Labels"] = Value::Null,
            _ => unreachable!(),
        }
        let f = fixture(
            ServiceType::UserappBuilder,
            vec![
                (200, current.clone()),
                (200, current.clone()),
                (200, current),
            ],
        )
        .await;
        // find is only observation; the unchanged bound-capture gate authorizes control.
        assert_eq!(
            f.runtime
                .find_container(APP, &ServiceType::UserappBuilder)
                .await
                .unwrap()
                .unwrap()
                .container_id,
            "foreign-builder-id"
        );
        let capture = f
            .runtime
            .capture_bound_builder_control(&context(), None)
            .await;
        assert!(
            matches!(capture, Err(ContainerRuntimeError::Conflict(_))),
            "{case}: same name must not grant adoption/control: {capture:?}"
        );
        let requests = f.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 3);
        assert!(requests.iter().all(|request| request.starts_with("GET ")));
    }
}

#[tokio::test]
async fn other_agent_families_keep_the_existing_cached_find_path() {
    let f = fixture(ServiceType::ComputerAgentRunner, vec![]).await;
    let observed = f
        .runtime
        .find_container(APP, &ServiceType::ComputerAgentRunner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed.container_id, OLD_ID);
    assert_eq!(observed.container_ip, "192.0.2.10");
    assert!(f.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn computer_observation_uses_authoritative_inspect_and_keeps_paused_terminal() {
    let paused = inspect(OLD_ID, "paused");
    let f = fixture(
        ServiceType::ComputerAgentRunner,
        vec![(200, paused.clone()), (200, paused)],
    )
    .await;
    let observed = f
        .runtime
        .observe_computer_workload(APP, &ServiceType::ComputerAgentRunner)
        .await
        .unwrap();
    assert!(matches!(
        observed,
        container_runtime_api::AgentWorkloadObservation::Terminal(info)
            if info.container_id == OLD_ID
    ));
    let requests = f.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests.iter().all(|request| request.starts_with("GET ")));
}

#[tokio::test]
async fn computer_observation_uses_this_inspects_network_not_the_network_cache() {
    let mut running = inspect(OLD_ID, "running");
    running["NetworkSettings"]["Networks"]["test"]["IPAddress"] = json!("192.0.2.55");
    let f = fixture(ServiceType::ComputerAgentRunner, vec![(200, running)]).await;
    let observed = f
        .runtime
        .observe_computer_workload(APP, &ServiceType::ComputerAgentRunner)
        .await
        .unwrap();
    assert!(matches!(
        observed,
        container_runtime_api::AgentWorkloadObservation::Running(info)
            if info.container_ip == "192.0.2.55"
    ));
    assert_eq!(f.requests.lock().unwrap().len(), 1);
}

/// rcoder 重启之后内存注册表是空的，web agent 容器还在。只查注册表的话，升级之后它对任务
/// 状态查询、停止和取消都是"没有登记"。注册表里没有时按名字问 Docker。
#[tokio::test]
async fn web_agent_is_found_by_name_once_the_registry_no_longer_knows_it() {
    let name = crate::utils::DockerUtils::generate_container_name(
        ServiceType::WebAgentRunner.container_prefix(),
        APP,
    )
    .unwrap();
    let running = json!({
        "Id": "web-physical-id",
        "Name": format!("/{name}"),
        "Created": "2026-01-01T00:00:00Z",
        "State": {"Status": "running", "Running": true},
        "NetworkSettings": {"Networks": {"test": {"IPAddress": "192.0.2.30"}}}
    });
    // 先按名字读一次，再按物理 ID 读网络信息
    let (address, requests, server) =
        daemon(vec![(200, running.clone()), (200, running)], None).await;
    let manager = manager_at(address).await;
    let runtime = DockerRuntime::new(manager.clone());
    // deploy-host 形态下地址经发布端口注册表解析：容器建出来时登记的是直拨到它的 IP。
    #[cfg(feature = "deploy-host")]
    shared_types::published::register_direct(&name, "192.0.2.30".parse().unwrap());

    let info = runtime
        .get_container_info_by_identifier(APP, &ServiceType::WebAgentRunner)
        .await
        .unwrap()
        .expect("the container outlived the registry");

    assert_eq!(info.container_id, "web-physical-id");
    assert_eq!(info.container_ip, "192.0.2.30");
    assert_eq!(info.project_id, APP);
    assert_eq!(info.internal_port, shared_types::HTTP_DEFAULT_PORT);
    assert!(info.service_url.ends_with(":8086"), "{}", info.service_url);
    let recorded = requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2, "{recorded:?}");
    assert!(recorded[0].contains(&format!("/containers/{name}/json")));
    assert!(recorded.iter().all(|request| request.starts_with("GET ")));
    assert!(
        manager.containers.get(APP).await.is_none(),
        "looking the container up does not register it"
    );
    drop(runtime);
    drop(manager);
    server.abort();
}

/// 注册表里还有它的时候照旧走注册表，不发请求。
#[tokio::test]
async fn web_agent_still_comes_from_the_registry_while_it_is_registered() {
    let f = fixture(ServiceType::WebAgentRunner, vec![]).await;
    #[cfg(feature = "deploy-host")]
    shared_types::published::register_direct(
        &f.manager.containers.get(APP).await.unwrap().container_name,
        "192.0.2.10".parse().unwrap(),
    );
    let info = f
        .runtime
        .get_container_info_by_identifier(APP, &ServiceType::WebAgentRunner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info.container_id, OLD_ID);
    assert_eq!(info.container_ip, "192.0.2.10");
    assert!(info.service_url.ends_with(":8086"), "{}", info.service_url);
    assert!(f.requests.lock().unwrap().is_empty());
}

#[test]
fn docker_diagnostic_evidence_uses_actual_cid_and_library_time() {
    let mut inspect: bollard::models::ContainerInspectResponse = serde_json::from_value(json!({
        "Id":"actual-cid", "State":{"Running":false,"FinishedAt":"2026-10-22T14:00:00.123456789Z"}
    }))
    .unwrap();
    let e = docker_diagnostic_evidence(&inspect).unwrap();
    assert_eq!(e.physical_id, "actual-cid");
    assert!(e.current_termination);
    assert_eq!(
        e.termination_finished_at.unwrap().timestamp_subsec_nanos(),
        123456789
    );
    inspect.state.as_mut().unwrap().finished_at = Some("not-a-time".into());
    assert!(
        docker_diagnostic_evidence(&inspect)
            .unwrap()
            .termination_finished_at
            .is_none()
    );
    inspect.id = None;
    assert!(docker_diagnostic_evidence(&inspect).is_none());
}

/// 隔离环境（租约标记根）后跑真实的 verify_absent_builder_recovery 断言。
/// 子进程保持环境变量不污染并发测试。
#[cfg(unix)]
fn run_in_lease_root_child(test_name: &str) {
    if std::env::var_os("RCODER_RECEIPT_ROOT_TEST_CHILD").is_none() {
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("runtime::docker_runtime::agent_runtime::tests::{test_name}"),
                "--nocapture",
            ])
            .env("RCODER_RECEIPT_ROOT_TEST_CHILD", "1")
            .env("RCODER_OPERATION_RECEIPT_ROOT", root.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        // 防止测试名漂移导致子进程 0 匹配、断言空跑。
        assert!(
            stdout.contains("1 passed"),
            "child test filter matched nothing:\n{stdout}\n{stderr}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn verify_absent_builder_recovery_accepts_absent_compute_and_authority() {
    if std::env::var_os("RCODER_RECEIPT_ROOT_TEST_CHILD").is_none() {
        run_in_lease_root_child(
            "verify_absent_builder_recovery_accepts_absent_compute_and_authority",
        );
        return;
    }
    // inspect 404 → list 空 → recheck 404：计算确实缺席且无残留标记。
    let f = fixture(
        ServiceType::UserappBuilder,
        vec![
            (404, json!({"message":"not found"})),
            (200, json!([])),
            (404, json!({"message":"not found"})),
        ],
    )
    .await;
    assert!(
        f.runtime
            .verify_absent_builder_recovery(&context())
            .await
            .unwrap(),
        "缺席计算 + 无原生授权必须发布缺席"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn verify_absent_builder_recovery_rejects_present_compute() {
    if std::env::var_os("RCODER_RECEIPT_ROOT_TEST_CHILD").is_none() {
        run_in_lease_root_child("verify_absent_builder_recovery_rejects_present_compute");
        return;
    }
    let f = fixture(
        ServiceType::UserappBuilder,
        vec![(200, inspect(OLD_ID, "running"))],
    )
    .await;
    assert!(
        !f.runtime
            .verify_absent_builder_recovery(&context())
            .await
            .unwrap(),
        "builder 容器在时必须保持围栏"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn verify_absent_builder_recovery_rejects_live_authority() {
    if std::env::var_os("RCODER_RECEIPT_ROOT_TEST_CHILD").is_none() {
        run_in_lease_root_child("verify_absent_builder_recovery_rejects_live_authority");
        return;
    }
    // 无 Docker 应答需求：活持有者的判断在原生锁探针处就返回 false。
    let f = fixture(ServiceType::UserappBuilder, vec![]).await;
    let lease = f
        .runtime
        .acquire_application_file_lease(&context().app_id, &ServiceType::UserappBuilder)
        .await
        .expect("hold builder family lease");
    assert!(
        !f.runtime
            .verify_absent_builder_recovery(&context())
            .await
            .unwrap(),
        "活持有者的原生锁在时必须保持围栏"
    );
    drop(lease);
}

/// Codex 复审点：探针读之间世界会变。第一次授权探测 Absent、计算也缺席，
/// 但在第二次授权探测之前另一个身份拿到了 flock 标记——第二次检查必须
/// 把这个窗口关掉（删掉第二次检查本用例会挂）。
#[cfg(unix)]
#[tokio::test]
async fn verify_absent_builder_recovery_closes_flock_window_between_probes() {
    if std::env::var_os("RCODER_RECEIPT_ROOT_TEST_CHILD").is_none() {
        run_in_lease_root_child(
            "verify_absent_builder_recovery_closes_flock_window_between_probes",
        );
        return;
    }
    let held: Arc<Mutex<Option<std::fs::File>>> = Arc::new(Mutex::new(None));
    let hook_state = held.clone();
    let f = fixture_with_hook(
        ServiceType::UserappBuilder,
        vec![
            (404, json!({"message":"not found"})),
            (200, json!([])),
            (404, json!({"message":"not found"})),
        ],
        Some(Box::new(move |served: usize| {
            if served != 2 {
                return;
            }
            // 第二次授权探测之前：另一个身份拿到 builder 族的 flock 标记。
            let root = std::path::PathBuf::from(
                std::env::var_os("RCODER_OPERATION_RECEIPT_ROOT").expect("child lease root"),
            );
            let dir = root.join(".app-operation-locks");
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!("builder-{APP}.lock"));
            let file = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&path)
                .unwrap();
            file.try_lock().expect("hook acquires the free flock");
            *hook_state.lock().unwrap() = Some(file);
        })),
    )
    .await;
    assert!(
        !f.runtime
            .verify_absent_builder_recovery(&context())
            .await
            .unwrap(),
        "探测窗口内出现的活持有者必须让缺席判定失败"
    );
}
