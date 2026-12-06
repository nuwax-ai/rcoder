//! 批量重启的执行与回读核对。
//!
//! 普通 agent 走 `/computer/pod/restart` 的同一段逻辑，资源限制从现有 limits 反推并预演过；
//! 轮到每个工作负载时在独占准入之下复核现场，和计划对不上就不动它（见 [`super::review`]）。
//! userApp 开发容器提交与单个重启相同的计算操作（提交之前也尽力争读一次），等它到终态。
//! 重启后重新读一遍清单核对镜像和 limits。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use container_runtime_api::{ManagedWorkload, resource_map_changes, resource_maps_equal};
use shared_types::{
    AppError, ComputeControlAction, ComputeControlState, HttpResult, ServiceResourceLimits,
    UserAppControlRequest, UserAppOperationScope,
};
use tracing::{info, warn};

use super::super::helpers::resolve_resource_limits_from_config;
use super::super::restart;
use super::super::types::{RestartPodRequest, RestartPodResponse};
use super::plan::{self, Options, Selection};
use super::review::{self, Abort, Review, Stale};
use super::types::{
    RestartAllPodsItem, RestartAllPodsResponse, RestartAllPodsResult, RestartAllPodsSummary,
};
use crate::app_state::AppState;

pub(super) const ACTION_RESTART: &str = "restart";
pub(super) const ACTION_SKIP_ALIGNED: &str = "skip_aligned";
pub(super) const ACTION_SKIP_NOT_SELECTED: &str = "skip_not_selected";
pub(super) const ACTION_SKIP_STOPPED: &str = "skip_stopped";
pub(super) const ACTION_SKIP_SPEC_UNVERIFIABLE: &str = "skip_spec_unverifiable";
pub(super) const ACTION_SKIP_LIMIT: &str = "skip_limit";
pub(super) const ACTION_SKIP_INVALID: &str = "skip_invalid";
pub(super) const ACTION_SKIP_GONE: &str = "skip_gone";
pub(super) const ACTION_SKIP_CHANGED: &str = "skip_changed";

const STATUS_OK: &str = "ok";
const STATUS_FAILED: &str = "failed";
const MODE_DRY_RUN: &str = "dry_run";
const MODE_EXECUTE: &str = "execute";

/// userApp 开发容器的重启是离线的持久操作：排空旧执行最多 2 分钟，等新实例就绪
/// 最多 5 分钟。超出这个预算就不再等，操作本身会继续跑到终态。
const BUILDER_WAIT_BUDGET: Duration = Duration::from_secs(8 * 60);
const BUILDER_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// 一次 agent 重启的结局。
pub(super) enum AgentRestart {
    /// 停旧建新已经发出；成败在结果里。
    Attempted(Result<Box<HttpResult<RestartPodResponse>>, AppError>),
    /// 独占准入之下复核时现场与计划对不上，没有动它；`observed` 是复核时读到的现场。
    Declined {
        stale: Stale,
        observed: Option<Box<ManagedWorkload>>,
    },
}

/// 一次重启怎么发出去。生产实现走 `/computer/pod/restart` 的同一段逻辑；测试替换它。
#[async_trait]
pub(super) trait Restarter: Send + Sync {
    /// `planned` 是计划时的快照：正式实现拿着它在独占准入之下复核现场。
    async fn restart_agent(
        &self,
        state: Arc<AppState>,
        planned: &ManagedWorkload,
        request: RestartPodRequest,
    ) -> AgentRestart;

    /// 返回这次重启对应的计算操作 id。
    async fn restart_builder(&self, state: Arc<AppState>, app_id: &str) -> Result<String, String>;
}

pub(super) struct LiveRestarter {
    only_drifted: bool,
}

impl LiveRestarter {
    pub(super) fn new(only_drifted: bool) -> Self {
        Self { only_drifted }
    }
}

#[async_trait]
impl Restarter for LiveRestarter {
    async fn restart_agent(
        &self,
        state: Arc<AppState>,
        planned: &ManagedWorkload,
        request: RestartPodRequest,
    ) -> AgentRestart {
        let review = Review::new(planned, self.only_drifted);
        let outcome = restart::restart_reviewed(state, request, move |state, request| async move {
            review.run(state, request).await
        })
        .await;
        match outcome {
            Ok(response) => AgentRestart::Attempted(Ok(Box::new(response))),
            Err(Abort::Restart(error)) => AgentRestart::Attempted(Err(error)),
            Err(Abort::Declined { stale, observed }) => AgentRestart::Declined { stale, observed },
        }
    }

