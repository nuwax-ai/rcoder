//! Retire, resume or close a captured deletion attempt without widening its writes.
use super::*;
use shared_types::UserAppDeletionResume;

/// Load the deletion attempt `snapshot` refers to: its lifecycle, the typed
/// capture and the lease binding of the execution that captured it.
pub(crate) async fn deletion_state(
    tx: &mut dyn Executor,
    backend: Backend,
    snapshot: &UserAppOperationRecord,
) -> Result<
    (
        UserAppLifecycleRecord,
        UserAppOperationRecord,
        UserAppDeletionCheckpoint,
        UserAppOperationLeaseBinding,
    ),
    Error,
> {
    let (app, operation) = current(
        tx,
        backend,
        &snapshot.app_id,
        &snapshot.operation_id,
        &snapshot.lifecycle_id,
    )
    .await?;
    if operation != *snapshot
        || operation.scope != operation.kind.scope()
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
    {
        return Err(Error::VersionConflict);
    }
    let checkpoint: UserAppDeletionCheckpoint =
        serde_json::from_value(operation.checkpoint.clone()).map_err(|_| {
            Error::InvalidOperation(
                "Deletion recovery requires its original captured targets".into(),
            )
        })?;
    checkpoint
        .validate_operation(&operation)
        .map_err(Error::InvalidOperation)?;
    let binding = get_operation_lease(tx, backend, &operation.app_id, &operation.operation_id)
        .await?
        .ok_or_else(|| {
            Error::InvalidOperation("Deletion recovery lease receipt is missing".into())
        })?;
    if binding.context != checkpoint.context || !owns(&binding.context, &operation) {
        return Err(Error::VersionConflict);
    }
    Ok((app, operation, checkpoint, binding))
}

async fn deletion_snapshot(
    tx: &mut dyn Executor,
    backend: Backend,
    snapshot: &UserAppOperationRecord,
) -> Result<UserAppOperationRecord, Error> {
    Ok(deletion_state(tx, backend, snapshot).await?.1)
}

/// Every writer of the captured deletion must be retired before its operation
/// is requeued, finalized or closed; the evidence must describe this exact capture.
pub(crate) fn require_quiescent(
    operation: &UserAppOperationRecord,
    evidence: &serde_json::Value,
    problem: &str,
) -> Result<(), Error> {
    if evidence.get("execution_quiescent") != Some(&serde_json::Value::Bool(true))
        || evidence.get("captured_checkpoint") != Some(&operation.checkpoint)
        || evidence.get("context") != operation.checkpoint.get("context")
    {
        return Err(Error::InvalidOperation(problem.into()));
    }
    Ok(())
}

pub(crate) async fn reserve_interrupted_deletion(
    tx: &mut dyn Executor,
    backend: Backend,
    snapshot: &UserAppOperationRecord,
) -> Result<UserAppOperationRecord, Error> {
    let mut operation = deletion_snapshot(tx, backend, snapshot).await?;
    if operation.state == UserAppOperationState::RecoveryRequired {
        // Already fenced: reinspection must not rewrite the operation row (and
        // its captured evidence) every scan tick.
        return Ok(operation);
    }
    operation.state = UserAppOperationState::RecoveryRequired;
    operation.revision = operation
        .revision
        .checked_add(1)
        .ok_or_else(|| Error::InvalidOperation("Operation revision exhausted".into()))?;
    operation.error_code = Some("ERR_DELETION_INSPECTION".into());
    operation.error_message =
        Some("Inspecting the original captured deletion; resource writes are not replayed".into());
    repo::save_operation(tx, backend, &operation, snapshot).await?;
    Ok(operation)
}

/// Revoke a resumed execution that was interrupted before it re-captured, so its
/// lease receipt can be released and the deletion requeued again. The retry
/// boundary stays in place; no capture or write is inspected or replayed.
pub(crate) async fn reserve_interrupted_deletion_resume(
    tx: &mut dyn Executor,
    backend: Backend,
    snapshot: &UserAppOperationRecord,
) -> Result<UserAppOperationRecord, Error> {
    let (app, mut operation) = current(
        tx,
        backend,
        &snapshot.app_id,
        &snapshot.operation_id,
        &snapshot.lifecycle_id,
    )
    .await?;
    if operation != *snapshot
        || operation.kind != UserAppOperationKind::DeleteApplication
        || operation.scope != operation.kind.scope()
        || operation.state != UserAppOperationState::Running
        || operation.step != "claimed"
        || UserAppDeletionResume::parse(&operation.checkpoint).is_none()
        || app.lifecycle_id != operation.lifecycle_id
        || app.state != UserAppLifecycleState::Deleting
        || app.active_operations.application.as_deref() != Some(operation.operation_id.as_str())
    {
        return Err(Error::VersionConflict);
    }
    operation.state = UserAppOperationState::RecoveryRequired;
    operation.revision = operation
        .revision
        .checked_add(1)
        .ok_or_else(|| Error::InvalidOperation("Operation revision exhausted".into()))?;
    operation.error_code = Some("ERR_DELETION_RESUME".into());
    operation.error_message = Some(
        "Interrupted before re-capturing the deletion scope; its automatic resume is being scheduled".into(),
    );
    repo::save_operation(tx, backend, &operation, snapshot).await?;
    Ok(operation)
}

