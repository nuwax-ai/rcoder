//! 用户 Computer 容器的按需唤醒：没有会话上下文的入口（资源查询等）发现容器
//! 缺席时，经与 `/computer/pod/ensure`、流量转发层相同的真源把它拉起来。
//!
//! 三步与 [`crate::computer_forward::intercept`] 的 wake 一致：
//!
//! 1. 限额经 [`resource_limits::resolve_resource_limits_from_config`]（K8s 下该服务
//!    未配置即拒绝，不按内置默认常量创建）；请求入口带来的 `x-resource-*` 限额经
//!    `api_limits` 字段级覆盖配置默认值（与 `/pod/ensure` 同口径）；
//! 2. 创建经 [`ComputerContainerManager::ensure_container_for_user_with_type`]（幂等，
//!    同一工作负载在本进程内串行，已存在即复用；一次唤醒至多创建一次）；
//! 3. 成功后写内部唤醒登记（[`AppState::register_woken_computer_agent`]）。闲置回收
//!    只遍历登记表，没有这条登记的容器会一直运行到人工处理。
//!
//! 与请求生命周期解耦：发起方只在自己的预算内等结果，「ensure → 等就绪 → 登记」
//! 由本进程的后台任务做完。发起方超时、断连或被上游读超时打断时，若容器已经建出
//! 而登记还没写，留下的就是一个闲置回收看不见的常驻容器。同一工作负载的并发
//! 唤醒合流为一次后台执行。

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use container_runtime_api::AgentWorkloadObservation;
use shared_types::{
    AppError, ContainerBasicInfo, ErrorDetail, OperationInProgressData, ServiceResourceLimits,
    ServiceType, StructuredErrorDetail, UserAppOperationBlocker, error_codes,
};
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

use super::computer_container_manager::{ComputerContainerManager, ContainerCreateOptions};
use super::resource_limits::resolve_resource_limits_from_config;
use crate::app_state::AppState;

/// ensure 的准入预算用完时容器仍在启动：继续只读等待就绪的上限。
///
/// 预拉取未覆盖的节点上镜像冷拉取实测可达 2 分钟；这里留到 10 分钟，覆盖极端
/// 拉取与排期。超限即放弃登记并留 error 日志——此时容器若之后跑起来，不会进入
/// 闲置回收，需要按日志人工核对。
pub const WAKE_COMPLETION_BUDGET: Duration = Duration::from_secs(600);
/// 等待就绪期间工作负载持续缺席超过这个时长，视为已被停止或回收：唤醒放弃，
/// 不做第二次创建（停止必须对并发的唤醒生效）。
const ABSENCE_LIMIT: Duration = Duration::from_secs(5);
const OBSERVE_INTERVAL: Duration = Duration::from_millis(500);
/// 续活节流窗口：同一（用户, 容器, 物理代次）在此窗口内只刷新一次活跃时间。
pub const WAKE_TOUCH_INTERVAL: Duration = Duration::from_secs(60);
/// 续活节流表的容量上限（防用户海量时内存膨胀；超出后整体清理过期项）。
const WAKE_TOUCH_CAPACITY: usize = 16_384;

fn not_ready(message: &str) -> AppError {
    AppError::with_message(error_codes::ERR_CONTAINER_ADDRESS_NOT_READY, message).with_error_detail(
        ErrorDetail::new(
            error_codes::ERR_CONTAINER_ADDRESS_NOT_READY,
            "computer.wake",
            message,
        )
        .with_retryable(true),
    )
}

/// ensure 的「可重试未就绪」：准入预算内仍在启动/仍有别的创建在先。只有这一类
/// 错误值得继续只读等待——其余错误（配置、冲突、创建失败）原样返回。
fn is_retryable_not_ready(error: &AppError) -> bool {
    matches!(error, AppError::Structured(detail)
        if detail.code == error_codes::ERR_CONTAINER_ADDRESS_NOT_READY
            && detail.error_detail.as_ref().is_some_and(|detail| detail.retryable))
}

fn wake_without_result() -> AppError {
    not_ready("Computer agent wake ended without a result; retry shortly")
}

