//! Pure transitions shared by both SQL backends. No database or runtime I/O.
use shared_types::{
    UserAppActiveOperationRecords, UserAppAdmission, UserAppAdmissionOutcome,
    UserAppLifecycleRecord, UserAppLifecycleState as AppState, UserAppOperationKind,
    UserAppOperationProgress, UserAppOperationRecord, UserAppOperationScope,
    UserAppOperationState as OpState, UserAppStoreError as Error,
};

pub(super) fn identity(app_id: &str) -> Result<UserAppLifecycleRecord, Error> {
    shared_types::validate_identifier(app_id, "app_id").map_err(Error::InvalidOperation)?;
    Ok(UserAppLifecycleRecord {
        runtime_policy: shared_types::UserAppRuntimePolicy::default(),
        app_id: app_id.into(),
        lifecycle_id: uuid::Uuid::new_v4().to_string(),
        lifecycle_epoch: 1,
        metadata_revision: 1,
        state: AppState::Active,
        name: None,
        tenant_id: None,
        space_id: None,
        created_at: chrono::Utc::now(),
        active_operations: Default::default(),
    })
}

pub(super) fn validate_active(app: &UserAppLifecycleRecord) -> Result<(), Error> {
    if app.state != AppState::Active {
        return Err(Error::LifecycleConflict);
    }
    Ok(())
}

/// Whether the operation id currently occupies any scope slot. Used before the
/// operation record itself is loaded, preserving the historic error ordering
/// where an unknown id reports a lifecycle conflict instead of absence.
pub(super) fn operation_owns_any_slot(app: &UserAppLifecycleRecord, operation_id: &str) -> bool {
    [
        UserAppOperationScope::Application,
        UserAppOperationScope::Dev,
        UserAppOperationScope::Prod,
    ]
    .into_iter()
    .any(|scope| {
        app.active_operations
            .slot(scope)
            .is_some_and(|slot| slot.as_str() == operation_id)
    })
}

/// Whether the operation owns exactly its own scope's slot. A record parked in
/// the wrong slot fails this check instead of being trusted.
pub(super) fn slot_matches_operation(
    app: &UserAppLifecycleRecord,
    operation: &UserAppOperationRecord,
) -> bool {
    app.active_operations
        .slot(operation.scope)
        .is_some_and(|slot| slot.as_str() == operation.operation_id.as_str())
}

