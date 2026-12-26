//! Retire interrupted deletion writes, never replay an unknown purge.
//! 写者静止后的整删（DeleteApplication）重新排成 Pending：首次授权的物理身份集合留作重试边界，
//! 新执行者只能在边界内重新捕获后重跑。
use crate::models::{AppOperationError, AppResult};
use crate::service::AppService;
use crate::utils::map_runtime_error;
use chrono::{DateTime, Utc};
use shared_types::{
    DeletionInspection, USERAPP_DELETION_RESUME_LIMIT, UserAppDeletionCheckpoint,
    UserAppDeletionResume, UserAppExecutionContext, UserAppOperationKind,
    UserAppOperationLeaseBinding, UserAppOperationRecord, UserAppOperationState, UserAppStoreError,
};

/// Deletions claim and bind their lease in one transaction. A claim without a
/// binding can therefore only predate that rule, with a holder that died before
/// binding; a younger one may still belong to a live request.
const UNBOUND_CLAIM_GRACE: chrono::Duration = chrono::Duration::seconds(60);

impl AppService {
    /// Shared by the scanner and explicit recover. The lease probe only avoids
    /// interrupting a live deletion; loss of authority is not completion evidence.
    /// Every captured resource writer is inspected after the executor's CAS revoke.
    pub async fn reconcile_interrupted_deletion(
        &self,
        snapshot: &UserAppOperationRecord,
    ) -> AppResult<bool> {
        self.reconcile_interrupted_deletion_at(snapshot, Utc::now())
            .await
    }