/// 唤醒失败的可克隆快照：结果要发给所有等待方，而 [`AppError`] 不可克隆。
/// 非 `Structured` 的错误按内部错误快照，原文放 `internal_message`。
#[derive(Clone, Debug)]
struct SharedFailure {
    code: String,
    internal_message: Option<String>,
    i18n_key: Option<String>,
    operation_id: Option<String>,
    blocker: Option<UserAppOperationBlocker>,
    error_detail: Option<ErrorDetail>,
    operation_in_progress_data: Option<OperationInProgressData>,
}

fn snapshot_failure(error: &AppError) -> SharedFailure {
    match error {
        AppError::Structured(detail) => SharedFailure {
            code: detail.code.clone(),
            internal_message: detail.internal_message.clone(),
            i18n_key: detail.i18n_key.clone(),
            operation_id: detail.operation_id.clone(),
            blocker: detail.blocker.clone(),
            error_detail: detail.error_detail.clone(),
            operation_in_progress_data: detail.operation_in_progress_data.clone(),
        },
        AppError::AnyhowError(_) | AppError::IoError(_) => SharedFailure {
            code: error_codes::ERR_INTERNAL_SERVER_ERROR.to_owned(),
            internal_message: Some(format!("{error:#}")),
            i18n_key: None,
            operation_id: None,
            blocker: None,
            error_detail: None,
            operation_in_progress_data: None,
        },
    }
}

fn restore_failure(failure: SharedFailure) -> AppError {
    AppError::Structured(Box::new(StructuredErrorDetail {
        code: failure.code,
        internal_message: failure.internal_message,
        i18n_key: failure.i18n_key,
        operation_id: failure.operation_id,
        blocker: failure.blocker,
        error_detail: failure.error_detail,
        operation_in_progress_data: failure.operation_in_progress_data,
    }))
}

/// 合流键：容器族 + 容器标识（与资源查询的观察合流同一口径）。
type WakeKey = (String, String);

type WakeOutcome = Result<ContainerBasicInfo, SharedFailure>;

struct WakeFlight {
    done: watch::Sender<Option<WakeOutcome>>,
}

/// 进行中的唤醒：键 → 后台任务的完成通道。任务发布结果后即移除，迟到的
/// 等待方仍能从已订阅的接收端读到结果；之后的新调用会开一次新的 ensure
/// （容器已在跑，ensure 幂等返回并补登记）。
static WAKE_FLIGHTS: LazyLock<Mutex<HashMap<WakeKey, Arc<WakeFlight>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn wake_key(user_id: &str) -> WakeKey {
    (
        ServiceType::ComputerAgentRunner
            .container_family_key()
            .to_owned(),
        user_id.to_owned(),
    )
}

fn wake_options(
    user_id: &str,
    resource_limits: Option<ServiceResourceLimits>,
) -> ContainerCreateOptions {
    ContainerCreateOptions {
        user_id: user_id.to_owned(),
        // ComputerAgentRunner 的容器标识只取 user_id（container_identifier）；
        // project_id 在此族无消费者，占位同值防御空串校验。
        project_id: user_id.to_owned(),
        resource_limits,
        pod_id: None,
        isolation_type: None,
        tenant_id: None,
        space_id: None,
        service_type: ServiceType::ComputerAgentRunner,
    }
}

fn retire_wake(key: &WakeKey, flight: &Arc<WakeFlight>) {
    let mut flights = WAKE_FLIGHTS.lock().unwrap_or_else(PoisonError::into_inner);
    if flights
        .get(key)
        .is_some_and(|current| Arc::ptr_eq(current, flight))
    {
        flights.remove(key);
    }
}

