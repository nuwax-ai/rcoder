//! Retire interrupted deletion writes, never replay an unknown purge.
//! 写者静止后的整删（DeleteApplication）重新排成 Pending，由扫描器以新执行者重新捕获重跑。
use crate::models::{AppOperationError, AppResult};
use crate::service::AppService;
use crate::utils::map_runtime_error;
use shared_types::{
    DeletionInspection, UserAppDeletionCheckpoint, UserAppOperationKind, UserAppOperationRecord,
    UserAppOperationState, UserAppStoreError,
};

impl AppService {
    /// Shared by the scanner and explicit recover. The lease probe only avoids
    /// interrupting a live deletion; loss of authority is not completion evidence.
    /// Every captured resource writer is inspected after the executor's CAS revoke.
    pub async fn reconcile_interrupted_deletion(
        &self,
        snapshot: &UserAppOperationRecord,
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
        if snapshot.checkpoint.is_null() && snapshot.step == "claimed" {
            return self.settle_unstarted_deletion(snapshot).await;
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
        // 非生命周期删除落 Failed 释放槽即可；EndsLifecycle 的 DeleteApplication 不能落
        // Failed（会把 Deleting 墓碑翻回 Active），也不能假装 Succeeded——把操作重新排成
        // Pending，由扫描器的 resume_pending_control 以新执行者按新捕获重跑整删（成功即
        // Succeeded + Deleted），Deleting 生命周期与 Application 槽仍归这条操作所有。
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
            return match self
                .metadata
                .store
                .requeue_interrupted_deletion(&reserved, &evidence)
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
            };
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

    /// 已 claim 但还没写到捕获检查点就中断的删除（Running 或 RecoveryRequired）：还没 authorize 过
    /// 任何资源写。原持有者确认已死（有租约回执：租约过期/被接管；无回执：绑定尚未落盘）后按
    /// Failed 收尾并把槽还回去，与进程内同阶段失败的结算一致（DeleteApplication 的 Deleting
    /// 墓碑随之撤回为 Active）。原租约回执的物理清理留给终态租约扫描器。
    async fn settle_unstarted_deletion(
        &self,
        snapshot: &UserAppOperationRecord,
    ) -> AppResult<bool> {
        let executor_id = snapshot.executor_id.clone().ok_or_else(|| {
            AppOperationError::Conflict("Claimed deletion has no executor identity".into())
        })?;
        let context = shared_types::UserAppExecutionContext {
            app_id: snapshot.app_id.clone(),
            lifecycle_id: snapshot.lifecycle_id.clone(),
            operation_id: snapshot.operation_id.clone(),
            executor_id,
            request_fingerprint: snapshot.request_fingerprint.clone(),
        };
        let holder_dead = match self
            .metadata
            .store
            .get_operation_lease(&snapshot.app_id, &snapshot.operation_id)
            .await?
        {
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
            // 绑定还没落盘就没有可续租的物理回执；若执行者其实还活着，它的下一写（绑定/检查点）
            // 会因操作已不在 Running 而被拒，不会发出任何资源写。
            None => true,
        };
        if !holder_dead {
            return Ok(false);
        }
        let evidence = serde_json::json!({
            "context": context,
            "holder_dead": true,
            "observed_state": snapshot.state,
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
mod tests {
    use super::*;
    use crate::test_support::{MockRuntime, test_service};
    use container_runtime_api::UserAppDeploymentRuntime as _;
    use shared_types::{UserAppAdmission, UserAppAdmissionOutcome};
    use std::sync::{Arc, atomic::Ordering};

    #[tokio::test]
    async fn interrupted_deletion_requires_all_evidence_then_releases_without_replaying_purge() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = Arc::new(MockRuntime::default());
        let service = test_service(directory.path(), runtime.clone()).await;
        let store = &service.metadata.store;
        let admission = UserAppAdmission {
            app_id: "interrupteddelete".into(),
            lifecycle_id: None,
            operation_id: "interrupted-delete-operation".into(),
            request_id: Some("original-request".into()),
            request_fingerprint: "a".repeat(64),
            kind: UserAppOperationKind::DeleteCompute,
            command: Some(shared_types::UserAppControlCommand::DeleteResources {
                purge: false,
                expected_resource_version: None,
            }),
            metadata: None,
            runtime_policy_on_success: None,
        };
        let pending = match store.admit(&admission).await.unwrap() {
            UserAppAdmissionOutcome::Accepted(operation) => operation,
            UserAppAdmissionOutcome::Existing(_) => panic!("new operation expected"),
        };
        let running = store
            .advance(&shared_types::UserAppOperationProgress {
                app_id: pending.app_id.clone(),
                lifecycle_id: pending.lifecycle_id.clone(),
                operation_id: pending.operation_id.clone(),
                expected_revision: pending.revision,
                executor_id: "original-executor".into(),
                state: UserAppOperationState::Running,
                step: "claimed".into(),
                checkpoint: serde_json::Value::Null,
                error_code: None,
                error_message: None,
            })
            .await
            .unwrap();
        let context = shared_types::UserAppExecutionContext {
            app_id: running.app_id.clone(),
            lifecycle_id: running.lifecycle_id.clone(),
            operation_id: running.operation_id.clone(),
            executor_id: running.executor_id.clone().unwrap(),
            request_fingerprint: running.request_fingerprint.clone(),
        };
        let lease = runtime
            .acquire_app_operation(&running.app_id)
            .await
            .unwrap()
            .unwrap();
        store
            .bind_operation_lease(&context, &lease.receipt().unwrap())
            .await
            .unwrap();
        let checkpoint = UserAppDeletionCheckpoint {
            stage: shared_types::UserAppDeletionStage::Captured,
            schema_version: 1,
            kind: running.kind,
            context: context.clone(),
            production: shared_types::AppDeletionSnapshot {
                app_id: running.app_id.clone(),
                operation_id: "captured-runtime-operation".into(),
                resources: vec![],
                directories: None,
            },
            development: None,
        };
        let captured = store
            .advance(&shared_types::UserAppOperationProgress {
                app_id: running.app_id.clone(),
                lifecycle_id: running.lifecycle_id.clone(),
                operation_id: running.operation_id.clone(),
                expected_revision: running.revision,
                executor_id: context.executor_id.clone(),
                state: UserAppOperationState::Running,
                step: "deleting_resources".into(),
                checkpoint: serde_json::to_value(checkpoint).unwrap(),
                error_code: None,
                error_message: None,
            })
            .await
            .unwrap();
        assert!(
            !service
                .reconcile_interrupted_deletion(&captured)
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .get_operation(&captured.app_id, &captured.operation_id)
                .await
                .unwrap(),
            Some(captured.clone()),
            "an active user's deletion must not be interrupted by the scanner"
        );
        assert_eq!(runtime.deletion_inspection_calls.load(Ordering::SeqCst), 0);
        // A dead mutex holder alone does not prove its submitted DELETE ended.
        runtime.lease_held.store(false, Ordering::SeqCst);
        *runtime.deletion_inspection.lock().unwrap() = Some(DeletionInspection::Unknown(
            "DELETE reply lost; resource is terminating".into(),
        ));
        assert!(
            service
                .reconcile_interrupted_deletion(&captured)
                .await
                .unwrap()
        );
        let recovery = store
            .get_operation(&captured.app_id, &captured.operation_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovery.state, UserAppOperationState::RecoveryRequired);
        assert_eq!(recovery.checkpoint, captured.checkpoint);
        assert!(
            recovery
                .error_message
                .as_deref()
                .unwrap()
                .contains("terminating")
        );
        assert!(store.check_business_execution(&context).await.is_err());
        let mut successor = admission.clone();
        successor.kind = UserAppOperationKind::Start;
        successor.command = None;
        successor.operation_id = "successor-start".into();
        successor.request_id = Some("successor-request".into());
        assert!(store.admit(&successor).await.is_err());
        *runtime.deletion_inspection.lock().unwrap() =
            Some(DeletionInspection::ConfirmedQuiescent {
                remaining_resources: vec![],
            });
        assert!(
            service
                .reconcile_interrupted_deletion(&recovery)
                .await
                .unwrap()
        );
        let terminal = store
            .get_operation(&captured.app_id, &captured.operation_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(terminal.state, UserAppOperationState::Failed);
        assert_eq!(terminal.checkpoint["stage"], captured.checkpoint["stage"]);
        assert!(
            store
                .get_operation_lease(&captured.app_id, &captured.operation_id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(store.admit(&successor).await.is_ok());
        assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            runtime.destroy_pvc_calls.load(Ordering::SeqCst),
            0,
            "recovery may retire writes but cannot execute the unknown purge"
        );
        drop(lease);
    }

    #[tokio::test]
    async fn interrupted_full_delete_is_requeued_then_resumed_by_pending_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = Arc::new(MockRuntime::default());
        let service = test_service(directory.path(), runtime.clone()).await;
        let dev = Arc::new(crate::test_support::StubDevCleanup::default());
        service.set_dev_cleanup(dev.clone()).expect("dev cleanup");
        let store = &service.metadata.store;
        let app_id = "interruptedfulldelete";
        let admission = UserAppAdmission {
            app_id: app_id.into(),
            lifecycle_id: None,
            operation_id: "full-delete-operation".into(),
            request_id: Some("original-full-delete-request".into()),
            request_fingerprint: "a".repeat(64),
            kind: UserAppOperationKind::DeleteApplication,
            command: Some(shared_types::UserAppControlCommand::DeleteApplication),
            metadata: None,
            runtime_policy_on_success: None,
        };
        let pending = match store.admit(&admission).await.unwrap() {
            UserAppAdmissionOutcome::Accepted(operation) => operation,
            UserAppAdmissionOutcome::Existing(_) => panic!("new operation expected"),
        };
        let running = store
            .advance(&shared_types::UserAppOperationProgress {
                app_id: pending.app_id.clone(),
                lifecycle_id: pending.lifecycle_id.clone(),
                operation_id: pending.operation_id.clone(),
                expected_revision: pending.revision,
                executor_id: "original-executor".into(),
                state: UserAppOperationState::Running,
                step: "claimed".into(),
                checkpoint: serde_json::Value::Null,
                error_code: None,
                error_message: None,
            })
            .await
            .unwrap();
        let context = shared_types::UserAppExecutionContext {
            app_id: running.app_id.clone(),
            lifecycle_id: running.lifecycle_id.clone(),
            operation_id: running.operation_id.clone(),
            executor_id: running.executor_id.clone().unwrap(),
            request_fingerprint: running.request_fingerprint.clone(),
        };
        let lease = runtime
            .acquire_app_operation(&running.app_id)
            .await
            .unwrap()
            .unwrap();
        store
            .bind_operation_lease(&context, &lease.receipt().unwrap())
            .await
            .unwrap();
        let checkpoint = UserAppDeletionCheckpoint {
            stage: shared_types::UserAppDeletionStage::Captured,
            schema_version: 1,
            kind: running.kind,
            context: context.clone(),
            production: shared_types::AppDeletionSnapshot {
                app_id: app_id.into(),
                operation_id: "captured-runtime-operation".into(),
                resources: vec![],
                directories: None,
            },
            development: Some(crate::test_support::dev_deletion_receipt(app_id)),
        };
        let captured = store
            .advance(&shared_types::UserAppOperationProgress {
                app_id: running.app_id.clone(),
                lifecycle_id: running.lifecycle_id.clone(),
                operation_id: running.operation_id.clone(),
                expected_revision: running.revision,
                executor_id: context.executor_id.clone(),
                state: UserAppOperationState::Running,
                step: "deleting_resources".into(),
                checkpoint: serde_json::to_value(&checkpoint).unwrap(),
                error_code: None,
                error_message: None,
            })
            .await
            .unwrap();
        runtime.deployments.insert(
            app_id.into(),
            container_runtime_api::DeploymentStatus {
                app_id: app_id.into(),
                replicas: 1,
                ready_replicas: 1,
                phase: "Running".into(),
                ..Default::default()
            },
        );
        // 写者未静止（仍有 terminating）时只记录问题、保持 RecoveryRequired，不重新入队。
        *runtime.deletion_inspection.lock().unwrap() =
            Some(DeletionInspection::Unknown("still terminating".into()));
        runtime.lease_held.store(false, Ordering::SeqCst);
        assert!(
            service
                .reconcile_interrupted_deletion(&captured)
                .await
                .unwrap()
        );
        let fenced = store
            .get_operation(app_id, "full-delete-operation")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fenced.state, UserAppOperationState::RecoveryRequired);
        assert!(
            fenced
                .error_message
                .as_deref()
                .unwrap()
                .contains("still terminating")
        );
        // 原执行者已死且只读取证确认生产与开发写者都静止后，整删操作重新排成
        // Pending（清执行者/checkpoint/错误），Deleting 墓碑与 Application 槽不变。
        *runtime.deletion_inspection.lock().unwrap() =
            Some(DeletionInspection::ConfirmedQuiescent {
                remaining_resources: vec![],
            });
        assert!(
            service
                .reconcile_interrupted_deletion(&fenced)
                .await
                .unwrap()
        );
        let requeued = store
            .get_operation(app_id, "full-delete-operation")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(requeued.state, UserAppOperationState::Pending);
        assert_eq!(requeued.step, "admitted");
        assert_eq!(requeued.executor_id, None);
        assert!(requeued.checkpoint.is_null());
        assert_eq!(requeued.error_code, None);
        assert_eq!(requeued.error_message, None);
        assert_eq!(requeued.revision, fenced.revision + 2);
        assert!(
            store
                .get_operation_lease(app_id, "full-delete-operation")
                .await
                .unwrap()
                .is_none()
        );
        let deleting = store.get_application(app_id).await.unwrap().unwrap();
        assert_eq!(
            deleting.state,
            shared_types::UserAppLifecycleState::Deleting
        );
        assert_eq!(
            deleting.active_operations.application.as_deref(),
            Some("full-delete-operation")
        );
        // 扫描器的 Pending 续跑路径（resume_pending_control）用新执行者重跑整删：
        // 重新捕获 → 拆计算 → 清理开发资源 → Succeeded + Deleted。
        assert!(service.resume_pending_control(&requeued).await.unwrap());
        let done = store
            .get_operation(app_id, "full-delete-operation")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.state, UserAppOperationState::Succeeded);
        let deleted = store.get_application(app_id).await.unwrap().unwrap();
        assert_eq!(deleted.state, shared_types::UserAppLifecycleState::Deleted);
        assert!(deleted.active_operations.is_empty());
        assert_eq!(dev.calls.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.delete_calls.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.destroy_pvc_calls.load(Ordering::SeqCst), 1);
        drop(lease);
    }

    #[tokio::test]
    async fn unstarted_delete_before_capture_settles_failed_after_holder_dead() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = Arc::new(MockRuntime::default());
        let service = test_service(directory.path(), runtime.clone()).await;
        let store = &service.metadata.store;
        let app_id = "unstartedfulldelete";
        let admission = UserAppAdmission {
            app_id: app_id.into(),
            lifecycle_id: None,
            operation_id: "unstarted-delete-operation".into(),
            request_id: Some("unstarted-delete-request".into()),
            request_fingerprint: "a".repeat(64),
            kind: UserAppOperationKind::DeleteApplication,
            command: Some(shared_types::UserAppControlCommand::DeleteApplication),
            metadata: None,
            runtime_policy_on_success: None,
        };
        let pending = match store.admit(&admission).await.unwrap() {
            UserAppAdmissionOutcome::Accepted(operation) => operation,
            UserAppAdmissionOutcome::Existing(_) => panic!("new operation expected"),
        };
        let running = store
            .advance(&shared_types::UserAppOperationProgress {
                app_id: pending.app_id.clone(),
                lifecycle_id: pending.lifecycle_id.clone(),
                operation_id: pending.operation_id.clone(),
                expected_revision: pending.revision,
                executor_id: "original-executor".into(),
                state: UserAppOperationState::Running,
                step: "claimed".into(),
                checkpoint: serde_json::Value::Null,
                error_code: None,
                error_message: None,
            })
            .await
            .unwrap();
        let context = shared_types::UserAppExecutionContext {
            app_id: running.app_id.clone(),
            lifecycle_id: running.lifecycle_id.clone(),
            operation_id: running.operation_id.clone(),
            executor_id: running.executor_id.clone().unwrap(),
            request_fingerprint: running.request_fingerprint.clone(),
        };
        let lease = runtime
            .acquire_app_operation(&running.app_id)
            .await
            .unwrap()
            .unwrap();
        store
            .bind_operation_lease(&context, &lease.receipt().unwrap())
            .await
            .unwrap();
        // 持有者还活着：不打断。
        assert!(
            !service
                .reconcile_interrupted_deletion(&running)
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .get_operation(app_id, "unstarted-delete-operation")
                .await
                .unwrap()
                .unwrap()
                .state,
            UserAppOperationState::Running
        );
        // 持有者已死（租约过期）：捕获检查点之前中断 = 没 authorize 过任何写 → 落 Failed 还槽，
        // Deleting 墓碑撤回 Active（与进程内同阶段失败一致）。
        runtime.lease_held.store(false, Ordering::SeqCst);
        assert!(
            service
                .reconcile_interrupted_deletion(&running)
                .await
                .unwrap()
        );
        let settled = store
            .get_operation(app_id, "unstarted-delete-operation")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settled.state, UserAppOperationState::Failed);
        assert_eq!(settled.step, "failed");
        assert!(settled.checkpoint.is_null());
        assert_eq!(
            settled.error_code.as_deref(),
            Some("ERR_DELETION_INSPECTION")
        );
        assert!(
            settled
                .error_message
                .as_deref()
                .unwrap()
                .contains("before its capture checkpoint")
        );
        assert_eq!(settled.revision, running.revision + 1);
        let identity = store.get_application(app_id).await.unwrap().unwrap();
        assert_eq!(identity.state, shared_types::UserAppLifecycleState::Active);
        assert!(identity.active_operations.is_empty());
        drop(lease);
    }

    #[tokio::test]
    async fn unstarted_recovery_required_delete_without_binding_settles() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = Arc::new(MockRuntime::default());
        let service = test_service(directory.path(), runtime.clone()).await;
        let store = &service.metadata.store;
        let app_id = "unstarteddeletecompute";
        let admission = UserAppAdmission {
            app_id: app_id.into(),
            lifecycle_id: None,
            operation_id: "unstarted-compute-delete".into(),
            request_id: Some("unstarted-compute-request".into()),
            request_fingerprint: "a".repeat(64),
            kind: UserAppOperationKind::DeleteCompute,
            command: Some(shared_types::UserAppControlCommand::DeleteResources {
                purge: false,
                expected_resource_version: None,
            }),
            metadata: None,
            runtime_policy_on_success: None,
        };
        let pending = match store.admit(&admission).await.unwrap() {
            UserAppAdmissionOutcome::Accepted(operation) => operation,
            UserAppAdmissionOutcome::Existing(_) => panic!("new operation expected"),
        };
        let running = store
            .advance(&shared_types::UserAppOperationProgress {
                app_id: pending.app_id.clone(),
                lifecycle_id: pending.lifecycle_id.clone(),
                operation_id: pending.operation_id.clone(),
                expected_revision: pending.revision,
                executor_id: "original-executor".into(),
                state: UserAppOperationState::Running,
                step: "claimed".into(),
                checkpoint: serde_json::Value::Null,
                error_code: None,
                error_message: None,
            })
            .await
            .unwrap();
        // 捕获前的未知结果（如捕获调用超时）落 RecoveryRequired，且从没绑定过租约。
        let fenced = store
            .advance(&shared_types::UserAppOperationProgress {
                app_id: running.app_id.clone(),
                lifecycle_id: running.lifecycle_id.clone(),
                operation_id: running.operation_id.clone(),
                expected_revision: running.revision,
                executor_id: "original-executor".into(),
                state: UserAppOperationState::RecoveryRequired,
                step: "claimed".into(),
                checkpoint: serde_json::Value::Null,
                error_code: Some("ERR_OPERATION_OUTCOME_UNKNOWN".into()),
                error_message: Some("capture timed out".into()),
            })
            .await
            .unwrap();
        assert!(
            service
                .reconcile_interrupted_deletion(&fenced)
                .await
                .unwrap()
        );
        let settled = store
            .get_operation(app_id, "unstarted-compute-delete")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settled.state, UserAppOperationState::Failed);
        assert!(
            settled
                .error_message
                .as_deref()
                .unwrap()
                .contains("RecoveryRequired")
        );
        let identity = store.get_application(app_id).await.unwrap().unwrap();
        assert_eq!(identity.state, shared_types::UserAppLifecycleState::Active);
        assert!(identity.active_operations.is_empty());
    }
}
