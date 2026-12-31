//! Userapp 活动追踪与流量唤醒接口（trait）
//!
//! 支撑「闲置自动回收 + 流量唤醒」特性：
//! - [`AppAccessTracker`]（短期身份缓存，miss 异步刷新）由 Pingora 代理热路径调用，记录每个 Userapp 的最近 HTTP 访问时间，
//!   作为闲置回收的活动信号。缓存命中不查库；并发 miss 合流并重新核验 lifecycle。
//! - [`AppWakeControl`]（异步）由 Pingora 在请求过滤阶段和连接失败恢复时调用：应用业务流量在
//!   stopped/starting 时 hold-and-wait 到应用就绪，超时返回 [`WakeOutcome::Timeout`]；
//!   工具族只在 stopped 时唤醒，starting 直连运行中的容器。工具族唤醒失败或超时、
//!   而运行容器已经在时也直连（[`running_workload_present`]），入口连不上才交回唤醒失败。
//!
//! 两个 trait 仅暴露 Pingora 代理层（跨 crate 消费者）需要的方法（ISP：接口最小化）。
//! 其余同 crate 调用者（AppService / 回收扫描器）持具体 `AppActivityRegistry` 类型，直接用其 pub 方法
//! （`last_accessed_at` / `mark_running` / `mark_stopped` / `is_waking` / `seed_accessed`）。

use std::sync::Arc;

/// Userapp HTTP 访问追踪；使用已核验并可失效的 lifecycle 缓存登记该代次活动。
///
/// 由 Pingora `request_filter` 对 `/api/v1/userapp/proxy/app/prod/{user_id}/{app_id}/...` 路由调用。
/// 存储查证失败不得将旧活动时间重新绑定到新的 lifecycle。
#[async_trait::async_trait]
pub trait AppAccessTracker: Send + Sync {
    /// 记录 app 的最近一次真实 HTTP 访问（实现内部节流）。
    /// 返回该次登记使用的实际时间；None 表示身份未确认或已换代，不能报告保活成功。
    async fn touch(&self, app_id: &str) -> Option<chrono::DateTime<chrono::Utc>>;
}

/// 唤醒结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeOutcome {
    /// 已就绪（本次唤醒成功，或本就 Running）
    Ready,
    /// 调用前已是 Running（无需唤醒）
    AlreadyRunning,
    /// 唤醒超时：携带执行阶段和结果证据，不能据此宣称 app 仍在启动。
    Timeout(WakeFailure),
    /// 唤醒失败（scale 失败、runtime 未就绪、app 进入 Error 相等）
    Failed(WakeFailure),
    /// Another durable or runtime operation owns the prod execution slot.
    Blocked {
        message: String,
        blocker: crate::UserAppOperationBlocker,
    },
}

/// 唤醒没有带来可用运行实例时交回调用方的结果（已就绪不在其中）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeSetback {
    /// 另一个持久化或运行时操作占着执行槽。
    Blocked {
        message: String,
        blocker: crate::UserAppOperationBlocker,
    },
    /// 唤醒超时或失败，运行容器不在或它的入口没等到。
    Failed(WakeFailure),
}

impl WakeSetback {
    pub fn into_app_error(self) -> crate::AppError {
        match self {
            Self::Blocked { message, blocker } => {
                crate::AppError::conflict(&message).with_blocker(blocker)
            }
            Self::Failed(failure) => failure.into_app_error(),
        }
    }
}

/// 核对运行容器状态的时间上限。
const RUNNING_WORKLOAD_CHECK: std::time::Duration = std::time::Duration::from_secs(5);

/// 运行容器是否已经在：只读核对一次集群真实状态（有界），starting 与 running
/// 都算在——starting 涵盖“工作负载在但未就绪”。
///
/// 两处使用，都只针对工具与只读入口：
/// - 唤醒没有等到就绪之后决定是否改走直连。业务启动失败的应用永远等不到就绪，
///   但容器在跑：日志、文件、终端这类入口照常可用，不必把唤醒的失败交回用户。
///   Pod 还没起来的 starting 入口连不上，调用方连不上时要交回原来的唤醒失败。
/// - 核对 stopped 标记是否已过期（唤醒没等到就绪时标记会留到下次成功唤醒）。
///
/// 应用业务流量不要用：失败的应用对外必须以失败结束。
pub async fn running_workload_present(wc: &dyn AppWakeControl, app_id: &str) -> bool {
    present_workload_within(wc, app_id, RUNNING_WORKLOAD_CHECK).await
}

