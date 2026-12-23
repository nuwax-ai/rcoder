//! 一次追平的执行：逐个追平、等就绪、回读核对、写记录。
//!
//! 重启原语来自 [`Restarter`]：生产实现走 `/computer/pod/restart` 的同一段逻辑，以及
//! userapp 两类的持久化重启操作；测试替换它。动手之前的复核（现场是否变了、有没有任务在跑）
//! 在 [`super::review`] 里，普通 agent 在独占准入之下做。
//!
//! 停止规则：默认有失败即停；达到 `limit` 停；rcoder 开始退出做完手里这个停。
//! 没轮到的条目结局是 `Pending`。因任务在跑被跳过的，其余做完之后再试一次。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Utc;
use container_runtime_api::{
    ManagedWorkload, VolumeIdentity, resource_map_changes, resource_maps_equal,
};
use rcoder_engine::sandbox_reconcile::busy::{self, BusyVerdict, GrpcTaskProbe, TaskProbe};
use shared_types::{
    AppError, ComputeControlAction, HttpResult, RECONCILE_HEARTBEAT_SECONDS, ReconcileAction,
    ReconcileBusyState, ReconcileItemOutcome, ReconcileItemRecord, ReconcileOperationRecord,
    ReconcileOperationStatus, ReconcileOperationStore, ReconcileStoreError, ServiceType,
    UserAppControlRequest, UserAppOperationScope,
};
use tokio::time::MissedTickBehavior;
use tracing::{info, warn};

use super::super::helpers::resolve_resource_limits_from_config;
use super::super::restart::restart_reviewed;
use super::super::types::{RestartPodRequest, RestartPodResponse};
use super::env_hints::env_hints;
use super::plan::{self, Entry, Options, is_protected, restart_request};
use super::review::{Abort, Review, Stale};
use crate::app_state::AppState;

/// 就绪轮询间隔（生产值；测试通过 `RunContext::poll_interval` 调短）。
pub(super) const READY_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// 探测沙箱准入是否空闲最多等这么久。
const ADMISSION_PROBE_WAIT: Duration = Duration::from_millis(200);
/// userapp 两类的重启是离线的持久化操作：排空旧执行最多 2 分钟，等新实例就绪
/// 最多 5 分钟。超出这个预算就不再等，操作本身会继续跑到终态。
const APP_RESTART_WAIT_BUDGET: Duration = Duration::from_secs(8 * 60);
const APP_RESTART_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// 一次 agent 重启的结局。
pub(super) enum AgentRestart {
    /// 停旧建新已经发出；成败在结果里。
    Attempted(Result<Box<HttpResult<RestartPodResponse>>, AppError>),
    /// 独占准入之下复核时现场与计划对不上，没有动它。
    Declined { stale: Stale },
}

/// 一次 userapp 重启的结局。`Ok` 带计算操作 ID。
pub(super) enum AppRestart {
    Done(Result<String, String>),
    Declined { stale: Stale },
}

/// 重启原语的来源。生产实现见 [`LiveRestarter`]；测试替换它。
#[async_trait]
pub(super) trait Restarter: Send + Sync {
    async fn restart_agent(
        &self,
        state: Arc<AppState>,
        planned: &Entry,
        options: &Options,
        probe: Arc<dyn TaskProbe>,
        request: RestartPodRequest,
    ) -> AgentRestart;

    async fn restart_app(
        &self,
        state: Arc<AppState>,
        planned: &Entry,
        options: &Options,
        probe: Arc<dyn TaskProbe>,
        scope: UserAppOperationScope,
    ) -> AppRestart;
}

pub(super) struct LiveRestarter;

