//! One transaction algorithm for PostgreSQL and Turso. Runtime effects never
//! execute here; the storage owner drains complete admitted transactions.
mod activity;
#[cfg(feature = "pg")]
mod builder_retirement;
#[cfg(feature = "pg")]
pub(crate) use builder_retirement::authorize_builder_registration_retirement;
#[cfg(feature = "pg")]
mod builder_registration;
#[cfg(feature = "pg")]
pub(crate) use builder_registration::{
    bind_completed_builder_registration, commit_builder_registration_adoption,
    commit_missing_builder_registration_adoption, completed_builder_registration_candidates,
};
#[cfg(test)]
mod activity_tests;
#[cfg(test)]
mod admission_cancellation_tests;
#[cfg(all(test, any(feature = "userapp-turso", feature = "pg")))]
mod builder_restart_stop_observation_tests;
mod codec;
mod compute;
#[cfg(all(test, any(feature = "userapp-turso", feature = "pg")))]
mod compute_deadline_tests;
mod compute_execution;
#[cfg(all(test, any(feature = "userapp-turso", feature = "pg")))]
mod compute_interrupted_update_tests;
mod compute_recovery;
#[cfg(all(test, feature = "userapp-turso"))]
mod compute_tests;
#[cfg(test)]
mod concurrency_tests;
mod configuration;
#[cfg(all(test, feature = "userapp-turso"))]
mod configuration_tests;
#[cfg(all(test, any(feature = "userapp-turso", feature = "pg")))]
mod kubernetes_restart_stop_confirmation_tests;
#[cfg(feature = "userapp-turso")]
mod local_format;
#[cfg(all(test, feature = "userapp-turso"))]
mod local_tests;
mod ops;
#[cfg(all(test, feature = "pg"))]
mod pg_commit_reply_tests;
#[cfg(test)]
mod recovery_scan_tests;
mod recovery_witness;
mod repo;
mod retained_input;
#[cfg(test)]
mod transaction_fault_tests;
#[cfg(test)]
mod wake_fence_tests;

use super::storage;
use crate::db::{owner::DatabaseOwner, schema::Backend};
use futures::future::BoxFuture;
use shared_types::*;
use toasty_core::driver::{IsolationLevel, operation::TransactionMode};

pub struct ToastyUserAppStore {
    owner: DatabaseOwner,
    backend: Backend,
    #[cfg(test)]
    admission_gate: Option<std::sync::Arc<admission_cancellation_tests::AdmissionGate>>,
}
#[cfg(any(test, feature = "test-support"))]
impl ToastyUserAppStore {
    /// 测试辅助：把一条操作记录的执行者清空，构造"历史版本数据 / 人工 SQL"
    /// 产生的无执行者声明形态（当前 API 产生不了这种记录）。
    pub async fn clear_operation_executor_for_test(
        &self,
        app_id: &str,
        operation_id: &str,
    ) -> Result<(), UserAppStoreError> {
        let app_id = app_id.to_owned();
        let operation_id = operation_id.to_owned();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                let changed = toasty::sql::statement(repo::sql(
                    backend,
                    "UPDATE userapp_operations SET executor_id=NULL \
                     WHERE app_id=$1 AND operation_id=$2 \
                       AND state='recovery_required' AND executor_id IS NOT NULL",
                ))
                .bind(&app_id)
                .bind(&operation_id)
                .exec(tx)
                .await
                .map_err(storage)?;
                if changed != 1 {
                    return Err(UserAppStoreError::VersionConflict);
                }
                Ok(())
            })
        })
        .await
    }
}

impl ToastyUserAppStore {
    pub(crate) fn from_owner(owner: DatabaseOwner, backend: Backend) -> Self {
        Self {
            owner,
            backend,
            #[cfg(test)]
            admission_gate: None,
        }
    }

    async fn run<T, F>(&self, read_only: bool, body: F) -> Result<T, UserAppStoreError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(
                &'a mut dyn toasty::Executor,
                Backend,
            ) -> BoxFuture<'a, Result<T, UserAppStoreError>>
            + Send
            + Clone
            + 'static,
    {
        let backend = self.backend;
        self.owner.execute(move |mut db| async move {
            // Replay the complete database-only transaction from the original
            // request. Never retry a commit/connection error: its result can be
            // unknown. Domain/CAS conflicts are known rolled-back attempts.
            for attempt in 0..3 {
                let mut builder = db.transaction_builder();
                if backend == Backend::Turso {
                    builder = builder.mode(TransactionMode::Immediate);
                } else if read_only {
                    builder = builder.isolation(IsolationLevel::RepeatableRead).read_only(true);
                }
                let mut tx = builder.begin().await?;
                match body.clone()(&mut tx, backend).await {
                    Ok(value) => { tx.commit().await?; return Ok(Ok(value)); }
                    Err(error) => {
                        if let Err(rollback) = tx.rollback().await {
                            anyhow::bail!("UserApp transaction failed ({error}); rollback failed ({rollback}); outcome requires verification");
                        }
                        if !read_only && matches!(error, UserAppStoreError::VersionConflict) && attempt < 2 {
                            tokio::time::sleep(std::time::Duration::from_millis(5 * (attempt + 1))).await;
                            continue;
                        }
                        return Ok(Err(error));
                    }
                }
            }
            anyhow::bail!("UserApp transaction retry budget exhausted")
        }).await.map_err(storage)?
    }
}
#[async_trait::async_trait]
impl super::control::UserAppStoreControl for ToastyUserAppStore {
    async fn shutdown(&self) -> Result<(), UserAppStoreError> {
        self.owner.shutdown().await.map_err(storage)
    }
}

