//! 对账并解除"数据库写入结果未知"的部署围栏。
//!
//! 两种记录：
//! - `schema_sync_result` + `ERR_OPERATION_OUTCOME_UNKNOWN`：库表对齐。重新下载 dev 快照、
//!   导出当前库表并 diff（只读），把观察结果留成证据后收束为失败；绝不重放 apply。
//! - `database_sql_blocked` + `ERR_OPERATION_OUTCOME_UNKNOWN`：包内 SQL。任意 SQL 的效果
//!   无法自动观察，必须由调用方明确确认已人工核对，才收束。
//!
//! 收束沿用 `settle_fenced_operation`：只释放操作位，不授予新的写权限；原错误、checkpoint 和
//! 对账证据都保留。执行者租约消失后才允许收束，与其它对账器一致。

use std::time::Duration;

use serde_json::{Value, json};
use shared_types::PgCommandRunner as _;
use shared_types::{
    ERR_OPERATION_OUTCOME_UNKNOWN, UserAppOperationKind as Kind, UserAppOperationRecord,
    UserAppOperationScope, UserAppOperationState as State,
};

use crate::error::AppOperationError;
use crate::models::{AppResult, SchemaSyncOptions};
use crate::runtime::db::ContainerHttpPgRunner;
use crate::service::AppService;
use crate::utils::map_runtime_error;

use super::super::deploy_schema_sync::SCHEMA_SYNC_RESULT_STEP;

/// 包内 SQL 因"结果未知"或"运行时不支持"让部署失败时写的 step。
pub(in crate::lifecycle) const PACKAGE_SQL_BLOCKED_STEP: &str = "database_sql_blocked";

/// 最近一次 checkpoint 是否记录了"写已发出、结果未知"。
pub(in crate::lifecycle) fn is_unknown_database_write(step: &str, checkpoint: &Value) -> bool {
    let code = if step == SCHEMA_SYNC_RESULT_STEP {
        checkpoint.pointer("/report/error_code")
    } else if step == PACKAGE_SQL_BLOCKED_STEP {
        checkpoint.pointer("/database_sql_blocked/code")
    } else {
        return false;
    };
    code.and_then(Value::as_str) == Some(ERR_OPERATION_OUTCOME_UNKNOWN)
}

/// 是不是本对账器负责的部署围栏。
pub(super) fn is_database_write_fence(operation: &UserAppOperationRecord) -> bool {
    matches!(
        operation.kind,
        Kind::StartDeployment | Kind::RestartDeployment
    ) && operation.state == State::RecoveryRequired
        && is_unknown_database_write(&operation.step, &operation.checkpoint)
}

/// 包内 SQL 的效果无法自动观察：没有明确确认就不收束。库表对齐不需要这个确认。
fn require_sql_acceptance(step: &str, accept_unknown_database_write: bool) -> AppResult<()> {
    if step == PACKAGE_SQL_BLOCKED_STEP && !accept_unknown_database_write {
        return Err(AppOperationError::InvalidState(
            "Package database SQL outcome is unknown. Verify the affected files in the \
             database, then retry the blocking operation with \
             accept_unknown_database_write=true to release the fence. The retry never \
             replays SQL."
                .into(),
        ));
    }
    Ok(())
}

