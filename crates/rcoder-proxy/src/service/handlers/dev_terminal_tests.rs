//! F1 dev 定位反例测试（T2 必测）：fail-closed、权威地址优先、查询失败
//! 不借 ensure 绕过、类型化失败映射；以及代理数据面拨号标识按运行形态取值的守卫。
//!
//! 历史缺陷对照（修复前可暴露错误的反例）：
//! - 旧实现在 dev 依赖未注入的装配窗口以"注册表候选 + TCP 探测"放行——
//!   候选 IP 可被其他应用的 builder 复用（端口探测通过≠身份正确），
//!   造成跨应用误转发；本测试组断言未注入即 503，且地址唯一来源是
//!   权威 `locate_dev_builder`。
//! - 旧实现在宿主机形态把容器原始 IP 当注册表键交给 `dial_peer`——注册表只按容器名
//!   登记，查不到即 503（开发域六族与运行容器 ttyd/dbx 全部不可达）。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use shared_types::{
    ContainerBasicInfo, DevBuilderInstance, DevEnsureError, ProjectScope, ServiceType,
    UserappDevEnsure,
};

use super::dev_terminal::find_dev_container;

type Slot = arc_swap::ArcSwapOption<Arc<dyn UserappDevEnsure>>;

/// 生产代码里运行容器 IPv4 resolver 的槽位（双层 Arc：装配时擦成 trait 对象后再放进槽）。
type ResolverSlot = arc_swap::ArcSwapOption<Arc<dyn shared_types::AppRuntimeIpResolver>>;

fn slot_with(mock: Arc<MockEnsure>) -> Slot {
    Slot::from(Some(Arc::new(mock as Arc<dyn UserappDevEnsure>)))
}

/// 逐次出队的 mock：locate/ensure 各自的返回序列 + 调用计数。
struct MockEnsure {
    locate: Mutex<VecDeque<Result<Option<DevBuilderInstance>, DevEnsureError>>>,
    ensure: Mutex<VecDeque<Result<ContainerBasicInfo, DevEnsureError>>>,
    locate_calls: std::sync::atomic::AtomicUsize,
    ensure_calls: std::sync::atomic::AtomicUsize,
}