    async fn reconcile_interrupted_deletion_at(
        &self,
        snapshot: &UserAppOperationRecord,
        now: DateTime<Utc>,
    ) -> AppResult<bool> {
        if !matches!(
            snapshot.kind,
            UserAppOperationKind::DeleteCompute
                | UserAppOperationKind::PurgeResources
                | UserAppOperationKind::DeleteApplication
        ) || !matches!(
            snapshot.state,
            UserAppOperationState::Running | UserAppOperationState::RecoveryRequired
        ) || shared_types::userapp_operation_has_final_evidence(snapshot)
        {
            return Ok(false);
        }
        if snapshot.step == "claimed" {
            if snapshot.checkpoint.is_null() {
                return self.settle_unstarted_deletion(snapshot, now).await;
            }
            if let Some(resume) = UserAppDeletionResume::parse(&snapshot.checkpoint) {
                return self.requeue_uncaptured_resume(snapshot, &resume).await;
            }
        }
        let checkpoint: UserAppDeletionCheckpoint =
            serde_json::from_value(snapshot.checkpoint.clone()).map_err(|error| {
                AppOperationError::Conflict(format!(
                    "Original deletion targets are unavailable: {error}"
                ))
            })?;
        checkpoint
            .validate_operation(snapshot)
            .map_err(AppOperationError::Conflict)?;
        let binding = self
            .metadata
            .store
            .get_operation_lease(&snapshot.app_id, &snapshot.operation_id)
            .await?
            .ok_or_else(|| {
                AppOperationError::Conflict(
                    "Interrupted deletion has no original physical lease receipt".into(),
                )
            })?;
        if binding.context != checkpoint.context {
            return Err(AppOperationError::Conflict(
                "Deletion lease does not belong to the captured executor".into(),
            ));
        }
        if snapshot.state == UserAppOperationState::Running
            && !self
                .runtime
                .app_operation_receipt_holder_dead(&binding.context, &binding.receipt)
                .await
                .map_err(|error| map_runtime_error("Inspect active deletion holder", error))?
        {
            return Ok(false);
        }
        let reserved = match self
            .metadata
            .store
            .reserve_interrupted_deletion(snapshot)
            .await
        {
            Ok(operation) => operation,
            Err(UserAppStoreError::VersionConflict | UserAppStoreError::LifecycleConflict) => {
                return Ok(false);
            }
            Err(error) => return Err(error.into()),
        };
        let inspection = self
            .runtime
            .inspect_app_deletion(
                &binding.context,
                Some(&binding.receipt),
                &checkpoint.production,
            )
            .await;
        let production_remaining = match inspection {
            Ok(DeletionInspection::ConfirmedQuiescent {
                remaining_resources,
            }) => remaining_resources,
            Ok(other) => {
                return self.record_deletion_inspection(&reserved, other).await;
            }
            Err(error) => {
                return self
                    .record_deletion_inspection(
                        &reserved,
                        DeletionInspection::Unknown(format!(
                            "Production deletion observation failed: {error}"
                        )),
                    )
                    .await;
            }
        };
        let mut development_remaining = Vec::new();
        if let Some(receipt) = &checkpoint.development {
            let cleanup = self
                .dev_cleanup
                .read()
                .map_err(|_| {
                    AppOperationError::Backend("Development cleanup registry poisoned".into())
                })?
                .clone();
            let Some(cleanup) = cleanup else {
                return self
                    .record_deletion_inspection(
                        &reserved,
                        DeletionInspection::Unknown(
                            "Captured development deletion inspection is not configured".into(),
                        ),
                    )
                    .await;
            };
            match cleanup.inspect_captured(&binding.context, receipt).await {
                Ok(DeletionInspection::ConfirmedQuiescent {
                    remaining_resources,
                }) => {
                    development_remaining = remaining_resources;
                }
                Ok(other) => return self.record_deletion_inspection(&reserved, other).await,
                Err(error) => {
                    return self
                        .record_deletion_inspection(
                            &reserved,
                            DeletionInspection::Unknown(format!(
                                "Development deletion observation failed: {error}"
                            )),
                        )
                        .await;
                }
            }
        }
        // 写者已全部静止（生产资源与开发清理都确认 quiescent）：原执行者不再持有写权限。
        // 非生命周期删除落 Failed 释放槽；EndsLifecycle 的 DeleteApplication 不能落 Failed
        // 也不能假装 Succeeded——重新排成 Pending，由扫描器的 resume_pending_control 在
        // 首次授权的边界内重跑整删。
        if let Err(error) = self
            .runtime
            .release_app_operation_receipt(&binding.context, &binding.receipt)
            .await
        {
            return self
                .record_deletion_inspection(
                    &reserved,
                    DeletionInspection::Unknown(format!(
                        "Original deletion lease cleanup is unconfirmed: {error}"
                    )),
                )
                .await;
        }
        let evidence = serde_json::json!({
            "execution_quiescent": true,
            "context": binding.context,
            "captured_checkpoint": reserved.checkpoint,
            "production_remaining": production_remaining,
            "development_remaining": development_remaining,
        });
        if snapshot.kind == UserAppOperationKind::DeleteApplication {
            return self.resume_or_close(&reserved, &binding, &evidence).await;
        }
        match self
            .metadata
            .store
            .finalize_interrupted_deletion(&reserved, &evidence)
            .await
        {
            Ok(_) => {
                self.metadata.store.forget_operation_lease(&binding).await?;
                self.invalidate_deploy_cache().await;
                Ok(true)
            }
            Err(UserAppStoreError::VersionConflict | UserAppStoreError::LifecycleConflict) => {
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// 写者静止后的整删：重新排一次，自动重试用完才明确收场。此前的执行可能已经删过资源，
    /// 所以不能按"没开始过"落 Failed（那是 settle_unstarted_deletion 只给首次执行的出口）。
    async fn resume_or_close(
        &self,
        reserved: &UserAppOperationRecord,
        binding: &UserAppOperationLeaseBinding,
        evidence: &serde_json::Value,
    ) -> AppResult<bool> {
        let attempts =
            UserAppDeletionResume::recorded_attempts(&reserved.checkpoint).ok_or_else(|| {
                AppOperationError::Conflict("Interrupted deletion lost its resume count".into())
            })?;
        let result = if UserAppDeletionResume::exhausted(attempts) {
            let reason = format!(
                "Automatic resumes of the application deletion are exhausted ({attempts} of {USERAPP_DELETION_RESUME_LIMIT}); the deletion is incomplete and the application is active again. Delete the application again to remove what remains"
            );
            self.metadata
                .store
                .abandon_interrupted_deletion(reserved, evidence, &reason)
                .await
                .map(|_| true)
        } else {
            self.metadata
                .store
                .requeue_interrupted_deletion(reserved, evidence)
                .await
                .map(|_| false)
        };
        match result {
            Ok(closed) => {
                if closed {
                    self.metadata.store.forget_operation_lease(binding).await?;
                }
                self.invalidate_deploy_cache().await;
                Ok(true)
            }
            Err(UserAppStoreError::VersionConflict | UserAppStoreError::LifecycleConflict) => {
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// 自动重试的执行者在重新捕获之前中断：它自己没发出任何写，但前一次执行可能已经删过
    /// 资源，所以照常再排一次（边界不变、次数加一），重试用完才明确收场。
    async fn requeue_uncaptured_resume(
        &self,
        snapshot: &UserAppOperationRecord,
        resume: &UserAppDeletionResume,
    ) -> AppResult<bool> {
        let executor_id = snapshot.executor_id.clone().ok_or_else(|| {
            AppOperationError::Conflict("Claimed deletion has no executor identity".into())
        })?;
        let context = UserAppExecutionContext {
            app_id: snapshot.app_id.clone(),
            lifecycle_id: snapshot.lifecycle_id.clone(),
            operation_id: snapshot.operation_id.clone(),
            executor_id,
            request_fingerprint: snapshot.request_fingerprint.clone(),
        };
        let binding = self
            .metadata
            .store
            .get_operation_lease(&snapshot.app_id, &snapshot.operation_id)
            .await?
            .ok_or_else(|| {
                AppOperationError::Conflict("Resumed deletion claim has no lease receipt".into())
            })?;
        if binding.context != context {
            return Err(AppOperationError::Conflict(
                "Deletion lease does not belong to the claimed executor".into(),
            ));
        }
        if !self
            .runtime
            .app_operation_receipt_holder_dead(&binding.context, &binding.receipt)
            .await
            .map_err(|error| map_runtime_error("Inspect interrupted resume holder", error))?
        {
            return Ok(false);
        }
        // RecoveryRequired 的记录已由执行者自己写入失败、写权限已撤回，无需再撤权。
        let reserved = if snapshot.state == UserAppOperationState::Running {
            match self
                .metadata
                .store
                .reserve_interrupted_deletion_resume(snapshot)
                .await
            {
                Ok(operation) => operation,
                Err(UserAppStoreError::VersionConflict | UserAppStoreError::LifecycleConflict) => {
                    return Ok(false);
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            snapshot.clone()
        };
        self.runtime
            .release_app_operation_receipt(&binding.context, &binding.receipt)
            .await
            .map_err(|error| map_runtime_error("Release interrupted resume lease", error))?;
        let evidence = serde_json::json!({
            "execution_quiescent": true,
            "context": context,
            "holder_dead": true,
            "resume": reserved.checkpoint,
            "lease_binding": binding,
        });
        let result = if UserAppDeletionResume::exhausted(resume.attempts) {
            let problem = snapshot.error_message.as_deref().map_or_else(
                || "No problem was recorded".to_string(),
                |message| format!("Last recorded problem: {message}"),
            );
            let reason = format!(
                "Automatic resumes of the application deletion are exhausted ({} of {USERAPP_DELETION_RESUME_LIMIT}); the last one was interrupted before re-capturing its resources. {problem}. Delete the application again to remove what remains",
                resume.attempts
            );
            self.metadata
                .store
                .abandon_interrupted_deletion(&reserved, &evidence, &reason)
                .await
                .map(|_| true)
        } else {
            self.metadata
                .store
                .requeue_uncaptured_resume_deletion(&reserved, &evidence)
                .await
                .map(|_| false)
        };
        match result {
            Ok(closed) => {
                if closed {
                    self.metadata.store.forget_operation_lease(&binding).await?;
                }
                self.invalidate_deploy_cache().await;
                Ok(true)
            }
            Err(UserAppStoreError::VersionConflict | UserAppStoreError::LifecycleConflict) => {
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// 已 claim 但还没捕获就中断的**首次**执行（checkpoint 为空）：谁都没发出过资源写，原
    /// 持有者确认已死后按 Failed 收尾并把槽还回去，与进程内同阶段失败的结算一致。有租约
    /// 回执：租约过期/被接管才算死；无回执只可能是升级前绑定前就死掉的旧记录——现在 claim
    /// 与绑定同事务落库，活请求不会处于无绑定状态，但保险起见准入后满一个租约周期才收束。
    async fn settle_unstarted_deletion(
        &self,
        snapshot: &UserAppOperationRecord,
        now: DateTime<Utc>,
    ) -> AppResult<bool> {
        let executor_id = snapshot.executor_id.clone().ok_or_else(|| {
            AppOperationError::Conflict("Claimed deletion has no executor identity".into())
        })?;
        let context = UserAppExecutionContext {
            app_id: snapshot.app_id.clone(),
            lifecycle_id: snapshot.lifecycle_id.clone(),
            operation_id: snapshot.operation_id.clone(),
            executor_id,
            request_fingerprint: snapshot.request_fingerprint.clone(),
        };
        let observed = self
            .metadata
            .store
            .get_operation_lease(&snapshot.app_id, &snapshot.operation_id)
            .await?;
        let holder_dead = match &observed {
            Some(binding) => {
                if binding.context != context {
                    return Err(AppOperationError::Conflict(
                        "Deletion lease does not belong to the claimed executor".into(),
                    ));
                }
                self.runtime
                    .app_operation_receipt_holder_dead(&binding.context, &binding.receipt)
                    .await
                    .map_err(|error| {
                        map_runtime_error("Inspect unstarted deletion holder", error)
                    })?
            }
            None => now.signed_duration_since(snapshot.created_at) >= UNBOUND_CLAIM_GRACE,
        };
        if !holder_dead {
            return Ok(false);
        }
        let evidence = serde_json::json!({
            "context": context,
            "holder_dead": true,
            "observed_state": snapshot.state,
            "lease_binding": observed,
        });
        match self
            .metadata
            .store
            .settle_unstarted_deletion(snapshot, &evidence)
            .await
        {
            Ok(_) => {
                self.invalidate_deploy_cache().await;
                Ok(true)
            }
            Err(UserAppStoreError::VersionConflict | UserAppStoreError::LifecycleConflict) => {
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn record_deletion_inspection(
        &self,
        snapshot: &UserAppOperationRecord,
        inspection: DeletionInspection,
    ) -> AppResult<bool> {
        let message = match inspection {
            DeletionInspection::StillHeld(reason) => {
                format!("Deletion execution still held: {reason}")
            }
            DeletionInspection::ForeignIdentity(reason) => {
                format!("Deletion identity changed: {reason}")
            }
            DeletionInspection::Unknown(reason) => {
                format!("Deletion inspection required: {reason}")
            }
            DeletionInspection::ConfirmedQuiescent { .. } => {
                return Err(AppOperationError::Backend(
                    "Completed inspection is not a recovery problem".into(),
                ));
            }
        };
        match self
            .metadata
            .store
            .record_deletion_recovery_problem(snapshot, &message)
            .await
        {
            Ok(_) => Ok(true),
            Err(UserAppStoreError::VersionConflict | UserAppStoreError::LifecycleConflict) => {
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(test)]
mod resume_tests;
#[cfg(test)]
mod tests;
