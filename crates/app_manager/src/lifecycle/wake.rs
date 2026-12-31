//! Traffic wake uses the same durable admission and physical identity fences as
//! explicit controls. A readiness timeout never authorizes another mutation.

use std::time::Duration;

use container_runtime_api::{ContainerRuntimeError, ContainerRuntimeResult, UserAppWakeWrites};
use shared_types::{UserAppAdmission, UserAppOperationKind, WakeOutcome};
use tokio::time::{Instant, sleep, timeout_at};

use crate::models::{AppOperationError, AppResult};
use crate::service::{AppOperationGuard, AppService, OwnedOperation};
use crate::utils::{map_runtime_error, map_runtime_mutation_error, validate_app_id};

/// Shared terminal handling for a failed read-only observation after the wake
/// start write was durably acknowledged. No write future survives that boundary,
/// so release the operation fence instead of retaining an unknown-write record.
pub(crate) async fn finish_confirmed_wake_observation_failure(
    operation: OwnedOperation,
    guard: AppOperationGuard,
    error: &AppOperationError,
) -> AppResult<()> {
    operation.fail_confirmed_wake_observation(error).await?;
    guard.mark_completed();
    guard.finish().await
}

struct WakeWrites<'a> {
    operation: &'a mut OwnedOperation,
    guard: &'a AppOperationGuard,
}

#[async_trait::async_trait]
impl UserAppWakeWrites for WakeWrites<'_> {
    async fn before_write(
        &mut self,
        resource: &shared_types::AppResourceIdentity,
    ) -> ContainerRuntimeResult<()> {
        let target = shared_types::UserAppMutationTarget {
            context: self.operation.execution_context(),
            resource: resource.clone(),
        };
        self.operation
            .checkpoint(
                shared_types::TRAFFIC_WAKE_WRITE_STEP,
                serde_json::json!({"target": target}),
            )
            .await
            .and_then(|()| self.guard.mark_mutating())
            .map_err(|error| {
                ContainerRuntimeError::PreparationFailed(shared_types::AppPreparationFailure {
                    message: error.to_string(),
                })
            })
    }

    fn write_finished(&mut self) {
        self.guard.mark_completed();
    }
}

/// Private replayable input for a traffic-wake operation, committed with the
/// admission transaction so a Pending operation that loses its first executor
/// can still reconstruct the original request-scoped resource limits.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WakeExecutionInput {
    version: u32,
    trigger: String,
    lifecycle_id: String,
    resource_limits: Option<shared_types::ServiceResourceLimits>,
}

impl WakeExecutionInput {
    fn new(
        lifecycle_id: String,
        resource_limits: Option<shared_types::ServiceResourceLimits>,
    ) -> Self {
        Self {
            version: 1,
            trigger: "traffic".into(),
            lifecycle_id,
            resource_limits,
        }
    }

    fn encode(&self) -> AppResult<shared_types::UserAppExecutionInput> {
        let mut value = serde_json::to_value(self)
            .map_err(|_| AppOperationError::Backend("Encode wake input".into()))?;
        value.sort_all_objects();
        Ok(shared_types::UserAppExecutionInput::new(
            serde_json::to_string(&value)
                .map_err(|_| AppOperationError::Backend("Encode wake input".into()))?,
        ))
    }

    pub(super) fn decode(input: &shared_types::UserAppExecutionInput) -> AppResult<Self> {
        let value: Self = serde_json::from_str(input.encoded()).map_err(|error| {
            AppOperationError::InvalidState(format!("Invalid wake execution input: {error}"))
        })?;
        if value.version != 1 || value.trigger != "traffic" {
            return Err(AppOperationError::InvalidState(
                "Unsupported wake execution input version".into(),
            ));
        }
        Ok(value)
    }

    pub(super) fn into_resource_limits(self) -> Option<shared_types::ServiceResourceLimits> {
        self.resource_limits
    }
}

