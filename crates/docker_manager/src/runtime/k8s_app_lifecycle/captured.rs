use super::super::k8s_pvc::K8sPvcOps;
use super::*;
use shared_types::ServiceType;

impl KubernetesRuntime {
    pub(crate) async fn patch_captured_policy(
        &self,
        target: &shared_types::UserAppMutationTarget,
        policy: &shared_types::UserAppRuntimePolicy,
    ) -> ContainerRuntimeResult<()> {
        target
            .context
            .validate_identity(&target.context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        if target.resource.kind != shared_types::AppResourceKind::Deployment
            || target.resource.name != self.app_deployment_name(&target.context.app_id)
        {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Invalid captured policy target".into(),
            ));
        }
        let mut annotations = serde_json::Map::new();
        if let Some(value) = policy.recycle_enabled {
            annotations.insert(RECYCLE_ENABLED_ANNOTATION.into(), value.to_string().into());
        }
        if let Some(value) = policy.idle_timeout_seconds {
            annotations.insert(IDLE_TIMEOUT_ANNOTATION.into(), value.to_string().into());
        }
        if let Some(value) = policy.wake_on_traffic {
            annotations.insert(WAKE_ON_TRAFFIC_ANNOTATION.into(), value.to_string().into());
        }
        if annotations.is_empty() {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Policy patch is empty".into(),
            ));
        }
        self.patch_captured_app(
            &target.resource,
            serde_json::json!({"metadata":{"annotations":annotations}}),
        )
        .await
    }

    pub(crate) async fn capture_stop_target(
        &self,
        context: &shared_types::UserAppExecutionContext,
        expected_version: Option<&str>,
    ) -> ContainerRuntimeResult<shared_types::UserAppMutationTarget> {
        let resource = self
            .capture_owned_app_identity(context, expected_version)
            .await?;
        Ok(shared_types::UserAppMutationTarget {
            context: context.clone(),
            resource,
        })
    }

    /// Capture lifecycle ownership once, before staging any replacement config.
    pub(crate) async fn capture_owned_app_identity(
        &self,
        context: &shared_types::UserAppExecutionContext,
        expected_version: Option<&str>,
    ) -> ContainerRuntimeResult<shared_types::AppResourceIdentity> {
        context
            .validate_identity(&context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        let name = self.app_deployment_name(&context.app_id);
        let deployment = self.deployments_api().get(&name).await.map_err(|error| {
            if matches!(&error, kube::Error::Api(response) if response.code == 404) {
                ContainerRuntimeError::ContainerNotFound(name.clone())
            } else {
                ContainerRuntimeError::K8sError(format!(
                    "Read application mutation target: {error}"
                ))
            }
        })?;
        let expected_labels = self.build_app_labels(&context.app_id, None, None);
        if !deployment.metadata.labels.as_ref().is_some_and(|labels| {
            expected_labels
                .iter()
                .all(|(key, value)| labels.get(key) == Some(value))
        }) {
            return Err(ContainerRuntimeError::Conflict(
                "Application mutation target ownership changed".into(),
            ));
        }
        let annotations = deployment.metadata.annotations.as_ref().ok_or_else(|| {
            ContainerRuntimeError::Conflict(
                "Application mutation target requires lifecycle adoption".into(),
            )
        })?;
        context
            .validate_application_metadata(annotations)
            .map_err(ContainerRuntimeError::Conflict)?;
        let resource = app_mutation_identity(name, &deployment.metadata)?;
        if expected_version
            .is_some_and(|version| resource.resource_version.as_deref() != Some(version))
        {
            return Err(ContainerRuntimeError::Conflict(
                "Application mutation target version changed".into(),
            ));
        }
        Ok(resource)
    }

    pub(crate) async fn restart_captured_target(
        &self,
        target: &shared_types::UserAppMutationTarget,
        image: Option<&str>,
    ) -> ContainerRuntimeResult<()> {
        target
            .context
            .validate_identity(&target.context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        if target.resource.kind != shared_types::AppResourceKind::Deployment
            || target.resource.name != self.app_deployment_name(&target.context.app_id)
            || target.resource.uid.is_empty()
            || target
                .resource
                .resource_version
                .as_deref()
                .is_none_or(str::is_empty)
        {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Invalid captured application restart target".into(),
            ));
        }
        self.claim_app_storage_with_context(&target.context.app_id, Some(&target.context), None)
            .await?;
        let resources = self.compute_start_resources(target, None).await?;
        let patch = app_restart_patch(&target.context.operation_id, image, resources.as_ref());
        if image.is_some() || resources.is_some() {
            // containers merge-by-name requires the strategic patch type; an
            // RFC 7386 merge patch would replace the array atomically.
            self.patch_captured_app_strategic(&target.resource, patch)
                .await
        } else {
            self.patch_captured_app(&target.resource, patch).await
        }
    }

    pub(crate) async fn start_captured_target(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<()> {
        self.start_captured_with_policy(target, true, None).await
    }

    pub(crate) async fn start_captured_management_target(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<()> {
        self.start_captured_with_policy(target, false, None).await
    }

    pub(crate) async fn start_captured_with_policy(
        &self,
        target: &shared_types::UserAppMutationTarget,
        enable_traffic_wake: bool,
        image: Option<&str>,
    ) -> ContainerRuntimeResult<()> {
        self.start_captured_with_policy_and_resources(
            target,
            enable_traffic_wake,
            image,
            None,
            None,
        )
        .await
    }

    pub(crate) async fn start_captured_with_policy_and_resources(
        &self,
        target: &shared_types::UserAppMutationTarget,
        enable_traffic_wake: bool,
        image: Option<&str>,
        resource_limits: Option<&shared_types::ServiceResourceLimits>,
        mut writes: Option<&mut dyn container_runtime_api::UserAppWakeWrites>,
    ) -> ContainerRuntimeResult<()> {
        target
            .context
            .validate_identity(&target.context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        if target.resource.kind != shared_types::AppResourceKind::Deployment
            || target.resource.name != self.app_deployment_name(&target.context.app_id)
            || target.resource.uid.is_empty()
            || target
                .resource
                .resource_version
                .as_deref()
                .is_none_or(str::is_empty)
        {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Invalid captured application start target".into(),
            ));
        }
        match writes.as_mut() {
            Some(writes) => {
                self.claim_app_storage_with_context(
                    &target.context.app_id,
                    Some(&target.context),
                    Some(&mut **writes),
                )
                .await?;
            }
            None => {
                self.claim_app_storage_with_context(
                    &target.context.app_id,
                    Some(&target.context),
                    None,
                )
                .await?;
            }
        }
        // Start-path image alignment only rolls workloads already running a
        // platform-managed image: the pod template's repository must equal the
        // platform reference's repository. Foreign or explicitly pinned images
        // keep their template (spec sandbox-image-version-drift R1); the
        // explicit restart entry keeps its unconditional roll contract.
        let image = match image {
            Some(desired) => {
                if self.template_runs_platform_image(target, desired).await? {
                    Some(desired)
                } else {
                    tracing::warn!(
                        app = %target.context.app_id,
                        desired,
                        "start image alignment skipped: template image is not platform-managed"
                    );
                    None
                }
            }
            None => None,
        };
        let receipt = serde_json::to_string(&target.context).map_err(|error| {
            ContainerRuntimeError::ConfigurationError(format!("Encode start receipt: {error}"))
        })?;
        let resources = if enable_traffic_wake {
            self.compute_start_resources(target, resource_limits)
                .await?
        } else {
            None
        };
        let patch = if enable_traffic_wake {
            app_compute_start_patch(&receipt, image, resources.as_ref())
        } else {
            serde_json::json!({"metadata":{"annotations":{"rcoder.io/compute-start-receipt":receipt}},"spec":{"replicas":1}})
        };
        if let Some(writes) = writes {
            writes.before_write(&target.resource).await?;
        }
        if enable_traffic_wake && (image.is_some() || resources.is_some()) {
            self.patch_captured_app_strategic(&target.resource, patch)
                .await?;
        } else {
            self.patch_captured_app(&target.resource, patch).await?;
        }
        Ok(())
    }

    /// Prepare resource writes that cannot join the Deployment start patch:
    /// `x-resource-storage` expands the per-app PVC first (expand-only; shrink
    /// is ignored, matching update semantics). Keeping this separate from the
    /// start write preserves explicit-rejection vs unknown-outcome evidence.
    pub(crate) async fn prepare_captured_start_resources(
        &self,
        target: &shared_types::UserAppMutationTarget,
        resource_limits: Option<&shared_types::ServiceResourceLimits>,
        writes: Option<&mut dyn container_runtime_api::UserAppWakeWrites>,
    ) -> ContainerRuntimeResult<()> {
        let Some(storage) = resource_limits.and_then(|limits| limits.storage_size.as_deref())
        else {
            return Ok(());
        };
        target
            .context
            .validate_identity(&target.context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        let resize_target = self
            .capture_storage_resize(&target.context)
            .await
            .map_err(ContainerRuntimeError::into_pre_mutation_failure)?;
        match self
            .resize_storage_target(&resize_target, storage, writes)
            .await?
        {
            container_runtime_api::StorageResizeOutcome::Resized { from, to } => info!(
                app = %target.context.app_id,
                %from,
                %to,
                "Application storage expanded before traffic wake start"
            ),
            container_runtime_api::StorageResizeOutcome::AlreadyEqual => {}
            container_runtime_api::StorageResizeOutcome::Noop => {}
            container_runtime_api::StorageResizeOutcome::ShrinkRejected { current, requested } => {
                info!(
                    app = %target.context.app_id,
                    %current,
                    %requested,
                    "Traffic wake header storage shrink ignored; keeping current PVC capacity"
                )
            }
        }
        Ok(())
    }

    /// Cold-started legacy deployments may have empty container resources.
    /// Return a resources object that fills only missing Userapp defaults
    /// (cpu/memory/ephemeral-storage); existing limits and requests are kept.
    async fn compute_start_resources(
        &self,
        target: &shared_types::UserAppMutationTarget,
        resource_limits: Option<&shared_types::ServiceResourceLimits>,
    ) -> ContainerRuntimeResult<Option<serde_json::Value>> {
        let deployment = self
            .deployments_api()
            .get(&target.resource.name)
            .await
            .map_err(|error| {
                ContainerRuntimeError::K8sError(format!(
                    "Read application start resources: {error}"
                ))
                .into_pre_mutation_failure()
            })?;
        if deployment.metadata.uid.as_deref() != Some(target.resource.uid.as_str()) {
            return Err(ContainerRuntimeError::Conflict(
                "Application start target identity changed".into(),
            ));
        }
        let spec = deployment.spec.as_ref().ok_or_else(|| {
            ContainerRuntimeError::ConfigurationError("Application start spec missing".into())
        })?;
        Ok(compute_start_container_resources(spec, resource_limits))
    }

    /// Whether the deployment's current pod template image belongs to the
    /// platform's image repository. Read-only precheck for the start-path
    /// alignment guard; the caller's conditional patch still fences concurrent
    /// mutations, and a UID change between this read and the patch surfaces as
    /// a capture conflict on retry. The app container is matched by name (the
    /// pod may carry sidecars); a template without the named container is
    /// treated as not platform-managed and keeps its image.
    async fn template_runs_platform_image(
        &self,
        target: &shared_types::UserAppMutationTarget,
        platform_reference: &str,
    ) -> ContainerRuntimeResult<bool> {
        let name = self.app_deployment_name(&target.context.app_id);
        let deployment = self.deployments_api().get(&name).await.map_err(|error| {
            ContainerRuntimeError::K8sError(format!("Read application template image: {error}"))
                .into_pre_mutation_failure()
        })?;
        if deployment.metadata.uid.as_deref().unwrap_or_default() != target.resource.uid {
            return Err(ContainerRuntimeError::Conflict(
                "Application start target identity changed".into(),
            ));
        }
        let template_image = deployment
            .spec
            .and_then(|spec| spec.template.spec)
            .and_then(|spec| {
                spec.containers
                    .into_iter()
                    .find(|container| container.name == APP_CONTAINER_NAME)
            })
            .and_then(|container| container.image);
        Ok(template_image
            .as_deref()
            .map(image_repository)
            .is_some_and(|repository| repository == image_repository(platform_reference)))
    }

    pub(crate) async fn stop_captured_target(
        &self,
        target: &shared_types::UserAppMutationTarget,
        wake_on_traffic: bool,
    ) -> ContainerRuntimeResult<()> {
        target
            .context
            .validate_identity(&target.context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        if target.resource.name != self.app_deployment_name(&target.context.app_id) {
            return Err(ContainerRuntimeError::Conflict(
                "Application stop target name changed".into(),
            ));
        }
        let receipt = serde_json::to_string(&target.context).map_err(|error| {
            ContainerRuntimeError::ConfigurationError(format!("Encode stop receipt: {error}"))
        })?;
        self.patch_captured_app(&target.resource, serde_json::json!({
            "metadata":{"annotations":{(WAKE_ON_TRAFFIC_ANNOTATION):wake_on_traffic.to_string(), "rcoder.io/compute-stop-receipt":receipt}},
            "spec":{"replicas":0}
        })).await
    }

    pub(crate) async fn prepare_captured_compute_start(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<shared_types::UserAppComputeStartTarget> {
        use k8s_openapi::api::core::v1::PersistentVolumeClaim;
        target
            .context
            .validate_identity(&target.context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        let deployment = self
            .deployments_api()
            .get(&target.resource.name)
            .await
            .map_err(|e| {
                ContainerRuntimeError::K8sError(format!("Read restart workload: {e}"))
                    .into_pre_mutation_failure()
            })?;
        if target.resource.kind != shared_types::AppResourceKind::Deployment
            || target.resource.name != self.app_deployment_name(&target.context.app_id)
            || deployment.metadata.uid.as_deref() != Some(target.resource.uid.as_str())
            || deployment.metadata.resource_version != target.resource.resource_version
        {
            return Err(ContainerRuntimeError::Conflict(
                "Restart workload changed before volume capture".into(),
            ));
        }
        let annotations = deployment.metadata.annotations.as_ref().ok_or_else(|| {
            ContainerRuntimeError::Conflict("Restart workload identity missing".into())
        })?;
        target
            .context
            .validate_application_metadata(annotations)
            .map_err(ContainerRuntimeError::Conflict)?;
        let spec = deployment.spec.as_ref().ok_or_else(|| {
            ContainerRuntimeError::ConfigurationError("Restart workload spec missing".into())
        })?;
        let pvc_api: kube::Api<PersistentVolumeClaim> =
            kube::Api::namespaced(self.client.clone(), &self.namespace);
        let mut volumes = Vec::new();
        for volume in spec
            .template
            .spec
            .as_ref()
            .and_then(|spec| spec.volumes.as_ref())
            .into_iter()
            .flatten()
        {
            let Some(claim) = volume.persistent_volume_claim.as_ref() else {
                continue;
            };
            let pvc = pvc_api.get(&claim.claim_name).await.map_err(|e| {
                ContainerRuntimeError::K8sError(format!("Read restart volume: {e}"))
                    .into_pre_mutation_failure()
            })?;
            if pvc.metadata.deletion_timestamp.is_some() {
                return Err(ContainerRuntimeError::Conflict(
                    "Restart volume is deleting".into(),
                ));
            }
            let annotations = pvc.metadata.annotations.as_ref().ok_or_else(|| {
                ContainerRuntimeError::Conflict("Restart volume lifecycle is missing".into())
            })?;
            target
                .context
                .validate_application_metadata(annotations)
                .map_err(ContainerRuntimeError::Conflict)?;
            volumes.push(shared_types::AppResourceIdentity {
                kind: shared_types::AppResourceKind::PersistentVolumeClaim,
                name: claim.claim_name.clone(),
                uid: pvc.metadata.uid.ok_or_else(|| {
                    ContainerRuntimeError::ConfigurationError("Restart volume UID missing".into())
                })?,
                resource_version: pvc.metadata.resource_version,
            });
        }
        if volumes.is_empty() {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Restart has no captured workspace volume".into(),
            ));
        }
        Ok(shared_types::UserAppComputeStartTarget {
            target: target.clone(),
            compute_start_single_write: true,
            volumes,
            restart_image: None,
            resources: compute_start_container_resources(spec, None),
        })
    }

    pub(crate) async fn prepare_captured_compute_retry(
        &self,
        captured: &shared_types::UserAppComputeStartTarget,
    ) -> ContainerRuntimeResult<Option<shared_types::UserAppComputeStartTarget>> {
        if !captured.compute_start_single_write {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Original single-write witness is required".into(),
            ));
        }
        let target = &captured.target;
        let deployment = self
            .deployments_api()
            .get(&target.resource.name)
            .await
            .map_err(|e| {
                ContainerRuntimeError::K8sError(format!("Observe original compute start: {e}"))
                    .into_pre_mutation_failure()
            })?;
        if deployment.metadata.uid.as_deref() != Some(target.resource.uid.as_str()) {
            return Err(ContainerRuntimeError::Conflict(
                "Original restart workload was replaced".into(),
            ));
        }
        let applied = deployment
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get("rcoder.io/compute-start-receipt"))
            .map(|value| serde_json::from_str::<shared_types::UserAppExecutionContext>(value))
            .transpose()
            .map_err(|_| {
                ContainerRuntimeError::ConfigurationError("Invalid compute start receipt".into())
            })?;
        if applied.as_ref() == Some(&target.context) {
            return Ok(None);
        }
        if !self.reconcile_captured_compute_stop(target).await? {
            return Err(ContainerRuntimeError::Conflict(
                "Original restart stop is not confirmed".into(),
            ));
        }
        // Use the version from before the stop observation. If a start raced
        // with those reads, preparation rejects that version instead of rebasing.
        let mut refreshed = target.clone();
        refreshed.resource.resource_version = deployment.metadata.resource_version;
        if refreshed
            .resource
            .resource_version
            .as_deref()
            .is_none_or(str::is_empty)
        {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Restart workload version missing".into(),
            ));
        }
        let mut prepared = self.prepare_captured_compute_start(&refreshed).await?;
        prepared.restart_image = captured.restart_image.clone();
        captured
            .verify_same_volumes(&prepared)
            .map_err(ContainerRuntimeError::Conflict)?;
        Ok(Some(prepared))
    }

    pub(crate) async fn fence_captured_compute_write(
        &self,
        captured: &shared_types::UserAppComputeStartTarget,
    ) -> ContainerRuntimeResult<bool> {
        let target = &captured.target;
        target
            .context
            .validate_identity(&target.context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        if !captured.compute_start_single_write
            || captured.volumes.is_empty()
            || target.resource.kind != shared_types::AppResourceKind::Deployment
            || target.resource.name != self.app_deployment_name(&target.context.app_id)
            || target
                .resource
                .resource_version
                .as_deref()
                .is_none_or(str::is_empty)
        {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Conditional compute fencing requires the original single-write witness".into(),
            ));
        }
        let deployment = self
            .deployments_api()
            .get(&target.resource.name)
            .await
            .map_err(|error| {
                ContainerRuntimeError::K8sError(format!("Read compute fence target: {error}"))
            })?;
        if deployment.metadata.uid.as_deref() != Some(target.resource.uid.as_str()) {
            return Err(ContainerRuntimeError::Conflict(
                "Compute fence workload was replaced".into(),
            ));
        }
        let annotations = deployment.metadata.annotations.as_ref().ok_or_else(|| {
            ContainerRuntimeError::Conflict("Compute fence lifecycle missing".into())
        })?;
        target
            .context
            .validate_application_metadata(annotations)
            .map_err(ContainerRuntimeError::Conflict)?;
        if deployment
            .metadata
            .resource_version
            .as_deref()
            .is_none_or(str::is_empty)
        {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Compute fence version missing".into(),
            ));
        }
        if deployment.metadata.resource_version != target.resource.resource_version {
            // The original write either committed already or lost its exact
            // precondition. No rebase is allowed after the operation is superseded.
            return Ok(true);
        }
        // Consume the old version without touching replicas, Pod template or PVC.
        // A racing original compute and this fence cannot both win the same RV.
        let marker = serde_json::to_string(&target.context).map_err(|error| {
            ContainerRuntimeError::ConfigurationError(format!("Encode compute fence: {error}"))
        })?;
        self.patch_captured_app(
            &target.resource,
            serde_json::json!({
                "metadata":{"annotations":{"rcoder.io/compute-start-fence":marker}}
            }),
        )
        .await?;
        // Verify a changed version even if the API considered the patch a no-op.
        let after = self
            .deployments_api()
            .get(&target.resource.name)
            .await
            .map_err(|error| {
                ContainerRuntimeError::K8sError(format!("Verify compute fence: {error}"))
            })?;
        Ok(
            after.metadata.uid.as_deref() == Some(target.resource.uid.as_str())
                && after
                    .metadata
                    .resource_version
                    .as_deref()
                    .is_some_and(|v| !v.is_empty())
                && after.metadata.resource_version != target.resource.resource_version,
        )
    }

    pub(crate) async fn start_captured_compute(
        &self,
        captured: &shared_types::UserAppComputeStartTarget,
    ) -> ContainerRuntimeResult<()> {
        if !captured.compute_start_single_write {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Single-write restart witness required".into(),
            ));
        }
        self.confirm_captured_compute_stopped(&captured.target)
            .await?;
        let fresh = self
            .prepare_captured_compute_start(&captured.target)
            .await?;
        if fresh.volumes.len() != captured.volumes.len()
            || fresh
                .volumes
                .iter()
                .zip(&captured.volumes)
                .any(|(a, b)| a.kind != b.kind || a.name != b.name || a.uid != b.uid)
        {
            return Err(ContainerRuntimeError::Conflict(
                "Restart volume identity changed".into(),
            ));
        }
        let receipt = serde_json::to_string(&captured.target.context).map_err(|e| {
            ContainerRuntimeError::ConfigurationError(format!("Encode compute start receipt: {e}"))
        })?;
        // The caller already drained prior writers and owns the operation lease.
        // No PVC mutation, create, or second runtime write follows this patch.
        let resources = captured.resources.as_ref().or(fresh.resources.as_ref());
        let patch = app_compute_start_patch(&receipt, captured.restart_image.as_deref(), resources);
        if captured.restart_image.is_some() || resources.is_some() {
            self.patch_captured_app_strategic(&captured.target.resource, patch)
                .await
        } else {
            self.patch_captured_app(&captured.target.resource, patch)
                .await
        }
    }

    pub(crate) async fn reconcile_captured_compute_start(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<bool> {
        target
            .context
            .validate_identity(&target.context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        if target.resource.kind != shared_types::AppResourceKind::Deployment
            || target.resource.uid.is_empty()
            || target.resource.name != self.app_deployment_name(&target.context.app_id)
        {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Invalid start recovery target".into(),
            ));
        }
        let Some(deployment) = self
            .deployments_api()
            .get_opt(&target.resource.name)
            .await
            .map_err(|error| {
                ContainerRuntimeError::K8sError(format!("Read start receipt: {error}"))
            })?
        else {
            return Ok(false);
        };
        let receipt = deployment
            .metadata
            .annotations
            .as_ref()
            .and_then(|values| values.get("rcoder.io/compute-start-receipt"))
            .and_then(|value| {
                serde_json::from_str::<shared_types::UserAppExecutionContext>(value).ok()
            });
        if deployment.metadata.uid.as_deref() != Some(target.resource.uid.as_str())
            || receipt.as_ref() != Some(&target.context)
            || !deployment
                .spec
                .as_ref()
                .is_some_and(|spec| spec.replicas == Some(1))
            || !deployment.status.as_ref().is_some_and(|status| {
                status.updated_replicas.unwrap_or(0) > 0
                    && deployment.metadata.generation.is_some_and(|generation| {
                        status
                            .observed_generation
                            .is_some_and(|observed| observed >= generation)
                    })
            })
        {
            return Ok(false);
        }
        // Physical restart ends when this Deployment's current Pod is running.
        // ready_replicas may depend on the user's HTTP readiness probe; a
        // failing application must not hold the compute operation forever.
        self.current_app_compute_pod_running(&deployment).await
    }

    /// Retire the exact resourceVersion used by an unresolved wake PATCH.
    /// Another write at a newer version already excludes the delayed PATCH.
    pub(crate) async fn fence_captured_wake_write(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<bool> {
        use shared_types::AppResourceKind as Kind;
        let context = &target.context;
        context
            .validate_identity(&context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        let resource = &target.resource;
        let valid_name = match resource.kind {
            Kind::Deployment => resource.name == self.app_deployment_name(&context.app_id),
            Kind::PersistentVolumeClaim => {
                resource.name == self.workspace_pvc_name(&context.app_id, &ServiceType::Userapp)?
                    || resource.name == self.app_data_pvc_name(&context.app_id)?
            }
            Kind::Container
            | Kind::StatefulSet
            | Kind::Service
            | Kind::ConfigMap
            | Kind::Secret
            | Kind::HttpRoute
            | Kind::HostPath
            | Kind::File => false,
        };
        let Some(original_version) = resource
            .resource_version
            .as_deref()
            .filter(|v| !v.is_empty())
        else {
            return Ok(false);
        };
        if !valid_name || resource.uid.is_empty() {
            return Ok(false);
        }
        let api = self.deletion_api(resource.kind)?;
        let Some(current) = api.get_opt(&resource.name).await.map_err(|error| {
            ContainerRuntimeError::K8sError(format!("Read captured wake write target: {error}"))
        })?
        else {
            // A delayed UID-conditional write cannot create a missing object.
            return Ok(true);
        };
        if current.metadata.uid.as_deref() != Some(resource.uid.as_str()) {
            return Ok(true);
        }
        let annotations = current.metadata.annotations.as_ref().ok_or_else(|| {
            ContainerRuntimeError::Conflict("Wake write target has no lifecycle".into())
        })?;
        context
            .validate_application_metadata(annotations)
            .map_err(ContainerRuntimeError::Conflict)?;
        let Some(current_version) = current
            .metadata
            .resource_version
            .as_deref()
            .filter(|v| !v.is_empty())
        else {
            return Ok(false);
        };
        if current_version != original_version {
            return Ok(true);
        }
        let patch = serde_json::json!({
            "metadata": {
                "uid": resource.uid,
                "resourceVersion": original_version,
                "annotations": {
                    "rcoder.io/traffic-wake-write-fence": format!("{}:{original_version}", context.operation_id)
                }
            }
        });
        let fenced = api
            .patch(
                &resource.name,
                &PatchParams::default(),
                &Patch::Merge(&patch),
            )
            .await
            .map_err(|error| {
                crate::runtime::builder_completion::k8s_error(
                    format!("Fence captured wake write: {error}"),
                    error,
                )
            })?;
        Ok(
            fenced.metadata.uid.as_deref() == Some(resource.uid.as_str())
                && fenced
                    .metadata
                    .resource_version
                    .as_deref()
                    .is_some_and(|v| !v.is_empty() && v != original_version),
        )
    }

    async fn current_app_compute_pod_running(
        &self,
        deployment: &k8s_openapi::api::apps::v1::Deployment,
    ) -> ContainerRuntimeResult<bool> {
        use k8s_openapi::api::{apps::v1::ReplicaSet, core::v1::Pod};
        use kube::{Api, api::ListParams};

        let Some(deployment_uid) = deployment.metadata.uid.as_deref() else {
            return Ok(false);
        };
        let Some(revision) = deployment
            .metadata
            .annotations
            .as_ref()
            .and_then(|annotations| annotations.get("deployment.kubernetes.io/revision"))
        else {
            return Ok(false);
        };
        let Some(selector) = deployment.spec.as_ref().map(|spec| &spec.selector) else {
            return Ok(false);
        };
        if selector
            .match_expressions
            .as_ref()
            .is_some_and(|expressions| !expressions.is_empty())
        {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Unsupported application selector during compute observation".into(),
            ));
        }
        let Some(labels) = selector
            .match_labels
            .as_ref()
            .filter(|labels| !labels.is_empty())
        else {
            return Ok(false);
        };
        let label_selector = labels
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join(",");
        let params = ListParams::default().labels(&label_selector);
        let replica_sets: Api<ReplicaSet> = Api::namespaced(self.client.clone(), &self.namespace);
        let current_rs_uids: std::collections::HashSet<String> = replica_sets
            .list(&params)
            .await
            .map_err(|error| {
                ContainerRuntimeError::K8sError(format!("Observe compute ReplicaSets: {error}"))
            })?
            .items
            .into_iter()
            .filter(|rs| {
                rs.metadata.deletion_timestamp.is_none()
                    && rs.metadata.owner_references.as_ref().is_some_and(|owners| {
                        owners.iter().any(|owner| owner.uid == deployment_uid)
                    })
                    && rs.metadata.annotations.as_ref().is_some_and(|annotations| {
                        annotations.get("deployment.kubernetes.io/revision") == Some(revision)
                    })
                    && rs
                        .spec
                        .as_ref()
                        .is_some_and(|spec| spec.replicas.unwrap_or(0) > 0)
            })
            .filter_map(|rs| rs.metadata.uid)
            .collect();
        if current_rs_uids.is_empty() {
            return Ok(false);
        }
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        Ok(pods
            .list(&params)
            .await
            .map_err(|error| {
                ContainerRuntimeError::K8sError(format!("Observe compute Pods: {error}"))
            })?
            .items
            .iter()
            .any(|pod| {
                pod.metadata.deletion_timestamp.is_none()
                    && pod
                        .metadata
                        .owner_references
                        .as_ref()
                        .is_some_and(|owners| {
                            owners
                                .iter()
                                .any(|owner| current_rs_uids.contains(&owner.uid))
                        })
                    && pod.status.as_ref().is_some_and(|status| {
                        status
                            .container_statuses
                            .as_ref()
                            .is_some_and(|containers| {
                                containers.iter().any(|container| {
                                    container.name == APP_CONTAINER_NAME
                                        && container
                                            .state
                                            .as_ref()
                                            .is_some_and(|state| state.running.is_some())
                                })
                            })
                    })
            }))
    }

    pub(crate) async fn reconcile_captured_compute_stop(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<bool> {
        target
            .context
            .validate_identity(&target.context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        if target.resource.kind != shared_types::AppResourceKind::Deployment
            || target.resource.name != self.app_deployment_name(&target.context.app_id)
            || target.resource.uid.is_empty()
        {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Invalid stop recovery target".into(),
            ));
        }
        let matches = |deployment: &k8s_openapi::api::apps::v1::Deployment| {
            deployment.metadata.uid.as_deref() == Some(target.resource.uid.as_str())
                && deployment
                    .spec
                    .as_ref()
                    .is_some_and(|spec| spec.replicas == Some(0))
                && deployment
                    .metadata
                    .annotations
                    .as_ref()
                    .and_then(|a| a.get("rcoder.io/compute-stop-receipt"))
                    .and_then(|s| {
                        serde_json::from_str::<shared_types::UserAppExecutionContext>(s).ok()
                    })
                    .is_some_and(|context| context == target.context)
        };
        let deployments = self.deployments_api();
        let before = deployments
            .get_opt(&target.resource.name)
            .await
            .map_err(|e| ContainerRuntimeError::K8sError(format!("Read stop receipt: {e}")))?;
        if !before.as_ref().is_some_and(matches) {
            return Ok(false);
        }
        self.confirm_captured_compute_stopped(target).await?;
        let after = deployments
            .get_opt(&target.resource.name)
            .await
            .map_err(|e| ContainerRuntimeError::K8sError(format!("Recheck stop receipt: {e}")))?;
        Ok(after.as_ref().is_some_and(matches))
    }

    pub(crate) async fn confirm_captured_compute_stopped(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<()> {
        target
            .context
            .validate_identity(&target.context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        if target.resource.kind != shared_types::AppResourceKind::Deployment
            || target.resource.uid.is_empty()
            || target.resource.name != self.app_deployment_name(&target.context.app_id)
        {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Invalid captured stop confirmation target".into(),
            ));
        }

        use k8s_openapi::api::{apps::v1::Deployment, core::v1::Pod};
        let deployments: kube::Api<Deployment> =
            kube::Api::namespaced(self.client.clone(), &self.namespace);
        let pods: kube::Api<Pod> = kube::Api::namespaced(self.client.clone(), &self.namespace);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
        loop {
            let deployment = deployments.get(&target.resource.name).await.map_err(|e| {
                ContainerRuntimeError::K8sError(format!("Confirm stopped deployment: {e}"))
            })?;
            if deployment.metadata.uid.as_deref() != Some(target.resource.uid.as_str()) {
                return Err(ContainerRuntimeError::Conflict(
                    "Stopped deployment identity changed".into(),
                ));
            }
            let spec = deployment.spec.as_ref().ok_or_else(|| {
                ContainerRuntimeError::ConfigurationError("Deployment spec missing".into())
            })?;
            if spec.replicas != Some(0) {
                return Err(ContainerRuntimeError::Conflict(
                    "Deployment no longer has a stop intent".into(),
                ));
            }
            // Generated application selectors are exact matchLabels. Refuse an
            // unsupported selector rather than accidentally overlooking old Pods.
            if spec
                .selector
                .match_expressions
                .as_ref()
                .is_some_and(|v| !v.is_empty())
            {
                return Err(ContainerRuntimeError::ConfigurationError(
                    "Unsupported application selector".into(),
                ));
            }
            let labels = spec
                .selector
                .match_labels
                .as_ref()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    ContainerRuntimeError::ConfigurationError("Application selector missing".into())
                })?;
            let selector = labels
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(",");
            let remaining = pods
                .list(&kube::api::ListParams::default().labels(&selector))
                .await
                .map_err(|e| {
                    ContainerRuntimeError::K8sError(format!("Confirm old Pods exited: {e}"))
                })?;
            if remaining.items.is_empty() {
                let confirmed = deployments.get(&target.resource.name).await.map_err(|e| {
                    ContainerRuntimeError::K8sError(format!("Recheck stopped deployment: {e}"))
                })?;
                if confirmed.metadata.uid == deployment.metadata.uid
                    && confirmed.metadata.resource_version == deployment.metadata.resource_version
                {
                    return Ok(());
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(ContainerRuntimeError::Conflict(
                    "Old compute exit remains unconfirmed".into(),
                ));
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }
}

