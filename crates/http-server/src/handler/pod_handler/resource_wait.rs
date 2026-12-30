//! Computer resource queries ride out the cold-start window. A user-scoped
//! `computer-agent-runner` workload that is absent is woken first — the same
//! ensure plus idle-reclamation registration the forward layer uses — and only
//! that first absence may create. Once a request has seen evidence of a live
//! workload, a later absence is reported, never re-created. Other targets keep
//! the read-only lookup: an absent workload is rejected after the grace.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use container_runtime_api::AgentWorkloadObservation;
use futures_util::future::BoxFuture;
use shared_types::{
    ContainerBasicInfo, ErrorDetail, ServiceResourceLimits, ServiceType, error_codes,
};
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use super::resources::{ResourceTarget, locate_container};
use crate::{AppError, router::AppState};

/// An absent workload that cannot be woken gets this grace before "not found".
const ABSENT_GRACE: Duration = Duration::from_secs(5);
/// Whole-request budget for one resource query, including an automatic wake.
///
/// It has to stay below the caller's read timeout: the platform backend
/// (`ComputerPodClient.RESOURCES_READ_TIMEOUT_MS`) gives up after 20s and turns
/// the attempt into a generic transport error. 15s keeps that margin and
/// matches the forward layer's wake budget, so a cold start that is not finished
/// in time ends as a clean, retryable 503 instead of a caller-side timeout.
const TOTAL_BUDGET: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Whether a resource query may wake an absent workload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakePolicy {
    /// 缺席即经共享唤醒路径拉起（ensure + 闲置回收登记），一次查询至多一次。
    Wake,
    /// 只读：缺席按宽限等待后报告不存在。
    LeaveAbsent,
}

/// 只有按 user_id 定位的 `computer-agent-runner` 走唤醒：它与 `/pod/ensure`、
/// 流量转发层的唤醒是同一个创建真源（限额取该服务的配置）。其余族没有会话
/// 上下文时无法确定该按哪份限额、哪种身份创建，保持只读。
fn wake_policy(service_type: ServiceType) -> WakePolicy {
    match service_type {
        ServiceType::ComputerAgentRunner => WakePolicy::Wake,
        ServiceType::ComputerNormalProject
        | ServiceType::WebAgentRunner
        | ServiceType::Userapp
        | ServiceType::UserappBuilder => WakePolicy::LeaveAbsent,
    }
}

/// 本次查询首次观测到缺席时的处置。
enum AbsentAction<'a> {
    /// 不创建：按缺席宽限等待，超时报告不存在。重新观测路径与不走唤醒的
    /// 容器族用它——一次查询里只有最初的缺席可以创建。
    LeaveAbsent,
    /// 经共享唤醒路径拉起；入参是本次查询剩余的总预算，`Err` 直接结束查询。
    Wake(WakeHook<'a>),
}

/// 唤醒钩子：入参是本次查询剩余的总预算。按值持有——它只捕获 `AppState` 与
/// 用户标识的引用拷贝，返回的 future 不借用钩子本身。
type WakeHook<'a> = Box<dyn FnMut(Duration) -> BoxFuture<'a, Result<(), AppError>> + Send + 'a>;

fn wake_hook<'a>(
    state: &'a Arc<AppState>,
    user_id: &'a str,
    api_limits: Option<ServiceResourceLimits>,
) -> WakeHook<'a> {
    Box::new(
        move |budget: Duration| -> BoxFuture<'a, Result<(), AppError>> {
            let api_limits = api_limits.clone();
            Box::pin(async move {
                crate::service::computer_wake::wake_computer_agent(
                    state, user_id, budget, api_limits,
                )
                .await
                .map(|_| ())
            })
        },
    )
}

/// 成功读到容器状态后刷新内部唤醒登记的活跃时间（节流；没有唤醒登记的容器
/// 不受影响，也不会被新建登记）。
///
/// 面板持续轮询的就是它唤醒的那台容器：不刷新，用户看着的时候它会被闲置回收，
/// 再被下一次轮询重新拉起。
pub(super) fn refresh_wake_activity(
    state: &Arc<AppState>,
    service_type: ServiceType,
    user_id: Option<&str>,
    container: &ContainerBasicInfo,
) {
    if wake_policy(service_type) != WakePolicy::Wake {
        return;
    }
    let Some(user_id) = user_id else {
        return;
    };
    crate::service::computer_wake::touch_woken_computer_agent(
        state,
        user_id,
        &container.container_id,
        container.workload_uid.as_deref(),
    );
}

type WorkloadKey = (String, String);
type FlightMap = std::sync::Mutex<HashMap<WorkloadKey, Arc<ObservationFlight>>>;

#[derive(Clone)]
struct SharedError {
    code: String,
    internal_message: Option<String>,
    i18n_key: Option<String>,
    retryable: bool,
    error_detail: Option<ErrorDetail>,
    operation_id: Option<String>,
    blocker: Option<shared_types::UserAppOperationBlocker>,
    operation_in_progress_data: Option<shared_types::OperationInProgressData>,
}

#[derive(Clone)]
enum FlightResult {
    Done(Box<AgentWorkloadObservation>),
    Failed(Box<SharedError>),
    Cancelled,
}

struct ObservationFlight {
    tx: watch::Sender<Option<FlightResult>>,
}

static OBSERVATION_FLIGHTS: LazyLock<FlightMap> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

enum FlightRole {
    Leader(Arc<ObservationFlight>),
    Follower(Arc<ObservationFlight>),
}

struct FlightGuard {
    map: &'static FlightMap,
    key: WorkloadKey,
    flight: Arc<ObservationFlight>,
    completed: bool,
}

impl FlightGuard {
    fn retire(&self) {
        let mut flights = self
            .map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if flights
            .get(&self.key)
            .is_some_and(|current| Arc::ptr_eq(current, &self.flight))
        {
            flights.remove(&self.key);
        }
    }

    fn complete(&mut self, result: FlightResult) {
        self.completed = true;
        self.flight.tx.send_replace(Some(result));
        self.retire();
    }
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.flight.tx.send_replace(Some(FlightResult::Cancelled));
            self.retire();
        }
    }
}

fn not_ready(message: &str) -> AppError {
    AppError::with_message(error_codes::ERR_CONTAINER_ADDRESS_NOT_READY, message).with_error_detail(
        ErrorDetail::new(
            error_codes::ERR_CONTAINER_ADDRESS_NOT_READY,
            "computer.resources.startup_wait",
            message,
        )
        .with_retryable(true),
    )
}

fn acquire_flight_role(key: WorkloadKey) -> FlightRole {
    let mut flights = OBSERVATION_FLIGHTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(flight) = flights.get(&key) {
        return FlightRole::Follower(flight.clone());
    }
    let (tx, _) = watch::channel(None);
    let flight = Arc::new(ObservationFlight { tx });
    flights.insert(key, flight.clone());
    FlightRole::Leader(flight)
}

fn flight_error(error: &AppError) -> SharedError {
    match error {
        AppError::Structured(detail) => SharedError {
            code: detail.code.clone(),
            internal_message: detail.internal_message.clone(),
            i18n_key: detail.i18n_key.clone(),
            retryable: detail
                .error_detail
                .as_ref()
                .is_some_and(|detail| detail.retryable),
            error_detail: detail.error_detail.clone(),
            operation_id: detail.operation_id.clone(),
            blocker: detail.blocker.clone(),
            operation_in_progress_data: detail.operation_in_progress_data.clone(),
        },
        _ => SharedError {
            code: error_codes::ERR_INTERNAL_SERVER_ERROR.to_owned(),
            internal_message: Some(format!("{error:#}")),
            i18n_key: None,
            retryable: false,
            error_detail: None,
            operation_id: None,
            blocker: None,
            operation_in_progress_data: None,
        },
    }
}