pub(crate) async fn record_deletion_recovery_problem(
    tx: &mut dyn Executor,
    backend: Backend,
    snapshot: &UserAppOperationRecord,
    message: &str,
) -> Result<UserAppOperationRecord, Error> {
    let mut operation = deletion_snapshot(tx, backend, snapshot).await?;
    if operation.state != UserAppOperationState::RecoveryRequired || message.is_empty() {
        return Err(Error::VersionConflict);
    }
    if operation.error_message.as_deref() == Some(message) {
        return Ok(operation);
    }
    operation.revision = operation
        .revision
        .checked_add(1)
        .ok_or_else(|| Error::InvalidOperation("Operation revision exhausted".into()))?;
    operation.error_code = Some("ERR_DELETION_INSPECTION".into());
    operation.error_message = Some(message.into());
    repo::save_operation(tx, backend, &operation, snapshot).await?;
    Ok(operation)
}

pub(crate) async fn finalize_interrupted_deletion(
    tx: &mut dyn Executor,
    backend: Backend,
    snapshot: &UserAppOperationRecord,
    evidence: &serde_json::Value,
) -> Result<UserAppOperationRecord, Error> {
    let (_, operation, _checkpoint, _binding) = deletion_state(tx, backend, snapshot).await?;
    if operation.state != UserAppOperationState::RecoveryRequired
        || !matches!(
            operation.kind,
            UserAppOperationKind::DeleteCompute | UserAppOperationKind::PurgeResources
        )
    {
        return Err(Error::InvalidOperation(
            "Deletion finalization requires all original write scopes to be retired; lifecycle deletion remains protected".into(),
        ));
    }
    require_quiescent(
        &operation,
        evidence,
        "Deletion finalization requires all original write scopes to be retired; lifecycle deletion remains protected",
    )?;
    settle_fenced_operation(
        tx,
        backend,
        &operation,
        evidence,
        "original deletion execution retired; incomplete deletion was not replayed",
    )
    .await
}

/// The lease observation the coordinator made outside this transaction must
/// still hold under the application lock: exactly the same binding, or none.
pub(crate) async fn require_observed_lease(
    tx: &mut dyn Executor,
    backend: Backend,
    operation: &UserAppOperationRecord,
    evidence: &serde_json::Value,
) -> Result<Option<UserAppOperationLeaseBinding>, Error> {
    let observed: Option<UserAppOperationLeaseBinding> = match evidence.get("lease_binding") {
        Some(serde_json::Value::Null) => None,
        Some(value) => Some(serde_json::from_value(value.clone()).map_err(|_| {
            Error::InvalidOperation("Deletion lease observation is invalid".into())
        })?),
        None => {
            return Err(Error::InvalidOperation(
                "Deletion settlement requires its lease observation".into(),
            ));
        }
    };
    if get_operation_lease(tx, backend, &operation.app_id, &operation.operation_id).await?
        != observed
    {
        return Err(Error::VersionConflict);
    }
    Ok(observed)
}

/// Reset a lifecycle deletion to its admitted shape. `resume` takes the place
/// of its checkpoint until the next executor records a capture inside it; the
/// lease row goes away because the coordinator already released that receipt.
async fn requeue(
    tx: &mut dyn Executor,
    backend: Backend,
    operation: &mut UserAppOperationRecord,
    app: &UserAppLifecycleRecord,
    resume: &UserAppDeletionResume,
    binding: Option<&UserAppOperationLeaseBinding>,
) -> Result<(), Error> {
    if app.lifecycle_id != operation.lifecycle_id
        || app.state != UserAppLifecycleState::Deleting
        || app.active_operations.application.as_deref() != Some(operation.operation_id.as_str())
    {
        return Err(Error::LifecycleConflict);
    }
    resume.validate().map_err(Error::InvalidOperation)?;
    let checkpoint = serde_json::to_value(resume).map_err(storage)?;
    let before = operation.clone();
    operation.state = UserAppOperationState::Pending;
    operation.step = "admitted".into();
    operation.executor_id = None;
    operation.checkpoint = checkpoint;
    operation.error_code = None;
    operation.error_message = None;
    operation.revision = operation
        .revision
        .checked_add(1)
        .ok_or_else(|| Error::InvalidOperation("Operation revision exhausted".into()))?;
    repo::save_operation(tx, backend, operation, &before).await?;
    if let Some(binding) = binding {
        delete_operation_lease_row(tx, backend, binding).await?;
    }
    Ok(())
}