impl KubernetesRuntime {
    /// Receipt-free positive running observation of the captured Deployment:
    /// spec.replicas >= 1 (desired) AND status.replicas > 0 (executing per
    /// the controller's own report). Readiness is not judged; a crashing pod
    /// still observes as running because the question is whether the captured
    /// write surface kept its desired replicas (a stop write would have
    /// zeroed the spec). Read-only with a recheck.
    pub(crate) async fn observe_captured_app_running(
        &self,
        target: &shared_types::UserAppMutationTarget,
    ) -> ContainerRuntimeResult<bool> {
        target
            .context
            .validate_identity(&target.context.app_id)
            .map_err(ContainerRuntimeError::ConfigurationError)?;
        if target.resource.kind != shared_types::AppResourceKind::Deployment
            || target.resource.uid.is_empty()
            || target.resource.name != self.app_deployment_name(&target.context.app_id)
        {
            return Err(ContainerRuntimeError::ConfigurationError(
                "Invalid running observation target".into(),
            ));
        }
        let exact_uid =
            |deployment: &k8s_openapi::api::apps::v1::Deployment| -> ContainerRuntimeResult<bool> {
                if deployment.metadata.uid.as_deref() != Some(target.resource.uid.as_str()) {
                    return Err(ContainerRuntimeError::Conflict(
                        "Captured application changed during running observation".into(),
                    ));
                }
                Ok(true)
            };
        let desired_and_executing = |deployment: &k8s_openapi::api::apps::v1::Deployment| {
            deployment
                .spec
                .as_ref()
                .and_then(|spec| spec.replicas)
                .is_some_and(|replicas| replicas >= 1)
                && deployment
                    .status
                    .as_ref()
                    .and_then(|status| status.replicas)
                    .is_some_and(|replicas| replicas > 0)
        };
        let current = self
            .deployments_api()
            .get_opt(&target.resource.name)
            .await
            .map_err(|error| {
                ContainerRuntimeError::K8sError(format!("Read running application: {error}"))
            })?;
        let Some(current) = current else {
            return Ok(false);
        };
        exact_uid(&current)?;
        if !desired_and_executing(&current) {
            return Ok(false);
        }
        let after = self
            .deployments_api()
            .get_opt(&target.resource.name)
            .await
            .map_err(|error| {
                ContainerRuntimeError::K8sError(format!("Recheck running application: {error}"))
            })?;
        let Some(after) = after else {
            return Ok(false);
        };
        exact_uid(&after)?;
        Ok(desired_and_executing(&after))
    }
}