#[async_trait]
impl Restarter for LiveRestarter {
    async fn restart_agent(
        &self,
        state: Arc<AppState>,
        planned: &Entry,
        options: &Options,
        probe: Arc<dyn TaskProbe>,
        request: RestartPodRequest,
    ) -> AgentRestart {
        let review = Review::new(planned.clone(), options.clone());
        let outcome = restart_reviewed(state, request, move |state, request| async move {
            review.run(state, probe, request).await
        })
        .await;
        match outcome {
            Ok(response) => AgentRestart::Attempted(Ok(Box::new(response))),
            Err(Abort::Restart(error)) => AgentRestart::Attempted(Err(error)),
            Err(Abort::Declined { stale, .. }) => AgentRestart::Declined { stale },
        }
    }

    async fn restart_app(
        &self,
        state: Arc<AppState>,
        planned: &Entry,
        options: &Options,
        probe: Arc<dyn TaskProbe>,
        scope: UserAppOperationScope,
    ) -> AppRestart {
        // 没有可以插复核的独占准入：提交之前复核一次（含任务状态）。
        if let Err(abort) =
            super::review::review_now(&state, planned, options, probe.as_ref()).await
        {
            return match abort {
                Abort::Restart(error) => AppRestart::Done(Err(describe(error))),
                Abort::Declined { stale, .. } => AppRestart::Declined { stale },
            };
        }
        let app_id = planned.workload.identifier.clone();
        let submitted = crate::userapp_builder::compute_control::submit(
            &state,
            app_id.clone(),
            scope,
            ComputeControlAction::Restart,
            UserAppControlRequest {
                lifecycle_id: None,
                request_id: None,
            },
        )
        .await;
        let operation = match submitted {
            Ok(operation) => operation,
            Err(error) => {
                // 另一个操作正占着这个 app：不动它，不算失败。
                if is_operation_in_progress(&error) {
                    return AppRestart::Declined {
                        stale: Stale::AdmissionHeld(
                            "another operation holds this app; run again later".to_string(),
                        ),
                    };
                }
                return AppRestart::Done(Err(describe(crate::userapp_builder::control_error(
                    &error,
                ))));
            }
        };
        AppRestart::Done(wait_for_compute_operation(&state, &app_id, &operation.operation_id).await)
    }
}

fn is_operation_in_progress(error: &anyhow::Error) -> bool {
    matches!(
        crate::userapp_builder::control_error(error),
        AppError::Structured(ref detail)
            if detail.code == shared_types::error_codes::ERR_OPERATION_IN_PROGRESS
    )
}

async fn wait_for_compute_operation(
    state: &Arc<AppState>,
    app_id: &str,
    operation_id: &str,
) -> Result<String, String> {
    let deadline = Instant::now() + APP_RESTART_WAIT_BUDGET;
    loop {
        let record = state
            .userapp_store
            .get_compute_control(app_id, operation_id)
            .await
            .map_err(|error| format!("read compute operation {operation_id}: {error}"))?
            .ok_or_else(|| format!("compute operation {operation_id} is gone"))?;
        let view = crate::userapp_builder::compute_control::ComputeOperationView::from(record);
        use shared_types::ComputeControlState as State;
        match view.state {
            State::Succeeded => return Ok(operation_id.to_string()),
            State::Failed => {
                return Err(format!(
                    "compute operation failed ({}): {}",
                    view.error_code.as_deref().unwrap_or("-"),
                    view.error_message.as_deref().unwrap_or("-")
                ));
            }
            State::Superseded => {
                return Err("superseded by another compute operation".to_string());
            }
            State::Pending | State::Running | State::RecoveryRequired => {}
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "not finished within {} seconds; check /computer/pod/operations/{app_id}/{operation_id}",
                APP_RESTART_WAIT_BUDGET.as_secs()
            ));
        }
        tokio::time::sleep(APP_RESTART_POLL_INTERVAL).await;
    }
}

/// 执行需要的依赖。记录和互斥准入由调用方拿好后交进来。
pub(super) struct RunContext {
    pub state: Arc<AppState>,
    pub options: Options,
    pub restarter: Arc<dyn Restarter>,
    pub probe: Arc<dyn TaskProbe>,
    pub store: Arc<dyn ReconcileOperationStore>,
    /// 计划时每个条目的盘点事实，按工作负载名取。
    pub entries: BTreeMap<String, Entry>,
    pub readiness_timeout: Duration,
    pub poll_interval: Duration,
}