pub(super) fn admission(
    app: &mut UserAppLifecycleRecord,
    request: &UserAppAdmission,
    duplicate: Option<UserAppOperationRecord>,
    active: &UserAppActiveOperationRecords,
) -> Result<UserAppAdmissionOutcome, Error> {
    if request.runtime_policy_on_success.is_some()
        && !matches!(
            request.kind,
            UserAppOperationKind::Create
                | UserAppOperationKind::Update
                | UserAppOperationKind::StartDeployment
                | UserAppOperationKind::RestartDeployment
        )
    {
        return Err(Error::InvalidOperation(
            "Configuration policy projection requires a create or update operation".into(),
        ));
    }
    if let Some(shared_types::UserAppControlCommand::SetRecyclePolicy { policy }) = &request.command
        && policy.recycle_enabled.is_none()
        && policy.idle_timeout_seconds.is_none()
        && policy.wake_on_traffic.is_none()
    {
        return Err(Error::InvalidOperation(
            "At least one runtime policy field is required".into(),
        ));
    }
    if request
        .command
        .as_ref()
        .is_some_and(|command| command.kind() != request.kind)
    {
        return Err(Error::InvalidOperation(
            "Control command does not match operation kind".into(),
        ));
    }
    shared_types::validate_identifier(&request.operation_id, "operation_id")
        .map_err(|_| Error::InvalidOperation("invalid operation identity".into()))?;
    if let Some(request_id) = &request.request_id {
        validate_request_id(request_id)?;
    }
    if request.operation_id.is_empty()
        || request.request_fingerprint.is_empty()
        || request.request_id.as_deref().is_some_and(str::is_empty)
    {
        return Err(Error::InvalidOperation(
            "operation identity and fingerprint must be nonempty".into(),
        ));
    }
    if request
        .lifecycle_id
        .as_ref()
        .is_some_and(|id| id != &app.lifecycle_id)
        || (app.lifecycle_epoch > 1 && request.lifecycle_id.is_none())
    {
        return Err(Error::LifecycleConflict);
    }
    if let Some(duplicate) = duplicate {
        if duplicate.lifecycle_id != app.lifecycle_id {
            return Err(Error::LifecycleConflict);
        }
        if duplicate.kind != request.kind
            || duplicate.scope != request.kind.scope()
            || duplicate.command != request.command
            || duplicate.runtime_policy_on_success != request.runtime_policy_on_success
            || duplicate.request_fingerprint != request.request_fingerprint
            || duplicate.admitted_metadata != request.metadata
        {
            return Err(Error::InvalidOperation(
                "request identity was reused with different parameters".into(),
            ));
        }
        return Ok(UserAppAdmissionOutcome::Existing(duplicate));
    }
    validate_active(app)?;
    // Scope is derived from the kind here and nowhere else: clients never
    // supply it, so no request parameter can bypass the conflict matrix.
    let scope = request.kind.scope();
    // Same-kind EnsureBuilder idempotent join exists only inside the dev slot,
    // and never for an unresolved outcome (RecoveryRequired keeps fencing).
    if scope == UserAppOperationScope::Dev
        && let Some(joined) = active.dev.as_ref()
        && !joined.state.is_terminal()
        && joined.state != OpState::RecoveryRequired
        && joined.kind == UserAppOperationKind::EnsureBuilder
        && request.kind == joined.kind
        && joined.lifecycle_id == app.lifecycle_id
        && joined.request_fingerprint == request.request_fingerprint
        && joined.command == request.command
        && joined.runtime_policy_on_success == request.runtime_policy_on_success
        && joined.admitted_metadata == request.metadata
    {
        return Ok(UserAppAdmissionOutcome::Existing(joined.clone()));
    }
    // Conflict matrix: dev blocks on dev+application, prod on prod+application,
    // application requires every slot idle. Application-scope blockers surface
    // first so diagnostics name the operation that fences both environments.
    let blocker = [
        UserAppOperationScope::Application,
        UserAppOperationScope::Dev,
        UserAppOperationScope::Prod,
    ]
    .into_iter()
    .filter(|blocker| shared_types::userapp_scope_blocks_request(scope, *blocker))
    .find_map(|blocker| active.slot(blocker).map(|operation| (blocker, operation)));
    if let Some((blocker_scope, operation)) = blocker {
        let mut detail = operation.blocker();
        detail.scope = blocker_scope;
        return Err(Error::OperationInProgress(detail));
    }
    if let Some(patch) = &request.metadata {
        patch_metadata(app, patch)?;
    }
    let operation = UserAppOperationRecord {
        runtime_policy_on_success: request.runtime_policy_on_success.clone(),
        command: request.command.clone(),
        admitted_metadata: request.metadata.clone(),
        operation_id: request.operation_id.clone(),
        app_id: app.app_id.clone(),
        lifecycle_id: app.lifecycle_id.clone(),
        request_id: request.request_id.clone(),
        request_fingerprint: request.request_fingerprint.clone(),
        kind: request.kind,
        scope,
        state: OpState::Pending,
        revision: 1,
        executor_id: None,
        step: "admitted".into(),
        checkpoint: serde_json::Value::Null,
        error_code: None,
        error_message: None,
        created_at: chrono::Utc::now(),
    };
    app.active_operations
        .set(scope, Some(operation.operation_id.clone()));
    if operation.kind.ends_lifecycle() {
        app.state = AppState::Deleting;
    }
    Ok(UserAppAdmissionOutcome::Accepted(operation))
}