impl MockEnsure {
    fn new(
        locate: Vec<Result<Option<DevBuilderInstance>, DevEnsureError>>,
        ensure: Vec<Result<ContainerBasicInfo, DevEnsureError>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            locate: Mutex::new(locate.into()),
            ensure: Mutex::new(ensure.into()),
            locate_calls: std::sync::atomic::AtomicUsize::new(0),
            ensure_calls: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn locate_calls(&self) -> usize {
        self.locate_calls.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn ensure_calls(&self) -> usize {
        self.ensure_calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl UserappDevEnsure for MockEnsure {
    async fn locate_dev_builder(
        &self,
        app_id: &str,
    ) -> Result<Option<DevBuilderInstance>, DevEnsureError> {
        self.locate_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.locate
            .lock()
            .expect("locate queue lock")
            .pop_front()
            .unwrap_or_else(|| {
                Err(DevEnsureError::ObserveFailed {
                    app_id: app_id.to_string(),
                    detail: "mock exhausted".into(),
                })
            })
    }

    async fn ensure_dev_container(
        &self,
        _app_id: &str,
    ) -> Result<ContainerBasicInfo, DevEnsureError> {
        self.ensure_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.ensure
            .lock()
            .expect("ensure queue lock")
            .pop_front()
            .expect("ensure queue exhausted")
    }
}

const LOCATED_NAME: &str = "rcoder-app-builder-238-0";

fn instance(address: &str) -> Option<DevBuilderInstance> {
    Some(DevBuilderInstance {
        address: address.into(),
        container_name: LOCATED_NAME.into(),
        container_id: "pod-uid-1".into(),
    })
}

/// `find_dev_container` 返回的拨号标识按运行形态取值：宿主机形态是容器名（注册表键），
/// 其余形态是容器 IP。
fn expected_dial_host(container_name: &str, container_ip: &str) -> String {
    if cfg!(feature = "deploy-host") {
        container_name.to_owned()
    } else {
        container_ip.to_owned()
    }
}

fn ensured_info(ip: &str) -> ContainerBasicInfo {
    ContainerBasicInfo {
        container_id: "pod-uid-2".into(),
        container_name: "rcoder-app-builder-1-0".into(),
        container_ip: ip.into(),
        internal_port: 9080,
        external_port: 0,
        project_id: "1".into(),
        status: "running".into(),
        created_at: chrono::Utc::now(),
        service_url: String::new(),
        workload_uid: None,
    }
}

fn status_of(error: &pingora_core::Error) -> Option<u16> {
    match error.etype() {
        pingora_core::ErrorType::HTTPStatus(code) => Some(*code),
        _ => None,
    }
}

fn absent(app_id: &str) -> DevEnsureError {
    DevEnsureError::BuilderAbsent {
        app_id: app_id.into(),
    }
}

/// 反例（V2-01）：依赖未注入（装配窗口）必须 fail-closed——503 暂不可用，
/// 不得回退注册表候选/端口探测（旧实现在此窗口以 `None => true` 放行）。
#[tokio::test]
async fn not_injected_fails_closed_with_503() {
    let slot = Slot::from(None);
    let error = find_dev_container(&slot, "238")
        .await
        .expect_err("must fail");
    assert_eq!(status_of(&error), Some(503));
}

/// 权威存在：直接返回权威地址，不触发 ensure（无副作用）。
#[tokio::test]
async fn authoritative_address_returned_without_ensure() {
    let mock = MockEnsure::new(vec![Ok(instance("10.42.1.142"))], vec![]);
    let slot = slot_with(mock.clone());
    let host = find_dev_container(&slot, "238").await.expect("dial host");
    assert_eq!(host, expected_dial_host(LOCATED_NAME, "10.42.1.142"));
    assert_eq!(mock.ensure_calls(), 0);
}

/// 反例（RV-10）：权威地址与注册表残影/复用 IP 不一致时以权威值为准——
/// 注册表不再参与（旧实现可返回被 B 复用的 A 旧 IP）。
#[tokio::test]
async fn authoritative_address_supersedes_any_stale_candidate() {
    // 权威定位恒返回 A 的当前地址；即便"旧 IP 已被他应用占用且端口可连"，
    // 也无从进入本路径（无注册表入参）——回归守卫。
    let mock = MockEnsure::new(vec![Ok(instance("10.42.1.142"))], vec![]);
    let slot = slot_with(mock.clone());
    let host = find_dev_container(&slot, "238").await.expect("dial host");
    assert_eq!(host, expected_dial_host(LOCATED_NAME, "10.42.1.142"));
    assert_eq!(mock.locate_calls(), 1);
}

/// 权威查询失败：重试一次后诚实失败（503），绝不借 ensure 绕过保护。
#[tokio::test]
async fn observe_failure_retries_once_then_fails_without_ensure() {
    let mock = MockEnsure::new(vec![Err(observe_failed()), Err(observe_failed())], vec![]);
    let slot = slot_with(mock.clone());
    let error = find_dev_container(&slot, "238")
        .await
        .expect_err("must fail");
    assert_eq!(status_of(&error), Some(503));
    assert_eq!(mock.locate_calls(), 2, "exactly one retry");
    assert_eq!(mock.ensure_calls(), 0, "must not bypass via ensure");
}

/// 查询失败后重试成功：返回地址（瞬时观测抖动可自愈）。
#[tokio::test]
async fn observe_failure_retry_may_recover() {
    let mock = MockEnsure::new(
        vec![Err(observe_failed()), Ok(instance("10.42.1.142"))],
        vec![],
    );
    let slot = slot_with(mock);
    let host = find_dev_container(&slot, "238").await.expect("dial host");
    assert_eq!(host, expected_dial_host(LOCATED_NAME, "10.42.1.142"));
}

/// 仅 ObserveFailed 触发重试：NotReady/围栏类失败立即映射，不空转重试。
#[tokio::test]
async fn not_ready_maps_immediately_without_retry_or_ensure() {
    let not_ready = DevEnsureError::NotReady {
        app_id: "238".into(),
        detail: "pending".into(),
    };
    let mock = MockEnsure::new(vec![Err(not_ready)], vec![]);
    let slot = slot_with(mock.clone());
    let error = find_dev_container(&slot, "238")
        .await
        .expect_err("must fail");
    assert_eq!(status_of(&error), Some(503));
    assert_eq!(mock.locate_calls(), 1, "no retry for NotReady");
    assert_eq!(mock.ensure_calls(), 0);
}

/// 确认不存在 → 懒启动 ensure（使用语义）成功返回地址。
#[tokio::test]
async fn absent_falls_through_to_ensure() {
    let mock = MockEnsure::new(vec![Ok(None)], vec![Ok(ensured_info("10.42.1.180"))]);
    let slot = slot_with(mock.clone());
    let host = find_dev_container(&slot, "238").await.expect("dial host");
    assert_eq!(
        host,
        expected_dial_host("rcoder-app-builder-1-0", "10.42.1.180")
    );
    assert_eq!(mock.ensure_calls(), 1);
}

/// ensure 类型化映射：BuilderAbsent → 404 指引（真实语义不吞）。
#[tokio::test]
async fn ensure_absent_maps_to_404() {
    let mock = MockEnsure::new(vec![Ok(None)], vec![Err(absent("238"))]);
    let slot = slot_with(mock);
    let error = find_dev_container(&slot, "238")
        .await
        .expect_err("must fail");
    assert_eq!(status_of(&error), Some(404));
}

/// ensure 类型化映射：围栏（在途操作）→ 503 带原因（旧实现统一吞成 404）。
#[tokio::test]
async fn ensure_in_flight_maps_to_503() {
    let in_flight = DevEnsureError::OperationInFlight {
        app_id: "238".into(),
        detail: "operation 3086a022 (kind=RestartBuilder, state=Running)".into(),
    };
    let mock = MockEnsure::new(vec![Ok(None)], vec![Err(in_flight)]);
    let slot = slot_with(mock);
    let error = find_dev_container(&slot, "238")
        .await
        .expect_err("must fail");
    assert_eq!(status_of(&error), Some(503));
}

/// 非法 app_id → 400（不触发任何回调）。
#[tokio::test]
async fn invalid_app_id_rejected_before_callbacks() {
    let mock = MockEnsure::new(vec![], vec![]);
    let slot = slot_with(mock.clone());
    let error = find_dev_container(&slot, "../escape")
        .await
        .expect_err("must fail");
    assert_eq!(status_of(&error), Some(400));
    assert_eq!(mock.locate_calls(), 0);
    assert_eq!(mock.ensure_calls(), 0);
}

fn observe_failed() -> DevEnsureError {
    DevEnsureError::ObserveFailed {
        app_id: "238".into(),
        detail: "runtime probe timeout".into(),
    }
}

/// 宿主机形态：定位与懒启动两条路径返回的都是容器名（注册表键），原始容器 IP 不是键。
/// 回归守卫——修复前两条路径都返回容器 IP，`dial_peer` 拿它查表直接 503。
#[cfg(feature = "deploy-host")]
#[tokio::test]
async fn host_form_dials_located_and_ensured_containers_by_registry_key() {
    const ENSURED_NAME: &str = "rcoder-app-builder-238-ensured";
    let ensured = ContainerBasicInfo {
        container_name: ENSURED_NAME.into(),
        ..ensured_info("10.42.1.180")
    };
    shared_types::published::register_port(LOCATED_NAME, shared_types::WS_TERMINAL_PORT, 43210);
    shared_types::published::register_direct(
        ENSURED_NAME,
        "10.42.1.180".parse().expect("fixture address"),
    );
    let located = find_dev_container(
        &slot_with(MockEnsure::new(vec![Ok(instance("10.42.1.142"))], vec![])),
        "238",
    )
    .await
    .expect("located dial host");
    let ensured_host = find_dev_container(
        &slot_with(MockEnsure::new(vec![Ok(None)], vec![Ok(ensured)])),
        "238",
    )
    .await
    .expect("ensured dial host");

    assert_eq!(located, LOCATED_NAME);
    assert_eq!(ensured_host, ENSURED_NAME);
    // 拨号面拿到的就是注册表里的地址（Published → 发布端口；Direct → 容器 IP 原端口）
    let ttyd = super::super::upstream::dial_peer(&located, shared_types::WS_TERMINAL_PORT)
        .await
        .expect("located peer");
    assert_eq!(
        ttyd._address.as_inet(),
        Some(&"127.0.0.1:43210".parse().expect("socket address"))
    );
    let app = super::super::upstream::dial_peer(&ensured_host, shared_types::APP_ENTRY_PORT)
        .await
        .expect("ensured peer");
    assert_eq!(
        app._address.as_inet(),
        Some(&"10.42.1.180:9080".parse().expect("socket address"))
    );
    shared_types::published::unregister(LOCATED_NAME);
    shared_types::published::unregister(ENSURED_NAME);
}

struct CountingResolver(Arc<std::sync::atomic::AtomicUsize>);

#[async_trait::async_trait]
impl shared_types::AppRuntimeIpResolver for CountingResolver {
    async fn resolve_runtime_container_ip(&self, _app_id: &str) -> Option<String> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Some("203.0.113.9".into())
    }
}

struct FixedLookup(Option<String>);

impl shared_types::ContainerLookup for FixedLookup {
    fn find_by_user_id(&self, _user_id: &str, _service_type: &ServiceType) -> Option<String> {
        None
    }

    fn find_by_project_id(&self, _project_id: &str, _service_type: &ServiceType) -> Option<String> {
        None
    }

    fn find_by_pod_id(&self, _pod_id: &str, _service_type: &ServiceType) -> Option<String> {
        None
    }

    fn find_project_scope(
        &self,
        _project_id: &str,
        _service_type: &ServiceType,
    ) -> Option<ProjectScope> {
        None
    }

    fn find_app_runtime_addr(&self, app_id: &str) -> Option<String> {
        self.0.as_deref().map(|host| host.replace("{app}", app_id))
    }
}

fn runtime_addr_inputs(
    lookup_host: Option<&str>,
) -> (
    ResolverSlot,
    Option<Arc<dyn shared_types::ContainerLookup>>,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    let resolver_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let resolver = Arc::new(CountingResolver(Arc::clone(&resolver_calls)))
        as Arc<dyn shared_types::AppRuntimeIpResolver>;
    let ip_slot = ResolverSlot::from(Some(Arc::new(resolver)));
    let lookup = lookup_host.map(|host| {
        Arc::new(FixedLookup(Some(host.to_owned()))) as Arc<dyn shared_types::ContainerLookup>
    });
    (ip_slot, lookup, resolver_calls)
}

fn unnamed_instance(address: &str) -> DevBuilderInstance {
    DevBuilderInstance {
        address: address.into(),
        container_name: String::new(),
        container_id: "pod-uid-1".into(),
    }
}

/// 宿主机形态：拨号键是容器名，定位到的实例没有名字就没有可拨的键——明确 503，
/// 不退回容器 IP（IP 不是注册表键），也不借 ensure 绕过。
#[cfg(feature = "deploy-host")]
#[tokio::test]
async fn host_form_rejects_a_located_container_without_a_name() {
    let mock = MockEnsure::new(vec![Ok(Some(unnamed_instance("10.42.1.142")))], vec![]);
    let slot = slot_with(mock.clone());
    let error = find_dev_container(&slot, "238")
        .await
        .expect_err("a container without a name has no dialable key");
    assert_eq!(status_of(&error), Some(503));
    assert_eq!(mock.locate_calls(), 1);
    assert_eq!(mock.ensure_calls(), 0);
}

/// 容器形态：拨号键是容器 IP，实例有没有名字无关。
#[cfg(not(feature = "deploy-host"))]
#[tokio::test]
async fn container_form_dials_a_located_container_without_a_name_by_ip() {
    let mock = MockEnsure::new(vec![Ok(Some(unnamed_instance("10.42.1.142")))], vec![]);
    let slot = slot_with(mock.clone());
    let host = find_dev_container(&slot, "238").await.expect("dial host");
    assert_eq!(host, "10.42.1.142");
    assert_eq!(mock.ensure_calls(), 0);
}

/// 宿主机形态：运行容器的拨号标识来自确定性命名构造（注册表键），不经 IPv4
/// resolver——它返回的容器 IP 在该形态同样不是注册表键。
///
/// 只有单独开 `deploy-host` 的构建里这条用例才有区分度：`--all-features` 同时开了
/// `kubernetes`，`is_kubernetes_runtime()` 先一步短路，去掉 deploy-host 判断它照样通过。
#[cfg(feature = "deploy-host")]
#[tokio::test]
async fn host_form_never_consults_the_runtime_ipv4_resolver() {
    let (ip_slot, lookup, resolver_calls) = runtime_addr_inputs(Some("rcoder-app-{app}"));
    let host = super::dev_terminal::find_runtime_addr(&ip_slot, &lookup, "238")
        .await
        .expect("dial host");
    assert_eq!(host, "rcoder-app-238");
    assert_eq!(resolver_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// 容器形态的 Docker 模式：运行容器拨容器 IPv4（dual-stack 网络下容器名的 AAAA 会被
/// pingora 选中，而 app-runtime 的 ttyd 只监听 IPv4）。
#[cfg(not(feature = "deploy-host"))]
#[tokio::test]
async fn docker_form_dials_the_runtime_container_ipv4() {
    let (ip_slot, lookup, resolver_calls) = runtime_addr_inputs(Some("rcoder-app-{app}"));
    let host = super::dev_terminal::find_runtime_addr(&ip_slot, &lookup, "238")
        .await
        .expect("dial host");
    assert_eq!(host, "203.0.113.9");
    assert_eq!(resolver_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// pingora 的阶段序是「先选上游、后改写请求」：开发域 IME / 音频两条路由必须在上游选择
/// 阶段自己定位容器。历史实现在那一阶段去读请求改写阶段才写入的 `ctx.upstream_host`，
/// 任何运行形态下都是 502。按真实时序串联两阶段（回归即红）。
#[tokio::test]
async fn dev_ime_and_audio_locate_the_container_in_the_upstream_phase() {
    use crate::route_type::RouteType;
    use crate::router::create_router;
    use crate::service::types::{ProxyMetrics, TrackingCtx};

    const IP: &str = "10.42.1.142";
    // (路径, 容器端口, deploy-host Published 下发布的宿主机端口, 改写后交给上游的路径)
    let cases = [
        (
            "/api/v1/userapp/proxy/ime/dev/u1/238/",
            shared_types::IME_PORT,
            43291u16,
            "/",
        ),
        (
            "/api/v1/userapp/proxy/audio/dev/u1/238/ws",
            6089u16,
            43289u16,
            "/ws",
        ),
        (
            "/api/v1/userapp/proxy/audio/dev/u1/238/chime.ogg",
            6090u16,
            43290u16,
            "/chime.ogg",
        ),
    ];
    #[cfg(feature = "deploy-host")]
    for (_path, port, host_port, _target) in cases {
        shared_types::published::register_port(LOCATED_NAME, port, host_port);
    }

    let router = create_router().expect("router");
    let metrics = Arc::new(ProxyMetrics::default());
    let lookup: Option<Arc<dyn shared_types::ContainerLookup>> = None;
    let dial_host = expected_dial_host(LOCATED_NAME, IP);
    for (uri, port, host_port, target) in cases {
        let slot = slot_with(MockEnsure::new(vec![Ok(instance(IP))], vec![]));
        let deps = super::dev_terminal::DevProxyDeps {
            metrics: &metrics,
            container_lookup: &lookup,
            dev_ensure: &slot,
        };
        // 阶段一：上游选择（此刻请求还没有被改写）
        let matched = router
            .at(crate::service::utils::normalize_path(uri))
            .expect("route match");
        let mut ctx = TrackingCtx::new();
        let peer = match matched.value {
            RouteType::DevImeProxy => {
                super::dev_terminal::handle_dev_ime_upstream(&mut ctx, matched.params, &deps).await
            }
            RouteType::DevAudioProxy => {
                super::dev_terminal::handle_dev_audio_upstream(&mut ctx, matched.params, &deps)
                    .await
            }
            _ => panic!("{uri}: unexpected route {:?}", matched.value),
        }
        .expect("the upstream phase locates the container before the request is rewritten");
        let expected = if cfg!(feature = "deploy-host") {
            format!("127.0.0.1:{host_port}")
        } else {
            format!("{IP}:{port}")
        };
        assert_eq!(
            peer._address.as_inet(),
            Some(&expected.parse().expect("socket address")),
            "{uri}"
        );
        assert_eq!(
            ctx.vnc_target_ip.as_deref(),
            Some(dial_host.as_str()),
            "{uri}"
        );

        // 阶段二：请求改写（沿用上游选择阶段定位到的容器）
        let original: http::Uri = uri.parse().expect("uri");
        let mut header =
            pingora_http::RequestHeader::build(&http::Method::GET, uri.as_bytes(), None)
                .expect("header");
        let matched = router
            .at(crate::service::utils::normalize_path(uri))
            .expect("route match");
        match matched.value {
            RouteType::DevImeProxy => {
                super::dev_terminal::handle_dev_ime_request(
                    &mut header,
                    &original,
                    matched.params,
                    &ctx,
                )
                .await
            }
            RouteType::DevAudioProxy => {
                super::dev_terminal::handle_dev_audio_request(
                    &mut header,
                    &original,
                    matched.params,
                    &ctx,
                )
                .await
            }
            _ => panic!("{uri}: unexpected route {:?}", matched.value),
        }
        .expect("request phase");
        assert_eq!(
            header
                .headers
                .get("Host")
                .and_then(|value| value.to_str().ok()),
            Some(dial_host.as_str()),
            "{uri}: Host carries the dial identity"
        );
        assert_eq!(header.uri.path(), target, "{uri}: rewritten path");
    }
    #[cfg(feature = "deploy-host")]
    shared_types::published::unregister(LOCATED_NAME);
}
