//! 流量唤醒实现（从 activity_registry.rs 拆出；AppWakeControl trait impl +
//! wake single-flight 合流 + 多副本远端状态兜底）。
//!
//! - [`AppWakeControl::ensure_running`]：hold-and-wait 拉起（scale→1 + 轮询
//!   Ready ≤ wake_timeout），并发请求经 watch channel 合流为一次 scale-up
//!   （Leader/Follower + WakeGuard RAII 广播）；
//! - [`AppWakeControl::remote_wake_pending`] / [`AppWakeControl::remote_serving_pending_result`]：
//!   多副本兜底——内存状态不知情其他副本的 stop/start 时查集群真实状态（moka TTL
//!   缓存节流）；前者只认 stopped，后者把 starting 和物理缺失也算挂起；
//! - [`AppWakeControl::remote_wake_state_fresh`]：连接失败后的首次重试前绕过缓存
//!   重查，区分 stopped/starting/running/missing/unavailable。

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use dashmap::DashMap;
use tokio::sync::watch;
use tokio::time::{Instant, timeout, timeout_at};
use tracing::{debug, warn};

use shared_types::{AppWakeControl, RemoteWakeState, WakeOutcome};

use super::AppActivityRegistry;

/// follower 等待 leader 的额外宽限(leader 的 WakeGuard drop 必先广播,follower 不应先超时)
const WAKE_FOLLOWER_GRACE: Duration = Duration::from_secs(10);
/// leader 异常退出(panic)时广播给 follower 的失败原因
const WAKE_LEADER_ABORTED: &str = "wake leader aborted";
/// 集群真实状态兜底缓存 TTL（`remote_wake_pending` 查询节流，过期自动重查）
pub(super) const REMOTE_STATE_TTL: Duration = Duration::from_secs(30);
/// 兜底缓存容量上限（防 app 海量时内存膨胀）
pub(super) const REMOTE_STATE_MAX_ENTRIES: u64 = 10_000;

/// `get_deployment_status` 的兜底判定快照。
/// 拍板 2026-09-23：手动 stop 与闲置回收统一——stopped 一律可被流量唤醒，
/// wake-on-traffic 注解不再参与档位区分。
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct RemoteState {
    pub(super) stopped: bool,
    pub(super) starting: bool,
    missing: bool,
}

impl RemoteState {
    /// 已停、可被流量唤醒（含手动 stop 与闲置回收）
    pub(super) const STOPPED: Self = Self {
        stopped: true,
        starting: false,
        missing: false,
    };
    pub(super) const STARTING: Self = Self {
        stopped: false,
        starting: true,
        missing: false,
    };
    const MISSING: Self = Self {
        stopped: false,
        starting: false,
        missing: true,
    };
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WakePurpose {
    Existing,
    Serving,
}

fn missing_runtime(app_id: &str) -> shared_types::WakeFailure {
    shared_types::WakeFailure::new(
        shared_types::ERR_CONTAINER_NOT_FOUND,
        "wake_runtime_probe",
        format!("Physical application runtime not found: {app_id}"),
    )
}

/// 进行中的唤醒句柄(leader 持有 `tx`,follower `subscribe` 后等结果)
pub(super) struct WakeHandle {
    pub(super) tx: watch::Sender<Option<WakeOutcome>>,
    pub(super) purpose: WakePurpose,
    pub(super) resource_limits: Option<shared_types::ServiceResourceLimits>,
}

/// RAII 守卫:leader 路径持有。drop 时(含 panic unwind)做两件事:
/// 1. 按句柄身份从 `waking` 移除本代条目，不影响已换代的 flight；
/// 2. 广播并保留 outcome（正常完成或 panic 的 `Failed`），让 follower
///    读到结果后可以重新合流，不再捡到同一个已完成的句柄。
pub(super) struct WakeGuard {
    pub(super) map: Arc<DashMap<String, Arc<WakeHandle>>>,
    pub(super) key: String,
    pub(super) handle: Arc<WakeHandle>,
    /// leader 完成后写入 outcome；panic 时仍为 None → drop 发 `Failed`。
    pub(super) outcome: Option<WakeOutcome>,
}

impl Drop for WakeGuard {
    fn drop(&mut self) {
        let outcome = self
            .outcome
            .take()
            .unwrap_or_else(|| WakeOutcome::Failed(WAKE_LEADER_ABORTED.into()));
        if let dashmap::mapref::entry::Entry::Occupied(entry) = self.map.entry(self.key.clone())
            && Arc::ptr_eq(entry.get(), &self.handle)
        {
            entry.remove();
        }
        // Retire this exact flight before publishing its result: a serving
        // follower may need a new flight after an observation-only failure.
        // Retain the result for followers that have not subscribed yet.
        self.handle.tx.send_replace(Some(outcome));
    }
}

impl AppActivityRegistry {
    async fn probe_remote_state(
        &self,
        app_id: &str,
    ) -> Result<RemoteState, shared_types::WakeFailure> {
        if let Some(state) = self.remote_state.get(app_id) {
            return Ok(state);
        }
        self.probe_remote_state_fresh(app_id).await
    }

