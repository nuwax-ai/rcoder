//! `restart_all` 的用例：受控运行时给出工作负载清单，受控 Restarter 记下重启请求。
//! 夹具（`test_support::Fixture`）需要 `userapp-turso` 特性。
#![cfg(feature = "userapp-turso")]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
    routing::post,
};
use container_runtime_api::{
    AgentContainerRuntime, ContainerCreateParams, ContainerRuntimeError, ContainerRuntimeResult,
    DeploymentStatus, ManagedWorkload, RuntimeContainerInfo, UserAppDeploymentRuntime,
    WorkspaceRuntime,
};
use shared_types::{AppError, ContainerBasicInfo, HttpResult, ServiceResourceLimits, ServiceType};
use tower::ServiceExt;

use super::super::types::{PodContainerInfo, RestartPodRequest, RestartPodResponse};
use super::execute::AgentRestart;
use super::plan::Options;
use super::review::Stale;
use super::{
    RestartAllPodsItem, RestartAllPodsRequest, RestartAllPodsResponse, execute, pod_restart_all,
};
use crate::app_state::AppState;

mod real_path;
mod real_path_tests;
mod review_path_tests;

const USER: &str = "7";
const OTHER_USER: &str = "8";
const APP: &str = "app-9";
const OLD_IMAGE: &str = "registry/runner:0.1.490";
const NEW_IMAGE: &str = "registry/runner:0.1.495";

/// 假 Restarter 重启后对清单做的事。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Effect {
    Aligned,
    LimitsChanged,
    Removed,
    StillDrifted,
}

/// 清单交出之后对它做的一次性改动。
type InventoryChange = Box<dyn FnOnce(&mut Vec<ManagedWorkload>) + Send>;

struct InventoryRuntime {
    workloads: Mutex<Vec<ManagedWorkload>>,
    limits_verifiable: AtomicBool,
    /// 列举次数：用来断言某个请求有没有碰过清单。
    listings: AtomicUsize,
    /// 假 Restarter 改过清单的次数。
    restarts: AtomicUsize,
    listing_fails: AtomicBool,
    /// 重启之后的回读失败（第一次列举照常）。
    reread_fails: AtomicBool,
    /// 第 `fail_listings_after` 次之后（不含）的列举都失败；`usize::MAX` = 都不失败。
    fail_listings_after: AtomicUsize,
    /// 下一次列举返回之后对清单做的事：模拟清单读走之后别的操作动了工作负载。
    after_next_listing: Mutex<Option<InventoryChange>>,
}

