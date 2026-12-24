//! Durable operation queries and explicit identity recreation.
use super::AppManagerState;
use axum::{
    Json,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
};
use shared_types::{
    AppError, HttpResult, UserAppLifecycleRecord, UserAppOperationView, UserAppRecreateRequest,
};
use std::sync::Arc;

/// An error after admission must remain correlated with the durable operation.
/// A failed diagnostic lookup never replaces the original business failure.
pub(super) async fn control_result<T>(
    state: &AppManagerState,
    app_id: &str,
    request_id: &str,
    result: crate::models::AppResult<T>,
) -> Result<T, AppError> {
    let error = match result {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    let error: AppError = error.into();
    match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        state
            .app_service
            .get_control_operation_by_request(app_id, request_id),
    )
    .await
    {
        Ok(Ok(Some(operation))) => Err(error.with_operation_id(operation.operation_id)),
        Ok(Ok(None)) => Err(error),
        Ok(Err(lookup)) => {
            tracing::warn!(%app_id, %request_id, %lookup, "Failed to correlate control error with its operation");
            Err(error)
        }
        Err(_) => {
            tracing::warn!(%app_id, %request_id, "Control error correlation lookup timed out");
            Err(error)
        }
    }
}

/// Retry or reconcile an application operation.
///
/// Pending commands retain their original input and identity. A Running or
/// RecoveryRequired deletion with captured targets can inspect and retire the
/// original writer without final completion evidence. This never replays an
/// unknown Purge: incomplete DeleteCompute/PurgeResources becomes Failed only
/// after all captured write scopes are confirmed quiescent; DeleteApplication
/// keeps its deletion intent and tombstone. Other uncertain operations require
/// their operation-specific recovery evidence; unknown effects are not replayed.
/// A wake with a persisted acknowledged start may finalize its failed read-only
/// observation and release its original lease. This returns the original Failed
/// operation, not a new application start; fetch the current revision before retry.
///
/// A deployment fenced by an unknown database write is reconciled here: schema sync
/// is re-exported and diffed read-only; package SQL requires
/// `accept_unknown_database_write=true` after the operator verifies the affected
/// files. Neither path replays the write.
#[utoipa::path(post, path="/api/v1/userapp/{app_id}/operations/{operation_id}/retry",
    params(("app_id"=String, Path, description="Application identifier"), ("operation_id"=String, Path, description="Durable operation identifier")),
    request_body=shared_types::UserAppRetryRequest,
    responses((status=200, description="HttpResult envelope with the durable state or business error code", body=HttpResult<UserAppOperationView>)), tag="Userapp · 双态 · 生命周期")]
pub async fn retry_operation(
    State(state): State<Arc<AppManagerState>>,
    Path((app_id, operation_id)): Path<(String, String)>,
    body: Result<Json<shared_types::UserAppRetryRequest>, JsonRejection>,
) -> Result<Json<HttpResult<UserAppOperationView>>, AppError> {
    let Json(request) = body
        .map_err(|_| AppError::validation_error("A valid operation retry JSON body is required"))?;
    let service = state.app_service.clone();
    // Once retry begins, dropping the HTTP response observer must not cancel an
    // execution that may already have acquired a durable claim.
    let result = tokio::spawn(async move {
        service
            .retry_control_operation(&app_id, &operation_id, request)
            .await
    })
    .await
    .map_err(|error| {
        tracing::error!(%error, "Operation retry worker interrupted");
        AppError::internal_server_error(
            "Operation retry worker interrupted; query the operation before retrying",
        )
    })??;
    let id = result.operation_id.clone();
    Ok(Json(HttpResult::success(result).with_operation_id(id)))
}

/// Read application lifecycle.
#[utoipa::path(get, path="/api/v1/userapp/{app_id}/lifecycle",
    params(("app_id"=String, Path, description="Application identifier")),
    responses((status=200, description="HttpResult envelope with the durable state or business error code", body=HttpResult<UserAppLifecycleRecord>)), tag="Userapp · 双态 · 生命周期")]
pub async fn get_lifecycle(
    State(state): State<Arc<AppManagerState>>,
    Path(app_id): Path<String>,
) -> Result<Json<HttpResult<UserAppLifecycleRecord>>, AppError> {
    Ok(Json(HttpResult::success(
        state.app_service.get_lifecycle(&app_id).await?,
    )))
}

/// Read all in-flight userapp operations.
///
/// All scopes in fixed order (application, dev, prod); each view carries its
/// derived scope. Read-only: never blocked by any environment's busy slot.
#[utoipa::path(get, path="/api/v1/userapp/{app_id}/operations/current",
    params(("app_id"=String, Path, description="Application identifier")),
    responses((status=200, description="HttpResult envelope with the durable state or business error code", body=HttpResult<Vec<UserAppOperationView>>)), tag="Userapp · 双态 · 生命周期")]