    async fn probe_remote_state_fresh(
        &self,
        app_id: &str,
    ) -> Result<RemoteState, shared_types::WakeFailure> {
        let runtime = self.runtime.get().ok_or_else(|| {
            shared_types::WakeFailure::new(
                shared_types::ERR_RUNTIME_UNAVAILABLE,
                "wake_runtime_probe",
                "Runtime is unavailable",
            )
        })?;
        let status = runtime
            .get_deployment_status(app_id)
            .await
            .map_err(|error| {
                let mut failure =
                    crate::utils::map_runtime_error("Read application runtime state", error)
                        .wake_failure("wake_runtime_probe");
                failure.stage = "wake_runtime_probe".into();
                failure
            })?;
        let Some(status) = status else {
            // Physical absence is a successful observation. The caller decides
            // whether this is an observation/tool entry or serving traffic.
            return Ok(RemoteState::MISSING);
        };
        let state = if status.phase == "Error" {
            RemoteState::default()
        } else if status.replicas <= 0 {
            RemoteState::STOPPED
        } else if status.is_starting() {
            RemoteState::STARTING
        } else {
            RemoteState::default()
        };
        self.remote_state.insert(app_id.to_string(), state);
        Ok(state)
    }

    /// Called under the admitted lifecycle operation lock after checking the
    /// authoritative wake policy. Starting replicas are not readiness evidence:
    /// keep traffic routed through the coordinator until completion is confirmed.
    /// Only this pre-mutation boundary may clear an older stale local flag
    /// (e.g. a deletion fence resolved by reconciliation); late failure paths
    /// must not overwrite a newer control's local state.
    pub(crate) fn prepare_traffic_wake(&self, app_id: &str) {
        self.wake_blocked.remove(app_id);
        self.stopped.insert(app_id.to_string());
        self.remote_state.invalidate(app_id);
        self.note_dirty(app_id);
    }

    /// Traffic wake never clears a deletion fence (or a stop landing during
    /// completion). Manual stops no longer set `wake_blocked` (unified wake,
    /// 2026-09-23), so this guard only fences deletion and mid-wake stops.
    pub(crate) fn try_mark_woken(&self, app_id: &str) -> bool {
        if self.wake_blocked.contains(app_id) {
            return false;
        }
        self.stopped.remove(app_id);
        self.last_accessed.insert(app_id.to_string(), Utc::now());
        self.note_dirty(app_id);
        self.remote_state
            .insert(app_id.to_string(), RemoteState::default());
        true
    }

