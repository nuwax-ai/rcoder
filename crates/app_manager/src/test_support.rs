//! 测试支撑：MockRuntime（UserAppRuntime 假实现）+ AppService 直构造（仅 cfg(test)）。

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use dashmap::DashMap;

use container_runtime_api::{
    ContainerCreateParams, ContainerRuntimeError, ContainerRuntimeResult, ContainerSpecSnapshot,
    DeploymentStatus, StorageResizeOutcome, UserAppDeploymentRuntime, UserAppRuntime,
    WorkspaceRuntime,
};
use shared_types::{ContainerBasicInfo, ServiceType};

use crate::activity_registry::AppActivityRegistry;
use crate::config::{AppAccessMode, AppManagerConfig};
use crate::service::AppService;

// Inherit the actual unsupported-backend observation, as DockerRuntime does.
// The normal stateful mock's absent lease is stronger evidence than that default.
struct DefaultAppMutexRuntime;
#[async_trait]
impl UserAppDeploymentRuntime for DefaultAppMutexRuntime {}

/// 可控假运行时：记录 delete/create 调用次数，可开关失败注入。
///
/// WorkspaceRuntime 全走默认实现（resolve_workspace_path → Ok(None)，
/// get_container_app_dir 因此落到 `workspace_root/{app_id}`，测试用 tempdir 承接）。
/// `specs` 预置 app 的 live desired 快照（get_app_container_spec 回退测试用；缺省空快照）。
/// `deployments` 预置 app 运行时状态（query_apps/list 过滤测试用；缺省空列表）。
/// `status_fails` 注入 get_deployment_status 的瞬时后端错误（查询链容错测试；
/// 历史用途 wait_app_ready 已退役，现有消费者见 purge 链不缺席测试）。
#[derive(Default)]
pub(crate) struct MockRuntime {
    pub retained_storage: DashMap<String, shared_types::UserAppRetainedStorage>,
    /// Opt-in stateful PVC resources backed by real fixture data directories.
    pub recovered_pvc_volumes:
        DashMap<String, Vec<(shared_types::AppResourceIdentity, std::path::PathBuf)>>,
    pub physical_pvc_uids: DashMap<String, String>,
    pub discovery_calls: AtomicUsize,
    pub discovery_replies: std::sync::Mutex<
        std::collections::VecDeque<
            ContainerRuntimeResult<Option<shared_types::UserAppDiscoveredIdentity>>,
        >,
    >,
    pub deletion_inspection: std::sync::Mutex<Option<shared_types::DeletionInspection>>,
    pub deletion_inspection_calls: AtomicUsize,
    pub configuration_replies:
        std::sync::Mutex<std::collections::VecDeque<container_runtime_api::ExecResult>>,
    pub configuration_commands: std::sync::Mutex<Vec<Vec<String>>>,
    pub configuration_targets: std::sync::Mutex<Vec<shared_types::RuntimeConfigurationTarget>>,
    pub mutation_uid_override: std::sync::Mutex<Option<String>>,
    pub scale_calls: AtomicUsize,
    pub wake_start_reply_unknown: AtomicBool,
    pub management_start_calls: AtomicUsize,
    /// restart_app_target 调用计数与每次收到的镜像（image-roll 断言用）。
    pub restart_calls: AtomicUsize,
    pub restart_images: std::sync::Mutex<Vec<Option<String>>>,
    /// start_app_target_with_image_and_resources 收到的请求级资源规格。
    pub start_resource_limits: std::sync::Mutex<Vec<Option<shared_types::ServiceResourceLimits>>>,
    /// Traffic-wake resource preparation was explicitly rejected.
    pub prepare_resource_rejected: AtomicBool,
    /// Traffic-wake resource preparation failed before any write was dispatched.
    pub prepare_resource_preparation_failed: AtomicBool,
    pub prepare_resource_read_stalled: AtomicBool,
    pub prepare_resource_read_entered: tokio::sync::Notify,
    /// Traffic-wake resource preparation returned an unknown outcome.
    pub prepare_resource_unknown: AtomicBool,
    /// Start failed during pre-write preparation (for example image pull).
    pub start_preparation_failed: AtomicBool,
    pub wake_address_refresh_failed: AtomicBool,
    pub lease_held: Arc<AtomicBool>,
    /// Use the trait's real unsupported observation even when no lease is held.
    pub wake_mutex_use_default_observer: AtomicBool,
    /// Event-only read observation for independent wake fixtures; no polling.
    pub wake_mutex_observation_enabled: AtomicBool,
    pub wake_mutex_observation_calls: AtomicUsize,
    pub wake_mutex_expired: AtomicBool,
    pub wake_mutex_holder_lifecycle: std::sync::Mutex<Option<Option<String>>>,
    pub wake_mutex_expired_takeovers: AtomicUsize,
    pub wake_mutex_wait_entered: tokio::sync::Notify,
    pub wake_mutex_changed: Arc<tokio::sync::Notify>,
    pub wake_mutex_revision: Arc<AtomicUsize>,
    pub lease_acquire_calls: AtomicUsize,
    pub lease_validation_fails: AtomicBool,
    pub lease_validation_calls: AtomicUsize,
    /// Pause only after the physical lease CAS succeeds, before its response.
    /// Clone both barriers outside the mutex guards before awaiting them.
    pub lease_acquire_started: std::sync::Mutex<Option<Arc<tokio::sync::Barrier>>>,
    pub lease_acquire_release: std::sync::Mutex<Option<Arc<tokio::sync::Barrier>>>,
    pub env_commit_failure: AtomicUsize,
    pub patch_preparation_fails: AtomicBool,
    pub ensure_workspace_calls: AtomicUsize,
    pub delete_calls: AtomicUsize,
    pub delete_fails: AtomicBool,
    /// list_deployments 穿透计数（查询缓存测试用）
    pub list_calls: AtomicUsize,
    pub create_calls: AtomicUsize,
    pub create_fails: AtomicBool,
    /// Current applied Docker-like configuration survives physical compute loss.
    pub retained_params: DashMap<String, (String, ContainerCreateParams)>,
    /// Physical daemon configuration is separate from its private saved copy.
    pub native_params: DashMap<String, ContainerCreateParams>,
    /// Daemon inspect.Image is immutable even when Config.Image was a tag.
    pub native_image_ids: DashMap<String, String>,
    pub create_retention_fails: AtomicBool,
    pub retained_load_calls: AtomicUsize,
    pub retained_save_calls: AtomicUsize,
    /// Startup snapshot migration can fail independently of a live workload.
    pub retained_save_fails: AtomicBool,
    /// Load returns None/error without changing the retained private bytes.
    pub retained_unavailable: AtomicBool,
    pub retained_load_fails: AtomicBool,
    /// Pause a create after it was counted, before its physical commitment.
    pub create_started: std::sync::Mutex<Option<Arc<tokio::sync::Barrier>>>,
    pub create_release: std::sync::Mutex<Option<Arc<tokio::sync::Barrier>>>,
    pub exec_commands: std::sync::Mutex<Vec<Vec<String>>>,
    /// 预置的 `exec` 回复（按调用顺序弹出）；为空时 `exec` 返回 "not supported"。
    /// 部署链库表结构对齐（下载 dev 快照 / pg_dump / psql）测试用。
    pub exec_replies: std::sync::Mutex<
        std::collections::VecDeque<ContainerRuntimeResult<container_runtime_api::ExecResult>>,
    >,
    pub status_fails: AtomicUsize,
    /// Inject a read failure only after a captured Stop has acknowledged its write.
    pub post_stop_status_fails: AtomicUsize,
    /// Post-acknowledgement reads fail, including the best-effort proxy refresh.
    pub post_activation_status_fails: AtomicUsize,
    pub stop_failure_status: AtomicUsize,
    /// Exercise the public typed boundary even if a peer labels an unsafe status
    /// as RequestRejected; normal fixtures still use from_status classification.
    pub stop_raw_rejection: AtomicBool,
    pub policy_calls: AtomicUsize,
    /// Deterministic read window for lifecycle query races; clone outside the
    /// mutex before awaiting either barrier phase.
    pub status_barrier: std::sync::Mutex<Option<Arc<tokio::sync::Barrier>>>,
    /// 结构化 Pod 观察 scripting（部署失败信号测试）：按 app_id 取脚本，
    /// pop front；只剩末值时复用。未预置 → 空观察（无信号）。
    pub pod_observations:
        DashMap<String, std::collections::VecDeque<Vec<container_runtime_api::PodObservation>>>,
    /// start_app（scale>0）后 phase 停在 Error：模拟新版本启动即崩（部署段
    /// 等待器的 Error 态快速失败测试用）。
    pub crash_on_start: AtomicBool,
    /// start_app 之后业务启动失败：容器在跑但未就绪（replicas=1、ready=0、
    /// phase=Starting），唤醒等不到就绪。
    pub startup_fails_on_start: AtomicBool,
    /// 普通流量唤醒只持进程级 release 锁、不持运行时租约（serving 唤醒才持）：
    /// 置位后配置目标与 exec 不再要求租约（流量唤醒的启动失败诊断用例用）。
    pub configuration_without_lease: AtomicBool,
    pub specs: DashMap<String, ContainerSpecSnapshot>,
    pub deployments: DashMap<String, DeploymentStatus>,
    /// create/patch 收到的参数调用历史（key=project_id 按序追加；断言取首次创建
    /// 参数用——update 通道的 re-apply 会以 live 回退值再次进入本方法）
    pub create_params_history: DashMap<String, Vec<ContainerCreateParams>>,
    /// resize_app_storage 收到的目标值历史（key=app_id 按序追加；断言 update 是否
    /// 触发扩容/传值）。
    pub resize_calls: DashMap<String, Vec<String>>,
    /// 注入 resize_app_storage 失败（true → ConnectionError → update 应整体失败）。
    pub resize_fails: AtomicBool,
    /// 注入 resize_app_storage 返回 outcome（None → 默认模拟 K8s Grow 成功）。
    pub resize_outcome: std::sync::Mutex<Option<StorageResizeOutcome>>,
    /// workspace_volume_name 收到的 (app_id, service_type debug) 历史——storage
    /// env 分派断言用（dev→UserappBuilder / prod→Userapp）。
    pub volume_name_calls: DashMap<String, Vec<String>>,
    /// list_workspace_identifiers 按 service_type 的返回预置 + 调用计数
    /// （storage get/query 的 env 分派断言用）。
    pub workspace_ids: DashMap<String, Vec<String>>,
    pub list_workspace_calls: AtomicUsize,
    /// destroy_app_pvc 调用计数（purge_app 断言用；trait 默认 no-op 故须覆写）
    pub destroy_pvc_calls: AtomicUsize,
    /// 注入 destroy_app_pvc 失败（true → ConnectionError）
    pub destroy_pvc_fails: AtomicBool,
    /// 注入 create_deployment 返回 CreationAborted（创建编排安全结束证明
    /// 测试）：Some((failed_at, definitive)) —— source 随 definitive 选
    /// Conflict/Timeout，retained 附样例清单。
    pub create_abort: std::sync::Mutex<Option<(container_runtime_api::CreationStage, bool)>>,
}