async fn present_workload_within(
    wc: &dyn AppWakeControl,
    app_id: &str,
    budget: std::time::Duration,
) -> bool {
    matches!(
        tokio::time::timeout(budget, wc.remote_wake_state_fresh(app_id)).await,
        Ok(RemoteWakeState::Starting | RemoteWakeState::Running)
    )
}

/// Immutable failure from the original wake attempt, shared with its followers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeFailure {
    pub code: Arc<str>,
    pub cause_code: Arc<str>,
    pub stage: Arc<str>,
    pub message: String,
    pub retryable: bool,
    pub operation_id: Option<String>,
    pub blocker: Option<Box<crate::UserAppOperationBlocker>>,
    pub command_diagnostic: Option<Box<crate::PgCommandDiagnostic>>,
}

impl WakeFailure {
    pub fn new(
        code: impl Into<Arc<str>>,
        stage: impl Into<Arc<str>>,
        message: impl Into<String>,
    ) -> Self {
        let code = code.into();
        Self {
            cause_code: Arc::clone(&code),
            code,
            stage: stage.into(),
            message: message.into(),
            retryable: false,
            operation_id: None,
            blocker: None,
            command_diagnostic: None,
        }
    }

    pub fn timeout(stage: &'static str, operation_id: Option<String>, retryable: bool) -> Self {
        Self {
            operation_id,
            retryable,
            ..Self::new(
                crate::ERR_RUNTIME_TIMEOUT,
                stage,
                "Application wake deadline exceeded",
            )
        }
    }

    pub fn unknown_timeout(stage: &'static str, operation_id: String) -> Self {
        Self {
            code: crate::ERR_OPERATION_OUTCOME_UNKNOWN.into(),
            cause_code: crate::ERR_RUNTIME_TIMEOUT.into(),
            ..Self::timeout(stage, Some(operation_id), false)
        }
    }

    pub fn into_app_error(self) -> crate::AppError {
        let detail = crate::ErrorDetail::new(
            self.cause_code.as_ref(),
            self.stage.as_ref(),
            self.message.clone(),
        )
        .with_retryable(self.retryable);
        let mut error = match self.command_diagnostic {
            Some(diagnostic) => diagnostic.into_app_error(
                self.code.as_ref(),
                self.cause_code.as_ref(),
                self.stage.as_ref(),
                &self.message,
                self.retryable,
            ),
            None => crate::AppError::with_message(self.code.as_ref(), self.message)
                .with_error_detail(detail),
        };
        // Parent identity was captured before dispatch; never replace it with a child observation.
        if let Some(operation_id) = self.operation_id {
            error = error.with_operation_id(operation_id);
        }
        if let Some(blocker) = self.blocker {
            error = error.with_blocker(*blocker);
        }
        error
    }
}

impl From<String> for WakeFailure {
    fn from(message: String) -> Self {
        Self::new(crate::ERR_USERAPP_WAKE_FAILED, "wake", message)
    }
}
impl From<&str> for WakeFailure {
    fn from(message: &str) -> Self {
        Self::from(message.to_owned())
    }
}
impl std::fmt::Display for WakeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// A fresh runtime observation after a failed upstream connection. Cached
/// Running observations are intentionally bypassed at this recovery boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteWakeState {
    /// Stopped workload (replicas==0): an ordinary wake (scale-up) is required.
    WakePending,
    /// Workload exists and is not ready yet (replicas>0, ready<replicas, not
    /// Error). Tool/read routes forward to the running pod directly and must not
    /// wait for readiness; real application traffic still wakes/waits.
    Starting,
    Running,
    /// The runtime was queried successfully and its physical workload is absent.
    /// Only an application-traffic entry may authorize reconstruction from the
    /// retained deployment. Observation and tool access remain read-only here.
    Missing,
    Unavailable,
}