    /// 集群快照为 stopped 时回填内存标记（幂等）。拍板 2026-09-23：手动
    /// stop 与闲置回收统一——stopped 一律可被流量唤醒，不再区分注解档位。
    /// 不 note_dirty：多副本 PG 行本就存在 flush 互覆盖窗口，事实源已转
    /// 集群；启动恢复由 rebuild_stopped_apps 从集群重建，无需依赖本回填落库。
    fn backfill_remote_state(&self, app_id: &str, state: RemoteState) -> bool {
        if !state.stopped {
            return false;
        }
        self.wake_blocked.remove(app_id);
        self.stopped.insert(app_id.to_string());
        debug!("[ACTIVITY] remote stopped backfilled: app_id={app_id}");
        true
    }

    /// The registry only merges callers. Durable admission, runtime identity and
    /// wake policy are checked by the lifecycle coordinator under its operation lock.
    async fn wake_leader(
        &self,
        app_id: &str,
        purpose: WakePurpose,
        resource_limits: Option<shared_types::ServiceResourceLimits>,
        budget: Duration,
    ) -> WakeOutcome {
        let Some(service) = self.coordinator.get().and_then(std::sync::Weak::upgrade) else {
            return WakeOutcome::Failed(shared_types::WakeFailure::new(
                shared_types::ERR_RUNTIME_UNAVAILABLE,
                "wake_coordinator",
                "Activity lifecycle coordinator is unavailable",
            ));
        };
        let outcome = match (purpose, resource_limits) {
            (WakePurpose::Existing, None) => service.wake_app_on_traffic(app_id, budget).await,
            (WakePurpose::Existing, Some(resource_limits)) => {
                service
                    .wake_app_on_traffic_with_resources(app_id, budget, Some(resource_limits))
                    .await
            }
            (WakePurpose::Serving, None) => service.wake_app_for_serving(app_id, budget).await,
            (WakePurpose::Serving, Some(resource_limits)) => {
                service
                    .wake_app_for_serving_with_resources(app_id, budget, Some(resource_limits))
                    .await
            }
        };
        match outcome {
            Ok(outcome) => outcome,
            Err(error) => WakeOutcome::Failed(error.wake_failure("wake")),
        }
    }

    /// Leader 路径:result cell + WakeGuard 保证退出时(含 panic)必广播 outcome 并移除 waking 条目。
    async fn become_leader(
        &self,
        app_id: &str,
        handle: Arc<WakeHandle>,
        budget: Duration,
    ) -> WakeOutcome {
        let mut guard = WakeGuard {
            map: self.waking.clone(),
            key: app_id.to_string(),
            handle: handle.clone(),
            outcome: None,
        };
        let r = self
            .wake_leader(
                app_id,
                handle.purpose,
                handle.resource_limits.clone(),
                budget,
            )
            .await;
        // 写入 outcome；guard 在函数返回/panic unwind 时 drop → 广播给 follower + 移除 waking 条目。
        guard.outcome = Some(r.clone());
        r
    }

    /// Follower 路径:subscribe + 等 leader 广播(WakeGuard drop 必 send 一次)。
    async fn join_as_follower(&self, handle: Arc<WakeHandle>) -> WakeOutcome {
        let mut rx = handle.tx.subscribe();
        // leader 可能已 finished(borrow 拿到 Some)
        if let Some(outcome) = rx.borrow().clone() {
            return outcome;
        }
        match timeout(self.wake_timeout + WAKE_FOLLOWER_GRACE, rx.changed()).await {
            Ok(Ok(())) => rx
                .borrow()
                .clone()
                .unwrap_or(WakeOutcome::Failed("no outcome".into())),
            Ok(Err(_)) => WakeOutcome::Failed(WAKE_LEADER_ABORTED.into()),
            Err(_) => WakeOutcome::Timeout(shared_types::WakeFailure::timeout(
                "wake_follower_wait",
                None,
                false,
            )),
        }
    }
}

#[async_trait::async_trait]
impl AppWakeControl for AppActivityRegistry {
    fn is_stopped(&self, app_id: &str) -> bool {
        self.stopped.contains(app_id)
            || self.wake_blocked.contains(app_id)
            || self.recycling.contains_key(app_id)
    }

