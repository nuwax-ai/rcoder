//! One durable operation owns deployment, configuration overrides and completion.
//! Private inputs are resolved before admission; execution never admits child controls.
use crate::models::*;
use crate::service::{AppOperationGuard, AppService, OwnedOperation};
use crate::utils::{map_runtime_error, map_runtime_mutation_error};
use serde::{Deserialize, Serialize};
use shared_types::{UserAppControlCommand, UserAppExecutionInput, UserAppOperationKind};
use std::sync::Arc;

use super::recovery::database_write::{
    PACKAGE_SQL_BLOCKED_STEP, SCHEMA_SYNC_APPLYING_STEP, database_write_stage,
};

/// Preparation for an explicit deployment or for serving an existing application.
/// The latter never creates an application identity or guesses an empty runtime.
#[derive(Clone)]
pub(super) enum DeploymentPreparation {
    Requested,
    RetainedRuntime(Arc<std::sync::OnceLock<String>>, tokio::time::Instant),
}

impl DeploymentPreparation {
    fn is_retained(&self) -> bool {
        match self {
            Self::Requested => false,
            Self::RetainedRuntime(..) => true,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeployInput {
    version: u32,
    request: StartAppRequest,
    params: Option<container_runtime_api::ContainerCreateParams>,
    previous: Option<container_runtime_api::DeploymentStatus>,
    restart: bool,
    /// Frozen at admission for the params-less restart branch: the platform
    /// default image the restart rolls the workload onto. `None` = plain
    /// restart (env missing/blank, or restart carrying url/env which goes
    /// through the params update path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restart_image: Option<String>,
}
impl DeployInput {
    pub(super) fn compute_only_creation(
        &self,
    ) -> Option<&container_runtime_api::ContainerCreateParams> {
        if self.previous.is_none()
            && !self.restart
            && self.request.url.is_none()
            && self.request.pg.is_none()
            && self.request.env.is_none()
            && self.request.idle_timeout_seconds.is_none()
            && self.request.deploy_mode.is_none()
            && self.request.dev_schema_sql_url.is_none()
        {
            self.params.as_ref()
        } else {
            None
        }
    }
    fn encode(&self) -> AppResult<UserAppExecutionInput> {
        let mut value = serde_json::to_value(self)
            .map_err(|_| AppOperationError::Backend("Encode deployment input".into()))?;
        value.sort_all_objects();
        Ok(UserAppExecutionInput::new(
            serde_json::to_string(&value)
                .map_err(|_| AppOperationError::Backend("Encode deployment input".into()))?,
        ))
    }
    pub(super) fn decode(input: &UserAppExecutionInput, restart: bool) -> AppResult<Self> {
        let input: Self = serde_json::from_str(input.encoded())
            .map_err(|_| AppOperationError::Backend("Decode deployment input".into()))?;
        if input.restart != restart
            || input.version != 1
            || input.params.as_ref().is_some_and(|params| {
                params.execution_context.is_some()
                    || params.mutation_target.is_some()
                    || params.service_type != shared_types::ServiceType::Userapp
            })
        {
            return Err(AppOperationError::InvalidState(
                "Unsupported deployment execution input".into(),
            ));
        }
        Ok(input)
    }
}

/// 整请求指纹：完整 StartAppRequest 的规范化字节 sha256（对象键序无关）。
/// 快路径与锁内受理共用，单一事实源。
fn deploy_fingerprint(request: &StartAppRequest) -> AppResult<String> {
    use sha2::Digest as _;
    Ok(hex::encode(sha2::Sha256::digest(
        shared_types::encode_userapp_intent(request)
            .map_err(|_| AppOperationError::Backend("Encode deployment intent".into()))?,
    )))
}

fn kind_from_restart(restart: bool) -> UserAppOperationKind {
    if restart {
        UserAppOperationKind::RestartDeployment
    } else {
        UserAppOperationKind::StartDeployment
    }
}

/// 热部署不重建 Pod/容器，无法应用 CPU/内存/临时盘变化或 PVC 扩容；
/// 仅允许与 live 等量的资源头（以及不超过当前容量的 storage 目标，按只扩不缩视为 no-op）。
/// 对无法执行的变化在写入制品前返回明确错误，避免响应成功但资源未生效。
fn validate_hot_resource_changes(
    header: Option<&ResourceLimits>,
    live: Option<&container_runtime_api::AppResourceRequirements>,
    storage_current: Option<&str>,
) -> AppResult<()> {
    let Some(header) = header else {
        return Ok(());
    };
    let mut changed = Vec::new();
    if let Some(requested) = header.cpu.as_deref() {
        let same = matches!(
            (
                shared_types::parse_cpu_quantity(requested),
                live.and_then(|value| value.cpu.as_deref())
                    .and_then(shared_types::parse_cpu_quantity),
            ),
            (Some(requested), Some(current)) if (requested - current).abs() < 1e-9
        );
        if !same {
            changed.push("cpu");
        }
    }
    if let Some(requested) = header.memory.as_deref() {
        let same = matches!(
            (
                shared_types::parse_memory_quantity(requested),
                live.and_then(|value| value.memory.as_deref())
                    .and_then(shared_types::parse_memory_quantity),
            ),
            (Some(requested), Some(current)) if requested == current
        );
        if !same {
            changed.push("memory");
        }
    }
    if let Some(requested) = header.ephemeral_storage.as_deref() {
        let same = matches!(
            (
                shared_types::parse_memory_quantity(requested),
                live.and_then(|value| value.ephemeral_storage.as_deref())
                    .and_then(shared_types::parse_memory_quantity),
            ),
            (Some(requested), Some(current)) if requested == current
        );
        if !same {
            changed.push("ephemeral-storage");
        }
    }
    if let Some(requested) = header.storage.as_deref()
        && let Some(current) = storage_current
    {
        let within_current = matches!(
            (
                shared_types::parse_memory_quantity(requested),
                shared_types::parse_memory_quantity(current),
            ),
            (Some(requested), Some(current)) if requested <= current
        );
        if !within_current {
            changed.push("storage");
        }
    }
    if !changed.is_empty() {
        return Err(AppOperationError::Validation(format!(
            "hot deployment cannot change container resources ({}) before writing the artifact; use deploy_mode=pod",
            changed.join(", ")
        )));
    }
    Ok(())
}

fn control_request(request: &StartAppRequest) -> shared_types::UserAppControlRequest {
    shared_types::UserAppControlRequest {
        lifecycle_id: request.lifecycle_id.clone(),
        request_id: request.request_id.clone(),
    }
}

/// 上一次执行留下的、可能仍在生效的写：显式库凭据、热部署，以及数据库写入的四个 step
/// （派发前写入身份的两个、结果未知的两个）。最近一次 checkpoint 带这些证据的操作不能
/// 直接重放：恢复器遇到"正在写"的记录只会停车，等对账。
fn replay_requires_reconciliation(step: &str, checkpoint: &serde_json::Value) -> bool {
    checkpoint.get("explicit_pg_target").is_some()
        || checkpoint.get("hot_execution").is_some()
        || database_write_stage(step, checkpoint).is_some()
}

/// 包内 SQL 让部署失败的两类，以及各自的收尾方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PackageSqlFailure {
    /// 运行时根本不支持：一条 SQL 都没有发出，没有任何不确定性。
    /// 不能留围栏，否则这个应用之后的部署和重启都会被一条无需保护的记录挡住。
    NotDispatched,
    /// 写已发出但结果未知（可能仍在生效）：留下围栏等对账。
    OutcomeUnknown,
}

fn package_sql_failure(error: &AppOperationError) -> Option<PackageSqlFailure> {
    match error.code() {
        shared_types::ERR_PROTOCOL_UNSUPPORTED => Some(PackageSqlFailure::NotDispatched),
        shared_types::ERR_OPERATION_OUTCOME_UNKNOWN => Some(PackageSqlFailure::OutcomeUnknown),
        _ => None,
    }
}

/// 回放已成功操作的持久化完整响应（deployment_completed checkpoint）。
fn decode_stored_deploy_result(
    previous: &shared_types::UserAppOperationRecord,
) -> AppResult<StartAppResult> {
    serde_json::from_value(previous.checkpoint.clone()).map_err(|_| {
        AppOperationError::Backend("Stored deployment result is unavailable".into())
            .with_operation_id(previous.operation_id.clone())
    })
}

impl AppService {
    pub(super) async fn deploy_controlled(
        &self,
        app_id: &str,
        request: StartAppRequest,
        restart: bool,
    ) -> AppResult<StartAppResult> {
        self.deploy_controlled_prepared(app_id, request, restart, DeploymentPreparation::Requested)
            .await
    }

    pub(super) async fn restore_runtime_on_traffic(
        &self,
        app_id: &str,
        lifecycle_id: &str,
        operation_id: Arc<std::sync::OnceLock<String>>,
        deadline: tokio::time::Instant,
        resource_limits: Option<shared_types::ServiceResourceLimits>,
    ) -> AppResult<StartAppResult> {
        let header_resources = resource_limits
            .as_ref()
            .map(ResourceLimits::from_service_limits)
            .filter(|resources| !resources.is_empty())
            .map(Box::new);
        self.deploy_controlled_prepared(
            app_id,
            StartAppRequest {
                lifecycle_id: Some(lifecycle_id.to_owned()),
                header_resources,
                ..Default::default()
            },
            false,
            DeploymentPreparation::RetainedRuntime(operation_id, deadline),
        )
        .await
    }

    async fn deploy_controlled_prepared(
        &self,
        app_id: &str,
        request: StartAppRequest,
        restart: bool,
        preparation: DeploymentPreparation,
    ) -> AppResult<StartAppResult> {
        let wait_deadline = if restart {
            Some(self.restart_admission_deadline()?)
        } else {
            None
        };
        super::start::validate_start_request(app_id, &request)?;
        let identity = if preparation.is_retained() {
            self.metadata.store.get_application(app_id).await?
        } else {
            self.discover_missing_identity(app_id).await?
        };
        if restart
            && request
                .url
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty)
            && identity.is_none()
        {
            // Do not mint an application row solely to reject a no-artifact
            // restart. Authoritative absence remains the Java creation signal.
            return Err(AppOperationError::NotFound(format!(
                "Application to restart does not exist: {app_id}"
            )));
        }
        crate::service::restart_wait::prepare(
            self.verify_recovered_storage(app_id, shared_types::UserAppOperationScope::Prod),
        )
        .await?;
        crate::service::restart_wait::prepare(
            self.metadata
                .validate_request_lifecycle(app_id, request.lifecycle_id.as_deref()),
        )
        .await?;
        let captured_lifecycle = crate::service::restart_wait::prepare(async {
            Ok(self
                .metadata
                .store
                .get_application(app_id)
                .await?
                .map(|app| app.lifecycle_id))
        })
        .await?;
        if restart
            && let Some(previous) = crate::service::restart_wait::prepare(self.replay_control(
                app_id,
                &control_request(&request),
                kind_from_restart(restart),
                &deploy_fingerprint(&request)?,
            ))
            .await?
        {
            return decode_stored_deploy_result(&previous);
        }
        loop {
            let guard = Arc::new(
                if let DeploymentPreparation::RetainedRuntime(_, deadline) = &preparation {
                    let lifecycle = captured_lifecycle.as_deref().ok_or_else(|| {
                        AppOperationError::NotFound("Serving recovery identity disappeared".into())
                    })?;
                    self.acquire_retained_runtime_wake_guard(app_id, lifecycle, *deadline)
                        .await?
                } else if let Some(deadline) = wait_deadline {
                    self.acquire_restart_admission_guard(
                        app_id,
                        captured_lifecycle.as_deref(),
                        deadline,
                    )
                    .await?
                } else {
                    self.try_acquire_process_release_lock(app_id).await?
                },
            );
            let result = self
                .deploy_admitted(
                    app_id,
                    request.clone(),
                    restart,
                    preparation.clone(),
                    guard.clone(),
                )
                .await;
            let operation_id = match &result {
                Ok(result) => result.operation_id.clone(),
                Err(error) => error.operation_id().map(str::to_owned),
            };
            let correlate = |error: AppOperationError| match &operation_id {
                Some(id) => error.with_operation_id(id.clone()),
                None => error,
            };
            let guard = Arc::try_unwrap(guard).map_err(|_| {
                correlate(AppOperationError::Conflict(
                    "Deployment executor still owns its resource lease".into(),
                ))
            })?;
            if result.is_ok() || !guard.has_unfinished_mutation() {
                if let Some(deadline) = wait_deadline
                    && operation_id.is_none()
                    && result.is_err()
                {
                    guard.finish_unadmitted(deadline).await.map_err(correlate)?;
                } else {
                    guard.finish().await.map_err(correlate)?;
                }
            }
            let database_write_blocker = match &result {
                Err(AppOperationError::ConflictBlocked { blocker, .. }) => Some(blocker),
                Err(AppOperationError::OperationInProgress {
                    blocker: Some(blocker),
                    ..
                }) => Some(blocker.as_ref()),
                _ => None,
            };
            if let Some(blocker) = database_write_blocker
                && matches!(
                    blocker.state,
                    shared_types::UserAppOperationState::Running
                        | shared_types::UserAppOperationState::RecoveryRequired
                )
                && matches!(
                    blocker.kind,
                    UserAppOperationKind::StartDeployment | UserAppOperationKind::RestartDeployment
                )
                && let Some(blocking) = self
                    .metadata
                    .store
                    .get_operation(app_id, &blocker.operation_id)
                    .await?
                && database_write_stage(&blocking.step, &blocking.checkpoint).is_some()
            {
                let is_schema = matches!(
                    blocking.step.as_str(),
                    SCHEMA_SYNC_APPLYING_STEP | super::deploy_schema_sync::SCHEMA_SYNC_RESULT_STEP
                );
                // 试一次对账：库表对齐在原执行者退出、原命令期限过去后自动收束，收束了
                // 就继续受理这一次新部署。没收束时，对账器给出的原因（原命令的期限
                // 还没到、需要运维确认）比笼统的"操作进行中"有用，原样交给调用方。
                let hint = match self
                    .reconcile_unknown_database_write(&blocking, false)
                    .await
                {
                    Ok(true) => continue,
                    Err(error) => error.to_string(),
                    Ok(false) if is_schema => {
                        ("A schema apply for this application is in progress and its executor \
                         may still be running. Retry once it has ended; after the original \
                         command's budget expires the fence is reconciled automatically on \
                         the next deployment, restart or retry. Nothing is replayed.")
                            .to_owned()
                    }
                    Ok(false) => {
                        ("A package database SQL write for this application is in progress and \
                         its executor may still be running. Retry once it has ended; verify \
                         the affected files, then retry the blocking operation with \
                         accept_unknown_database_write=true to release the fence. The retry \
                         never replays SQL.")
                            .to_owned()
                    }
                };
                {
                    let message = format!("Application operation is in progress. {hint}");
                    return Err(match &result {
                        Err(AppOperationError::ConflictBlocked { blocker, .. }) => {
                            AppOperationError::ConflictBlocked {
                                message,
                                blocker: blocker.clone(),
                            }
                        }
                        Err(AppOperationError::OperationInProgress {
                            blocker: Some(blocker),
                            data,
                            ..
                        }) => AppOperationError::OperationInProgress {
                            message,
                            blocker: Some(blocker.clone()),
                            data: data.clone(),
                        },
                        _ => AppOperationError::InvalidState(message),
                    }
                    .with_operation_id(blocker.operation_id.clone()));
                }
            }
            if let (Some(deadline), Err(error)) = (wait_deadline, &result)
                && error.code() == shared_types::ERR_OPERATION_IN_PROGRESS
                && error.operation_id().is_none()
            {
                self.wait_restart_blocker(
                    app_id,
                    result.err().ok_or_else(|| {
                        AppOperationError::Backend(
                            "Restart deployment rejection disappeared".into(),
                        )
                    })?,
                    deadline,
                )
                .await?;
                continue;
            }
            return result;
        }
    }

    async fn deploy_admitted(
        &self,
        app_id: &str,
        request: StartAppRequest,
        restart: bool,
        preparation: DeploymentPreparation,
        guard: Arc<AppOperationGuard>,
    ) -> AppResult<StartAppResult> {
        crate::service::restart_wait::prepare(
            self.metadata
                .validate_request_lifecycle(app_id, request.lifecycle_id.as_deref()),
        )
        .await?;
        let initial_identity = if preparation.is_retained() {
            let identity = self
                .metadata
                .store
                .get_application(app_id)
                .await?
                .ok_or_else(|| {
                    AppOperationError::NotFound(format!("Application identity not found: {app_id}"))
                })?;
            if identity.state != shared_types::UserAppLifecycleState::Active {
                return Err(AppOperationError::NotFound(format!(
                    "Application is not active: {app_id}"
                )));
            }
            Some(identity)
        } else if restart {
            None
        } else {
            Some(self.metadata.store.ensure_identity(app_id).await?)
        };
        let fingerprint = deploy_fingerprint(&request)?;
        let kind = kind_from_restart(restart);
        if crate::service::restart_wait::prepare(async {
            Ok(self.metadata.store.get_application(app_id).await?.is_some())
        })
        .await?
            && let Some(previous) = crate::service::restart_wait::prepare(self.replay_control(
                app_id,
                &control_request(&request),
                kind,
                &fingerprint,
            ))
            .await?
        {
            return decode_stored_deploy_result(&previous);
        }
        let operation_id = uuid::Uuid::new_v4().to_string();
        let input = crate::service::restart_wait::prepare(self.prepare_deploy_input(
            app_id,
            request,
            restart,
            preparation.clone(),
            &operation_id,
        ))
        .await?;
        let encoded = input.encode()?;
        let policy = if preparation.is_retained() {
            let mut policy = initial_identity
                .as_ref()
                .map(|identity| identity.runtime_policy.clone())
                .ok_or_else(|| {
                    AppOperationError::NotFound(format!("Application identity not found: {app_id}"))
                })?;
            policy.wake_on_traffic = Some(true);
            policy
        } else {
            shared_types::UserAppRuntimePolicy {
                recycle_enabled: input.request.idle_timeout_seconds.map(|value| value > 0),
                idle_timeout_seconds: input.request.idle_timeout_seconds,
                wake_on_traffic: Some(true),
            }
        };
        // All runtime/configuration reads have finished. From this point the
        // identity/admission writes are owned even if the receiver disappears.
        if restart {
            crate::service::restart_wait::begin_admission()?;
        }
        let identity = match initial_identity {
            Some(identity) => identity,
            None => self.metadata.store.ensure_identity(app_id).await?,
        };
        if let DeploymentPreparation::RetainedRuntime(observer, _) = &preparation {
            drop(observer.set(operation_id.clone()));
        }
        let mut operation = OwnedOperation::admit_with_input(
            self.metadata.store.clone(),
            shared_types::UserAppAdmission {
                runtime_policy_on_success: Some(policy),
                metadata: (input.previous.is_none() && !preparation.is_retained()).then(|| {
                    shared_types::UserAppMetadataPatch {
                        app_id: app_id.into(),
                        lifecycle_id: identity.lifecycle_id.clone(),
                        expected_revision: identity.metadata_revision,
                        name: Some(Some(app_id.into())),
                        tenant_id: None,
                        space_id: None,
                    }
                }),
                command: Some(UserAppControlCommand::Deploy {
                    restart,
                    input_digest: encoded.digest(),
                    serving_recovery: preparation.is_retained(),
                }),
                app_id: app_id.into(),
                lifecycle_id: Some(identity.lifecycle_id),
                operation_id: operation_id.clone(),
                request_id: input.request.request_id.clone(),
                request_fingerprint: fingerprint,
                kind,
            },
            Some(&encoded),
        )
        .await?;
        // Bind absolute deadline as a side-record (bind-once, before any runtime
        // side-effect). Failure here is fail-closed: if we cannot persist the
        // deadline, we must not proceed with the deploy.
        {
            let now_ms = chrono::Utc::now().timestamp_millis();
            let absolute_ms = (self.config.deploy_budget.absolute_budget_secs as i64) * 1000;
            operation
                .bind_deadline(now_ms.saturating_add(absolute_ms))
                .await?;
        }
        let result = async {
            // Explicit Start/Deploy supersedes a completed Stop. Restoration
            // only observes it, including a Stop completed while the original
            // traffic preflight released its lease and prepared this operation.
            self.metadata
                .store
                .check_compute_access(
                    app_id,
                    shared_types::UserAppOperationScope::Prod,
                    !preparation.is_retained(),
                )
                .await?;
            self.execute_deploy_input(app_id, input, &mut operation, guard.clone())
                .await
        }
        .await;
        match result {
            Ok(result) => {
                operation
                    .succeed()
                    .await
                    .map_err(|error| error.with_operation_id(operation_id.clone()))?;
                guard.mark_completed();
                self.activity.mark_running(app_id);
                Ok(result)
            }
            Err(error) => {
                let error = operation.correlate_error(error);
                // 执行者已经用证据记下终态（例如没有任何数据库写被发出）：不再改成需要恢复。
                if !operation.is_finished() {
                    if guard.has_unfinished_mutation() {
                        operation
                            .fail(&error)
                            .await
                            .map_err(|error| error.with_operation_id(operation_id.clone()))?;
                    } else {
                        operation
                            .reject_without_mutation(&error)
                            .await
                            .map_err(|error| error.with_operation_id(operation_id.clone()))?;
                    }
                }
                Err(error.with_operation_id(operation_id))
            }
        }
    }

    async fn prepare_deploy_input(
        &self,
        app_id: &str,
        request: StartAppRequest,
        restart: bool,
        preparation: DeploymentPreparation,
        operation_id: &str,
    ) -> AppResult<DeployInput> {
        let mut request = self.validate_hot_env(app_id, request).await?;
        request.url = request.url.map(|url| url.trim().to_owned());
        request.release_id = request.release_id.map(|id| id.trim().to_owned());
        let previous = self
            .runtime
            .get_deployment_status(app_id)
            .await
            .map_err(|error| map_runtime_error("Read deployment preparation target", error))?;
        let has_url = request
            .url
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty());
        if preparation.is_retained()
            || (restart
                && !has_url
                && previous.is_none()
                && self.config.default_recovery_enabled
                && self.config.access_mode == crate::config::AppAccessMode::Kubernetes)
        {
            let identity = self
                .metadata
                .store
                .get_application(app_id)
                .await?
                .ok_or_else(|| {
                    AppOperationError::NotFound(format!("Application identity not found: {app_id}"))
                })?;
            if identity.state != shared_types::UserAppLifecycleState::Active {
                return Err(AppOperationError::NotFound(format!(
                    "Application is not active: {app_id}"
                )));
            }
            let params = if previous.is_none() {
                let retained = self
                    .runtime
                    .retained_app_runtime_configuration(app_id, &identity.lifecycle_id)
                    .await
                    .map_err(|error| {
                        map_runtime_error("Read retained application runtime configuration", error)
                    })?;
                let mut params = match retained {
                    Some(params) => params,
                    None if self.config.default_recovery_enabled
                        && self.config.access_mode == crate::config::AppAccessMode::Kubernetes =>
                    {
                        let storage = self
                            .runtime
                            .discover_retained_app_storage(
                                app_id,
                                shared_types::UserAppOperationScope::Prod,
                            )
                            .await
                            .map_err(|error| {
                                map_runtime_error("Inspect retained production workspace", error)
                            })?
                            .ok_or_else(|| {
                                AppOperationError::NotFound(
                                    "No retained production workspace is available".into(),
                                )
                            })?;
                        let saved = self
                            .metadata
                            .store
                            .read_retained_runtime_input(app_id, &identity.lifecycle_id)
                            .await?;
                        let previous_params = saved.as_ref().and_then(|input| {
                            #[derive(serde::Deserialize)]
                            struct Projection { params: container_runtime_api::ContainerCreateParams }
                            match serde_json::from_str::<Projection>(input.encoded()) {
                                Ok(value) if value.params.service_type == shared_types::ServiceType::Userapp
                                    && value.params.execution_context.is_none() && value.params.mutation_target.is_none() => Some(value.params),
                                Ok(_) | Err(_) => {tracing::warn!(app_id,"Stored runtime parameters cannot be reused; defaults and retained workspace remain available");None}
                            }
                        });
                        let env = request
                            .env
                            .clone()
                            .or_else(|| previous_params.as_ref().and_then(|p| p.env.clone()))
                            .map(crate::release_flow::identity::business_env);
                        let mut create = self.empty_runtime_request(
                            app_id,
                            app_id,
                            env,
                            Some(&identity.lifecycle_id),
                        )?;
                        // The volume journal owns the deployment generation, not this new Pod.
                        if let Some(env) = &mut create.env {
                            env.remove(shared_types::APP_DEPLOY_GENERATION_ID);
                            env.insert("APP_CLI_RECOVER_RETAINED".into(), operation_id.into());
                        }
                        let mut params = self.build_container_params(app_id, &create).await?;
                        if let Some(saved) = previous_params {
                            params.secrets = saved.secrets;
                            params.app_resources = saved.app_resources;
                            params.resource_limits = saved.resource_limits;
                            params.tenant_id = identity.tenant_id.clone().or(saved.tenant_id);
                            params.space_id = identity.space_id.clone().or(saved.space_id);
                        }
                        params.retained_storage = Some(storage);
                        params
                    }
                    None => {
                        return Err(AppOperationError::InvalidState(
                            "The application has no retained runtime configuration".into(),
                        ));
                    }
                };
                if let Some(header) = request.header_resources.as_deref() {
                    crate::runtime::params::apply_header_resource_overrides(&mut params, header);
                }
                params.recycle_enabled = request
                    .idle_timeout_seconds
                    .map(|value| value > 0)
                    .or(identity.runtime_policy.recycle_enabled);
                params.idle_timeout_seconds = request
                    .idle_timeout_seconds
                    .or(identity.runtime_policy.idle_timeout_seconds);
                Some(params)
            } else {
                // Another admitted control may have restored compute while the
                // traffic coordinator reacquired the deployment lease. Reuse it,
                // without rolling its image or reapplying an older configuration.
                None
            };
            return Ok(DeployInput {
                version: 1,
                request,
                params,
                previous,
                restart: false,
                restart_image: None,
            });
        }
        if restart && !has_url && previous.is_none() {
            return Err(map_runtime_error(
                "Read deployment restart target",
                container_runtime_api::ContainerRuntimeError::ContainerNotFound(
                    "The retained application has no physical workload to restart".into(),
                ),
            ));
        }
        if has_url
            && request
                .release_id
                .as_deref()
                .is_none_or(|value| value.trim().is_empty())
        {
            request.release_id = Some(super::start::generate_release_id());
        }
        let params = if has_url
            || request.env.is_some()
            || request.header_resources.is_some()
            || previous.is_none()
        {
            // 仅纯启停/资源头更新（无 url、无显式 env）且已有部署时，不把 live
            // 环境当作“用户输入”重建：交给 build_container_params_from_update
            // 自己读回 live env 并剥离/保留平台保留变量，避免 ensure_business_env
            // 误拒 APP_DEPLOY_URL 等平台变量。
            let env = if let Some(env) = &request.env {
                Some(env.clone())
            } else if previous.is_some() && !has_url {
                None
            } else if previous.is_some() {
                Some(
                    self.runtime
                        .get_app_container_spec(app_id)
                        .await
                        .map_err(|error| map_runtime_error("Read deployment environment", error))?
                        .env
                        .unwrap_or_default(),
                )
            } else {
                Some(Default::default())
            };
            let mut env = env;
            if has_url {
                let env = env.get_or_insert_with(Default::default);
                env.remove("APP_CLI_RECOVER_RETAINED");
                crate::release_flow::identity::strip_release_identity(env);
                crate::release_flow::identity::ensure_no_reserved_env(env)?;
                env.insert(
                    "APP_DEPLOY_URL".into(),
                    request.url.clone().ok_or_else(|| {
                        AppOperationError::Validation("Deployment URL is required".into())
                    })?,
                );
                env.insert(
                    "APP_RELEASE_ID".into(),
                    request.release_id.clone().ok_or_else(|| {
                        AppOperationError::Validation("Release identity is required".into())
                    })?,
                );
                env.insert(
                    "APP_DEPLOY_SHA256".into(),
                    super::start::normalize_deploy_sha(request.sha256.as_deref())?,
                );
                env.insert(
                    shared_types::APP_DEPLOY_OPERATION_ID.into(),
                    operation_id.into(),
                );
                env.insert(
                    shared_types::APP_DEPLOY_GENERATION_ID.into(),
                    operation_id.into(),
                );
            } else if let Some(env) = env.as_mut() {
                crate::release_flow::identity::ensure_business_env(env)?;
            }
            Some(if let Some(current) = &previous {
                self.build_container_params_from_update(
                    app_id,
                    &UpdateAppRequest {
                        request_id: None,
                        lifecycle_id: request.lifecycle_id.clone(),
                        name: None,
                        image: None,
                        env,
                        secrets: None,
                        resources: None,
                        header_resources: request.header_resources.clone(),
                        tenant_id: None,
                        space_id: None,
                        expected_resource_version: current.resource_version.clone(),
                        recycle_enabled: request.idle_timeout_seconds.map(|value| value > 0),
                        idle_timeout_seconds: request.idle_timeout_seconds,
                    },
                    current,
                )
                .await?
            } else {
                let mut create = self.empty_runtime_request(
                    app_id,
                    app_id,
                    env,
                    request.lifecycle_id.as_deref(),
                )?;
                create.resources = request.header_resources.as_deref().cloned();
                create.recycle_enabled = request.idle_timeout_seconds.map(|value| value > 0);
                create.idle_timeout_seconds = request.idle_timeout_seconds;
                self.build_container_params(app_id, &create).await?
            })
        } else {
            None
        };
        let restart_image = if previous.is_some() && params.is_none() {
            crate::runtime::params::platform_restart_image(
                &std::env::var("RCODER_RUNTIME_IMAGE_DIGEST").ok(),
            )
        } else {
            None
        };
        Ok(DeployInput {
            version: 1,
            request,
            params,
            previous,
            restart,
            restart_image,
        })
    }