#[async_trait::async_trait]
impl UserAppLifecycleStore for ToastyUserAppStore {
    async fn get_recovery_witness(
        &self,
        app_id: &str,
        lifecycle_id: &str,
    ) -> Result<Option<UserAppDiscoveredIdentity>, UserAppStoreError> {
        let app_id = app_id.to_owned();
        let lifecycle_id = lifecycle_id.to_owned();
        self.run(true, move |tx, _backend| {
            Box::pin(async move { recovery_witness::original(tx, &app_id, &lifecycle_id).await })
        })
        .await
    }
    async fn get_recovery_storage_witness(
        &self,
        app_id: &str,
        lifecycle_id: &str,
    ) -> Result<Option<UserAppDiscoveredIdentity>, UserAppStoreError> {
        let app_id = app_id.to_owned();
        let lifecycle_id = lifecycle_id.to_owned();
        self.run(true, move |tx, _backend| {
            Box::pin(async move { recovery_witness::remaining(tx, &app_id, &lifecycle_id).await })
        })
        .await
    }
    async fn restore_storage_identity(
        &self,
        storage: &UserAppRetainedStorage,
    ) -> Result<UserAppLifecycleRecord, UserAppStoreError> {
        storage
            .validate()
            .map_err(UserAppStoreError::InvalidOperation)?;
        let storage = storage.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                let mut proposed = super::domain::identity(&storage.app_id)?;
                if let Some(id) = &storage.lifecycle_id {
                    proposed.lifecycle_id = id.clone();
                }
                let app = repo::ensure(tx, backend, &proposed).await?;
                super::domain::validate_active(&app)?;
                if storage
                    .lifecycle_id
                    .as_ref()
                    .is_some_and(|id| id != &app.lifecycle_id)
                {
                    return Err(UserAppStoreError::LifecycleConflict);
                }
                Ok(app)
            })
        })
        .await
    }

    async fn restore_discovered_identity(
        &self,
        discovered: &UserAppDiscoveredIdentity,
    ) -> Result<UserAppLifecycleRecord, UserAppStoreError> {
        let discovered = discovered.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move { compute::restore_identity(tx, backend, &discovered).await })
        })
        .await
    }

    async fn admit_compute_control(
        &self,
        request: &ComputeControlRequest,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let request = request.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move { compute::admit(tx, backend, &request, false).await })
        })
        .await
    }
    async fn admit_idle_compute_repair(
        &self,
        request: &ComputeControlRequest,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let request = request.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move { compute::admit(tx, backend, &request, true).await })
        })
        .await
    }
    async fn get_compute_control(
        &self,
        app_id: &str,
        operation_id: &str,
    ) -> Result<Option<ComputeControlRecord>, UserAppStoreError> {
        let app_id = app_id.to_owned();
        let operation_id = operation_id.to_owned();
        self.run(true, move |tx, _| {
            Box::pin(async move { compute::get(tx, &app_id, &operation_id).await })
        })
        .await
    }

    async fn get_compute_control_updated_at(
        &self,
        app_id: &str,
        operation_id: &str,
        expected_revision: i64,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, UserAppStoreError> {
        let app_id = app_id.to_owned();
        let operation_id = operation_id.to_owned();
        self.run(true, move |tx, _| {
            Box::pin(async move {
                let row = crate::db::models::ComputeControl::filter_by_operation_id(&operation_id)
                    .first()
                    .exec(tx)
                    .await
                    .map_err(storage)?;
                row.filter(|row| row.app_id == app_id && row.revision == expected_revision)
                    .map(|row| {
                        chrono::DateTime::from_timestamp_micros(row.updated_at_us).ok_or_else(
                            || {
                                UserAppStoreError::InvalidOperation(
                                    "Invalid compute progress timestamp".into(),
                                )
                            },
                        )
                    })
                    .transpose()
            })
        })
        .await
    }

    async fn read_compute_status(
        &self,
        app_id: &str,
        lifecycle_id: &str,
        scope: UserAppOperationScope,
    ) -> Result<UserAppComputeStatus, UserAppStoreError> {
        let app_id = app_id.to_owned();
        let lifecycle_id = lifecycle_id.to_owned();
        self.run(true, move |tx, _| {
            Box::pin(async move { compute::read_status(tx, &app_id, &lifecycle_id, scope).await })
        })
        .await
    }

    async fn active_compute_controls(
        &self,
        app_id: &str,
    ) -> Result<Vec<ComputeControlRecord>, UserAppStoreError> {
        let app_id = app_id.to_owned();
        self.run(true, move |tx, backend| {
            Box::pin(async move { compute::active_controls(tx, backend, &app_id).await })
        })
        .await
    }

    async fn check_compute_access(
        &self,
        app_id: &str,
        scope: UserAppOperationScope,
        explicit_start: bool,
    ) -> Result<(), UserAppStoreError> {
        let app_id = app_id.to_owned();
        self.run(!explicit_start, move |tx, backend| {
            Box::pin(async move {
                compute::check_access(tx, backend, &app_id, scope, explicit_start).await
            })
        })
        .await
    }

    async fn compute_desired_stopped(
        &self,
        app_id: &str,
        lifecycle_id: &str,
        scope: UserAppOperationScope,
    ) -> Result<bool, UserAppStoreError> {
        let app_id = app_id.to_owned();
        let lifecycle_id = lifecycle_id.to_owned();
        self.run(true, move |tx, _| {
            Box::pin(
                async move { compute::desired_stopped(tx, &app_id, &lifecycle_id, scope).await },
            )
        })
        .await
    }

    async fn finalize_compute_interrupted_operation(
        &self,
        identity: &ComputeExecutorIdentity,
        snapshot: &UserAppOperationRecord,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let identity = identity.clone();
        let snapshot = snapshot.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                compute_execution::finalize_interrupted(tx, backend, &identity, &snapshot).await
            })
        })
        .await
    }

    async fn expire_deployment_update(
        &self,
        snapshot: &UserAppOperationRecord,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move { ops::expire_deployment_update(tx, backend, &snapshot).await })
        })
        .await
    }

    async fn reserve_compute_drain_recovery(
        &self,
        snapshot: &ComputeControlRecord,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();

        self.run(false, move |tx, backend| {
            Box::pin(async move { compute_recovery::reserve(tx, backend, &snapshot).await })
        })
        .await
    }

    async fn capture_compute_drain_lease(
        &self,
        snapshot: &ComputeControlRecord,
        receipt: &UserAppOperationLeaseReceipt,
        attempt: &UserAppExecutionContext,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let receipt = receipt.clone();
        let attempt = attempt.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                compute_recovery::capture(tx, backend, &snapshot, &receipt, &attempt).await
            })
        })
        .await
    }

    async fn resume_released_compute_drain(
        &self,
        snapshot: &ComputeControlRecord,
        released: Option<&UserAppOperationLeaseReceipt>,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let released = released.cloned();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                compute_recovery::resume(tx, backend, &snapshot, released.as_ref()).await
            })
        })
        .await
    }

    async fn record_compute_drain_problem(
        &self,
        snapshot: &ComputeControlRecord,
        code: &str,
        message: &str,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let code = code.to_owned();
        let message = message.to_owned();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                compute_recovery::problem(tx, backend, &snapshot, &code, &message).await
            })
        })
        .await
    }

    /// 恢复器把不可恢复（如 image-roll 滚动目标缺席）的 recovery_required
    /// compute 操作按 failed 终态收口：保留 checkpoint 证据并写 terminal_at_us。
    async fn fail_unrecoverable_compute_control(
        &self,
        snapshot: &ComputeControlRecord,
        code: &str,
        message: &str,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let code = code.to_owned();
        let message = message.to_owned();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                compute_recovery::fail_unrecoverable(tx, backend, &snapshot, &code, &message).await
            })
        })
        .await
    }

    async fn bind_compute_control_deadline(
        &self,
        snapshot: &ComputeControlRecord,
        deadline_epoch_ms: i64,
    ) -> Result<i64, UserAppStoreError> {
        let snapshot = snapshot.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                compute_recovery::bind_deadline(tx, backend, &snapshot, deadline_epoch_ms).await
            })
        })
        .await
    }

    async fn compute_control_deadline(
        &self,
        app_id: &str,
        operation_id: &str,
    ) -> Result<Option<i64>, UserAppStoreError> {
        let app_id = app_id.to_owned();
        let operation_id = operation_id.to_owned();
        self.run(true, move |tx, backend| {
            Box::pin(async move {
                compute_recovery::read_deadline(tx, backend, &app_id, &operation_id).await
            })
        })
        .await
    }

    async fn fail_expired_compute_control(
        &self,
        snapshot: &ComputeControlRecord,
        code: &str,
        message: &str,
        expected_unheld_observed_ms: i64,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let code = code.to_owned();
        let message = message.to_owned();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                compute_recovery::expire(
                    tx,
                    backend,
                    &snapshot,
                    &code,
                    &message,
                    expected_unheld_observed_ms,
                )
                .await
            })
        })
        .await
    }

    async fn mark_compute_control_unheld(
        &self,
        snapshot: &ComputeControlRecord,
        observed_ms: i64,
    ) -> Result<i64, UserAppStoreError> {
        let snapshot = snapshot.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                compute_recovery::mark_unheld(tx, backend, &snapshot, observed_ms).await
            })
        })
        .await
    }

    async fn clear_compute_control_unheld(
        &self,
        snapshot: &ComputeControlRecord,
    ) -> Result<(), UserAppStoreError> {
        let snapshot = snapshot.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move { compute_recovery::clear_unheld(tx, backend, &snapshot).await })
        })
        .await
    }

    async fn finalize_confirmed_compute(
        &self,
        snapshot: &ComputeControlRecord,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        self.run(false, move |tx, backend| {
            Box::pin(
                async move { compute_execution::finalize_confirmed(tx, backend, &snapshot).await },
            )
        })
        .await
    }

    async fn finalize_observed_compute_stop(
        &self,
        snapshot: &ComputeControlRecord,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                compute_execution::finalize_observed_stop(tx, backend, &snapshot).await
            })
        })
        .await
    }

    async fn finalize_observed_compute_restart(
        &self,
        snapshot: &ComputeControlRecord,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                compute_execution::finalize_observed_restart(tx, backend, &snapshot).await
            })
        })
        .await
    }

    async fn finalize_observed_builder_creation(
        &self,
        snapshot: &ComputeControlRecord,
        observed: &BuilderControlTarget,
        volumes: &[AppResourceIdentity],
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let observed = observed.clone();
        let volumes = volumes.to_vec();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                compute_execution::finalize_observed_creation(
                    tx, backend, &snapshot, &observed, &volumes,
                )
                .await
            })
        })
        .await
    }

    async fn resume_compute_restart_start(
        &self,
        snapshot: &ComputeControlRecord,
        target: &UserAppMutationTarget,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let target = target.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                compute_execution::resume_stopped_restart(tx, backend, &snapshot, &target).await
            })
        })
        .await
    }

    async fn confirm_builder_restart_stopped(
        &self,
        snapshot: &ComputeControlRecord,
        observation: &BuilderRestartStopObservation,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let observation = observation.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                compute_execution::confirm_builder_restart_stopped(
                    tx,
                    backend,
                    &snapshot,
                    &observation,
                )
                .await
            })
        })
        .await
    }

    async fn confirm_kubernetes_restart_stopped(
        &self,
        snapshot: &ComputeControlRecord,
        evidence: KubernetesRestartStopEvidence,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                compute_execution::confirm_kubernetes_restart_stopped(
                    tx, backend, &snapshot, evidence,
                )
                .await
            })
        })
        .await
    }

    async fn fail_unrebuildable_builder_restart(
        &self,
        snapshot: &ComputeControlRecord,
        observation: &BuilderRestartStopObservation,
        unavailable: Option<&BuilderRestartArchiveUnavailable>,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let observation = observation.clone();
        let unavailable = unavailable.cloned();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                compute_execution::fail_unrebuildable_builder_restart(
                    tx,
                    backend,
                    &snapshot,
                    &observation,
                    unavailable.as_ref(),
                )
                .await
            })
        })
        .await
    }

    async fn resume_builder_restart_start(
        &self,
        snapshot: &ComputeControlRecord,
        target: &BuilderControlTarget,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        resume_builder_restart_start_with(self, snapshot, target, None).await
    }

    async fn resume_builder_restart_start_with_volumes(
        &self,
        snapshot: &ComputeControlRecord,
        target: &BuilderControlTarget,
        volumes: &serde_json::Value,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        resume_builder_restart_start_with(self, snapshot, target, Some(volumes)).await
    }

    async fn capture_stopped_builder_restart_template(
        &self,
        snapshot: &ComputeControlRecord,
        source: &BuilderControlTarget,
        template: &BuilderRestartTemplate,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let source = source.clone();
        let template = template.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                compute_execution::capture_stopped_builder_template(
                    tx, backend, &snapshot, &source, &template,
                )
                .await
            })
        })
        .await
    }

    async fn claim_compute_control(
        &self,
        identity: &ComputeExecutorIdentity,
        expected_revision: i64,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let identity = identity.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move { compute::claim(tx, backend, &identity, expected_revision).await })
        })
        .await
    }
    async fn check_compute_executor(
        &self,
        identity: &ComputeExecutorIdentity,
    ) -> Result<(), UserAppStoreError> {
        let identity = identity.clone();
        self.run(true, move |tx, _| {
            Box::pin(async move { compute::check(tx, &identity).await })
        })
        .await
    }
    async fn bind_compute_lease(
        &self,
        identity: &ComputeExecutorIdentity,
        receipt: &UserAppOperationLeaseReceipt,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let identity = identity.clone();
        let receipt = receipt.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move { compute_execution::bind(tx, backend, &identity, &receipt).await })
        })
        .await
    }
    async fn advance_compute_control(
        &self,
        progress: &ComputeControlProgress,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let progress = progress.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move { compute_execution::advance(tx, backend, &progress).await })
        })
        .await
    }
    async fn forget_compute_lease(
        &self,
        identity: &ComputeExecutorIdentity,
        receipt: &UserAppOperationLeaseReceipt,
    ) -> Result<(), UserAppStoreError> {
        let identity = identity.clone();
        let receipt = receipt.clone();
        self.run(false, move |tx, backend| {
            Box::pin(
                async move { compute_execution::forget(tx, backend, &identity, &receipt).await },
            )
        })
        .await
    }
    async fn acknowledge_compute_drain(
        &self,
        acknowledgement: &ComputeControlDrainAcknowledgement,
    ) -> Result<ComputeControlRecord, UserAppStoreError> {
        let acknowledgement = acknowledgement.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                compute_execution::acknowledge_drain(tx, backend, &acknowledgement).await
            })
        })
        .await
    }
    async fn mark_restart_archive_cleaned(
        &self,
        snapshot: &ComputeControlRecord,
    ) -> Result<(), UserAppStoreError> {
        let snapshot = snapshot.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                compute_execution::mark_archive_cleaned(tx, backend, &snapshot).await
            })
        })
        .await
    }
    async fn scan_compute_controls(
        &self,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<ComputeControlRecord>, UserAppStoreError> {
        let after = after.map(str::to_owned);
        self.run(true, move |tx, backend| {
            Box::pin(
                async move { compute_execution::scan(tx, backend, after.as_deref(), limit).await },
            )
        })
        .await
    }
    async fn check_business_execution(
        &self,
        context: &UserAppExecutionContext,
    ) -> Result<(), UserAppStoreError> {
        let context = context.clone();
        self.run(true, move |tx, _| {
            Box::pin(async move { compute::check_business_execution(tx, &context).await })
        })
        .await
    }
    async fn get_resource_binding(
        &self,
        service_type: &ServiceType,
        physical_uid: &str,
    ) -> Result<Option<UserAppResourceBinding>, UserAppStoreError> {
        let service_type = *service_type;
        let physical_uid = physical_uid.to_owned();
        self.run(true, move |tx, backend| {
            Box::pin(async move {
                ops::get_resource_binding(tx, backend, &service_type, &physical_uid).await
            })
        })
        .await
    }
    async fn commit_resource_binding(
        &self,
        binding: &UserAppResourceBinding,
        progress: &UserAppOperationProgress,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let binding = binding.clone();
        let progress = progress.clone();
        self.run(false, move |tx, backend| {
            Box::pin(
                async move { ops::commit_resource_binding(tx, backend, &binding, &progress).await },
            )
        })
        .await
    }
    async fn list_control_snapshots(
        &self,
        after_app_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<UserAppControlSnapshot>, UserAppStoreError> {
        let after_app_id = after_app_id.map(str::to_owned);
        self.run(true, move |tx, backend| {
            Box::pin(async move {
                ops::list_control_snapshots(tx, backend, after_app_id.as_deref(), limit).await
            })
        })
        .await
    }
    async fn list_wake_fence_snapshots(
        &self,
        after_app_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<UserAppWakeFenceSnapshot>, UserAppStoreError> {
        let after_app_id = after_app_id.map(str::to_owned);
        self.run(true, move |tx, backend| {
            Box::pin(async move {
                ops::list_wake_fence_snapshots(tx, backend, after_app_id.as_deref(), limit).await
            })
        })
        .await
    }
    async fn ensure_identity(
        &self,
        app_id: &str,
    ) -> Result<UserAppLifecycleRecord, UserAppStoreError> {
        let app_id = app_id.to_owned();
        self.run(false, move |tx, backend| {
            Box::pin(async move { ops::ensure_identity(tx, backend, &app_id).await })
        })
        .await
    }
    async fn get_application(
        &self,
        app_id: &str,
    ) -> Result<Option<UserAppLifecycleRecord>, UserAppStoreError> {
        let app_id = app_id.to_owned();
        self.run(true, move |tx, backend| {
            Box::pin(async move { ops::get_application(tx, backend, &app_id).await })
        })
        .await
    }
    async fn list_applications(
        &self,
        after_app_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<UserAppLifecycleRecord>, UserAppStoreError> {
        let after_app_id = after_app_id.map(str::to_owned);
        self.run(true, move |tx, backend| {
            Box::pin(async move {
                ops::list_applications(tx, backend, after_app_id.as_deref(), limit).await
            })
        })
        .await
    }
    async fn patch_metadata(
        &self,
        patch: &UserAppMetadataPatch,
    ) -> Result<UserAppLifecycleRecord, UserAppStoreError> {
        let patch = patch.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move { ops::patch_metadata(tx, backend, &patch).await })
        })
        .await
    }
    async fn admit(
        &self,
        request: &UserAppAdmission,
    ) -> Result<UserAppAdmissionOutcome, UserAppStoreError> {
        let request = request.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move { ops::admit(tx, backend, &request).await })
        })
        .await
    }
    async fn admit_with_input(
        &self,
        request: &UserAppAdmission,
        input: Option<&UserAppExecutionInput>,
    ) -> Result<UserAppAdmissionOutcome, UserAppStoreError> {
        let request = request.clone();
        let input = input.cloned();
        #[cfg(test)]
        let admission_gate = self.admission_gate.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                let outcome = ops::admit_with_input(tx, backend, &request, input.as_ref()).await?;
                #[cfg(test)]
                if let Some(gate) = admission_gate {
                    gate.pause_before_commit().await;
                }
                Ok(outcome)
            })
        })
        .await
    }
    async fn admit_with_configuration(
        &self,
        request: &UserAppAdmission,
        input: &UserAppExecutionInput,
        pg: Option<&StartPgCredential>,
    ) -> Result<UserAppAdmissionOutcome, UserAppStoreError> {
        let request = request.clone();
        let input = input.clone();
        let pg = pg.cloned();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::admit_with_configuration(tx, backend, &request, Some(&input), pg.as_ref())
                    .await
            })
        })
        .await
    }
    async fn read_retained_runtime_input(
        &self,
        app_id: &str,
        lifecycle_id: &str,
    ) -> Result<Option<UserAppExecutionInput>, UserAppStoreError> {
        let app_id = app_id.to_owned();
        let lifecycle_id = lifecycle_id.to_owned();
        self.run(true, move |tx, backend| {
            Box::pin(async move { retained_input::read(tx, backend, &app_id, &lifecycle_id).await })
        })
        .await
    }

    async fn read_execution_input(
        &self,
        context: &UserAppExecutionContext,
    ) -> Result<UserAppExecutionInput, UserAppStoreError> {
        let context = context.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move { ops::read_execution_input(tx, backend, &context).await })
        })
        .await
    }
    async fn read_recovery_execution_input(
        &self,
        snapshot: &UserAppOperationRecord,
    ) -> Result<UserAppExecutionInput, UserAppStoreError> {
        let snapshot = snapshot.clone();
        self.run(false, move |tx, backend| {
            Box::pin(
                async move { ops::read_recovery_execution_input(tx, backend, &snapshot).await },
            )
        })
        .await
    }
    async fn bind_operation_deadline(
        &self,
        app_id: &str,
        operation_id: &str,
        lifecycle_id: &str,
        deadline_epoch_ms: i64,
    ) -> Result<i64, UserAppStoreError> {
        let app_id = app_id.to_owned();
        let operation_id = operation_id.to_owned();
        let lifecycle_id = lifecycle_id.to_owned();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::bind_operation_deadline(
                    tx,
                    backend,
                    &app_id,
                    &operation_id,
                    &lifecycle_id,
                    deadline_epoch_ms,
                )
                .await
            })
        })
        .await
    }
    async fn operation_deadline(
        &self,
        app_id: &str,
        operation_id: &str,
    ) -> Result<Option<i64>, UserAppStoreError> {
        let app_id = app_id.to_owned();
        let operation_id = operation_id.to_owned();
        self.run(true, move |tx, backend| {
            Box::pin(
                async move { ops::operation_deadline(tx, backend, &app_id, &operation_id).await },
            )
        })
        .await
    }
    async fn bind_operation_lease(
        &self,
        context: &UserAppExecutionContext,
        receipt: &UserAppOperationLeaseReceipt,
    ) -> Result<(), UserAppStoreError> {
        let context = context.clone();
        let receipt = receipt.clone();
        self.run(false, move |tx, backend| {
            Box::pin(
                async move { ops::bind_operation_lease(tx, backend, &context, &receipt).await },
            )
        })
        .await
    }
    async fn get_operation_lease(
        &self,
        app_id: &str,
        operation_id: &str,
    ) -> Result<Option<UserAppOperationLeaseBinding>, UserAppStoreError> {
        let app_id = app_id.to_owned();
        let operation_id = operation_id.to_owned();
        self.run(true, move |tx, backend| {
            Box::pin(
                async move { ops::get_operation_lease(tx, backend, &app_id, &operation_id).await },
            )
        })
        .await
    }
    async fn terminal_operation_leases(
        &self,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<UserAppOperationLeaseBinding>, UserAppStoreError> {
        let after = after.map(str::to_owned);
        self.run(true, move |tx, backend| {
            Box::pin(async move {
                ops::terminal_operation_leases(tx, backend, after.as_deref(), limit).await
            })
        })
        .await
    }
    async fn scan_terminal_operation_leases(
        &self,
        after: Option<&str>,
        limit: u32,
    ) -> Result<UserAppRecoveryScanPage<UserAppOperationLeaseBinding>, UserAppStoreError> {
        let after = after.map(str::to_owned);
        self.run(true, move |tx, backend| {
            Box::pin(async move {
                ops::scan_terminal_operation_leases(tx, backend, after.as_deref(), limit).await
            })
        })
        .await
    }
    async fn forget_operation_lease(
        &self,
        binding: &UserAppOperationLeaseBinding,
    ) -> Result<(), UserAppStoreError> {
        let binding = binding.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move { ops::forget_operation_lease(tx, backend, &binding).await })
        })
        .await
    }
    async fn reserve_completed_operation(
        &self,
        snapshot: &UserAppOperationRecord,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move { ops::reserve_completed_operation(tx, backend, &snapshot).await })
        })
        .await
    }
    async fn reserve_interrupted_deletion(
        &self,
        snapshot: &UserAppOperationRecord,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move { ops::reserve_interrupted_deletion(tx, backend, &snapshot).await })
        })
        .await
    }
    async fn reserve_interrupted_deletion_resume(
        &self,
        snapshot: &UserAppOperationRecord,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::reserve_interrupted_deletion_resume(tx, backend, &snapshot).await
            })
        })
        .await
    }
    async fn record_deletion_recovery_problem(
        &self,
        snapshot: &UserAppOperationRecord,
        message: &str,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let message = message.to_owned();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::record_deletion_recovery_problem(tx, backend, &snapshot, &message).await
            })
        })
        .await
    }
    async fn finalize_interrupted_deletion(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &serde_json::Value,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let evidence = evidence.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::finalize_interrupted_deletion(tx, backend, &snapshot, &evidence).await
            })
        })
        .await
    }
    async fn requeue_interrupted_deletion(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &serde_json::Value,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let evidence = evidence.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::requeue_interrupted_deletion(tx, backend, &snapshot, &evidence).await
            })
        })
        .await
    }
    async fn requeue_uncaptured_resume_deletion(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &serde_json::Value,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let evidence = evidence.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::requeue_uncaptured_resume_deletion(tx, backend, &snapshot, &evidence).await
            })
        })
        .await
    }
    async fn abandon_interrupted_deletion(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &serde_json::Value,
        reason: &str,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let evidence = evidence.clone();
        let reason = reason.to_owned();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::abandon_interrupted_deletion(tx, backend, &snapshot, &evidence, &reason).await
            })
        })
        .await
    }
    async fn settle_unstarted_deletion(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &serde_json::Value,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let evidence = evidence.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::settle_unstarted_deletion(tx, backend, &snapshot, &evidence).await
            })
        })
        .await
    }
    async fn finalize_password_recovery(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &DatabasePasswordEvidence,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let evidence = evidence.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::finalize_password_recovery(tx, backend, &snapshot, &evidence).await
            })
        })
        .await
    }
    async fn finalize_deploy_pg_recovery(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &ExplicitDeploymentPasswordEvidence,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let evidence = evidence.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::finalize_deploy_pg_recovery(tx, backend, &snapshot, &evidence).await
            })
        })
        .await
    }
    async fn confirm_database_preparation_recovery(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &DatabasePreparationEvidence,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let evidence = evidence.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::confirm_database_preparation_recovery(tx, backend, &snapshot, &evidence).await
            })
        })
        .await
    }
    async fn finalize_builder_creation_rejection(
        &self,
        snapshot: &UserAppOperationRecord,
        rejection: &RuntimeRequestRejection,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let rejection = rejection.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::finalize_builder_creation_rejection(tx, backend, &snapshot, Some(&rejection))
                    .await
            })
        })
        .await
    }
    async fn finalize_observed_wake(
        &self,
        snapshot: &UserAppOperationRecord,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move { ops::finalize_observed_wake(tx, backend, &snapshot).await })
        })
        .await
    }
    async fn finalize_legacy_observed_wake(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &serde_json::Value,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let evidence = evidence.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::finalize_legacy_observed_wake(tx, backend, &snapshot, &evidence).await
            })
        })
        .await
    }
    async fn reserve_interrupted_hot(
        &self,
        snapshot: &UserAppOperationRecord,
        binding: &UserAppOperationLeaseBinding,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let binding = binding.clone();
        self.run(false, move |tx, backend| {
            Box::pin(
                async move { ops::reserve_interrupted_hot(tx, backend, &snapshot, &binding).await },
            )
        })
        .await
    }
    async fn finalize_observed_hot_failure(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &HotDeploymentFailureEvidence,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let evidence = evidence.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::finalize_observed_hot_failure(tx, backend, &snapshot, &evidence).await
            })
        })
        .await
    }
    async fn settle_fenced_operation(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &serde_json::Value,
        release_note: &str,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let evidence = evidence.clone();
        let release_note = release_note.to_string();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::settle_fenced_operation(tx, backend, &snapshot, &evidence, &release_note).await
            })
        })
        .await
    }

    async fn settle_stale_running_builder(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &serde_json::Value,
        release_note: &str,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let evidence = evidence.clone();
        let release_note = release_note.to_string();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::settle_stale_running_builder(tx, backend, &snapshot, &evidence, &release_note)
                    .await
            })
        })
        .await
    }

    async fn settle_orphaned_running_operation(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &serde_json::Value,
        release_note: &str,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let evidence = evidence.clone();
        let release_note = release_note.to_string();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::settle_orphaned_running_operation(
                    tx,
                    backend,
                    &snapshot,
                    &evidence,
                    &release_note,
                )
                .await
            })
        })
        .await
    }

    async fn bind_recovery_operation_lease(
        &self,
        snapshot: &UserAppOperationRecord,
        receipt: &UserAppOperationLeaseReceipt,
    ) -> Result<(), UserAppStoreError> {
        let snapshot = snapshot.clone();
        let receipt = receipt.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::bind_recovery_operation_lease(tx, backend, &snapshot, &receipt).await
            })
        })
        .await
    }

    async fn bind_fenced_operation_lease(
        &self,
        snapshot: &UserAppOperationRecord,
        receipt: &UserAppOperationLeaseReceipt,
    ) -> Result<(), UserAppStoreError> {
        let snapshot = snapshot.clone();
        let receipt = receipt.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::bind_fenced_operation_lease(tx, backend, &snapshot, &receipt).await
            })
        })
        .await
    }

    async fn finalize_observed_hot_success(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &serde_json::Value,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let evidence = evidence.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::finalize_observed_hot_success(tx, backend, &snapshot, &evidence).await
            })
        })
        .await
    }
    async fn finalize_builder_creation_cancellation(
        &self,
        snapshot: &UserAppOperationRecord,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::finalize_builder_creation_rejection(tx, backend, &snapshot, None).await
            })
        })
        .await
    }
    async fn confirm_builder_creation_recovery(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &BuilderCreationEvidence,
        management_ready: bool,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let snapshot = snapshot.clone();
        let evidence = evidence.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::confirm_builder_creation_recovery(
                    tx,
                    backend,
                    &snapshot,
                    &evidence,
                    management_ready,
                )
                .await
            })
        })
        .await
    }
    async fn advance(
        &self,
        progress: &UserAppOperationProgress,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let progress = progress.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move { ops::advance(tx, backend, &progress).await })
        })
        .await
    }
    async fn claim_with_lease(
        &self,
        progress: &UserAppOperationProgress,
        receipt: &UserAppOperationLeaseReceipt,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let progress = progress.clone();
        let receipt = receipt.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move { ops::claim_with_lease(tx, backend, &progress, &receipt).await })
        })
        .await
    }
    async fn get_operation_by_request(
        &self,
        app_id: &str,
        request_id: &str,
    ) -> Result<Option<UserAppOperationRecord>, UserAppStoreError> {
        let app_id = app_id.to_owned();
        let request_id = request_id.to_owned();
        self.run(true, move |tx, backend| {
            Box::pin(async move {
                ops::get_operation_by_request(tx, backend, &app_id, &request_id).await
            })
        })
        .await
    }
    async fn get_operation(
        &self,
        app_id: &str,
        operation_id: &str,
    ) -> Result<Option<UserAppOperationRecord>, UserAppStoreError> {
        let app_id = app_id.to_owned();
        let operation_id = operation_id.to_owned();
        self.run(true, move |tx, backend| {
            Box::pin(async move { ops::get_operation(tx, backend, &app_id, &operation_id).await })
        })
        .await
    }
    async fn get_operation_updated_at(
        &self,
        app_id: &str,
        operation_id: &str,
        expected_revision: i64,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, UserAppStoreError> {
        let app_id = app_id.to_owned();
        let operation_id = operation_id.to_owned();
        self.run(true, move |tx, _| {
            Box::pin(async move {
                let row = crate::db::models::Operation::filter_by_operation_id(&operation_id)
                    .first()
                    .exec(tx)
                    .await
                    .map_err(storage)?;
                row.filter(|row| row.app_id == app_id && row.revision == expected_revision)
                    .map(|row| {
                        chrono::DateTime::from_timestamp_micros(row.updated_at_us).ok_or_else(
                            || {
                                UserAppStoreError::InvalidOperation(
                                    "Invalid operation progress timestamp".into(),
                                )
                            },
                        )
                    })
                    .transpose()
            })
        })
        .await
    }

    async fn unfinished_operations(
        &self,
        after_operation_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<UserAppOperationRecord>, UserAppStoreError> {
        let after_operation_id = after_operation_id.map(str::to_owned);
        self.run(true, move |tx, backend| {
            Box::pin(async move {
                ops::unfinished_operations(tx, backend, after_operation_id.as_deref(), limit).await
            })
        })
        .await
    }
    async fn scan_unfinished_operations(
        &self,
        after: Option<&str>,
        limit: u32,
    ) -> Result<UserAppRecoveryScanPage<UserAppOperationRecord>, UserAppStoreError> {
        let after = after.map(str::to_owned);
        self.run(true, move |tx, backend| {
            Box::pin(async move {
                ops::scan_unfinished_operations(tx, backend, after.as_deref(), limit).await
            })
        })
        .await
    }
    async fn recreate(
        &self,
        app_id: &str,
        expected_lifecycle_id: &str,
        request_id: &str,
    ) -> Result<UserAppLifecycleRecord, UserAppStoreError> {
        let app_id = app_id.to_owned();
        let expected_lifecycle_id = expected_lifecycle_id.to_owned();
        let request_id = request_id.to_owned();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                ops::recreate(tx, backend, &app_id, &expected_lifecycle_id, &request_id).await
            })
        })
        .await
    }
}

