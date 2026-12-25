//! Computer resource queries tolerate the short cold-start window without
//! becoming creation requests. Only a live creation/reconciliation observation
//! extends the wait; a genuinely absent workload is rejected after the grace.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;

use container_runtime_api::AgentWorkloadObservation;
use shared_types::{ContainerBasicInfo, ErrorDetail, ServiceType, error_codes};
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::time::Instant;
use tracing::{debug, warn};

use super::resources::{ResourceTarget, locate_container};
use crate::{AppError, router::AppState};

const ABSENT_GRACE: Duration = Duration::from_secs(5);
const TOTAL_BUDGET: Duration = Duration::from_secs(25);
const POLL_INTERVAL: Duration = Duration::from_millis(250);

type WorkloadKey = (String, String);
static OBSERVATION_WAITS: LazyLock<Mutex<HashMap<WorkloadKey, Weak<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn not_ready(message: &str) -> AppError {
    AppError::with_message(error_codes::ERR_CONTAINER_ADDRESS_NOT_READY, message).with_error_detail(
        ErrorDetail::new(
            error_codes::ERR_CONTAINER_ADDRESS_NOT_READY,
            "computer.resources.startup_wait",
            message,
        )
        .with_retryable(true),
    )
}

async fn acquire_observation(
    key: WorkloadKey,
    deadline: Instant,
) -> Result<OwnedMutexGuard<()>, AppError> {
    let lock = {
        let mut waits = OBSERVATION_WAITS.lock().await;
        waits.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = waits.get(&key).and_then(Weak::upgrade) {
            lock
        } else {
            let lock = Arc::new(Mutex::new(()));
            waits.insert(key, Arc::downgrade(&lock));
            lock
        }
    };
    tokio::time::timeout_at(deadline, lock.lock_owned())
        .await
        .map_err(|_| not_ready("Timed out waiting for another resource observation"))
}

/// Locate a user-scoped Computer container, waiting through a bounded
/// cold-start window. Other resource targets retain their original lookup.
pub(super) async fn locate_container_with_startup_wait(
    state: &Arc<AppState>,
    target: &ResourceTarget,
    user_id: Option<&str>,
) -> Result<Option<ContainerBasicInfo>, AppError> {
    let Some(user_id) = user_id.filter(|_| target.service_type.is_computer_family()) else {
        return locate_container(state, target, user_id).await;
    };
    let started = Instant::now();
    let deadline = started + TOTAL_BUDGET;
    let key = (
        target.service_type.container_family_key().to_owned(),
        target.identifier.clone(),
    );
    let _observation = acquire_observation(key, deadline).await?;
    let observed = wait_for_container(
        user_id,
        target.service_type,
        &target.identifier,
        started,
        || async {
            let local_creation = crate::service::ComputerContainerManager::is_creation_active(
                &target.service_type,
                &target.identifier,
            )
            .await;
            let observation = state
                .runtime()
                .observe_computer_workload(&target.identifier, &target.service_type)
                .await
                .map_err(|error| {
                    AppError::internal_server_error(&format!(
                        "Failed to observe container info: {error}"
                    ))
                })?;
            Ok(
                if local_creation && matches!(observation, AgentWorkloadObservation::Absent) {
                    AgentWorkloadObservation::Starting { workload_uid: None }
                } else {
                    observation
                },
            )
        },
    )
    .await?;
    let Some(observed) = observed else {
        return Ok(None);
    };
    if !super::is_container_running(&observed.status) {
        return Ok(Some(observed));
    }
    let grpc_addr = shared_types::build_grpc_addr(
        &observed.container_name,
        &observed.container_ip,
        &state.config.app_manager.namespace,
        &state.cluster_domain,
    )
    .map_err(|error| {
        AppError::internal_server_error(&format!("Failed to build resource gRPC address: {error}"))
    })?;
    wait_for_grpc_address(&grpc_addr, deadline).await?;

    // Preserve the existing management projection (including K8s Service
    // self-heal), but never return a cached older generation in place of the
    // authoritative observation above.
    let current = tokio::time::timeout_at(deadline, locate_container(state, target, Some(user_id)))
        .await
        .map_err(|_| not_ready("Container resource projection timed out"))??;
    resolve_projection(observed, current).map(Some)
}