fn restore_flight_error(error: SharedError) -> AppError {
    AppError::Structured(Box::new(shared_types::StructuredErrorDetail {
        code: error.code,
        internal_message: error.internal_message,
        i18n_key: error.i18n_key,
        operation_id: error.operation_id,
        blocker: error.blocker,
        error_detail: error.error_detail,
        operation_in_progress_data: error.operation_in_progress_data,
    }))
}

async fn pause_before_flight_retry(deadline: Instant) -> Result<(), AppError> {
    let now = Instant::now();
    if now >= deadline {
        return Err(not_ready(
            "Timed out waiting for another resource observation",
        ));
    }
    tokio::time::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(now))).await;
    Ok(())
}

async fn run_shared<F, Fut>(
    key: WorkloadKey,
    deadline: Instant,
    mut operation: F,
) -> Result<AgentWorkloadObservation, AppError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<AgentWorkloadObservation, AppError>>,
{
    loop {
        if Instant::now() >= deadline {
            return Err(not_ready(
                "Timed out waiting for another resource observation",
            ));
        }
        match acquire_flight_role(key.clone()) {
            FlightRole::Leader(flight) => {
                let mut guard = FlightGuard {
                    map: &OBSERVATION_FLIGHTS,
                    key,
                    flight,
                    completed: false,
                };
                let result = match tokio::time::timeout_at(deadline, operation()).await {
                    Ok(result) => result,
                    Err(_) => Err(not_ready("Resource observation timed out")),
                };
                let shared = match &result {
                    Ok(outcome) => FlightResult::Done(Box::new(outcome.clone())),
                    Err(error) => FlightResult::Failed(Box::new(flight_error(error))),
                };
                guard.complete(shared);
                return result;
            }
            FlightRole::Follower(flight) => {
                let mut rx = flight.tx.subscribe();
                let current = rx.borrow().clone();
                if let Some(result) = current {
                    match result {
                        FlightResult::Done(outcome) => return Ok(*outcome),
                        FlightResult::Failed(error) if error.retryable => {
                            if Instant::now() >= deadline {
                                return Err(restore_flight_error(*error));
                            }
                            pause_before_flight_retry(deadline).await?;
                            continue;
                        }
                        FlightResult::Failed(error) => return Err(restore_flight_error(*error)),
                        FlightResult::Cancelled => {
                            pause_before_flight_retry(deadline).await?;
                            continue;
                        }
                    }
                }
                let changed = tokio::time::timeout_at(deadline, rx.changed()).await;
                let result = match changed {
                    Ok(Ok(())) => rx.borrow().clone(),
                    Ok(Err(_)) => Some(FlightResult::Cancelled),
                    Err(_) => {
                        return Err(not_ready(
                            "Timed out waiting for another resource observation",
                        ));
                    }
                };
                match result {
                    Some(FlightResult::Done(outcome)) => {
                        if Instant::now() >= deadline {
                            return Err(not_ready(
                                "Timed out waiting for another resource observation",
                            ));
                        }
                        return Ok(*outcome);
                    }
                    Some(FlightResult::Failed(error)) if error.retryable => {
                        if Instant::now() >= deadline {
                            return Err(restore_flight_error(*error));
                        }
                        pause_before_flight_retry(deadline).await?;
                        continue;
                    }
                    Some(FlightResult::Failed(error)) => return Err(restore_flight_error(*error)),
                    Some(FlightResult::Cancelled) | None => {
                        pause_before_flight_retry(deadline).await?;
                        continue;
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
struct ObservedOutcome {
    container: Option<ContainerBasicInfo>,
    cold_start: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct WorkloadIdentity(String, Option<String>, String);

fn workload_identity(info: &ContainerBasicInfo) -> WorkloadIdentity {
    WorkloadIdentity(
        info.container_id.clone(),
        info.workload_uid.clone(),
        info.container_ip.clone(),
    )
}

enum ProjectionDecision {
    Accept(ContainerBasicInfo),
    AcceptObserved(ContainerBasicInfo),
    Reobserve,
}

fn decide_projection(
    observed: ContainerBasicInfo,
    current: Option<ContainerBasicInfo>,
    last_mismatch: &mut Option<(WorkloadIdentity, WorkloadIdentity)>,
) -> ProjectionDecision {
    match current {
        Some(current)
            if same_workload_identity(&observed, &current)
                && super::is_container_running(&current.status) =>
        {
            ProjectionDecision::Accept(current)
        }
        Some(current) if super::is_container_running(&current.status) => {
            let mismatch = (workload_identity(&observed), workload_identity(&current));
            if last_mismatch.as_ref() == Some(&mismatch) {
                // The authoritative observation still proves `observed`; the
                // repeated different projection is a stale cache.
                ProjectionDecision::AcceptObserved(observed)
            } else {
                // This may be a real replacement. Re-observe before using any
                // address or returning an identity to the caller.
                *last_mismatch = Some(mismatch);
                ProjectionDecision::Reobserve
            }
        }
        _ => ProjectionDecision::Reobserve,
    }
}

fn same_workload_identity(observed: &ContainerBasicInfo, current: &ContainerBasicInfo) -> bool {
    workload_identity(observed) == workload_identity(current)
}

/// Locate a user-scoped Computer container, riding out a bounded cold-start
/// window and waking an absent wake-eligible workload first. Other resource
/// targets retain their original lookup.
pub(super) async fn locate_container_with_startup_wait(
    state: &Arc<AppState>,
    target: &ResourceTarget,
    user_id: Option<&str>,
    api_limits: Option<ServiceResourceLimits>,
) -> Result<Option<ContainerBasicInfo>, AppError> {
    let Some(user_id) = user_id.filter(|_| target.service_type.is_computer_family()) else {
        return locate_container(state, target, user_id).await;
    };
    let started = Instant::now();
    let deadline = started + TOTAL_BUDGET;
    let initial = observe_container(state, target, user_id, started, api_limits).await?;
    settle_observation(
        initial,
        deadline,
        |starting_seen| {
            observe_container_from_state(state, target, user_id, started, starting_seen)
        },
        || verify_container_once(state, target),
        || locate_container(state, target, Some(user_id)),
        |selected| async move { probe_grpc_once(state, &selected, deadline).await },
    )
    .await
}

async fn observe_once(
    state: &Arc<AppState>,
    target: &ResourceTarget,
) -> Result<AgentWorkloadObservation, AppError> {
    let local_creation = crate::service::ComputerContainerManager::is_creation_active(
        &target.service_type,
        &target.identifier,
    )
    .await;
    let observation = state
        .runtime()
        .observe_computer_workload(&target.identifier, &target.service_type)
        .await
        .map_err(|error| {
            AppError::internal_server_error(&format!("Failed to observe container info: {error}"))
        })?;
    Ok(
        if local_creation && matches!(observation, AgentWorkloadObservation::Absent) {
            AgentWorkloadObservation::Starting { workload_uid: None }
        } else {
            observation
        },
    )
}

async fn observe_container(
    state: &Arc<AppState>,
    target: &ResourceTarget,
    user_id: &str,
    started: Instant,
    api_limits: Option<ServiceResourceLimits>,
) -> Result<ObservedOutcome, AppError> {
    let absent_action = match wake_policy(target.service_type) {
        WakePolicy::Wake => AbsentAction::Wake(wake_hook(state, user_id, api_limits)),
        WakePolicy::LeaveAbsent => AbsentAction::LeaveAbsent,
    };
    wait_for_container_state(
        user_id,
        target.service_type,
        &target.identifier,
        started,
        false,
        absent_action,
        || observe_once(state, target),
    )
    .await
}

async fn observe_container_from_state(
    state: &Arc<AppState>,
    target: &ResourceTarget,
    user_id: &str,
    started: Instant,
    starting_seen: bool,
) -> Result<ObservedOutcome, AppError> {
    // 重新观测不再唤醒：这次查询已经见过启动证据，此后的缺席意味着容器被停掉
    // 或回收，重建会让停止对并发的查询失效。
    wait_for_container_state(
        user_id,
        target.service_type,
        &target.identifier,
        started,
        starting_seen,
        AbsentAction::LeaveAbsent,
        || observe_once(state, target),
    )
    .await
}

async fn probe_grpc_once(
    state: &Arc<AppState>,
    selected: &ContainerBasicInfo,
    deadline: Instant,
) -> Result<bool, AppError> {
    let grpc_addr = shared_types::build_grpc_addr(
        &selected.container_name,
        &selected.container_ip,
        &state.config.app_manager.namespace,
        &state.cluster_domain,
    )
    .map_err(|error| {
        AppError::internal_server_error(&format!("Failed to build resource gRPC address: {error}"))
    })?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Ok(false);
    }
    let connected = tokio::time::timeout(
        POLL_INTERVAL.min(remaining),
        tokio::net::TcpStream::connect(grpc_addr),
    )
    .await;
    Ok(matches!(connected, Ok(Ok(_))))
}

async fn verify_container_once(
    state: &Arc<AppState>,
    target: &ResourceTarget,
) -> Result<Option<ContainerBasicInfo>, AppError> {
    Ok(match observe_once(state, target).await? {
        AgentWorkloadObservation::Running(info) | AgentWorkloadObservation::Terminal(info) => {
            Some(project_observed_container(info, &target.identifier))
        }
        AgentWorkloadObservation::Starting { .. } | AgentWorkloadObservation::Absent => None,
    })
}

async fn settle_observation<O, OF, V, VF, L, LF, D, DF>(
    mut observed: ObservedOutcome,
    deadline: Instant,
    mut reobserve: O,
    mut verify: V,
    mut locate: L,
    mut probe: D,
) -> Result<Option<ContainerBasicInfo>, AppError>
where
    O: FnMut(bool) -> OF,
    OF: Future<Output = Result<ObservedOutcome, AppError>>,
    V: FnMut() -> VF,
    VF: Future<Output = Result<Option<ContainerBasicInfo>, AppError>>,
    L: FnMut() -> LF,
    LF: Future<Output = Result<Option<ContainerBasicInfo>, AppError>>,
    D: FnMut(ContainerBasicInfo) -> DF,
    DF: Future<Output = Result<bool, AppError>>,
{
    let mut cold_start = observed.cold_start;
    let mut last_mismatch = None;
    loop {
        cold_start |= observed.cold_start;
        let Some(observed_info) = observed.container else {
            return Ok(None);
        };
        if !super::is_container_running(&observed_info.status) {
            return Ok(Some(observed_info));
        }

        // Run the existing management projection before dialing. On K8s this
        // is the Service self-heal boundary; a missing Service must not consume
        // the whole startup budget first.
        let current = tokio::time::timeout_at(deadline, locate())
            .await
            .map_err(|_| not_ready("Container resource projection timed out"))??;
        let selected = match decide_projection(observed_info, current, &mut last_mismatch) {
            ProjectionDecision::Accept(current) => current,
            ProjectionDecision::AcceptObserved(observed) => observed,
            ProjectionDecision::Reobserve => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(not_ready("Container changed during resource projection"));
                }
                tokio::time::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(now)))
                    .await;
                observed = tokio::time::timeout_at(deadline, reobserve(cold_start))
                    .await
                    .map_err(|_| not_ready("Container changed during resource projection"))??;
                continue;
            }
        };

        // Stable, already-running containers keep the original degraded
        // sampling behavior. Only a request that observed cold start waits for
        // the management port inside this bounded helper.
        if cold_start {
            loop {
                if Instant::now() >= deadline {
                    return Err(not_ready(
                        "Container is running but its management address is not ready",
                    ));
                }
                let connected = probe(selected.clone()).await?;
                let latest = tokio::time::timeout_at(deadline, verify())
                    .await
                    .map_err(|_| not_ready("Container identity verification timed out"))??;
                match latest {
                    Some(latest)
                        if same_workload_identity(&selected, &latest)
                            && super::is_container_running(&latest.status)
                            && connected =>
                    {
                        return Ok(Some(selected));
                    }
                    Some(latest)
                        if same_workload_identity(&selected, &latest)
                            && super::is_container_running(&latest.status) => {}
                    Some(latest) => {
                        observed = ObservedOutcome {
                            container: Some(latest),
                            cold_start: true,
                        };
                        break;
                    }
                    None => {
                        observed = tokio::time::timeout_at(deadline, reobserve(cold_start))
                            .await
                            .map_err(|_| {
                                not_ready("Container observation timed out while dialing")
                            })??;
                        break;
                    }
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(not_ready(
                        "Container is running but its management address is not ready",
                    ));
                }
                tokio::time::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(now)))
                    .await;
            }
            continue;
        }
        return Ok(Some(selected));
    }
}