pub(super) fn advance(
    app: &mut UserAppLifecycleRecord,
    operation: &mut UserAppOperationRecord,
    progress: &UserAppOperationProgress,
) -> Result<(), Error> {
    if app.lifecycle_id != progress.lifecycle_id || operation.lifecycle_id != progress.lifecycle_id
    {
        return Err(Error::LifecycleConflict);
    }
    // The operation must own its own scope's slot. Other scopes' slots are
    // irrelevant: a concurrent terminal commit elsewhere must not invalidate
    // this progress.
    if app
        .active_operations
        .slot(operation.scope)
        .map(String::as_str)
        != Some(operation.operation_id.as_str())
        || operation.revision != progress.expected_revision
    {
        return Err(Error::VersionConflict);
    }
    shared_types::validate_identifier(&progress.executor_id, "executor_id")
        .map_err(|_| Error::InvalidOperation("invalid executor identity".into()))?;
    let claim = shared_types::authorize_userapp_progress_claim(
        operation.state,
        progress.state,
        operation.executor_id.as_deref() == Some(&progress.executor_id),
    )
    .ok_or_else(|| {
        Error::InvalidOperation("operation requires an exclusive execution claim".into())
    })?;
    if claim == shared_types::UserAppProgressClaim::AcquireExecutor {
        operation.executor_id = Some(progress.executor_id.clone());
    }
    if operation.state.is_terminal()
        || progress.state == OpState::Pending
        || progress.step.is_empty()
    {
        return Err(Error::InvalidOperation(
            "invalid operation state transition".into(),
        ));
    }
    if progress.state == OpState::Failed
        && operation.kind.ends_lifecycle()
        && (operation.step != "claimed" || !operation.checkpoint.is_null())
    {
        return Err(Error::InvalidOperation(
            "incomplete deletion requires recovery, not terminal failure".into(),
        ));
    }
    validate_deletion_progress(app, operation, progress)?;
    validate_storage_destruction_progress(app, operation, progress)?;
    validate_storage_clear_progress(app, operation, progress)?;
    validate_database_password_progress(operation, progress)?;
    validate_database_preparation_progress(operation, progress)?;
    if progress.state.is_terminal() {
        let applied_policy = match &operation.command {
            Some(shared_types::UserAppControlCommand::SetRecyclePolicy { policy }) => {
                Some(policy.clone())
            }
            Some(
                shared_types::UserAppControlCommand::Start { .. }
                | shared_types::UserAppControlCommand::Restart,
            ) => Some(shared_types::UserAppRuntimePolicy {
                wake_on_traffic: Some(true),
                ..Default::default()
            }),
            Some(shared_types::UserAppControlCommand::Stop { .. }) => {
                // 拍板 2026-09-23：手动 stop 与闲置回收统一——stop 完成不再把
                // 持久 wake_on_traffic 翻成 false（停止一律可被流量唤醒）；
                // 该字段仅由 SetRecyclePolicy 显式变更。
                None
            }
            Some(
                shared_types::UserAppControlCommand::DeleteResources { .. }
                | shared_types::UserAppControlCommand::DeleteApplication
                | shared_types::UserAppControlCommand::DestroyStorage { .. }
                | shared_types::UserAppControlCommand::ClearStorage { .. }
                | shared_types::UserAppControlCommand::ResetDatabasePassword { .. }
                | shared_types::UserAppControlCommand::PrepareProdDatabase
                | shared_types::UserAppControlCommand::StopBuilder
                | shared_types::UserAppControlCommand::RestartBuilder,
            ) => None,
            None
            | Some(
                shared_types::UserAppControlCommand::Create { .. }
                | shared_types::UserAppControlCommand::Update { .. }
                | shared_types::UserAppControlCommand::Deploy { .. },
            ) => operation.runtime_policy_on_success.clone(),
        };
        if progress.state == OpState::Succeeded
            && let Some(policy) = applied_policy
        {
            let applied = app.runtime_policy.merge(&policy);
            if applied != app.runtime_policy {
                app.metadata_revision = app
                    .metadata_revision
                    .checked_add(1)
                    .ok_or_else(|| Error::InvalidOperation("metadata revision exhausted".into()))?;
                app.runtime_policy = applied;
            }
        }
        // Terminal commits clear only the operation's own slot; the other
        // environments' in-flight identities stay intact in the same record.
        app.active_operations.set(operation.scope, None);
        if operation.kind.ends_lifecycle() {
            app.state = if progress.state == OpState::Succeeded {
                AppState::Deleted
            } else {
                AppState::Active
            };
        }
    }
    operation.revision = operation
        .revision
        .checked_add(1)
        .ok_or_else(|| Error::InvalidOperation("operation revision exhausted".into()))?;
    operation.state = progress.state;
    operation.step = progress.step.clone();
    operation.checkpoint = progress.checkpoint.clone();
    operation.error_code = progress.error_code.clone();
    operation.error_message = progress.error_message.clone();
    Ok(())
}