fn resolve_projection(
    observed: ContainerBasicInfo,
    current: Option<ContainerBasicInfo>,
) -> Result<ContainerBasicInfo, AppError> {
    match current {
        Some(current)
            if same_workload_identity(&observed, &current)
                && super::is_container_running(&current.status) =>
        {
            Ok(current)
        }
        Some(current) if super::is_container_running(&current.status) => Ok(observed),
        _ => Err(not_ready("Container changed during resource projection")),
    }
}

fn same_workload_identity(observed: &ContainerBasicInfo, current: &ContainerBasicInfo) -> bool {
    observed.container_id == current.container_id
        && observed.workload_uid == current.workload_uid
        && observed.container_ip == current.container_ip
}

async fn wait_for_container<O, OF>(
    user_id: &str,
    service_type: ServiceType,
    identifier: &str,
    started: Instant,
    mut observe: O,
) -> Result<Option<ContainerBasicInfo>, AppError>
where
    O: FnMut() -> OF,
    OF: Future<Output = Result<AgentWorkloadObservation, AppError>>,
{
    let deadline = started + TOTAL_BUDGET;
    let absent_deadline = started + ABSENT_GRACE;
    let mut starting_seen = false;

    loop {
        let observation = tokio::time::timeout_at(deadline, observe())
            .await
            .map_err(|_| not_ready("Container observation timed out"))??;
        match observation {
            AgentWorkloadObservation::Running(info) => {
                // Project the exact authoritative observation. A normal lookup
                // may hit a stale Running cache or self-heal a Service.
                return Ok(Some(project_observed_container(info, identifier)));
            }
            AgentWorkloadObservation::Starting { .. } => {
                starting_seen = true;
            }
            AgentWorkloadObservation::Terminal(info) => {
                return Ok(Some(project_observed_container(info, identifier)));
            }
            AgentWorkloadObservation::Absent => {
                if !starting_seen && Instant::now() >= absent_deadline {
                    return Ok(None);
                }
            }
        }

        let now = Instant::now();
        if now >= deadline {
            warn!(
                user_id,
                ?service_type,
                elapsed = ?started.elapsed(),
                "[POD_RESOURCES] cold-start wait budget exhausted"
            );
            return Err(not_ready("Container is still starting; retry shortly"));
        }
        let sleep = POLL_INTERVAL.min(deadline.saturating_duration_since(now));
        debug!(
            user_id,
            ?service_type,
            starting_seen,
            "[POD_RESOURCES] waiting for Computer container startup"
        );
        tokio::time::sleep(sleep).await;
    }
}

async fn wait_for_grpc_address(addr: &str, deadline: Instant) -> Result<(), AppError> {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(not_ready(
                "Container is running but its management address is not ready",
            ));
        }
        let remaining = deadline.saturating_duration_since(now);
        let connected = tokio::time::timeout(
            POLL_INTERVAL.min(remaining),
            tokio::net::TcpStream::connect(addr),
        )
        .await;
        if matches!(connected, Ok(Ok(_))) {
            return Ok(());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(not_ready(
                "Container is running but its management address is not ready",
            ));
        }
        tokio::time::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(now))).await;
    }
}