/// 盘点：分类、排序。每个沙箱都算一次环境变量提示（纯本地计算，不访问 API）：
/// 提示默认就要列出来，不是选了 `include_env_drift` 才有。
pub(super) async fn inventory(state: &AppState) -> Result<Vec<Entry>, AppError> {
    let workloads = state
        .runtime()
        .list_agent_workloads()
        .await
        .map_err(|error| inventory_unavailable(&error.to_string()))?;
    let mut entries = Vec::with_capacity(workloads.len());
    for workload in workloads {
        // 比不了不拦住盘点：原因进提示，选了纳入环境变量差异时这个沙箱也不会被当成"没有差异"去动。
        let (hints, env_unavailable) = match env_hints(state, &workload).await {
            Ok(hints) => (hints, None),
            Err(reason) => (Vec::new(), Some(reason)),
        };
        let mut entry = plan::classify(workload, hints);
        entry.env_unavailable = env_unavailable;
        entries.push(entry);
    }
    plan::sort_entries(&mut entries);
    Ok(entries)
}

/// 同时最多查这么多个沙箱的 agent。每个探针有自己的超时，不并发的话，
/// 一批不应答的沙箱会让出计划按"沙箱数 × 超时"拖长，调用方早就断开了。
const BUSY_PROBE_CONCURRENCY: usize = 16;

/// 计划时查任务状态：只为可能要追平的、在运行的沙箱查。并发的查询里哪一个没跑完，
/// 它那个沙箱就不会出现在结果里，计划按"没查到"处理，不会当成空闲。
pub(super) async fn probe_busy(
    state: &AppState,
    probe: &Arc<dyn TaskProbe>,
    entries: &[Entry],
    options: &Options,
) -> BTreeMap<String, BusyVerdict> {
    let now = Utc::now();
    let protection = protection_of(state);
    let candidates: Vec<&Entry> = entries
        .iter()
        .filter(|entry| {
            options.needs(entry)
                && entry.workload.running()
                && !is_protected(&entry.workload, protection, now)
                && entry.workload.is_ready()
        })
        .collect();
    let mut busy = BTreeMap::new();
    if !options.skip_busy || candidates.is_empty() {
        return busy;
    }
    let gates = Arc::new(tokio::sync::Semaphore::new(BUSY_PROBE_CONCURRENCY));
    let mut jobs = tokio::task::JoinSet::new();
    for entry in candidates {
        let Ok(permit) = Arc::clone(&gates).acquire_owned().await else {
            break;
        };
        let state = state.clone();
        let probe = Arc::clone(probe);
        let workload = entry.workload.clone();
        jobs.spawn(async move {
            let _permit = permit;
            (
                workload.name.clone(),
                busy::evaluate(&state, probe.as_ref(), &workload).await,
            )
        });
    }
    while let Some(joined) = jobs.join_next().await {
        match joined {
            Ok((name, verdict)) => {
                busy.insert(name, verdict);
            }
            Err(error) => warn!(
                %error,
                "[POD_RESTART_ALL] a task-state probe did not finish; its sandbox is treated as not probed"
            ),
        }
    }
    busy
}

fn protection_of(state: &AppState) -> chrono::Duration {
    chrono::Duration::seconds(
        i64::try_from(state.config.cleanup_config.container_protection_seconds).unwrap_or(i64::MAX),
    )
}

/// 造一个计划：盘点 + 任务状态 + 纯计算的计划。
pub(super) async fn make_plan(
    state: &AppState,
    probe: &Arc<dyn TaskProbe>,
    options: &Options,
) -> Result<
    (
        BTreeMap<String, Entry>,
        Vec<ReconcileItemRecord>,
        BTreeMap<String, String>,
    ),
    AppError,