    pub(super) async fn execute_deploy_input(
        &self,
        app_id: &str,
        input: DeployInput,
        operation: &mut OwnedOperation,
        guard: Arc<AppOperationGuard>,
    ) -> AppResult<StartAppResult> {
        let DeployInput {
            version: _,
            request,
            params,
            previous,
            restart,
            restart_image,
        } = input;
        operation.bind_lease(&guard).await?;
        let context = operation.execution_context();
        if self
            .metadata
            .store
            .get_operation(app_id, &context.operation_id)
            .await?
            .is_some_and(|record| replay_requires_reconciliation(&record.step, &record.checkpoint))
        {
            guard.mark_mutating()?;
            return Err(AppOperationError::InvalidState(
                "Original database, hot deployment or unknown-outcome schema/SQL write requires \
                 reconciliation before deployment replay"
                    .into(),
            ));
        }

        super::start::validate_start_request(app_id, &request)?;
        let url = request
            .url
            .as_deref()
            .filter(|value| !value.trim().is_empty());
        let mut hot = false;
        let mut pg_aligned = None;
        if let Some(url) = url
            && request.deploy_mode == Some(DeployMode::Hot)
        {
            operation
                .checkpoint("hot_preflight", serde_json::json!({"context":context}))
                .await?;
            let prepared_hot = self
                .prepare_hot_deployment(
                    app_id,
                    super::hot_deploy::HotArtifact {
                        url,
                        release_id: request.release_id.as_deref().ok_or_else(|| {
                            AppOperationError::Validation("Release identity is required".into())
                        })?,
                        sha256: &super::start::normalize_deploy_sha(request.sha256.as_deref())?,
                    },
                    &request,
                    guard.clone(),
                    &context.operation_id,
                )
                .await?;
            if let Some(task) = prepared_hot {
                if request.header_resources.is_some() {
                    let live_spec =
                        self.runtime
                            .get_app_container_spec(app_id)
                            .await
                            .map_err(|error| {
                                map_runtime_error(
                                    "Read live resources before hot deployment",
                                    error,
                                )
                            })?;
                    let storage_current = if request
                        .header_resources
                        .as_deref()
                        .and_then(|header| header.storage.as_deref())
                        .is_some()
                    {
                        self.runtime
                            .capture_app_storage_resize(&context)
                            .await
                            .map_err(|error| {
                                map_runtime_error(
                                    "Capture application storage before hot deployment",
                                    error,
                                )
                            })?
                            .map(|target| target.current_size)
                    } else {
                        None
                    };
                    validate_hot_resource_changes(
                        request.header_resources.as_deref(),
                        live_spec.resources.as_ref(),
                        storage_current.as_deref(),
                    )?;
                }
                if let Some(pg) = &request.pg {
                    self.apply_explicit_deployment_credentials(operation, &guard, pg)
                        .await?;
                    pg_aligned = Some(true);
                }
                let previous_evidence = self
                    .metadata
                    .store
                    .get_operation(app_id, &context.operation_id)
                    .await?
                    .ok_or_else(|| {
                        AppOperationError::InvalidState("Hot operation disappeared".into())
                    })?
                    .checkpoint;
                // From this boundary password-only recovery must not release the
                // lease: a separate deployment write may have reached the owner.
                let target = task.capture_recovery_target(&context).await?;
                if let Some(password_target) = previous_evidence.get("explicit_pg_target") {
                    let password_target: shared_types::RuntimeConfigurationTarget =
                        serde_json::from_value(password_target.clone()).map_err(|error| {
                            AppOperationError::InvalidState(format!(
                                "Read deployment password target before hot execution: {error}"
                            ))
                        })?;
                    if password_target != target {
                        return Err(AppOperationError::Conflict(
                            "Hot deployment target differs from the verified database target"
                                .into(),
                        ));
                    }
                }
                operation
                    .checkpoint(
                        "hot_execution",
                        serde_json::json!({
                            "hot_execution": {
                                "context": context,
                                "phase": "submit",
                                "receipt_protocol": 1,
                                "target": target,
                                "release_id": request.release_id,
                                "converge_env": task.recovery_environment(),
                                "converge_precondition": task.env_write_precondition(),
                                "previous_evidence": previous_evidence
                            }
                        }),
                    )
                    .await?;
                operation.authorize_mutation().await?;
                task.execute_captured(&context, &target, request.pg.as_ref(), operation)
                    .await?;
                hot = true;
            }
        }
        let configuration_applied = !hot && params.is_some();
        if !hot {
            if let Some(params) = params {
                if let Some(previous) = previous {
                    self.execute_update(app_id, params, previous, operation, &guard)
                        .await?;
                } else {
                    self.execute_creation(app_id, params, operation, &guard)
                        .await?;
                }
            } else {
                let target = self
                    .capture_bound_app_target(
                        &context,
                        previous
                            .as_ref()
                            .and_then(|value| value.resource_version.as_deref()),
                    )
                    .await?;
                operation
                    .checkpoint(
                        "deployment_control_target",
                        serde_json::json!({"target":target}),
                    )
                    .await?;
                operation.authorize_mutation().await?;
                guard.mark_mutating()?;
                if restart {
                    self.runtime
                        .restart_app_target(&target, restart_image.as_deref())
                        .await
                } else {
                    self.runtime
                        .start_app_target_with_image(&target, restart_image.as_deref())
                        .await
                }
                .map_err(|error| {
                    map_runtime_mutation_error(
                        "container_start",
                        "Start captured deployment",
                        error,
                    )
                })?;
                if restart || restart_image.is_some() {
                    self.refresh_pingora_after_restart(app_id).await;
                }
            }
        }
        // Explicit pg input aligns before the business wait: the management
        // channel and PG readiness never depend on business Service Ready,
        // while the business may need the new password before it can be Ready.
        if !hot && let Some(pg) = &request.pg {
            self.apply_explicit_deployment_credentials(operation, &guard, pg)
                .await?;
            pg_aligned = Some(true);
        }
        if !hot && url.is_some() {
            self.wait_deploy_stage(app_id, &context.operation_id, &guard)
                .await?;
        }
        // Hot and control-only paths do not rebuild configuration, so apply the
        // policy under the same operation and physical target fence.
        if let Some(idle) = request.idle_timeout_seconds
            && !configuration_applied
        {
            let target = self.capture_bound_app_target(&context, None).await?;
            operation
                .checkpoint(
                    "deployment_policy_target",
                    serde_json::json!({"target":target}),
                )
                .await?;
            operation.authorize_mutation().await?;
            guard.mark_mutating()?;
            self.runtime
                .patch_app_policy_target(
                    &target,
                    &shared_types::UserAppRuntimePolicy {
                        recycle_enabled: Some(idle > 0),
                        idle_timeout_seconds: Some(idle),
                        wake_on_traffic: Some(true),
                    },
                )
                .await
                .map_err(|error| {
                    map_runtime_mutation_error(
                        "runtime_policy_apply",
                        "Apply deployment policy",
                        error,
                    )
                })?;
        }
        // 库表结构对齐（dev 快照 → prod）：部署段完成后、包内 database SQL 之前。
        // 缺省失败只进报告不阻断（见 lifecycle/deploy_schema_sync.rs）；apply 结果未知除外。
        let schema_sync = self
            .sync_schema_during_deploy(app_id, &request, operation, &guard)
            .await?;
        let sql_report = if url.is_some() && !hot && request.auto_execute_sql.unwrap_or(true) {
            // 包内 SQL 的执行策略：只有请求了对齐（带 dev 快照 URL）才过滤结构 DDL；
            // 过滤与回退由 schema_sync 选项控制，回退依据本次对齐是否收敛。
            let sync_options = request.schema_sync.clone().unwrap_or_default();
            let sql_policy = if request.dev_schema_sql_url.is_some() {
                DatabaseSqlPolicy {
                    filter_schema_ddl: sync_options.filter_database_sql,
                    fallback_on_sync_failure: sync_options.database_sql_fallback,
                    sync_converged: schema_sync
                        .as_ref()
                        .is_some_and(|report| report.converged == Some(true)),
                }
            } else {
                DatabaseSqlPolicy::original()
            };
            match self
                .execute_database_sql_during_deploy(app_id, sql_policy, operation)
                .await
            {
                Ok(report) => Some(report),
                Err(error) => match package_sql_failure(&error) {
                    Some(PackageSqlFailure::NotDispatched) => {
                        // 没有任何数据库写被发出：没有需要保护的不确定性。保留证据、
                        // 以终态失败收尾，不留围栏，下一次部署或重启照常受理。
                        operation
                            .fail_finalized(
                                PACKAGE_SQL_BLOCKED_STEP,
                                serde_json::json!({
                                    "database_sql_blocked": {
                                        "code": error.code(),
                                        "message": error.to_string(),
                                        "database_write_dispatched": false,
                                    }
                                }),
                                &error,
                            )
                            .await?;
                        guard.mark_completed();
                        return Err(error);
                    }
                    Some(PackageSqlFailure::OutcomeUnknown) => {
                        // 写已发出但结果未知：不能记成"部署成功、SQL 进报告"。
                        // 派发前的身份和这次的证据已经由执行方落盘（文件清单、开始时间、
                        // 单条预算）；重放守卫据此拒绝自动重放，恢复对账器等原命令的
                        // 期限过去后再收束，包内 SQL 需要运维显式确认。
                        return Err(error);
                    }
                    None => {
                        tracing::warn!(app_id, %error, "Deployment SQL execution failed");
                        None
                    }
                },
            }
        } else {
            None
        };
        let pg_error = None;
        self.invalidate_deploy_cache().await;
        let mut runtime = self.get_app(app_id).await?;
        runtime.wake_on_traffic = Some(true);
        if let Some(idle) = request.idle_timeout_seconds {
            runtime.recycle_enabled = Some(idle > 0);
            runtime.idle_timeout_seconds = Some(idle);
        }
        let result = StartAppResult {
            operation_id: Some(context.operation_id),
            runtime,
            release_id: if url.is_some() {
                request.release_id
            } else {
                None
            },
            pg_aligned,
            pg_error,
            sql_report,
            schema_sync,
        };
        operation
            .checkpoint(
                "deployment_completed",
                serde_json::to_value(&result).map_err(|_| {
                    AppOperationError::Backend("Encode deployment completion".into())
                })?,
            )
            .await?;
        Ok(result)
    }