impl ToastyUserAppStore {
    pub async fn shutdown(&self) -> Result<(), UserAppStoreError> {
        self.owner.shutdown().await.map_err(storage)
    }

    #[cfg(feature = "userapp-turso")]
    pub async fn open_exclusive(path: &std::path::Path) -> Result<Self, UserAppStoreError> {
        use crate::db::{
            driver::{ConnectionPolicy, PolicyDriver},
            models,
            schema::{self, Component},
        };
        let requested = path.to_path_buf();
        let (path, lock) =
            tokio::task::spawn_blocking(move || super::exclusive_directory::acquire(&requested))
                .await
                .map_err(storage)??;
        if !path.exists()
            && path
                .parent()
                .is_some_and(|dir| dir.join("userapp.sqlite3").exists())
        {
            return Err(UserAppStoreError::InvalidOperation("data directory contains an old development database; use a fresh directory for the Toasty baseline".into()));
        }
        local_format::prepare(&path).map_err(storage)?;
        let owner = DatabaseOwner::open(256, 1, lock, move || async move {
            let driver = PolicyDriver::new(
                toasty_driver_turso::Turso::file(&path),
                ConnectionPolicy::Turso,
            );
            let mut db = toasty::Db::builder()
                .models(models::storage_models())
                .max_pool_size(1)
                .build(driver)
                .await?;
            schema::initialize(&mut db, Backend::Turso, &[Component::Userapp]).await?;
            local_format::mark_ready(&path)?;
            Ok(db)
        })
        .await
        .map_err(storage)?;
        let store = Self::from_owner(owner, Backend::Turso);
        let result = store
            .run(false, |tx, backend| {
                Box::pin(async move { ops::quarantine_local_restart(tx, backend).await })
            })
            .await;
        if let Err(error) = result {
            if let Err(close) = store.shutdown().await {
                return Err(storage(anyhow::anyhow!(
                    "local recovery initialization failed ({error}); shutdown failed ({close})"
                )));
            }
            return Err(error);
        }
        Ok(store)
    }
}

