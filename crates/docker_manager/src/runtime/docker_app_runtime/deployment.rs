use super::*;

#[async_trait]
impl UserAppDeploymentRuntime for DockerRuntime {
    async fn app_runtime_configuration_uid(
        &self,
        app_id: &str,
    ) -> ContainerRuntimeResult<Option<String>> {
        shared_types::validate_identifier(app_id, "app_id")
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        match self
            .inner
            .get_docker_client()
            .inspect_container(&app_deployment_name(app_id), None)
            .await
        {
            Ok(inspect) => inspect
                .id
                .filter(|uid| !uid.is_empty())
                .map(Some)
                .ok_or_else(|| {
                    ContainerRuntimeError::DockerError(
                        "Application configuration source has no physical identity".into(),
                    )
                }),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(None),
            Err(error) => Err(ContainerRuntimeError::DockerError(format!(
                "Inspect application configuration source: {error}"
            ))),
        }
    }

    async fn retain_app_runtime_configuration(
        &self,
        app_id: &str,
        lifecycle_id: &str,
        binding: Option<&shared_types::UserAppResourceBinding>,
    ) -> ContainerRuntimeResult<()> {
        self.retain_app_configuration(app_id, lifecycle_id, binding)
            .await
    }

    async fn retained_app_runtime_configuration(
        &self,
        app_id: &str,
        lifecycle_id: &str,
    ) -> ContainerRuntimeResult<Option<ContainerCreateParams>> {
        self.load_retained_app_configuration(app_id, lifecycle_id)
            .await
    }

    async fn observe_userapp_readiness(
        &self,
        app_id: &str,
        stage: shared_types::UserappStage,
    ) -> ContainerRuntimeResult<container_runtime_api::UserAppRuntimeReadiness> {
        self.inspect_readiness(app_id, stage).await
    }

    async fn exec_userapp_readiness(
        &self,
        target: &container_runtime_api::UserAppReadinessTarget,
    ) -> ContainerRuntimeResult<Option<container_runtime_api::ExecResult>> {
        self.exec_readiness(target).await
    }

    async fn exec_userapp_dbx_readiness(
        &self,
        target: &container_runtime_api::UserAppReadinessTarget,
    ) -> ContainerRuntimeResult<Option<container_runtime_api::ExecResult>> {
        self.exec_dbx_readiness(target).await
    }

    async fn cleanup_builder_restart_archive(
        &self,
        template: &shared_types::BuilderRestartTemplate,
    ) -> ContainerRuntimeResult<()> {
        self.remove_builder_restart_archive(template).await
    }

    async fn list_builder_creation_receipt_contexts(
        &self,
    ) -> ContainerRuntimeResult<Vec<shared_types::UserAppExecutionContext>> {
        crate::runtime::docker_compute_receipt::list_builder_creation_receipt_contexts().await
    }