    /// Restart may replace the physical container (Docker recreate on image
    /// roll) and change its IP; K8s re-registration recomputes the Service
    /// FQDN (no-op shape). Registration is advisory: a failed status read
    /// warns instead of failing the already-committed restart.
    pub(super) async fn refresh_pingora_after_restart(&self, app_id: &str) {
        match self.runtime.get_deployment_status(app_id).await {
            Ok(Some(status)) => {
                let mut http_ports = self.registered_http_ports(app_id);
                for port in &status.ports {
                    if port.expose_type == container_runtime_api::ExposeType::Http
                        && !http_ports.contains(&port.port)
                    {
                        http_ports.push(port.port);
                    }
                }
                if http_ports.is_empty() || status.replicas == 0 {
                    return;
                }
                self.register_pingora_backends(
                    app_id,
                    &http_ports,
                    status.pod_ip.as_deref().unwrap_or_default(),
                )
                .await;
            }
            Ok(None) => {
                tracing::warn!(
                    app_id,
                    "Post-restart status read found no deployment; pingora backend left unchanged"
                );
            }
            Err(error) => {
                tracing::warn!(
                    app_id,
                    %error,
                    "Post-restart status read failed; pingora backend left unchanged"
                );
            }
        }
    }
}

#[cfg(test)]
#[path = "deploy_control/terminal_stop_tests.rs"]
mod terminal_stop_tests;