pub(super) fn validate_request_id(request_id: &str) -> Result<(), Error> {
    if request_id.trim().is_empty() || request_id.len() > 128 {
        return Err(Error::InvalidOperation(
            "request identity must contain between 1 and 128 bytes".into(),
        ));
    }
    Ok(())
}

pub(super) fn patch_metadata(
    app: &mut UserAppLifecycleRecord,
    patch: &shared_types::UserAppMetadataPatch,
) -> Result<(), Error> {
    validate_active(app)?;
    if app.app_id != patch.app_id || app.lifecycle_id != patch.lifecycle_id {
        return Err(Error::LifecycleConflict);
    }
    if app.metadata_revision != patch.expected_revision {
        return Err(Error::VersionConflict);
    }
    let mut updated = app.clone();
    if let Some(name) = &patch.name {
        updated.name = name.clone();
    }
    if let Some(tenant) = &patch.tenant_id {
        updated.tenant_id = tenant.clone();
    }
    if let Some(space) = &patch.space_id {
        updated.space_id = space.clone();
    }
    if updated != *app {
        updated.metadata_revision = app
            .metadata_revision
            .checked_add(1)
            .ok_or_else(|| Error::InvalidOperation("metadata revision exhausted".into()))?;
        *app = updated;
    }
    Ok(())
}

/// 扫描器收束留痕的 checkpoint 键（`settle_fenced_operation` 记账性审计）。
pub(crate) const FENCE_RELEASED_EVIDENCE_KEY: &str = "fence_released_evidence";

/// 失败/围栏转移的 checkpoint 保持判定：捕获证据逐字段不变，仅允许附加
/// [`FENCE_RELEASED_EVIDENCE_KEY`] 收束留痕（不覆盖任何捕获字段）。settle
/// 以 Failed 收束任意 kind，各 kind 的"必须保持证据"校验统一以本判定放行
/// 该附加键——否则删除/存储/密码族的围栏在 settle 路径上永不可收束。
fn failure_checkpoint_preserved(previous: &serde_json::Value, next: &serde_json::Value) -> bool {
    if previous == next {
        return true;
    }
    let Some(mut map) = next.as_object().cloned() else {
        return false;
    };
    map.remove(FENCE_RELEASED_EVIDENCE_KEY);
    if previous.is_null() && map.is_empty() {
        return true;
    }
    previous == &serde_json::Value::Object(map)
}