/// 加入进行中的唤醒，或开一次新的后台执行。返回的接收端在任务发布结果前保持
/// 未决。临界区内不 await，也不执行 I/O。
fn join_or_start_wake(
    state: &Arc<AppState>,
    user_id: &str,
    resource_limits: Option<ServiceResourceLimits>,
) -> watch::Receiver<Option<WakeOutcome>> {
    let key = wake_key(user_id);
    let mut flights = WAKE_FLIGHTS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(flight) = flights.get(&key) {
        return flight.done.subscribe();
    }
    let (done, _) = watch::channel(None);
    let flight = Arc::new(WakeFlight { done });
    let receiver = flight.done.subscribe();
    flights.insert(key.clone(), Arc::clone(&flight));
    drop(flights);

    let task_state = Arc::clone(state);
    let options = wake_options(user_id, resource_limits.clone());
    tokio::spawn(async move {
        let outcome = complete_wake(&task_state, &options, resource_limits).await;
        match &outcome {
            Ok(info) => info!(
                user_id = %options.user_id,
                container_id = %info.container_id,
                "[COMPUTER_WAKE] agent is running and registered for idle reclamation"
            ),
            Err(error) => error!(
                user_id = %options.user_id,
                error = %format!("{error:#}"),
                "[COMPUTER_WAKE] wake did not complete"
            ),
        }
        flight
            .done
            .send_replace(Some(outcome.map_err(|error| snapshot_failure(&error))));
        retire_wake(&key, &flight);
    });
    receiver
}

/// 解析唤醒所用限额：k8s_config 默认值 + 请求入口带来的 `x-resource-*`（api_limits 字段级优先）。
fn resolve_wake_limits(
    state: &AppState,
    api_limits: Option<ServiceResourceLimits>,
) -> Result<Option<ServiceResourceLimits>, AppError> {
    resolve_resource_limits_from_config(state, &ServiceType::ComputerAgentRunner, api_limits)
}

/// 唤醒用户的 Computer 容器，并在 `budget` 内等待它就绪并完成登记。
///
/// - `Ok(info)`：容器 Running 且已写入内部唤醒登记；
/// - `Err`：限额未配置（原样返回，创建之前拒绝）、ensure 的错误原样返回、
///   预算用尽为可重试的 `ERR_CONTAINER_ADDRESS_NOT_READY`——此时后台任务继续，
///   容器就绪后仍会登记，调用方按 retry 重试即可读到它。
///
/// `api_limits` 来自请求入口的 `x-resource-*` header（如资源查询的自动唤醒），字段级优先于
/// k8s_config 默认值。
pub async fn wake_computer_agent(
    state: &Arc<AppState>,
    user_id: &str,
    budget: Duration,
    api_limits: Option<ServiceResourceLimits>,
) -> Result<ContainerBasicInfo, AppError> {
    // 限额在发起之前解析：与 pod_handler 同口径 fail-fast，不配置就不创建。
    // 请求头带来的限额（api_limits）字段级优先于 k8s_config 默认值。
    let resource_limits = resolve_wake_limits(state, api_limits).map_err(|error| {
        error!(
            user_id,
            %error,
            "[COMPUTER_WAKE] computer-agent-runner 的 resource_limits 未配置, 拒绝唤醒"
        );
        error
    })?;
    let started = Instant::now();
    let mut receiver = join_or_start_wake(state, user_id, resource_limits);
    let outcome = tokio::time::timeout(budget, receiver.wait_for(|done| done.is_some())).await;
    match outcome {
        Ok(Ok(done)) => match &*done {
            Some(Ok(info)) => Ok(info.clone()),
            Some(Err(failure)) => {
                warn!(
                    user_id,
                    elapsed = ?started.elapsed(),
                    code = %failure.code,
                    "[COMPUTER_WAKE] wake failed"
                );
                Err(restore_failure(failure.clone()))
            }
            // wait_for 的谓词保证有值；发送端在未发布结果时被丢弃会落到这里。
            None => Err(wake_without_result()),
        },
        Ok(Err(_sender_dropped)) => {
            error!(
                user_id,
                "[COMPUTER_WAKE] wake task ended without publishing a result"
            );
            Err(wake_without_result())
        }
        Err(_elapsed) => {
            info!(
                user_id,
                budget = ?budget,
                "[COMPUTER_WAKE] wake budget exceeded; the agent keeps starting and registering in the background"
            );
            Err(not_ready("Computer agent is starting; retry shortly"))
        }
    }
}

/// 成功读到容器状态后刷新内部唤醒登记的活跃时间（每用户每容器代次每分钟至多一次）。
///
/// 只作用于内部唤醒登记：没有这条登记的容器（由真实会话登记的）返回 false、不受
/// 影响，也不会被这里新建登记。
pub fn touch_woken_computer_agent(
    state: &AppState,
    user_id: &str,
    container_id: &str,
    workload_uid: Option<&str>,
) {
    let key = format!("{user_id}\0{container_id}\0{workload_uid:?}");
    if !WAKE_TOUCH_THROTTLE.allow(&key, std::time::Instant::now()) {
        return;
    }
    if !state.touch_internal_wake_registration(user_id, container_id, workload_uid) {
        debug!(
            user_id,
            container_id, "[COMPUTER_WAKE] no internal wake registration to refresh"
        );
    }
}