pub async fn get_current_operation(
    State(state): State<Arc<AppManagerState>>,
    Path(app_id): Path<String>,
) -> Result<Json<HttpResult<Vec<UserAppOperationView>>>, AppError> {
    Ok(Json(HttpResult::success(
        state.app_service.get_current_operations(&app_id).await?,
    )))
}

/// Read an application operation.
#[utoipa::path(get, path="/api/v1/userapp/{app_id}/operations/{operation_id}",
    params(("app_id"=String, Path, description="Application identifier"), ("operation_id"=String, Path, description="Durable operation identifier")),
    responses((status=200, description="HttpResult envelope with the durable state or business error code", body=HttpResult<Option<UserAppOperationView>>)), tag="Userapp · 双态 · 生命周期")]
pub async fn get_operation(
    State(state): State<Arc<AppManagerState>>,
    Path((app_id, operation_id)): Path<(String, String)>,
) -> Result<Json<HttpResult<Option<UserAppOperationView>>>, AppError> {
    Ok(Json(HttpResult::success(
        state
            .app_service
            .get_control_operation(&app_id, Some(&operation_id))
            .await?,
    )))
}

#[derive(serde::Deserialize)]
pub struct OperationRequestQuery {
    pub request_id: String,
}

/// Find an operation by request identity.
#[utoipa::path(get, path="/api/v1/userapp/{app_id}/operations/by-request",
    params(("app_id"=String, Path, description="Application identifier"), ("request_id"=String, Query, description="Original request deduplication identifier")),
    responses((status=200, description="HttpResult envelope with the durable state or business error code", body=HttpResult<Option<UserAppOperationView>>)), tag="Userapp · 双态 · 生命周期")]
pub async fn get_operation_by_request(
    State(state): State<Arc<AppManagerState>>,
    Path(app_id): Path<String>,
    query: Result<Query<OperationRequestQuery>, QueryRejection>,
) -> Result<Json<HttpResult<Option<UserAppOperationView>>>, AppError> {
    let Query(query) = query.map_err(|_| {
        AppError::validation_error("A valid request_id query parameter is required")
    })?;
    let operation = state
        .app_service
        .get_control_operation_by_request(&app_id, &query.request_id)
        .await?;
    Ok(Json(HttpResult::success(operation)))
}

/// Recreate a deleted application identity.
#[utoipa::path(post, path="/api/v1/userapp/{app_id}/recreate",
    params(("app_id"=String, Path, description="Application identifier")), request_body=UserAppRecreateRequest,
    responses((status=200, description="HttpResult envelope with the durable state or business error code", body=HttpResult<UserAppLifecycleRecord>)), tag="Userapp · 双态 · 生命周期")]