> {
    let entries = inventory(state).await?;
    let busy = probe_busy(state, probe, &entries, options).await;
    let items = plan::plan(&entries, options, &busy, protection_of(state), Utc::now());
    let targets = plan::target_images(&entries);
    let entries = entries
        .into_iter()
        .map(|entry| (entry.name().to_string(), entry))
        .collect();
    Ok((entries, items, targets))
}

pub(super) fn production_probe(state: &AppState) -> Arc<dyn TaskProbe> {
    Arc::new(GrpcTaskProbe::new(state.grpc_pool.clone()))
}

/// 心跳任务的句柄。drop 时中止：正常收尾、提前返回、panic 展开都会走到这里。
/// 不这样的话，执行里出了 panic，心跳会一直刷新一条永远停在 running 的记录。
pub(super) struct Heartbeat(pub(super) tokio::task::JoinHandle<()>);

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// "正在执行"的指标。drop 时清零，panic 时也不会卡在 1。
struct RunningGauge;

impl Drop for RunningGauge {
    fn drop(&mut self) {
        rcoder_telemetry::prometheus::set_sandbox_reconcile_running(false);
    }
}

/// 跑完一次执行并把记录收到终态。返回最终的记录。
pub(super) async fn execute_run(
    ctx: RunContext,
    mut record: ReconcileOperationRecord,
    admission: rcoder_storage::WorkloadAdmissionGuard,
) -> ReconcileOperationRecord {
    let heartbeat = Heartbeat(spawn_heartbeat(
        ctx.store.clone(),
        record.operation_id.clone(),
    ));
    let _running = RunningGauge;
    rcoder_telemetry::prometheus::set_sandbox_reconcile_running(true);
    let outcome = run_items(&ctx, &mut record, &admission).await;
    drop(heartbeat);
    if let Err(error) = admission.verify_current().await {
        warn!(
            operation_id = %record.operation_id,
            %error,
            "[POD_RESTART_ALL] admission session lost while finishing"
        );
    }
    let summary = record.summary();
    record.status = match outcome {
        // rcoder 开始退出：没轮到的保持待处理，如实记中断，即使之前有过失败。
        Stop::Shutdown => ReconcileOperationStatus::Interrupted,
        Stop::Failed | Stop::Limit | Stop::Completed => {
            // 有沙箱追平失败就报失败，哪怕因为 limit 没轮到其余的：
            // 失败比"未完成"更需要被看到。
            if summary.failed > 0 {
                ReconcileOperationStatus::Failed
            } else if summary.pending > 0 {
                ReconcileOperationStatus::Incomplete
            } else {
                ReconcileOperationStatus::Succeeded
            }
        }
    };
    let now = Utc::now();
    record.finished_at = Some(now);
    record.updated_at = now;
    super::operation::persist(ctx.store.as_ref(), &mut record).await;
    rcoder_telemetry::prometheus::record_sandbox_reconcile_run(
        record.status.as_str(),
        std::time::SystemTime::now(),
    );
    info!(
        operation_id = %record.operation_id,
        status = record.status.as_str(),
        restarted = record.summary().restarted,
        skipped = record.summary().skipped,
        failed = record.summary().failed,
        pending = record.summary().pending,
        "[POD_RESTART_ALL] finished"
    );
    record
}

enum Stop {
    Completed,
    Failed,
    Limit,
    Shutdown,
}

fn is_shutdown(state: &AppState) -> bool {
    // 关门之后 guard() 被拒；拿到就立刻放回。
    state.userapp_op_flight.guard().is_err()
}