/// Terminal exit for a lifecycle deletion whose interrupted execution cannot be
/// resumed automatically. Unlike a pre-capture failure this withdraws the
/// Deleting tombstone deliberately, so callers must first verify that every
/// writer of the deletion is quiescent.
pub(super) fn abandon_deletion(
    app: &mut UserAppLifecycleRecord,
    operation: &mut UserAppOperationRecord,
    reason: &str,
) -> Result<(), Error> {
    if !operation.kind.ends_lifecycle()
        || app.lifecycle_id != operation.lifecycle_id
        || app.state != AppState::Deleting
        || app.active_operations.application.as_deref() != Some(operation.operation_id.as_str())
        || !matches!(
            operation.state,
            OpState::Running | OpState::RecoveryRequired
        )
        || operation.executor_id.is_none()
        || reason.trim().is_empty()
    {
        return Err(Error::VersionConflict);
    }
    app.active_operations
        .set(UserAppOperationScope::Application, None);
    app.state = AppState::Active;
    operation.revision = operation
        .revision
        .checked_add(1)
        .ok_or_else(|| Error::InvalidOperation("operation revision exhausted".into()))?;
    operation.state = OpState::Failed;
    operation.step = "failed".into();
    operation.checkpoint = serde_json::Value::Null;
    operation.error_code = Some(shared_types::ERR_DELETION_RESUME_EXHAUSTED.into());
    operation.error_message = Some(reason.into());
    Ok(())
}

/// SQL callers cannot bypass the coordinator's deletion evidence ordering.
fn validate_deletion_progress(
    _app: &UserAppLifecycleRecord,
    operation: &UserAppOperationRecord,
    progress: &UserAppOperationProgress,
) -> Result<(), Error> {
    use shared_types::{UserAppDeletionCheckpoint as Checkpoint, UserAppDeletionStage as Stage};
    if !matches!(
        operation.kind,
        UserAppOperationKind::DeleteCompute
            | UserAppOperationKind::PurgeResources
            | UserAppOperationKind::DeleteApplication
    ) {
        return Ok(());
    }
    if matches!(progress.state, OpState::Failed | OpState::RecoveryRequired) {
        return if failure_checkpoint_preserved(&operation.checkpoint, &progress.checkpoint) {
            Ok(())
        } else {
            Err(Error::InvalidOperation(
                "Deletion failure must preserve its last recorded evidence".into(),
            ))
        };
    }
    if progress.state == OpState::Running
        && progress.checkpoint.is_null()
        && operation.checkpoint.is_null()
    {
        return Ok(());
    }
    // A resumed lifecycle deletion carries its retry boundary until this
    // executor records a capture that stays inside it.
    if operation.kind == UserAppOperationKind::DeleteApplication
        && let Some(resume) = shared_types::UserAppDeletionResume::parse(&operation.checkpoint)
    {
        if progress.state != OpState::Running {
            return Err(Error::InvalidOperation(
                "A resumed deletion must record its capture before it can end".into(),
            ));
        }
        if progress.checkpoint == operation.checkpoint {
            return Ok(());
        }
        let next: Checkpoint =
            serde_json::from_value(progress.checkpoint.clone()).map_err(|_| {
                Error::InvalidOperation("Resumed deletion requires a complete typed capture".into())
            })?;
        next.validate_operation(operation)
            .map_err(Error::InvalidOperation)?;
        if next.stage != Stage::Captured || next.resume.as_ref() != Some(&resume) {
            return Err(Error::InvalidOperation(
                "Resumed deletion must first record a capture inside its original scope".into(),
            ));
        }
        return Ok(());
    }
    let next: Checkpoint = serde_json::from_value(progress.checkpoint.clone()).map_err(|_| {
        Error::InvalidOperation("Deletion progress requires a complete typed checkpoint".into())
    })?;
    next.validate_operation(operation)
        .map_err(Error::InvalidOperation)?;
    if operation.checkpoint.is_null() {
        if progress.state != OpState::Running || next.stage != Stage::Captured {
            return Err(Error::InvalidOperation(
                "Deletion must first record its captured resources".into(),
            ));
        }
        return Ok(());
    }
    let previous: Checkpoint =
        serde_json::from_value(operation.checkpoint.clone()).map_err(|_| {
            Error::InvalidOperation(
                "Stored deletion evidence requires explicit reconciliation".into(),
            )
        })?;
    let mut same_evidence = next.clone();
    same_evidence.stage = previous.stage;
    if same_evidence != previous {
        return Err(Error::InvalidOperation(
            "Deletion resource evidence cannot change during execution".into(),
        ));
    }
    if progress.state == OpState::Succeeded {
        let required = if operation.kind == UserAppOperationKind::DeleteCompute {
            Stage::ComputeRemoved
        } else {
            Stage::DevelopmentRemoved
        };
        if next.stage != required || previous.stage != required {
            return Err(Error::InvalidOperation(
                "Deletion cannot succeed before its final confirmed stage".into(),
            ));
        }
    } else if progress.state != OpState::Running
        || !matches!(
            (previous.stage, next.stage),
            (Stage::Captured, Stage::ComputeRemoved)
                | (Stage::ComputeRemoved, Stage::ProductionStorageRemoved)
                | (Stage::ProductionStorageRemoved, Stage::DevelopmentRemoved)
        )
    {
        return Err(Error::InvalidOperation(
            "Deletion stages must advance in order".into(),
        ));
    }
    Ok(())
}