impl InventoryRuntime {
    fn new(workloads: Vec<ManagedWorkload>) -> Arc<Self> {
        Arc::new(Self {
            workloads: Mutex::new(workloads),
            limits_verifiable: AtomicBool::new(true),
            listings: AtomicUsize::new(0),
            restarts: AtomicUsize::new(0),
            listing_fails: AtomicBool::new(false),
            reread_fails: AtomicBool::new(false),
            fail_listings_after: AtomicUsize::new(usize::MAX),
            after_next_listing: Mutex::new(None),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<ManagedWorkload>> {
        self.workloads.lock().unwrap()
    }

    fn listings(&self) -> usize {
        self.listings.load(Ordering::SeqCst)
    }

    /// 下一次列举交出的是改之前的清单，之后的列举看到的是改之后的。
    fn change_after_next_listing(
        &self,
        change: impl FnOnce(&mut Vec<ManagedWorkload>) + Send + 'static,
    ) {
        *self.after_next_listing.lock().unwrap() = Some(Box::new(change));
    }

    fn change_workload_after_next_listing(
        &self,
        identifier: &str,
        change: impl FnOnce(&mut ManagedWorkload) + Send + 'static,
    ) {
        let identifier = identifier.to_string();
        self.change_after_next_listing(move |workloads| {
            let workload = workloads
                .iter_mut()
                .find(|workload| workload.identifier == identifier)
                .expect("the workload is in the inventory");
            change(workload);
        });
    }

    fn remove_after_next_listing(&self, identifier: &str) {
        let identifier = identifier.to_string();
        self.change_after_next_listing(move |workloads| {
            workloads.retain(|workload| workload.identifier != identifier);
        });
    }

    fn fail_listings_after(&self, successful_listings: usize) {
        self.fail_listings_after
            .store(successful_listings, Ordering::SeqCst);
    }

    fn list(&self) -> ContainerRuntimeResult<Vec<ManagedWorkload>> {
        let listing = self.listings.fetch_add(1, Ordering::SeqCst) + 1;
        let failed = self.listing_fails.load(Ordering::SeqCst)
            || (self.reread_fails.load(Ordering::SeqCst)
                && self.restarts.load(Ordering::SeqCst) > 0)
            || listing > self.fail_listings_after.load(Ordering::SeqCst);
        if failed {
            return Err(ContainerRuntimeError::ConnectionError(
                "controlled listing failure".into(),
            ));
        }
        let snapshot = self.lock().clone();
        let change = self.after_next_listing.lock().unwrap().take();
        if let Some(change) = change {
            change(&mut self.lock());
        }
        Ok(snapshot)
    }

    fn verify(&self, _resolved: &ServiceResourceLimits) -> Result<(), String> {
        if self.limits_verifiable.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err("controlled: the limits cannot be preserved".into())
        }
    }
}

#[async_trait]
impl AgentContainerRuntime for InventoryRuntime {
    async fn list_agent_workloads(&self) -> ContainerRuntimeResult<Vec<ManagedWorkload>> {
        self.list()
    }

    fn verify_preserved_limits(
        &self,
        _workload: &ManagedWorkload,
        resolved: &ServiceResourceLimits,
    ) -> Result<(), String> {
        self.verify(resolved)
    }

    async fn create_container(
        &self,
        _: ContainerCreateParams,
    ) -> ContainerRuntimeResult<ContainerBasicInfo> {
        Err(ContainerRuntimeError::ConfigurationError(
            "unexpected create".into(),
        ))
    }
    async fn get_container_info(
        &self,
        _: &str,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        Ok(None)
    }
    async fn find_container(
        &self,
        _: &str,
        _: &ServiceType,
    ) -> ContainerRuntimeResult<Option<RuntimeContainerInfo>> {
        Ok(None)
    }
    async fn stop_container(&self, _: &str) -> ContainerRuntimeResult<()> {
        Err(ContainerRuntimeError::ConfigurationError(
            "unexpected container stop".into(),
        ))
    }
    async fn is_container_running(&self, _: &str) -> ContainerRuntimeResult<bool> {
        Ok(false)
    }
    async fn list_containers(&self) -> ContainerRuntimeResult<Vec<RuntimeContainerInfo>> {
        Ok(vec![])
    }
    async fn cleanup_all(&self) -> ContainerRuntimeResult<()> {
        Ok(())
    }
    async fn health_check(&self) -> ContainerRuntimeResult<()> {
        Ok(())
    }
}

#[async_trait]
impl WorkspaceRuntime for InventoryRuntime {}

#[async_trait]
impl UserAppDeploymentRuntime for InventoryRuntime {
    async fn list_deployments(&self) -> ContainerRuntimeResult<Vec<DeploymentStatus>> {
        Ok(vec![])
    }
}

struct RecordingRestarter {
    runtime: Arc<InventoryRuntime>,
    requests: Mutex<Vec<RestartPodRequest>>,
    builders: Mutex<Vec<String>>,
    failures: Mutex<BTreeSet<String>>,
    /// 这些标识的重启「实际生效了，但调用报错」（例如调用超时，重建其实已完成）。
    misreported: Mutex<BTreeSet<String>>,
    /// 这些标识的重启在独占准入之下复核时被叫停（现场与计划对不上），连同复核时读到的现场。
    declined: Mutex<BTreeMap<String, (Stale, Option<ManagedWorkload>)>>,
    effect: Mutex<Effect>,
}

impl RecordingRestarter {
    fn new(runtime: Arc<InventoryRuntime>) -> Arc<Self> {
        Arc::new(Self {
            runtime,
            requests: Mutex::new(Vec::new()),
            builders: Mutex::new(Vec::new()),
            failures: Mutex::new(BTreeSet::new()),
            misreported: Mutex::new(BTreeSet::new()),
            declined: Mutex::new(BTreeMap::new()),
            effect: Mutex::new(Effect::Aligned),
        })
    }

    fn set_effect(&self, effect: Effect) {
        *self.effect.lock().unwrap() = effect;
    }

    fn fail_for(&self, identifiers: &[&str]) {
        self.failures
            .lock()
            .unwrap()
            .extend(identifiers.iter().map(|id| (*id).to_string()));
    }

    fn decline(&self, identifier: &str, stale: Stale, observed: Option<ManagedWorkload>) {
        self.declined
            .lock()
            .unwrap()
            .insert(identifier.to_string(), (stale, observed));
    }

    fn misreport_for(&self, identifiers: &[&str]) {
        self.misreported
            .lock()
            .unwrap()
            .extend(identifiers.iter().map(|id| (*id).to_string()));
    }

    fn requests(&self) -> Vec<RestartPodRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn builders(&self) -> Vec<String> {
        self.builders.lock().unwrap().clone()
    }

    fn fails(&self, identifier: &str) -> bool {
        self.failures.lock().unwrap().contains(identifier)
    }

    /// 模拟重启在清单上留下的结果。
    fn apply(&self, identifier: &str) {
        let effect = *self.effect.lock().unwrap();
        self.runtime.restarts.fetch_add(1, Ordering::SeqCst);
        let mut workloads = self.runtime.lock();
        let Some(index) = workloads
            .iter()
            .position(|workload| workload.identifier == identifier)
        else {
            return;
        };
        match effect {
            Effect::Removed => {
                workloads.remove(index);
            }
            Effect::StillDrifted => {}
            Effect::Aligned | Effect::LimitsChanged => {
                let workload = &mut workloads[index];
                workload.image = workload.desired_image.clone();
                // 平台当前的 requests 策略。
                workload.requests = [("memory".to_string(), "1Gi".to_string())]
                    .into_iter()
                    .collect();
                if effect == Effect::LimitsChanged {
                    workload
                        .limits
                        .insert("memory".to_string(), "4Gi".to_string());
                }
            }
        }
    }
}

fn restarted_response() -> HttpResult<RestartPodResponse> {
    HttpResult::success(RestartPodResponse {
        was_existing: true,
        restarted: true,
        container_info: PodContainerInfo {
            container_id: "fresh-physical".into(),
            status: "Running".into(),
        },
        message: "Container restarted; workspace data preserved".into(),
    })
}

#[async_trait]
impl execute::Restarter for RecordingRestarter {
    async fn restart_agent(
        &self,
        _state: Arc<AppState>,
        _planned: &ManagedWorkload,
        request: RestartPodRequest,
    ) -> AgentRestart {
        let identifier = request
            .pod_id
            .clone()
            .unwrap_or_else(|| request.user_id.clone());
        if let Some((stale, observed)) = self.declined.lock().unwrap().remove(&identifier) {
            return AgentRestart::Declined {
                stale,
                observed: observed.map(Box::new),
            };
        }
        self.requests.lock().unwrap().push(request);
        if self.misreported.lock().unwrap().contains(&identifier) {
            self.apply(&identifier);
            return AgentRestart::Attempted(Err(AppError::conflict(
                "controlled outcome-unknown failure",
            )));
        }
        if self.fails(&identifier) {
            return AgentRestart::Attempted(Err(AppError::conflict("controlled restart failure")));
        }
        self.apply(&identifier);
        AgentRestart::Attempted(Ok(Box::new(restarted_response())))
    }

    async fn restart_builder(&self, _state: Arc<AppState>, app_id: &str) -> Result<String, String> {
        self.builders.lock().unwrap().push(app_id.to_string());
        if self.fails(app_id) {
            return Err("ERR_CONFLICT: controlled compute conflict".to_string());
        }
        self.apply(app_id);
        Ok("operation-1".to_string())
    }
}

struct Fixture {
    state: Arc<AppState>,
    runtime: Arc<InventoryRuntime>,
    restarter: Arc<RecordingRestarter>,
}

impl Fixture {
    async fn new(workloads: Vec<ManagedWorkload>) -> Self {
        let fixture = crate::handler::userapp_agent_target::test_support::Fixture::new().await;
        let runtime = InventoryRuntime::new(workloads);
        let mut state = (*fixture.state).clone();
        state.runtime = runtime.clone();
        drop(fixture);
        Self {
            state: Arc::new(state),
            restarter: RecordingRestarter::new(runtime.clone()),
            runtime,
        }
    }

    async fn run(
        &self,
        request: &RestartAllPodsRequest,
    ) -> Result<RestartAllPodsResponse, AppError> {
        // 与 handler 同一口径：选项不合法就是 400，发生在读清单之前。
        let options =
            Options::from_request(request).map_err(|message| AppError::bad_request(&message))?;
        execute::run(
            self.state.clone(),
            request.dry_run,
            &options,
            self.restarter.as_ref(),
        )
        .await
        .map(|result| result.data.expect("response data"))
    }

    async fn execute(&self) -> Result<RestartAllPodsResponse, AppError> {
        self.run(&RestartAllPodsRequest {
            dry_run: false,
            ..Default::default()
        })
        .await
    }
}

fn created_at(text: &str) -> chrono::DateTime<chrono::Utc> {
    text.parse().unwrap()
}

struct WorkloadSpec {
    service_type: ServiceType,
    identifier: &'static str,
    image: &'static str,
    desired: &'static str,
    replicas: i32,
    created_at: &'static str,
}

fn workload(spec: WorkloadSpec) -> ManagedWorkload {
    ManagedWorkload {
        name: format!("{}-{}", spec.service_type, spec.identifier),
        uid: format!("uid-{}-{}", spec.service_type, spec.identifier),
        service_type: spec.service_type,
        identifier: spec.identifier.to_string(),
        replicas: spec.replicas,
        ready_replicas: 0,
        image: spec.image.to_string(),
        desired_image: spec.desired.to_string(),
        limits: [
            ("cpu".to_string(), "2".to_string()),
            ("memory".to_string(), "8Gi".to_string()),
            ("ephemeral-storage".to_string(), "10Gi".to_string()),
        ]
        .into_iter()
        .collect(),
        requests: [("memory".to_string(), "64Mi".to_string())]
            .into_iter()
            .collect(),
        identity_env: [
            ("USER_ID".to_string(), USER.to_string()),
            ("PROJECT_ID".to_string(), "proj-1".to_string()),
        ]
        .into_iter()
        .collect(),
        created_at: Some(created_at(spec.created_at)),
    }
}

fn drifted_computer(identifier: &'static str, created_at: &'static str) -> ManagedWorkload {
    workload(WorkloadSpec {
        service_type: ServiceType::ComputerAgentRunner,
        identifier,
        image: OLD_IMAGE,
        desired: NEW_IMAGE,
        replicas: 1,
        created_at,
    })
}

fn drifted_builder() -> ManagedWorkload {
    ManagedWorkload {
        identity_env: BTreeMap::new(),
        ..workload(WorkloadSpec {
            service_type: ServiceType::UserappBuilder,
            identifier: APP,
            image: OLD_IMAGE,
            desired: NEW_IMAGE,
            replicas: 1,
            created_at: "2026-11-03T00:00:00Z",
        })
    }
}

fn item<'a>(response: &'a RestartAllPodsResponse, identifier: &str) -> &'a RestartAllPodsItem {
    response
        .items
        .iter()
        .find(|item| item.identifier == identifier)
        .unwrap_or_else(|| panic!("{identifier} is not in the report: {:?}", response.items))
}