/// 续活节流：同一键在一个窗口内只放行一次（进程内）。
#[derive(Default)]
pub(crate) struct WakeTouchThrottle {
    pub(crate) last: Mutex<HashMap<String, std::time::Instant>>,
}

impl WakeTouchThrottle {
    pub(crate) fn allow(&self, key: &str, now: std::time::Instant) -> bool {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(previous) = last.get(key)
            && now.duration_since(*previous) < WAKE_TOUCH_INTERVAL
        {
            return false;
        }
        if last.len() >= WAKE_TOUCH_CAPACITY {
            last.retain(|_, at| now.duration_since(*at) < WAKE_TOUCH_INTERVAL);
        }
        last.insert(key.to_string(), now);
        true
    }
}

static WAKE_TOUCH_THROTTLE: LazyLock<WakeTouchThrottle> = LazyLock::new(WakeTouchThrottle::default);

/// 等待就绪期间一次权威观察的归类。
#[derive(Debug, Clone)]
enum WakeProgress {
    /// 工作负载存在但尚未就绪（或管理投影还没跟上本次观察）。
    Starting,
    /// 就绪，且管理投影与观察到的物理容器一致。
    Running(ContainerBasicInfo),
    /// 工作负载不存在。
    Absent,
    /// 终态（Succeeded/Failed）。
    Terminal,
}

/// 后台任务里的完整唤醒：ensure（至多创建一次）→ 必要时只读等待就绪 → 登记。
async fn complete_wake(
    state: &AppState,
    options: &ContainerCreateOptions,
    resource_limits: Option<ServiceResourceLimits>,
) -> Result<ContainerBasicInfo, AppError> {
    let user_id = options.user_id.as_str();
    run_wake(
        user_id,
        || ComputerContainerManager::ensure_container_for_user_with_type(options, state.runtime()),
        || observe_running(state, user_id),
        |info| register_woken(state, user_id, resource_limits.clone(), info),
    )
    .await
}

/// 一次唤醒的执行规则（纯逻辑，闭包注入以便对着脚本验证）：
///
/// 1. ensure 成功 → 登记并返回；
/// 2. ensure 以「可重试未就绪」结束（准入预算内仍在启动）→ **只读**等待就绪，
///    不再创建；就绪后登记。等待期间工作负载持续缺席超过 [`ABSENCE_LIMIT`] 即
///    放弃（它被停掉了，重建会让停止失效），终态同样放弃；
/// 3. 其余 ensure 错误原样返回，不等待、不登记。
async fn run_wake<E, EF, O, OF, R, RF>(
    user_id: &str,
    mut ensure: E,
    mut observe_running: O,
    mut register: R,
) -> Result<ContainerBasicInfo, AppError>
where
    E: FnMut() -> EF,
    EF: Future<Output = Result<(ContainerBasicInfo, bool), AppError>>,
    O: FnMut() -> OF,
    OF: Future<Output = Result<WakeProgress, AppError>>,
    R: FnMut(ContainerBasicInfo) -> RF,
    RF: Future<Output = Result<(), AppError>>,
{
    let info = match ensure().await {
        Ok((info, _created)) => info,
        Err(error) if is_retryable_not_ready(&error) => {
            info!(
                user_id,
                %error,
                "[COMPUTER_WAKE] ensure ended while the agent is still starting; waiting read-only before registering"
            );
            wait_until_running(user_id, &mut observe_running).await?
        }
        Err(error) => return Err(error),
    };
    register(info.clone()).await?;
    Ok(info)
}

