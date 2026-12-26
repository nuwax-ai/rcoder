//! 动手之前的复核：轮到这个工作负载时，现场还和计划时一样吗，有没有任务在跑。
//!
//! 清单只在开头读一次。工作负载多的一轮要跑很久，轮到后面某个的时候清单可能已经是
//! 几小时前的了：中间它可能被别的操作重建（比如这个用户来了一次会议）、改了规格、缩容或者删掉。
//! 计划里的资源限制是照着旧实例反推并预演过的，照着它停旧建新，停掉的是新实例，建回去的是旧规格。
//! 所以每个工作负载在拿到独占准入之后、停旧实例之前重读一次：对不上就不动它，留给下一次调用。
//!
//! "对不上"认的是同一个实例：身份环境变量、运行状态、是否还需要追平、limits 之外还比对象的
//! UID——删掉重建的同名工作负载这些都可以原样不变，只有 UID 认得出它已经不是计划里的那一个。
//! 选了跳过任务在跑的沙箱时，这里再实时查一次任务状态。
//!
//! 复核要在独占准入之下做才有意义：会重建这个工作负载的常规操作（ensure、chat、单个重启、闲置回收、
//! 另一次批量重启）都要先拿同一个工作负载的准入，读到的现场就是接下来要停的那个。
//!
//! userApp 两类的重启是离线的持久化操作，没有可以插复核的独占准入：提交之前尽力争读一次
//! （[`review_now`]）。读和提交之间仍有窗口；它们各自的重启路径本来就保留资源和数据卷。

use std::sync::Arc;

use container_runtime_api::{ManagedWorkload, resource_maps_equal};
use rcoder_engine::sandbox_reconcile::busy::{self, BusyVerdict, TaskProbe};
use shared_types::AppError;

use super::super::types::RestartPodRequest;
use super::plan::{self, Entry, Options};
use crate::app_state::AppState;

/// 现场与计划对不上的几种情形。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Stale {
    /// 工作负载已经不在了。
    Gone,
    /// 同名的工作负载换了一批身份（服务类型、标识或身份环境变量变了）。
    Replaced,
    /// 已经停止（缩容到 0，或 Docker 容器不在运行）。
    Stopped,
    /// 已经不需要追平了。
    Aligned,
    /// limits 与计划时不一样，计划里预演过的资源限制不再适用。
    LimitsChanged,
    /// 同名的工作负载被删掉重建过（UID 变了），身份、运行状态、镜像和 limits 都还能对上。
    Recreated,
    /// 任务在跑。
    Busy(String),
    /// 任务状态判断不了。未知不等于没有任务。
    UnknownBusy(String),
    /// 另一个操作正持有这个沙箱的准入。
    AdmissionHeld(String),
    /// 选了纳入环境变量差异，但比不了：判断不了还要不要追平，不动它。
    EnvUnknown(String),
}

impl Stale {
    /// 报告里的动作与原因。
    pub(super) fn describe(self) -> (shared_types::ReconcileAction, String) {
        use shared_types::ReconcileAction as Action;
        match self {
            Self::Gone => (
                Action::SkipChanged,
                "the workload was removed after the plan was made; the next start applies the current template"
                    .to_string(),
            ),
            Self::Replaced => (
                Action::SkipChanged,
                "the workload was replaced by a different identity after the plan was made; run again to pick up its current identity"
                    .to_string(),
            ),
            Self::Stopped => (
                Action::SkipStopped,
                format!(
                    "{} after the plan was made",
                    plan::NOT_RUNNING_REASON
                ),
            ),
            Self::Aligned => (
                Action::SkipAligned,
                "aligned by another operation after the plan was made".to_string(),
            ),
            Self::LimitsChanged => (
                Action::SkipChanged,
                "the limits changed after the plan was made; run again to restart it with its current limits"
                    .to_string(),
            ),
            Self::Recreated => (
                Action::SkipChanged,
                "the workload was recreated after the plan was made; run again to restart the current instance"
                    .to_string(),
            ),
            Self::Busy(reason) => (Action::SkipBusy, reason),
            Self::UnknownBusy(reason) => (Action::SkipUnknownBusy, reason),
            Self::AdmissionHeld(reason) => (Action::SkipAdmissionHeld, reason),
            Self::EnvUnknown(reason) => (
                Action::SkipUnknownState,
                format!("environment could not be compared: {reason}"),
            ),
        }
    }
}