fn actions(response: &RestartAllPodsResponse) -> Vec<(String, String)> {
    response
        .items
        .iter()
        .map(|item| (item.identifier.clone(), item.action.clone()))
        .collect()
}

#[tokio::test]
async fn dry_run_reports_the_plan_and_touches_nothing() {
    let fixture = Fixture::new(vec![
        drifted_computer(USER, "2026-11-02T00:00:00Z"),
        ManagedWorkload {
            image: NEW_IMAGE.into(),
            ..drifted_computer(OTHER_USER, "2026-11-01T00:00:00Z")
        },
        ManagedWorkload {
            replicas: 0,
            ..drifted_builder()
        },
    ])
    .await;

    let response = fixture
        .run(&RestartAllPodsRequest::default())
        .await
        .unwrap();

    assert_eq!(response.mode, "dry_run");
    assert!(fixture.restarter.requests().is_empty());
    assert!(fixture.restarter.builders().is_empty());
    // 清单原样未动。
    assert_eq!(
        fixture
            .runtime
            .lock()
            .iter()
            .map(|workload| workload.image.as_str())
            .collect::<Vec<_>>(),
        [OLD_IMAGE, NEW_IMAGE, OLD_IMAGE]
    );
    // 创建早的排前面。
    assert_eq!(
        actions(&response),
        [
            (
                OTHER_USER.to_string(),
                execute::ACTION_SKIP_ALIGNED.to_string()
            ),
            (USER.to_string(), execute::ACTION_RESTART.to_string()),
            (APP.to_string(), execute::ACTION_SKIP_STOPPED.to_string()),
        ]
    );
    let planned = item(&response, USER);
    assert!(planned.result.is_none());
    assert_eq!(planned.current_image, OLD_IMAGE);
    assert_eq!(planned.target_image, NEW_IMAGE);
    assert!(planned.drifted && planned.running);
    assert_eq!(planned.limits["memory"], "8Gi");
    assert_eq!(
        response.target_images,
        [
            ("computer-agent-runner".to_string(), NEW_IMAGE.to_string()),
            ("user-app-builder".to_string(), NEW_IMAGE.to_string()),
        ]
        .into_iter()
        .collect()
    );
    let summary = &response.summary;
    assert_eq!((summary.total, summary.drifted), (3, 2));
    assert_eq!(
        (
            summary.restarted,
            summary.failed,
            summary.skipped,
            summary.remaining
        ),
        (0, 0, 2, 0)
    );
}