#[cfg(feature = "pg")]
impl ToastyUserAppStore {
    pub async fn connect(
        config: &crate::config::PostgresConfig,
    ) -> Result<Self, UserAppStoreError> {
        let owner = crate::db::postgres::open(config, vec![crate::db::schema::Component::Userapp])
            .await
            .map_err(storage)?;
        Ok(Self::from_owner(owner, Backend::Postgres))
    }
}

#[async_trait::async_trait]
impl UserAppRuntimeConfigurationStore for ToastyUserAppStore {
    async fn save_runtime_configuration(
        &self,
        app_id: &str,
        scope: UserAppOperationScope,
        request: &SaveRuntimeConfigurationRequest,
    ) -> Result<SavedRuntimeConfiguration, UserAppStoreError> {
        let app_id = app_id.to_owned();
        let request = request.clone();
        self.run(false, move |tx, backend| {
            Box::pin(
                async move { configuration::save(tx, backend, &app_id, scope, &request).await },
            )
        })
        .await
    }
    async fn runtime_configuration_status(
        &self,
        app_id: &str,
        lifecycle_id: &str,
        scope: UserAppOperationScope,
    ) -> Result<Option<RuntimeConfigurationStatus>, UserAppStoreError> {
        let app_id = app_id.to_owned();
        let lifecycle_id = lifecycle_id.to_owned();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                configuration::read_status(tx, backend, &app_id, &lifecycle_id, scope).await
            })
        })
        .await
    }
    async fn operation_runtime_configuration(
        &self,
        context: &UserAppExecutionContext,
    ) -> Result<Option<RuntimeConfigurationCapture>, UserAppStoreError> {
        let context = context.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move { configuration::read(tx, backend, &context).await })
        })
        .await
    }
    async fn bind_runtime_configuration_target(
        &self,
        context: &UserAppExecutionContext,
        config_version: i64,
        target: &RuntimeConfigurationTarget,
    ) -> Result<(), UserAppStoreError> {
        let context = context.clone();
        let target = target.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                configuration::bind(tx, backend, &context, config_version, &target).await
            })
        })
        .await
    }
    async fn record_runtime_configuration_result(
        &self,
        context: &UserAppExecutionContext,
        config_version: i64,
        target: &RuntimeConfigurationTarget,
        credentials: CredentialApplicationState,
        business: BusinessStartupState,
    ) -> Result<(), UserAppStoreError> {
        let context = context.clone();
        let target = target.clone();
        self.run(false, move |tx, backend| {
            Box::pin(async move {
                configuration::record(
                    tx,
                    backend,
                    &context,
                    config_version,
                    &target,
                    credentials,
                    business,
                )
                .await
            })
        })
        .await
    }
}