async fn run_items(
    ctx: &RunContext,
    record: &mut ReconcileOperationRecord,
    admission: &rcoder_storage::WorkloadAdmissionGuard,
) -> Stop {
    let mut budget = ctx.options.limit;
    // 第一轮：按计划顺序处理将要追平的条目。
    for index in 0..record.items.len() {
        if record.items[index].action != ReconcileAction::Reconcile {
            continue;
        }
        if budget.is_some_and(|left| left == 0) {
            // 没轮到：结局保持待处理。
            continue;
        }
        if is_shutdown(&ctx.state) {
            return Stop::Shutdown;
        }
        if admission.verify_current().await.is_err() {
            warn!("[POD_RESTART_ALL] admission session lost; stopping");
            return Stop::Shutdown;
        }
        budget = budget.map(|left| left - 1);
        let failed = process_item(ctx, record, index).await;
        super::operation::persist(ctx.store.as_ref(), record).await;
        if failed && !ctx.options.continue_on_failure {
            // 后面的不再处理，结局保持待处理。
            return Stop::Failed;
        }
    }
    // 第二轮：因任务在跑被跳过的，其余做完再看一次。复核里会再查任务状态。
    for index in 0..record.items.len() {
        if record.items[index].action != ReconcileAction::SkipBusy {
            continue;
        }
        if budget.is_some_and(|left| left == 0) {
            break;
        }
        if is_shutdown(&ctx.state) {
            return Stop::Shutdown;
        }
        if admission.verify_current().await.is_err() {
            warn!("[POD_RESTART_ALL] admission session lost; stopping");
            return Stop::Shutdown;
        }
        budget = budget.map(|left| left - 1);
        let failed = process_item(ctx, record, index).await;
        super::operation::persist(ctx.store.as_ref(), record).await;
        if failed && !ctx.options.continue_on_failure {
            // 再看一次的这一轮同样有失败即停：后面没轮到重试的保持跳过。
            return Stop::Failed;
        }
    }
    let pending = record
        .items
        .iter()
        .any(|item| item.outcome == ReconcileItemOutcome::Pending);
    if pending && budget == Some(0) {
        return Stop::Limit;
    }
    Stop::Completed
}

/// 一个条目的收场。
enum ItemEnd {
    Restarted {
        image_after: String,
        requests_changed: BTreeMap<String, String>,
    },
    Skipped(ReconcileAction, String, Option<ReconcileBusyState>),
    Failed(String),
}

/// 把结局写进条目，返回是否失败。
fn settle(
    record: &mut ReconcileOperationRecord,
    index: usize,
    end: ItemEnd,
    started: chrono::DateTime<Utc>,
) -> bool {
    let item = &mut record.items[index];
    item.started_at = Some(started);
    item.finished_at = Some(Utc::now());
    item.image_before = Some(item.image.clone());
    match end {
        ItemEnd::Restarted {
            image_after,
            requests_changed,
        } => {
            item.action = ReconcileAction::Reconcile;
            item.outcome = ReconcileItemOutcome::Restarted;
            item.reason = None;
            item.busy = Some(ReconcileBusyState::Idle);
            item.image_after = Some(image_after);
            item.requests_changed = requests_changed;
            info!(name = %item.name, "reconciled and verified");
            false
        }
        ItemEnd::Skipped(action, reason, busy) => {
            item.action = action;
            item.outcome = ReconcileItemOutcome::Skipped;
            item.reason = Some(reason);
            if busy.is_some() {
                item.busy = busy;
            }
            info!(name = %item.name, action = ?action, reason = %item.reason.clone().unwrap_or_default(), "skipped");
            false
        }
        ItemEnd::Failed(reason) => {
            item.action = ReconcileAction::Failed;
            item.outcome = ReconcileItemOutcome::Failed;
            item.reason = Some(reason);
            item.busy = Some(ReconcileBusyState::Idle);
            warn!(name = %item.name, reason = %item.reason.clone().unwrap_or_default(), "reconcile did not verify");
            true
        }
    }
}

fn declined(stale: Stale) -> ItemEnd {
    let busy = match &stale {
        Stale::Busy(_) => Some(ReconcileBusyState::Busy),
        Stale::UnknownBusy(_) => Some(ReconcileBusyState::Unknown),
        Stale::Gone
        | Stale::Replaced
        | Stale::Stopped
        | Stale::Aligned
        | Stale::LimitsChanged
        | Stale::Recreated
        | Stale::AdmissionHeld(_)
        | Stale::EnvUnknown(_) => None,
    };
    let (action, reason) = stale.describe();
    ItemEnd::Skipped(action, reason, busy)
}