#[tokio::test]
async fn execute_restarts_drifted_workloads_with_their_limits_carried_over() {
    let fixture = Fixture::new(vec![
        drifted_computer(USER, "2026-11-02T00:00:00Z"),
        drifted_builder(),
    ])
    .await;

    let response = fixture.execute().await.unwrap();

    assert_eq!(response.mode, "execute");
    let requests = fixture.restarter.requests();
    assert_eq!(requests.len(), 1, "exactly one agent restart");
    let request = &requests[0];
    let limits = request
        .resource_limits
        .as_ref()
        .expect("the restart carries resource limits");
    assert_eq!(limits.cpu, Some(2.0));
    assert_eq!(limits.memory, Some(8.0 * 1024.0 * 1024.0 * 1024.0));
    assert_eq!(limits.ephemeral_storage_limit.as_deref(), Some("10Gi"));
    assert_eq!(request.user_id, USER);
    assert_eq!(request.project_id, "proj-1");
    assert_eq!(fixture.restarter.builders(), [APP]);

    let result = item(&response, USER).result.as_ref().unwrap();
    assert_eq!(result.status, "ok");
    assert!(result.spec_preserved);
    assert_eq!(result.requests_changed["memory"], "64Mi -> 1Gi");
    assert_eq!(item(&response, APP).result.as_ref().unwrap().status, "ok");
    let summary = &response.summary;
    assert_eq!(
        (summary.restarted, summary.failed, summary.remaining),
        (2, 0, 0)
    );
    // 清单里已是新镜像。
    assert!(
        fixture
            .runtime
            .lock()
            .iter()
            .all(|workload| !workload.drifted())
    );
}

#[tokio::test]
async fn limits_that_cannot_be_preserved_leave_the_workload_alone() {
    let fixture = Fixture::new(vec![
        drifted_computer(USER, "2026-11-02T00:00:00Z"),
        drifted_builder(),
    ])
    .await;
    fixture
        .runtime
        .limits_verifiable
        .store(false, Ordering::SeqCst);

    let response = fixture.execute().await.unwrap();

    let skipped = item(&response, USER);
    assert_eq!(skipped.action, execute::ACTION_SKIP_SPEC_UNVERIFIABLE);
    assert_eq!(
        skipped.reason.as_deref(),
        Some("controlled: the limits cannot be preserved")
    );
    assert!(skipped.result.is_none());
    assert!(fixture.restarter.requests().is_empty());
    // userApp 开发容器不走这套预演，照常重启。
    assert_eq!(fixture.restarter.builders(), [APP]);
    assert_eq!(response.summary.skipped, 1);
}

#[tokio::test]
async fn a_restart_that_changes_the_limits_fails_verification() {
    let fixture = Fixture::new(vec![drifted_computer(USER, "2026-11-02T00:00:00Z")]).await;
    fixture.restarter.set_effect(Effect::LimitsChanged);

    let response = fixture.execute().await.unwrap();

    let result = item(&response, USER).result.as_ref().unwrap();
    assert_eq!(result.status, "failed");
    assert!(!result.spec_preserved);
    assert!(
        result.message.contains("limits changed"),
        "{}",
        result.message
    );
    assert_eq!(
        (response.summary.failed, response.summary.restarted),
        (1, 0)
    );
}