impl AppService {
    /// 对账并解除围栏。返回 `Ok(false)` = 现在还不能收束（记录已变化、租约仍在等），
    /// 调用方保留原来的阻塞错误；`Ok(true)` = 已收束为失败并释放操作位。
    ///
    /// `accept_unknown_database_write` 表示调用方已经人工核对了数据库写入的结果。
    /// 包内 SQL 始终需要它；库表对齐在运行环境不可用、无法自动观察时使用。
    /// 不跳过原执行者租约消失的检查，也不会重放写入。
    pub(in crate::lifecycle) async fn reconcile_unknown_database_write(
        &self,
        snapshot: &UserAppOperationRecord,
        accept_unknown_database_write: bool,
    ) -> AppResult<bool> {
        if !is_database_write_fence(snapshot) {
            return Ok(false);
        }
        require_sql_acceptance(&snapshot.step, accept_unknown_database_write)?;

        let lock = self
            .release_locks
            .entry((snapshot.app_id.clone(), UserAppOperationScope::Prod))
            .or_default()
            .clone();
        let Ok(_local) = lock.try_lock_owned() else {
            return Ok(false);
        };

        let store = &self.metadata.store;
        if store
            .get_operation(&snapshot.app_id, &snapshot.operation_id)
            .await?
            .as_ref()
            != Some(snapshot)
        {
            return Ok(false);
        }
        let Some(identity) = store.get_application(&snapshot.app_id).await? else {
            return Ok(false);
        };
        if identity.state != shared_types::UserAppLifecycleState::Active
            || identity.lifecycle_id != snapshot.lifecycle_id
            || identity.active_operations.prod.as_deref() != Some(snapshot.operation_id.as_str())
        {
            return Ok(false);
        }
        let Some(binding) = store
            .get_operation_lease(&snapshot.app_id, &snapshot.operation_id)
            .await?
        else {
            return Ok(false);
        };
        let context = binding.context.clone();
        if context.app_id != snapshot.app_id
            || context.lifecycle_id != snapshot.lifecycle_id
            || context.operation_id != snapshot.operation_id
            || Some(&context.executor_id) != snapshot.executor_id.as_ref()
            || context.request_fingerprint != snapshot.request_fingerprint
            || *binding.receipt.service_type() != shared_types::ServiceType::Userapp
        {
            return Ok(false);
        }
        if !self
            .runtime
            .app_operation_receipt_holder_dead(&context, &binding.receipt)
            .await
            .map_err(|error| map_runtime_error("Observe database write fence executor", error))?
        {
            return Ok(false);
        }

        let (evidence, release_note) = if snapshot.step == SCHEMA_SYNC_RESULT_STEP {
            if accept_unknown_database_write {
                (
                    json!({
                        "kind": "schema_sync_operator_acknowledged",
                        "accept_unknown_database_write": true,
                        "replayed": false,
                        "original_checkpoint": snapshot.checkpoint,
                    }),
                    "the operator acknowledged the unknown schema apply outcome; no write \
                     was replayed; the next deployment re-plans from the current schema"
                        .to_owned(),
                )
            } else {
                let evidence = tokio::time::timeout(
                    Duration::from_secs(300),
                    self.observe_schema_sync_fence(snapshot),
                )
                .await
                .map_err(|_| {
                    AppOperationError::Diagnostic(shared_types::WakeFailure::new(
                        shared_types::ERR_RUNTIME_TIMEOUT,
                        "schema_sync_reconcile",
                        "read-only schema observation exceeded 300 seconds; the fence is unchanged",
                    ))
                })??;
                let remaining = evidence
                    .get("remaining_changes")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let note = if remaining == 0 {
                    "schema apply outcome verified by read-only re-export: converged; no write \
                     was replayed; remaining deployment steps were not run"
                } else {
                    "schema apply outcome unknown; read-only re-export found remaining changes; \
                     no write was replayed; the next deployment plans from the current schema"
                };
                (evidence, note.to_owned())
            }
        } else {
            (
                json!({
                    "kind": "database_sql_acknowledged",
                    "accept_unknown_database_write": true,
                    "replayed": false,
                    "original_checkpoint": snapshot.checkpoint,
                }),
                "the operator acknowledged the unknown package SQL outcome; no SQL was \
                 replayed"
                    .to_owned(),
            )
        };

        // 观察期间记录可能已被别的执行者收束；settle 的完整快照 CAS 也会再校验一次。
        if store
            .get_operation(&snapshot.app_id, &snapshot.operation_id)
            .await?
            .as_ref()
            != Some(snapshot)
        {
            return Ok(false);
        }
        store
            .settle_fenced_operation(snapshot, &evidence, &release_note)
            .await?;
        self.runtime
            .release_app_operation_receipt(&context, &binding.receipt)
            .await
            .map_err(|error| map_runtime_error("Release reconciled database write lease", error))?;
        store.forget_operation_lease(&binding).await?;
        Ok(true)
    }