impl AppService {
    /// 流量唤醒（rcoder-proxy 被动流量与 pod/ensure 共用同一语义）。拍板
    /// 2026-09-23：手动 stop 与闲置回收统一——有请求即唤醒；wake-on-traffic
    /// 注解不再作为唤醒闸门（start 会写回 true；注解=false 仅用于识别唤醒
    /// 观察期间新落地的 stop，以及状态展示）。
    pub(crate) async fn wake_app_on_traffic(
        &self,
        app_id: &str,
        budget: Duration,
    ) -> AppResult<WakeOutcome> {
        self.wake_app_on_traffic_with_resources(app_id, budget, None)
            .await
    }

    /// 流量唤醒（工具/只读入口），可携带请求级 `x-resource-*` 规格。
    pub(crate) async fn wake_app_on_traffic_with_resources(
        &self,
        app_id: &str,
        budget: Duration,
        resource_limits: Option<shared_types::ServiceResourceLimits>,
    ) -> AppResult<WakeOutcome> {
        self.wake_existing_or_retained(app_id, budget, None, resource_limits)
            .await
    }

    pub(crate) async fn wake_app_for_serving(
        self: &std::sync::Arc<Self>,
        app_id: &str,
        budget: Duration,
    ) -> AppResult<WakeOutcome> {
        self.wake_app_for_serving_with_resources(app_id, budget, None)
            .await
    }

    /// 生产应用流量唤醒，可携带请求级 `x-resource-*` 规格；缺失计算恢复时
    /// 同一规格随保留卷重建参数一起应用。
    pub(crate) async fn wake_app_for_serving_with_resources(
        self: &std::sync::Arc<Self>,
        app_id: &str,
        budget: Duration,
        resource_limits: Option<shared_types::ServiceResourceLimits>,
    ) -> AppResult<WakeOutcome> {
        self.wake_existing_or_retained(app_id, budget, Some(self.clone()), resource_limits)
            .await
    }