    /// The advisory proxy trait only carries a boolean. Errors are not cached;
    /// the control entry below uses the fallible probe and never reports success
    /// from a failed runtime query. Starting workloads are not "pending": their
    /// pod is already running and tool/read traffic connects to it directly.
    async fn remote_wake_pending(&self, app_id: &str) -> bool {
        match self.probe_remote_state(app_id).await {
            Ok(state) => self.backfill_remote_state(app_id, state),
            Err(error) => {
                warn!(%app_id, %error, "Remote application state probe failed");
                false
            }
        }
    }

    async fn remote_wake_pending_result(
        &self,
        app_id: &str,
    ) -> Result<bool, shared_types::WakeFailure> {
        self.probe_remote_state(app_id).await.and_then(|state| {
            if state.missing {
                Err(missing_runtime(app_id))
            } else {
                Ok(self.backfill_remote_state(app_id, state))
            }
        })
    }

    async fn remote_serving_pending_result(
        &self,
        app_id: &str,
    ) -> Result<bool, shared_types::WakeFailure> {
        self.probe_remote_state(app_id).await.map(|state| {
            state.missing || self.backfill_remote_state(app_id, state) || state.starting
        })
    }

    async fn remote_wake_state_fresh(&self, app_id: &str) -> RemoteWakeState {
        // Error and missing workloads must not become starting via a stale
        // cache. Only a new observation may authorize recovery after a 502.
        let runtime = match self.runtime.get() {
            Some(runtime) => runtime,
            None => return RemoteWakeState::Unavailable,
        };
        match runtime.get_deployment_status(app_id).await {
            Ok(Some(status)) if status.phase == "Error" => {
                self.remote_state.invalidate(app_id);
                RemoteWakeState::Unavailable
            }
            Ok(Some(status)) if status.replicas <= 0 => {
                self.remote_state.invalidate(app_id);
                RemoteWakeState::WakePending
            }
            Ok(Some(status)) if status.is_starting() => {
                self.remote_state.invalidate(app_id);
                RemoteWakeState::Starting
            }
            Ok(Some(_)) => {
                self.remote_state.invalidate(app_id);
                RemoteWakeState::Running
            }
            Ok(None) => {
                self.remote_state.invalidate(app_id);
                RemoteWakeState::Missing
            }
            Err(error) => {
                self.remote_state.invalidate(app_id);
                warn!(%app_id, %error, "Fresh application state probe failed");
                RemoteWakeState::Unavailable
            }
        }
    }

    fn wake_timeout(&self) -> Duration {
        self.wake_timeout
    }

    async fn ensure_running(&self, app_id: &str) -> WakeOutcome {
        self.ensure_running_inner(app_id, WakePurpose::Existing, None)
            .await
    }

    async fn ensure_serving(&self, app_id: &str) -> WakeOutcome {
        self.ensure_running_inner(app_id, WakePurpose::Serving, None)
            .await
    }

    async fn ensure_running_with_resource_limits(
        &self,
        app_id: &str,
        resource_limits: Option<shared_types::ServiceResourceLimits>,
    ) -> WakeOutcome {
        self.ensure_running_inner(app_id, WakePurpose::Existing, resource_limits)
            .await
    }