/// Initial observation without a prior startup state (the test entry point;
/// production starts from [`observe_container`]).
#[cfg(test)]
async fn wait_for_container<O, OF>(
    user_id: &str,
    service_type: ServiceType,
    identifier: &str,
    started: Instant,
    absent_action: AbsentAction<'_>,
    observe: O,
) -> Result<ObservedOutcome, AppError>
where
    O: FnMut() -> OF,
    OF: Future<Output = Result<AgentWorkloadObservation, AppError>>,
{
    wait_for_container_state(
        user_id,
        service_type,
        identifier,
        started,
        false,
        absent_action,
        observe,
    )
    .await
}

async fn wait_for_container_state<O, OF>(
    user_id: &str,
    service_type: ServiceType,
    identifier: &str,
    started: Instant,
    initial_starting_seen: bool,
    mut absent_action: AbsentAction<'_>,
    mut observe: O,
) -> Result<ObservedOutcome, AppError>
where
    O: FnMut() -> OF,
    OF: Future<Output = Result<AgentWorkloadObservation, AppError>>,
{
    let deadline = started + TOTAL_BUDGET;
    let absent_deadline = started + ABSENT_GRACE;
    let key = (
        service_type.container_family_key().to_owned(),
        identifier.to_owned(),
    );
    let mut starting_seen = initial_starting_seen;
    let mut cold_start = initial_starting_seen;
    let mut wake_attempted = false;
    let mut reobserve_now = false;

    loop {
        let observation = run_shared(key.clone(), deadline, &mut observe).await?;
        match observation {
            AgentWorkloadObservation::Running(info) => {
                return Ok(ObservedOutcome {
                    container: Some(project_observed_container(info, identifier)),
                    cold_start,
                });
            }
            AgentWorkloadObservation::Starting { .. } => {
                starting_seen = true;
                cold_start = true;
            }
            AgentWorkloadObservation::Terminal(info) => {
                return Ok(ObservedOutcome {
                    container: Some(project_observed_container(info, identifier)),
                    cold_start,
                });
            }
            AgentWorkloadObservation::Absent => {
                cold_start = true;
                // 唤醒只发生在「本次查询还没见过任何启动证据」的缺席上，不等宽限：
                // 没有任何创建在进行时，等待只是在拖延结果。
                if !wake_attempted
                    && !starting_seen
                    && let AbsentAction::Wake(wake) = &mut absent_action
                {
                    wake_attempted = true;
                    reobserve_now = true;
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    info!(
                        user_id,
                        ?service_type,
                        remaining = ?remaining,
                        "[POD_RESOURCES] Computer workload absent; waking it through the shared wake path"
                    );
                    (**wake)(remaining).await?;
                    starting_seen = true;
                }
                if !starting_seen && Instant::now() >= absent_deadline {
                    return Ok(ObservedOutcome {
                        container: None,
                        cold_start,
                    });
                }
            }
        }

        let now = Instant::now();
        if now >= deadline {
            warn!(
                user_id,
                ?service_type,
                elapsed = ?started.elapsed(),
                "[POD_RESOURCES] cold-start wait budget exhausted"
            );
            return Err(not_ready("Container is still starting; retry shortly"));
        }
        if reobserve_now {
            // 唤醒返回时容器已经 Running，不必再等一个轮询间隔。
            reobserve_now = false;
            continue;
        }
        let sleep = POLL_INTERVAL.min(deadline.saturating_duration_since(now));
        debug!(
            user_id,
            ?service_type,
            starting_seen,
            "[POD_RESOURCES] waiting for Computer container startup"
        );
        tokio::time::sleep(sleep).await;
    }
}