fn validate_storage_destruction_progress(
    _app: &UserAppLifecycleRecord,
    operation: &UserAppOperationRecord,
    progress: &UserAppOperationProgress,
) -> Result<(), Error> {
    let production = match operation.kind {
        UserAppOperationKind::DestroyProdStorage => true,
        UserAppOperationKind::DestroyDevStorage => false,
        _ => return Ok(()),
    };
    if matches!(progress.state, OpState::Failed | OpState::RecoveryRequired) {
        return if failure_checkpoint_preserved(&operation.checkpoint, &progress.checkpoint) {
            Ok(())
        } else {
            Err(Error::InvalidOperation(
                "Storage failure must preserve captured identities".into(),
            ))
        };
    }
    if progress.state == OpState::Running
        && progress.checkpoint.is_null()
        && operation.checkpoint.is_null()
    {
        return Ok(());
    }
    let evidence: shared_types::UserAppStorageDestruction =
        serde_json::from_value(progress.checkpoint.clone()).map_err(|_| {
            Error::InvalidOperation("Storage destruction requires typed resource evidence".into())
        })?;
    evidence.validate().map_err(Error::InvalidOperation)?;
    let context = &evidence.context;
    if context.app_id != operation.app_id
        || context.lifecycle_id != operation.lifecycle_id
        || context.operation_id != operation.operation_id
        || Some(context.executor_id.as_str()) != operation.executor_id.as_deref()
        || context.request_fingerprint != operation.request_fingerprint
        || evidence.production.is_some() != production
    {
        return Err(Error::InvalidOperation(
            "Storage evidence does not match operation identity or scope".into(),
        ));
    }
    if operation.checkpoint.is_null() {
        return if progress.state == OpState::Running && progress.step == "storage_captured" {
            Ok(())
        } else {
            Err(Error::InvalidOperation(
                "Storage destruction must capture resources before execution".into(),
            ))
        };
    }
    if progress.checkpoint != operation.checkpoint {
        return Err(Error::InvalidOperation(
            "Storage destruction cannot replace captured resources".into(),
        ));
    }
    let ordered = match (operation.step.as_str(), progress.step.as_str()) {
        ("storage_captured", "production_storage_removed") => production,
        ("storage_captured", shared_types::UserAppStorageDestruction::COMPLETE_STEP) => !production,
        ("production_storage_removed", shared_types::UserAppStorageDestruction::COMPLETE_STEP) => {
            production
        }
        _ => false,
    };
    if (progress.state == OpState::Running && ordered)
        || (progress.state == OpState::Succeeded
            && operation.step == shared_types::UserAppStorageDestruction::COMPLETE_STEP)
    {
        Ok(())
    } else {
        Err(Error::InvalidOperation(
            "Storage destruction must confirm each stage before success".into(),
        ))
    }
}