#[tokio::test]
async fn a_restart_that_leaves_the_old_image_fails_verification() {
    let fixture = Fixture::new(vec![drifted_computer(USER, "2026-11-02T00:00:00Z")]).await;
    fixture.restarter.set_effect(Effect::StillDrifted);

    let response = fixture.execute().await.unwrap();

    let result = item(&response, USER).result.as_ref().unwrap();
    assert_eq!(result.status, "failed");
    assert!(
        result
            .message
            .contains(&format!("image is still {OLD_IMAGE}")),
        "{}",
        result.message
    );
}

#[tokio::test]
async fn one_failed_restart_does_not_stop_the_others() {
    let fixture = Fixture::new(vec![
        drifted_computer(USER, "2026-11-01T00:00:00Z"),
        drifted_computer(OTHER_USER, "2026-11-02T00:00:00Z"),
        drifted_builder(),
    ])
    .await;
    fixture.restarter.fail_for(&[USER, APP]);

    let response = fixture.execute().await.unwrap();

    let failed = item(&response, USER).result.as_ref().unwrap();
    assert_eq!(failed.status, "failed");
    assert!(
        failed.message.contains("controlled restart failure"),
        "{}",
        failed.message
    );
    let builder = item(&response, APP).result.as_ref().unwrap();
    assert_eq!(builder.status, "failed");
    assert!(
        builder.message.contains("controlled compute conflict"),
        "{}",
        builder.message
    );
    assert_eq!(
        item(&response, OTHER_USER).result.as_ref().unwrap().status,
        "ok"
    );
    assert_eq!(fixture.restarter.requests().len(), 2);
    assert_eq!(
        (response.summary.restarted, response.summary.failed),
        (1, 2)
    );
}

#[tokio::test]
async fn a_restart_that_reports_failure_stays_failed_even_when_the_workload_looks_aligned() {
    let fixture = Fixture::new(vec![drifted_computer(USER, "2026-11-01T00:00:00Z")]).await;
    fixture.restarter.misreport_for(&[USER]);

    let response = fixture.execute().await.unwrap();

    // 容器确实换成了新镜像、limits 也没变，但重启调用自己报了失败，不能算成功。
    let result = item(&response, USER).result.as_ref().unwrap();
    assert!(result.spec_preserved);
    assert_eq!(result.status, "failed");
    assert!(
        result
            .message
            .contains("controlled outcome-unknown failure"),
        "{}",
        result.message
    );
    assert_eq!(
        (response.summary.failed, response.summary.restarted),
        (1, 0)
    );
}

#[tokio::test]
async fn limit_leaves_the_rest_for_the_next_call() {
    let fixture = Fixture::new(vec![
        drifted_computer(USER, "2026-11-01T00:00:00Z"),
        drifted_computer(OTHER_USER, "2026-11-02T00:00:00Z"),
        drifted_computer("9", "2026-11-03T00:00:00Z"),
    ])
    .await;

    let first = fixture
        .run(&RestartAllPodsRequest {
            dry_run: false,
            limit: 1,
            ..Default::default()
        })
        .await
        .unwrap();

    let requests = fixture.restarter.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].user_id, USER);
    assert_eq!(item(&first, USER).result.as_ref().unwrap().status, "ok");
    for identifier in [OTHER_USER, "9"] {
        assert_eq!(item(&first, identifier).action, execute::ACTION_SKIP_LIMIT);
        assert!(item(&first, identifier).result.is_none());
    }
    assert_eq!((first.summary.remaining, first.summary.skipped), (2, 0));

    // 重跑是幂等的：已对齐的跳过，剩下的一次补齐。
    let second = fixture.execute().await.unwrap();
    assert_eq!((second.summary.restarted, second.summary.remaining), (2, 0));
    assert_eq!(item(&second, USER).action, execute::ACTION_SKIP_ALIGNED);
}

/// 轮到某个工作负载时现场已经和计划对不上：不重启它，报告成跳过并写明原因，不算失败。
#[tokio::test]
async fn a_restart_declined_under_admission_is_reported_as_skipped() {
    let fixture = Fixture::new(vec![
        drifted_computer(USER, "2026-11-01T00:00:00Z"),
        drifted_computer(OTHER_USER, "2026-11-02T00:00:00Z"),
    ])
    .await;
    fixture.restarter.decline(USER, Stale::LimitsChanged, None);

    let response = fixture.execute().await.unwrap();

    let declined = item(&response, USER);
    assert_eq!(declined.action, execute::ACTION_SKIP_CHANGED);
    assert_eq!(
        declined.reason.as_deref(),
        Some(
            "the limits changed after the plan was made; run again to restart it with its current limits"
        )
    );
    assert!(declined.result.is_none(), "没有动它，就没有重启结果");
    assert_eq!(fixture.restarter.requests().len(), 1, "只重启了另一个");
    assert_eq!(
        item(&response, OTHER_USER).result.as_ref().unwrap().status,
        "ok"
    );
    let summary = &response.summary;
    assert_eq!(
        (
            summary.restarted,
            summary.failed,
            summary.skipped,
            summary.remaining
        ),
        (1, 0, 1, 0)
    );
}

