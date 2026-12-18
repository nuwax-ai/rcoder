//! Terminal exits of a deletion claim that never needs another writer:
//! closing a lifecycle deletion whose automatic resumes ran out, and settling a
//! first execution that was interrupted before it captured anything.
use super::*;
use shared_types::UserAppDeletionResume;

/// Close a lifecycle deletion that can no longer be resumed automatically, after
/// every writer was verified quiescent. The tombstone is withdrawn deliberately:
/// the owner sees a Failed deletion with `reason` and can issue a new one.
pub(crate) async fn abandon_interrupted_deletion(
    tx: &mut dyn Executor,
    backend: Backend,
    snapshot: &UserAppOperationRecord,
    evidence: &serde_json::Value,
    reason: &str,
) -> Result<UserAppOperationRecord, Error> {
    if evidence.get("execution_quiescent") != Some(&serde_json::Value::Bool(true))
        || reason.trim().is_empty()
    {
        return Err(Error::VersionConflict);
    }
    let (mut app, mut operation, attempts) = if let Some(resume) =
        UserAppDeletionResume::parse(&snapshot.checkpoint)
    {
        // A resumed execution that never re-captured dispatched no write itself;
        // an earlier one may have, which is why it was never settled as unstarted.
        let (app, operation) = current(
            tx,
            backend,
            &snapshot.app_id,
            &snapshot.operation_id,
            &snapshot.lifecycle_id,
        )
        .await?;
        if operation != *snapshot
            || operation.kind != UserAppOperationKind::DeleteApplication
            || operation.step != "claimed"
            || !matches!(
                operation.state,
                UserAppOperationState::Running | UserAppOperationState::RecoveryRequired
            )
            || evidence.get("holder_dead") != Some(&serde_json::Value::Bool(true))
            || evidence.get("resume") != Some(&operation.checkpoint)
        {
            return Err(Error::VersionConflict);
        }
        if require_observed_lease(tx, backend, &operation, evidence)
            .await?
            .is_none()
        {
            return Err(Error::VersionConflict);
        }
        (app, operation, resume.attempts)
    } else {
        let (app, operation, checkpoint, _binding) = deletion_state(tx, backend, snapshot).await?;
        if operation.kind != UserAppOperationKind::DeleteApplication
            || operation.state != UserAppOperationState::RecoveryRequired
        {
            return Err(Error::InvalidOperation(
                "Only a fenced lifecycle deletion can be closed".into(),
            ));
        }
        require_quiescent(
            &operation,
            evidence,
            "Closing a lifecycle deletion requires all original write scopes to be retired",
        )?;
        (
            app,
            operation,
            checkpoint.resume.map_or(0, |resume| resume.attempts),
        )
    };
    if !UserAppDeletionResume::exhausted(attempts) {
        return Err(Error::VersionConflict);
    }
    let before_app = app.clone();
    domain::abandon_deletion(&mut app, &mut operation, reason)?;
    repo::save_operation(tx, backend, &operation, snapshot).await?;
    repo::save_app(
        tx,
        backend,
        &app,
        &before_app.lifecycle_id,
        before_app.metadata_revision,
    )
    .await?;
    repo::save_slots(tx, backend, &app, &before_app).await?;
    models::OperationInput::delete_by_operation_id(tx, &operation.operation_id)
        .await
        .map_err(storage)?;
    Ok(operation)
}

/// Close a claimed deletion (DeleteCompute/PurgeResources/DeleteApplication)
/// that ended after claim and before recording its capture checkpoint: no
/// runtime write was authorized yet, so once the original holder is confirmed
/// dead the claim is settled Failed and its admission slot freed. The lease
/// observation the coordinator probed must still hold inside this transaction.
/// Exact snapshot and holding context are mandatory; never succeeds a deletion.
pub(crate) async fn settle_unstarted_deletion(
    tx: &mut dyn Executor,
    backend: Backend,
    snapshot: &UserAppOperationRecord,
    evidence: &serde_json::Value,
) -> Result<UserAppOperationRecord, Error> {
    let (mut app, mut operation) = current(
        tx,
        backend,
        &snapshot.app_id,
        &snapshot.operation_id,
        &snapshot.lifecycle_id,
    )
    .await?;
    if operation != *snapshot
        || !matches!(
            operation.kind,
            UserAppOperationKind::DeleteCompute
                | UserAppOperationKind::PurgeResources
                | UserAppOperationKind::DeleteApplication
        )
        || !matches!(
            operation.state,
            UserAppOperationState::Running | UserAppOperationState::RecoveryRequired
        )
        || operation.step != "claimed"
        || !operation.checkpoint.is_null()
    {
        return Err(Error::VersionConflict);
    }
    require_observed_lease(tx, backend, &operation, evidence).await?;
    let Some(executor_id) = operation.executor_id.clone() else {
        return Err(Error::InvalidOperation(
            "Unstarted deletion settlement requires a claimed executor".into(),
        ));
    };
    if operation.kind.ends_lifecycle() != (app.state == UserAppLifecycleState::Deleting) {
        return Err(Error::LifecycleConflict);
    }
    let context: UserAppExecutionContext = evidence
        .get("context")
        .cloned()
        .ok_or_else(|| {
            Error::InvalidOperation(
                "Unstarted deletion settlement requires its original context".into(),
            )
        })
        .and_then(|value| {
            serde_json::from_value(value).map_err(|_| {
                Error::InvalidOperation("Unstarted deletion context is invalid".into())
            })
        })?;
    if context.app_id != operation.app_id
        || context.lifecycle_id != operation.lifecycle_id
        || context.operation_id != operation.operation_id
        || context.executor_id != executor_id
        || context.request_fingerprint != operation.request_fingerprint
        || evidence.get("holder_dead") != Some(&serde_json::Value::Bool(true))
    {
        return Err(Error::InvalidOperation(
            "Unstarted deletion settlement does not match the claimed execution".into(),
        ));
    }
    let before_app = app.clone();
    let observed_state = operation.state;
    if operation.state == UserAppOperationState::RecoveryRequired {
        // 内部跳到 Running：状态机的执行者认领从 Running 出发（同 settle_fenced_operation）。
        operation.state = UserAppOperationState::Running;
    }
    let progress = UserAppOperationProgress {
        app_id: operation.app_id.clone(),
        lifecycle_id: operation.lifecycle_id.clone(),
        operation_id: operation.operation_id.clone(),
        expected_revision: operation.revision,
        executor_id,
        state: UserAppOperationState::Failed,
        step: "failed".into(),
        checkpoint: serde_json::Value::Null,
        error_code: Some("ERR_DELETION_INSPECTION".into()),
        error_message: Some(format!(
            "Deletion ended in {observed_state:?} after claim and before its capture checkpoint; no resource writes were dispatched and the claim was settled as failed"
        )),
    };
    domain::advance(&mut app, &mut operation, &progress)?;
    repo::save_operation(tx, backend, &operation, snapshot).await?;
    repo::save_app(
        tx,
        backend,
        &app,
        &before_app.lifecycle_id,
        before_app.metadata_revision,
    )
    .await?;
    repo::save_slots(tx, backend, &app, &before_app).await?;
    models::OperationInput::delete_by_operation_id(tx, &operation.operation_id)
        .await
        .map_err(storage)?;
    Ok(operation)
}