#[cfg(test)]
mod default_recovery_tests {
    use super::*;
    use crate::test_support::{MockRuntime, restart_image_env, test_service};
    #[tokio::test]
    async fn retained_prod_defaults_capture_original_volume_and_do_not_deploy_source() {
        restart_image_env();
        let root = tempfile::tempdir().unwrap();
        let runtime = Arc::new(MockRuntime::default());
        let mut service = test_service(root.path(), runtime.clone()).await;
        service.config.access_mode = crate::config::AppAccessMode::Kubernetes;
        let app = service
            .metadata
            .store
            .ensure_identity("retainedprod")
            .await
            .unwrap();
        let storage = shared_types::UserAppRetainedStorage {
            services: Vec::new(),
            app_id: app.app_id.clone(),
            scope: shared_types::UserAppOperationScope::Prod,
            lifecycle_id: Some(app.lifecycle_id.clone()),
            volumes: vec![shared_types::AppResourceIdentity {
                kind: shared_types::AppResourceKind::PersistentVolumeClaim,
                name: "prod-pvc".into(),
                uid: "original-volume".into(),
                resource_version: Some("1".into()),
            }],
        };
        runtime
            .retained_storage
            .insert(app.app_id.clone(), storage.clone());
        let request = StartAppRequest {
            env: Some(std::collections::HashMap::from([(
                "BUSINESS_SETTING".into(),
                "current-request".into(),
            )])),
            idle_timeout_seconds: Some(731),
            lifecycle_id: Some(app.lifecycle_id),
            ..Default::default()
        };
        let input = service
            .prepare_deploy_input(
                &app.app_id,
                request.clone(),
                false,
                DeploymentPreparation::RetainedRuntime(
                    Arc::new(Default::default()),
                    tokio::time::Instant::now() + std::time::Duration::from_secs(30),
                ),
                "recover-prod",
            )
            .await
            .unwrap();
        let params = input.params.unwrap();
        assert_eq!(params.retained_storage, Some(storage));
        assert_eq!(params.idle_timeout_seconds, Some(731));
        assert_eq!(params.recycle_enabled, Some(true));
        let env = params.env.unwrap();
        assert_eq!(env["BUSINESS_SETTING"], "current-request");
        assert!(!env.contains_key("APP_DEPLOY_URL"));
        assert!(!env.contains_key(shared_types::APP_DEPLOY_GENERATION_ID));
        assert_eq!(env["APP_CLI_RECOVER_RETAINED"], "recover-prod");
        service.config.default_recovery_enabled = false;
        assert!(
            service
                .prepare_deploy_input(
                    &app.app_id,
                    request,
                    false,
                    DeploymentPreparation::RetainedRuntime(
                        Arc::new(Default::default()),
                        tokio::time::Instant::now() + std::time::Duration::from_secs(30)
                    ),
                    "disabled"
                )
                .await
                .is_err()
        );
    }
}