async fn wait_until_running<O, OF>(
    user_id: &str,
    observe_running: &mut O,
) -> Result<ContainerBasicInfo, AppError>
where
    O: FnMut() -> OF,
    OF: Future<Output = Result<WakeProgress, AppError>>,
{
    let deadline = Instant::now() + WAKE_COMPLETION_BUDGET;
    let mut absent_since: Option<Instant> = None;
    loop {
        match observe_running().await? {
            WakeProgress::Running(info) => return Ok(info),
            WakeProgress::Starting => absent_since = None,
            WakeProgress::Absent => {
                let since = *absent_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= ABSENCE_LIMIT {
                    warn!(
                        user_id,
                        "[COMPUTER_WAKE] agent disappeared while starting; giving up without a second creation"
                    );
                    return Err(AppError::with_message(
                        error_codes::ERR_CONTAINER_NOT_FOUND,
                        "Computer agent was removed while starting",
                    ));
                }
            }
            WakeProgress::Terminal => {
                warn!(
                    user_id,
                    "[COMPUTER_WAKE] agent reached a terminal state before it could be registered"
                );
                return Err(not_ready(
                    "Computer agent stopped before it could be registered; retry shortly",
                ));
            }
        }
        let now = Instant::now();
        if now >= deadline {
            error!(
                user_id,
                budget = ?WAKE_COMPLETION_BUDGET,
                "[COMPUTER_WAKE] agent did not become ready within the completion budget; it is NOT registered for idle reclamation"
            );
            return Err(not_ready(
                "Computer agent did not become ready; retry shortly",
            ));
        }
        tokio::time::sleep(OBSERVE_INTERVAL.min(deadline.saturating_duration_since(now))).await;
    }
}

/// 就绪观察：先看工作负载是否 Running，再取与观察到的同一物理容器（ID 一致、
/// Running、地址非空）的管理投影——投影尚未跟上时按未就绪处理，不登记错的代次。
async fn observe_running(state: &AppState, identifier: &str) -> Result<WakeProgress, AppError> {
    let runtime = state.runtime();
    let observed = runtime
        .observe_computer_workload(identifier, &ServiceType::ComputerAgentRunner)
        .await
        .map_err(|error| {
            AppError::internal_server_error(&format!(
                "Failed to observe the starting Computer agent: {error}"
            ))
        })?;
    match observed {
        AgentWorkloadObservation::Running(observed) => {
            project_running(runtime, identifier, observed.container_id).await
        }
        AgentWorkloadObservation::Starting { .. } => Ok(WakeProgress::Starting),
        AgentWorkloadObservation::Absent => Ok(WakeProgress::Absent),
        AgentWorkloadObservation::Terminal(_) => Ok(WakeProgress::Terminal),
    }
}

/// Running 观察之后的管理投影：只有与观察到的同一物理容器（ID 一致、Running、
/// 地址非空）才算就绪；投影尚未跟上时按未就绪处理，不登记错的代次。
async fn project_running(
    runtime: &Arc<dyn container_runtime_api::ContainerRuntime>,
    identifier: &str,
    observed_container_id: String,
) -> Result<WakeProgress, AppError> {
    let projected = runtime
        .get_container_info_by_identifier(identifier, &ServiceType::ComputerAgentRunner)
        .await
        .map_err(|error| {
            AppError::internal_server_error(&format!(
                "Failed to project the running Computer agent: {error}"
            ))
        })?;
    Ok(match projected {
        Some(info)
            if info.container_id == observed_container_id
                && docker_manager::types::ContainerStatus::from(info.status.clone())
                    .is_running()
                && !info.container_ip.trim().is_empty() =>
        {
            WakeProgress::Running(info)
        }
        Some(_) | None => WakeProgress::Starting,
    })
}