#[async_trait]
impl WorkspaceRuntime for MockRuntime {
    async fn ensure_workspace(
        &self,
        identifier: &str,
        _service_type: &ServiceType,
        _storage_size: Option<&str>,
    ) -> ContainerRuntimeResult<()> {
        self.ensure_workspace_calls.fetch_add(1, Ordering::SeqCst);
        let volumes = self
            .recovered_pvc_volumes
            .get(identifier)
            .map(|v| v.clone());
        if let Some(volumes) = volumes {
            for (volume, path) in volumes {
                self.physical_pvc_uids
                    .entry(volume.name)
                    .or_insert_with(|| uuid::Uuid::new_v4().to_string());
                tokio::fs::create_dir_all(path).await.map_err(|error| {
                    ContainerRuntimeError::ConfigurationError(format!(
                        "fixture create PVC data: {error}"
                    ))
                })?;
            }
        }
        Ok(())
    }

    async fn destroy_app_storage_snapshot(
        &self,
        snapshot: &shared_types::AppDeletionSnapshot,
    ) -> ContainerRuntimeResult<()> {
        self.destroy_app_pvc(&snapshot.app_id).await?;
        let volumes = self
            .recovered_pvc_volumes
            .get(&snapshot.app_id)
            .map(|v| v.clone());
        if let Some(volumes) = volumes {
            for (volume, path) in volumes {
                if !snapshot.resources.contains(&volume)
                    || self.physical_pvc_uids.get(&volume.name).as_deref() != Some(&volume.uid)
                {
                    return Err(ContainerRuntimeError::Conflict(
                        "fixture captured PVC was replaced".into(),
                    ));
                }
                self.physical_pvc_uids.remove(&volume.name);
                tokio::fs::remove_dir_all(path).await.map_err(|error| {
                    ContainerRuntimeError::ConfigurationError(format!(
                        "fixture destroy captured PVC data: {error}"
                    ))
                })?;
            }
        }
        Ok(())
    }
    // 其余 workspace 族方法走默认实现（resolve_workspace_path → Ok(None)，
    // get_container_app_dir 因此落到 `workspace_root/{app_id}`，测试用 tempdir 承接）；
    // 覆写 resize_app_storage（update 扩容链路断言需要记录与注入）与
    // workspace_volume_name / list_workspace_identifiers（storage env 分派断言）。
    async fn workspace_volume_name(
        &self,
        app_id: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<String> {
        self.volume_name_calls
            .entry(app_id.to_string())
            .or_default()
            .push(format!("{service_type:?}"));
        Ok(format!("vol-{app_id}"))
    }

    async fn list_workspace_identifiers(
        &self,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Vec<String>> {
        self.list_workspace_calls.fetch_add(1, Ordering::Relaxed);
        Ok(self
            .workspace_ids
            .get(&format!("{service_type:?}"))
            .map(|v| v.clone())
            .unwrap_or_default())
    }

    async fn destroy_app_pvc(&self, _app_id: &str) -> ContainerRuntimeResult<()> {
        self.destroy_pvc_calls.fetch_add(1, Ordering::Relaxed);
        if self.destroy_pvc_fails.load(Ordering::SeqCst) {
            return Err(ContainerRuntimeError::ConnectionError(
                "mock destroy_app_pvc failure".into(),
            ));
        }
        Ok(())
    }

    async fn capture_app_storage_resize(
        &self,
        context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<Option<shared_types::UserAppStorageResizeTarget>> {
        Ok(Some(shared_types::UserAppStorageResizeTarget {
            context: context.clone(),
            resource: shared_types::AppResourceIdentity {
                kind: shared_types::AppResourceKind::PersistentVolumeClaim,
                name: format!("test-pvc-{}", context.app_id),
                uid: format!("pvc-{}", context.lifecycle_id),
                resource_version: Some("1".into()),
            },
            current_size: "100Gi".into(),
        }))
    }

    async fn resize_app_storage_target(
        &self,
        target: &shared_types::UserAppStorageResizeTarget,
        new_size: &str,
    ) -> ContainerRuntimeResult<StorageResizeOutcome> {
        self.resize_app_storage(&target.context.app_id, new_size)
            .await
    }

    async fn resize_app_storage(
        &self,
        app_id: &str,
        new_size: &str,
    ) -> ContainerRuntimeResult<StorageResizeOutcome> {
        self.resize_calls
            .entry(app_id.to_string())
            .or_default()
            .push(new_size.to_string());
        if self.resize_fails.load(Ordering::SeqCst) {
            return Err(ContainerRuntimeError::ConnectionError(
                "mock resize_app_storage failure".into(),
            ));
        }
        Ok(self
            .resize_outcome
            .lock()
            .expect("resize_outcome lock")
            .clone()
            .unwrap_or_else(|| StorageResizeOutcome::Resized {
                from: "100Gi".into(),
                to: new_size.to_string(),
            }))
    }
}

struct MockOperationLease(Arc<AtomicBool>, String, ServiceType);
#[async_trait]
impl shared_types::AppOperationLease for MockOperationLease {
    fn receipt(&self) -> Option<shared_types::UserAppOperationLeaseReceipt> {
        let family = self.2;
        let prefix = if family == ServiceType::UserappBuilder {
            "builder"
        } else {
            "prod"
        };
        Some(shared_types::UserAppOperationLeaseReceipt::Kubernetes {
            service_type: family,
            namespace: "test".into(),
            name: format!("rcoder-operation-{prefix}-{}", self.1),
            uid: format!("lease-{}", self.1),
            resource_version: "1".into(),
            token: "test-operation".into(),
        })
    }
    async fn release(self: Box<Self>) -> Result<(), String> {
        self.0.store(false, Ordering::SeqCst);
        Ok(())
    }
}

struct ObservedWakeLease {
    inner: Box<dyn shared_types::AppOperationLease>,
    changed: Arc<tokio::sync::Notify>,
    revision: Arc<AtomicUsize>,
}
#[async_trait]
impl shared_types::AppOperationLease for ObservedWakeLease {
    fn receipt(&self) -> Option<shared_types::UserAppOperationLeaseReceipt> {
        self.inner.receipt()
    }
    async fn release(self: Box<Self>) -> Result<(), String> {
        self.inner.release().await?;
        self.revision.fetch_add(1, Ordering::SeqCst);
        self.changed.notify_waiters();
        Ok(())
    }
}

#[async_trait]
impl UserAppDeploymentRuntime for MockRuntime {
    async fn verify_recovered_volumes(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _scope: shared_types::UserAppOperationScope,
        volumes: &[shared_types::AppResourceIdentity],
    ) -> ContainerRuntimeResult<()> {
        for volume in volumes {
            if volume.kind != shared_types::AppResourceKind::PersistentVolumeClaim {
                return Err(ContainerRuntimeError::ConfigurationError(
                    "fixture requires a PVC witness".into(),
                ));
            }
            let Some(current) = self.physical_pvc_uids.get(&volume.name) else {
                return Err(ContainerRuntimeError::K8sError(format!(
                    "Verify recovered volume {}: 404 Not Found",
                    volume.name
                )));
            };
            if *current != volume.uid {
                return Err(ContainerRuntimeError::Conflict(
                    "Recovered workspace volume was replaced or is deleting".into(),
                ));
            }
        }
        Ok(())
    }
    async fn acquire_vacant_app_operation(
        &self,
        app_id: &str,
    ) -> ContainerRuntimeResult<Option<Box<dyn shared_types::AppOperationLease>>> {
        // This fixture's CAS acquisition never has a takeover branch.
        self.acquire_app_operation(app_id).await
    }
    async fn observe_app_operation_mutex(
        &self,
        app_id: &str,
        lifecycle_id: &str,
    ) -> ContainerRuntimeResult<container_runtime_api::AppOperationMutexObservation> {
        use container_runtime_api::{AppOperationMutexIdentity, AppOperationMutexObservation};
        self.wake_mutex_observation_calls
            .fetch_add(1, Ordering::SeqCst);
        if self.wake_mutex_use_default_observer.load(Ordering::SeqCst) {
            return DefaultAppMutexRuntime
                .observe_app_operation_mutex(app_id, lifecycle_id)
                .await;
        }
        if !self.lease_held.load(Ordering::SeqCst) {
            return Ok(AppOperationMutexObservation::Absent);
        }
        if !self.wake_mutex_observation_enabled.load(Ordering::SeqCst) {
            return Ok(AppOperationMutexObservation::Unconfirmed);
        }
        let identity = AppOperationMutexIdentity {
            namespace: "test".into(),
            name: format!("rcoder-operation-prod-{app_id}"),
            uid: format!("lease-{app_id}"),
            token: "test-operation".into(),
            resource_version: self.wake_mutex_revision.load(Ordering::SeqCst).to_string(),
            lifecycle_id: self
                .wake_mutex_holder_lifecycle
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| Some(lifecycle_id.into())),
        };
        Ok(if self.wake_mutex_expired.load(Ordering::SeqCst) {
            AppOperationMutexObservation::Expired(identity)
        } else {
            AppOperationMutexObservation::Occupied(identity)
        })
    }
    async fn acquire_observed_expired_app_operation(
        &self,
        app_id: &str,
        lifecycle_id: &str,
        observed: &container_runtime_api::AppOperationMutexIdentity,
    ) -> ContainerRuntimeResult<Option<Box<dyn shared_types::AppOperationLease>>> {
        let latest = self
            .observe_app_operation_mutex(app_id, lifecycle_id)
            .await?;
        if latest != container_runtime_api::AppOperationMutexObservation::Expired(observed.clone())
            || self
                .wake_mutex_expired
                .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return Err(ContainerRuntimeError::OperationInProgress(Box::new(
                shared_types::UserAppOperationInProgress {
                    app_id: app_id.into(),
                    service_type: ServiceType::Userapp,
                    resource_name: format!("rcoder-operation-prod-{app_id}"),
                    operation_id: None,
                },
            )));
        }
        self.wake_mutex_expired_takeovers
            .fetch_add(1, Ordering::SeqCst);
        self.wake_mutex_holder_lifecycle.lock().unwrap().take();
        self.lease_held.store(false, Ordering::SeqCst);
        self.wake_mutex_revision.fetch_add(1, Ordering::SeqCst);
        self.acquire_app_operation(app_id).await
    }
    async fn wait_app_operation_mutex_change(
        &self,
        app_id: &str,
        lifecycle_id: &str,
        observed: &container_runtime_api::AppOperationMutexIdentity,
        budget: Duration,
    ) -> ContainerRuntimeResult<container_runtime_api::AppOperationMutexObservation> {
        use container_runtime_api::AppOperationMutexObservation;
        let deadline = tokio::time::Instant::now() + budget;
        let changed = self.wake_mutex_changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let latest = self
            .observe_app_operation_mutex(app_id, lifecycle_id)
            .await?;
        if latest != AppOperationMutexObservation::Occupied(observed.clone()) {
            return Ok(latest);
        }
        self.wake_mutex_wait_entered.notify_one();
        match tokio::time::timeout_at(deadline, changed).await {
            Ok(()) => self.observe_app_operation_mutex(app_id, lifecycle_id).await,
            Err(_) => Ok(AppOperationMutexObservation::Unconfirmed),
        }
    }

    async fn app_runtime_configuration_uid(
        &self,
        app_id: &str,
    ) -> ContainerRuntimeResult<Option<String>> {
        let Some(_) = self.get_deployment_status(app_id).await? else {
            return Ok(None);
        };
        Ok(self
            .mutation_uid_override
            .lock()
            .unwrap()
            .clone()
            .or_else(|| {
                self.native_params.get(app_id).and_then(|params| {
                    params
                        .execution_context
                        .as_ref()
                        .map(|context| format!("test-{}", context.lifecycle_id))
                })
            })
            .or_else(|| {
                self.retained_params
                    .get(app_id)
                    .map(|configuration| format!("test-{}", configuration.0))
            }))
    }

    async fn retain_app_runtime_configuration(
        &self,
        app_id: &str,
        lifecycle_id: &str,
        _binding: Option<&shared_types::UserAppResourceBinding>,
    ) -> ContainerRuntimeResult<()> {
        self.retained_save_calls.fetch_add(1, Ordering::SeqCst);
        if self.retained_save_fails.load(Ordering::SeqCst) {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Injected retained configuration publication failure".into(),
            ));
        }
        if let Some(configuration) = self.retained_params.get(app_id)
            && configuration.0 != lifecycle_id
        {
            return Err(ContainerRuntimeError::Conflict(
                "Retained mock application lifecycle differs".into(),
            ));
        }
        if let Some(native) = self.native_params.get(app_id) {
            let mut params = native.value().clone();
            drop(native);
            if params
                .execution_context
                .as_ref()
                .map(|context| context.lifecycle_id.as_str())
                != Some(lifecycle_id)
            {
                return Err(ContainerRuntimeError::Conflict(
                    "Native mock application lifecycle differs".into(),
                ));
            }
            if let Some(actual) = self.native_image_ids.get(app_id) {
                params.image_override = Some(actual.clone());
            }
            self.retained_params
                .insert(app_id.to_owned(), (lifecycle_id.to_owned(), params));
        }
        Ok(())
    }

    async fn verify_committed_creation(
        &self,
        context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        if !self.deployments.contains_key(&context.app_id) {
            return Ok(None);
        }
        let Some(native) = self.native_params.get(&context.app_id) else {
            return Ok(None);
        };
        if native.execution_context.as_ref() != Some(context) {
            return Ok(None);
        }
        drop(native);
        self.retain_app_runtime_configuration(&context.app_id, &context.lifecycle_id, None)
            .await?;
        Ok(Some(ContainerBasicInfo {
            container_id: format!("test-{}", context.lifecycle_id),
            container_name: format!("userapp-{}", context.app_id),
            container_ip: "10.0.0.1".into(),
            project_id: context.app_id.clone(),
            internal_port: 0,
            external_port: 0,
            status: "Running".into(),
            created_at: chrono::Utc::now(),
            service_url: String::new(),
            workload_uid: None,
        }))
    }

    async fn discover_retained_app_storage(
        &self,
        app_id: &str,
        scope: shared_types::UserAppOperationScope,
    ) -> ContainerRuntimeResult<Option<shared_types::UserAppRetainedStorage>> {
        Ok(self
            .retained_storage
            .get(app_id)
            .filter(|value| value.scope == scope)
            .map(|value| value.clone()))
    }

    async fn retained_app_runtime_configuration(
        &self,
        app_id: &str,
        lifecycle_id: &str,
    ) -> ContainerRuntimeResult<Option<ContainerCreateParams>> {
        self.retained_load_calls.fetch_add(1, Ordering::SeqCst);
        if self.retained_load_fails.load(Ordering::SeqCst) {
            return Err(ContainerRuntimeError::ConnectionError(
                "Injected retained configuration read failure".into(),
            ));
        }
        if self.retained_unavailable.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let Some(configuration) = self.retained_params.get(app_id) else {
            return Ok(None);
        };
        if configuration.0 != lifecycle_id {
            return Err(ContainerRuntimeError::Conflict(
                "Retained mock application lifecycle differs".into(),
            ));
        }
        let mut params = configuration.1.clone();
        drop(configuration);
        params.execution_context = None;
        params.mutation_target = None;
        params.resource_binding = None;
        for environment in [&mut params.env, &mut params.secrets].into_iter().flatten() {
            for key in [
                "APP_DEPLOY_URL",
                "APP_RELEASE_ID",
                "APP_DEPLOY_SHA256",
                shared_types::APP_DEPLOY_OPERATION_ID,
            ] {
                environment.remove(key);
            }
        }
        Ok(Some(params))
    }

    async fn exec(
        &self,
        _app_id: &str,
        command: Vec<String>,
    ) -> ContainerRuntimeResult<container_runtime_api::ExecResult> {
        self.exec_commands.lock().unwrap().push(command);
        self.exec_replies.lock().unwrap().pop_front().unwrap_or(Err(
            ContainerRuntimeError::ConfigurationError("exec not supported by this runtime".into()),
        ))
    }

    async fn capture_app_configuration_target(
        &self,
        context: &shared_types::UserAppExecutionContext,
        generation: &str,
    ) -> ContainerRuntimeResult<shared_types::RuntimeConfigurationTarget> {
        assert!(
            self.lease_held.load(Ordering::SeqCst)
                || self.configuration_without_lease.load(Ordering::SeqCst)
        );
        let target = shared_types::RuntimeConfigurationTarget {
            physical_uid: format!("test-{}", context.lifecycle_id),
            deployment_generation: generation.into(),
        };
        self.configuration_targets
            .lock()
            .unwrap()
            .push(target.clone());
        Ok(target)
    }

    async fn exec_app_configuration_target(
        &self,
        context: &shared_types::UserAppExecutionContext,
        target: &shared_types::RuntimeConfigurationTarget,
        command: Vec<String>,
    ) -> ContainerRuntimeResult<container_runtime_api::ExecResult> {
        assert!(
            self.lease_held.load(Ordering::SeqCst)
                || self.configuration_without_lease.load(Ordering::SeqCst)
        );
        assert_eq!(
            target.physical_uid,
            format!("test-{}", context.lifecycle_id)
        );
        assert!(self.configuration_targets.lock().unwrap().contains(target));
        self.configuration_commands.lock().unwrap().push(command);
        self.configuration_replies
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| {
                ContainerRuntimeError::ConfigurationError(
                    "No scripted configuration response".into(),
                )
            })
    }

    async fn patch_app_policy_target(
        &self,
        target: &shared_types::UserAppMutationTarget,
        _policy: &shared_types::UserAppRuntimePolicy,
    ) -> ContainerRuntimeResult<()> {
        assert_eq!(
            target.resource.uid,
            format!("test-{}", target.context.lifecycle_id)
        );
        self.policy_calls.fetch_add(1, Ordering::SeqCst);
        // Docker policy is persisted by the coordinator, with no runtime writes.
        Ok(())
    }
    async fn update_env_configmap_if_version(
        &self,
        _app_id: &str,
        _env: &std::collections::HashMap<String, String>,
        _snapshot: &shared_types::AppEnvSnapshot,
    ) -> ContainerRuntimeResult<()> {
        match self.env_commit_failure.load(Ordering::SeqCst) {
            1 => Err(ContainerRuntimeError::Conflict(
                "env compare-and-swap rejected".into(),
            )),
            2 => Err(ContainerRuntimeError::ConnectionError(
                "env result uncertain".into(),
            )),
            _ => Ok(()),
        }
    }

    async fn release_app_operation_receipt(
        &self,
        context: &shared_types::UserAppExecutionContext,
        receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<()> {
        if let shared_types::UserAppOperationLeaseReceipt::Docker { .. } = receipt {
            // Docker 接入形态的守卫持文件锁、带 Docker 回执；文件锁由守卫自己释放，
            // 这里只需让出模拟租约，与真实 Docker 运行时的条件释放一致。
            self.lease_held.store(false, Ordering::SeqCst);
            return Ok(());
        }
        let expected = MockOperationLease(
            self.lease_held.clone(),
            context.app_id.clone(),
            ServiceType::Userapp,
        );
        if shared_types::AppOperationLease::receipt(&expected).as_ref() != Some(receipt) {
            return Err(ContainerRuntimeError::Conflict(
                "Lease receipt changed".into(),
            ));
        }
        self.lease_held.store(false, Ordering::SeqCst);
        Ok(())
    }

    async fn app_operation_receipt_holder_dead(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<bool> {
        Ok(!self.lease_held.load(Ordering::SeqCst))
    }

    async fn inspect_app_deletion(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _lease: Option<&shared_types::UserAppOperationLeaseReceipt>,
        _snapshot: &shared_types::AppDeletionSnapshot,
    ) -> ContainerRuntimeResult<shared_types::DeletionInspection> {
        self.deletion_inspection_calls
            .fetch_add(1, Ordering::SeqCst);
        self.deletion_inspection
            .lock()
            .map_err(|_| {
                ContainerRuntimeError::ConfigurationError(
                    "mock deletion inspection poisoned".into(),
                )
            })?
            .clone()
            .ok_or_else(|| {
                ContainerRuntimeError::ConfigurationError(
                    "mock deletion observation not configured".into(),
                )
            })
    }

    async fn acquire_builder_family_operation(
        &self,
        app_id: &str,
    ) -> ContainerRuntimeResult<Box<dyn shared_types::AppOperationLease>> {
        if self
            .lease_held
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(ContainerRuntimeError::OperationInProgress(Box::new(
                shared_types::UserAppOperationInProgress {
                    app_id: app_id.into(),
                    service_type: ServiceType::UserappBuilder,
                    resource_name: format!("rcoder-operation-builder-{app_id}"),
                    operation_id: None,
                },
            )));
        }
        Ok(Box::new(MockOperationLease(
            self.lease_held.clone(),
            app_id.into(),
            ServiceType::UserappBuilder,
        )))
    }

    async fn acquire_app_operation(
        &self,
        _app_id: &str,
    ) -> ContainerRuntimeResult<Option<Box<dyn shared_types::AppOperationLease>>> {
        self.lease_acquire_calls.fetch_add(1, Ordering::SeqCst);
        if self
            .lease_held
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            // 对齐真实 K8s 运行时：409 → OperationInProgress（等待语义判据）
            return Err(ContainerRuntimeError::OperationInProgress(Box::new(
                shared_types::UserAppOperationInProgress {
                    app_id: _app_id.into(),
                    service_type: ServiceType::Userapp,
                    resource_name: format!("rcoder-operation-prod-{_app_id}"),
                    operation_id: None,
                },
            )));
        }
        let started = self.lease_acquire_started.lock().unwrap().clone();
        let release = self.lease_acquire_release.lock().unwrap().clone();
        if let Some(started) = started {
            started.wait().await;
        }
        if let Some(release) = release {
            release.wait().await;
        }
        let lease: Box<dyn shared_types::AppOperationLease> = Box::new(MockOperationLease(
            self.lease_held.clone(),
            _app_id.into(),
            ServiceType::Userapp,
        ));
        if self.wake_mutex_observation_enabled.load(Ordering::SeqCst) {
            Ok(Some(Box::new(ObservedWakeLease {
                inner: lease,
                changed: self.wake_mutex_changed.clone(),
                revision: self.wake_mutex_revision.clone(),
            })))
        } else {
            Ok(Some(lease))
        }
    }

    async fn validate_app_operation_receipt(
        &self,
        context: &shared_types::UserAppExecutionContext,
        receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<bool> {
        self.lease_validation_calls.fetch_add(1, Ordering::SeqCst);
        if self.lease_validation_fails.load(Ordering::SeqCst) {
            return Err(ContainerRuntimeError::ConnectionError(
                "occupied holder lease observation endpoint unavailable".into(),
            ));
        }
        use shared_types::AppOperationLease as _;
        context
            .validate_identity(&context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        let family = *receipt.service_type();
        if !matches!(family, ServiceType::Userapp | ServiceType::UserappBuilder) {
            return Ok(false);
        }
        let expected =
            MockOperationLease(self.lease_held.clone(), context.app_id.clone(), family).receipt();
        Ok(self.lease_held.load(Ordering::SeqCst) && expected.as_ref() == Some(receipt))
    }

    async fn capture_app_deletion(
        &self,
        app_id: &str,
        expected: Option<&str>,
    ) -> ContainerRuntimeResult<shared_types::AppDeletionSnapshot> {
        let current = self.get_deployment_status(app_id).await?;
        if let Some(expected) = expected
            && current.as_ref().and_then(|s| s.resource_version.as_deref()) != Some(expected)
        {
            return Err(ContainerRuntimeError::Conflict(
                "deletion version changed".into(),
            ));
        }
        Ok(shared_types::AppDeletionSnapshot {
            app_id: app_id.into(),
            operation_id: "test-operation".into(),
            resources: self
                .recovered_pvc_volumes
                .get(app_id)
                .map(|v| v.iter().map(|(resource, _)| resource.clone()).collect())
                .unwrap_or_default(),
            directories: None,
        })
    }

    async fn delete_app_snapshot(
        &self,
        snapshot: &shared_types::AppDeletionSnapshot,
    ) -> ContainerRuntimeResult<()> {
        self.delete_deployment(&snapshot.app_id).await
    }
    async fn get_app_container_spec(
        &self,
        app_id: &str,
    ) -> ContainerRuntimeResult<ContainerSpecSnapshot> {
        Ok(self
            .specs
            .get(app_id)
            .map(|s| s.clone())
            .unwrap_or_default())
    }

    /// 未预置时无匹配资源；身份恢复测试可按实际观察顺序设置结果。
    async fn discover_application_identity(
        &self,
        app_id: &str,
    ) -> ContainerRuntimeResult<Option<shared_types::UserAppDiscoveredIdentity>> {
        shared_types::validate_identifier(app_id, "app_id")
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        self.discovery_calls.fetch_add(1, Ordering::SeqCst);
        self.discovery_replies
            .lock()
            .expect("discovery script lock")
            .pop_front()
            .unwrap_or(Ok(None))
    }

    async fn list_deployments(&self) -> ContainerRuntimeResult<Vec<DeploymentStatus>> {
        self.list_calls.fetch_add(1, Ordering::Relaxed);
        Ok(self
            .deployments
            .iter()
            .map(|entry| entry.value().clone())
            .collect())
    }

    async fn observe_app_pods(
        &self,
        app_id: &str,
        _target: &container_runtime_api::AppDeployTarget,
    ) -> ContainerRuntimeResult<Vec<container_runtime_api::PodObservation>> {
        if let Some(mut script) = self.pod_observations.get_mut(app_id) {
            if script.len() > 1 {
                return Ok(script.pop_front().expect("scripted observations"));
            }
            return Ok(script.front().cloned().unwrap_or_default());
        }
        Ok(Vec::new())
    }

    async fn get_deployment_status(
        &self,
        app_id: &str,
    ) -> ContainerRuntimeResult<Option<DeploymentStatus>> {
        let barrier = self.status_barrier.lock().expect("status barrier").clone();
        if let Some(barrier) = barrier {
            barrier.wait().await;
            barrier.wait().await;
        }
        // 注入的瞬时后端错误（模拟 API 抖动/网络瞬断），扣减后恢复
        let pending = self.status_fails.load(Ordering::SeqCst);
        if pending > 0 {
            self.status_fails.store(pending - 1, Ordering::SeqCst);
            return Err(ContainerRuntimeError::ConnectionError(
                "injected transient failure".to_string(),
            ));
        }
        // 优先查预置 deployments（activate/rollback 测试）；未预置 → None
        // （start/stop 路径得到 NotFound，相关清理路径容忍）
        Ok(self
            .deployments
            .get(app_id)
            .map(|entry| entry.value().clone()))
    }

    async fn capture_app_mutation_target(
        &self,
        context: &shared_types::UserAppExecutionContext,
        expected_resource_version: Option<&str>,
    ) -> ContainerRuntimeResult<shared_types::UserAppMutationTarget> {
        context
            .validate_identity(&context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        let status = self
            .get_deployment_status(&context.app_id)
            .await?
            .ok_or_else(|| ContainerRuntimeError::Conflict("Stop target missing".into()))?;
        if expected_resource_version
            .is_some_and(|value| status.resource_version.as_deref() != Some(value))
        {
            return Err(ContainerRuntimeError::Conflict(
                "Stop target version changed".into(),
            ));
        }
        Ok(shared_types::UserAppMutationTarget {
            context: context.clone(),
            resource: shared_types::AppResourceIdentity {
                kind: shared_types::AppResourceKind::Deployment,
                name: context.app_id.clone(),
                uid: self
                    .mutation_uid_override
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| format!("test-{}", context.lifecycle_id)),
                resource_version: status.resource_version,
            },
        })
    }

    async fn restart_app_target(
        &self,
        target: &shared_types::UserAppMutationTarget,
        image: Option<&str>,
    ) -> ContainerRuntimeResult<()> {
        self.restart_calls.fetch_add(1, Ordering::SeqCst);
        self.restart_images
            .lock()
            .unwrap()
            .push(image.map(str::to_string));
        self.start_app_target(target).await
    }

    async fn start_app_management_target(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<()> {
        self.management_start_calls.fetch_add(1, Ordering::SeqCst);
        self.start_app_target(target).await
    }

    async fn prepare_app_start_resources(
        &self,
        target: &shared_types::UserAppMutationTarget,
        resource_limits: Option<&shared_types::ServiceResourceLimits>,
        mut writes: Option<&mut dyn container_runtime_api::UserAppWakeWrites>,
    ) -> ContainerRuntimeResult<()> {
        if resource_limits.is_none() {
            return Ok(());
        }
        if self.prepare_resource_read_stalled.load(Ordering::SeqCst) {
            self.prepare_resource_read_entered.notify_one();
            std::future::pending::<()>().await;
        }
        if self.prepare_resource_rejected.load(Ordering::SeqCst) {
            return Err(ContainerRuntimeError::RequestRejected(
                shared_types::RuntimeRequestRejection {
                    status: 403,
                    message: "PVC expansion is forbidden by storage class".into(),
                },
            ));
        }
        if self
            .prepare_resource_preparation_failed
            .load(Ordering::SeqCst)
        {
            return Err(ContainerRuntimeError::PreparationFailed(
                shared_types::AppPreparationFailure {
                    message: "read PVC failed before resize patch".into(),
                },
            ));
        }
        if let Some(writes) = writes.as_deref_mut() {
            writes.before_write(&target.resource).await?;
        }
        if self.prepare_resource_unknown.load(Ordering::SeqCst) {
            return Err(ContainerRuntimeError::ConnectionError(
                "resource preparation reply was lost".into(),
            ));
        }
        if let Some(writes) = writes {
            writes.write_finished();
        }
        Ok(())
    }

    async fn start_app_target_with_image_and_resources(
        &self,
        target: &shared_types::UserAppMutationTarget,
        image: Option<&str>,
        resource_limits: Option<&shared_types::ServiceResourceLimits>,
    ) -> ContainerRuntimeResult<()> {
        self.start_resource_limits
            .lock()
            .unwrap()
            .push(resource_limits.cloned());
        if image.is_some() {
            self.restart_app_target(target, image).await
        } else {
            self.start_app_target(target).await
        }
    }

    async fn start_app_target_with_image_observed(
        &self,
        target: &shared_types::UserAppMutationTarget,
        image: Option<&str>,
        resource_limits: Option<&shared_types::ServiceResourceLimits>,
        writes: Option<&mut dyn container_runtime_api::UserAppWakeWrites>,
    ) -> ContainerRuntimeResult<shared_types::UserAppMutationTarget> {
        if self.start_preparation_failed.load(Ordering::SeqCst) {
            return Err(ContainerRuntimeError::PreparationFailed(
                shared_types::AppPreparationFailure {
                    message: "image pull failed before container replacement".into(),
                },
            ));
        }
        if let Some(writes) = writes {
            writes.before_write(&target.resource).await?;
        }
        self.start_resource_limits
            .lock()
            .unwrap()
            .push(resource_limits.cloned());
        if image.is_some() {
            self.restart_app_target(target, image).await?;
        } else {
            self.start_app_target(target).await?;
        }
        Ok(target.clone())
    }

    async fn refresh_app_wake_address(
        &self,
        _target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<()> {
        if self.wake_address_refresh_failed.load(Ordering::SeqCst) {
            return Err(ContainerRuntimeError::ConnectionError(
                "post-start Docker inspect failed".into(),
            ));
        }
        Ok(())
    }

    async fn start_app_target(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<()> {
        self.scale_calls.fetch_add(1, Ordering::SeqCst);
        match self.deployments.entry(target.context.app_id.clone()) {
            dashmap::mapref::entry::Entry::Occupied(mut entry) => {
                if entry.get().resource_version != target.resource.resource_version {
                    return Err(ContainerRuntimeError::Conflict(
                        "Start target version changed".into(),
                    ));
                }
                let (ready_replicas, phase) = if self.crash_on_start.load(Ordering::SeqCst) {
                    (1, "Error")
                } else if self.startup_fails_on_start.load(Ordering::SeqCst) {
                    (0, "Starting")
                } else {
                    (1, "Running")
                };
                let status = entry.get_mut();
                status.replicas = 1;
                status.ready_replicas = ready_replicas;
                status.phase = phase.into();
                status.wake_on_traffic = Some(true);
                self.status_fails.store(
                    self.post_activation_status_fails.load(Ordering::SeqCst),
                    Ordering::SeqCst,
                );
                if self.wake_start_reply_unknown.load(Ordering::SeqCst) {
                    return Err(ContainerRuntimeError::Timeout(
                        "original Start reply was lost after runtime acceptance".into(),
                    ));
                }
                Ok(())
            }
            dashmap::mapref::entry::Entry::Vacant(_) => Err(ContainerRuntimeError::Conflict(
                "Start target removed".into(),
            )),
        }
    }

    async fn stop_app_target(
        &self,
        target: &shared_types::UserAppMutationTarget,
        wake_on_traffic: bool,
    ) -> ContainerRuntimeResult<()> {
        self.scale_calls.fetch_add(1, Ordering::SeqCst);
        let failure = self.stop_failure_status.load(Ordering::SeqCst);
        if failure != 0 {
            if self.stop_raw_rejection.load(Ordering::SeqCst) {
                return Err(ContainerRuntimeError::RequestRejected(
                    shared_types::RuntimeRequestRejection {
                        status: failure as u16,
                        message: "Injected unsafe stop rejection label".into(),
                    },
                ));
            }
            if let Some(rejection) = shared_types::RuntimeRequestRejection::from_status(
                failure as u16,
                "Injected stop request rejection".into(),
            ) {
                return Err(ContainerRuntimeError::RequestRejected(rejection));
            }
            return Err(ContainerRuntimeError::ConnectionError(
                "Injected uncertain stop result".into(),
            ));
        }
        // One entry guard models the runtime's conditional atomic stop commit.
        match self.deployments.entry(target.context.app_id.clone()) {
            dashmap::mapref::entry::Entry::Occupied(mut entry) => {
                if entry.get().resource_version != target.resource.resource_version {
                    return Err(ContainerRuntimeError::Conflict(
                        "Stop target version changed".into(),
                    ));
                }
                let status = entry.get_mut();
                status.replicas = 0;
                status.ready_replicas = 0;
                status.phase = "Stopped".into();
                status.wake_on_traffic = Some(wake_on_traffic);
                self.status_fails.store(
                    self.post_stop_status_fails.load(Ordering::SeqCst),
                    Ordering::SeqCst,
                );
                Ok(())
            }
            dashmap::mapref::entry::Entry::Vacant(_) => Err(ContainerRuntimeError::Conflict(
                "Stop target removed".into(),
            )),
        }
    }

    async fn scale_deployment(&self, app_id: &str, replicas: i32) -> ContainerRuntimeResult<()> {
        self.scale_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(mut entry) = self.deployments.get_mut(app_id) {
            let status = entry.value_mut();
            status.replicas = replicas;
            status.ready_replicas = replicas.max(0);
            status.phase = if replicas == 0 {
                "Stopped"
            } else if self.crash_on_start.load(Ordering::SeqCst) {
                // 注入"启动即崩"：start_app 后 phase=Error，部署段等待器
                //（wait_deploy_stage）首个轮询即失败（无竞态地构造失败场景）。
                "Error"
            } else {
                "Running"
            }
            .into();
        }
        Ok(())
    }

    async fn delete_deployment(&self, app_id: &str) -> ContainerRuntimeResult<()> {
        self.delete_calls.fetch_add(1, Ordering::SeqCst);
        if self.delete_fails.load(Ordering::SeqCst) {
            Err(ContainerRuntimeError::DockerError(
                "mock delete_deployment failure".into(),
            ))
        } else {
            // 与真实后端一致：删除后 status 查询 NotFound（purge 分支的
            // ensure_app_deleted 依赖此移除 deployments 条目的行为）
            self.deployments.remove(app_id);
            Ok(())
        }
    }

    async fn create_deployment(
        &self,
        params: ContainerCreateParams,
    ) -> ContainerRuntimeResult<ContainerBasicInfo> {
        self.create_calls.fetch_add(1, Ordering::SeqCst);
        let started = self.create_started.lock().unwrap().clone();
        let release = self.create_release.lock().unwrap().clone();
        if let Some(started) = started {
            started.wait().await;
        }
        if let Some(release) = release {
            release.wait().await;
        }
        if let Some((stage, definitive)) = *self
            .create_abort
            .lock()
            .expect("create_abort injection lock")
        {
            let source = if definitive {
                ContainerRuntimeError::Conflict("mock claim rejected".into())
            } else {
                ContainerRuntimeError::Timeout("mock claim outcome pending".into())
            };
            return Err(ContainerRuntimeError::CreationAborted {
                progress: container_runtime_api::CreationProgress {
                    failed_at: stage,
                    definitive_rejection: definitive,
                    retained_idempotent_resources: vec![
                        "workspace pvc ensured: rcoder-app-abort-workspace".into(),
                        "storage-claim annotations may persist".into(),
                    ],
                },
                source: Box::new(source),
            });
        }
        if self.create_fails.load(Ordering::SeqCst) {
            return Err(ContainerRuntimeError::ContainerCreationError(
                "mock create_deployment failure".into(),
            ));
        }
        let project_id = params.project_id.clone().unwrap_or_default();
        let recovered_volumes = self
            .recovered_pvc_volumes
            .get(&project_id)
            .map(|v| v.clone());
        if let Some(volumes) = recovered_volumes {
            for (volume, path) in volumes {
                self.physical_pvc_uids
                    .entry(volume.name)
                    .or_insert_with(|| uuid::Uuid::new_v4().to_string());
                tokio::fs::create_dir_all(path).await.map_err(|error| {
                    ContainerRuntimeError::ConfigurationError(format!(
                        "fixture create PVC data: {error}"
                    ))
                })?;
            }
            self.specs.insert(
                project_id.clone(),
                ContainerSpecSnapshot {
                    env: params.env.clone(),
                    ..Default::default()
                },
            );
            self.deployments.insert(
                project_id.clone(),
                DeploymentStatus {
                    app_id: project_id.clone(),
                    lifecycle_id: params
                        .execution_context
                        .as_ref()
                        .map(|c| c.lifecycle_id.clone()),
                    replicas: 1,
                    ready_replicas: 1,
                    phase: "Running".into(),
                    pod_ip: Some("127.0.0.1".into()),
                    ..Default::default()
                },
            );
        }
        // 捕获参数调用历史（首次创建的 ports/env 断言用）
        self.create_params_history
            .entry(project_id.clone())
            .or_default()
            .push(params.clone());
        self.native_params
            .insert(project_id.clone(), params.clone());
        if let Some(context) = &params.execution_context
            && !self.create_retention_fails.load(Ordering::SeqCst)
        {
            self.retained_params.insert(
                project_id.clone(),
                (context.lifecycle_id.clone(), params.clone()),
            );
        }
        // 登记 deployments（后续 get_app/update 流程的 fetch_runtime_status 需要）
        self.deployments
            .entry(project_id.clone())
            .or_insert_with(|| DeploymentStatus {
                app_id: project_id.clone(),
                replicas: 1,
                ready_replicas: 1,
                phase: "Running".into(),
                ..Default::default()
            });
        if self.create_retention_fails.load(Ordering::SeqCst) {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Injected post-start retained configuration publication failure".into(),
            ));
        }
        Ok(ContainerBasicInfo {
            container_id: "mock-container-id".into(),
            container_name: format!("userapp-{project_id}"),
            container_ip: "10.0.0.1".into(),
            internal_port: 0,
            external_port: 0,
            project_id,
            status: "running".into(),
            created_at: chrono::Utc::now(),
            service_url: String::new(),
            workload_uid: None,
        })
    }

    async fn patch_deployment(
        &self,
        params: ContainerCreateParams,
    ) -> ContainerRuntimeResult<ContainerBasicInfo> {
        if self.patch_preparation_fails.load(Ordering::SeqCst) {
            return Err(ContainerRuntimeError::PreparationFailed(
                shared_types::AppPreparationFailure {
                    message: "image preparation failed".into(),
                },
            ));
        }
        // update_app 路径：与 create 同构（不注入失败；登记 deployments 供 get_app）
        self.create_deployment(params).await
    }
}

/// 直构造 AppService（绕过 `new` 的 HostPathResolver/K8s 前置校验副作用），
/// Docker 模式 + 指定 workspace_root（测试 tempdir）。
pub(crate) async fn test_service(workspace_root: &Path, runtime: Arc<MockRuntime>) -> AppService {
    test_service_with_store(workspace_root, runtime).await.0
}

pub(crate) async fn test_service_with_store(
    workspace_root: &Path,
    runtime: Arc<MockRuntime>,
) -> (
    AppService,
    Arc<rcoder_storage::userapp_lifecycle::TursoUserAppStore>,
) {
    test_service_with_wake_timeout(workspace_root, runtime, Duration::from_secs(300)).await
}

/// 指定唤醒预算的测试服务：入口等待、唤醒超时这类用例需要短预算。
pub(crate) async fn test_service_with_wake_timeout(
    workspace_root: &Path,
    runtime: Arc<MockRuntime>,
    wake_timeout: Duration,
) -> (
    AppService,
    Arc<rcoder_storage::userapp_lifecycle::TursoUserAppStore>,
) {
    tokio::fs::create_dir_all(workspace_root)
        .await
        .expect("test workspace");
    // Turso 实例独占目录：同一 workspace_root 下多个 service 测试实例各用
    // 独立子目录（release 文件锁仍在 workspace_root 共享——见
    // independent_services_share_application_file_lock）。
    let metadata_dir = workspace_root.join(format!("metadata-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&metadata_dir)
        .await
        .expect("metadata directory");
    let store = rcoder_storage::userapp_lifecycle::TursoUserAppStore::open_exclusive(
        &metadata_dir.join("userapp.turso.db"),
    )
    .await
    .expect("Turso metadata store");
    let config = AppManagerConfig {
        workspace_root: Some(workspace_root.to_string_lossy().into_owned()),
        operation_lock_root: workspace_root.to_string_lossy().into_owned(),
        access_mode: AppAccessMode::Docker,
        ..AppManagerConfig::default()
    };
    let store = Arc::new(store);
    let service = AppService {
        operation_flight: Arc::default(),
        file_credentials: std::sync::OnceLock::new(),
        config,
        runtime: runtime as Arc<dyn UserAppRuntime>,
        activity: Arc::new(AppActivityRegistry::new(wake_timeout)),
        pingora: None,
        pingora_ports: DashMap::new(),
        release_locks: DashMap::new(),
        metadata: crate::runtime::metadata::AppMetadataStore::new(store.clone()),
        dev_cleanup: std::sync::RwLock::new(None),
        dev_locator: std::sync::RwLock::new(None),
        builder_recovery: std::sync::RwLock::new(None),
        readiness_reader: std::sync::RwLock::new(None),
        dbx_prober: std::sync::RwLock::new(None),
        deploy_list_cache: tokio::sync::Mutex::new(None),
    };
    (service, store)
}

/// deploy-host 特性下，运行容器 file-server 的地址经 published 注册表解析：测试夹具里的
/// 运行容器实例按 Direct 形态登记（拨 `{实例 IP}:{端口}`，与非 deploy-host 构建同址）。
/// 登记留在测试进程内、不单独注销（nextest 每个用例独立进程）。
pub(crate) fn register_prod_entry_direct(app_id: &str, instance_ip: &str) {
    #[cfg(feature = "deploy-host")]
    {
        let name = shared_types::app_runtime_container_name(app_id);
        let host: std::net::IpAddr = instance_ip
            .parse()
            .expect("instance IP must be a valid address");
        shared_types::published::register_direct(&name, host);
    }
    #[cfg(not(feature = "deploy-host"))]
    let _ = (app_id, instance_ip);
}

/// 合法 schema_version=1 release lock（build_container_params 的 inject_release_identity
/// 需要 code/release.lock.toml；service/app_params 测试共享）。
pub(crate) fn release_lock() -> &'static str {
    r#"
schema_version = 1
release_id = "release-1"
workspace_name = "smoke"
minimum_app_cli_version = "0.1.0"
runtime_image_digest = "registry.example/app-runtime:0.1.140"

[pingap]
mode = "managed"
version = "0.14.1"
commit = "abc123"

[[services]]
service_id = "backend"
name = "Backend"
dir = "backend"
type = "go"
kind = "web"
enabled = true
port = 4100
logs = []

[services.run]
command = ["./server"]
migrate = []
depends_on = []
shutdown_timeout_seconds = 30

[services.health]

[services.proxy]
path = "/"
strip_prefix = false
plugins = []
upstream_includes = []

[services.env]
"#
}

/// 可控假 [`shared_types::UserappDevCleanup`]：记录 cleanup 调用，可注入失败
/// （purge_app 的 dev 回收链路断言用；注入方式同 dev_locator——测试直写
/// `service.dev_cleanup` 的 RwLock）。
#[derive(Default)]
pub(crate) struct StubDevCleanup {
    pub calls: Arc<AtomicUsize>,
    pub fails: Arc<AtomicBool>,
}

#[async_trait]
impl shared_types::UserappDevCleanup for StubDevCleanup {
    async fn capture_with_lease(
        &self,
        app_id: &str,
        lease: Box<dyn shared_types::AppOperationLease>,
    ) -> Result<Box<dyn shared_types::UserappDevDeletion>, String> {
        let captured = self.capture(app_id).await;
        lease.release().await?;
        captured
    }

    async fn capture(
        &self,
        app_id: &str,
    ) -> Result<Box<dyn shared_types::UserappDevDeletion>, String> {
        Ok(Box::new(StubDevDeletion {
            app_id: app_id.into(),
            calls: self.calls.clone(),
            fails: self.fails.clone(),
        }))
    }

    async fn inspect_captured(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _receipt: &shared_types::UserappDevDeletionReceipt,
    ) -> Result<shared_types::DeletionInspection, String> {
        Ok(shared_types::DeletionInspection::ConfirmedQuiescent {
            remaining_resources: Vec::new(),
        })
    }
}
struct StubDevDeletion {
    app_id: String,
    calls: Arc<AtomicUsize>,
    fails: Arc<AtomicBool>,
}
#[async_trait]
impl shared_types::UserappDevDeletion for StubDevDeletion {
    fn receipt(&self) -> shared_types::UserappDevDeletionReceipt {
        dev_deletion_receipt(&self.app_id)
    }

    async fn cleanup(self: Box<Self>) -> Result<(), String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fails.load(Ordering::SeqCst) {
            Err("mock dev cleanup failure".into())
        } else {
            Ok(())
        }
    }
}

pub(crate) fn dev_deletion_receipt(app_id: &str) -> shared_types::UserappDevDeletionReceipt {
    shared_types::UserappDevDeletionReceipt {
        runtime: shared_types::BuilderDeletionSnapshot {
            resource_binding: None,
            app_id: app_id.into(),
            operation_id: "fixture-builder-deletion".into(),
            resources: vec![shared_types::AppResourceIdentity {
                kind: shared_types::AppResourceKind::Container,
                name: format!("rcoder-app-builder-{app_id}"),
                uid: "fixture-builder-uid".into(),
                resource_version: None,
            }],
            docker_bind_cleanup: false,
        },
        registry: Some(shared_types::BuilderRegistryIdentity {
            generation: "fixture-project-generation".into(),
            container_id: "fixture-builder-uid".into(),
        }),
        lease: None,
        collaborators: Vec::new(),
        directories: None,
    }
}

/// Storage-only fixture: all resource inventories were empty. Exercise the same
/// confirmed-stage protocol without running a container engine.
pub(crate) async fn complete_empty_deletion_fixture(mut operation: crate::service::OwnedOperation) {
    use shared_types::UserAppDeletionStage as Stage;
    let context = operation.execution_context();
    let app_id = context.app_id.clone();
    let mut checkpoint = shared_types::UserAppDeletionCheckpoint {
        schema_version: 1,
        stage: Stage::Captured,
        context,
        kind: shared_types::UserAppOperationKind::DeleteApplication,
        production: shared_types::AppDeletionSnapshot {
            app_id: app_id.clone(),
            operation_id: "empty-production".into(),
            resources: vec![],
            directories: None,
        },
        development: Some(shared_types::UserappDevDeletionReceipt {
            runtime: shared_types::BuilderDeletionSnapshot {
                resource_binding: None,
                app_id,
                operation_id: "empty-development".into(),
                resources: vec![],
                docker_bind_cleanup: false,
            },
            registry: None,
            lease: None,
            collaborators: Vec::new(),
            directories: None,
        }),
        resume: None,
    };
    operation
        .checkpoint(
            "resources_captured",
            serde_json::to_value(&checkpoint).expect("fixture checkpoint"),
        )
        .await
        .expect("captured");
    for stage in [
        Stage::ComputeRemoved,
        Stage::ProductionStorageRemoved,
        Stage::DevelopmentRemoved,
    ] {
        operation
            .deletion_progress(&mut checkpoint, stage)
            .await
            .expect("confirmed empty resource boundary");
    }
    operation
        .succeed()
        .await
        .expect("fixture deletion completion");
}

// 豁免仅限测试 helper：edition-2024 env 变异是 unsafe；同值重复 set 对并行测试无害
// （与 lifecycle/start.rs 的 with_runtime_image_env 同款约定）。
#[allow(unsafe_code)]
pub(crate) fn restart_image_env() {
    unsafe {
        std::env::set_var(
            "RCODER_RUNTIME_IMAGE_DIGEST",
            "registry.test/app-runtime:ut",
        );
    }
}

/// 清掉平台镜像 env，让用例回到"未配置平台镜像"的前提。
///
/// `restart_image_env()` 是 `set_var` 且**永不清除**，而环境变量是进程级的：
/// 任何先跑过的用例都会把它泄漏给后续用例。配了平台镜像时
/// `start_app_target_with_image` 的默认实现会转调 `restart_app_target`
/// （换镜像必须重启，见 runtime_trait.rs 的文档），于是"纯 start 用例"
/// 的 `restart_calls == 0` 断言随用例顺序随机失败。
/// 需要"无平台镜像"前提的用例在开头调它，与执行顺序解耦。
#[allow(unsafe_code)]
pub(crate) fn clear_runtime_image_env() {
    unsafe {
        std::env::remove_var("RCODER_RUNTIME_IMAGE_DIGEST");
    }
}

/// pg-command 成功信封（容器侧 HttpResult 形态）。
pub(crate) fn pg_ok(exit_code: i64, stdout: &str, stderr: &str) -> serde_json::Value {
    serde_json::json!({
        "success": true,
        "code": "0000",
        "message": "Operation successful",
        "data": {"exit_code": exit_code, "stdout": stdout, "stderr": stderr},
    })
}

/// pg-command 失败信封（容器域约定：HTTP 200 + success=false）。
pub(crate) fn pg_envelope_error(code: &str, message: &str) -> serde_json::Value {
    serde_json::json!({"success": false, "code": code, "message": message, "data": null})
}

/// 容器内 `POST /api/v1/userapp/pg-command` 的替身：按调用顺序弹出脚本化响应，
/// 记录每个请求体（断言命令类型与载荷）。基址经
/// [`crate::runtime::db::set_pg_command_base_override`] 注入通道。
pub(crate) struct PgCommandFixture {
    scripted: Arc<std::sync::Mutex<std::collections::VecDeque<serde_json::Value>>>,
    pub requests: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    receipts: Arc<std::sync::Mutex<std::collections::HashMap<String, serde_json::Value>>>,
    instance_id: Arc<std::sync::Mutex<String>>,
    server: tokio::task::JoinHandle<()>,
}

impl PgCommandFixture {
    pub(crate) async fn start() -> Self {
        use axum::{
            Json, Router,
            routing::{get, post},
        };
        let scripted = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let receipts = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let instance_id = Arc::new(std::sync::Mutex::new("fixture-instance".to_owned()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind pg-command fixture");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        let scripted_for_route = scripted.clone();
        let requests_for_route = requests.clone();
        let receipts_for_route = receipts.clone();
        let instance_for_post = instance_id.clone();
        let instance_for_get = instance_id.clone();
        let receipts_for_get = receipts.clone();
        let router = Router::new()
            .route(
                "/api/v1/userapp/pg-command",
                post(move |Json(body): Json<serde_json::Value>| {
                    let scripted = scripted_for_route.clone();
                    let requests = requests_for_route.clone();
                    let receipts = receipts_for_route.clone();
                    let instance_id = instance_for_post.clone();
                    async move {
                        requests.lock().unwrap().push(body.clone());
                        let response = match scripted.lock().unwrap().pop_front() {
                            Some(response) => response,
                            None => pg_envelope_error(
                                "ERR_INTERNAL_SERVER_ERROR",
                                "pg-command fixture has no scripted response",
                            ),
                        };
                        if let Some(command_id) = body["command_id"].as_str() {
                            let now = chrono::Utc::now().timestamp_millis();
                            let state = if response["success"].as_bool() == Some(true) {
                                "succeeded"
                            } else {
                                "outcome_unknown"
                            };
                            let receipt = serde_json::json!({
                                "command_id": command_id,
                                "instance_id": instance_id.lock().unwrap().clone(),
                                "state": state,
                                "started_at_unix_ms": now,
                                "finished_at_unix_ms": now,
                                "exit_code": response["data"]["exit_code"].as_i64(),
                                "stderr": response["data"]["stderr"].as_str(),
                            });
                            receipts
                                .lock()
                                .unwrap()
                                .insert(command_id.to_owned(), receipt);
                        }
                        Json(response)
                    }
                }),
            )
            .route(
                "/api/v1/userapp/pg-command/instance",
                get(move || {
                    let instance_id = instance_for_get.clone();
                    async move {
                        Json(serde_json::json!({
                            "success": true,
                            "code": "0000",
                            "data": {
                                "instance_id": instance_id.lock().unwrap().clone(),
                                "protocol_version": 2,
                            }
                        }))
                    }
                }),
            )
            .route(
                "/api/v1/userapp/pg-command/receipt/{command_id}",
                get(
                    move |axum::extract::Path(command_id): axum::extract::Path<String>| {
                        let receipts = receipts_for_get.clone();
                        async move {
                            let receipt = receipts.lock().unwrap().get(&command_id).cloned();
                            Json(serde_json::json!({
                                "success": true,
                                "code": "0000",
                                "data": receipt,
                            }))
                        }
                    },
                ),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve pg-command fixture");
        });
        crate::runtime::db::set_pg_command_base_override(Some(base.clone()));
        Self {
            scripted,
            requests,
            receipts,
            instance_id,
            server,
        }
    }

    pub(crate) fn push(&self, response: serde_json::Value) {
        self.scripted.lock().unwrap().push_back(response);
    }

    /// 测试核验“原实例已更换”或“回执仍 Running”。
    pub(crate) fn set_instance_id(&self, instance_id: &str) {
        *self.instance_id.lock().unwrap() = instance_id.to_owned();
    }

    pub(crate) fn set_receipt_state(&self, command_id: &str, state: &str) {
        let now = chrono::Utc::now().timestamp_millis();
        let receipt = serde_json::json!({
            "command_id": command_id,
            "instance_id": self.instance_id.lock().unwrap().clone(),
            "state": state,
            "started_at_unix_ms": now - 1_000,
            "finished_at_unix_ms": if state == "running" { serde_json::Value::Null } else { serde_json::json!(now) },
            "exit_code": if state == "running" { serde_json::Value::Null } else { serde_json::json!(0) },
            "stderr": serde_json::Value::Null,
        });
        self.receipts
            .lock()
            .unwrap()
            .insert(command_id.to_owned(), receipt);
    }

    /// 已收到的命令类型（`command.op`），按调用顺序。
    pub(crate) fn ops(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|body| {
                body["command"]["op"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect()
    }

    pub(crate) fn bodies(&self) -> Vec<serde_json::Value> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for PgCommandFixture {
    fn drop(&mut self) {
        crate::runtime::db::set_pg_command_base_override(None);
        self.server.abort();
    }
}