#[cfg(feature = "userapp-turso")]
async fn offline_owner(path: &std::path::Path) -> anyhow::Result<DatabaseOwner> {
    use crate::db::{
        driver::{ConnectionPolicy, PolicyDriver},
        models,
        schema::{self, Component},
    };
    let requested = path.to_path_buf();
    let (path, lock) =
        tokio::task::spawn_blocking(move || super::exclusive_directory::acquire(&requested))
            .await??;
    local_format::require_ready(&path)?;
    DatabaseOwner::open(1, 1, lock, move || async move {
        let mut db = toasty::Db::builder()
            .models(models::storage_models())
            .max_pool_size(1)
            .build(PolicyDriver::new(
                toasty_driver_turso::Turso::file(&path),
                ConnectionPolicy::Turso,
            ))
            .await?;
        schema::verify_existing(&mut db, Backend::Turso, Component::Userapp).await?;
        Ok(db)
    })
    .await
}

/// Offline E2E observation never initializes schemas or quarantines live records.
/// The directory lease is held through owner shutdown, preventing concurrent RCoder access.
#[cfg(feature = "userapp-turso")]
pub async fn offline_snapshot(
    path: &std::path::Path,
) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    use crate::db::models;

    let owner = offline_owner(path).await?;
    let result = owner
        .execute(|mut db| async move {
            let mut tx = db.transaction().await?;
            let mut applications = Vec::new();
            for row in models::Application::all().exec(&mut tx).await? {
                let application = repo::app(&mut tx, &row.app_id).await?.ok_or_else(|| {
                    anyhow::anyhow!("Application disappeared in offline snapshot")
                })?;
                applications.push(serde_json::to_string(&application)?);
            }
            let mut operations = Vec::new();
            for row in models::Operation::all().exec(&mut tx).await? {
                operations.push(serde_json::to_string(&codec::operation(row)?)?);
            }
            tx.commit().await?;
            applications.sort();
            operations.sort();
            Ok((applications, operations))
        })
        .await;
    owner.shutdown().await?;
    result
}