    async fn wake_existing_or_retained(
        &self,
        app_id: &str,
        budget: Duration,
        restoration_owner: Option<std::sync::Arc<Self>>,
        resource_limits: Option<shared_types::ServiceResourceLimits>,
    ) -> AppResult<WakeOutcome> {
        validate_app_id(app_id)?;
        let deadline = Instant::now() + budget;
        let preflight = async {
            if self.config.default_recovery_enabled
                && restoration_owner.is_some()
                && self.metadata.store.get_application(app_id).await?.is_none()
            {
                self.discover_missing_identity(app_id).await?;
            }
            self.metadata
                .store
                .check_compute_access(app_id, shared_types::UserAppOperationScope::Prod, false)
                .await?;
            #[cfg(test)]
            crate::service::traffic_wake_wait::pause_at(
                crate::service::traffic_wake_wait::WakePausePoint::AccessChecked,
            )
            .await;
            let serving_lifecycle = if restoration_owner.is_some()
                && self.config.access_mode == crate::config::AppAccessMode::Kubernetes
            {
                let identity = self
                    .metadata
                    .store
                    .get_application(app_id)
                    .await?
                    .ok_or_else(|| {
                        AppOperationError::NotFound(format!(
                            "Application identity not found: {app_id}"
                        ))
                    })?;
                Some(identity.lifecycle_id)
            } else {
                None
            };
            let guard = match serving_lifecycle.as_deref() {
                Some(lifecycle_id) => {
                    self.acquire_serving_wake_guard(app_id, lifecycle_id, deadline)
                        .await?
                }
                None => self.try_acquire_process_release_lock(app_id).await?,
            };
            #[cfg(test)]
            crate::service::traffic_wake_wait::pause_at(
                crate::service::traffic_wake_wait::WakePausePoint::LeaseAcquired,
            )
            .await;
            let observed = async {
                let identity = self
                    .metadata
                    .store
                    .get_application(app_id)
                    .await?
                    .ok_or_else(|| {
                        AppOperationError::NotFound(format!(
                            "Application identity not found: {app_id}"
                        ))
                    })?;
                self.metadata
                    .validate_request_lifecycle(
                        app_id,
                        serving_lifecycle
                            .as_deref()
                            .or(Some(&identity.lifecycle_id)),
                    )
                    .await?;
                if let Some(lifecycle_id) = serving_lifecycle.as_deref() {
                    self.validate_serving_wake_identity(app_id, lifecycle_id)
                        .await?;
                }
                let status = if restoration_owner.is_some()
                    && (self.config.access_mode == crate::config::AppAccessMode::Docker
                        || self.config.default_recovery_enabled)
                {
                    self.runtime
                        .get_deployment_status(app_id)
                        .await
                        .map_err(|error| {
                            map_runtime_error("Read application serving runtime", error)
                        })?
                } else {
                    Some(self.fetch_runtime_status_or_err(app_id).await?)
                };
                Ok::<_, AppOperationError>((identity, status))
            }
            .await;
            let (identity, status) = match observed {
                Ok(observed) => observed,
                Err(error) => {
                    if serving_lifecycle.is_some() {
                        guard.finish_unadmitted(deadline).await?;
                    }
                    return Err(error);
                }
            };
            Ok::<_, AppOperationError>((guard, identity, status))
        };
        let (guard, identity, previous) = match timeout_at(deadline, preflight).await {
            Ok(result) => result?,
            Err(_) => {
                return Ok(WakeOutcome::Timeout(shared_types::WakeFailure::timeout(
                    "wake_preflight",
                    None,
                    true,
                )));
            }
        };
        let Some(previous) = previous else {
            // A missing physical container is not a new application. Release the
            // unmutated observation lease, then let the existing deployment
            // coordinator reacquire it and revalidate the same lifecycle. Its
            // durable private input and creation receipts own all create/start
            // effects, including cancelled or unknown Docker responses.
            guard.finish().await?;
            let service = restoration_owner.ok_or_else(|| {
                AppOperationError::InvalidState(
                    "Only serving traffic may restore missing application compute".into(),
                )
            })?;
            let admission = std::sync::Arc::new(
                crate::service::restart_wait::RestartAdmission::with_deadline(deadline),
            );
            let _waiting_client = admission.client();
            let observer = std::sync::Arc::new(std::sync::OnceLock::new());
            let worker_observer = observer.clone();
            let worker_app_id = app_id.to_owned();
            let lifecycle_id = identity.lifecycle_id.clone();
            let owner_admission = admission.clone();
            let restore_resources = resource_limits.clone();
            let restore = tokio::spawn(async move {
                owner_admission.scope(async move {
                    let result = service.restore_runtime_on_traffic(
                        &worker_app_id,
                        &lifecycle_id,
                        worker_observer,
                        deadline,
                        restore_resources,
                    )
                    .await;
                    if let Err(error) = &result {
                        tracing::warn!(app_id = %worker_app_id, %error, "Owned application runtime restoration failed");
                    }
                    result
                }).await
            });
            return match timeout_at(deadline, restore).await {
                Ok(Ok(Ok(_))) => Ok(WakeOutcome::Ready),
                Ok(Ok(Err(error))) => Err(error),
                Ok(Err(error)) => Err(AppOperationError::Backend(format!(
                    "Application restoration worker failed: {error}"
                ))),
                Err(_) => {
                    if !admission.has_started() {
                        return Ok(WakeOutcome::Timeout(shared_types::WakeFailure::timeout(
                            "wake_runtime_reconstruction_preflight",
                            None,
                            true,
                        )));
                    }
                    let mut failure = shared_types::WakeFailure::new(
                        shared_types::ERR_OPERATION_OUTCOME_UNKNOWN,
                        "wake_runtime_reconstruction",
                        "Application runtime reconstruction is still being reconciled by its original operation",
                    );
                    failure.cause_code = shared_types::ERR_RUNTIME_TIMEOUT.into();
                    failure.operation_id = observer.get().cloned();
                    Ok(WakeOutcome::Timeout(failure))
                }
            };
        };
        // Even an already-running workload must be bound to the current lifecycle.
        // The operation records that observation and prevents a stale cache from
        // bypassing a concurrent durable control operation on another replica.
        let wake_input =
            WakeExecutionInput::new(identity.lifecycle_id.clone(), resource_limits.clone())
                .encode()?;
        let operation_id = uuid::Uuid::new_v4().to_string();
        let admission = OwnedOperation::admit_with_input(
            self.metadata.store.clone(),
            UserAppAdmission {
                runtime_policy_on_success: None,
                command: Some(shared_types::UserAppControlCommand::Start { traffic: true }),
                app_id: app_id.into(),
                lifecycle_id: Some(identity.lifecycle_id.clone()),
                request_id: None,
                operation_id: operation_id.clone(),
                kind: UserAppOperationKind::Start,
                request_fingerprint: wake_input.digest(),
                metadata: None,
            },
            Some(&wake_input),
        );
        let operation = match timeout_at(deadline, admission).await {
            Ok(result) => result.map_err(|error| error.with_operation_id(operation_id.clone()))?,
            // A cancelled SQL commit may have succeeded. Do not retry admission;
            // persisted Pending/Running records are reconciled by recovery.
            Err(_) => {
                return Ok(WakeOutcome::Timeout(
                    shared_types::WakeFailure::unknown_timeout(
                        "wake_admission_outcome_unknown",
                        operation_id,
                    ),
                ));
            }
        };
        #[cfg(test)]
        crate::service::traffic_wake_wait::pause_at(
            crate::service::traffic_wake_wait::WakePausePoint::AdmittedUnbound,
        )
        .await;
        // Once admitted, the execution owns its deadline and terminal cleanup.
        // A disconnected HTTP waiter must not drop the coordinator mid-stage.
        if let Some(service) = restoration_owner.or_else(|| self.activity.lifecycle_coordinator()) {
            let task = tokio::spawn(async move {
                service
                    .execute_admitted_wake(operation, guard, previous, deadline, resource_limits)
                    .await
            });
            return task.await.map_err(|error| {
                AppOperationError::Backend(format!("Owned wake executor failed: {error}"))
            })?;
        }
        self.execute_admitted_wake(operation, guard, previous, deadline, resource_limits)
            .await
    }

