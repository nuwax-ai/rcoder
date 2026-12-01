//! 独占准入之下的复核：轮到这个工作负载时，现场还和计划时一样吗。
//!
//! 批量重启的清单只在开头读一次。工作负载多的集群一轮要跑很久，轮到后面某个的时候清单可能已经是
//! 几小时前的了：中间它可能被别的操作重建（比如这个用户来了一次会议）、改了规格、缩容或者删掉。
//! 计划里的资源限制是照着旧实例反推并预演过的，照着它停旧建新，停掉的是新实例，建回去的是旧规格。
//! 所以每个工作负载在拿到独占准入之后、停旧实例之前重读一次：对不上就不动它，留给下一次调用。
//!
//! 复核要在独占准入之下做才有意义：会重建这个工作负载的常规操作（ensure、chat、单个重启、闲置回收、
//! 另一次批量重启）都要先拿同一个工作负载的准入，读到的现场就是接下来要停的那个。RBD 迁移编排不拿
//! 这把准入，与它并发时这次重启可能按失败报。读不到现场也不停：宁可不重启这一个。

use std::sync::Arc;

use container_runtime_api::{ManagedWorkload, resource_maps_equal};
use shared_types::AppError;

use super::super::types::RestartPodRequest;
use super::execute::{
    ACTION_SKIP_ALIGNED, ACTION_SKIP_CHANGED, ACTION_SKIP_GONE, ACTION_SKIP_STOPPED,
};
use crate::app_state::AppState;

/// 现场与计划对不上的几种情形。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stale {
    /// 工作负载已经不在了。
    Gone,
    /// 同名的工作负载换了一批身份（服务类型、标识或身份环境变量变了）。
    Replaced,
    /// 已经缩容到 0。
    Stopped,
    /// 已经是当前配置的镜像了，而这一批只重启有漂移的。
    Aligned,
    /// limits 与计划时不一样，计划里预演过的资源限制不再适用。
    LimitsChanged,
}

/// 计划时的快照与独占准入之下重读到的现场对不对得上。
pub(super) fn verify(
    planned: &ManagedWorkload,
    current: Option<&ManagedWorkload>,
    only_drifted: bool,
) -> Result<(), Stale> {
    let Some(current) = current else {
        return Err(Stale::Gone);
    };
    if current.service_type != planned.service_type
        || current.identifier != planned.identifier
        || current.identity_env != planned.identity_env
    {
        return Err(Stale::Replaced);
    }
    if !current.running() {
        return Err(Stale::Stopped);
    }
    if only_drifted && !current.drifted() {
        return Err(Stale::Aligned);
    }
    if !resource_maps_equal(&current.limits, &planned.limits) {
        return Err(Stale::LimitsChanged);
    }
    Ok(())
}

impl Stale {
    /// 报告里的动作与原因。
    pub(super) fn describe(self) -> (&'static str, String) {
        match self {
            Stale::Gone => (
                ACTION_SKIP_GONE,
                "the workload was removed after the plan was made; the next start applies the current template"
                    .to_string(),
            ),
            Stale::Replaced => (
                ACTION_SKIP_CHANGED,
                "the workload was replaced by a different identity after the plan was made; run again to pick up its current identity"
                    .to_string(),
            ),
            Stale::Stopped => (
                ACTION_SKIP_STOPPED,
                "scaled to 0 after the plan was made; the next start applies the current template"
                    .to_string(),
            ),
            Stale::Aligned => (
                ACTION_SKIP_ALIGNED,
                "aligned by another operation after the plan was made".to_string(),
            ),
            Stale::LimitsChanged => (
                ACTION_SKIP_CHANGED,
                "the limits changed after the plan was made; run again to restart it with its current limits"
                    .to_string(),
            ),
        }
    }
}

/// 复核没能完成（这一次重启按失败计），或者现场与计划对不上（不动它）。
#[derive(Debug)]
pub(super) enum Abort {
    Restart(AppError),
    /// `observed` 是重读到的现场（工作负载已经不在就是 `None`）：报告里按它写现状。
    Declined {
        stale: Stale,
        observed: Option<Box<ManagedWorkload>>,
    },
}

impl From<AppError> for Abort {
    fn from(error: AppError) -> Self {
        Self::Restart(error)
    }
}

/// 一个工作负载的复核：记着计划时的快照。
pub(super) struct Review {
    planned: ManagedWorkload,
    only_drifted: bool,
}

impl Review {
    pub(super) fn new(planned: &ManagedWorkload, only_drifted: bool) -> Self {
        Self {
            planned: planned.clone(),
            only_drifted,
        }
    }

    /// 重读这个工作负载，与计划比对；对得上就原样放行请求。
    pub(super) async fn run(
        self,
        state: Arc<AppState>,
        request: RestartPodRequest,
    ) -> Result<RestartPodRequest, Abort> {
        let current = state
            .runtime()
            .list_agent_workloads()
            .await
            .map_err(|error| review_unavailable(&error.to_string()))?
            .into_iter()
            .find(|workload| workload.name == self.planned.name);
        match verify(&self.planned, current.as_ref(), self.only_drifted) {
            Ok(()) => Ok(request),
            Err(stale) => Err(Abort::Declined {
                stale,
                observed: current.map(Box::new),
            }),
        }
    }
}

/// 复核读不到现场。原因要进批量重启的报告（`execute::describe` 取的是错误码加这里的话），
/// 所以用自定义文案而不是只带错误码。
fn review_unavailable(detail: &str) -> AppError {
    AppError::with_message(
        shared_types::error_codes::ERR_SERVICE_UNAVAILABLE,
        format!("the workload could not be re-read before stopping it: {detail}"),
    )
}