    /// 库表对齐的只读对账：重新下载 dev 快照，导出当前库表并 diff。
    /// 不授权变更、不执行计划，只把剩余差异和计划指纹留成证据。
    async fn observe_schema_sync_fence(
        &self,
        snapshot: &UserAppOperationRecord,
    ) -> AppResult<Value> {
        let reconcile = snapshot
            .checkpoint
            .get("reconcile")
            .cloned()
            .unwrap_or(Value::Null);
        let url = reconcile
            .get("dev_schema_sql_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .ok_or_else(|| {
                AppOperationError::InvalidState(
                    "Fenced schema sync has no dev snapshot URL in its reconciliation evidence"
                        .into(),
                )
            })?;
        let options: SchemaSyncOptions = serde_json::from_value(
            reconcile
                .get("schema_sync")
                .cloned()
                .unwrap_or_else(|| json!({})),
        )
        .map_err(|error| {
            AppOperationError::InvalidState(format!(
                "Fenced schema sync reconciliation options are invalid: {error}"
            ))
        })?;
        let config = self.config.schema_sync.clone();
        let runner = ContainerHttpPgRunner::resolve_running(
            self,
            &snapshot.app_id,
            Duration::from_secs(1800),
        )
        .await?;
        let downloaded = runner
            .run_pg(&shared_types::PgCommand::DownloadSnapshot {
                url: url.to_owned(),
                max_bytes: config.max_snapshot_bytes,
                timeout_secs: usize::try_from(config.download_timeout_secs).unwrap_or(usize::MAX),
            })
            .await
            .map_err(|error| {
                AppOperationError::Diagnostic(shared_types::WakeFailure::new(
                    error.code,
                    "schema_sync_reconcile",
                    error.detail,
                ))
            })?;
        if downloaded.exit_code != 0 {
            return Err(AppOperationError::Diagnostic(
                shared_types::WakeFailure::new(
                    shared_types::ERR_PG_SCHEMA_DOWNLOAD_FAILED,
                    "schema_sync_reconcile",
                    format!(
                        "read-only schema observation could not download the dev snapshot: {}",
                        downloaded.stderr.trim()
                    ),
                ),
            ));
        }
        let prepared = pg_schema_diff::sync::prepare_sync(
            &runner,
            options.database.as_deref(),
            &downloaded.stdout,
            &options,
            config.max_snapshot_bytes,
        )
        .await
        .map_err(|(stage, error)| {
            AppOperationError::Diagnostic(shared_types::WakeFailure::new(
                error.code(),
                "schema_sync_reconcile",
                format!("read-only schema observation failed at {stage:?}: {error}"),
            ))
        })?;
        Ok(json!({
            "kind": "schema_sync_reconciled",
            "remaining_changes": prepared.report.changes_total,
            "plan_hash": prepared.report.plan_hash,
            "dev_schema_sql_url": url,
            "replayed": false,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn package_sql_requires_explicit_acceptance() {
        let error = require_sql_acceptance(PACKAGE_SQL_BLOCKED_STEP, false)
            .expect_err("an unknown SQL outcome needs human verification");
        assert!(matches!(error, AppOperationError::InvalidState(_)));
        assert!(
            error
                .to_string()
                .contains("accept_unknown_database_write=true")
        );
        assert!(require_sql_acceptance(PACKAGE_SQL_BLOCKED_STEP, true).is_ok());
    }

    #[test]
    fn schema_sync_never_needs_sql_acceptance() {
        assert!(require_sql_acceptance(SCHEMA_SYNC_RESULT_STEP, false).is_ok());
    }

    #[test]
    fn unknown_outcome_is_detected_in_the_durable_checkpoint_shapes() {
        let schema = json!({"report": {"error_code": ERR_OPERATION_OUTCOME_UNKNOWN}});
        assert!(is_unknown_database_write(SCHEMA_SYNC_RESULT_STEP, &schema));
        let sql = json!({"database_sql_blocked": {"code": ERR_OPERATION_OUTCOME_UNKNOWN}});
        assert!(is_unknown_database_write(PACKAGE_SQL_BLOCKED_STEP, &sql));
        assert!(!is_unknown_database_write("deployment_completed", &schema));
        let unsupported = json!({
            "database_sql_blocked": {"code": shared_types::ERR_PROTOCOL_UNSUPPORTED}
        });
        assert!(!is_unknown_database_write(
            PACKAGE_SQL_BLOCKED_STEP,
            &unsupported
        ));
    }

    #[test]
    fn retry_request_defaults_to_not_accepting_unknown_writes() {
        let request: shared_types::UserAppRetryRequest = serde_json::from_value(json!({
            "lifecycle_id": "life",
            "expected_revision": 1
        }))
        .expect("old retry payloads remain valid");
        assert!(!request.accept_unknown_database_write);
    }
}

#[tokio::test]
async fn package_sql_fence_needs_acceptance_then_settles_without_replaying_sql() {
    use crate::test_support::{MockRuntime, test_service};
    use container_runtime_api::UserAppDeploymentRuntime as _;
    use shared_types::{
        UserAppAdmission, UserAppAdmissionOutcome, UserAppControlCommand, UserAppOperationKind,
        UserAppOperationProgress, UserAppOperationState,
    };
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = &service.metadata.store;
    let payload = serde_json::json!({
        "version": 1,
        "request": crate::models::StartAppRequest::default(),
        "params": null,
        "previous": null,
        "restart": false,
        "restart_image": null
    });
    let input = shared_types::UserAppExecutionInput::new(
        serde_json::to_string(&payload).expect("encode deployment input"),
    );
    let admission = UserAppAdmission {
        app_id: "sqlfence".into(),
        lifecycle_id: None,
        operation_id: "sql-fence-operation".into(),
        request_id: Some("sql-fence-request".into()),
        request_fingerprint: "a".repeat(64),
        kind: UserAppOperationKind::StartDeployment,
        command: Some(UserAppControlCommand::Deploy {
            restart: false,
            input_digest: input.digest(),
            serving_recovery: false,
        }),
        metadata: None,
        runtime_policy_on_success: None,
    };
    let pending = match store
        .admit_with_input(&admission, Some(&input))
        .await
        .expect("admit")
    {
        UserAppAdmissionOutcome::Accepted(operation) => operation,
        UserAppAdmissionOutcome::Existing(_) => panic!("fresh operation expected"),
    };
    let running = store
        .advance(&UserAppOperationProgress {
            app_id: pending.app_id.clone(),
            lifecycle_id: pending.lifecycle_id.clone(),
            operation_id: pending.operation_id.clone(),
            expected_revision: pending.revision,
            executor_id: "original-executor".into(),
            state: UserAppOperationState::Running,
            step: "claimed".into(),
            checkpoint: Value::Null,
            error_code: None,
            error_message: None,
        })
        .await
        .expect("claim");
    let context = shared_types::UserAppExecutionContext {
        app_id: running.app_id.clone(),
        lifecycle_id: running.lifecycle_id.clone(),
        operation_id: running.operation_id.clone(),
        executor_id: running.executor_id.clone().expect("executor"),
        request_fingerprint: running.request_fingerprint.clone(),
    };
    let lease = runtime
        .acquire_app_operation(&running.app_id)
        .await
        .expect("acquire")
        .expect("lease");
    store
        .bind_operation_lease(&context, &lease.receipt().expect("receipt"))
        .await
        .expect("bind lease");
    let checkpoint = json!({
        "database_sql_blocked": {
            "code": ERR_OPERATION_OUTCOME_UNKNOWN,
            "message": "package database SQL outcome is unknown for database/002.sql; \
                        completed before it: database/001.sql; not dispatched: database/003.sql"
        }
    });
    let blocked = store
        .advance(&UserAppOperationProgress {
            app_id: running.app_id.clone(),
            lifecycle_id: running.lifecycle_id.clone(),
            operation_id: running.operation_id.clone(),
            expected_revision: running.revision,
            executor_id: context.executor_id.clone(),
            state: UserAppOperationState::Running,
            step: PACKAGE_SQL_BLOCKED_STEP.into(),
            checkpoint: checkpoint.clone(),
            error_code: None,
            error_message: None,
        })
        .await
        .expect("record blocked SQL");
    let fenced = store
        .advance(&UserAppOperationProgress {
            app_id: blocked.app_id.clone(),
            lifecycle_id: blocked.lifecycle_id.clone(),
            operation_id: blocked.operation_id.clone(),
            expected_revision: blocked.revision,
            executor_id: context.executor_id.clone(),
            state: UserAppOperationState::RecoveryRequired,
            step: PACKAGE_SQL_BLOCKED_STEP.into(),
            checkpoint,
            error_code: Some(ERR_OPERATION_OUTCOME_UNKNOWN.into()),
            error_message: Some("package database SQL outcome is unknown".into()),
        })
        .await
        .expect("fence");
    runtime.lease_held.store(false, Ordering::SeqCst);

    let retry = |accept| shared_types::UserAppRetryRequest {
        lifecycle_id: fenced.lifecycle_id.clone(),
        expected_revision: fenced.revision,
        accept_unknown_database_write: accept,
    };
    let error = service
        .retry_control_operation("sqlfence", &fenced.operation_id, retry(false))
        .await
        .expect_err("SQL outcomes require explicit human acceptance");
    assert!(matches!(error, AppOperationError::InvalidState(_)));
    assert!(
        error
            .to_string()
            .contains("accept_unknown_database_write=true")
    );
    assert_eq!(
        store
            .get_operation("sqlfence", &fenced.operation_id)
            .await
            .expect("query")
            .expect("record")
            .state,
        UserAppOperationState::RecoveryRequired
    );

    let view = service
        .retry_control_operation("sqlfence", &fenced.operation_id, retry(true))
        .await
        .expect("explicit acceptance settles the fence without replaying SQL");
    assert_eq!(view.state, UserAppOperationState::Failed);
    let settled = store
        .get_operation("sqlfence", &fenced.operation_id)
        .await
        .expect("query")
        .expect("record");
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["kind"],
        "database_sql_acknowledged"
    );
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["replayed"],
        false
    );
    assert!(
        store
            .get_operation_lease("sqlfence", &fenced.operation_id)
            .await
            .expect("lease query")
            .is_none()
    );
    let identity = store
        .get_application("sqlfence")
        .await
        .expect("identity query")
        .expect("identity");
    assert!(identity.active_operations.prod.is_none());
}

#[tokio::test]
async fn schema_fence_can_be_acknowledged_when_the_runtime_is_unavailable() {
    use crate::test_support::{MockRuntime, test_service};
    use container_runtime_api::UserAppDeploymentRuntime as _;
    use shared_types::{
        UserAppAdmission, UserAppAdmissionOutcome, UserAppControlCommand, UserAppOperationKind,
        UserAppOperationProgress, UserAppOperationState,
    };
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    crate::test_support::restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = &service.metadata.store;
    let payload = serde_json::json!({
        "version": 1,
        "request": crate::models::StartAppRequest::default(),
        "params": null,
        "previous": null,
        "restart": false,
        "restart_image": null
    });
    let input = shared_types::UserAppExecutionInput::new(
        serde_json::to_string(&payload).expect("encode deployment input"),
    );
    let admission = UserAppAdmission {
        app_id: "schemafence".into(),
        lifecycle_id: None,
        operation_id: "schema-fence-operation".into(),
        request_id: Some("schema-fence-request".into()),
        request_fingerprint: "a".repeat(64),
        kind: UserAppOperationKind::StartDeployment,
        command: Some(UserAppControlCommand::Deploy {
            restart: false,
            input_digest: input.digest(),
            serving_recovery: false,
        }),
        metadata: None,
        runtime_policy_on_success: None,
    };
    let pending = match store
        .admit_with_input(&admission, Some(&input))
        .await
        .expect("admit")
    {
        UserAppAdmissionOutcome::Accepted(operation) => operation,
        UserAppAdmissionOutcome::Existing(_) => panic!("fresh operation expected"),
    };
    let running = store
        .advance(&UserAppOperationProgress {
            app_id: pending.app_id.clone(),
            lifecycle_id: pending.lifecycle_id.clone(),
            operation_id: pending.operation_id.clone(),
            expected_revision: pending.revision,
            executor_id: "original-executor".into(),
            state: UserAppOperationState::Running,
            step: "claimed".into(),
            checkpoint: Value::Null,
            error_code: None,
            error_message: None,
        })
        .await
        .expect("claim");
    let context = shared_types::UserAppExecutionContext {
        app_id: running.app_id.clone(),
        lifecycle_id: running.lifecycle_id.clone(),
        operation_id: running.operation_id.clone(),
        executor_id: running.executor_id.clone().expect("executor"),
        request_fingerprint: running.request_fingerprint.clone(),
    };
    let lease = runtime
        .acquire_app_operation(&running.app_id)
        .await
        .expect("acquire")
        .expect("lease");
    store
        .bind_operation_lease(&context, &lease.receipt().expect("receipt"))
        .await
        .expect("bind lease");
    let checkpoint = json!({
        "report": {"error_code": ERR_OPERATION_OUTCOME_UNKNOWN},
        "reconcile": {
            "dev_schema_sql_url": "https://files.example/dev.sql",
            "schema_sync": {}
        }
    });
    let blocked = store
        .advance(&UserAppOperationProgress {
            app_id: running.app_id.clone(),
            lifecycle_id: running.lifecycle_id.clone(),
            operation_id: running.operation_id.clone(),
            expected_revision: running.revision,
            executor_id: context.executor_id.clone(),
            state: UserAppOperationState::Running,
            step: SCHEMA_SYNC_RESULT_STEP.into(),
            checkpoint: checkpoint.clone(),
            error_code: None,
            error_message: None,
        })
        .await
        .expect("record schema fence");
    let fenced = store
        .advance(&UserAppOperationProgress {
            app_id: blocked.app_id.clone(),
            lifecycle_id: blocked.lifecycle_id.clone(),
            operation_id: blocked.operation_id.clone(),
            expected_revision: blocked.revision,
            executor_id: context.executor_id.clone(),
            state: UserAppOperationState::RecoveryRequired,
            step: SCHEMA_SYNC_RESULT_STEP.into(),
            checkpoint,
            error_code: Some(ERR_OPERATION_OUTCOME_UNKNOWN.into()),
            error_message: Some("schema apply outcome is unknown".into()),
        })
        .await
        .expect("fence");
    runtime.lease_held.store(false, Ordering::SeqCst);

    let retry = |accept| shared_types::UserAppRetryRequest {
        lifecycle_id: fenced.lifecycle_id.clone(),
        expected_revision: fenced.revision,
        accept_unknown_database_write: accept,
    };
    assert!(
        service
            .retry_control_operation("schemafence", &fenced.operation_id, retry(false))
            .await
            .is_err(),
        "automatic observation cannot run without a runtime"
    );
    let view = service
        .retry_control_operation("schemafence", &fenced.operation_id, retry(true))
        .await
        .expect("explicit acceptance releases an unobservable schema fence");
    assert_eq!(view.state, UserAppOperationState::Failed);
    let settled = store
        .get_operation("schemafence", &fenced.operation_id)
        .await
        .expect("query")
        .expect("record");
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["kind"],
        "schema_sync_operator_acknowledged"
    );
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["replayed"],
        false
    );
    let identity = store
        .get_application("schemafence")
        .await
        .expect("identity query")
        .expect("identity");
    assert!(identity.active_operations.prod.is_none());
}