    async fn execute_admitted_wake(
        &self,
        mut operation: OwnedOperation,
        guard: AppOperationGuard,
        previous: container_runtime_api::DeploymentStatus,
        deadline: Instant,
        resource_limits: Option<shared_types::ServiceResourceLimits>,
    ) -> AppResult<WakeOutcome> {
        let context = operation.execution_context();
        let app_id = context.app_id.as_str();
        let operation_id = context.operation_id;
        let activation = async {
            operation.bind_lease(&guard).await?;
            let context = operation.execution_context();
            let target = self
                .capture_bound_app_target(&context, previous.resource_version.as_deref())
                .await?;
            // 冷唤醒镜像对齐（spec sandbox-image-version-drift R1）：受理时解析
            // 平台当前镜像并随 checkpoint 持久化，重试/接管按同一目标收敛；
            // 归属守卫在 k8s 写边界（非平台镜像保留模板）。env 缺失时退化为
            // 保留模板镜像（可用性优先，同 platform_restart_image 契约）。
            let wake_image = crate::runtime::params::platform_restart_image(
                &std::env::var("RCODER_RUNTIME_IMAGE_DIGEST").ok(),
            );
            operation
                .checkpoint(
                    "traffic_wake_target",
                    serde_json::json!({
                        "target": &target,
                        "image": &wake_image,
                        "resources": &resource_limits,
                    }),
                )
                .await?;
            // Admission and captured identity are authoritative. A stale local
            // deletion/manual-stop flag cannot override another replica's committed
            // explicit start or policy change. A new stop still serializes on guard.
            operation.authorize_mutation().await?;
            self.activity.prepare_traffic_wake(app_id);
            let outcome = if previous.phase == "Running" {
                self.refresh_wake_address(&target).await?;
                WakeOutcome::AlreadyRunning
            } else {
                self.start_traffic_wake(
                    &mut operation,
                    &guard,
                    &target,
                    wake_image.as_deref(),
                    resource_limits.as_ref(),
                )
                .await?
            };
            Ok(outcome)
        };
        let observation = timeout_at(deadline, activation).await;
        let timed_out = observation.is_err();
        let result = observation.unwrap_or_else(|_| {
            Err(AppOperationError::Backend(
                "Traffic wake deadline exceeded".into(),
            ))
        });
        match result {
            Ok(outcome) => {
                self.refresh_pingora_after_restart(app_id).await;
                operation
                    .succeed()
                    .await
                    .map_err(|error| error.with_operation_id(operation_id.clone()))?;
                guard.mark_completed();
                if !self.activity.try_mark_woken(app_id) {
                    guard
                        .finish()
                        .await
                        .map_err(|error| error.with_operation_id(operation_id.clone()))?;
                    return Err(AppOperationError::InvalidState(
                        "Application was stopped during traffic wake completion".into(),
                    ));
                }
                guard
                    .finish()
                    .await
                    .map_err(|error| error.with_operation_id(operation_id.clone()))?;
                Ok(outcome)
            }
            Err(error) => {
                let confirmed = operation.has_confirmed_wake_write();
                let dispatched = guard.has_unfinished_mutation();
                if confirmed {
                    // No write future survives this boundary: the entire runtime
                    // start returned before the durable observation checkpoint.
                    // Failure/timeout of later reads does not create an unknown write.
                    finish_confirmed_wake_observation_failure(operation, guard, &error)
                        .await
                        .map_err(|error| error.with_operation_id(operation_id.clone()))?;
                } else if dispatched {
                    operation
                        .fail(&error)
                        .await
                        .map_err(|error| error.with_operation_id(operation_id.clone()))?;
                } else {
                    operation
                        .reject_without_mutation(&error)
                        .await
                        .map_err(|error| error.with_operation_id(operation_id.clone()))?;
                    guard
                        .finish()
                        .await
                        .map_err(|error| error.with_operation_id(operation_id.clone()))?;
                }
                if timed_out {
                    Ok(WakeOutcome::Timeout(if confirmed {
                        shared_types::WakeFailure::timeout(
                            "wake_observation",
                            Some(operation_id),
                            true,
                        )
                    } else if dispatched {
                        shared_types::WakeFailure::unknown_timeout(
                            "wake_write_outcome_unknown",
                            operation_id,
                        )
                    } else {
                        shared_types::WakeFailure::timeout(
                            "wake_preparation",
                            Some(operation_id),
                            true,
                        )
                    }))
                } else {
                    Err(error.with_operation_id(operation_id))
                }
            }
        }
    }