/// Build the container resources object for a compute-start patch.
///
/// Explicit request-scoped `x-resource-*` overrides win for cpu/memory/
/// ephemeral-storage (requests stay decoupled and never exceed the limit).
/// Missing fields otherwise receive Userapp defaults; existing values and
/// unrelated keys (such as hugepages) stay byte-identical.
#[cfg(feature = "kubernetes")]
fn compute_start_container_resources(
    spec: &k8s_openapi::api::apps::v1::DeploymentSpec,
    overrides: Option<&shared_types::ServiceResourceLimits>,
) -> Option<serde_json::Value> {
    let container = spec
        .template
        .spec
        .as_ref()?
        .containers
        .iter()
        .find(|container| container.name == APP_CONTAINER_NAME)?;
    let resources = container.resources.as_ref();
    let mut limits: serde_json::Map<String, serde_json::Value> = resources
        .and_then(|resources| resources.limits.as_ref())
        .map(|limits| {
            limits
                .iter()
                .map(|(key, value)| (key.clone(), serde_json::Value::String(value.0.clone())))
                .collect()
        })
        .unwrap_or_default();
    let mut requests: serde_json::Map<String, serde_json::Value> = resources
        .and_then(|resources| resources.requests.as_ref())
        .map(|requests| {
            requests
                .iter()
                .map(|(key, value)| (key.clone(), serde_json::Value::String(value.0.clone())))
                .collect()
        })
        .unwrap_or_default();
    let original_limits = limits.clone();
    let original_requests = requests.clone();
    if let Some(cpu) = overrides.and_then(|limits| limits.cpu) {
        let cpu = format!("{cpu}");
        let request = shared_types::parse_cpu_quantity(&cpu)
            .filter(|cores| *cores < 0.05)
            .map(|_| cpu.clone())
            .unwrap_or_else(|| "50m".to_owned());
        limits.insert("cpu".into(), cpu.into());
        requests.insert("cpu".into(), request.into());
    }
    if let Some(memory) = overrides.and_then(|limits| limits.memory) {
        let memory = format!("{memory:.0}");
        let request = super::super::k8s_app_helpers::min_memory_request(&memory);
        limits.insert("memory".into(), memory.into());
        requests.insert("memory".into(), request.into());
    }
    if let Some(ephemeral) = overrides
        .and_then(|limits| limits.ephemeral_storage_limit.clone())
        .filter(|value| !value.trim().is_empty())
    {
        limits.insert("ephemeral-storage".into(), ephemeral.into());
        requests.insert("ephemeral-storage".into(), "512Mi".into());
    }
    for (key, default_limit, default_request) in [
        ("cpu", shared_types::DEFAULT_USERAPP_CPU_LIMIT, "50m"),
        ("memory", shared_types::DEFAULT_USERAPP_MEMORY_LIMIT, "1Gi"),
        (
            "ephemeral-storage",
            shared_types::DEFAULT_USERAPP_EPHEMERAL_STORAGE_LIMIT,
            "512Mi",
        ),
    ] {
        if limits.contains_key(key) {
            continue;
        }
        // If a legacy template already declares a request above the default
        // limit, keep the limit above that request (K8s rejects request > limit).
        let limit = requests
            .get(key)
            .and_then(|value| value.as_str())
            .filter(|request| quantity_exceeds(request, default_limit, key))
            .map(str::to_owned)
            .unwrap_or_else(|| default_limit.to_owned());
        limits.insert(key.into(), limit.into());
        if !requests.contains_key(key) {
            requests.insert(key.into(), default_request.into());
        }
    }
    if limits == original_limits && requests == original_requests {
        return None;
    }
    Some(serde_json::json!({
        "limits": limits,
        "requests": requests
    }))
}