    async fn restart_builder(&self, state: Arc<AppState>, app_id: &str) -> Result<String, String> {
        restart_builder_to_completion(&state, app_id).await
    }
}

pub(super) async fn run(
    state: Arc<AppState>,
    dry_run: bool,
    options: &Options,
    restarter: &dyn Restarter,
) -> Result<HttpResult<RestartAllPodsResponse>, AppError> {
    let workloads = state
        .runtime()
        .list_agent_workloads()
        .await
        .map_err(|error| inventory_unavailable(&error.to_string()))?;
    let selected = plan::select(&workloads, options);
    let mut report = Report {
        target_images: plan::target_images(&selected),
        items: Vec::with_capacity(selected.len()),
        attempted: Vec::new(),
    };
    let mut budget = options.limit;
    for (workload, selection) in selected {
        let item = RestartAllPodsItem::described(&workload);
        let skip = match selection {
            Selection::SkipNotSelected => {
                Some((ACTION_SKIP_NOT_SELECTED, "not listed in identifiers"))
            }
            Selection::SkipAligned => Some((
                ACTION_SKIP_ALIGNED,
                "image already matches the current configuration",
            )),
            Selection::SkipStopped => Some((
                ACTION_SKIP_STOPPED,
                "scaled to 0; the next start applies the current template",
            )),
            Selection::Restart => None,
        };
        if let Some((action, reason)) = skip {
            report.items.push(item.skipped(action, reason));
            continue;
        }
        let Some(mut request) = plan::restart_request(&workload) else {
            warn!(
                name = %workload.name,
                "skip: identity environment variables are incomplete, a restart request cannot be built"
            );
            report.items.push(item.skipped(
                ACTION_SKIP_INVALID,
                "identity environment variables are incomplete; a restart request cannot be built",
            ));
            continue;
        };
        let limits = match preserved_limits(&state, &workload).await {
            Ok(limits) => limits,
            Err(reason) => {
                info!(name = %workload.name, reason, "skip: the container limits cannot be preserved");
                report
                    .items
                    .push(item.skipped(ACTION_SKIP_SPEC_UNVERIFIABLE, reason));
                continue;
            }
        };
        request.resource_limits = limits;
        if budget == Some(0) {
            report.items.push(item.skipped(
                ACTION_SKIP_LIMIT,
                "not attempted: the per-call limit is reached",
            ));
            continue;
        }
        budget = budget.map(|left| left - 1);
        if dry_run {
            report.items.push(item.planned());
            continue;
        }
        let step = if plan::is_builder(&workload) {
            // userApp 开发容器的重启是离线的持久操作，没有可以插复核的独占准入：提交之前尽力争读一次。
            // 读和提交之间仍有窗口；它的重启模板原样拷贝当前的 resources，窗口里出事也不会按旧规格建回。
            let locale = shared_types::current_request_locale();
            match review::review_now(&state, &workload, options.only_drifted).await {
                Ok(_) => Step::Done(Outcome::Builder(
                    restarter
                        .restart_builder(state.clone(), &workload.identifier)
                        .await,
                )),
                Err(Abort::Restart(error)) => {
                    Step::Done(Outcome::Builder(Err(describe(error, locale))))
                }
                Err(Abort::Declined { stale, observed }) => Step::Declined { stale, observed },
            }
        } else {
            match restarter
                .restart_agent(state.clone(), &workload, request)
                .await
            {
                AgentRestart::Attempted(result) => Step::Done(Outcome::Agent(result)),
                AgentRestart::Declined { stale, observed } => Step::Declined { stale, observed },
            }
        };
        let outcome = match step {
            Step::Done(outcome) => outcome,
            Step::Declined { stale, observed } => {
                // 现场已经和计划对不上：没有动它，也就不算一次重启，名额让给后面的。
                let (action, reason) = stale.describe();
                info!(name = %workload.name, %action, %reason, "skip: the workload no longer matches the plan");
                budget = budget.map(|left| left + 1);
                report
                    .items
                    .push(item.showing(observed.as_deref()).skipped(action, reason));
                continue;
            }
        };
        let index = report.items.len();
        report.items.push(item.planned());
        report.attempted.push(Attempt {
            index,
            before: workload,
            outcome,
        });
    }

    if !dry_run {
        let after = state
            .runtime()
            .list_agent_workloads()
            .await
            .map(|workloads| {
                workloads
                    .into_iter()
                    .map(|workload| (workload.name.clone(), workload))
                    .collect::<BTreeMap<_, _>>()
            })
            .map_err(|error| error.to_string());
        report.verify(after, shared_types::current_request_locale());
    }
    let summary = summary(&report.items);
    info!(
        mode = if dry_run { MODE_DRY_RUN } else { MODE_EXECUTE },
        summary.total,
        summary.drifted,
        summary.restarted,
        summary.failed,
        summary.skipped,
        summary.remaining,
        "[POD_RESTART_ALL] finished"
    );
    Ok(HttpResult::success(RestartAllPodsResponse {
        mode: if dry_run { MODE_DRY_RUN } else { MODE_EXECUTE }.to_string(),
        target_images: report.target_images,
        summary,
        items: report.items,
    }))
}