#[cfg(test)]
mod write_fence_tests {
    use super::*;
    use serde_json::json;

    const SCHEMA_SYNC_RESULT: &str = super::super::deploy_schema_sync::SCHEMA_SYNC_RESULT_STEP;

    #[test]
    fn explicit_database_and_hot_deployment_evidence_still_require_reconciliation() {
        let checkpoint = json!({"explicit_pg_target": {"deployment_generation": "g1"}});
        assert!(replay_requires_reconciliation(
            "explicit_pg_applying",
            &checkpoint
        ));
        let checkpoint = json!({"hot_execution": {"phase": "submit"}});
        assert!(replay_requires_reconciliation("hot_execution", &checkpoint));
    }

    #[test]
    fn a_write_whose_outcome_is_unknown_requires_reconciliation() {
        let checkpoint = json!({
            "report": {"error_code": "ERR_OPERATION_OUTCOME_UNKNOWN"},
            "applied": false
        });
        assert!(replay_requires_reconciliation(
            SCHEMA_SYNC_RESULT,
            &checkpoint
        ));
        let checkpoint = json!({"database_sql_blocked": {
            "code": "ERR_OPERATION_OUTCOME_UNKNOWN",
            "message": "package database SQL outcome is unknown"
        }});
        assert!(replay_requires_reconciliation(
            PACKAGE_SQL_BLOCKED_STEP,
            &checkpoint
        ));
    }