#[cfg(feature = "kubernetes")]
fn quantity_exceeds(request: &str, default_limit: &str, key: &str) -> bool {
    if key == "cpu" {
        matches!(
            (
                shared_types::parse_cpu_quantity(request),
                shared_types::parse_cpu_quantity(default_limit),
            ),
            (Some(request), Some(limit)) if request > limit
        )
    } else {
        matches!(
            (
                shared_types::parse_memory_quantity(request),
                shared_types::parse_memory_quantity(default_limit),
            ),
            (Some(request), Some(limit)) if request > limit
        )
    }
}

#[cfg(all(test, feature = "kubernetes"))]
mod compute_start_resources_tests {
    use super::compute_start_container_resources;
    use k8s_openapi::api::apps::v1::DeploymentSpec;

    fn spec(resources: serde_json::Value) -> DeploymentSpec {
        serde_json::from_value(serde_json::json!({
            "replicas": 0,
            "selector": {"matchLabels": {"app": "test"}},
            "template": {
                "metadata": {"labels": {"app": "test"}},
                "spec": {"containers": [{"name": "app", "image": "img", "resources": resources}]}
            }
        }))
        .expect("deployment spec")
    }

    #[test]
    fn empty_resources_get_all_userapp_defaults() {
        let resources = compute_start_container_resources(&spec(serde_json::json!({})), None)
            .expect("defaults must be filled");
        assert_eq!(resources["limits"]["cpu"], "2");
        assert_eq!(resources["limits"]["memory"], "6Gi");
        assert_eq!(resources["limits"]["ephemeral-storage"], "50Gi");
        assert_eq!(resources["requests"]["cpu"], "50m");
        assert_eq!(resources["requests"]["memory"], "1Gi");
        assert_eq!(resources["requests"]["ephemeral-storage"], "512Mi");
    }