/// UserApp 流量唤醒控制。
///
/// 应用业务流量在 stopped 或 starting 时调用 [`AppWakeControl::ensure_serving`]，
/// hold-and-wait 到 Running；工具/只读路由只在 stopped 时调用
/// [`AppWakeControl::ensure_running`]，starting 不等待（容器已在跑，直连现有
/// 实例），缺失的运行负载不重建。并发请求由实现内部合流为一次 scale-up。
/// 唤醒没等到就绪时 stopped 标记会保留到下次成功唤醒，容器其实在跑的判定用
/// [`running_workload_present`]，不看标记。
#[async_trait::async_trait]
pub trait AppWakeControl: Send + Sync {
    /// app 是否处于 stopped（scale replicas==0）。读内存表，O(1)，供 Pingora 快速短路。
    fn is_stopped(&self, app_id: &str) -> bool;

    /// Ensure a stopped application is running, subject to durable lifecycle
    /// admission and physical identity fences. 拍板 2026-09-23：手动 stop 与
    /// 闲置回收统一——被动流量（rcoder-proxy/文件转发）与显式动作
    /// （pod/ensure）共用本语义，有请求即唤醒。Local flags are advisory
    /// across replicas; the coordinator validates ownership under the
    /// operation lock before mutation. Concurrent callers share the same
    /// bounded wake result.
    async fn ensure_running(&self, app_id: &str) -> WakeOutcome;

    /// Serve real production application traffic. In addition to starting an
    /// existing stopped workload, an implementation may restore a physically
    /// missing workload from the current application's retained deployment.
    /// Queries and tool access must keep using their observation or existing
    /// workload paths; they do not authorize deployment reconstruction.
    async fn ensure_serving(&self, app_id: &str) -> WakeOutcome {
        self.ensure_running(app_id).await
    }

    /// Like [`Self::ensure_running`], carrying optional request-scoped
    /// `x-resource-*` limits so a cold wake can apply them in the same start
    /// write. Implementations that cannot apply overrides may use the default
    /// (ignore them only for observation-compatible callers); production
    /// runtimes override this to apply or explicitly reject them.
    async fn ensure_running_with_resource_limits(
        &self,
        app_id: &str,
        _resource_limits: Option<crate::ServiceResourceLimits>,
    ) -> WakeOutcome {
        self.ensure_running(app_id).await
    }

    /// Like [`Self::ensure_serving`], carrying optional request-scoped
    /// `x-resource-*` limits for the serving wake/restoration path.
    async fn ensure_serving_with_resource_limits(
        &self,
        app_id: &str,
        _resource_limits: Option<crate::ServiceResourceLimits>,
    ) -> WakeOutcome {
        self.ensure_serving(app_id).await
    }

    /// Remote stopped status (replicas==0) that needs an ordinary scale-up
    /// wake, cached to keep hot requests cheap. A starting workload is NOT
    /// pending here: tools/read routes forward to its running pod directly;
    /// serving traffic uses [`Self::remote_serving_pending_result`].
    /// Probe errors do not authorize a wake and are not cached.
    async fn remote_wake_pending(&self, _app_id: &str) -> bool {
        false
    }

    /// 只返回"需要普通拉起（stopped）"的挂起状态及只读查询失败原因；
    /// missing 返回 Err（工具/只读入口不授权重建）；starting 返回 Ok(false)。
    /// 旧实现默认复用 bool advisory 接口。
    /// Err 不授权唤醒，不缓存为 running 或 starting。
    async fn remote_wake_pending_result(&self, app_id: &str) -> Result<bool, WakeFailure> {
        Ok(self.remote_wake_pending(app_id).await)
    }

    /// Read-only routing hint for actual production application traffic. A
    /// confirmed missing physical workload may require `ensure_serving`; a
    /// query error never grants permission to create a replacement.
    async fn remote_serving_pending_result(&self, app_id: &str) -> Result<bool, WakeFailure> {
        self.remote_wake_pending_result(app_id).await
    }

    /// Bypass the advisory cache after an actual upstream connection failure.
    /// Physical absence is Missing; a workload whose rollout reached Error, a
    /// query failure or a missing runtime handle is Unavailable. Only a serving
    /// entry may reconstruct a Missing workload.
    async fn remote_wake_state_fresh(&self, _app_id: &str) -> RemoteWakeState {
        RemoteWakeState::Unavailable
    }