    async fn cleanup_builder_creation_receipts(
        &self,
        context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<()> {
        crate::runtime::docker_compute_receipt::cleanup_builder_creation_receipt_files(context)
            .await
    }

    async fn cleanup_compute_receipt_files(
        &self,
        context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<()> {
        crate::runtime::docker_compute_receipt::cleanup_compute_receipt_files(context).await
    }

    async fn capture_app_adoption(
        &self,
        context: &shared_types::UserAppExecutionContext,
        expected_uid: &str,
    ) -> ContainerRuntimeResult<Option<shared_types::AppAdoptionTarget>> {
        context
            .validate_identity(&context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        if expected_uid.is_empty() || expected_uid.len() > 128 {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Expected resource UID is required".into(),
            ));
        }
        let name = app_deployment_name(&context.app_id);
        let inspect = match self
            .inner
            .get_docker_client()
            .inspect_container(&name, None)
            .await
        {
            Ok(inspect) => inspect,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => return Ok(None),
            Err(error) => {
                return Err(ContainerRuntimeError::DockerError(format!(
                    "Inspect adoption candidate: {error}"
                )));
            }
        };
        let uid = inspect.id.clone().unwrap_or_default();
        if uid.is_empty() || uid != expected_uid {
            return Ok(None);
        }
        let labels = inspect
            .config
            .as_ref()
            .and_then(|config| config.labels.clone())
            .unwrap_or_default();
        // Family identity: the platform app label or a previous rcoder.io
        // identity label. A foreign container is never adopted; an OLDER
        // lifecycle's values are acceptable — rebinding is the point.
        let family = labels.get("managed-by").map(String::as_str) == Some("rcoder-app-manager")
            || labels.contains_key("rcoder.io/application-id");
        if !family {
            return Ok(None);
        }
        if let Some(application) = labels.get("rcoder.io/application-id")
            && application != &context.app_id
        {
            return Ok(None);
        }
        let volumes = crate::runtime::docker_builder_restart::bind_witness(&inspect)?;
        Ok(Some(shared_types::AppAdoptionTarget {
            context: context.clone(),
            resource: shared_types::AppResourceIdentity {
                kind: shared_types::AppResourceKind::Container,
                name,
                uid,
                resource_version: None,
            },
            volumes,
        }))
    }

    async fn bind_app_adoption(
        &self,
        _target: &shared_types::AppAdoptionTarget,
    ) -> ContainerRuntimeResult<()> {
        // Docker container labels are immutable after creation. Registration
        // for an adopted application container is the caller's durable store
        // binding; no container is recreated or restarted here.
        Ok(())
    }

    async fn adopted_app_physical_uid(
        &self,
        context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<Option<String>> {
        context
            .validate_identity(&context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        let name = app_deployment_name(&context.app_id);
        match self
            .inner
            .get_docker_client()
            .inspect_container(&name, None)
            .await
        {
            Ok(inspect) => Ok(inspect.id.filter(|id| !id.is_empty())),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(None),
            Err(error) => Err(ContainerRuntimeError::DockerError(format!(
                "Inspect application physical UID: {error}"
            ))),
        }
    }

    async fn capture_bound_app_control(
        &self,
        context: &shared_types::UserAppExecutionContext,
        binding: &shared_types::UserAppResourceBinding,
    ) -> ContainerRuntimeResult<shared_types::UserAppMutationTarget> {
        context
            .validate_identity(&context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        binding
            .validate(context, &binding.physical_uid)
            .map_err(ContainerRuntimeError::Conflict)?;
        let name = app_deployment_name(&context.app_id);
        let inspect = self
            .inner
            .get_docker_client()
            .inspect_container(&name, None)
            .await
            .map_err(|error| {
                ContainerRuntimeError::DockerError(format!(
                    "Inspect bound application target: {error}"
                ))
            })?;
        let uid = inspect.id.clone().unwrap_or_default();
        if uid.is_empty() || uid != binding.physical_uid {
            return Err(ContainerRuntimeError::Conflict(
                "Bound application container was replaced".into(),
            ));
        }
        Ok(shared_types::UserAppMutationTarget {
            context: context.clone(),
            resource: shared_types::AppResourceIdentity {
                kind: shared_types::AppResourceKind::Container,
                name,
                uid,
                resource_version: None,
            },
        })
    }

    async fn verify_recovered_volumes(
        &self,
        _context: &shared_types::UserAppExecutionContext,
        _scope: shared_types::UserAppOperationScope,
        volumes: &[shared_types::AppResourceIdentity],
    ) -> ContainerRuntimeResult<()> {
        Self::verify_recovered_host_volumes(volumes)
    }

    async fn verify_committed_creation(
        &self,
        context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        context
            .validate_identity(&context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        let name = app_deployment_name(&context.app_id);
        let inspect = match self
            .inner
            .get_docker_client()
            .inspect_container(&name, None)
            .await
        {
            Ok(inspect) => inspect,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => return Ok(None),
            Err(error) => {
                return Err(ContainerRuntimeError::DockerError(format!(
                    "Inspect committed creation: {error}"
                )));
            }
        };
        if !inspect
            .config
            .as_ref()
            .and_then(|config| config.labels.as_ref())
            .is_some_and(|labels| {
                let metadata = labels.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                context.validate_operation_metadata(&metadata).is_ok()
            })
        {
            // A foreign or unstamped identity is never adopted here; callers
            // keep their AlreadyExists conflict.
            return Ok(None);
        }
        // A prior create may have committed before its snapshot publication
        // failed. Retrying the original operation repairs that publication from
        // the verified physical configuration, without issuing another create.
        self.retain_app_configuration(&context.app_id, &context.lifecycle_id, None)
            .await?;
        let preferred = inspect
            .host_config
            .as_ref()
            .and_then(|config| config.network_mode.as_deref());
        let address = extract_container_ip(&inspect, preferred);
        Ok(Some(ContainerBasicInfo {
            container_id: inspect.id.clone().unwrap_or_default(),
            container_name: name.clone(),
            container_ip: address,
            internal_port: 0,
            external_port: 0,
            project_id: context.app_id.clone(),
            status: "Starting".to_string(),
            created_at: chrono::Utc::now(),
            service_url: String::new(),
            workload_uid: None,
        }))
    }

    async fn discover_application_identity(
        &self,
        app_id: &str,
    ) -> ContainerRuntimeResult<Option<shared_types::UserAppDiscoveredIdentity>> {
        use shared_types::{ServiceType, UserAppOperationScope};
        shared_types::validate_identifier(app_id, "app_id")
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        let builder_name = crate::utils::DockerUtils::generate_container_name(
            ServiceType::UserappBuilder.container_prefix(),
            app_id,
        )
        .map_err(ContainerRuntimeError::ConfigurationError)?;
        let mut found = None;
        for (scope, name) in [
            (UserAppOperationScope::Dev, builder_name),
            (UserAppOperationScope::Prod, app_deployment_name(app_id)),
        ] {
            let info = match self
                .inner
                .get_docker_client()
                .inspect_container(&name, None)
                .await
            {
                Ok(info) => info,
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404, ..
                }) => continue,
                Err(e) => {
                    return Err(ContainerRuntimeError::DockerError(format!(
                        "Discover application container: {e}"
                    )));
                }
            };
            let uid = info.id.clone().ok_or_else(|| {
                ContainerRuntimeError::Conflict("Discovered container ID missing".into())
            })?;
            if scope == UserAppOperationScope::Prod {
                let host_root =
                    crate::runtime::docker_app_configuration::host_workspace_root().await?;
                crate::runtime::docker_app_configuration::verify_mounts(&info, app_id, &host_root)?;
            }
            let metadata = info
                .config
                .as_ref()
                .and_then(|c| c.labels.clone())
                .unwrap_or_default()
                .into_iter()
                .collect();
            let stopped = info
                .state
                .as_ref()
                .is_some_and(|s| s.running == Some(false) && s.restarting != Some(true));
            let context = crate::runtime::lifecycle_discovery::include(
                &mut found,
                app_id,
                scope,
                &metadata,
                uid.clone(),
                stopped,
            )?;
            let actual = if scope == UserAppOperationScope::Dev {
                container_runtime_api::AgentContainerRuntime::capture_builder_control(
                    self, &context,
                )
                .await?
                .workload
                .ok_or_else(|| {
                    ContainerRuntimeError::Conflict("Builder disappeared during discovery".into())
                })?
            } else {
                self.capture_stop_target(&context).await?.resource
            };
            if actual.uid != uid {
                return Err(ContainerRuntimeError::Conflict(
                    "Container changed during discovery".into(),
                ));
            }
        }
        Ok(found)
    }

    async fn prepare_compute_operation(
        &self,
        context: &shared_types::UserAppExecutionContext,
        scope: shared_types::UserAppOperationScope,
    ) -> ContainerRuntimeResult<Box<dyn shared_types::PreparedComputeLease>> {
        self.prepare_compute_file_lease(context, scope).await
    }

    async fn resume_original_compute_operation(
        &self,
        context: &shared_types::UserAppExecutionContext,
        scope: shared_types::UserAppOperationScope,
        receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<Box<dyn shared_types::AppOperationLease>> {
        self.resume_original_compute_file_lease(context, scope, receipt)
            .await
    }

    async fn inspect_compute_drain_lease(
        &self,
        context: &shared_types::UserAppExecutionContext,
        scope: shared_types::UserAppOperationScope,
        receipt: Option<&shared_types::UserAppOperationLeaseReceipt>,
    ) -> ContainerRuntimeResult<shared_types::ComputeLeaseInspection> {
        self.inspect_compute_file_lease(context, scope, receipt)
            .await
    }

    async fn prepare_compute_handoff(
        &self,
        context: &shared_types::UserAppExecutionContext,
        scope: shared_types::UserAppOperationScope,
        receipt: Option<&shared_types::UserAppOperationLeaseReceipt>,
    ) -> ContainerRuntimeResult<container_runtime_api::ComputeHandoff> {
        self.prepare_compute_file_handoff(context, scope, receipt)
            .await
    }

    async fn release_previous_compute_lease(
        &self,
        current: &shared_types::UserAppExecutionContext,
        scope: shared_types::UserAppOperationScope,
        owner: &shared_types::UserAppExecutionContext,
        receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<()> {
        self.release_previous_compute_file_lease(current, scope, owner, receipt)
            .await
    }

    async fn acquire_app_operation(
        &self,
        app_id: &str,
    ) -> ContainerRuntimeResult<Option<Box<dyn shared_types::AppOperationLease>>> {
        self.acquire_application_file_lease(app_id, &shared_types::ServiceType::Userapp)
            .await
            .map(Some)
    }

    async fn acquire_builder_family_operation(
        &self,
        app_id: &str,
    ) -> ContainerRuntimeResult<Box<dyn shared_types::AppOperationLease>> {
        self.acquire_builder_lease(app_id).await
    }

    async fn validate_app_operation_receipt(
        &self,
        context: &shared_types::UserAppExecutionContext,
        receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<bool> {
        self.validate_captured_file_lease(context, receipt).await
    }
    async fn inspect_app_deletion(
        &self,
        context: &shared_types::UserAppExecutionContext,
        receipt: Option<&shared_types::UserAppOperationLeaseReceipt>,
        snapshot: &shared_types::AppDeletionSnapshot,
    ) -> ContainerRuntimeResult<shared_types::DeletionInspection> {
        context
            .validate_identity(&snapshot.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        let Some(directories) = &snapshot.directories else {
            return Ok(shared_types::DeletionInspection::Unknown(
                "Historical Docker deletion lacks captured production directory witnesses".into(),
            ));
        };
        let mut observation = self
            .inspect_captured_docker_deletion(
                context,
                shared_types::ServiceType::Userapp,
                receipt,
                &snapshot.resources,
            )
            .await?;
        if let shared_types::DeletionInspection::ConfirmedQuiescent {
            remaining_resources,
        } = &mut observation
        {
            for directory in directories {
                shared_types::storage_contents::retire_captured_directory_deletion(
                    directory,
                    &snapshot.operation_id,
                )
                .await
                .map_err(|error| {
                    ContainerRuntimeError::DockerError(format!(
                        "Retire production directory deletion {}: {error}",
                        directory.path.display()
                    ))
                })?;
                let current =
                    shared_types::storage_contents::StorageDirectoryLease::capture(&directory.path)
                        .await
                        .map_err(|error| {
                            ContainerRuntimeError::DockerError(format!(
                                "Inspect captured production directory {}: {error}",
                                directory.path.display()
                            ))
                        })?;
                if let Some(identity) = current.receipt.identity {
                    remaining_resources.push(shared_types::AppResourceIdentity {
                        kind: shared_types::AppResourceKind::HostPath,
                        name: directory.path.to_string_lossy().into_owned(),
                        uid: format!("{}:{}", identity.device, identity.inode),
                        resource_version: None,
                    });
                }
            }
        }
        Ok(observation)
    }

    async fn app_operation_receipt_holder_dead(
        &self,
        context: &shared_types::UserAppExecutionContext,
        receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<bool> {
        // Docker flock 极性与 K8s Lease 相反：validate 的 Ok(true) 是孤儿
        // marker 的 authority 残留而非活跃持有，默认推导会把活锁判成已死、
        // 把孤儿判成存活，必须以 flock 活性覆写。
        self.captured_file_lease_holder_dead(context, receipt).await
    }

    async fn release_app_operation_receipt(
        &self,
        context: &shared_types::UserAppExecutionContext,
        receipt: &shared_types::UserAppOperationLeaseReceipt,
    ) -> ContainerRuntimeResult<()> {
        self.release_captured_file_lease(context, receipt).await
    }

    async fn capture_app_deletion(
        &self,
        app_id: &str,
        _expected: Option<&str>,
    ) -> ContainerRuntimeResult<shared_types::AppDeletionSnapshot> {
        let name = app_deployment_name(app_id);
        let mut snapshot = shared_types::AppDeletionSnapshot {
            app_id: app_id.into(),
            operation_id: uuid::Uuid::new_v4().to_string(),
            resources: vec![],
            directories: Some(
                crate::runtime::docker_workspace::capture_prod_directories(app_id).await?,
            ),
        };
        match self
            .inner
            .get_docker_client()
            .inspect_container(&name, None)
            .await
        {
            Ok(info) => {
                let labels = info
                    .config
                    .as_ref()
                    .and_then(|c| c.labels.as_ref())
                    .ok_or_else(|| {
                        ContainerRuntimeError::Conflict(
                            "application container has no ownership labels".into(),
                        )
                    })?;
                if labels
                    .get(shared_types::USERAPP_DOCKER_APP_ID_LABEL)
                    .map(String::as_str)
                    != Some(app_id)
                    || labels.get("service-type").map(String::as_str)
                        != Some(shared_types::ServiceType::Userapp.to_string().as_str())
                {
                    return Err(ContainerRuntimeError::Conflict(
                        "application container ownership mismatch".into(),
                    ));
                }
                let uid = info.id.filter(|id| !id.is_empty()).ok_or_else(|| {
                    ContainerRuntimeError::DockerError("application container has no ID".into())
                })?;
                snapshot.resources.push(shared_types::AppResourceIdentity {
                    kind: shared_types::AppResourceKind::Container,
                    name,
                    uid,
                    resource_version: None,
                });
            }
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => {}
            Err(error) => {
                return Err(ContainerRuntimeError::DockerError(format!(
                    "capture application container: {error}"
                )));
            }
        }
        Ok(snapshot)
    }

    async fn delete_app_snapshot(
        &self,
        snapshot: &shared_types::AppDeletionSnapshot,
    ) -> ContainerRuntimeResult<()> {
        for identity in &snapshot.resources {
            if identity.kind != shared_types::AppResourceKind::Container || identity.uid.is_empty()
            {
                return Err(ContainerRuntimeError::ConfigurationError(
                    "invalid Docker deletion identity".into(),
                ));
            }
            match self
                .inner
                .get_docker_client()
                .remove_container(
                    &identity.uid,
                    Some(bollard::query_parameters::RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await
            {
                Ok(()) => {}
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404, ..
                }) => {}
                Err(error) => {
                    return Err(ContainerRuntimeError::DockerError(format!(
                        "delete captured container: {error}"
                    )));
                }
            }
            #[cfg(feature = "deploy-host")]
            if shared_types::is_deploy_host() {
                shared_types::published::unregister_if_physical(&identity.name, &identity.uid);
                shared_types::published::unregister_if_physical(&snapshot.app_id, &identity.uid);
            }
            self.inner
                .retire_container_cache(&identity.uid)
                .await
                .map_err(|error| {
                    ContainerRuntimeError::DockerError(format!(
                        "retire deleted container cache: {error}"
                    ))
                })?;
        }
        // A replacement invalidates the old operation's routing/metadata cleanup.
        if !self
            .capture_app_deletion(&snapshot.app_id, None)
            .await?
            .resources
            .is_empty()
        {
            return Err(ContainerRuntimeError::Conflict(
                "application container was replaced during deletion".into(),
            ));
        }
        Ok(())
    }
    async fn create_deployment(
        &self,
        params: ContainerCreateParams,
    ) -> ContainerRuntimeResult<ContainerBasicInfo> {
        self.create_deployment_impl(params).await
    }

    async fn patch_deployment(
        &self,
        params: ContainerCreateParams,
    ) -> ContainerRuntimeResult<ContainerBasicInfo> {
        self.patch_deployment_impl(params).await
    }

    async fn capture_app_mutation_target(
        &self,
        context: &shared_types::UserAppExecutionContext,
        _expected_resource_version: Option<&str>,
    ) -> ContainerRuntimeResult<shared_types::UserAppMutationTarget> {
        self.capture_stop_target(context).await
    }

    async fn restart_app_target(
        &self,
        target: &shared_types::UserAppMutationTarget,
        image: Option<&str>,
    ) -> ContainerRuntimeResult<()> {
        self.restart_captured_target(target, image).await
    }

    async fn start_app_management_target(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<()> {
        self.start_captured_target(target).await
    }

    async fn start_app_target(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<()> {
        self.start_captured_target(target).await
    }

    /// UserApp 工作负载模板镜像清单（漂移台账数据源，spec R3；只读）。
    /// Docker 形态：app 容器与 builder 容器经 `service-type` label 过滤；
    /// 镜像取列表返回的创建引用（`Config.Image`）。
    async fn list_userapp_workload_images(
        &self,
    ) -> ContainerRuntimeResult<Vec<shared_types::UserAppWorkloadImageInfo>> {
        use bollard::query_parameters::ListContainersOptions;
        use shared_types::ServiceType;
        let options = ListContainersOptions {
            all: true,
            filters: Some(HashMap::from([(
                "label".to_string(),
                vec!["service-type".to_string()],
            )])),
            ..Default::default()
        };
        let listed = self
            .inner
            .get_docker_client()
            .list_containers(Some(options))
            .await
            .map_err(|error| {
                ContainerRuntimeError::DockerError(format!("list userapp containers: {error}"))
            })?;
        let mut out = Vec::new();
        for container in listed {
            let Some(labels) = container.labels.as_ref() else {
                continue;
            };
            let userapp_tag = ServiceType::Userapp.to_string();
            let builder_tag = ServiceType::UserappBuilder.to_string();
            let stage = match labels.get("service-type").map(String::as_str) {
                Some(value) if value == userapp_tag => "prod",
                Some(value) if value == builder_tag => "dev",
                _ => continue,
            };
            let app_id = labels
                .get(shared_types::USERAPP_DOCKER_APP_ID_LABEL)
                .or_else(|| labels.get(shared_types::USERAPP_RESOURCE_IDENTITY_KEYS[0]))
                .cloned()
                .unwrap_or_default();
            let name = container
                .names
                .as_ref()
                .and_then(|names| names.first())
                .map(|name| name.trim_start_matches('/').to_string())
                .unwrap_or_default();
            let image = container.image.clone().unwrap_or_default();
            if app_id.is_empty() || name.is_empty() || image.is_empty() {
                continue;
            }
            out.push(shared_types::UserAppWorkloadImageInfo {
                app_id,
                stage: stage.into(),
                workload_name: name,
                image,
            });
        }
        Ok(out)
    }

    /// 启动路径镜像对齐的归属守卫（与 K8s `start_captured_with_policy` 同一
    /// 判定，spec sandbox-image-version-drift R1）：仅当捕获容器当前镜像与
    /// 平台当前引用同仓库时才滚动；外部/显式钉住的镜像保留原容器启动。
    async fn start_app_target_with_image(
        &self,
        target: &shared_types::UserAppMutationTarget,
        image: Option<&str>,
    ) -> ContainerRuntimeResult<()> {
        let image = match image {
            Some(desired) => {
                let inspect = self
                    .inner
                    .get_docker_client()
                    .inspect_container(&target.resource.uid, None)
                    .await
                    .map_err(|error| {
                        ContainerRuntimeError::DockerError(format!(
                            "Inspect application start target: {error}"
                        ))
                        .into_pre_mutation_failure()
                    })?;
                let current = inspect
                    .config
                    .as_ref()
                    .and_then(|config| config.image.as_deref());
                if current
                    .map(container_runtime_api::image_repository)
                    .is_some_and(|repository| {
                        repository == container_runtime_api::image_repository(desired)
                    })
                {
                    Some(desired)
                } else {
                    tracing::warn!(
                        app = %target.context.app_id,
                        desired,
                        "start image alignment skipped: container image is not platform-managed"
                    );
                    None
                }
            }
            None => None,
        };
        if image.is_some() {
            self.restart_captured_target(target, image).await
        } else {
            self.start_captured_target(target).await
        }
    }

    async fn prepare_app_start_resources(
        &self,
        target: &shared_types::UserAppMutationTarget,
        resource_limits: Option<&shared_types::ServiceResourceLimits>,
        mut writes: Option<&mut dyn container_runtime_api::UserAppWakeWrites>,
    ) -> ContainerRuntimeResult<()> {
        let Some(limits) = resource_limits else {
            return Ok(());
        };
        target
            .context
            .validate_identity(&target.context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        if target.resource.kind != shared_types::AppResourceKind::Container
            || target.resource.name != app_deployment_name(&target.context.app_id)
            || target.resource.uid.is_empty()
        {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Invalid captured application resource start target".into(),
            ));
        }
        // Recheck physical identity before the update write; the container
        // may have been replaced after the coordinator captured its target.
        let current = self
            .capture_stop_target(&target.context)
            .await
            .map_err(ContainerRuntimeError::into_pre_mutation_failure)?;
        if current.resource.uid != target.resource.uid
            || current.resource.name != target.resource.name
        {
            return Err(ContainerRuntimeError::Conflict(
                "Docker wake target changed before resource update".into(),
            ));
        }
        let client = self.inner.get_docker_client();
        let inspect = client
            .inspect_container(&target.resource.uid, None)
            .await
            .map_err(|error| {
                ContainerRuntimeError::DockerError(format!(
                    "Inspect Docker wake resource target: {error}"
                ))
                .into_pre_mutation_failure()
            })?;
        let nano_cpus = limits
            .cpu
            .map(|cores| {
                let nano = cores * 1_000_000_000.0;
                if !nano.is_finite() || nano <= 0.0 || nano >= i64::MAX as f64 {
                    return Err(ContainerRuntimeError::ConfigurationError(
                        "Application CPU limit is invalid or out of range".into(),
                    ));
                }
                Ok(nano.round() as i64)
            })
            .transpose()?;
        let memory = limits
            .memory
            .map(|bytes| {
                if !bytes.is_finite() || bytes <= 0.0 || bytes > i64::MAX as f64 {
                    return Err(ContainerRuntimeError::ConfigurationError(
                        "Application memory limit is invalid or out of range".into(),
                    ));
                }
                Ok(bytes.round() as i64)
            })
            .transpose()?;
        if nano_cpus.is_some() || memory.is_some() {
            // Docker's update endpoint can change CPU/memory limits on a
            // stopped container without replacing its physical identity.
            // Keep the existing memory-swap semantics valid (swap >= memory).
            let existing_swap = inspect
                .host_config
                .as_ref()
                .and_then(|host| host.memory_swap);
            let memory_swap = memory.map(|memory| match existing_swap {
                Some(-1) => -1,
                Some(swap) if swap >= memory => swap,
                _ => memory.saturating_mul(2),
            });
            if let Some(writes) = writes.as_deref_mut() {
                writes.before_write(&target.resource).await?;
            }
            client
                .update_container(
                    &target.resource.uid,
                    bollard::models::ContainerUpdateBody {
                        nano_cpus,
                        memory,
                        memory_swap,
                        ..Default::default()
                    },
                )
                .await
                .map_err(|error| {
                    let message = format!("Update Docker wake resource limits: {error}");
                    match &error {
                        bollard::errors::Error::DockerResponseServerError {
                            status_code,
                            message: server_message,
                        } => shared_types::RuntimeRequestRejection::from_status(
                            *status_code,
                            format!("Update Docker wake resource limits: {server_message}"),
                        )
                        .map(ContainerRuntimeError::RequestRejected)
                        .unwrap_or_else(|| ContainerRuntimeError::DockerError(message)),
                        bollard::errors::Error::HttpClientError { err } => {
                            ContainerRuntimeError::ConnectionError(format!(
                                "Update Docker wake resource limits transport failure: {err}"
                            ))
                        }
                        _ => ContainerRuntimeError::DockerError(message),
                    }
                })?;
            if let Some(writes) = writes {
                writes.write_finished();
            }
        }
        Ok(())
    }

    async fn start_app_target_with_image_and_resources(
        &self,
        target: &shared_types::UserAppMutationTarget,
        image: Option<&str>,
        resource_limits: Option<&shared_types::ServiceResourceLimits>,
    ) -> ContainerRuntimeResult<()> {
        if resource_limits.is_some() {
            // Resource prep must be run through prepare_app_start_resources so
            // explicit rejection remains distinct from the start write.
            return Err(ContainerRuntimeError::ConfigurationError(
                "Docker resource start requires separate resource preparation".into(),
            ));
        }
        self.start_app_target_with_image(target, image).await
    }

    async fn start_app_target_with_image_observed(
        &self,
        target: &shared_types::UserAppMutationTarget,
        image: Option<&str>,
        _resource_limits: Option<&shared_types::ServiceResourceLimits>,
        writes: Option<&mut dyn container_runtime_api::UserAppWakeWrites>,
    ) -> ContainerRuntimeResult<shared_types::UserAppMutationTarget> {
        let aligned = match image {
            Some(desired) => {
                let inspect = self
                    .inner
                    .get_docker_client()
                    .inspect_container(&target.resource.uid, None)
                    .await
                    .map_err(|error| {
                        ContainerRuntimeError::DockerError(format!(
                            "Inspect application start target: {error}"
                        ))
                        .into_pre_mutation_failure()
                    })?;
                let current = inspect
                    .config
                    .as_ref()
                    .and_then(|config| config.image.as_deref());
                if current
                    .map(container_runtime_api::image_repository)
                    .is_some_and(|repository| {
                        repository == container_runtime_api::image_repository(desired)
                    })
                {
                    Some(desired.to_owned())
                } else {
                    tracing::warn!(
                        app = %target.context.app_id,
                        desired,
                        "start image alignment skipped: container image is not platform-managed"
                    );
                    None
                }
            }
            None => None,
        };
        if let Some(image) = aligned {
            self.recreate_captured_target_with_image(target, &image, writes)
                .await
        } else {
            self.dispatch_captured_app_start(target, writes).await?;
            Ok(target.clone())
        }
    }

    async fn refresh_app_wake_address(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<()> {
        self.refresh_deploy_host_registration(&target.context.app_id, &target.resource.uid)
            .await
    }

    async fn prepare_app_compute_start(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<shared_types::UserAppComputeStartTarget> {
        self.prepare_docker_app_start(target).await
    }

    async fn replace_stopped_app_image(
        &self,
        prior: &shared_types::UserAppComputeStartTarget,
    ) -> ContainerRuntimeResult<Option<shared_types::UserAppMutationTarget>> {
        self.replace_stopped_app(prior).await
    }

    async fn start_app_compute(
        &self,
        target: &shared_types::UserAppComputeStartTarget,
    ) -> ContainerRuntimeResult<()> {
        if let Some(image) = target.restart_image.as_deref() {
            let inspect = self
                .inner
                .get_docker_client()
                .inspect_container(&target.target.resource.uid, None)
                .await
                .map_err(|error| {
                    ContainerRuntimeError::DockerError(format!("Inspect prepared image: {error}"))
                })?;
            if inspect
                .config
                .as_ref()
                .and_then(|config| config.image.as_deref())
                != Some(image)
            {
                return Err(ContainerRuntimeError::Conflict(
                    "Application image replacement has not been prepared".into(),
                ));
            }
        }
        self.start_captured_target(&target.target).await?;
        if !self.captured_start_is_running(&target.target).await? {
            return Err(ContainerRuntimeError::Conflict(
                "Application start is not yet confirmed".into(),
            ));
        }
        crate::runtime::docker_compute_receipt::save_app_start(&target.target).await
    }

    /// Receipt-free positive running observation of the captured application
    /// container: the exact captured UID still exists and Docker reports it
    /// executing. Readiness is not judged; read-only with a recheck.
    async fn observe_app_compute_running(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<bool> {
        shared_types::validate_identifier(&target.context.app_id, "app_id")
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        if target.resource.kind != shared_types::AppResourceKind::Container
            || target.resource.uid.is_empty()
            || target.resource.name != app_deployment_name(&target.context.app_id)
        {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Invalid application running observation target".into(),
            ));
        }
        let client = self.inner.get_docker_client();
        let name = target.resource.name.clone();
        let inspect_once = || {
            let client = client.clone();
            let name = name.clone();
            async move {
                match client.inspect_container(&name, None).await {
                    Ok(current) => Ok(Some(current)),
                    Err(bollard::errors::Error::DockerResponseServerError {
                        status_code: 404,
                        ..
                    }) => Ok(None),
                    Err(error) => Err(ContainerRuntimeError::DockerError(format!(
                        "Observe captured running application: {error}"
                    ))),
                }
            }
        };
        let identity_executing = |inspect: &bollard::models::ContainerInspectResponse| {
            if inspect.id.as_deref() != Some(target.resource.uid.as_str()) {
                return Err(ContainerRuntimeError::Conflict(
                    "Captured application container changed during running observation".into(),
                ));
            }
            Ok(inspect
                .state
                .as_ref()
                .is_some_and(|state| state.running == Some(true) && state.restarting != Some(true)))
        };
        let Some(first) = inspect_once().await? else {
            return Ok(false);
        };
        if !identity_executing(&first)? {
            return Ok(false);
        }
        match inspect_once().await? {
            Some(second) => identity_executing(&second),
            None => Ok(false),
        }
    }

    async fn reconcile_app_compute_start(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<bool> {
        if !crate::runtime::docker_compute_receipt::matches_app_start(target).await? {
            return Ok(false);
        }
        self.captured_start_is_running(target).await
    }

    async fn app_compute_absent(
        &self,
        context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<bool> {
        context
            .validate_identity(&context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        match self
            .inner
            .get_docker_client()
            .inspect_container(&app_deployment_name(&context.app_id), None)
            .await
        {
            Ok(_) => Ok(false),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(true),
            Err(error) => Err(ContainerRuntimeError::DockerError(format!(
                "Observe absent application compute: {error}"
            ))),
        }
    }

    async fn confirm_app_compute_stopped(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<()> {
        target
            .context
            .validate_identity(&target.context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        if target.resource.kind != shared_types::AppResourceKind::Container
            || target.resource.uid.is_empty()
            || target.resource.name != app_deployment_name(&target.context.app_id)
        {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Invalid captured stop confirmation target".into(),
            ));
        }

        match self
            .inner
            .get_docker_client()
            .inspect_container(&target.resource.uid, None)
            .await
        {
            Ok(info)
                if info.id.as_deref() == Some(target.resource.uid.as_str())
                    && info.state.as_ref().is_some_and(|s| {
                        s.running == Some(false) && s.restarting != Some(true)
                    }) =>
            {
                Ok(())
            }
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(()),
            Ok(_) => Err(ContainerRuntimeError::Conflict(
                "Captured container has not stopped".into(),
            )),
            Err(e) => Err(ContainerRuntimeError::DockerError(format!(
                "Confirm captured container stopped: {e}"
            ))),
        }
    }

    async fn stop_app_target(
        &self,
        target: &shared_types::UserAppMutationTarget,
        _wake_on_traffic: bool,
    ) -> ContainerRuntimeResult<()> {
        // Docker wake policy is represented by the durable Stop intent and the
        // service activity state; there is no mutable container annotation API.
        self.stop_captured_target(target).await?;
        self.confirm_app_compute_stopped(target).await?;
        crate::runtime::docker_compute_receipt::save_app_stop(target).await
    }

    async fn reconcile_app_compute_stop(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<bool> {
        if !crate::runtime::docker_compute_receipt::matches_app_stop(target).await? {
            return Ok(false);
        }
        self.confirm_app_compute_stopped(target).await?;
        Ok(true)
    }

    async fn app_compute_write_acknowledged(
        &self,
        target: &shared_types::UserAppMutationTarget,
        starting: bool,
    ) -> ContainerRuntimeResult<bool> {
        if starting {
            crate::runtime::docker_compute_receipt::matches_app_start(target).await
        } else {
            Ok(
                crate::runtime::docker_compute_receipt::matches_app_stop(target).await?
                    && crate::runtime::docker_compute_receipt::app_replacement_settled(target)
                        .await?,
            )
        }
    }

    async fn scale_deployment(&self, app_id: &str, replicas: i32) -> ContainerRuntimeResult<()> {
        self.scale_deployment_impl(app_id, replicas).await
    }

    async fn patch_app_policy_target(
        &self,
        target: &shared_types::UserAppMutationTarget,
        _policy: &shared_types::UserAppRuntimePolicy,
    ) -> ContainerRuntimeResult<()> {
        target
            .context
            .validate_identity(&target.context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        if target.resource.kind != shared_types::AppResourceKind::Container
            || target.resource.uid.is_empty()
            || target.resource.name != app_deployment_name(&target.context.app_id)
        {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Invalid Docker policy target".into(),
            ));
        }
        // No label rewrite or in-memory policy cache. The lifecycle transaction
        // persists policy for this application generation after this validation.
        Ok(())
    }

    async fn restart_deployment(&self, app_id: &str) -> ContainerRuntimeResult<()> {
        self.restart_deployment_impl(app_id).await
    }

    async fn delete_deployment(&self, app_id: &str) -> ContainerRuntimeResult<()> {
        let snapshot = self.capture_app_deletion(app_id, None).await?;
        self.delete_app_snapshot(&snapshot).await
    }

    async fn get_deployment_status(
        &self,
        app_id: &str,
    ) -> ContainerRuntimeResult<Option<DeploymentStatus>> {
        let name = app_deployment_name(app_id);
        let client = self.inner.get_docker_client();
        let inspect = match client.inspect_container(&name, None).await {
            Ok(i) => i,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => {
                return Ok(None);
            }
            Err(e) => {
                return Err(ContainerRuntimeError::ConnectionError(format!(
                    "inspect: {e}"
                )));
            }
        };
        let running = inspect
            .state
            .as_ref()
            .and_then(|s| s.running)
            .unwrap_or(false);
        let ip = extract_container_ip(&inspect, None);
        // 提前借用 inspect 提取 ports（避免下方 inspect.state 消费后借用冲突）
        let mut ports = extract_container_ports(&inspect);
        if let Some(raw) = inspect
            .config
            .as_ref()
            .and_then(|config| config.labels.as_ref())
            .and_then(|labels| labels.get(APP_PORTS_LABEL))
        {
            merge_http_port_labels(&mut ports, raw);
        }
        Ok(Some(DeploymentStatus {
            app_id: app_id.to_string(),
            lifecycle_id: inspect
                .config
                .as_ref()
                .and_then(|config| config.labels.as_ref())
                .and_then(|labels| labels.get("rcoder.io/lifecycle-id"))
                .cloned(),
            replicas: if running { 1 } else { 0 },
            ready_replicas: if running { 1 } else { 0 },
            phase: if running { "Running" } else { "Stopped" }.to_string(),
            message: None,
            pod_ip: if ip.is_empty() { None } else { Some(ip) },
            node: None,
            restart_count: inspect.restart_count.unwrap_or(0) as u32,
            started_at: inspect.state.as_ref().and_then(|s| s.started_at.clone()),
            ports,
            resource_version: None,
            ..Default::default()
        }))
    }

    /// 读 app 当前容器的 desired 快照（update 部分更新回退用，见 trait 注释）。
    /// Docker：command = `Config.cmd`，env = `Config.env`（`K=V` 数组）；
    /// resources 从 inspect HostConfig 换算（NanoCpus→核数、字节→Quantity）。
    /// secrets/health_check 恒 None：Docker create 时 env+secrets **合并**进容器 env
    /// （不可分），而 Docker 无探针概念——env 回退已含 secrets 值，容器行为不丢。
    /// 容器不存在 → 空快照。
    async fn get_app_container_spec(
        &self,
        app_id: &str,
    ) -> ContainerRuntimeResult<ContainerSpecSnapshot> {
        let name = app_deployment_name(app_id);
        let client = self.inner.get_docker_client();
        let inspect = match client.inspect_container(&name, None).await {
            Ok(i) => i,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => return Ok(ContainerSpecSnapshot::default()),
            Err(e) => {
                return Err(ContainerRuntimeError::ConnectionError(format!(
                    "inspect for container spec: {e}"
                )));
            }
        };
        let cfg = inspect.config.as_ref();
        let labels = cfg.and_then(|c| c.labels.as_ref());
        // command/ports：从元数据 label 读回（create 时写入，见 create_deployment 内
        // 注释）。label 缺失 = 本版本之前创建的存量容器 → None（部分更新缺省会清空
        // 对应字段，过渡态；重建容器后 label 补齐）。command 不从 Config.cmd 读回：
        // 它无法区分"用户显式设置"与"镜像 CMD 固化"（create 未指定时 Docker 把镜像
        // CMD 写进容器 Config），读回会把旧镜像 CMD 钉死到换镜像后的新容器。
        let command = labels
            .and_then(|l| l.get(APP_COMMAND_LABEL))
            .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
            .filter(|c| !c.is_empty());
        let env = cfg
            .and_then(|c| c.env.clone())
            .map(|envs| {
                envs.into_iter()
                    .filter_map(|kv| {
                        let (k, v) = kv.split_once('=')?;
                        Some((k.to_string(), v.to_string()))
                    })
                    .collect::<HashMap<String, String>>()
            })
            .filter(|m| !m.is_empty());
        // ports：label 编码还原（name 空串、strip_prefix None——Docker 单机模式这两项
        // 无运行时语义；expose_type 精确保留 Http/Tcp 区分）。
        let ports = labels
            .and_then(|l| l.get(APP_PORTS_LABEL).map(String::as_str))
            .map(parse_ports_label)
            .filter(|ps| !ps.is_empty());
        let resources = inspect
            .host_config
            .as_ref()
            .map(|hc| container_runtime_api::AppResourceRequirements {
                cpu: hc.nano_cpus.map(docker_cpus_to_quantity),
                memory: hc.memory.map(docker_memory_to_quantity),
                storage: None,
                ephemeral_storage: None,
            })
            .filter(|r| r.cpu.is_some() || r.memory.is_some());
        Ok(ContainerSpecSnapshot {
            command,
            env,
            secrets: None,
            resources,
            health_check: None,
            ports,
        })
    }

    async fn list_deployments(&self) -> ContainerRuntimeResult<Vec<DeploymentStatus>> {
        // Docker 模式对账：按 label managed-by=rcoder-app-manager list 容器（含 stopped），
        // 从 ContainerSummary 组装 DeploymentStatus。供 /apps/runtime 与 query_storage 的
        // is_orphan 判定（无此实现则 Docker 模式所有 app 被误判 orphan）。
        use bollard::models::ContainerSummaryStateEnum;
        use bollard::query_parameters::ListContainersOptionsBuilder;
        let client = self.inner.get_docker_client();
        let mut filters: HashMap<String, Vec<String>> = HashMap::new();
        filters.insert(
            "label".to_string(),
            vec!["managed-by=rcoder-app-manager".to_string()],
        );
        let opts = ListContainersOptionsBuilder::new()
            .all(true)
            .filters(&filters)
            .build();
        let summaries = client
            .list_containers(Some(opts))
            .await
            .map_err(|e| ContainerRuntimeError::ConnectionError(format!("list containers: {e}")))?;
        let mut out = Vec::with_capacity(summaries.len());
        for s in summaries {
            let Some(labels) = &s.labels else { continue };
            let Some(app_id) = labels
                .get(shared_types::USERAPP_DOCKER_APP_ID_LABEL)
                .cloned()
            else {
                continue;
            };
            let running = s.state == Some(ContainerSummaryStateEnum::RUNNING);
            if s.names.as_ref().is_none_or(|names| {
                !names
                    .iter()
                    .any(|name| name.trim_start_matches('/') == app_deployment_name(&app_id))
            }) {
                tracing::warn!(
                    app_id,
                    "Ignore managed Docker app with unexpected container name"
                );
                continue;
            }
            let mut ports: Vec<AppPortStatus> = s
                .ports
                .as_ref()
                .map(|ps| {
                    ps.iter()
                        .filter_map(|p| {
                            let ext = p.public_port?;
                            Some(AppPortStatus {
                                name: String::new(),
                                port: p.private_port,
                                expose_type: ExposeType::Tcp,
                                external_port: Some(ext),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            if let Some(raw) = labels.get(APP_PORTS_LABEL) {
                merge_http_port_labels(&mut ports, raw);
            }
            let pod_ip = if running {
                match client
                    .inspect_container(s.id.as_deref().unwrap_or_default(), None)
                    .await
                {
                    Ok(inspect) => {
                        if inspect.id != s.id {
                            tracing::warn!(
                                app_id,
                                "Docker app physical ID changed during route recovery"
                            );
                            continue;
                        }
                        let ip = extract_container_ip(&inspect, None);
                        (!ip.is_empty()).then_some(ip)
                    }
                    Err(error) => {
                        tracing::warn!(app_id, %error, "Cannot inspect Docker app for route recovery");
                        continue;
                    }
                }
            } else {
                None
            };
            out.push(DeploymentStatus {
                app_id,
                lifecycle_id: labels.get("rcoder.io/lifecycle-id").cloned(),
                replicas: if running { 1 } else { 0 },
                ready_replicas: if running { 1 } else { 0 },
                phase: if running { "Running" } else { "Stopped" }.to_string(),
                message: None,
                pod_ip,
                node: None,
                restart_count: 0,
                started_at: None,
                ports,
                resource_version: None,
                ..Default::default()
            });
        }
        Ok(out)
    }

    async fn get_app_logs(
        &self,
        app_id: &str,
        tail: u32,
        timestamps: bool,
    ) -> ContainerRuntimeResult<Vec<ContainerLogEntry>> {
        use bollard::container::LogOutput;
        use bollard::query_parameters::LogsOptions;
        use futures_util::StreamExt;

        let name = app_deployment_name(app_id);
        let client = self.inner.get_docker_client();
        let opts = LogsOptions {
            stdout: true,
            stderr: true,
            tail: tail.to_string(),
            timestamps,
            ..Default::default()
        };
        let mut stream = client.logs(&name, Some(opts));
        let mut out: Vec<ContainerLogEntry> = Vec::new();
        while let Some(item) = stream.next().await {
            match item {
                Ok(log) => {
                    // 按 bollard LogOutput 变体区分 stdout/stderr（StdIn/Console 归 stdout）
                    let stream_name = match &log {
                        LogOutput::StdErr { .. } => "stderr",
                        _ => "stdout",
                    };
                    let bytes = log.into_bytes();
                    let text = String::from_utf8_lossy(&bytes);
                    for line in text.lines() {
                        let (ts, msg) =
                            container_runtime_api::split_log_timestamp(line, timestamps);
                        out.push(ContainerLogEntry {
                            timestamp: ts,
                            stream: stream_name.to_string(),
                            message: msg,
                        });
                    }
                }
                // 容器不存在（已删）→ 空日志，与 get_deployment_status 的 Ok(None) 语义对齐
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404, ..
                }) => return Ok(vec![]),
                Err(e) => {
                    return Err(ContainerRuntimeError::DockerError(format!("logs: {e}")));
                }
            }
        }
        Ok(out)
    }

    /// 在 app 容器内执行命令(docker exec):create_exec → start_exec(读 LogOutput)→ inspect_exec(exit code)。
    /// 用于数据库管理(reset-password / create-database 跑 psql)等场景。
    async fn exec(
        &self,
        app_id: &str,
        command: Vec<String>,
    ) -> ContainerRuntimeResult<container_runtime_api::ExecResult> {
        execute_container_command(
            self.inner.get_docker_client(),
            &app_deployment_name(app_id),
            command,
        )
        .await
    }

    async fn exec_app_configuration_target(
        &self,
        context: &shared_types::UserAppExecutionContext,
        target: &shared_types::RuntimeConfigurationTarget,
        command: Vec<String>,
    ) -> ContainerRuntimeResult<container_runtime_api::ExecResult> {
        context
            .validate_identity(&context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        if target.physical_uid.is_empty() || target.deployment_generation.is_empty() {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Configuration exec requires a complete physical identity".into(),
            ));
        }
        let client = self.inner.get_docker_client();
        let inspected = client
            .inspect_container(&target.physical_uid, None)
            .await
            .map_err(|error| {
                ContainerRuntimeError::ContainerExecError(format!(
                    "Inspect configuration exec target: {error}"
                ))
            })?;
        validate_configuration_exec_target(context, target, &inspected)?;
        // Immutable ID also fences replacement between inspect and create_exec.
        execute_container_command(client, &target.physical_uid, command).await
    }

    async fn capture_app_configuration_target(
        &self,
        context: &shared_types::UserAppExecutionContext,
        generation: &str,
    ) -> ContainerRuntimeResult<shared_types::RuntimeConfigurationTarget> {
        context
            .validate_identity(&context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        if generation.is_empty() {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Configuration generation is required".into(),
            ));
        }
        let inspected = self
            .inner
            .get_docker_client()
            .inspect_container(&app_deployment_name(&context.app_id), None)
            .await
            .map_err(|error| {
                ContainerRuntimeError::ContainerExecError(format!(
                    "Capture configuration container: {error}"
                ))
            })?;
        let target = shared_types::RuntimeConfigurationTarget {
            physical_uid: inspected
                .id
                .clone()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    ContainerRuntimeError::Conflict(
                        "Configuration container identity is missing".into(),
                    )
                })?,
            deployment_generation: generation.into(),
        };
        validate_configuration_exec_target(context, &target, &inspected)?;
        if inspected.state.as_ref().and_then(|state| state.running) != Some(true) {
            return Err(ContainerRuntimeError::ManagementNotRunning);
        }
        Ok(target)
    }

    async fn stream_app_logs(
        &self,
        app_id: &str,
        tail: u32,
    ) -> ContainerRuntimeResult<container_runtime_api::mpsc::Receiver<ContainerLogEntry>> {
        use bollard::container::LogOutput;
        use bollard::query_parameters::LogsOptions;
        use futures_util::StreamExt;

        let name = app_deployment_name(app_id);
        let client = self.inner.get_docker_client();
        let app_id = app_id.to_string();
        let timestamps = true;
        let opts = LogsOptions {
            stdout: true,
            stderr: true,
            tail: if tail > 0 {
                tail.to_string()
            } else {
                "all".to_string()
            },
            follow: true,
            timestamps,
            ..Default::default()
        };
        let mut stream = client.logs(&name, Some(opts));
        let (tx, rx) = container_runtime_api::mpsc::channel::<ContainerLogEntry>(64);
        tokio::spawn(async move {
            while let Some(item) = stream.next().await {
                match item {
                    Ok(log) => {
                        let stream_name = match &log {
                            LogOutput::StdErr { .. } => "stderr",
                            _ => "stdout",
                        };
                        let bytes = log.into_bytes();
                        let text = String::from_utf8_lossy(&bytes);
                        for line in text.lines() {
                            let (ts, msg) =
                                container_runtime_api::split_log_timestamp(line, timestamps);
                            let entry = ContainerLogEntry {
                                timestamp: ts,
                                stream: stream_name.to_string(),
                                message: msg,
                            };
                            if tx.send(entry).await.is_err() {
                                return; // 客户端断开，receiver 已 drop
                            }
                        }
                    }
                    Err(bollard::errors::Error::DockerResponseServerError {
                        status_code: 404,
                        ..
                    }) => {
                        tracing::warn!("[DOCKER-APP] log stream 容器不存在: {app_id}");
                        return;
                    }
                    Err(e) => {
                        tracing::warn!("[DOCKER-APP] log stream 读失败 (终止): {e}");
                        return;
                    }
                }
            }
        });
        Ok(rx)
    }
}