    #[test]
    fn complete_resources_are_left_untouched() {
        let complete = serde_json::json!({
            "limits": {"cpu": "4", "memory": "8Gi", "ephemeral-storage": "20Gi"},
            "requests": {"cpu": "100m", "memory": "2Gi", "ephemeral-storage": "1Gi"}
        });
        assert!(compute_start_container_resources(&spec(complete), None).is_none());
    }

    #[test]
    fn unrelated_resource_keys_are_preserved() {
        let partial = serde_json::json!({
            "limits": {"cpu": "4", "hugepages-2Mi": "1Gi"},
            "requests": {"cpu": "100m", "hugepages-2Mi": "1Gi"}
        });
        let resources = compute_start_container_resources(&spec(partial), None)
            .expect("missing defaults must be filled");
        assert_eq!(resources["limits"]["cpu"], "4");
        assert_eq!(resources["limits"]["hugepages-2Mi"], "1Gi");
        assert_eq!(resources["requests"]["cpu"], "100m");
        assert_eq!(resources["requests"]["hugepages-2Mi"], "1Gi");
        assert_eq!(resources["limits"]["memory"], "6Gi");
        assert_eq!(resources["limits"]["ephemeral-storage"], "50Gi");
    }

    #[test]
    fn limit_default_stays_above_existing_higher_request() {
        let partial = serde_json::json!({
            "requests": {"cpu": "8", "memory": "12Gi", "ephemeral-storage": "60Gi"}
        });
        let resources = compute_start_container_resources(&spec(partial), None)
            .expect("missing defaults must be filled");
        assert_eq!(resources["limits"]["cpu"], "8");
        assert_eq!(resources["limits"]["memory"], "12Gi");
        assert_eq!(resources["limits"]["ephemeral-storage"], "60Gi");
        assert_eq!(resources["requests"]["cpu"], "8");
    }