    /// One budget covers lifecycle wake and connection recovery for a request.
    fn wake_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(60)
    }
}

/// Userapp 活动状态的持久化行（AppActivityRegistry ↔ 存储后端的数据载体）
#[derive(Debug, Clone)]
pub struct ActivityRow {
    /// Userapp 应用 ID
    pub app_id: String,
    /// Captured lifecycle identity; delayed activity must never follow app_id reuse.
    pub lifecycle_id: String,
    pub lifecycle_epoch: i64,
    /// 最近真实 HTTP 访问时间（wall-clock；None=从未访问）
    pub last_accessed: Option<chrono::DateTime<chrono::Utc>>,
}

/// AppActivityRegistry 的影子持久化契约（跨 crate：app_manager 产出/消费，rcoder-storage 实现）
///
/// registry 本体保持内存单例语义（wake single-flight/RecycleTransition 是进程内协调机制），
/// 本契约只负责数据的跨重启持久化：flusher 周期批量落库、启动时全量加载回内存。
/// 实现须保证幂等（upsert）。
#[async_trait::async_trait]
pub trait ActivityPersistence: Send + Sync {
    /// 批量 upsert 活动状态行（flusher 每 ~5s 调用）
    async fn flush_batch(&self, rows: Vec<ActivityRow>) -> anyhow::Result<()>;

    /// 全量加载（启动时调用；空表返回空 Vec）
    async fn load_all(&self) -> anyhow::Result<Vec<ActivityRow>>;

    /// 删除单行（forget_app/delete_app 后调用）
    async fn delete(&self, app_id: &str, lifecycle_id: &str) -> anyhow::Result<()>;
}

#[cfg(test)]
mod running_workload_tests {
    use super::*;

    /// 按脚本回答核对：`Some(state)` 返回该状态，`None` 迟迟不返回，脚本用完按不可用。
    struct ScriptedRemoteState(std::sync::Mutex<Vec<Option<RemoteWakeState>>>);

    #[async_trait::async_trait]
    impl AppWakeControl for ScriptedRemoteState {
        fn is_stopped(&self, _app_id: &str) -> bool {
            false
        }

        async fn ensure_running(&self, _app_id: &str) -> WakeOutcome {
            WakeOutcome::Ready
        }

        async fn remote_wake_state_fresh(&self, _app_id: &str) -> RemoteWakeState {
            let scripted = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop();
            match scripted {
                Some(Some(state)) => state,
                Some(None) => std::future::pending().await,
                None => RemoteWakeState::Unavailable,
            }
        }
    }

    /// starting（业务未就绪、容器在跑）与 running 算运行容器已在；停、缺、不可用不算。
    #[tokio::test]
    async fn only_a_present_workload_counts_as_running() {
        for (state, expected) in [
            (RemoteWakeState::Starting, true),
            (RemoteWakeState::Running, true),
            (RemoteWakeState::WakePending, false),
            (RemoteWakeState::Missing, false),
            (RemoteWakeState::Unavailable, false),
        ] {
            let wake = ScriptedRemoteState(std::sync::Mutex::new(vec![Some(state)]));
            assert_eq!(
                running_workload_present(&wake, "app-1").await,
                expected,
                "{state:?}"
            );
        }

        let exhausted = ScriptedRemoteState(std::sync::Mutex::new(Vec::new()));
        assert!(
            !running_workload_present(&exhausted, "app-1").await,
            "an unanswered probe does not count as a running workload"
        );
    }

    /// 核对迟迟不返回：到上限按“容器不在”收尾，不让请求挂住。
    #[tokio::test]
    async fn a_stuck_state_probe_gives_up_at_the_check_budget() {
        let wake = ScriptedRemoteState(std::sync::Mutex::new(vec![None]));
        let budget = std::time::Duration::from_millis(40);
        let started = tokio::time::Instant::now();
        assert!(!present_workload_within(&wake, "app-1", budget).await);
        assert!(
            started.elapsed() >= budget,
            "the probe must not be cut short"
        );
        assert!(
            started.elapsed() < RUNNING_WORKLOAD_CHECK,
            "the probe must not wait for the production budget"
        );
    }