/// 处理一个条目：重启、等就绪、回读核对。返回是否失败。
async fn process_item(
    ctx: &RunContext,
    record: &mut ReconcileOperationRecord,
    index: usize,
) -> bool {
    let started = Utc::now();
    let name = record.items[index].name.clone();
    let Some(entry) = ctx.entries.get(&name) else {
        return settle(
            record,
            index,
            ItemEnd::Skipped(
                ReconcileAction::SkipChanged,
                "the workload is not in the plan".to_string(),
                None,
            ),
            started,
        );
    };
    let workload = &entry.workload;
    // PVC 的身份只有 K8s 上有；Docker 容器的数据身份是挂载清单，重启之后直接比对。
    let claim = workload
        .workspace
        .as_ref()
        .map(|binding| binding.claim.as_str());
    let volume_before = match claim {
        Some(claim) => match volume_identity(ctx, claim).await {
            Ok(identity) => Some(identity),
            Err(reason) => return settle(record, index, ItemEnd::Failed(reason), started),
        },
        None => None,
    };

    let restarted = match workload.service_type {
        ServiceType::Userapp | ServiceType::UserappBuilder => {
            let scope = match workload.service_type {
                ServiceType::Userapp => UserAppOperationScope::Prod,
                ServiceType::UserappBuilder => UserAppOperationScope::Dev,
                ServiceType::ComputerAgentRunner
                | ServiceType::ComputerNormalProject
                | ServiceType::WebAgentRunner => {
                    return settle(
                        record,
                        index,
                        ItemEnd::Failed("unexpected service type".to_string()),
                        started,
                    );
                }
            };
            match ctx
                .restarter
                .restart_app(
                    ctx.state.clone(),
                    entry,
                    &ctx.options,
                    ctx.probe.clone(),
                    scope,
                )
                .await
            {
                AppRestart::Done(Ok(_)) => Ok(()),
                AppRestart::Done(Err(reason)) => Err(ItemEnd::Failed(reason)),
                AppRestart::Declined { stale } => Err(declined(stale)),
            }
        }
        ServiceType::ComputerAgentRunner
        | ServiceType::ComputerNormalProject
        | ServiceType::WebAgentRunner => {
            let Some(mut request) = restart_request(workload) else {
                return settle(
                    record,
                    index,
                    ItemEnd::Skipped(
                        ReconcileAction::SkipInvalid,
                        "identity environment variables are incomplete; a restart request cannot be built".to_string(),
                        None,
                    ),
                    started,
                );
            };
            let limits = match preserved_limits(&ctx.state, workload).await {
                Ok(limits) => limits,
                Err(reason) => {
                    return settle(
                        record,
                        index,
                        ItemEnd::Skipped(ReconcileAction::SkipSpecUnverifiable, reason, None),
                        started,
                    );
                }
            };
            request.resource_limits = limits;
            if let Err(reason) = ctx
                .state
                .agent_admission_is_free(
                    &workload.identifier,
                    &workload.service_type,
                    ADMISSION_PROBE_WAIT,
                )
                .await
            {
                return settle(
                    record,
                    index,
                    ItemEnd::Skipped(ReconcileAction::SkipAdmissionHeld, reason, None),
                    started,
                );
            }
            match ctx
                .restarter
                .restart_agent(
                    ctx.state.clone(),
                    entry,
                    &ctx.options,
                    ctx.probe.clone(),
                    request,
                )
                .await
            {
                AgentRestart::Attempted(Ok(response)) if response.success => Ok(()),
                AgentRestart::Attempted(Ok(response)) => Err(ItemEnd::Failed(response.message)),
                AgentRestart::Attempted(Err(error)) => Err(ItemEnd::Failed(describe(error))),
                AgentRestart::Declined { stale } => Err(declined(stale)),
            }
        }
    };
    if let Err(end) = restarted {
        return settle(record, index, end, started);
    }

    let after = match wait_ready(ctx, workload).await {
        Ok(after) => after,
        Err(reason) => return settle(record, index, ItemEnd::Failed(reason), started),
    };
    if let Err(reason) = verify_after(ctx, workload, &after, volume_before).await {
        return settle(record, index, ItemEnd::Failed(reason), started);
    }
    settle(
        record,
        index,
        ItemEnd::Restarted {
            image_after: after.image.clone(),
            requests_changed: resource_map_changes(&workload.requests, &after.requests),
        },
        started,
    )
}