/// 登记失败按可重试未就绪返回：容器已经在跑，停掉它只会多一个中断并发请求的
/// 分支；下一次唤醒/查询幂等复用容器并再次登记。
async fn register_woken(
    state: &AppState,
    user_id: &str,
    resource_limits: Option<ServiceResourceLimits>,
    info: ContainerBasicInfo,
) -> Result<(), AppError> {
    state
        .register_woken_computer_agent(
            user_id,
            ServiceType::ComputerAgentRunner,
            resource_limits,
            &info,
        )
        .await
        .map(|_| ())
        .map_err(|error| {
            error!(
                user_id,
                container_id = %info.container_id,
                error = %format!("{error:#}"),
                "[COMPUTER_WAKE] agent registration failed (container kept)"
            );
            not_ready(
                "Computer agent is running but not registered for idle reclamation; retry shortly",
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer_forward::orchestrate::tests::backfill_orchestration::{
        Scenario, harness_of,
    };
    use shared_types::ProjectStore as _;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn running_info(container_id: &str) -> ContainerBasicInfo {
        ContainerBasicInfo {
            container_id: container_id.to_owned(),
            container_name: format!("rcoder-computer-agent-runner-{container_id}"),
            container_ip: "192.0.2.10".into(),
            internal_port: 0,
            external_port: 0,
            project_id: String::new(),
            status: "running".to_string(),
            created_at: chrono::Utc::now(),
            service_url: String::new(),
            workload_uid: Some(format!("uid-{container_id}")),
        }
    }

    fn conflict() -> AppError {
        AppError::with_message(error_codes::ERR_CONFLICT, "controlled conflict").with_error_detail(
            ErrorDetail::new(
                error_codes::ERR_CONFLICT,
                "test.stage",
                "controlled conflict",
            ),
        )
    }

    fn retryable(error: &AppError) -> bool {
        matches!(error, AppError::Structured(detail)
            if detail.error_detail.as_ref().is_some_and(|detail| detail.retryable))
    }

    /// 一次完整唤醒：ensure 一次、容器就绪、写入内部唤醒登记（闲置回收看得见）。
    #[tokio::test]
    async fn a_wake_ensures_once_and_registers_the_agent_for_idle_reclamation() {
        let harness = harness_of(&Scenario {
            migrated: true,
            ..Default::default()
        })
        .await;
        let info = wake_computer_agent(&harness.state, "wake-u1", Duration::from_secs(5), None)
            .await
            .expect("wake should succeed");

        assert_eq!(info.container_id, "stub");
        assert_eq!(
            harness
                .probe
                .calls()
                .iter()
                .filter(|call| call.as_str() == "ensure")
                .count(),
            1,
            "one wake is one ensure"
        );
        let project_id = shared_types::internal_wake_project_id("wake-u1");
        let registered = harness
            .state
            .projects
            .get(&project_id)
            .expect("the woken agent must be registered so idle reclamation can see it");
        assert_eq!(registered.internal_wake_user_id(), Some("wake-u1"));
        assert_eq!(
            registered
                .container_info()
                .map(|container| container.container_id)
                .as_deref(),
            Some("stub"),
            "the registration must point at the woken container"
        );
    }

    /// 请求入口带来的限额（如资源查询请求的 x-resource-* header）字段级覆盖 k8s_config 默认值。
    #[tokio::test]
    async fn api_limits_override_k8s_config_default_for_wake() {
        let harness = harness_of(&Scenario {
            migrated: true,
            ..Default::default()
        })
        .await;
        let default_limits = resolve_wake_limits(&harness.state, None)
            .expect("default config limits")
            .expect("harness config has resource limits");
        assert_ne!(default_limits.memory, Some(8_589_934_592.0));
        let api_limits = ServiceResourceLimits {
            memory: Some(8_589_934_592.0),
            cpu: Some(2.0),
            ..Default::default()
        };
        let resolved = resolve_wake_limits(&harness.state, Some(api_limits))
            .expect("merged limits")
            .expect("some limits");
        assert_eq!(resolved.memory, Some(8_589_934_592.0));
        assert_eq!(resolved.cpu, Some(2.0));
    }

    /// 并发唤醒同一用户合流为一次后台执行（反例：各自 ensure 会排队重复准入）。
    #[tokio::test]
    async fn concurrent_callers_share_one_wake() {
        let harness = harness_of(&Scenario {
            migrated: true,
            ..Default::default()
        })
        .await;
        let outcomes = futures::future::join_all((0..5).map(|_| {
            wake_computer_agent(&harness.state, "wake-shared", Duration::from_secs(5), None)
        }))
        .await;
        for outcome in outcomes {
            assert_eq!(outcome.expect("joined wake").container_id, "stub");
        }
        assert_eq!(
            harness
                .probe
                .calls()
                .iter()
                .filter(|call| call.as_str() == "ensure")
                .count(),
            1
        );
    }

    /// 反例：发起方预算用尽就返回可重试的未就绪，而后台的「就绪 + 登记」照常做完。
    /// 旧行为（ensure 绑在请求上）会在超时处丢下已建出、未登记的容器。
    ///
    /// 用同一把工作负载准入锁卡住后台任务，制造确定性的「发起方先超时」。
    #[tokio::test]
    async fn an_expired_caller_budget_still_lets_the_wake_finish() {
        let harness = harness_of(&Scenario {
            migrated: true,
            ..Default::default()
        })
        .await;
        let held = ComputerContainerManager::acquire_migration_lock("wake-late")
            .await
            .expect("hold the workload admission");
        let error =
            wake_computer_agent(&harness.state, "wake-late", Duration::from_millis(50), None)
                .await
                .expect_err("a budget shorter than the blocked ensure must expire");
        assert!(
            retryable(&error),
            "an expired budget is something to retry: {error}"
        );
        let response = error.into_http_result::<()>("en-US");
        assert_eq!(response.code, error_codes::ERR_CONTAINER_ADDRESS_NOT_READY);
        assert!(
            harness
                .state
                .projects
                .get(&shared_types::internal_wake_project_id("wake-late"))
                .is_none(),
            "the caller gave up while the background task was still blocked"
        );

        drop(held);
        // 让后台任务跑到登记完成（有界等待，避免测试挂死）。
        let registered = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if harness
                    .state
                    .projects
                    .get(&shared_types::internal_wake_project_id("wake-late"))
                    .is_some()
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            registered.is_ok(),
            "the wake must finish and register without its caller"
        );
    }

    /// 就绪晚于 ensure 准入预算：只读等到 Running 再登记，不做第二次创建。
    #[tokio::test(start_paused = true)]
    async fn an_agent_still_starting_is_waited_for_read_only_then_registered() {
        let ensure_calls = Arc::new(AtomicUsize::new(0));
        let observe_calls = Arc::new(AtomicUsize::new(0));
        let registered = Arc::new(AtomicBool::new(false));
        let expected = running_info("late-ready");

        let ensure_counter = ensure_calls.clone();
        let observe_counter = observe_calls.clone();
        let registered_flag = registered.clone();
        let expected_for_observe = expected.clone();
        let expected_for_register = expected.clone();
        let info = run_wake(
            "late-u",
            || {
                let ensure_counter = ensure_counter.clone();
                async move {
                    ensure_counter.fetch_add(1, Ordering::SeqCst);
                    Err(not_ready("Existing container is still starting"))
                }
            },
            || {
                let observe_counter = observe_counter.clone();
                let expected = expected_for_observe.clone();
                async move {
                    match observe_counter.fetch_add(1, Ordering::SeqCst) {
                        0..=2 => Ok(WakeProgress::Starting),
                        _ => Ok(WakeProgress::Running(expected)),
                    }
                }
            },
            move |info| {
                let registered_flag = registered_flag.clone();
                let expected = expected_for_register.clone();
                async move {
                    assert_eq!(info, expected, "register exactly the observed container");
                    registered_flag.store(true, Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .await
        .expect("the agent became ready");

        assert_eq!(info, expected);
        assert_eq!(
            ensure_calls.load(Ordering::SeqCst),
            1,
            "never a second creation"
        );
        assert_eq!(observe_calls.load(Ordering::SeqCst), 4);
        assert!(registered.load(Ordering::SeqCst));
    }

    /// 反例：等待就绪期间工作负载被停掉——必须放弃，不能重建（否则停止对并发唤醒失效）。
    #[tokio::test(start_paused = true)]
    async fn a_disappearing_agent_is_not_recreated_or_registered() {
        let ensure_calls = Arc::new(AtomicUsize::new(0));
        let registered = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let ensure_counter = ensure_calls.clone();
        let registered_flag = registered.clone();
        let error = run_wake(
            "stopped-u",
            || {
                let ensure_counter = ensure_counter.clone();
                async move {
                    ensure_counter.fetch_add(1, Ordering::SeqCst);
                    Err(not_ready("Existing container is still starting"))
                }
            },
            || async { Ok(WakeProgress::Absent) },
            move |_| {
                let registered_flag = registered_flag.clone();
                async move {
                    registered_flag.store(true, Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .await
        .expect_err("a stopped agent must not be reported as woken");

        assert_eq!(ensure_calls.load(Ordering::SeqCst), 1);
        assert!(!registered.load(Ordering::SeqCst));
        assert_eq!(started.elapsed(), ABSENCE_LIMIT);
        assert!(!retryable(&error), "a stop is not something to retry into");
        assert_eq!(
            error.into_http_result::<()>("en-US").code,
            error_codes::ERR_CONTAINER_NOT_FOUND
        );
    }

    /// 终态与「一直不就绪」都不登记；后者受完成预算约束并报可重试。
    #[tokio::test(start_paused = true)]
    async fn a_terminal_or_never_ready_agent_is_not_registered() {
        let error = run_wake(
            "terminal-u",
            || async { Err(not_ready("Existing container is still starting")) },
            || async { Ok(WakeProgress::Terminal) },
            |_| async { Ok(()) },
        )
        .await
        .expect_err("a terminal agent cannot be registered as running");
        assert!(retryable(&error));

        let started = Instant::now();
        let error = run_wake(
            "never-ready-u",
            || async { Err(not_ready("Existing container is still starting")) },
            || async { Ok(WakeProgress::Starting) },
            |_| async { Ok(()) },
        )
        .await
        .expect_err("the completion budget must bound the wait");
        assert_eq!(started.elapsed(), WAKE_COMPLETION_BUDGET);
        assert!(retryable(&error));
        assert_eq!(
            error.into_http_result::<()>("en-US").code,
            error_codes::ERR_CONTAINER_ADDRESS_NOT_READY
        );
    }

    /// 非可重试的 ensure 错误原样返回：不等待、不登记、不改写错误契约。
    #[tokio::test(start_paused = true)]
    async fn a_decisive_ensure_failure_is_returned_untouched() {
        let observed = Arc::new(AtomicUsize::new(0));
        let observed_counter = observed.clone();
        let started = Instant::now();
        let error = run_wake(
            "conflict-u",
            || async { Err(conflict()) },
            || {
                let observed_counter = observed_counter.clone();
                async move {
                    observed_counter.fetch_add(1, Ordering::SeqCst);
                    Ok(WakeProgress::Starting)
                }
            },
            |_| async { Ok(()) },
        )
        .await
        .expect_err("the ensure error must propagate");
        let response = error.into_http_result::<()>("en-US");
        assert_eq!(response.code, error_codes::ERR_CONFLICT);
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert_eq!(observed.load(Ordering::SeqCst), 0);
    }

    /// 登记失败必须让调用方知道（可重试），不能报成功：容器在跑却不在回收视野里。
    #[tokio::test(start_paused = true)]
    async fn a_registration_failure_is_reported_as_retryable() {
        let error = run_wake(
            "regfail-u",
            || async { Ok((running_info("regfail"), true)) },
            || async { Ok(WakeProgress::Running(running_info("regfail"))) },
            |_| async { Err(not_ready("registration unavailable")) },
        )
        .await
        .expect_err("an unregistered running agent is not a success");
        assert!(retryable(&error));
    }

    /// 续活节流：同一键一个窗口一次，不同键互不影响。
    #[test]
    fn touch_throttle_allows_once_per_key_per_window() {
        let throttle = WakeTouchThrottle::default();
        let t0 = std::time::Instant::now();
        assert!(throttle.allow("u\0c\0Some(uid)", t0));
        assert!(!throttle.allow("u\0c\0Some(uid)", t0 + Duration::from_secs(59)));
        assert!(throttle.allow("u\0c\0Some(other)", t0));
        assert!(throttle.allow("u\0c\0Some(uid)", t0 + WAKE_TOUCH_INTERVAL));
    }

    /// 续活只刷新已存在的内部唤醒登记：没有登记的容器不会被新建登记。
    #[tokio::test]
    async fn touching_without_a_wake_registration_creates_nothing() {
        let harness = harness_of(&Scenario {
            migrated: true,
            ..Default::default()
        })
        .await;
        touch_woken_computer_agent(&harness.state, "touch-u", "stub", None);
        assert!(
            harness
                .state
                .projects
                .get(&shared_types::internal_wake_project_id("touch-u"))
                .is_none()
        );
    }
}