    #[test]
    fn setback_maps_blocked_and_failed_wake_results_to_app_errors() {
        let blocked = WakeSetback::Blocked {
            message: "another operation owns the application".into(),
            blocker: crate::UserAppOperationBlocker {
                scope: crate::UserAppOperationScope::Prod,
                operation_id: "op-1".into(),
                kind: crate::UserAppOperationKind::Start,
                state: crate::UserAppOperationState::Running,
                step: "claimed".into(),
            },
        };
        assert_eq!(blocked.into_app_error().status_code().as_u16(), 409);

        let failure = WakeFailure::new(crate::ERR_RUNTIME_UNAVAILABLE, "wake", "startup failed");
        let expected = failure.clone().into_app_error().status_code();
        assert_eq!(
            WakeSetback::Failed(failure).into_app_error().status_code(),
            expected
        );
    }
}

#[cfg(test)]
mod diagnostic_tests {
    use super::*;

    #[test]
    fn wake_failure_stays_below_large_error_payload_threshold() {
        assert!(
            size_of::<WakeFailure>() < 128,
            "WakeFailure is {} bytes; diagnostic propagation must stay below the large error threshold",
            size_of::<WakeFailure>()
        );
    }

    #[test]
    fn wake_failure_keeps_original_code_phase_operation_and_blocker() {
        let blocker = crate::UserAppOperationBlocker {
            scope: crate::UserAppOperationScope::Prod,
            operation_id: "blocking-stop".into(),
            kind: crate::UserAppOperationKind::Stop,
            state: crate::UserAppOperationState::Running,
            step: "stop".into(),
        };
        let failure = WakeFailure {
            operation_id: Some("original-wake".into()),
            blocker: Some(Box::new(blocker.clone())),
            ..WakeFailure::new(
                crate::ERR_CONFLICT,
                "wake_admission",
                "Original admission denied",
            )
        };
        let result = failure.into_app_error().into_http_result::<()>("en-US");
        assert_eq!(result.code, crate::ERR_CONFLICT);
        assert_eq!(result.operation_id.as_deref(), Some("original-wake"));
        assert_eq!(result.blocker, Some(blocker));
        assert_eq!(result.error_detail.unwrap().stage, "wake_admission");
    }

    #[test]
    fn command_diagnostic_preserves_child_task_but_captured_parent_operation_wins() {
        let failure = WakeFailure {
            operation_id: Some("captured-parent-start".into()),
            command_diagnostic: Some(Box::new(crate::PgCommandDiagnostic {
                code: crate::ERR_RUNTIME_TIMEOUT.into(),
                operation_id: Some("downstream-db-command".into()),
                blocker: None,
                error_detail: Some(
                    crate::ErrorDetail::new(
                        crate::ERR_RUNTIME_TIMEOUT,
                        "database_reverify",
                        "Original database observation timed out",
                    )
                    .with_task_id("real-downstream-task")
                    .with_retryable(true),
                ),
            })),
            ..WakeFailure::new(
                crate::ERR_RECOVERY_REQUIRED,
                "credential_verification",
                "Password write was applied but not verified",
            )
        };
        let response = failure.into_app_error().into_http_result::<()>("en-US");
        assert_eq!(response.code, crate::ERR_RECOVERY_REQUIRED);
        assert_eq!(
            response.operation_id.as_deref(),
            Some("captured-parent-start")
        );
        let detail = response.error_detail.expect("downstream detail");
        assert_eq!(detail.task_id.as_deref(), Some("real-downstream-task"));
        assert_eq!(detail.stage, "database_reverify");
        assert!(!detail.retryable);
    }

    #[test]
    fn unknown_wake_timeout_is_not_a_replayable_readiness_timeout() {
        let failure =
            WakeFailure::unknown_timeout("wake_admission_outcome_unknown", "admitted-wake".into());
        let result = failure.into_app_error().into_http_result::<()>("en-US");
        assert_eq!(result.code, crate::ERR_OPERATION_OUTCOME_UNKNOWN);
        assert_eq!(result.operation_id.as_deref(), Some("admitted-wake"));
        let detail = result.error_detail.unwrap();
        assert_eq!(detail.reason_code, crate::ERR_RUNTIME_TIMEOUT);
        assert!(!detail.retryable);
    }
}