/// Offline-only private operation view. Public HTTP serialization stays unchanged.
#[cfg(feature = "userapp-turso")]
#[derive(serde::Serialize)]
struct OfflineComputeRecord<'a> {
    #[serde(flatten)]
    record: &'a ComputeControlRecord,
    request_id: &'a str,
    request_fingerprint: &'a str,
    lease: &'a Option<UserAppOperationLeaseReceipt>,
}

/// Read one typed compute record while holding the same offline directory lease.
/// Private admission and physical lease fields are exposed only to this observer.
#[cfg(feature = "userapp-turso")]
pub async fn offline_compute_snapshot(
    path: &std::path::Path,
    app_id: &str,
    operation_id: &str,
) -> anyhow::Result<Option<String>> {
    let owner = offline_owner(path).await?;
    let app_id = app_id.to_owned();
    let operation_id = operation_id.to_owned();
    let result = owner
        .execute(move |mut db| async move {
            let mut tx = db.transaction().await?;
            let record = compute::get(&mut tx, &app_id, &operation_id).await?;
            let json = record
                .as_ref()
                .map(|record| {
                    serde_json::to_string(&OfflineComputeRecord {
                        record,
                        request_id: &record.request_id,
                        request_fingerprint: &record.request_fingerprint,
                        lease: &record.lease,
                    })
                })
                .transpose()?;
            tx.commit().await?;
            Ok(json)
        })
        .await;
    owner.shutdown().await?;
    result
}

/// Stopped → Starting 的续做。`volumes` 给出时它成为新的挂载见证；没给出时沿用快照里的
async fn resume_builder_restart_start_with(
    store: &ToastyUserAppStore,
    snapshot: &ComputeControlRecord,
    target: &BuilderControlTarget,
    volumes: Option<&serde_json::Value>,
) -> Result<ComputeControlRecord, UserAppStoreError> {
    let snapshot = snapshot.clone();
    let target = target.clone();
    let volumes = volumes.cloned();
    store
        .run(false, move |tx, backend| {
            Box::pin(async move {
                compute_execution::resume_builder_restart(
                    tx,
                    backend,
                    &snapshot,
                    &target,
                    volumes.as_ref(),
                )
                .await
            })
        })
        .await
}