    pub(super) async fn start_traffic_wake(
        &self,
        operation: &mut OwnedOperation,
        guard: &AppOperationGuard,
        target: &shared_types::UserAppMutationTarget,
        image: Option<&str>,
        resources: Option<&shared_types::ServiceResourceLimits>,
    ) -> AppResult<WakeOutcome> {
        let mut writes = WakeWrites { operation, guard };
        if resources.is_some()
            && let Err(error) = self
                .runtime
                .prepare_app_start_resources(target, resources, Some(&mut writes))
                .await
        {
            if error.is_pre_mutation_failure() {
                guard.mark_rejected_before_mutation();
            }
            return Err(map_runtime_mutation_error(
                "container_resource_prepare",
                "Prepare captured traffic wake resources",
                error,
            ));
        }
        let observed = match self
            .runtime
            .start_app_target_with_image_observed(target, image, resources, Some(&mut writes))
            .await
        {
            Ok(observed) => observed,
            Err(error) => {
                if error.is_pre_mutation_failure() {
                    guard.mark_rejected_before_mutation();
                }
                return Err(map_runtime_mutation_error(
                    "container_start",
                    "Start captured traffic wake target",
                    error,
                ));
            }
        };
        operation.confirm_wake_start_write(&observed).await?;
        self.wait_for_captured_wake(&observed).await
    }