fn validate_storage_clear_progress(
    app: &UserAppLifecycleRecord,
    operation: &UserAppOperationRecord,
    progress: &UserAppOperationProgress,
) -> Result<(), Error> {
    let production = match operation.kind {
        UserAppOperationKind::ClearProdStorage => true,
        UserAppOperationKind::ClearDevStorage => false,
        _ => return Ok(()),
    };
    if matches!(progress.state, OpState::Failed | OpState::RecoveryRequired) {
        return if failure_checkpoint_preserved(&operation.checkpoint, &progress.checkpoint) {
            Ok(())
        } else {
            Err(Error::InvalidOperation(
                "Storage clear failure must preserve its target evidence".into(),
            ))
        };
    }
    if progress.state == OpState::Running
        && progress.checkpoint.is_null()
        && operation.checkpoint.is_null()
    {
        return Ok(());
    }
    let evidence: shared_types::UserAppStorageClear =
        serde_json::from_value(progress.checkpoint.clone()).map_err(|_| {
            Error::InvalidOperation("Storage clear requires typed target evidence".into())
        })?;
    evidence.validate().map_err(Error::InvalidOperation)?;
    let context = &evidence.context;
    context
        .validate_identity(&operation.app_id)
        .map_err(Error::InvalidOperation)?;
    if context.lifecycle_id != operation.lifecycle_id
        || context.operation_id != operation.operation_id
        || context.request_fingerprint != operation.request_fingerprint
        || Some(context.executor_id.as_str()) != operation.executor_id.as_deref()
    {
        return Err(Error::InvalidOperation(
            "Storage clear evidence does not belong to the operation".into(),
        ));
    }
    let scope_matches = match &evidence.target {
        shared_types::UserAppStorageClearTarget::Production {
            snapshot,
            directories,
        } => {
            production
                && snapshot.app_id == app.app_id
                && directories
                    .iter()
                    .all(|directory| directory.path.is_absolute())
        }
        shared_types::UserAppStorageClearTarget::Development {
            receipt, base_url, ..
        } => !production && receipt.runtime.app_id == app.app_id && !base_url.is_empty(),
    };
    if !scope_matches {
        return Err(Error::InvalidOperation(
            "Storage clear target scope mismatch".into(),
        ));
    }
    if operation.checkpoint.is_null() {
        return if progress.state == OpState::Running && progress.step == "clear_target_captured" {
            Ok(())
        } else {
            Err(Error::InvalidOperation(
                "Storage clear must capture targets before execution".into(),
            ))
        };
    }
    if operation.checkpoint != progress.checkpoint {
        return Err(Error::InvalidOperation(
            "Storage clear cannot change captured targets".into(),
        ));
    }
    if (progress.state == OpState::Running
        && operation.step == "clear_target_captured"
        && progress.step == shared_types::UserAppStorageClear::COMPLETE_STEP)
        || (progress.state == OpState::Succeeded
            && operation.step == shared_types::UserAppStorageClear::COMPLETE_STEP)
    {
        Ok(())
    } else {
        Err(Error::InvalidOperation(
            "Storage clear cannot succeed before confirmed completion".into(),
        ))
    }
}