    #[test]
    fn known_outcomes_do_not_require_reconciliation() {
        // 库表对齐在写之前失败，或 psql 明确报错：结果已知
        let checkpoint =
            json!({"stage": "Download", "error_code": "ERR_PG_SCHEMA_DOWNLOAD_FAILED"});
        assert!(!replay_requires_reconciliation(
            SCHEMA_SYNC_RESULT,
            &checkpoint
        ));
        let checkpoint = json!({"stage": "Apply", "error_code": "ERR_DATABASE_COMMAND_FAILED"});
        assert!(!replay_requires_reconciliation(
            SCHEMA_SYNC_RESULT,
            &checkpoint
        ));
        // 运行时不支持：一条都没发出
        let checkpoint = json!({"database_sql_blocked": {
            "code": "ERR_PROTOCOL_UNSUPPORTED",
            "message": "the application runtime image has no pg-command route"
        }});
        assert!(!replay_requires_reconciliation(
            PACKAGE_SQL_BLOCKED_STEP,
            &checkpoint
        ));
        // 同一个码记在别的 step 下不算
        let checkpoint = json!({"error_code": "ERR_OPERATION_OUTCOME_UNKNOWN"});
        assert!(!replay_requires_reconciliation(
            "deployment_completed",
            &checkpoint
        ));
    }