pub async fn recreate_identity(
    State(state): State<Arc<AppManagerState>>,
    Path(app_id): Path<String>,
    body: Result<Json<UserAppRecreateRequest>, JsonRejection>,
) -> Result<Json<HttpResult<UserAppLifecycleRecord>>, AppError> {
    let Json(body) =
        body.map_err(|_| AppError::validation_error("A valid recreation JSON body is required"))?;
    Ok(Json(HttpResult::success(
        state.app_service.recreate_identity(&app_id, body).await?,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn control_failure_correlation_requires_matching_persisted_owner() {
        let directory = tempfile::tempdir().expect("test directory");
        let service = Arc::new(
            crate::test_support::test_service(
                directory.path(),
                Arc::new(crate::test_support::MockRuntime::default()),
            )
            .await,
        );
        service
            .metadata
            .store
            .ensure_identity("correlation")
            .await
            .expect("identity");
        service
            .metadata
            .store
            .admit(&shared_types::UserAppAdmission {
                runtime_policy_on_success: None,
                app_id: "correlation".into(),
                lifecycle_id: None,
                operation_id: "persisted-operation".into(),
                request_id: Some("caller-request".into()),
                request_fingerprint: "a".repeat(64),
                kind: shared_types::UserAppOperationKind::Stop,
                command: Some(shared_types::UserAppControlCommand::Stop {
                    wake_on_traffic: false,
                }),
                metadata: None,
            })
            .await
            .expect("admission");
        let state = AppManagerState {
            app_service: service,
            http_client: reqwest::Client::new(),
        };
        for (request, expected) in [
            ("caller-request", Some("persisted-operation")),
            ("unaccepted-request", None),
        ] {
            let result: crate::models::AppResult<()> = Err(
                crate::models::AppOperationError::Backend("Original runtime failure".into()),
            );
            let error = control_result(&state, "correlation", request, result)
                .await
                .expect_err("original failure");
            match error {
                AppError::Structured(detail) => {
                    assert_eq!(detail.code, shared_types::error_codes::ERR_BACKEND_ERROR);
                    assert_eq!(
                        detail.internal_message.as_deref(),
                        Some("Original runtime failure")
                    );
                    assert_eq!(detail.operation_id.as_deref(), expected);
                }
                other => panic!("Expected structured error: {other:?}"),
            }
        }
    }
}

#[cfg(test)]
mod builder_retry_tests {
    use super::*;
    use shared_types::{
        UserAppAdmission, UserAppAdmissionOutcome, UserAppBuilderRecovery, UserAppOperationKind,
        UserAppOperationRecord,
    };
    use std::sync::Mutex;

    struct RecordingRecovery(
        Mutex<Vec<UserAppOperationRecord>>,
        std::sync::atomic::AtomicBool,
    );
    #[async_trait::async_trait]
    impl UserAppBuilderRecovery for RecordingRecovery {
        async fn resume_pending(&self, record: &UserAppOperationRecord) -> Result<bool, String> {
            assert_eq!(record.state, shared_types::UserAppOperationState::Pending);
            self.0
                .lock()
                .map_err(|_| "Test recorder poisoned")?
                .push(record.clone());
            Ok(self.1.load(std::sync::atomic::Ordering::SeqCst))
        }
        async fn reconcile_completed(
            &self,
            record: &UserAppOperationRecord,
        ) -> Result<bool, String> {
            assert!(shared_types::userapp_operation_has_final_evidence(record));
            assert_ne!(record.state, shared_types::UserAppOperationState::Pending);
            self.0
                .lock()
                .map_err(|_| "Test recorder poisoned")?
                .push(record.clone());
            Ok(true)
        }
    }

    #[tokio::test]
    async fn retry_handler_separates_pending_execution_from_confirmed_builder_reconciliation() {
        for kind in [
            UserAppOperationKind::EnsureBuilder,
            UserAppOperationKind::StopBuilder,
            UserAppOperationKind::RestartBuilder,
        ] {
            let root = tempfile::tempdir().unwrap();
            let service = crate::test_support::test_service(
                root.path(),
                Arc::new(crate::test_support::MockRuntime::default()),
            )
            .await;
            let recorder = Arc::new(RecordingRecovery(
                Mutex::new(Vec::new()),
                std::sync::atomic::AtomicBool::new(true),
            ));
            service.set_builder_recovery(recorder.clone()).unwrap();
            let store = service.metadata.store.clone();
            let command = match kind {
                UserAppOperationKind::StopBuilder => {
                    Some(shared_types::UserAppControlCommand::StopBuilder)
                }
                UserAppOperationKind::RestartBuilder => {
                    Some(shared_types::UserAppControlCommand::RestartBuilder)
                }
                _ => None,
            };
            let admitted = store
                .admit(&UserAppAdmission {
                    app_id: "retrybuilder".into(),
                    lifecycle_id: None,
                    operation_id: "original-operation".into(),
                    request_id: Some("original-request".into()),
                    request_fingerprint: "a".repeat(64),
                    kind,
                    command,
                    metadata: None,
                    runtime_policy_on_success: None,
                })
                .await
                .unwrap();
            let record = match admitted {
                UserAppAdmissionOutcome::Accepted(record)
                | UserAppAdmissionOutcome::Existing(record) => record,
            };
            let request = shared_types::UserAppRetryRequest {
                lifecycle_id: record.lifecycle_id.clone(),
                expected_revision: record.revision,
                accept_unknown_database_write: false,
            };
            let state = Arc::new(AppManagerState {
                app_service: Arc::new(service),
                http_client: reqwest::Client::new(),
            });
            for invalid in [
                shared_types::UserAppRetryRequest {
                    lifecycle_id: "old-lifecycle".into(),
                    ..request.clone()
                },
                shared_types::UserAppRetryRequest {
                    expected_revision: request.expected_revision + 1,
                    ..request.clone()
                },
            ] {
                assert!(
                    retry_operation(
                        State(state.clone()),
                        Path((record.app_id.clone(), record.operation_id.clone())),
                        Ok(Json(invalid))
                    )
                    .await
                    .is_err()
                );
                assert!(recorder.0.lock().unwrap().is_empty());
            }
            let result = retry_operation(
                State(state.clone()),
                Path((record.app_id.clone(), record.operation_id.clone())),
                Ok(Json(request.clone())),
            )
            .await
            .unwrap();
            assert_eq!(
                result.0.operation_id.as_deref(),
                Some(record.operation_id.as_str())
            );
            assert_eq!(
                recorder.0.lock().unwrap().as_slice(),
                std::slice::from_ref(&record)
            );
            recorder.1.store(false, std::sync::atomic::Ordering::SeqCst);
            assert!(
                retry_operation(
                    State(state.clone()),
                    Path((record.app_id.clone(), record.operation_id.clone())),
                    Ok(Json(request.clone()))
                )
                .await
                .is_err(),
                "unchanged Pending operation must not be reported as resumed"
            );
            recorder.1.store(true, std::sync::atomic::Ordering::SeqCst);
            // An uncertain in-flight builder is never sent to a Pending kernel.
            let running = store
                .advance(&shared_types::UserAppOperationProgress {
                    app_id: record.app_id.clone(),
                    operation_id: record.operation_id.clone(),
                    lifecycle_id: record.lifecycle_id.clone(),
                    expected_revision: record.revision,
                    executor_id: "worker".into(),
                    state: shared_types::UserAppOperationState::Running,
                    step: "claimed".into(),
                    checkpoint: serde_json::Value::Null,
                    error_code: None,
                    error_message: None,
                })
                .await
                .unwrap();
            assert!(
                retry_operation(
                    State(state.clone()),
                    Path((record.app_id.clone(), record.operation_id.clone())),
                    Ok(Json(shared_types::UserAppRetryRequest {
                        expected_revision: running.revision,
                        accept_unknown_database_write: false,
                        ..request.clone()
                    }))
                )
                .await
                .is_err()
            );
            assert_eq!(recorder.0.lock().unwrap().len(), 2);
            let context = shared_types::UserAppExecutionContext {
                app_id: record.app_id.clone(),
                lifecycle_id: record.lifecycle_id.clone(),
                operation_id: record.operation_id.clone(),
                executor_id: "worker".into(),
                request_fingerprint: record.request_fingerprint.clone(),
            };
            let (step, checkpoint) = if kind == UserAppOperationKind::EnsureBuilder {
                (
                    "builder_ready_confirmed",
                    serde_json::to_value(shared_types::BuilderCreationEvidence {
                        registration_predecessor: None,
                        creation_lease_released: true,
                        target: shared_types::BuilderControlTarget {
                            builder_startup_mode: Default::default(),
                            context: context.clone(),
                            resource_binding: None,
                            pod: None,
                            restart_image: None,
                            restart_runtime_workspace: None,
                            workload: Some(shared_types::AppResourceIdentity {
                                kind: shared_types::AppResourceKind::Container,
                                name: "builder".into(),
                                uid: "physical".into(),
                                resource_version: None,
                            }),
                        },
                        container: shared_types::ContainerBasicInfo {
                            container_id: "physical".into(),
                            container_name: "builder".into(),
                            container_ip: "127.0.0.1".into(),
                            internal_port: 60000,
                            external_port: 60000,
                            project_id: record.app_id.clone(),
                            status: "running".into(),
                            created_at: chrono::Utc::now(),
                            service_url: "http://127.0.0.1:60000".into(),
                            workload_uid: None,
                        },
                    })
                    .unwrap(),
                )
            } else {
                (
                    "compute_confirmed",
                    serde_json::json!({"target":{"context":context},"result":{"operation_id":record.operation_id}}),
                )
            };
            let confirmed = store
                .advance(&shared_types::UserAppOperationProgress {
                    app_id: record.app_id.clone(),
                    operation_id: record.operation_id.clone(),
                    lifecycle_id: record.lifecycle_id.clone(),
                    expected_revision: running.revision,
                    executor_id: "worker".into(),
                    state: shared_types::UserAppOperationState::Running,
                    step: step.into(),
                    checkpoint,
                    error_code: None,
                    error_message: None,
                })
                .await
                .unwrap();
            assert!(shared_types::userapp_operation_has_final_evidence(
                &confirmed
            ));
            let reconciled = retry_operation(
                State(state),
                Path((record.app_id.clone(), record.operation_id.clone())),
                Ok(Json(shared_types::UserAppRetryRequest {
                    expected_revision: confirmed.revision,
                    ..request
                })),
            )
            .await
            .unwrap();
            assert_eq!(
                reconciled.0.operation_id.as_deref(),
                Some(record.operation_id.as_str())
            );
            assert_eq!(
                recorder.0.lock().unwrap().as_slice(),
                &[record.clone(), record, confirmed]
            );
        }
    }
}