/// 重启时传给创建路径的资源限制：从现有 limits 反推，按配置补上缺的字段，
/// 再用创建路径的同一个正向函数预演，对不上就不重启。
async fn preserved_limits(
    state: &AppState,
    workload: &ManagedWorkload,
) -> Result<Option<shared_types::ServiceResourceLimits>, String> {
    let resolved = resolve_resource_limits_from_config(
        state,
        &workload.service_type,
        Some(workload.resource_limits()),
    )
    .map_err(describe)?;
    if let Some(resolved) = &resolved {
        state
            .runtime()
            .verify_preserved_limits(workload, resolved)?;
    } else if !workload.limits.is_empty() {
        return Err(
            "the container has limits but the restart would create it without any".to_string(),
        );
    }
    Ok(resolved)
}

async fn volume_identity(ctx: &RunContext, claim: &str) -> Result<VolumeIdentity, String> {
    let identity = ctx
        .state
        .runtime()
        .persistent_volume_claim_identity(claim)
        .await
        .map_err(|error| format!("data volume {claim} could not be read: {error}"))?
        .ok_or_else(|| format!("data volume {claim} is missing"))?;
    Ok(identity)
}

/// 等到就绪：工作负载自己报就绪；computer 和 web 两类 agent 沙箱还要求 agent 回答状态查询。
async fn wait_ready(
    ctx: &RunContext,
    planned: &ManagedWorkload,
) -> Result<ManagedWorkload, String> {
    let deadline = Instant::now() + ctx.readiness_timeout;
    let mut note: String;
    loop {
        let current = ctx
            .state
            .runtime()
            .get_agent_workload(&planned.name)
            .await
            .map_err(|error| {
                format!("the workload could not be re-read after the restart: {error}")
            })?;
        match current {
            None => return Err("the workload is missing after the restart".to_string()),
            Some(current) if current.is_ready() => {
                if planned.answers_status_queries() {
                    match agent_answers(ctx, &current).await {
                        Ok(()) => return Ok(current),
                        Err(reason) => {
                            note = format!("; the agent did not answer its status query: {reason}")
                        }
                    }
                } else {
                    // userapp 两类的重启操作自己等到实例可用才成功。
                    return Ok(current);
                }
            }
            Some(current) => {
                note = format!(
                    "; {} of {} replicas ready",
                    current.ready_replicas, current.replicas
                );
            }
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "not ready within {} seconds{note}",
                ctx.readiness_timeout.as_secs()
            ));
        }
        tokio::time::sleep(ctx.poll_interval).await;
    }
}

async fn agent_answers(ctx: &RunContext, workload: &ManagedWorkload) -> Result<(), String> {
    let info = ctx
        .state
        .runtime()
        .get_container_info_by_identifier(&workload.identifier, &workload.service_type)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "the container is not registered".to_string())?;
    let address = rcoder_engine::utils::extract_grpc_addr_with_port(
        &info.service_url,
        shared_types::GRPC_DEFAULT_PORT,
    )
    .map_err(|error| error.to_string())?;
    ctx.probe
        .executions(&address, &workload.identifier)
        .await
        .map(|_| ())
}