    #[test]
    fn missing_fields_are_filled_and_existing_values_preserved() {
        let partial = serde_json::json!({
            "limits": {"cpu": "4", "memory": "8Gi"},
            "requests": {"cpu": "100m"}
        });
        let resources = compute_start_container_resources(&spec(partial), None)
            .expect("ephemeral default must be filled");
        assert_eq!(resources["limits"]["cpu"], "4");
        assert_eq!(resources["limits"]["memory"], "8Gi");
        assert_eq!(resources["limits"]["ephemeral-storage"], "50Gi");
        assert_eq!(resources["requests"]["cpu"], "100m");
        assert_eq!(resources["requests"]["ephemeral-storage"], "512Mi");
        assert!(
            resources["requests"].get("memory").is_none(),
            "existing missing memory request stays absent"
        );
    }
    #[test]
    fn request_resource_overrides_replace_limits_and_keep_decoupled_requests() {
        let partial = serde_json::json!({
            "limits": {"cpu": "1", "memory": "2Gi", "hugepages-2Mi": "1Gi"},
            "requests": {"cpu": "100m", "memory": "1Gi", "hugepages-2Mi": "1Gi"}
        });
        let overrides = shared_types::ServiceResourceLimits {
            cpu: Some(4.0),
            memory: Some(8_589_934_592.0),
            storage_size: Some("150Gi".into()),
            ..Default::default()
        };
        let resources = compute_start_container_resources(&spec(partial), Some(&overrides))
            .expect("overrides must update resources");
        assert_eq!(resources["limits"]["cpu"], "4");
        assert_eq!(resources["limits"]["memory"], "8589934592");
        assert_eq!(resources["limits"]["ephemeral-storage"], "50Gi");
        assert_eq!(resources["limits"]["hugepages-2Mi"], "1Gi");
        assert_eq!(resources["requests"]["cpu"], "50m");
        assert_eq!(resources["requests"]["memory"], "1Gi");
        assert_eq!(resources["requests"]["ephemeral-storage"], "512Mi");
        assert_eq!(resources["requests"]["hugepages-2Mi"], "1Gi");
    }