    async fn refresh_wake_address(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> AppResult<()> {
        self.runtime
            .refresh_app_wake_address(target)
            .await
            .map_err(|error| map_runtime_error("Refresh captured wake address", error))
    }

    pub(crate) async fn wait_for_captured_wake(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> AppResult<WakeOutcome> {
        self.refresh_wake_address(target).await?;
        let context = &target.context;
        let app_id = &context.app_id;
        loop {
            if self.activity.is_wake_blocked(app_id) {
                return Err(AppOperationError::InvalidState(
                    "Application was stopped during traffic wake".into(),
                ));
            }
            let current = self.capture_bound_app_target(context, None).await?;
            if current.resource.uid != target.resource.uid
                || current.resource.name != target.resource.name
            {
                return Err(AppOperationError::Conflict(
                    "Traffic wake target was replaced".into(),
                ));
            }
            let status = self.fetch_runtime_status_or_err(app_id).await?;
            // start 已把注解写回 true；此处再观察到 Some(false) 只可能是
            // 唤醒观察期间新落地的 stop（多副本/竞态），终止本次唤醒。
            if status.wake_on_traffic == Some(false) {
                return Err(AppOperationError::InvalidState(
                    "Application was stopped during traffic wake".into(),
                ));
            }
            if status.phase == "Running" {
                // Bind the status observation on both sides to the captured UID.
                let after = self.capture_bound_app_target(context, None).await?;
                if after.resource.uid != target.resource.uid
                    || after.resource.name != target.resource.name
                {
                    return Err(AppOperationError::Conflict(
                        "Traffic wake target was replaced".into(),
                    ));
                }
                return Ok(WakeOutcome::Ready);
            }
            if status.phase == "Error" {
                return Err(AppOperationError::Backend(status.message.unwrap_or_else(
                    || "Application failed during traffic wake".into(),
                )));
            }
            if let Some(reason) = self.observe_wake_startup_failure(target).await? {
                return Err(AppOperationError::Backend(reason));
            }
            sleep(Duration::from_secs(1)).await;
        }
    }
    /// Diagnostic observation only: a failed app-cli never authorizes lease release.
    /// Exec binds the physical Pod/container and generation, so NotReady Services
    /// and stale IP routing cannot hide or substitute the observed owner.
    async fn observe_wake_startup_failure(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> AppResult<Option<String>> {
        let observation = async {
            let snapshot = self
                .runtime
                .app_env_snapshot(&target.context.app_id)
                .await
                .ok()?;
            let generation = snapshot.env.get(shared_types::APP_DEPLOY_GENERATION_ID)?;
            let physical = self
                .runtime
                .capture_app_configuration_target(&target.context, generation)
                .await
                .ok()?;
            let output = self.runtime.exec_app_configuration_target(
                &target.context, &physical,
                vec!["sh".into(), "-c".into(),
                    "curl --silent --show-error --noproxy '*' --connect-timeout 1 --max-time 2 http://127.0.0.1:3010/v1/deploy/status".into()],
            ).await.ok()?;
            if output.exit_code != 0 {
                return None;
            }
            let body: serde_json::Value = serde_json::from_str(&output.stdout).ok()?;
            let data = body.get("data").unwrap_or(&body);
            let phase: shared_types::AppCliDeployPhase =
                serde_json::from_value(data.get("phase")?.clone()).ok()?;
            if phase != shared_types::AppCliDeployPhase::Failed {
                return None;
            }
            // Failure detail belongs to the serving deployment, not this newly
            // admitted wake. Never require its operation ID to equal the wake ID.
            let detail = if let Some(value) = data.get("operation").filter(|v| !v.is_null()) {
                let operation: shared_types::AppDeploymentOperation =
                    serde_json::from_value(value.clone()).ok()?;
                if operation.deployment_generation_id != *generation {
                    return None;
                }
                data.get("error")
                    .and_then(serde_json::Value::as_str)
                    .or(operation.error.as_deref())
                    .map(|error| error.chars().take(2048).collect::<String>())
            } else {
                None
            };
            let after = self
                .runtime
                .capture_app_configuration_target(&target.context, generation)
                .await
                .ok()?;
            if physical != after {
                return None;
            }
            Some((generation.clone(), detail))
        };
        let Some((generation, detail)) = tokio::time::timeout(Duration::from_secs(4), observation)
            .await
            .ok()
            .flatten()
        else {
            return Ok(None);
        };
        let current = self.capture_bound_app_target(&target.context, None).await?;
        if current.resource.uid != target.resource.uid
            || current.resource.name != target.resource.name
        {
            return Err(AppOperationError::Conflict(
                "Traffic wake target was replaced during startup diagnosis".into(),
            ));
        }
        let mut reason = format!(
            "Application startup failed (app={}, generation={}, wake operation={})",
            target.context.app_id, generation, target.context.operation_id
        );
        if let Some(detail) = detail.filter(|value| !value.trim().is_empty()) {
            reason.push_str(": ");
            reason.push_str(&detail);
        } else {
            reason.push_str("; inspect app-cli service logs for the failure details");
        }
        Ok(Some(reason))
    }
}