/// 回读核对：不再需要追平；limits 不变；数据卷绑定不变；PVC 还是原来那一个；
/// Docker 容器的数据挂载逐项不变。
async fn verify_after(
    ctx: &RunContext,
    before: &ManagedWorkload,
    after: &ManagedWorkload,
    volume_before: Option<VolumeIdentity>,
) -> Result<(), String> {
    let hints = if ctx.options.include_env_drift {
        // 选了纳入环境变量差异，追平后就得核对它；比不了不算核对通过。
        env_hints(&ctx.state, after).await.map_err(|reason| {
            format!("environment could not be compared after the restart: {reason}")
        })?
    } else {
        Vec::new()
    };
    let entry = plan::classify(after.clone(), hints);
    if ctx.options.needs(&entry) {
        let hints = if entry.env_hints.is_empty() {
            String::new()
        } else {
            format!(
                "; environment still differs: {}",
                entry.env_hints.join(", ")
            )
        };
        return Err(format!(
            "still needs reconcile after the restart: image {} (desired {}){hints}",
            after.image, after.desired_image
        ));
    }
    if !resource_maps_equal(&after.limits, &before.limits) {
        return Err(format!(
            "limits changed from {:?} to {:?}",
            before.limits, after.limits
        ));
    }
    if after.workspace != before.workspace {
        return Err(format!(
            "data volume binding changed from {:?} to {:?}",
            before.workspace, after.workspace
        ));
    }
    let mounts_before = before.data_mounts();
    let mounts_after = after.data_mounts();
    if mounts_before != mounts_after {
        // 挂载清单里可能有凭据一样的主机路径吗？没有：只有目录和卷名，原样写进原因。
        return Err(format!(
            "data mounts changed from {:?} to {:?}",
            mounts_before
                .iter()
                .map(|mount| mount.describe())
                .collect::<Vec<_>>(),
            mounts_after
                .iter()
                .map(|mount| mount.describe())
                .collect::<Vec<_>>(),
        ));
    }
    if let Some(binding) = &before.workspace {
        let identity = volume_identity(ctx, &binding.claim).await;
        match (volume_before, identity) {
            (Some(before), Ok(after)) if before == after => {}
            (before, after) => {
                return Err(format!(
                    "data volume identity changed or unreadable: before {before:?}, after {after:?}"
                ));
            }
        }
    }
    Ok(())
}

fn spawn_heartbeat(
    store: Arc<dyn ReconcileOperationStore>,
    operation_id: String,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(RECONCILE_HEARTBEAT_SECONDS));
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        interval.tick().await;
        loop {
            interval.tick().await;
            if let Err(error) = store.touch(&operation_id).await {
                warn!(%operation_id, %error, "[POD_RESTART_ALL] heartbeat skipped");
            }
        }
    })
}

pub(super) fn inventory_unavailable(detail: &str) -> AppError {
    let code = shared_types::error_codes::ERR_SERVICE_UNAVAILABLE;
    AppError::from_code(code).with_error_detail(shared_types::ErrorDetail::new(
        code,
        "pod.restart_all.list",
        format!("agent workload inventory is unavailable: {detail}"),
    ))
}

pub(super) fn store_unavailable(error: &ReconcileStoreError) -> AppError {
    let code = shared_types::error_codes::ERR_SERVICE_UNAVAILABLE;
    AppError::from_code(code).with_error_detail(shared_types::ErrorDetail::new(
        code,
        "pod.restart_all.store",
        format!("reconcile operation store is unavailable: {error}"),
    ))
}

fn describe(error: AppError) -> String {
    let code = match &error {
        AppError::Structured(detail) => detail.code.clone(),
        AppError::AnyhowError(_) | AppError::IoError(_) => {
            shared_types::error_codes::ERR_INTERNAL_SERVER_ERROR.to_string()
        }
    };
    let message = error
        .into_http_result::<()>(shared_types::current_request_locale())
        .message;
    format!("{code}: {message}")
}