    #[test]
    fn tiny_cpu_override_keeps_request_within_limit() {
        let overrides = shared_types::ServiceResourceLimits {
            cpu: Some(0.01),
            ..Default::default()
        };
        let resources =
            compute_start_container_resources(&spec(serde_json::json!({})), Some(&overrides))
                .expect("cpu override must update resources");
        assert_eq!(resources["limits"]["cpu"], "0.01");
        assert_eq!(resources["requests"]["cpu"], "0.01");
    }

    #[test]
    fn small_memory_override_keeps_request_within_limit() {
        let overrides = shared_types::ServiceResourceLimits {
            memory: Some(536_000_000.0),
            ..Default::default()
        };
        let resources =
            compute_start_container_resources(&spec(serde_json::json!({})), Some(&overrides))
                .expect("memory override must update resources");
        assert_eq!(resources["limits"]["memory"], "536000000");
        assert_eq!(resources["requests"]["memory"], "536000000");
    }

    #[test]
    fn storage_override_does_not_rewrite_container_resources_without_cpu_memory() {
        let complete = serde_json::json!({
            "limits": {"cpu": "4", "memory": "8Gi", "ephemeral-storage": "20Gi"},
            "requests": {"cpu": "100m", "memory": "2Gi", "ephemeral-storage": "1Gi"}
        });
        let overrides = shared_types::ServiceResourceLimits {
            storage_size: Some("150Gi".into()),
            ..Default::default()
        };
        assert!(compute_start_container_resources(&spec(complete), Some(&overrides)).is_none());
    }
}