/// 计划时的快照与重读到的现场对不对得上。
pub(super) fn verify(
    planned: &Entry,
    current: Option<&ManagedWorkload>,
    current_hints: &[String],
    options: &Options,
) -> Result<(), Stale> {
    let Some(current) = current else {
        return Err(Stale::Gone);
    };
    if current.service_type != planned.workload.service_type
        || current.identifier != planned.workload.identifier
        || current.identity_env != planned.workload.identity_env
    {
        return Err(Stale::Replaced);
    }
    if !current.running() {
        return Err(Stale::Stopped);
    }
    // 用重读到的模板重新分类，环境变量提示也按它重算：选了纳入环境变量差异时口径才一致。
    let current_entry = plan::classify(current.clone(), current_hints.to_vec());
    if !options.needs(&current_entry) {
        return Err(Stale::Aligned);
    }
    if !resource_maps_equal(&current.limits, &planned.workload.limits) {
        return Err(Stale::LimitsChanged);
    }
    // 物理身份放在最后比：重建之后的那个若已停止、已对齐或改了 limits，报那一条更准确，
    // 也更说明下一步（不用重跑）。其余都对得上时，计划里的这个实例确实已经不在了。
    if current.uid != planned.workload.uid {
        return Err(Stale::Recreated);
    }
    Ok(())
}

/// 复核没能完成（这一次按失败计），或者现场与计划对不上（不动它）。
#[derive(Debug)]
pub(super) enum Abort {
    Restart(AppError),
    Declined { stale: Stale },
}

impl From<AppError> for Abort {
    fn from(error: AppError) -> Self {
        Self::Restart(error)
    }
}

/// 重读 `planned` 这个工作负载，与计划比对；选了跳过任务在跑的，再实时查一次任务状态。
/// 对得上就交出现场，调用方接着重启；对不上报 [`Abort::Declined`]，
/// 读不到报 [`Abort::Restart`]——两种都不碰实例。
pub(super) async fn review_now(
    state: &AppState,
    planned: &Entry,
    options: &Options,
    probe: &dyn TaskProbe,
) -> Result<Option<ManagedWorkload>, Abort> {
    let current = state
        .runtime()
        .get_agent_workload(planned.name())
        .await
        .map_err(|error| review_unavailable(&error.to_string()))?;
    // 选了纳入环境变量差异时，提示参与"还要不要追平"的判断；这时比不了就不能放行：
    // 当成没有差异去重启，或者当成已对齐去跳过，都是猜。
    let hints = match current.as_ref() {
        Some(current) if options.include_env_drift => {
            match super::env_hints::env_hints(state, current).await {
                Ok(hints) => hints,
                Err(reason) => {
                    return Err(Abort::Declined {
                        stale: Stale::EnvUnknown(reason),
                    });
                }
            }
        }
        Some(_) | None => Vec::new(),
    };
    verify(planned, current.as_ref(), &hints, options)
        .map_err(|stale| Abort::Declined { stale })?;
    if options.skip_busy {
        match busy::evaluate(state, probe, current.as_ref().unwrap_or(&planned.workload)).await {
            BusyVerdict::Idle => {}
            BusyVerdict::Busy(reason) => {
                return Err(Abort::Declined {
                    stale: Stale::Busy(reason),
                });
            }
            BusyVerdict::Unknown(reason) => {
                return Err(Abort::Declined {
                    stale: Stale::UnknownBusy(reason),
                });
            }
        }
    }
    Ok(current)
}

/// 普通 agent 工作负载的复核：记着计划时的快照，在独占准入之下运行。
pub(super) struct Review {
    planned: Entry,
    options: Options,
}

impl Review {
    pub(super) fn new(planned: Entry, options: Options) -> Self {
        Self { planned, options }
    }

    /// 重读这个工作负载，与计划比对；对得上就原样放行请求。
    pub(super) async fn run(
        self,
        state: Arc<AppState>,
        probe: Arc<dyn TaskProbe>,
        request: RestartPodRequest,
    ) -> Result<RestartPodRequest, Abort> {
        review_now(&state, &self.planned, &self.options, probe.as_ref()).await?;
        Ok(request)
    }
}

/// 复核读不到现场。原因要进操作的记录（调用方取的是错误码加这里的话），
/// 所以用自定义文案而不是只带错误码。
fn review_unavailable(detail: &str) -> AppError {
    AppError::with_message(
        shared_types::error_codes::ERR_SERVICE_UNAVAILABLE,
        format!("the workload could not be re-read before restarting it: {detail}"),
    )
}