/// 被叫停的那个，报告里的现状写复核时的样子：别的操作已经把它重建成当前镜像，就不能再写有漂移。
#[tokio::test]
async fn a_declined_workload_is_reported_as_it_is_now() {
    let fixture = Fixture::new(vec![
        drifted_computer(USER, "2026-11-01T00:00:00Z"),
        drifted_computer(OTHER_USER, "2026-11-02T00:00:00Z"),
    ])
    .await;
    let aligned = ManagedWorkload {
        image: NEW_IMAGE.into(),
        ..drifted_computer(USER, "2026-11-01T00:00:00Z")
    };
    fixture
        .restarter
        .decline(USER, Stale::Aligned, Some(aligned));

    let response = fixture.execute().await.unwrap();

    let declined = item(&response, USER);
    assert!(!declined.drifted, "{declined:?}");
    assert_eq!(declined.current_image, NEW_IMAGE);
    assert_eq!(declined.action, execute::ACTION_SKIP_ALIGNED);
    assert!(declined.result.is_none());
    // 汇总按复核时的样子数：被叫停的这个不算有漂移，另一个按它重启前的样子算。
    assert_eq!(response.summary.drifted, 1);
    assert_eq!(response.summary.skipped, 1);
}

/// 被叫停的那一个没有重启，不占 `limit` 的名额。
#[tokio::test]
async fn a_declined_restart_does_not_use_up_the_limit() {
    let fixture = Fixture::new(vec![
        drifted_computer(USER, "2026-11-01T00:00:00Z"),
        drifted_computer(OTHER_USER, "2026-11-02T00:00:00Z"),
    ])
    .await;
    fixture.restarter.decline(USER, Stale::Aligned, None);

    let response = fixture
        .run(&RestartAllPodsRequest {
            dry_run: false,
            limit: 1,
            ..Default::default()
        })
        .await
        .unwrap();

    // 清单里的身份环境变量是同一个用户，请求本身分不出谁是谁；按报告核对。
    assert_eq!(
        fixture.restarter.requests().len(),
        1,
        "名额让给了下一个: {response:?}"
    );
    assert_eq!(item(&response, USER).action, execute::ACTION_SKIP_ALIGNED);
    assert_eq!(
        item(&response, OTHER_USER).result.as_ref().unwrap().status,
        "ok"
    );
    assert_eq!(
        (
            response.summary.restarted,
            response.summary.skipped,
            response.summary.remaining
        ),
        (1, 1, 0)
    );
}

/// userApp 开发容器的重启会把副本从 0 拉回 1：计划之后被停掉的（用户停的、平台闲置回收的）不能被这次
/// 批量重启重新拉起。
#[tokio::test]
async fn a_builder_stopped_after_the_plan_is_not_started_by_the_batch() {
    let fixture = Fixture::new(vec![drifted_builder()]).await;
    fixture
        .runtime
        .change_workload_after_next_listing(APP, |workload| workload.replicas = 0);

    let response = fixture.execute().await.unwrap();

    let skipped = item(&response, APP);
    assert_eq!(skipped.action, execute::ACTION_SKIP_STOPPED);
    assert!(!skipped.running);
    assert!(skipped.result.is_none());
    assert!(fixture.restarter.builders().is_empty(), "没有提交重启");
    assert_eq!(response.summary.skipped, 1);
}