/// 重启时传给创建路径的资源限制。
///
/// userApp 开发容器的重启路径自己原样保留 `resources`。普通 agent 的创建路径只认
/// `resource_limits`：从现有 limits 反推，按配置补上缺的字段，再用创建路径的同一个
/// 正向函数预演，limits 对不上就不重启。
async fn preserved_limits(
    state: &AppState,
    workload: &ManagedWorkload,
) -> Result<Option<ServiceResourceLimits>, String> {
    if plan::is_builder(workload) {
        return Ok(None);
    }
    let resolved = resolve_resource_limits_from_config(
        state,
        &workload.service_type,
        Some(workload.resource_limits()),
    )
    .map_err(|error| describe(error, shared_types::current_request_locale()))?;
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

async fn restart_builder_to_completion(
    state: &Arc<AppState>,
    app_id: &str,
) -> Result<String, String> {
    let operation = crate::userapp_builder::compute_control::submit(
        state,
        app_id.to_string(),
        UserAppOperationScope::Dev,
        ComputeControlAction::Restart,
        UserAppControlRequest {
            lifecycle_id: None,
            request_id: None,
        },
    )
    .await
    .map_err(|error| {
        describe(
            crate::userapp_builder::control_error(&error),
            shared_types::current_request_locale(),
        )
    })?;
    let operation_id = operation.operation_id;
    let deadline = Instant::now() + BUILDER_WAIT_BUDGET;
    loop {
        let record = state
            .userapp_store
            .get_compute_control(app_id, &operation_id)
            .await
            .map_err(|error| format!("read compute operation {operation_id}: {error}"))?
            .ok_or_else(|| format!("compute operation {operation_id} is gone"))?;
        let view = crate::userapp_builder::compute_control::ComputeOperationView::from(record);
        match view.state {
            ComputeControlState::Succeeded => return Ok(operation_id),
            ComputeControlState::Failed => {
                return Err(format!(
                    "compute operation failed ({}): {}",
                    view.error_code.as_deref().unwrap_or("-"),
                    view.error_message.as_deref().unwrap_or("-")
                ));
            }
            ComputeControlState::Superseded => {
                return Err("superseded by another compute operation".to_string());
            }
            ComputeControlState::Pending
            | ComputeControlState::Running
            | ComputeControlState::RecoveryRequired => {}
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "not finished within {} seconds; check /computer/pod/operations/{app_id}/{operation_id}",
                BUILDER_WAIT_BUDGET.as_secs()
            ));
        }
        tokio::time::sleep(BUILDER_POLL_INTERVAL).await;
    }
}

enum Outcome {
    Agent(Result<Box<HttpResult<RestartPodResponse>>, AppError>),
    Builder(Result<String, String>),
}

/// 这一个工作负载这一轮怎么收场。
enum Step {
    /// 重启已经发出；成败在结果里。
    Done(Outcome),
    /// 复核时现场与计划对不上，没有动它；`observed` 是复核时读到的现场。
    Declined {
        stale: Stale,
        observed: Option<Box<ManagedWorkload>>,
    },
}