/// Requeue a fenced lifecycle deletion after its writers were verified quiescent.
/// The checkpoint is replaced by the retry boundary, so the next executor can
/// only re-capture what the first execution was authorized to delete.
pub(crate) async fn requeue_interrupted_deletion(
    tx: &mut dyn Executor,
    backend: Backend,
    snapshot: &UserAppOperationRecord,
    evidence: &serde_json::Value,
) -> Result<UserAppOperationRecord, Error> {
    let (app, mut operation, checkpoint, binding) = deletion_state(tx, backend, snapshot).await?;
    if operation.kind != UserAppOperationKind::DeleteApplication
        || operation.state != UserAppOperationState::RecoveryRequired
    {
        return Err(Error::InvalidOperation(
            "Only a fenced lifecycle deletion can be requeued".into(),
        ));
    }
    require_quiescent(
        &operation,
        evidence,
        "Lifecycle deletion requeue requires all original write scopes to be retired",
    )?;
    let resume = UserAppDeletionResume::requeued(&checkpoint).map_err(Error::InvalidOperation)?;
    requeue(tx, backend, &mut operation, &app, &resume, Some(&binding)).await?;
    Ok(operation)
}

/// Requeue a resumed lifecycle deletion whose executor was interrupted before it
/// re-captured. That execution dispatched no write, while an earlier one may
/// have, so its claim is never settled as Failed: the boundary is kept and one
/// more resume is counted.
pub(crate) async fn requeue_uncaptured_resume_deletion(
    tx: &mut dyn Executor,
    backend: Backend,
    snapshot: &UserAppOperationRecord,
    evidence: &serde_json::Value,
) -> Result<UserAppOperationRecord, Error> {
    let (app, mut operation) = current(
        tx,
        backend,
        &snapshot.app_id,
        &snapshot.operation_id,
        &snapshot.lifecycle_id,
    )
    .await?;
    if operation != *snapshot
        || operation.kind != UserAppOperationKind::DeleteApplication
        || operation.scope != operation.kind.scope()
        || !matches!(
            operation.state,
            UserAppOperationState::Running | UserAppOperationState::RecoveryRequired
        )
        || operation.step != "claimed"
    {
        return Err(Error::VersionConflict);
    }
    let resume = UserAppDeletionResume::parse(&operation.checkpoint).ok_or_else(|| {
        Error::InvalidOperation("Resumed lifecycle deletion lost its retry boundary".into())
    })?;
    resume.validate().map_err(Error::InvalidOperation)?;
    let executor_id = operation
        .executor_id
        .clone()
        .ok_or(Error::VersionConflict)?;
    let context: UserAppExecutionContext = evidence
        .get("context")
        .cloned()
        .ok_or_else(|| {
            Error::InvalidOperation(
                "Uncaptured deletion resume requires its claimed context".into(),
            )
        })
        .and_then(|value| {
            serde_json::from_value(value).map_err(|_| {
                Error::InvalidOperation("Uncaptured deletion resume context is invalid".into())
            })
        })?;
    if context.app_id != operation.app_id
        || context.lifecycle_id != operation.lifecycle_id
        || context.operation_id != operation.operation_id
        || context.executor_id != executor_id
        || context.request_fingerprint != operation.request_fingerprint
        || evidence.get("execution_quiescent") != Some(&serde_json::Value::Bool(true))
        || evidence.get("holder_dead") != Some(&serde_json::Value::Bool(true))
        || evidence.get("resume") != Some(&operation.checkpoint)
    {
        return Err(Error::InvalidOperation(
            "Uncaptured deletion resume does not match the claimed execution".into(),
        ));
    }
    let binding = get_operation_lease(tx, backend, &operation.app_id, &operation.operation_id)
        .await?
        .ok_or_else(|| {
            Error::InvalidOperation("Resumed deletion claim has no lease receipt".into())
        })?;
    if !owns(&binding.context, &operation) {
        return Err(Error::VersionConflict);
    }
    let next = resume.requeued_again().map_err(Error::InvalidOperation)?;
    requeue(tx, backend, &mut operation, &app, &next, Some(&binding)).await?;
    Ok(operation)
}