/// 计划之后现场变了的开发容器留给下一次调用：镜像已一致的不必再重启，limits 变了的要按新清单重新
/// 计划（它的重启模板原样拷贝当前的 resources，重启后的回读不能拿旧清单去比）。关掉 only_drifted 时
/// 镜像已一致的照常重启。
#[tokio::test]
async fn a_builder_changed_after_the_plan_is_left_to_the_next_call() {
    // 镜像已一致
    let fixture = Fixture::new(vec![drifted_builder()]).await;
    fixture
        .runtime
        .change_workload_after_next_listing(APP, |workload| {
            workload.image = workload.desired_image.clone();
        });
    let response = fixture.execute().await.unwrap();
    let skipped = item(&response, APP);
    assert_eq!(skipped.action, execute::ACTION_SKIP_ALIGNED);
    assert!(!skipped.drifted);
    assert!(fixture.restarter.builders().is_empty());

    // limits 变了
    let fixture = Fixture::new(vec![drifted_builder()]).await;
    fixture
        .runtime
        .change_workload_after_next_listing(APP, |workload| {
            workload
                .limits
                .insert("memory".to_string(), "4Gi".to_string());
        });
    let response = fixture.execute().await.unwrap();
    let skipped = item(&response, APP);
    assert_eq!(skipped.action, execute::ACTION_SKIP_CHANGED);
    assert_eq!(
        skipped.reason.as_deref(),
        Some(
            "the limits changed after the plan was made; run again to restart it with its current limits"
        )
    );
    assert!(fixture.restarter.builders().is_empty());

    // 删掉重建过：身份、规格、镜像都没变，也不是计划里的那一个了
    let fixture = Fixture::new(vec![drifted_builder()]).await;
    fixture
        .runtime
        .change_workload_after_next_listing(APP, |workload| {
            workload.uid = "uid-after-recreation".into();
        });
    let response = fixture.execute().await.unwrap();
    let skipped = item(&response, APP);
    assert_eq!(skipped.action, execute::ACTION_SKIP_CHANGED);
    assert_eq!(
        skipped.reason.as_deref(),
        Some(
            "the workload was recreated after the plan was made; run again to restart the current instance"
        )
    );
    assert!(fixture.restarter.builders().is_empty());

    // 已经不在
    let fixture = Fixture::new(vec![drifted_builder()]).await;
    fixture.runtime.remove_after_next_listing(APP);
    let response = fixture.execute().await.unwrap();
    assert_eq!(item(&response, APP).action, execute::ACTION_SKIP_GONE);
    assert!(fixture.restarter.builders().is_empty());

    // 关掉 only_drifted：镜像已一致的照常重启
    let fixture = Fixture::new(vec![drifted_builder()]).await;
    fixture
        .runtime
        .change_workload_after_next_listing(APP, |workload| {
            workload.image = workload.desired_image.clone();
        });
    let response = fixture
        .run(&RestartAllPodsRequest {
            dry_run: false,
            only_drifted: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(fixture.restarter.builders(), [APP]);
    assert_eq!(item(&response, APP).result.as_ref().unwrap().status, "ok");
}

/// 开发容器的现场读不到就不提交重启，按失败报。
#[tokio::test]
async fn a_builder_that_cannot_be_re_read_is_not_restarted() {
    let fixture = Fixture::new(vec![drifted_builder()]).await;
    fixture.runtime.fail_listings_after(1);

    let response = fixture.execute().await.unwrap();

    let result = item(&response, APP).result.as_ref().unwrap();
    assert_eq!(result.status, "failed");
    assert!(
        result
            .message
            .contains("could not be re-read before restarting it"),
        "{}",
        result.message
    );
    assert!(fixture.restarter.builders().is_empty());
}

#[tokio::test]
async fn identifiers_narrow_the_batch_and_gaps_in_identity_skip_the_workload() {
    let mut nameless = drifted_computer("9", "2026-11-03T00:00:00Z");
    nameless.identity_env.remove("PROJECT_ID");
    let fixture = Fixture::new(vec![
        drifted_computer(USER, "2026-11-01T00:00:00Z"),
        drifted_computer(OTHER_USER, "2026-11-02T00:00:00Z"),
        nameless,
    ])
    .await;

    let response = fixture
        .run(&RestartAllPodsRequest {
            dry_run: false,
            identifiers: vec![USER.to_string(), "9".to_string()],
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(fixture.restarter.requests().len(), 1);
    assert_eq!(
        item(&response, OTHER_USER).action,
        execute::ACTION_SKIP_NOT_SELECTED
    );
    let invalid = item(&response, "9");
    assert_eq!(invalid.action, execute::ACTION_SKIP_INVALID);
    assert!(
        invalid
            .reason
            .as_ref()
            .is_some_and(|reason| reason.contains("identity"))
    );
}

#[tokio::test]
async fn a_blank_identifier_filter_never_widens_into_a_full_restart() {
    let fixture = Fixture::new(vec![
        drifted_computer(USER, "2026-11-01T00:00:00Z"),
        drifted_computer(OTHER_USER, "2026-11-02T00:00:00Z"),
    ])
    .await;

    // 点名了一组标识，却一个非空的都没有：归一化成空集合等于"不限制"，
    // 一次点名重启会被放大成全部——必须在读清单之前拒绝。
    let error = fixture
        .run(&RestartAllPodsRequest {
            dry_run: false,
            identifiers: vec![" ".into()],
            ..Default::default()
        })
        .await
        .expect_err("a blank filter is rejected");
    assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);
    assert!(fixture.restarter.requests().is_empty());

    // 真的没给值：照常是全部 drifted 工作负载。
    let response = fixture.execute().await.unwrap();
    assert_eq!(response.summary.restarted, 2);
}

#[tokio::test]
async fn verification_reports_a_missing_workload() {
    let fixture = Fixture::new(vec![
        drifted_computer(USER, "2026-11-01T00:00:00Z"),
        drifted_computer(OTHER_USER, "2026-11-02T00:00:00Z"),
    ])
    .await;
    fixture.restarter.set_effect(Effect::Removed);

    let response = fixture.execute().await.unwrap();

    for identifier in [USER, OTHER_USER] {
        let result = item(&response, identifier).result.as_ref().unwrap();
        assert_eq!(result.status, "failed");
        assert!(
            result
                .message
                .contains("the workload is missing after the restart"),
            "{}",
            result.message
        );
    }
    assert_eq!(response.summary.failed, 2);
}

#[tokio::test]
async fn a_reread_that_fails_leaves_the_restart_unverified() {
    let fixture = Fixture::new(vec![drifted_computer(USER, "2026-11-01T00:00:00Z")]).await;
    fixture.runtime.reread_fails.store(true, Ordering::SeqCst);

    let response = fixture.execute().await.unwrap();

    assert_eq!(fixture.restarter.requests().len(), 1);
    let result = item(&response, USER).result.as_ref().unwrap();
    assert_eq!(result.status, "failed");
    assert!(!result.spec_preserved);
    assert!(
        result.message.contains("the result could not be verified")
            && result.message.contains("controlled listing failure"),
        "{}",
        result.message
    );
    assert_eq!(fixture.runtime.listings(), 2);
}

#[tokio::test]
async fn a_listing_that_fails_is_service_unavailable() {
    let fixture = Fixture::new(vec![drifted_computer(USER, "2026-11-01T00:00:00Z")]).await;
    fixture.runtime.listing_fails.store(true, Ordering::SeqCst);

    let error = fixture
        .execute()
        .await
        .expect_err("a failed listing is reported");

    assert_eq!(error.status_code(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(fixture.restarter.requests().is_empty());
}

async fn call(state: Arc<AppState>, request: Request<Body>) -> (StatusCode, serde_json::Value) {
    let response = Router::new()
        .route("/restart-all", post(pod_restart_all))
        .with_state(state)
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    (
        status,
        serde_json::from_str(&text).unwrap_or_else(|error| panic!("{error}: {text}")),
    )
}

#[tokio::test]
async fn a_bare_post_is_a_dry_run() {
    let fixture = Fixture::new(vec![drifted_computer(USER, "2026-11-01T00:00:00Z")]).await;

    let (status, body) = call(
        fixture.state.clone(),
        Request::post("/restart-all")
            .header("content-type", "application/json")
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], true, "{body}");
    assert_eq!(body["data"]["mode"], "dry_run", "{body}");
    assert_eq!(
        body["data"]["items"][0]["action"],
        execute::ACTION_RESTART,
        "{body}"
    );
    // handler 接的是真实 Restarter；dry-run 不会走到它。
    assert!(fixture.runtime.lock()[0].drifted());
}

#[tokio::test]
async fn parameters_are_read_from_the_query_string_the_body_or_both() {
    let fixture = Fixture::new(vec![
        drifted_computer(USER, "2026-11-01T00:00:00Z"),
        drifted_computer(OTHER_USER, "2026-11-02T00:00:00Z"),
    ])
    .await;

    let (status, query) = call(
        fixture.state.clone(),
        Request::post(
            "/restart-all?dry_run=true&only_drifted=true&limit=1&identifiers=7&identifiers=8",
        )
        .header("content-type", "application/json")
        .body(Body::empty())
        .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{query}");
    assert_eq!(
        query["data"]["items"][1]["action"],
        execute::ACTION_SKIP_LIMIT,
        "{query}"
    );

    let (status, body) = call(
        fixture.state.clone(),
        Request::post("/restart-all?dry_run=false")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"dry_run": true, "only_drifted": false}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // body 优先于 query：dry_run 仍是 true。
    assert_eq!(body["data"]["mode"], "dry_run", "{body}");
    assert_eq!(body["data"]["summary"]["restarted"], 0, "{body}");
    assert!(fixture.runtime.lock().iter().all(ManagedWorkload::drifted));
}

#[tokio::test]
async fn invalid_requests_are_rejected_before_anything_is_listed() {
    let fixture = Fixture::new(vec![drifted_computer(USER, "2026-11-01T00:00:00Z")]).await;

    for (query, body, expected) in [
        ("", "{not json", "not JSON"),
        ("", "[1, 2]", "must be a JSON object"),
        ("?dry_run=maybe", "", "expected true or false"),
        ("?limit=-1", "", "non-negative integer"),
        ("?service_types=runner", "", "unknown service type"),
        (
            "?identifiers=7&identifiers",
            "{\"limit\": \"many\"}",
            "non-negative integer",
        ),
        ("", r#"{"dry_run": 0.5}"#, "expected true or false, got 0.5"),
        (
            "",
            r#"{"only_drifted": 1.0}"#,
            "expected true or false, got 1.0",
        ),
        (
            "",
            r#"{"identifiers": [" "]}"#,
            "identifiers was given but contains no non-blank value",
        ),
        (
            "?identifiers=%20",
            "",
            "identifiers was given but contains no non-blank value",
        ),
        (
            "?identifiers=,%20,",
            r#"{"dry_run": false}"#,
            "identifiers was given but contains no non-blank value",
        ),
        (
            "",
            r#"{"service_types": " , "}"#,
            "service_types was given but contains no non-blank value",
        ),
        (
            "",
            r#"{"dry_run": false, "identifier": "7"}"#,
            "unknown field `identifier`",
        ),
        (
            "?dry_run=false&identifer=7",
            "",
            "unknown field `identifer`",
        ),
    ] {
        let (status, body) = call(
            fixture.state.clone(),
            Request::post(format!("/restart-all{query}"))
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query} {body}");
        assert!(
            body["message"]
                .as_str()
                .is_some_and(|message| message.contains(expected)),
            "{query} {body}"
        );
    }
    assert_eq!(fixture.runtime.listings(), 0);
}

/// 键名拼错的筛选条件不能被悄悄丢掉：丢掉就等于不限制，点名一个工作负载的请求会变成全部。
#[tokio::test]
async fn a_misspelled_filter_key_is_rejected_instead_of_dropping_the_filter() {
    let fixture = Fixture::new(vec![
        drifted_computer(USER, "2026-11-01T00:00:00Z"),
        drifted_computer(OTHER_USER, "2026-11-02T00:00:00Z"),
    ])
    .await;

    let (status, body) = call(
        fixture.state.clone(),
        Request::post("/restart-all")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"dry_run": false, "identifier": "7"}"#))
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains("unknown field `identifier`")),
        "{body}"
    );
    assert_eq!(fixture.runtime.listings(), 0, "拒绝发生在读清单之前");
    assert!(
        fixture.runtime.lock().iter().all(ManagedWorkload::drifted),
        "两个工作负载都没有被动过"
    );
}

#[tokio::test]
async fn a_runtime_without_a_workload_inventory_answers_service_unavailable() {
    let fixture = crate::handler::userapp_agent_target::test_support::Fixture::new().await;

    let (status, body) = call(
        fixture.state.clone(),
        Request::post("/restart-all").body(Body::empty()).unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    let detail = &body["error_detail"];
    assert_eq!(detail["stage"], "pod.restart_all.list", "{body}");
    assert!(
        detail["detail"]
            .as_str()
            .is_some_and(|message| message.contains("unsupported")),
        "{body}"
    );
}
