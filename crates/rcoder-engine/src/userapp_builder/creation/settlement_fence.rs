//! Physical exclusion and native-receipt bookkeeping shared by the two
//! creation-stage settlers: stale `Running` ([`super::stale_running`]) and
//! fenced `RecoveryRequired` ([`super::fence`]).
//!
//! A creation-stage settlement can run while a create write of the original
//! executor is still unconfirmed, so it holds the execution's native mutex from
//! the evidence observation until the terminal CAS has returned:
//! - the mutex exists and still belongs to the original execution: the runtime
//!   retains it (`ComputeHandoff::Acquired`);
//! - no mutex exists: the settler registers one under the original execution's
//!   identity and releases it right after the CAS.
//!
//! Kubernetes only observes an absent mutex (`ComputeHandoff::Vacant`), while
//! Docker's handoff already holds the flock of a missing lock file. Without the
//! registered fence a record whose Lease object is gone could never be settled
//! and every later Restart of that builder stayed in `draining_previous`.

use super::*;

/// Evidence value: the runtime retained the original native mutex.
pub(crate) const RETAINED_ORIGINAL: &str = "retained_original";
/// Evidence value: no native mutex existed, so the settler registered one.
pub(crate) const REGISTERED_ABSENT: &str = "registered_absent";

/// The native mutex a settler registered because the execution's own was
/// absent. Unlike a retained original it belongs to the settler alone: no
/// compute write was ever issued under it, so it is released as soon as the
/// CAS that it guarded has returned.
struct RegisteredFence(Option<Box<dyn shared_types::AppOperationLease>>);

impl container_runtime_api::ComputeHandoffGuard for RegisteredFence {}

impl Drop for RegisteredFence {
    fn drop(&mut self) {
        if let Some(lease) = self.0.take() {
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => {
                    runtime.spawn(async move {
                        if let Err(error) = lease.release().await {
                            tracing::warn!(
                                %error,
                                "Registered creation fence awaits its own lease expiry"
                            );
                        }
                    });
                }
                Err(error) => {
                    tracing::warn!(%error, "Registered creation fence cleanup has no runtime");
                }
            }
        }
    }
}

/// Hold physical exclusion across a creation-stage settlement whose native
/// mutex was observed absent. `Ok(None)` leaves the record untouched for the
/// next scan: the name is occupied again, or the backend cannot register one.
pub(crate) async fn register_absent_creation_fence(
    state: &AppState,
    context: &shared_types::UserAppExecutionContext,
) -> Result<Option<Box<dyn container_runtime_api::ComputeHandoffGuard>>> {
    let registered = state
        .runtime()
        .register_absent_compute_fence(context, shared_types::UserAppOperationScope::Dev)
        .await?;
    let registered = registered.map(|lease| {
        Box::new(RegisteredFence(Some(lease)))
            as Box<dyn container_runtime_api::ComputeHandoffGuard>
    });
    Ok(registered)
}

/// Take the physical exclusion of a creation-stage operation whose original
/// authority has already been observed expired or absent. Returns the held
/// fence and the evidence value naming how it was obtained, or `Ok(None)` when
/// nothing was retained. A holder that became active, a changed identity or a
/// failed observation is an error: the record stays as it is.
pub(crate) async fn retain_creation_fence(
    state: &AppState,
    context: &shared_types::UserAppExecutionContext,
    receipt: Option<&shared_types::UserAppOperationLeaseReceipt>,
    register_when_absent: bool,
) -> Result<
    Option<(
        Box<dyn container_runtime_api::ComputeHandoffGuard>,
        &'static str,
    )>,
> {
    use container_runtime_api::ComputeHandoff;
    match state
        .runtime()
        .prepare_compute_handoff(context, shared_types::UserAppOperationScope::Dev, receipt)
        .await?
    {
        ComputeHandoff::Acquired { guard, .. } => Ok(Some((guard, RETAINED_ORIGINAL))),
        ComputeHandoff::Vacant {
            original_absent: true,
        } if register_when_absent => Ok(register_absent_creation_fence(state, context)
            .await?
            .map(|guard| (guard, REGISTERED_ABSENT))),
        ComputeHandoff::Vacant { .. } => Ok(None),
        ComputeHandoff::Held => Err(anyhow!("native holder became active before settlement")),
        ComputeHandoff::Deferred(inspection) => Err(anyhow!(
            "native identity changed before settlement: {inspection:?}"
        )),
    }
}

/// The receipt a fenced creation settles under. An already persisted binding
/// is kept exactly (a differing one is not ours to replace); a receipt observed
/// for the first time is bound durably so the release can be retried under the
/// same identity after a crash. Without either there is nothing to release.
pub(crate) async fn fenced_creation_receipt(
    state: &AppState,
    record: &UserAppOperationRecord,
    context: &shared_types::UserAppExecutionContext,
    observed: Option<&shared_types::UserAppOperationLeaseReceipt>,
) -> Result<Option<shared_types::UserAppOperationLeaseBinding>> {
    if let Some(existing) = state
        .userapp_store
        .get_operation_lease(&record.app_id, &record.operation_id)
        .await?
    {
        if existing.context != *context
            || observed.is_some_and(|receipt| {
                !crate::userapp_builder::compute_drain_recovery::same_lease_identity(
                    &existing.receipt,
                    receipt,
                )
            })
        {
            anyhow::bail!("persisted native authority differs from the observed original");
        }
        return Ok(Some(existing));
    }
    let Some(receipt) = observed else {
        return Ok(None);
    };
    match state
        .userapp_store
        .bind_fenced_operation_lease(record, receipt)
        .await
    {
        Ok(()) => {}
        Err(shared_types::UserAppStoreError::VersionConflict) => {
            anyhow::bail!("fenced creation lease binding conflicted with a concurrent change");
        }
        Err(error) => return Err(error.into()),
    }
    Ok(state
        .userapp_store
        .get_operation_lease(&record.app_id, &record.operation_id)
        .await?)
}

/// Release a settled creation's native mutex under its persisted receipt. A
/// failed release keeps the binding: the operation is terminal now, so the
/// terminal lease scanner and the next compute drain retry it.
pub(crate) async fn release_settlement_receipt(
    state: &AppState,
    binding: &shared_types::UserAppOperationLeaseBinding,
) {
    if let Err(error) = state
        .runtime()
        .release_app_operation_receipt(&binding.context, &binding.receipt)
        .await
    {
        tracing::warn!(
            operation_id = %binding.context.operation_id,
            app_id = %binding.context.app_id,
            %error,
            "Settled creation lease release failed; terminal lease discovery will retry"
        );
        return;
    }
    if let Err(error) = state.userapp_store.forget_operation_lease(binding).await {
        tracing::warn!(
            operation_id = %binding.context.operation_id,
            app_id = %binding.context.app_id,
            %error,
            "Settled creation lease cleanup record remains pending"
        );
    }
}