#[cfg(test)]
async fn wait_for_grpc_address(addr: &str, deadline: Instant) -> Result<(), AppError> {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(not_ready(
                "Container is running but its management address is not ready",
            ));
        }
        let remaining = deadline.saturating_duration_since(now);
        let connected = tokio::time::timeout(
            POLL_INTERVAL.min(remaining),
            tokio::net::TcpStream::connect(addr),
        )
        .await;
        if matches!(connected, Ok(Ok(_))) {
            return Ok(());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(not_ready(
                "Container is running but its management address is not ready",
            ));
        }
        tokio::time::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(now))).await;
    }
}

fn project_observed_container(
    info: container_runtime_api::RuntimeContainerInfo,
    identifier: &str,
) -> ContainerBasicInfo {
    ContainerBasicInfo {
        container_id: info.container_id,
        container_name: info.container_name,
        container_ip: info.container_ip,
        internal_port: 0,
        external_port: 0,
        project_id: info.project_id.unwrap_or_else(|| identifier.to_owned()),
        status: String::from(info.status),
        created_at: info.created_at,
        service_url: String::new(),
        workload_uid: info.workload_uid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn flight_key(identifier: &str) -> WorkloadKey {
        (
            ServiceType::ComputerAgentRunner
                .container_family_key()
                .to_owned(),
            identifier.to_owned(),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_requests_share_one_cold_start_observation() {
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Instant::now();
        let deadline = started + TOTAL_BUDGET;
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let key = flight_key("shared-cold-start");
            let calls = calls.clone();
            tasks.push(tokio::spawn(async move {
                run_shared(key, deadline, || async {
                    calls.fetch_add(1, Ordering::SeqCst);
                    // 占满总预算的大部分：跟随 TOTAL_BUDGET，预算调整后仍然成立。
                    tokio::time::sleep(TOTAL_BUDGET - Duration::from_secs(1)).await;
                    Ok(AgentWorkloadObservation::Running(runtime_info(
                        "shared-container",
                    )))
                })
                .await
            }));
        }
        for task in tasks {
            let outcome = task.await.unwrap().unwrap();
            assert!(matches!(
                outcome,
                AgentWorkloadObservation::Running(info)
                    if info.container_id == "shared-container"
            ));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(started.elapsed(), TOTAL_BUDGET - Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn later_follower_survives_an_earlier_leaders_retryable_timeout() {
        let key = flight_key("different-deadlines");
        let started = Instant::now();
        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());
        let leader_calls = calls.clone();
        let leader_entered = entered.clone();
        let leader = tokio::spawn(async move {
            run_shared(key, started + Duration::from_secs(1), || async {
                if leader_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    leader_entered.notify_one();
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    return Err(not_ready("leader observation timed out"));
                }
                Ok(AgentWorkloadObservation::Running(runtime_info(
                    "follower-container",
                )))
            })
            .await
        });
        entered.notified().await;

        let follower_calls = calls.clone();
        let follower = tokio::spawn(async move {
            run_shared(
                flight_key("different-deadlines"),
                started + Duration::from_secs(3),
                || async {
                    follower_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(AgentWorkloadObservation::Running(runtime_info(
                        "follower-container",
                    )))
                },
            )
            .await
        });
        tokio::task::yield_now().await;
        assert!(leader.await.unwrap().is_err());
        let outcome = follower.await.unwrap().unwrap();
        assert!(matches!(
            outcome,
            AgentWorkloadObservation::Running(info)
                if info.container_id == "follower-container"
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn follower_keeps_leader_retryable_error_when_both_deadlines_arrive() {
        let key = flight_key("shared-deadline-error");
        let started = Instant::now();
        let deadline = started + Duration::from_secs(1);
        let entered = Arc::new(tokio::sync::Notify::new());
        let leader_entered = entered.clone();
        let leader = tokio::spawn(async move {
            run_shared(key, deadline, || async {
                leader_entered.notify_one();
                tokio::time::sleep(Duration::from_secs(1)).await;
                Err(not_ready("leader specific observation timeout"))
            })
            .await
        });
        entered.notified().await;
        let follower = tokio::spawn(async move {
            run_shared(flight_key("shared-deadline-error"), deadline, || async {
                Ok(AgentWorkloadObservation::Absent)
            })
            .await
        });
        tokio::task::yield_now().await;
        assert!(leader.await.unwrap().is_err());
        let error = follower.await.unwrap().unwrap_err();
        let response = error.into_http_result::<()>("en-US");
        assert_eq!(response.code, error_codes::ERR_CONTAINER_ADDRESS_NOT_READY);
        assert_eq!(response.message, "leader specific observation timeout");
    }

    #[tokio::test(start_paused = true)]
    async fn follower_timeout_does_not_cancel_the_shared_leader() {
        let key = flight_key("follower-timeout");
        let started = Instant::now();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let leader_entered = entered.clone();
        let leader_release = release.clone();
        let leader = tokio::spawn(async move {
            run_shared(key, started + Duration::from_secs(5), || async {
                leader_entered.notify_one();
                leader_release.notified().await;
                Ok(AgentWorkloadObservation::Running(runtime_info(
                    "leader-container",
                )))
            })
            .await
        });
        entered.notified().await;
        let follower = tokio::spawn(async move {
            run_shared(
                flight_key("follower-timeout"),
                started + Duration::from_secs(1),
                || async { Ok(AgentWorkloadObservation::Absent) },
            )
            .await
        });
        assert!(follower.await.unwrap().is_err());
        release.notify_one();
        let outcome = leader.await.unwrap().unwrap();
        assert!(matches!(
            outcome,
            AgentWorkloadObservation::Running(info)
                if info.container_id == "leader-container"
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn follower_preserves_the_original_error_contract() {
        let key = flight_key("shared-error");
        let deadline = Instant::now() + TOTAL_BUDGET;
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let leader_entered = entered.clone();
        let leader_release = release.clone();
        let leader = tokio::spawn(async move {
            run_shared(key, deadline, || async {
                leader_entered.notify_one();
                leader_release.notified().await;
                Err(AppError::Structured(Box::new(
                    shared_types::StructuredErrorDetail {
                        code: error_codes::ERR_CONFLICT.into(),
                        internal_message: Some("controlled conflict".into()),
                        i18n_key: Some("test.conflict".into()),
                        operation_id: Some("original-operation".into()),
                        blocker: None,
                        error_detail: Some(
                            ErrorDetail::new(
                                error_codes::ERR_CONFLICT,
                                "test.stage",
                                "controlled detail",
                            )
                            .with_retryable(false),
                        ),
                        operation_in_progress_data: None,
                    },
                )))
            })
            .await
        });
        entered.notified().await;
        let follower = tokio::spawn(async move {
            run_shared(flight_key("shared-error"), deadline, || async {
                Ok(AgentWorkloadObservation::Absent)
            })
            .await
        });
        tokio::task::yield_now().await;
        release.notify_one();
        let leader_error = leader.await.unwrap().unwrap_err();
        let follower_error = follower.await.unwrap().unwrap_err();
        match (&leader_error, &follower_error) {
            (AppError::Structured(leader), AppError::Structured(follower)) => {
                assert_eq!(follower.code, leader.code);
                assert_eq!(follower.internal_message, leader.internal_message);
                assert_eq!(follower.i18n_key, leader.i18n_key);
                assert_eq!(follower.operation_id, leader.operation_id);
                assert_eq!(follower.blocker, leader.blocker);
                assert_eq!(follower.error_detail, leader.error_detail);
                assert_eq!(
                    follower.operation_in_progress_data,
                    leader.operation_in_progress_data
                );
            }
            _ => panic!("structured errors expected"),
        }
        let leader = leader_error.into_http_result::<()>("en-US");
        let follower = follower_error.into_http_result::<()>("en-US");
        assert_eq!(follower.code, leader.code);
        assert_eq!(follower.message, leader.message);
        assert_eq!(follower.operation_id, leader.operation_id);
        assert_eq!(follower.error_detail, leader.error_detail);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_leader_is_replaced_without_losing_the_follower() {
        let key = flight_key("cancelled-leader");
        let deadline = Instant::now() + TOTAL_BUDGET;
        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());
        let leader_calls = calls.clone();
        let leader_entered = entered.clone();
        let leader = tokio::spawn(async move {
            run_shared(key, deadline, || async {
                if leader_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    leader_entered.notify_one();
                    std::future::pending::<()>().await;
                }
                Ok(AgentWorkloadObservation::Running(runtime_info(
                    "replacement-container",
                )))
            })
            .await
        });
        entered.notified().await;

        let follower_calls = calls.clone();
        let follower = tokio::spawn(async move {
            run_shared(flight_key("cancelled-leader"), deadline, || async {
                follower_calls.fetch_add(1, Ordering::SeqCst);
                Ok(AgentWorkloadObservation::Running(runtime_info(
                    "replacement-container",
                )))
            })
            .await
        });
        tokio::task::yield_now().await;
        leader.abort();
        drop(leader.await);
        let outcome = follower.await.unwrap().unwrap();
        assert!(matches!(
            outcome,
            AgentWorkloadObservation::Running(info)
                if info.container_id == "replacement-container"
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    fn observed_outcome(container_id: &str, cold_start: bool) -> ObservedOutcome {
        ObservedOutcome {
            container: Some(project_observed_container(
                runtime_info(container_id),
                "test-user",
            )),
            cold_start,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn management_service_projection_precedes_cold_start_dial() {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let projected = events.clone();
        let dialed = events.clone();
        let current = project_observed_container(runtime_info("container-a"), "test-user");
        let verified = current.clone();
        let result = settle_observation(
            observed_outcome("container-a", true),
            Instant::now() + TOTAL_BUDGET,
            |_| async { panic!("stable identity must not reobserve") },
            move || {
                let verified = verified.clone();
                async move { Ok(Some(verified)) }
            },
            move || {
                projected.lock().unwrap().push("project");
                let current = current.clone();
                async move { Ok(Some(current)) }
            },
            move |_| {
                dialed.lock().unwrap().push("dial");
                async { Ok(true) }
            },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.container_id, "container-a");
        assert_eq!(*events.lock().unwrap(), vec!["project", "dial"]);
    }

    #[tokio::test(start_paused = true)]
    async fn identity_change_reobserves_and_returns_the_replacement() {
        let observations = Arc::new(std::sync::Mutex::new(VecDeque::from([observed_outcome(
            "container-b",
            false,
        )])));
        let projection_calls = Arc::new(AtomicUsize::new(0));
        let current = project_observed_container(runtime_info("container-b"), "test-user");
        let result = settle_observation(
            observed_outcome("container-a", false),
            Instant::now() + TOTAL_BUDGET,
            move |_| {
                let next = observations.lock().unwrap().pop_front().unwrap();
                async move { Ok(next) }
            },
            || async { panic!("cold_start=false must not verify during dial") },
            {
                let calls = projection_calls.clone();
                let current = current.clone();
                move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let current = current.clone();
                    async move { Ok(Some(current)) }
                }
            },
            |_| async { panic!("replacement must be authoritatively reobserved") },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.container_id, "container-b");
        assert_eq!(projection_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn already_running_projection_keeps_the_original_degraded_path() {
        let current = project_observed_container(runtime_info("container-a"), "test-user");
        let result = settle_observation(
            observed_outcome("container-a", false),
            Instant::now() + TOTAL_BUDGET,
            |_| async { panic!("stable identity must not reobserve") },
            || async { panic!("cold_start=false must not verify during dial") },
            move || {
                let current = current.clone();
                async move { Ok(Some(current)) }
            },
            |_| async { panic!("already-running workloads must not wait for dialing") },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.container_id, "container-a");
    }

    #[tokio::test(start_paused = true)]
    async fn late_request_applies_its_own_absent_grace_to_shared_observations() {
        let ready = Arc::new(AtomicBool::new(false));
        let timer_ready = ready.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(6)).await;
            timer_ready.store(true, Ordering::SeqCst);
        });
        let first_ready = ready.clone();
        let first = tokio::spawn(async move {
            wait_for_container(
                "late-user",
                ServiceType::ComputerAgentRunner,
                "late-user",
                Instant::now(),
                AbsentAction::LeaveAbsent,
                move || {
                    let ready = first_ready.clone();
                    async move {
                        Ok(if ready.load(Ordering::SeqCst) {
                            AgentWorkloadObservation::Running(runtime_info("late-container"))
                        } else {
                            AgentWorkloadObservation::Absent
                        })
                    }
                },
            )
            .await
        });
        tokio::time::sleep(Duration::from_secs(4)).await;
        let second_started = Instant::now();
        let second_ready = ready.clone();
        let second = wait_for_container(
            "late-user",
            ServiceType::ComputerAgentRunner,
            "late-user",
            second_started,
            AbsentAction::LeaveAbsent,
            move || {
                let ready = second_ready.clone();
                async move {
                    Ok(if ready.load(Ordering::SeqCst) {
                        AgentWorkloadObservation::Running(runtime_info("late-container"))
                    } else {
                        AgentWorkloadObservation::Absent
                    })
                }
            },
        )
        .await
        .unwrap();
        assert!(first.await.unwrap().unwrap().container.is_none());
        assert_eq!(second.container.unwrap().container_id, "late-container");
        assert!(second_started.elapsed() >= Duration::from_secs(2));
        assert!(second_started.elapsed() <= Duration::from_millis(2250));
    }

    #[tokio::test(start_paused = true)]
    async fn late_request_with_no_container_still_waits_its_full_grace() {
        let first_started = Instant::now();
        let first = tokio::spawn(async move {
            wait_for_container(
                "never-user",
                ServiceType::ComputerAgentRunner,
                "never-user",
                first_started,
                AbsentAction::LeaveAbsent,
                || async { Ok(AgentWorkloadObservation::Absent) },
            )
            .await
        });
        tokio::time::sleep(Duration::from_secs(4)).await;
        let second_started = Instant::now();
        let second = wait_for_container(
            "never-user",
            ServiceType::ComputerAgentRunner,
            "never-user",
            second_started,
            AbsentAction::LeaveAbsent,
            || async { Ok(AgentWorkloadObservation::Absent) },
        )
        .await
        .unwrap();
        assert!(first.await.unwrap().unwrap().container.is_none());
        assert!(second.container.is_none());
        assert_eq!(second_started.elapsed(), ABSENT_GRACE);
    }

    #[tokio::test(start_paused = true)]
    async fn recovering_reobservation_does_not_reset_starting_state() {
        let observations = Arc::new(std::sync::Mutex::new(VecDeque::from(
            (0..24)
                .map(|_| AgentWorkloadObservation::Absent)
                .chain(std::iter::once(AgentWorkloadObservation::Running(
                    runtime_info("recovered-after-absence"),
                )))
                .collect::<Vec<_>>(),
        )));
        let outcome = wait_for_container_state(
            "recovering-user",
            ServiceType::ComputerAgentRunner,
            "recovering-user",
            Instant::now(),
            true,
            AbsentAction::LeaveAbsent,
            move || {
                let next = observations.lock().unwrap().pop_front().unwrap();
                async move { Ok(next) }
            },
        )
        .await
        .unwrap();
        assert_eq!(
            outcome.container.unwrap().container_id,
            "recovered-after-absence"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn starting_state_survives_transient_absence() {
        let observations = Arc::new(std::sync::Mutex::new(VecDeque::from([
            AgentWorkloadObservation::Starting { workload_uid: None },
            AgentWorkloadObservation::Absent,
            AgentWorkloadObservation::Running(runtime_info("recovered-container")),
        ])));
        let outcome = wait_for_container(
            "recovering-user",
            ServiceType::ComputerAgentRunner,
            "recovering-user",
            Instant::now(),
            AbsentAction::LeaveAbsent,
            move || {
                let next = observations.lock().unwrap().pop_front().unwrap();
                async move { Ok(next) }
            },
        )
        .await
        .unwrap();
        assert_eq!(
            outcome.container.unwrap().container_id,
            "recovered-container"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dial_reobserves_and_switches_to_the_replacement() {
        let current_a = project_observed_container(runtime_info("container-a"), "test-user");
        let current_b = project_observed_container(runtime_info("container-b"), "test-user");
        let locate_calls = Arc::new(AtomicUsize::new(0));
        let probe_calls = Arc::new(AtomicUsize::new(0));
        let verified = current_b.clone();
        let probe_counter = probe_calls.clone();
        let result = settle_observation(
            observed_outcome("container-a", true),
            Instant::now() + TOTAL_BUDGET,
            |_| async { panic!("dial verification should surface the replacement directly") },
            move || {
                let verified = verified.clone();
                async move { Ok(Some(verified)) }
            },
            {
                let locate_calls = locate_calls.clone();
                move || {
                    let call = locate_calls.fetch_add(1, Ordering::SeqCst);
                    let current = if call == 0 {
                        current_a.clone()
                    } else {
                        current_b.clone()
                    };
                    async move { Ok(Some(current)) }
                }
            },
            move |_| {
                probe_counter.fetch_add(1, Ordering::SeqCst);
                async { Ok(true) }
            },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.container_id, "container-b");
        assert_eq!(probe_calls.load(Ordering::SeqCst), 2);
        assert_eq!(locate_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn absent_workload_waits_five_seconds_then_is_missing() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let started = Instant::now();
        let result = wait_for_container(
            "absent-user",
            ServiceType::ComputerAgentRunner,
            "absent-user",
            started,
            AbsentAction::LeaveAbsent,
            move || {
                observed.fetch_add(1, Ordering::SeqCst);
                async { Ok(AgentWorkloadObservation::Absent) }
            },
        )
        .await;
        let outcome = result.unwrap();
        assert!(outcome.container.is_none());
        assert!(outcome.cold_start);
        assert_eq!(started.elapsed(), ABSENT_GRACE);
        assert_eq!(calls.load(Ordering::SeqCst), 21);
    }

    #[tokio::test(start_paused = true)]
    async fn starting_workload_waits_past_absent_grace_until_running() {
        let observations = Arc::new(std::sync::Mutex::new(VecDeque::from(
            (0..24)
                .map(|_| AgentWorkloadObservation::Starting { workload_uid: None })
                .chain(std::iter::once(AgentWorkloadObservation::Running(
                    runtime_info("ready-container"),
                )))
                .collect::<Vec<_>>(),
        )));
        let started = Instant::now();
        let result = wait_for_container(
            "starting-user",
            ServiceType::ComputerAgentRunner,
            "starting-user",
            started,
            AbsentAction::LeaveAbsent,
            move || {
                let next = observations
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("scripted observation");
                async move { Ok(next) }
            },
        )
        .await
        .unwrap();
        let ObservedOutcome {
            container: Some(result),
            cold_start,
        } = result
        else {
            panic!("running container expected");
        };
        assert!(cold_start);
        assert_eq!(result.container_id, "ready-container");
        assert_eq!(result.workload_uid.as_deref(), Some("workload-uid"));
        assert_eq!(started.elapsed(), Duration::from_secs(6));
    }

    #[tokio::test(start_paused = true)]
    async fn already_running_workload_does_not_enter_cold_start_wait() {
        let outcome = wait_for_container(
            "running-user",
            ServiceType::ComputerAgentRunner,
            "running-user",
            Instant::now(),
            AbsentAction::LeaveAbsent,
            || async {
                Ok(AgentWorkloadObservation::Running(runtime_info(
                    "running-container",
                )))
            },
        )
        .await
        .unwrap();
        assert!(!outcome.cold_start);
        assert_eq!(outcome.container.unwrap().container_id, "running-container");
    }

    #[tokio::test(start_paused = true)]
    async fn starting_workload_uses_total_budget_and_returns_retryable_not_ready() {
        let started = Instant::now();
        let error = wait_for_container(
            "slow-user",
            ServiceType::ComputerAgentRunner,
            "slow-user",
            started,
            AbsentAction::LeaveAbsent,
            || async { Ok(AgentWorkloadObservation::Starting { workload_uid: None }) },
        )
        .await
        .unwrap_err();
        assert_eq!(started.elapsed(), TOTAL_BUDGET);
        let response = error.into_http_result::<()>("en-US");
        assert_eq!(response.code, error_codes::ERR_CONTAINER_ADDRESS_NOT_READY);
        assert!(response.error_detail.unwrap().retryable);
    }

    #[tokio::test(start_paused = true)]
    async fn shared_leader_is_bounded_by_its_own_deadline() {
        let started = Instant::now();
        let error = run_shared(
            flight_key("leader-deadline"),
            started + Duration::from_secs(1),
            || async {
                tokio::time::sleep(Duration::from_secs(2)).await;
                Ok(AgentWorkloadObservation::Running(runtime_info("too-late")))
            },
        )
        .await
        .unwrap_err();
        assert_eq!(started.elapsed(), Duration::from_secs(1));
        assert_eq!(
            error.into_http_result::<()>("en-US").code,
            error_codes::ERR_CONTAINER_ADDRESS_NOT_READY
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_observation_is_bounded_by_total_deadline() {
        let started = Instant::now();
        let error = wait_for_container(
            "stalled-user",
            ServiceType::ComputerAgentRunner,
            "stalled-user",
            started,
            AbsentAction::LeaveAbsent,
            || async {
                tokio::time::sleep(TOTAL_BUDGET + Duration::from_secs(1)).await;
                Ok(AgentWorkloadObservation::Absent)
            },
        )
        .await
        .unwrap_err();
        assert_eq!(started.elapsed(), TOTAL_BUDGET);
        assert_eq!(
            error.into_http_result::<()>("en-US").code,
            error_codes::ERR_CONTAINER_ADDRESS_NOT_READY
        );
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_observation_is_projected_without_another_lookup() {
        let result = wait_for_container(
            "terminal-user",
            ServiceType::ComputerAgentRunner,
            "terminal-user",
            Instant::now(),
            AbsentAction::LeaveAbsent,
            || async {
                let mut info = runtime_info("terminal-container");
                info.status = container_runtime_api::ContainerRuntimeStatus::Failed;
                Ok(AgentWorkloadObservation::Terminal(info))
            },
        )
        .await
        .unwrap();
        let result = result.container.unwrap();
        assert_eq!(result.container_id, "terminal-container");
        assert_eq!(result.status, "failed");
    }

    #[tokio::test(start_paused = true)]
    async fn observation_failure_is_not_retried_as_absence() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let started = Instant::now();
        let result = wait_for_container(
            "error-user",
            ServiceType::ComputerAgentRunner,
            "error-user",
            started,
            AbsentAction::LeaveAbsent,
            move || {
                observed.fetch_add(1, Ordering::SeqCst);
                async {
                    Err(AppError::internal_server_error(
                        "controlled observation failure",
                    ))
                }
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    fn runtime_info(container_id: &str) -> container_runtime_api::RuntimeContainerInfo {
        container_runtime_api::RuntimeContainerInfo {
            container_id: container_id.to_owned(),
            container_name: format!("computer-{container_id}"),
            container_ip: "192.0.2.10".into(),
            status: container_runtime_api::ContainerRuntimeStatus::Running,
            created_at: chrono::Utc::now(),
            env_vars: None,
            service_type: Some(ServiceType::ComputerAgentRunner),
            project_id: None,
            user_id: Some("test-user".into()),
            pod_id: None,
            app_id: None,
            workload_uid: Some("workload-uid".into()),
        }
    }

    #[tokio::test]
    async fn management_address_wait_succeeds_when_the_port_is_listening() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        wait_for_grpc_address(&addr, Instant::now() + Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn management_address_wait_is_bounded_when_nothing_listens() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        drop(listener);
        let started = Instant::now();
        let error = wait_for_grpc_address(&addr, started + Duration::from_millis(500))
            .await
            .unwrap_err();
        assert_eq!(started.elapsed(), Duration::from_millis(500));
        assert_eq!(
            error.into_http_result::<()>("en-US").code,
            error_codes::ERR_CONTAINER_ADDRESS_NOT_READY
        );
    }

    #[test]
    fn cached_projection_identity_requires_both_physical_and_workload_uid() {
        let observed = project_observed_container(runtime_info("new-pod"), "user");
        let mut current = observed.clone();
        assert!(same_workload_identity(&observed, &current));
        current.workload_uid = Some("old-workload".into());
        assert!(!same_workload_identity(&observed, &current));
        current.container_id = "old-pod".into();
        assert!(!same_workload_identity(&observed, &current));
        let mut same_id_stale_ip = observed.clone();
        same_id_stale_ip.container_ip = "192.0.2.99".into();
        assert!(!same_workload_identity(&observed, &same_id_stale_ip));
    }

    #[test]
    fn projection_mismatch_reobserves_before_accepting_a_replacement() {
        let observed = project_observed_container(runtime_info("container-a"), "user");
        let replacement = project_observed_container(runtime_info("container-b"), "user");
        let mut last_mismatch = None;
        assert!(matches!(
            decide_projection(
                observed.clone(),
                Some(replacement.clone()),
                &mut last_mismatch
            ),
            ProjectionDecision::Reobserve
        ));
        assert!(last_mismatch.is_some());

        // If authoritative observation still returns A while the projection
        // remains B, B is a stale cache and must not replace A.
        assert!(matches!(
            decide_projection(observed.clone(), Some(replacement), &mut last_mismatch),
            ProjectionDecision::AcceptObserved(value) if value.container_id == "container-a"
        ));
    }

    #[test]
    fn projection_accepts_a_new_authoritative_generation() {
        let observed = project_observed_container(runtime_info("container-a"), "user");
        let replacement = project_observed_container(runtime_info("container-b"), "user");
        let mut last_mismatch = None;
        assert!(matches!(
            decide_projection(replacement.clone(), Some(replacement.clone()), &mut last_mismatch),
            ProjectionDecision::Accept(value) if value.container_id == "container-b"
        ));

        let mut terminal = observed.clone();
        terminal.status = "failed".into();
        assert!(matches!(
            decide_projection(observed, Some(terminal), &mut last_mismatch),
            ProjectionDecision::Reobserve
        ));
    }

    #[test]
    fn flight_error_restore_preserves_absent_internal_message_and_i18n_key() {
        let original = AppError::with_i18n_key(error_codes::ERR_CONFLICT, "test.conflict");
        let restored = restore_flight_error(flight_error(&original));
        match (original, restored) {
            (AppError::Structured(original), AppError::Structured(restored)) => {
                assert_eq!(restored.internal_message, original.internal_message);
                assert_eq!(restored.i18n_key, original.i18n_key);
            }
            _ => panic!("structured errors expected"),
        }
    }

    #[test]
    fn readiness_error_is_retryable_and_not_missing() {
        let error = not_ready("Container is still starting; retry shortly");
        let response = error.into_http_result::<()>("en-US");
        assert_eq!(response.code, error_codes::ERR_CONTAINER_ADDRESS_NOT_READY);
        assert!(response.error_detail.unwrap().retryable);
    }

    // ── 自动唤醒：缺席的 computer-agent-runner 先经共享唤醒路径拉起，不再白等宽限 ──

    /// 唤醒钩子的脚本桩：记下次数与每次拿到的预算，翻转「已唤醒」标记，或按给定
    /// 错误失败（至多失败一次）。
    fn scripted_wake(
        calls: Arc<AtomicUsize>,
        budgets: Arc<std::sync::Mutex<Vec<Duration>>>,
        woken: Arc<AtomicBool>,
        fail_with: Option<AppError>,
    ) -> WakeHook<'static> {
        let mut fail_with = fail_with;
        Box::new(
            move |budget: Duration| -> BoxFuture<'static, Result<(), AppError>> {
                let calls = calls.clone();
                let budgets = budgets.clone();
                let woken = woken.clone();
                let fail_with = fail_with.take();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    budgets.lock().unwrap().push(budget);
                    match fail_with {
                        Some(error) => Err(error),
                        None => {
                            woken.store(true, Ordering::SeqCst);
                            Ok(())
                        }
                    }
                })
            },
        )
    }

    fn wake_counters() -> (
        Arc<AtomicUsize>,
        Arc<std::sync::Mutex<Vec<Duration>>>,
        Arc<AtomicBool>,
    ) {
        (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(std::sync::Mutex::new(Vec::new())),
            Arc::new(AtomicBool::new(false)),
        )
    }

    /// 反例：容器缺席且没有任何创建在进行。改动前这里会空等 5 秒宽限后报 404；
    /// 现在首次缺席就唤醒，随后按冷启动等待就绪。
    #[tokio::test(start_paused = true)]
    async fn an_absent_computer_agent_is_woken_at_once_then_follows_the_cold_start_wait() {
        let (wake_calls, budgets, woken) = wake_counters();
        let wake = scripted_wake(wake_calls.clone(), budgets.clone(), woken.clone(), None);
        let starting_polls = Arc::new(AtomicUsize::new(0));
        let started = Instant::now();
        let outcome = wait_for_container(
            "cold-user",
            ServiceType::ComputerAgentRunner,
            "cold-user",
            started,
            AbsentAction::Wake(wake),
            {
                let woken = woken.clone();
                let starting_polls = starting_polls.clone();
                move || {
                    let woken = woken.clone();
                    let starting_polls = starting_polls.clone();
                    async move {
                        Ok(if !woken.load(Ordering::SeqCst) {
                            AgentWorkloadObservation::Absent
                        } else if starting_polls.fetch_add(1, Ordering::SeqCst) < 2 {
                            AgentWorkloadObservation::Starting { workload_uid: None }
                        } else {
                            AgentWorkloadObservation::Running(runtime_info("ready-container"))
                        })
                    }
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(wake_calls.load(Ordering::SeqCst), 1, "exactly one wake");
        assert_eq!(*budgets.lock().unwrap(), vec![TOTAL_BUDGET]);
        let ObservedOutcome {
            container: Some(container),
            cold_start: true,
        } = outcome
        else {
            panic!("the woken container is expected as a cold start");
        };
        assert_eq!(container.container_id, "ready-container");
        // t=0 缺席→唤醒→立即重观测（Starting）；之后两次 250ms 轮询到 Running。
        assert_eq!(
            started.elapsed(),
            Duration::from_millis(500),
            "no absent grace is paid before the wake"
        );
    }

    /// 唤醒被拒（如限额未配置）：错误原样结束查询，不当作缺席继续轮询。
    #[tokio::test(start_paused = true)]
    async fn a_rejected_wake_ends_the_query_with_its_error() {
        let (wake_calls, budgets, woken) = wake_counters();
        let wake = scripted_wake(
            wake_calls.clone(),
            budgets.clone(),
            woken.clone(),
            Some(AppError::validation_error(
                "K8s mode requires resource_limits for service ComputerAgentRunner",
            )),
        );
        let observe_calls = Arc::new(AtomicUsize::new(0));
        let started = Instant::now();
        let error = wait_for_container(
            "rejected-user",
            ServiceType::ComputerAgentRunner,
            "rejected-user",
            started,
            AbsentAction::Wake(wake),
            {
                let observe_calls = observe_calls.clone();
                move || {
                    let observe_calls = observe_calls.clone();
                    async move {
                        observe_calls.fetch_add(1, Ordering::SeqCst);
                        Ok(AgentWorkloadObservation::Absent)
                    }
                }
            },
        )
        .await
        .unwrap_err();

        assert_eq!(
            error.into_http_result::<()>("en-US").code,
            error_codes::ERR_VALIDATION
        );
        assert_eq!(wake_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            observe_calls.load(Ordering::SeqCst),
            1,
            "a rejected wake is not retried as absence"
        );
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    /// 反例：唤醒之后容器仍然缺席——不能再次唤醒（否则遇到立即消失的容器会反复
    /// 创建直到预算用尽）；按启动中处理直到总预算，返回可重试的未就绪。
    #[tokio::test(start_paused = true)]
    async fn an_absence_after_the_wake_never_starts_a_second_one() {
        let (wake_calls, budgets, woken) = wake_counters();
        let wake = scripted_wake(wake_calls.clone(), budgets, woken, None);
        let started = Instant::now();
        let error = wait_for_container(
            "gone-user",
            ServiceType::ComputerAgentRunner,
            "gone-user",
            started,
            AbsentAction::Wake(wake),
            || async { Ok(AgentWorkloadObservation::Absent) },
        )
        .await
        .unwrap_err();

        assert_eq!(wake_calls.load(Ordering::SeqCst), 1);
        assert_eq!(started.elapsed(), TOTAL_BUDGET);
        let response = error.into_http_result::<()>("en-US");
        assert_eq!(response.code, error_codes::ERR_CONTAINER_ADDRESS_NOT_READY);
        assert!(response.error_detail.unwrap().retryable);
    }

    /// 反例：本次查询已经见过「启动中」，此后的缺席意味着容器被停掉或回收。
    /// 这里唤醒会让停止对并发的查询失效。
    #[tokio::test(start_paused = true)]
    async fn an_absence_after_startup_was_seen_is_not_woken() {
        let (wake_calls, budgets, woken) = wake_counters();
        let wake = scripted_wake(wake_calls.clone(), budgets, woken, None);
        let observations = Arc::new(std::sync::Mutex::new(VecDeque::from([
            AgentWorkloadObservation::Starting { workload_uid: None },
            AgentWorkloadObservation::Starting { workload_uid: None },
        ])));
        let started = Instant::now();
        let error = wait_for_container(
            "stopped-user",
            ServiceType::ComputerAgentRunner,
            "stopped-user",
            started,
            AbsentAction::Wake(wake),
            {
                let observations = observations.clone();
                move || {
                    let next = observations
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or(AgentWorkloadObservation::Absent);
                    async move { Ok(next) }
                }
            },
        )
        .await
        .unwrap_err();

        assert_eq!(
            wake_calls.load(Ordering::SeqCst),
            0,
            "a workload that vanished after startup evidence is not re-created"
        );
        assert_eq!(started.elapsed(), TOTAL_BUDGET);
        assert_eq!(
            error.into_http_result::<()>("en-US").code,
            error_codes::ERR_CONTAINER_ADDRESS_NOT_READY
        );
    }

    /// 不走唤醒的目标保留原行为：缺席等满宽限后报告不存在。
    #[tokio::test(start_paused = true)]
    async fn a_read_only_target_keeps_the_absent_grace_and_reports_missing() {
        let started = Instant::now();
        let outcome = wait_for_container(
            "read-only-user",
            ServiceType::ComputerNormalProject,
            "read-only-user",
            started,
            AbsentAction::LeaveAbsent,
            || async { Ok(AgentWorkloadObservation::Absent) },
        )
        .await
        .unwrap();
        assert!(outcome.container.is_none());
        assert_eq!(started.elapsed(), ABSENT_GRACE);
    }

    /// 只有按 user_id 定位的 computer-agent-runner 唤醒；新增容器族必须在这里表态。
    #[test]
    fn only_the_user_scoped_computer_agent_runner_wakes() {
        assert_eq!(
            wake_policy(ServiceType::ComputerAgentRunner),
            WakePolicy::Wake
        );
        for other in [
            ServiceType::ComputerNormalProject,
            ServiceType::WebAgentRunner,
            ServiceType::Userapp,
            ServiceType::UserappBuilder,
        ] {
            assert_eq!(
                wake_policy(other),
                WakePolicy::LeaveAbsent,
                "{other:?} must stay read-only"
            );
        }
    }
}