    async fn ensure_serving_with_resource_limits(
        &self,
        app_id: &str,
        resource_limits: Option<shared_types::ServiceResourceLimits>,
    ) -> WakeOutcome {
        self.ensure_running_inner(app_id, WakePurpose::Serving, resource_limits)
            .await
    }
}

impl AppActivityRegistry {
    /// 单一入口。拍板 2026-09-23：被动流量与显式动作（pod/ensure）语义统一
    /// ——有请求即唤醒，不再有手动停档区分。
    async fn ensure_running_inner(
        &self,
        app_id: &str,
        purpose: WakePurpose,
        resource_limits: Option<shared_types::ServiceResourceLimits>,
    ) -> WakeOutcome {
        let deadline = Instant::now() + self.wake_timeout;
        // 回收过渡期的请求必须等 scale0 完成,再由唤醒 single-flight scale1。
        self.wait_for_recycle_transition(app_id).await;
        // Local stop flags may outlive an operation completed by another replica.
        // The coordinator validates durable state and live policy before mutation.
        if !self.stopped.contains(app_id) && !self.wake_blocked.contains(app_id) {
            // 多副本兜底：内存无记录不代表集群在跑（其他副本 stop 后本副本
            // 不知情；本副本重启后未覆盖）。查集群真实 replicas（TTL 缓存
            // 节流），查到 stopped 会回填内存标记，继续走下方唤醒流程。
            match self.probe_remote_state(app_id).await {
                Ok(state) => {
                    if state.missing && purpose == WakePurpose::Existing {
                        return WakeOutcome::Failed(missing_runtime(app_id));
                    }
                    self.backfill_remote_state(app_id, state);
                }
                Err(error) => return WakeOutcome::Failed(error),
            }
        }
        let mut retried_existing_observation = false;
        loop {
            let budget = if purpose == WakePurpose::Serving {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return WakeOutcome::Timeout(shared_types::WakeFailure::timeout(
                        "wake_wait",
                        None,
                        false,
                    ));
                }
                remaining
            } else {
                self.wake_timeout
            };
            // A cached count is only a hint. The leader revalidates identity and
            // physical state under the application operation lock. No DashMap
            // entry guard is retained across an await.
            let role = match self.waking.entry(app_id.to_string()) {
                dashmap::mapref::entry::Entry::Occupied(e) => WakeRole::Follower(e.get().clone()),
                dashmap::mapref::entry::Entry::Vacant(e) => {
                    let (tx, _rx) = watch::channel(None::<WakeOutcome>);
                    let handle = Arc::new(WakeHandle {
                        tx,
                        purpose,
                        resource_limits: resource_limits.clone(),
                    });
                    e.insert(handle.clone());
                    WakeRole::Leader(handle)
                }
            };
            let (followed_purpose, outcome) = match role {
                WakeRole::Leader(handle) => {
                    return self.become_leader(app_id, handle, budget).await;
                }
                WakeRole::Follower(handle) => {
                    let followed_purpose = handle.purpose;
                    let outcome = if purpose == WakePurpose::Serving {
                        match timeout_at(deadline, self.join_as_follower(handle)).await {
                            Ok(outcome) => outcome,
                            Err(_) => WakeOutcome::Timeout(shared_types::WakeFailure::timeout(
                                "wake_follower_wait",
                                None,
                                false,
                            )),
                        }
                    } else {
                        self.join_as_follower(handle).await
                    };
                    (followed_purpose, outcome)
                }
            };
            let observation_only_missing = matches!(
                &outcome,
                WakeOutcome::Failed(failure)
                    if failure.code.as_ref() == shared_types::ERR_CONTAINER_NOT_FOUND
                        && failure.cause_code.as_ref() == shared_types::ERR_CONTAINER_NOT_FOUND
                        && failure.operation_id.is_none()
                        && failure.blocker.is_none()
                        && failure.command_diagnostic.is_none()
            );
            if purpose != WakePurpose::Serving
                || followed_purpose != WakePurpose::Existing
                || retried_existing_observation
                || !observation_only_missing
            {
                return outcome;
            }
            // A tool/observation leader could not create a missing workload.
            // Its flight was retired before this result was published. Rejoin
            // once with serving authority and only the original remaining budget.
            retried_existing_observation = true;
        }
    }
}

enum WakeRole {
    Leader(Arc<WakeHandle>),
    Follower(Arc<WakeHandle>),
}