impl Outcome {
    fn settle(self, locale: &str) -> (bool, String) {
        match self {
            Outcome::Agent(Ok(response)) => (response.success, response.message),
            Outcome::Agent(Err(error)) => (false, describe(error, locale)),
            Outcome::Builder(Ok(operation_id)) => {
                (true, format!("compute operation {operation_id} succeeded"))
            }
            Outcome::Builder(Err(reason)) => (false, reason),
        }
    }
}

struct Attempt {
    index: usize,
    before: ManagedWorkload,
    outcome: Outcome,
}

struct Report {
    target_images: BTreeMap<String, String>,
    items: Vec<RestartAllPodsItem>,
    attempted: Vec<Attempt>,
}

impl Report {
    /// 重启后回读，逐个核对镜像和 limits；读不到新清单按核对不通过处理。
    fn verify(&mut self, after: Result<BTreeMap<String, ManagedWorkload>, String>, locale: &str) {
        for attempt in std::mem::take(&mut self.attempted) {
            let (succeeded, message) = attempt.outcome.settle(locale);
            let observed = after
                .as_ref()
                .ok()
                .and_then(|after| after.get(&attempt.before.name));
            let requests_changed = observed
                .map(|current| resource_map_changes(&attempt.before.requests, &current.requests))
                .unwrap_or_default();
            let failure = match (&after, observed) {
                (Err(error), _) => Some(format!("the result could not be verified: {error}")),
                (Ok(_), None) => Some("the workload is missing after the restart".to_string()),
                (Ok(_), Some(current)) => verify_workload(current, &attempt.before).err(),
            };
            let spec_preserved = failure.is_none();
            let status = if succeeded && spec_preserved {
                STATUS_OK
            } else {
                STATUS_FAILED
            };
            let message = match failure {
                Some(reason) => format!("{message}; {reason}"),
                None => message,
            };
            if status == STATUS_OK {
                info!(name = %attempt.before.name, "restarted and verified");
            } else {
                warn!(name = %attempt.before.name, %message, "restart did not verify");
            }
            self.items[attempt.index].result = Some(RestartAllPodsResult {
                status: status.to_string(),
                message,
                spec_preserved,
                requests_changed,
            });
        }
    }
}

fn verify_workload(current: &ManagedWorkload, before: &ManagedWorkload) -> Result<(), String> {
    if current.drifted() {
        return Err(format!(
            "image is still {} after the restart, expected {}",
            current.image, current.desired_image
        ));
    }
    if !resource_maps_equal(&current.limits, &before.limits) {
        return Err(format!(
            "limits changed from {:?} to {:?}",
            before.limits, current.limits
        ));
    }
    Ok(())
}

fn summary(items: &[RestartAllPodsItem]) -> RestartAllPodsSummary {
    let result_of = |status: &str| {
        items
            .iter()
            .filter(|item| {
                item.result
                    .as_ref()
                    .is_some_and(|result| result.status == status)
            })
            .count()
    };
    RestartAllPodsSummary {
        total: items.len(),
        drifted: items.iter().filter(|item| item.drifted).count(),
        restarted: result_of(STATUS_OK),
        failed: result_of(STATUS_FAILED),
        skipped: items
            .iter()
            .filter(|item| {
                item.result.is_none()
                    && item.action != ACTION_RESTART
                    && item.action != ACTION_SKIP_LIMIT
            })
            .count(),
        remaining: items
            .iter()
            .filter(|item| item.action == ACTION_SKIP_LIMIT)
            .count(),
    }
}

fn inventory_unavailable(detail: &str) -> AppError {
    let code = shared_types::error_codes::ERR_SERVICE_UNAVAILABLE;
    AppError::from_code(code).with_error_detail(shared_types::ErrorDetail::new(
        code,
        "pod.restart_all.list",
        format!("agent workload inventory is unavailable: {detail}"),
    ))
}

fn describe(error: AppError, locale: &str) -> String {
    let code = match &error {
        AppError::Structured(detail) => detail.code.clone(),
        AppError::AnyhowError(_) | AppError::IoError(_) => {
            shared_types::error_codes::ERR_INTERNAL_SERVER_ERROR.to_string()
        }
    };
    let message = error.into_http_result::<()>(locale).message;
    format!("{code}: {message}")
}