    #[test]
    fn package_sql_failures_are_finalized_or_fenced_by_whether_a_write_was_dispatched() {
        let diagnostic = |code: &'static str| {
            AppOperationError::Diagnostic(shared_types::WakeFailure::new(code, "database_sql", "x"))
        };
        // 运行时不支持：一条 SQL 都没发出，不能留围栏
        assert_eq!(
            package_sql_failure(&diagnostic(shared_types::ERR_PROTOCOL_UNSUPPORTED)),
            Some(PackageSqlFailure::NotDispatched)
        );
        // 写已发出但结果未知：留围栏等对账
        assert_eq!(
            package_sql_failure(&diagnostic(shared_types::ERR_OPERATION_OUTCOME_UNKNOWN)),
            Some(PackageSqlFailure::OutcomeUnknown)
        );
        assert_eq!(
            package_sql_failure(&diagnostic(shared_types::ERR_DATABASE_COMMAND_FAILED)),
            None
        );
        assert_eq!(
            package_sql_failure(&AppOperationError::Backend("database scan failed".into())),
            None
        );
    }

    /// 没有任何数据库写被发出时，部署以终态失败收尾：保留证据、释放操作位，
    /// 同一个应用的下一次部署照常受理，不会被一条无需保护的记录挡住。
    #[tokio::test]
    async fn an_undispatched_package_sql_failure_leaves_no_fence() {
        use crate::test_support::{MockRuntime, test_service};
        use shared_types::{
            UserAppAdmission, UserAppAdmissionOutcome, UserAppControlCommand, UserAppOperationKind,
            UserAppOperationState,
        };
        use std::sync::Arc;

        crate::test_support::restart_image_env();
        let directory = tempfile::tempdir().expect("directory");
        let runtime = Arc::new(MockRuntime::default());
        let service = test_service(directory.path(), runtime.clone()).await;
        let store = service.metadata.store.clone();
        let input = UserAppExecutionInput::new(
            serde_json::to_string(&serde_json::json!({
                "version": 1,
                "request": StartAppRequest::default(),
                "params": null,
                "previous": null,
                "restart": false,
                "restart_image": null
            }))
            .expect("encode deployment input"),
        );
        let admission = UserAppAdmission {
            runtime_policy_on_success: None,
            app_id: "nodispatch".into(),
            lifecycle_id: None,
            operation_id: "no-dispatch-operation".into(),
            request_id: Some("no-dispatch-request".into()),
            request_fingerprint: "a".repeat(64),
            kind: UserAppOperationKind::StartDeployment,
            command: Some(UserAppControlCommand::Deploy {
                restart: false,
                input_digest: input.digest(),
                serving_recovery: false,
            }),
            metadata: None,
        };
        let mut operation =
            OwnedOperation::admit_with_input(store.clone(), admission, Some(&input))
                .await
                .expect("admit");
        let error = AppOperationError::Diagnostic(shared_types::WakeFailure::new(
            shared_types::ERR_PROTOCOL_UNSUPPORTED,
            "database_sql",
            "package database SQL could not run: the application runtime image has no \
             pg-command route. Not run: database/001_init.sql",
        ));
        operation
            .fail_finalized(
                PACKAGE_SQL_BLOCKED_STEP,
                json!({
                    "database_sql_blocked": {
                        "code": error.code(),
                        "message": error.to_string(),
                        "database_write_dispatched": false,
                    }
                }),
                &error,
            )
            .await
            .expect("finalize without a fence");
        assert!(operation.is_finished());

        let settled = store
            .get_operation("nodispatch", "no-dispatch-operation")
            .await
            .expect("query")
            .expect("record");
        assert_eq!(settled.state, UserAppOperationState::Failed);
        assert_eq!(
            settled.error_code.as_deref(),
            Some(shared_types::ERR_PROTOCOL_UNSUPPORTED)
        );
        assert_eq!(
            settled.checkpoint["database_sql_blocked"]["database_write_dispatched"],
            false
        );
        let identity = store
            .get_application("nodispatch")
            .await
            .expect("identity query")
            .expect("identity");
        assert!(identity.active_operations.prod.is_none());

        // 操作位已释放：同一应用的新部署被正常受理
        let next_input = UserAppExecutionInput::new(
            serde_json::to_string(&serde_json::json!({
                "version": 1,
                "request": StartAppRequest::default(),
                "params": null,
                "previous": null,
                "restart": false,
                "restart_image": null
            }))
            .expect("encode deployment input"),
        );
        let next = UserAppAdmission {
            runtime_policy_on_success: None,
            app_id: "nodispatch".into(),
            lifecycle_id: Some(identity.lifecycle_id),
            operation_id: "next-deployment-operation".into(),
            request_id: Some("next-deployment-request".into()),
            request_fingerprint: "b".repeat(64),
            kind: UserAppOperationKind::StartDeployment,
            command: Some(UserAppControlCommand::Deploy {
                restart: false,
                input_digest: next_input.digest(),
                serving_recovery: false,
            }),
            metadata: None,
        };
        assert!(matches!(
            store
                .admit_with_input(&next, Some(&next_input))
                .await
                .expect("the next deployment is admitted"),
            UserAppAdmissionOutcome::Accepted(_)
        ));
    }
}