fn project_observed_container(
    info: container_runtime_api::RuntimeContainerInfo,
    identifier: &str,
) -> ContainerBasicInfo {
    ContainerBasicInfo {
        container_id: info.container_id,
        container_name: info.container_name,
        container_ip: info.container_ip,
        internal_port: 0,
        external_port: 0,
        project_id: info.project_id.unwrap_or_else(|| identifier.to_owned()),
        status: String::from(info.status),
        created_at: info.created_at,
        service_url: String::new(),
        workload_uid: info.workload_uid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test(start_paused = true)]
    async fn observation_waits_are_scoped_and_released() {
        let key = (
            ServiceType::ComputerAgentRunner
                .container_family_key()
                .to_owned(),
            "wait-scope".to_owned(),
        );
        let deadline = Instant::now() + TOTAL_BUDGET;
        let first = acquire_observation(key.clone(), deadline).await.unwrap();
        let other_key = (
            ServiceType::ComputerAgentRunner
                .container_family_key()
                .to_owned(),
            "wait-other".to_owned(),
        );
        let other = acquire_observation(other_key, deadline).await.unwrap();
        drop(other);

        let second = acquire_observation(key.clone(), deadline);
        tokio::pin!(second);
        assert!(futures::poll!(&mut second).is_pending());
        drop(first);
        let second = second.await.unwrap();
        drop(second);

        let deadline = Instant::now() + Duration::from_millis(1);
        let third = acquire_observation(key, deadline).await.unwrap();
        drop(third);
    }

    #[tokio::test(start_paused = true)]
    async fn absent_workload_waits_five_seconds_then_is_missing() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let started = Instant::now();
        let result = wait_for_container(
            "absent-user",
            ServiceType::ComputerAgentRunner,
            "absent-user",
            started,
            move || {
                observed.fetch_add(1, Ordering::SeqCst);
                async { Ok(AgentWorkloadObservation::Absent) }
            },
        )
        .await;
        assert!(result.unwrap().is_none());
        assert_eq!(started.elapsed(), ABSENT_GRACE);
        assert_eq!(calls.load(Ordering::SeqCst), 21);
    }

    #[tokio::test(start_paused = true)]
    async fn starting_workload_waits_past_absent_grace_until_running() {
        let observations = Arc::new(std::sync::Mutex::new(VecDeque::from(
            (0..24)
                .map(|_| AgentWorkloadObservation::Starting { workload_uid: None })
                .chain(std::iter::once(AgentWorkloadObservation::Running(
                    runtime_info("ready-container"),
                )))
                .collect::<Vec<_>>(),
        )));
        let started = Instant::now();
        let result = wait_for_container(
            "starting-user",
            ServiceType::ComputerAgentRunner,
            "starting-user",
            started,
            move || {
                let next = observations
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("scripted observation");
                async move { Ok(next) }
            },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.container_id, "ready-container");
        assert_eq!(result.workload_uid.as_deref(), Some("workload-uid"));
        assert_eq!(started.elapsed(), Duration::from_secs(6));
    }

    #[tokio::test(start_paused = true)]
    async fn starting_workload_uses_total_budget_and_returns_retryable_not_ready() {
        let started = Instant::now();
        let error = wait_for_container(
            "slow-user",
            ServiceType::ComputerAgentRunner,
            "slow-user",
            started,
            || async { Ok(AgentWorkloadObservation::Starting { workload_uid: None }) },
        )
        .await
        .unwrap_err();
        assert_eq!(started.elapsed(), TOTAL_BUDGET);
        let response = error.into_http_result::<()>("en-US");
        assert_eq!(response.code, error_codes::ERR_CONTAINER_ADDRESS_NOT_READY);
        assert!(response.error_detail.unwrap().retryable);
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_observation_is_bounded_by_total_deadline() {
        let started = Instant::now();
        let error = wait_for_container(
            "stalled-user",
            ServiceType::ComputerAgentRunner,
            "stalled-user",
            started,
            || async {
                tokio::time::sleep(TOTAL_BUDGET + Duration::from_secs(1)).await;
                Ok(AgentWorkloadObservation::Absent)
            },
        )
        .await
        .unwrap_err();
        assert_eq!(started.elapsed(), TOTAL_BUDGET);
        assert_eq!(
            error.into_http_result::<()>("en-US").code,
            error_codes::ERR_CONTAINER_ADDRESS_NOT_READY
        );
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_observation_is_projected_without_another_lookup() {
        let result = wait_for_container(
            "terminal-user",
            ServiceType::ComputerAgentRunner,
            "terminal-user",
            Instant::now(),
            || async {
                let mut info = runtime_info("terminal-container");
                info.status = container_runtime_api::ContainerRuntimeStatus::Failed;
                Ok(AgentWorkloadObservation::Terminal(info))
            },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.container_id, "terminal-container");
        assert_eq!(result.status, "failed");
    }

    #[tokio::test(start_paused = true)]
    async fn observation_failure_is_not_retried_as_absence() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let started = Instant::now();
        let result = wait_for_container(
            "error-user",
            ServiceType::ComputerAgentRunner,
            "error-user",
            started,
            move || {
                observed.fetch_add(1, Ordering::SeqCst);
                async {
                    Err(AppError::internal_server_error(
                        "controlled observation failure",
                    ))
                }
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    fn runtime_info(container_id: &str) -> container_runtime_api::RuntimeContainerInfo {
        container_runtime_api::RuntimeContainerInfo {
            container_id: container_id.to_owned(),
            container_name: format!("computer-{container_id}"),
            container_ip: "192.0.2.10".into(),
            status: container_runtime_api::ContainerRuntimeStatus::Running,
            created_at: chrono::Utc::now(),
            env_vars: None,
            service_type: Some(ServiceType::ComputerAgentRunner),
            project_id: None,
            user_id: Some("test-user".into()),
            pod_id: None,
            app_id: None,
            workload_uid: Some("workload-uid".into()),
        }
    }

    #[tokio::test]
    async fn management_address_wait_succeeds_when_the_port_is_listening() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        wait_for_grpc_address(&addr, Instant::now() + Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn management_address_wait_is_bounded_when_nothing_listens() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        drop(listener);
        let started = Instant::now();
        let error = wait_for_grpc_address(&addr, started + Duration::from_millis(500))
            .await
            .unwrap_err();
        assert_eq!(started.elapsed(), Duration::from_millis(500));
        assert_eq!(
            error.into_http_result::<()>("en-US").code,
            error_codes::ERR_CONTAINER_ADDRESS_NOT_READY
        );
    }

    #[test]
    fn cached_projection_identity_requires_both_physical_and_workload_uid() {
        let observed = project_observed_container(runtime_info("new-pod"), "user");
        let mut current = observed.clone();
        assert!(same_workload_identity(&observed, &current));
        current.workload_uid = Some("old-workload".into());
        assert!(!same_workload_identity(&observed, &current));
        current.container_id = "old-pod".into();
        assert!(!same_workload_identity(&observed, &current));
        let mut same_id_stale_ip = observed.clone();
        same_id_stale_ip.container_ip = "192.0.2.99".into();
        assert!(!same_workload_identity(&observed, &same_id_stale_ip));
    }

    #[test]
    fn stale_running_projection_never_replaces_the_authoritative_identity() {
        let observed = project_observed_container(runtime_info("new-pod"), "user");
        let mut stale = observed.clone();
        stale.container_id = "old-pod".into();
        stale.container_ip = "192.0.2.99".into();
        let resolved = resolve_projection(observed.clone(), Some(stale)).unwrap();
        assert_eq!(resolved.container_id, "new-pod");
        assert_eq!(resolved.container_ip, "192.0.2.10");

        let mut same_id_terminal = observed.clone();
        same_id_terminal.status = "failed".into();
        assert!(resolve_projection(observed.clone(), Some(same_id_terminal)).is_err());

        let mut terminal = observed.clone();
        terminal.container_id = "replacement-pod".into();
        terminal.status = "failed".into();
        assert!(resolve_projection(observed, Some(terminal)).is_err());
        assert!(
            resolve_projection(
                project_observed_container(runtime_info("new-pod"), "user"),
                None
            )
            .is_err()
        );
    }

    #[test]
    fn readiness_error_is_retryable_and_not_missing() {
        let error = not_ready("Container is still starting; retry shortly");
        let response = error.into_http_result::<()>("en-US");
        assert_eq!(response.code, error_codes::ERR_CONTAINER_ADDRESS_NOT_READY);
        assert!(response.error_detail.unwrap().retryable);
    }
}