fn validate_database_password_progress(
    operation: &UserAppOperationRecord,
    progress: &UserAppOperationProgress,
) -> Result<(), Error> {
    use shared_types::{DatabasePasswordEvidence as Evidence, DatabasePasswordStage as Stage};
    if !matches!(
        operation.kind,
        UserAppOperationKind::ResetDevDatabasePassword
            | UserAppOperationKind::ResetProdDatabasePassword
    ) {
        return Ok(());
    }
    let invalid = || {
        Error::InvalidOperation("Database password writes require ordered physical evidence; uncertain writes remain protected".into())
    };
    if operation.checkpoint.is_null() {
        if failure_checkpoint_preserved(&operation.checkpoint, &progress.checkpoint) {
            return if matches!(progress.state, OpState::Failed | OpState::RecoveryRequired)
                || (progress.state == OpState::Running && progress.step == "claimed")
            {
                Ok(())
            } else {
                Err(invalid())
            };
        }
        let evidence: Evidence =
            serde_json::from_value(progress.checkpoint.clone()).map_err(|_| invalid())?;
        evidence
            .validate_operation(operation)
            .map_err(Error::InvalidOperation)?;
        return if progress.state == OpState::Running && evidence.stage == Stage::Captured {
            Ok(())
        } else {
            Err(invalid())
        };
    }
    let before: Evidence =
        serde_json::from_value(operation.checkpoint.clone()).map_err(|_| invalid())?;
    let after: Evidence =
        serde_json::from_value(progress.checkpoint.clone()).map_err(|_| invalid())?;
    before
        .validate_operation(operation)
        .map_err(Error::InvalidOperation)?;
    after
        .validate_operation(operation)
        .map_err(Error::InvalidOperation)?;
    if before.receipt_protocol != after.receipt_protocol
        || before.context != after.context
        || before.username != after.username
        || before.target != after.target
    {
        return Err(invalid());
    }
    if progress.state == OpState::RecoveryRequired && before == after {
        return Ok(());
    }
    if progress.state == OpState::Failed
        && before == after
        && matches!(before.stage, Stage::Captured | Stage::Cancelled)
    {
        return Ok(());
    }
    if progress.state == OpState::Succeeded && before == after && before.stage == Stage::Verified {
        return Ok(());
    }
    if progress.state == OpState::Running
        && (before == after
            || matches!(
                (&before.stage, &after.stage),
                (Stage::Captured, Stage::WriteSubmitted)
                    | (Stage::WriteSubmitted, Stage::Verified | Stage::Cancelled)
            ))
    {
        return Ok(());
    }
    Err(invalid())
}

fn validate_database_preparation_progress(
    operation: &UserAppOperationRecord,
    progress: &UserAppOperationProgress,
) -> Result<(), Error> {
    use shared_types::{
        DatabasePreparationEvidence as Evidence, DatabasePreparationStage as Stage,
    };
    if operation.kind != UserAppOperationKind::PrepareProdDatabase {
        return Ok(());
    }
    let invalid = || {
        Error::InvalidOperation(
            "Database management preparation requires ordered identity-bound evidence".into(),
        )
    };
    if operation.checkpoint.is_null()
        && failure_checkpoint_preserved(&operation.checkpoint, &progress.checkpoint)
    {
        return if matches!(progress.state, OpState::Failed | OpState::RecoveryRequired)
            || (progress.state == OpState::Running && progress.step == "claimed")
        {
            Ok(())
        } else {
            Err(invalid())
        };
    }
    let after: Evidence =
        serde_json::from_value(progress.checkpoint.clone()).map_err(|_| invalid())?;
    after
        .validate_operation(operation)
        .map_err(Error::InvalidOperation)?;
    if operation.checkpoint.is_null() {
        return if progress.state == OpState::Running && after.stage == Stage::Captured {
            Ok(())
        } else {
            Err(invalid())
        };
    }
    let before: Evidence =
        serde_json::from_value(operation.checkpoint.clone()).map_err(|_| invalid())?;
    before
        .validate_operation(operation)
        .map_err(Error::InvalidOperation)?;
    if before.target != after.target || before.deployment_generation != after.deployment_generation
    {
        return Err(invalid());
    }
    if before == after
        && (progress.state == OpState::RecoveryRequired
            || (progress.state == OpState::Failed && before.stage == Stage::Captured)
            || (progress.state == OpState::Succeeded && before.stage == Stage::ManagementReady))
    {
        return Ok(());
    }
    if progress.state == OpState::Running
        && (before == after
            || matches!(
                (before.stage, after.stage),
                (Stage::Captured, Stage::StartSubmitted)
                    | (Stage::StartSubmitted, Stage::ManagementReady)
            ))
    {
        return Ok(());
    }
    Err(invalid())
}