#[cfg(test)]
mod hot_resource_validation_tests {
    use super::validate_hot_resource_changes;
    use crate::models::ResourceLimits;
    use container_runtime_api::AppResourceRequirements;

    fn live() -> AppResourceRequirements {
        AppResourceRequirements {
            cpu: Some("2".into()),
            memory: Some("6Gi".into()),
            storage: None,
            ephemeral_storage: Some("50Gi".into()),
        }
    }

    #[test]
    fn equal_header_is_allowed_and_changed_fields_are_rejected() {
        let same = ResourceLimits {
            cpu: Some("2000m".into()),
            memory: Some("6442450944".into()),
            storage: Some("50Gi".into()),
            ephemeral_storage: Some("51200Mi".into()),
        };
        validate_hot_resource_changes(Some(&same), Some(&live()), Some("100Gi"))
            .expect("equal values and storage shrink/no-op are allowed");

        let changed = ResourceLimits {
            cpu: Some("4".into()),
            memory: Some("8Gi".into()),
            storage: Some("200Gi".into()),
            ephemeral_storage: Some("60Gi".into()),
        };
        let error = validate_hot_resource_changes(Some(&changed), Some(&live()), Some("100Gi"))
            .expect_err("changed resources must be rejected");
        let message = error.to_string();
        for field in ["cpu", "memory", "ephemeral-storage", "storage"] {
            assert!(message.contains(field), "{message}");
        }
        assert!(message.contains("deploy_mode=pod"), "{message}");
    }

    #[test]
    fn absent_header_is_allowed() {
        validate_hot_resource_changes(None, None, None).expect("no resource intent");
    }
}
