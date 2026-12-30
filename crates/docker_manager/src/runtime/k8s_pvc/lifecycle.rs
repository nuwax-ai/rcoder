//! PVC ensure/destroy 核心。ensure 核心（workspace 卷）：存在检查/terminating
//! 等待/SC 漂移可见/创建重试；destroy 核心：幂等删除 + 60s Terminating 等待 →
//! 强删 grace=0（另被 Userapp data 卷存量兜底回收复用）。

#[cfg(feature = "kubernetes")]
use container_runtime_api::{ContainerRuntimeError, ContainerRuntimeResult};
#[cfg(feature = "kubernetes")]
use k8s_openapi::api::core::v1::{
    PersistentVolumeClaim, PersistentVolumeClaimSpec, VolumeResourceRequirements,
};
#[cfg(feature = "kubernetes")]
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
#[cfg(feature = "kubernetes")]
use kube::api::{ObjectMeta, PostParams};
#[cfg(feature = "kubernetes")]
use std::collections::BTreeMap;
#[cfg(feature = "kubernetes")]
use tracing::{info, warn};

#[cfg(feature = "kubernetes")]
use crate::runtime::kubernetes_runtime::KubernetesRuntime;

#[cfg(feature = "kubernetes")]
impl KubernetesRuntime {
    /// PVC ensure 核心（workspace 卷）：存在检查/terminating
    /// 等待/SC 漂移可见/创建重试。`service_type_label` 仅作为 PVC label 值；
    /// `extra_labels` 供按业务维度聚合（builder 复合键时代的 app-id/identifier
    /// ——孤儿 PVC 的聚合清理依赖 label 而非从 STS 反查）。
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn ensure_pvc_core(
        &self,
        pvc_name: &str,
        service_type_label: &str,
        access_mode: String,
        storage_class_name: Option<String>,
        requested_storage_size: Option<&str>,
        default_storage_size: &str,
        context: Option<&shared_types::UserAppExecutionContext>,
        extra_labels: &[(String, String)],
        auto_expand_storage: bool,
    ) -> ContainerRuntimeResult<()> {
        // Check if PVC already exists and its state
        let (pvc_status, existing_sc, existing_pvc) = match self.pvcs().get(pvc_name).await {
            Ok(pvc) => {
                if let Some(context) = context {
                    validate_owned_pvc(&pvc.metadata, service_type_label, context)?;
                    validate_owned_pvc_configuration(
                        &pvc,
                        pvc_name,
                        &access_mode,
                        storage_class_name.as_deref(),
                        None,
                    )?;
                }
                let sc = pvc
                    .spec
                    .as_ref()
                    .and_then(|sp| sp.storage_class_name.clone());
                if pvc.metadata.deletion_timestamp.is_some() {
                    if service_type_label == shared_types::ServiceType::Userapp.to_string() {
                        return Err(ContainerRuntimeError::Conflict(format!(
                            "application PVC {pvc_name} is terminating"
                        )));
                    }
                    // PVC is in Terminating state — it's being deleted.
                    // We must wait for it to be fully removed before creating a new one,
                    // otherwise the new pod will reference a PVC that's about to disappear.
                    info!(
                        "[K8S] PVC {} is in Terminating state, waiting for deletion to complete...",
                        pvc_name
                    );
                    ("terminating", sc, Some(pvc))
                } else {
                    info!("[K8S] PVC {} already exists and is active", pvc_name);
                    ("active", sc, Some(pvc))
                }
            }
            Err(kube::Error::Api(ae)) if ae.code == 404 => ("not_found", None, None),
            Err(e) => {
                return Err(crate::runtime::builder_completion::k8s_error(
                    format!("Failed to check PVC '{}': {}", pvc_name, e),
                    e,
                ));
            }
        };

        match pvc_status {
            "active" => {
                // 漂移可见：既有 PVC 的 storageClassName 与期望不一致
                // （env 切换前创建/运维预建）时 warn——静默复用会让存储语义与配置脱节。
                // PVC 未显式设 SC（None）= 用集群 default，不比对。
                let expected_sc = storage_class_name.clone();
                if let (Some(existing), Some(expected)) = (&existing_sc, &expected_sc)
                    && existing != expected
                {
                    warn!(
                        "[K8S] PVC {} storageClassName={existing:?} differs from expected {expected:?} (service_type={service_type_label}): reusing existing, storage semantics may drift",
                        pvc_name
                    );
                }
                // PVC exists and is not being deleted — reuse it.
                // WaitForFirstConsumer PVCs will be Bound once a Pod referencing them is scheduled.
                // 漂移可见：既有 PVC 的 accessModes/storageClassName 与本 service_type
                // 期望不一致（env 切换前创建/运维预建）时 warn——静默复用会让 RWO
                // 单容器独占的调度假设与实际存储能力脱节。
                if context.is_some() {
                    // 生命周期归属卷：None 表示复用现有容量（不拿新建默认值比较）；
                    // 显式目标只在扩容量时 patch，缩容忽略继续复用（显式缩容的 400
                    // 语义由 update 编排层在进入本层前裁决）。
                    if let Some(requested) = requested_storage_size
                        && let Some(pvc) = existing_pvc.as_ref()
                    {
                        self.reconcile_pvc_capacity(pvc_name, pvc, requested)
                            .await?;
                    }
                } else if auto_expand_storage {
                    // 自动扩容仅适用于与期望同存储后端/访问模式的存量 RBD 卷；
                    // 旧 CephFS 等同名卷不能被改容量（可能不支持扩容或语义错位）。
                    let backend_matches = existing_pvc.as_ref().is_some_and(|pvc| {
                        let spec = pvc.spec.as_ref();
                        let access_ok = spec
                            .and_then(|spec| spec.access_modes.as_ref())
                            .is_some_and(|modes| modes.len() == 1 && modes[0] == access_mode);
                        let storage_class_ok =
                            existing_sc.as_deref() == storage_class_name.as_deref();
                        access_ok && storage_class_ok
                    });
                    if backend_matches && let Some(pvc) = existing_pvc.as_ref() {
                        let target = requested_storage_size.unwrap_or(default_storage_size);
                        self.reconcile_pvc_capacity(pvc_name, pvc, target).await?;
                    } else if existing_pvc.is_some() {
                        warn!(
                            "[K8S] PVC {} existing storage backend/access mode differs from expected RBD configuration; skipping automatic expansion",
                            pvc_name
                        );
                    }
                }
                info!(
                    "[K8S] PVC {} already exists, skipping Bound check (WaitForFirstConsumer)",
                    pvc_name
                );
                return Ok(());
            }
            "terminating" => {
                // PVC is being deleted — wait for it to be fully removed, then create a new one.
                let wait_start = std::time::Instant::now();
                let max_wait = std::time::Duration::from_secs(60);
                loop {
                    match self.pvcs().get(pvc_name).await {
                        Err(kube::Error::Api(ae)) if ae.code == 404 => {
                            info!(
                                "[K8S] PVC {} fully deleted after {:.1}s, will create new one",
                                pvc_name,
                                wait_start.elapsed().as_secs_f64()
                            );
                            break;
                        }
                        Ok(_) => {
                            if wait_start.elapsed() > max_wait {
                                // Force delete the PVC if it's stuck
                                warn!(
                                    "[K8S] PVC {} stuck in Terminating for {:.1}s, force deleting",
                                    pvc_name,
                                    wait_start.elapsed().as_secs_f64()
                                );
                                // step-D 写面 fencing：强删同样带 uid+RV 前置（身份
                                // 现读现用，防误删同名新代资源）。
                                let mut dp =
                                    match self.pvcs().get(pvc_name).await {
                                        Ok(live) => super::super::k8s_runtime_helpers::conditioned_delete_params(
                                            &live.metadata,
                                            None,
                                        )?,
                                        Err(e) => {
                                            return Err(crate::runtime::builder_completion::k8s_error(
                                                format!("get PVC {pvc_name} before force delete: {e}"),
                                                e,
                                            ));
                                        }
                                    };
                                dp.grace_period_seconds = Some(0);
                                if let Err(e) = self.pvcs().delete(pvc_name, &dp).await {
                                    return Err(crate::runtime::builder_completion::k8s_error(
                                        format!("force delete PVC {pvc_name}: {e}"),
                                        e,
                                    ));
                                }
                                // Wait a bit more for the API to reflect the deletion
                                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                                break;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        }
                        Err(e) => {
                            // 非 404 错误（transport/auth/RBAC 瞬时故障）：不假定 PVC 已删，
                            // 继续轮询（对齐 destroy_workspace_pvc），避免误判已删后重建撞 409。
                            // 同样受 max_wait 约束，超时则跳出由上层重建兜底。
                            if wait_start.elapsed() > max_wait {
                                warn!(
                                    "[K8S] PVC {} get kept failing (non-404) for {:.1}s; stop waiting",
                                    pvc_name,
                                    wait_start.elapsed().as_secs_f64()
                                );
                                break;
                            }
                            warn!(
                                "[K8S] PVC {} get failed during Terminating wait, keep polling: {}",
                                pvc_name, e
                            );
                            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        }
                    }
                }
                // PVC 已删 (404/强删/error), 将重建新 PVC (新 CephFS subvolume UUID) →
                // invalidate subvolPath 缓存 (旧 subvolPath 不再对应此 PVC; 不清则 resolve 命中脏值,
                // rcoder 经挂根读老 subvol 而 pod 挂新 PVC → 数据面分裂)
                self.subvolume_path_cache.write().await.remove(pvc_name);
            }
            _ => {
                // "not_found" — PVC 不存在, 将创建。清可能陈旧的 subvolPath cache
                // (运维 kubectl delete pvc 后重建场景: 新 PVC 新 ceph subvol UUID,
                // 旧 cache 导致 resolve 返回旧 subvol → 数据面分裂)
                self.subvolume_path_cache.write().await.remove(pvc_name);
            }
        }
        // If not found or terminated, create it (falls through to creation logic below)
        let create_storage_size = requested_storage_size.unwrap_or(default_storage_size);

        let pvc = PersistentVolumeClaim {
            metadata: ObjectMeta {
                name: Some(pvc_name.to_string()),
                namespace: Some(self.namespace.clone()),
                annotations: context.map(|context| {
                    let mut metadata = context.resource_metadata();
                    metadata.insert(
                        "rcoder.io/storage-use-operation".into(),
                        context.operation_id.clone(),
                    );
                    metadata
                }),
                labels: Some({
                    let mut m = BTreeMap::new();
                    m.insert("app".to_string(), "rcoder".to_string());
                    m.insert(
                        "app.kubernetes.io/managed-by".to_string(),
                        "rcoder-runtime".to_string(),
                    );
                    m.insert("service_type".to_string(), service_type_label.to_string());
                    for (k, v) in extra_labels {
                        m.insert(k.clone(), v.clone());
                    }
                    m
                }),
                ..Default::default()
            },
            spec: Some(PersistentVolumeClaimSpec {
                // access_mode/storage_class_name 由调用方按卷型决定:
                // Userapp 域（运行卷/开发卷/data 卷）RWO RBD 单容器独占,
                // 其余用全局配置。
                access_modes: Some(vec![access_mode.clone()]),
                storage_class_name: storage_class_name.clone(),
                resources: Some(VolumeResourceRequirements {
                    requests: Some({
                        let mut r = BTreeMap::new();
                        r.insert(
                            "storage".to_string(),
                            Quantity(create_storage_size.to_string()),
                        );
                        r
                    }),
                    ..Default::default()
                }),
                volume_name: None,
                ..Default::default()
            }),
            status: None,
        };

        // Retry create up to 5 times to handle race condition:
        // After force-delete, the PVC may still exist in "Deleting" state briefly.
        // K8s returns 409 AlreadyExists in this case.
        let create_start = std::time::Instant::now();
        let max_create_wait = std::time::Duration::from_secs(30);
        loop {
            match self.pvcs().create(&PostParams::default(), &pvc).await {
                Ok(pvc_created) => {
                    if let Some(context) = context {
                        validate_owned_pvc(&pvc_created.metadata, service_type_label, context)?;
                        validate_owned_pvc_configuration(
                            &pvc_created,
                            pvc_name,
                            &access_mode,
                            storage_class_name.as_deref(),
                            Some(create_storage_size),
                        )?;
                    }
                    info!(
                        "[K8S] PVC {} created successfully",
                        pvc_created.metadata.name.as_deref().unwrap_or("unknown")
                    );
                    return Ok(());
                }
                Err(kube::Error::Api(ae)) if ae.code == 409 => {
                    if let Some(context) = context {
                        let winner = self.pvcs().get(pvc_name).await.map_err(|error| {
                            crate::runtime::builder_completion::k8s_error(
                                format!("Read competing PVC creation {pvc_name}: {error}"),
                                error,
                            )
                        })?;
                        validate_owned_pvc(&winner.metadata, service_type_label, context)?;
                        validate_owned_pvc_configuration(
                            &winner,
                            pvc_name,
                            &access_mode,
                            storage_class_name.as_deref(),
                            Some(create_storage_size),
                        )?;
                        return Ok(());
                    }
                    if create_start.elapsed() > max_create_wait {
                        return Err(crate::runtime::builder_completion::k8s_error(
                            format!("create PVC {pvc_name}: conflict retry budget exhausted"),
                            kube::Error::Api(ae),
                        ));
                    }
                    warn!(
                        "[K8S] PVC {} still being deleted (409), retrying in 2s... (elapsed {:.1}s)",
                        pvc_name,
                        create_start.elapsed().as_secs_f64()
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
                Err(e) => {
                    return Err(crate::runtime::builder_completion::k8s_error(
                        format!("Failed to create PVC '{}': {}", pvc_name, e),
                        e,
                    ));
                }
            }
        }
    }

    /// 既有 PVC 容量收敛（调大自动 patch、调小仅告警不阻塞启动/复用）。
    ///
    /// 适用于 per-agent RBD 卷与生命周期归属 Userapp 卷的 ensure 路径：
    /// 请求值更大时带 uid/resourceVersion 前置 patch 扩容；更小或等量时保留
    /// 现有容量并继续，不阻塞容器启动/复用；扩容 patch 失败原样上抛。
    async fn reconcile_pvc_capacity(
        &self,
        pvc_name: &str,
        pvc: &PersistentVolumeClaim,
        requested_size: &str,
    ) -> ContainerRuntimeResult<()> {
        let current = pvc
            .spec
            .as_ref()
            .and_then(|spec| spec.resources.as_ref())
            .and_then(|resources| resources.requests.as_ref())
            .and_then(|requests| requests.get("storage"))
            .map(|quantity| quantity.0.as_str())
            .ok_or_else(|| {
                ContainerRuntimeError::ConfigurationError(format!(
                    "PVC '{pvc_name}' has no spec.resources.requests.storage"
                ))
            })?;
        match super::compare_storage_quantity(current, requested_size) {
            super::StorageVerdict::Equal => {
                info!("[K8S] PVC {} storage size unchanged: {}", pvc_name, current);
                Ok(())
            }
            super::StorageVerdict::Shrink => {
                warn!(
                    "[K8S] PVC {} requested storage {} is smaller than current {}; shrinking is unsupported, keeping current capacity and continuing",
                    pvc_name, requested_size, current
                );
                Ok(())
            }
            super::StorageVerdict::Grow => {
                let uid = pvc
                    .metadata
                    .uid
                    .as_deref()
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        ContainerRuntimeError::Conflict(format!(
                            "PVC {pvc_name} resize identity is incomplete (missing uid)"
                        ))
                    })?;
                let resource_version = pvc
                    .metadata
                    .resource_version
                    .as_deref()
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        ContainerRuntimeError::Conflict(format!(
                            "PVC {pvc_name} resize identity is incomplete (missing resourceVersion)"
                        ))
                    })?;
                let patch = serde_json::json!({
                    "metadata": {
                        "uid": uid,
                        "resourceVersion": resource_version
                    },
                    "spec": {
                        "resources": {
                            "requests": {
                                "storage": requested_size
                            }
                        }
                    }
                });
                self.pvcs()
                    .patch(
                        pvc_name,
                        &kube::api::PatchParams::default(),
                        &kube::api::Patch::Merge(&patch),
                    )
                    .await
                    .map_err(|error| match &error {
                        kube::Error::Api(response) if response.code == 409 => {
                            ContainerRuntimeError::Conflict(format!(
                                "PVC resize precondition failed for {pvc_name}: {error}"
                            ))
                        }
                        _ => ContainerRuntimeError::K8sError(format!(
                            "Failed to expand PVC '{pvc_name}' requests.storage to {requested_size}: {error}"
                        )),
                    })?;
                info!(
                    "[K8S] PVC {} expanded on ensure: {} -> {} (external-resizer async)",
                    pvc_name, current, requested_size
                );
                Ok(())
            }
            super::StorageVerdict::Invalid => {
                Err(ContainerRuntimeError::ConfigurationError(format!(
                    "invalid storage quantity (current={current:?}, requested={requested_size:?}); expected K8s Quantity format like \"100Gi\""
                )))
            }
        }
    }

    /// PVC destroy 核心（workspace 卷与 Userapp data 卷共用）：幂等删除 +
    /// 60s Terminating 等待 → 强删 grace=0。
    pub(super) async fn destroy_pvc_core(&self, pvc_name: &str) -> ContainerRuntimeResult<()> {
        // 幂等: PVC 不存在直接返回成功 (Java 重试 / 对账安全)
        let live = match self.pvcs().get(pvc_name).await {
            Err(kube::Error::Api(ae)) if ae.code == 404 => {
                info!(
                    "[K8S] PVC {} not found, destroy is no-op (idempotent)",
                    pvc_name
                );
                self.subvolume_path_cache.write().await.remove(pvc_name);
                return Ok(());
            }
            Err(e) => {
                return Err(ContainerRuntimeError::K8sError(format!(
                    "Failed to get PVC '{}' before destroy: {}",
                    pvc_name, e
                )));
            }
            Ok(live) => live,
        };

        // 发删除请求 (默认 grace period; 调用方保证 app 已 delete → 无 Pod 引用 →
        // pvc-protection finalizer 正常移除)
        // step-D 写面 fencing：删除带 uid+RV 前置——接管后的迟到删除不会误删
        // 同名新代资源（与 delete_captured 同款）。
        let delete_params =
            super::super::k8s_runtime_helpers::conditioned_delete_params(&live.metadata, None)?;
        match self.pvcs().delete(pvc_name, &delete_params).await {
            Ok(_) => info!("[K8S] PVC {} delete requested", pvc_name),
            Err(kube::Error::Api(ae)) if ae.code == 404 => {
                // 并发已删, 幂等
                self.subvolume_path_cache.write().await.remove(pvc_name);
                return Ok(());
            }
            Err(e) => {
                return Err(ContainerRuntimeError::K8sError(format!(
                    "Failed to delete PVC '{}': {}",
                    pvc_name, e
                )));
            }
        }

        // 等 PVC 完全消失 (复用 ensure_workspace_pvc 的轮询模式: 60s 超时 → 强删 grace=0)。
        // app 已 delete 前提下, pvc-protection finalizer 会正常移除, 通常秒级完成。
        // ⚠️ 与 ensure_workspace_pvc 的关键差异: 非 404 错误 (transport/auth/RBAC 瞬时故障)
        //    不假定"已删"——destroy 不可逆, 误报成功会让用户基于"PVC 已销毁"做错决策
        //    (如缩减 cephfs 容量规划、对账孤儿); 继续轮询直到 404 或超时强删。
        let wait_start = std::time::Instant::now();
        let max_wait = std::time::Duration::from_secs(60);
        loop {
            // 超时 → 强删 + 确认 (Ok/Err 任一累计到超时都走此分支, 抽顶部避免重复)
            if wait_start.elapsed() > max_wait {
                warn!(
                    "[K8S] PVC {} stuck in Terminating for {:.1}s, force deleting",
                    pvc_name,
                    wait_start.elapsed().as_secs_f64()
                );
                // step-D 写面 fencing：强删带 uid+RV 前置（身份现读现用）。
                let mut dp = match self.pvcs().get(pvc_name).await {
                    Ok(live) => super::super::k8s_runtime_helpers::conditioned_delete_params(
                        &live.metadata,
                        None,
                    )?,
                    Err(e) => {
                        self.subvolume_path_cache.write().await.remove(pvc_name);
                        return Err(ContainerRuntimeError::K8sError(format!(
                            "get PVC '{pvc_name}' before force delete: {e}"
                        )));
                    }
                };
                dp.grace_period_seconds = Some(0);
                if let Err(e) = self.pvcs().delete(pvc_name, &dp).await {
                    warn!("[K8S] PVC {pvc_name} force-delete(grace=0) 请求失败: {e}");
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                // 强删后再确认; 仍卡 → 不自动剥 finalizer (危险, 绕过 pvc-protection),
                // 报错让人/运维介入
                match self.pvcs().get(pvc_name).await {
                    Err(kube::Error::Api(ae)) if ae.code == 404 => break,
                    _ => {
                        self.subvolume_path_cache.write().await.remove(pvc_name);
                        return Err(ContainerRuntimeError::K8sError(format!(
                            "PVC '{}' stuck in Terminating after force delete (pvc-protection finalizer?) — manual intervention required",
                            pvc_name
                        )));
                    }
                }
            }
            match self.pvcs().get(pvc_name).await {
                Err(kube::Error::Api(ae)) if ae.code == 404 => {
                    info!(
                        "[K8S] PVC {} fully deleted after {:.1}s",
                        pvc_name,
                        wait_start.elapsed().as_secs_f64()
                    );
                    break;
                }
                Ok(_) => {
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                Err(e) => {
                    // 非 404 错误 (transport/auth/RBAC 瞬时故障): 不假定已删, 继续轮询
                    warn!(
                        "[K8S] PVC {} get failed during wait, keep polling: {}",
                        pvc_name, e
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
            }
        }

        // invalidate subvolPath cache (destroy 打破 resolve_subvolume_path 的 "PVC 不可变" 假设;
        // 不清则重建同 app_id 时 resolve 命中脏值 → 读老 subvol → 数据面分裂)
        self.subvolume_path_cache.write().await.remove(pvc_name);
        info!("[K8S] PVC destroyed: {}", pvc_name);
        Ok(())
    }
}

fn validate_owned_pvc_configuration(
    pvc: &PersistentVolumeClaim,
    name: &str,
    access_mode: &str,
    storage_class: Option<&str>,
    requested_size: Option<&str>,
) -> ContainerRuntimeResult<()> {
    let spec = pvc.spec.as_ref().ok_or_else(|| {
        ContainerRuntimeError::Conflict("Application PVC configuration is missing".into())
    })?;
    if pvc.metadata.name.as_deref() != Some(name)
        || !spec
            .access_modes
            .as_ref()
            .is_some_and(|modes| modes.len() == 1 && modes[0] == access_mode)
        || storage_class
            .is_some_and(|expected| spec.storage_class_name.as_deref() != Some(expected))
    {
        return Err(ContainerRuntimeError::Conflict(
            "Application PVC storage configuration differs from the requested configuration".into(),
        ));
    }
    let current = spec
        .resources
        .as_ref()
        .and_then(|resources| resources.requests.as_ref())
        .and_then(|requests| requests.get("storage"))
        .and_then(|size| shared_types::parse_memory_quantity(&size.0));
    // 既有/新建卷的容量字段必须可解析；容量下限仅在创建/竞争胜出时比较，
    // 既有卷的复用与显式扩容由 active 分支按实际容量条件 patch 处理。
    if current.is_none() {
        return Err(ContainerRuntimeError::Conflict(
            "Application PVC capacity is invalid".into(),
        ));
    }
    if let Some(requested_size) = requested_size {
        let requested = shared_types::parse_memory_quantity(requested_size);
        if !matches!((current, requested), (Some(current), Some(requested)) if current >= requested)
        {
            return Err(ContainerRuntimeError::Conflict(
                "Application PVC capacity is below the requested size".into(),
            ));
        }
    }
    Ok(())
}

/// Only explicit lifecycle identity authorizes reuse. Existing unmarked volumes
/// require adoption; neither their name nor their health proves ownership.
fn validate_owned_pvc(
    metadata: &ObjectMeta,
    family: &str,
    context: &shared_types::UserAppExecutionContext,
) -> ContainerRuntimeResult<()> {
    if metadata.deletion_timestamp.is_some()
        || metadata.uid.as_deref().is_none_or(str::is_empty)
        || metadata
            .resource_version
            .as_deref()
            .is_none_or(str::is_empty)
    {
        return Err(ContainerRuntimeError::Conflict(
            "Application PVC is deleting or has incomplete identity".into(),
        ));
    }
    if metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get("service_type"))
        .map(String::as_str)
        != Some(family)
    {
        return Err(ContainerRuntimeError::Conflict(
            "Application PVC service family changed".into(),
        ));
    }
    let annotations = metadata.annotations.as_ref().ok_or_else(|| {
        ContainerRuntimeError::Conflict(
            "Application PVC requires explicit lifecycle adoption".into(),
        )
    })?;
    context
        .validate_application_metadata(annotations)
        .map_err(ContainerRuntimeError::Conflict)
}

#[cfg(test)]
mod lifecycle_ownership_tests {
    use super::*;

    #[test]
    fn pvc_reuse_requires_existing_matching_lifecycle_and_family() {
        let context = shared_types::UserAppExecutionContext {
            app_id: "app-one".into(),
            lifecycle_id: "life-one".into(),
            operation_id: "create-one".into(),
            executor_id: "executor-one".into(),
            request_fingerprint: "a".repeat(64),
        };
        let family = shared_types::ServiceType::Userapp.to_string();
        let metadata = ObjectMeta {
            name: Some("pvc-one".into()),
            uid: Some("physical-one".into()),
            resource_version: Some("4".into()),
            labels: Some(BTreeMap::from([("service_type".into(), family.clone())])),
            annotations: Some(context.resource_metadata()),
            ..Default::default()
        };
        validate_owned_pvc(&metadata, &family, &context).expect("same lifecycle");
        let mut next_operation = context.clone();
        next_operation.operation_id = "update-one".into();
        next_operation.request_fingerprint = "b".repeat(64);
        validate_owned_pvc(&metadata, &family, &next_operation)
            .expect("same owner and lifecycle, different operation");
        let mut replacement = context;
        replacement.lifecycle_id = "replacement-life".into();
        assert!(validate_owned_pvc(&metadata, &family, &replacement).is_err());
        let mut unlabeled = metadata.clone();
        unlabeled.annotations = None;
        assert!(validate_owned_pvc(&unlabeled, &family, &next_operation).is_err());
        assert!(
            validate_owned_pvc(
                &metadata,
                &shared_types::ServiceType::UserappBuilder.to_string(),
                &next_operation
            )
            .is_err()
        );
        let mut incomplete = metadata;
        incomplete.uid = None;
        assert!(validate_owned_pvc(&incomplete, &family, &next_operation).is_err());
    }
}

#[cfg(all(test, feature = "kubernetes"))]
mod agent_pvc_capacity_tests {
    use super::*;
    use crate::runtime::k8s_pvc::K8sPvcOps;
    use shared_types::ServiceType;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn runtime(client: kube::Client) -> KubernetesRuntime {
        use crate::runtime::kubernetes_runtime::KubernetesRuntimeConfig;
        KubernetesRuntime {
            client,
            namespace: "review-test".into(),
            config: KubernetesRuntimeConfig {
                namespace: "review-test".into(),
                cluster_domain: "cluster.local".into(),
                pod_ttl_seconds: None,
                image_pull_secret: None,
                service_account_name: "test".into(),
                nfs_server: "unused".into(),
                nfs_path: "/unused".into(),
                storage_class: "unused".into(),
                access_mode: "ReadWriteOnce".into(),
                docker_manager_config: Default::default(),
                kubernetes_config: Default::default(),
                execution_authority: "k8s:test".into(),
            },
            pod_cache: Default::default(),
            subvolume_path_cache: Default::default(),
            workspace_exists_cache: Default::default(),
            workspace_provisioned: Default::default(),
            event_publisher: Default::default(),
            event_counters: Arc::new(
                crate::runtime::k8s_event_publisher::PublisherCounters::default(),
            ),
        }
    }

    async fn read_request(stream: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 4096];
        let (head, offset, length) = loop {
            let count = stream.read(&mut chunk).await.expect("read");
            assert!(count > 0);
            bytes.extend_from_slice(&chunk[..count]);
            if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&bytes[..end]).into_owned();
                let length = head
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().expect("length"))
                    })
                    .unwrap_or(0);
                break (head, end + 4, length);
            }
        };
        while bytes.len() < offset + length {
            let count = stream.read(&mut chunk).await.expect("body");
            assert!(count > 0);
            bytes.extend_from_slice(&chunk[..count]);
        }
        (head, bytes[offset..offset + length].to_vec())
    }

    async fn write_reply(
        stream: &mut tokio::net::TcpStream,
        status: u16,
        body: &serde_json::Value,
    ) {
        let body = serde_json::to_vec(body).expect("reply body");
        stream
            .write_all(
                format!(
                    "HTTP/1.1 {status} Result\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .expect("reply head");
        stream.write_all(&body).await.expect("reply body");
    }

    fn existing_pvc(name: &str, size: &str) -> serde_json::Value {
        serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "metadata": {
                "name": name,
                "namespace": "review-test",
                "uid": "agent-pvc-uid",
                "resourceVersion": "47",
                "labels": {"service_type": ServiceType::ComputerAgentRunner.to_string()}
            },
            "spec": {
                "accessModes": ["ReadWriteOnce"],
                "storageClassName": "ceph-rbd",
                "resources": {"requests": {"storage": size}}
            }
        })
    }

    async fn ensure_agent_pvc(
        runtime: &KubernetesRuntime,
        identifier: &str,
        size: &str,
    ) -> ContainerRuntimeResult<()> {
        let name = runtime.workspace_pvc_name(identifier, &ServiceType::ComputerAgentRunner)?;
        runtime
            .ensure_pvc_core(
                &name,
                &ServiceType::ComputerAgentRunner.to_string(),
                "ReadWriteOnce".into(),
                Some("ceph-rbd".into()),
                Some(size),
                "100Gi",
                None,
                &[],
                true,
            )
            .await
    }

    #[tokio::test]
    async fn larger_storage_size_expands_existing_agent_pvc() {
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let address = listener.local_addr().expect("address");
            drop(rustls::crypto::ring::default_provider().install_default());
            let config = kube::Config::new(format!("http://{address}").parse().expect("URI"));
            let runtime = runtime(kube::Client::try_from(config).expect("client"));
            let name = runtime
                .workspace_pvc_name("agent-7", &ServiceType::ComputerAgentRunner)
                .expect("PVC name");
            let server_name = name.clone();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("GET");
                let (head, _) = read_request(&mut stream).await;
                assert!(
                    head.starts_with("GET ") && head.contains(&server_name),
                    "{head} name={server_name:?}"
                );
                write_reply(&mut stream, 200, &existing_pvc(&server_name, "50Gi")).await;

                let (mut stream, _) = listener.accept().await.expect("PATCH");
                let (head, body) = read_request(&mut stream).await;
                assert!(
                    head.starts_with("PATCH ")
                        && head.contains(&format!("/persistentvolumeclaims/{server_name}")),
                    "{head}"
                );
                let patch: serde_json::Value = serde_json::from_slice(&body).expect("patch");
                assert_eq!(patch["metadata"]["uid"], "agent-pvc-uid");
                assert_eq!(patch["metadata"]["resourceVersion"], "47");
                assert_eq!(patch["spec"]["resources"]["requests"]["storage"], "100Gi");
                write_reply(&mut stream, 200, &existing_pvc(&server_name, "100Gi")).await;
            });
            ensure_agent_pvc(&runtime, "agent-7", "100Gi")
                .await
                .expect("grow expands");
            server.await.expect("wire assertions");
        })
        .await
        .expect("bounded grow scenario");
    }

    #[tokio::test]
    async fn smaller_storage_size_warns_without_blocking_or_patching() {
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let address = listener.local_addr().expect("address");
            drop(rustls::crypto::ring::default_provider().install_default());
            let config = kube::Config::new(format!("http://{address}").parse().expect("URI"));
            let runtime = runtime(kube::Client::try_from(config).expect("client"));
            let name = runtime
                .workspace_pvc_name("agent-8", &ServiceType::ComputerAgentRunner)
                .expect("PVC name");
            let server_name = name.clone();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("GET");
                let (head, _) = read_request(&mut stream).await;
                assert!(
                    head.starts_with("GET ") && head.contains(&server_name),
                    "{head} name={server_name:?}"
                );
                write_reply(&mut stream, 200, &existing_pvc(&server_name, "200Gi")).await;
                assert!(
                    tokio::time::timeout(std::time::Duration::from_millis(250), listener.accept())
                        .await
                        .is_err(),
                    "shrink request must not patch the PVC"
                );
            });
            ensure_agent_pvc(&runtime, "agent-8", "100Gi")
                .await
                .expect("shrink warns but does not block startup");
            server.await.expect("wire assertions");
        })
        .await
        .expect("bounded shrink scenario");
    }

    #[tokio::test]
    async fn legacy_non_rbd_storage_class_is_not_auto_expanded() {
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let address = listener.local_addr().expect("address");
            drop(rustls::crypto::ring::default_provider().install_default());
            let config = kube::Config::new(format!("http://{address}").parse().expect("URI"));
            let runtime = runtime(kube::Client::try_from(config).expect("client"));
            let name = runtime
                .workspace_pvc_name("agent-legacy", &ServiceType::ComputerAgentRunner)
                .expect("PVC name");
            let server_name = name.clone();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("GET");
                drop(read_request(&mut stream).await);
                let mut legacy = existing_pvc(&server_name, "40Gi");
                legacy["spec"]["storageClassName"] = "cephfs".into();
                legacy["spec"]["accessModes"] = serde_json::json!(["ReadWriteMany"]);
                write_reply(&mut stream, 200, &legacy).await;
                assert!(
                    tokio::time::timeout(std::time::Duration::from_millis(250), listener.accept())
                        .await
                        .is_err(),
                    "legacy CephFS PVC must not be patched by RBD auto-expansion"
                );
            });
            ensure_agent_pvc(&runtime, "agent-legacy", "100Gi")
                .await
                .expect("legacy volume reused without expansion");
            server.await.expect("wire assertions");
        })
        .await
        .expect("bounded legacy scenario");
    }

    #[tokio::test]
    async fn expansion_patch_failure_is_propagated() {
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let address = listener.local_addr().expect("address");
            drop(rustls::crypto::ring::default_provider().install_default());
            let config = kube::Config::new(format!("http://{address}").parse().expect("URI"));
            let runtime = runtime(kube::Client::try_from(config).expect("client"));
            let name = runtime
                .workspace_pvc_name("agent-9", &ServiceType::ComputerAgentRunner)
                .expect("PVC name");
            let server_name = name.clone();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("GET");
                drop(read_request(&mut stream).await);
                write_reply(&mut stream, 200, &existing_pvc(&server_name, "50Gi")).await;

                let (mut stream, _) = listener.accept().await.expect("PATCH");
                let (head, _) = read_request(&mut stream).await;
                assert!(head.starts_with("PATCH "), "{head}");
                write_reply(
                    &mut stream,
                    409,
                    &serde_json::json!({
                        "apiVersion": "v1",
                        "kind": "Status",
                        "status": "Failure",
                        "reason": "Conflict",
                        "message": "replacement PVC",
                        "code": 409
                    }),
                )
                .await;
            });
            let result = ensure_agent_pvc(&runtime, "agent-9", "100Gi").await;
            assert!(
                matches!(result, Err(ContainerRuntimeError::Conflict(_))),
                "grow failure must propagate: {result:?}"
            );
            server.await.expect("wire assertions");
        })
        .await
        .expect("bounded failure scenario");
    }
}

#[cfg(all(test, feature = "kubernetes"))]
mod owned_pvc_capacity_tests {
    use super::*;
    use crate::runtime::k8s_pvc::K8sPvcOps;
    use shared_types::ServiceType;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn runtime(client: kube::Client) -> KubernetesRuntime {
        use crate::runtime::kubernetes_runtime::KubernetesRuntimeConfig;
        KubernetesRuntime {
            client,
            namespace: "review-test".into(),
            config: KubernetesRuntimeConfig {
                namespace: "review-test".into(),
                cluster_domain: "cluster.local".into(),
                pod_ttl_seconds: None,
                image_pull_secret: None,
                service_account_name: "test".into(),
                nfs_server: "unused".into(),
                nfs_path: "/unused".into(),
                storage_class: "unused".into(),
                access_mode: "ReadWriteOnce".into(),
                docker_manager_config: Default::default(),
                kubernetes_config: Default::default(),
                execution_authority: "k8s:test".into(),
            },
            pod_cache: Default::default(),
            subvolume_path_cache: Default::default(),
            workspace_exists_cache: Default::default(),
            workspace_provisioned: Default::default(),
            event_publisher: Default::default(),
            event_counters: Arc::new(
                crate::runtime::k8s_event_publisher::PublisherCounters::default(),
            ),
        }
    }

    fn context() -> shared_types::UserAppExecutionContext {
        shared_types::UserAppExecutionContext {
            app_id: "app-owned".into(),
            lifecycle_id: "life-one".into(),
            operation_id: "update-one".into(),
            executor_id: "executor-one".into(),
            request_fingerprint: "a".repeat(64),
        }
    }

    fn owned_pvc(
        name: &str,
        size: &str,
        context: &shared_types::UserAppExecutionContext,
    ) -> serde_json::Value {
        serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "metadata": {
                "name": name,
                "namespace": "review-test",
                "uid": "owned-pvc-uid",
                "resourceVersion": "47",
                "labels": {"service_type": ServiceType::Userapp.to_string()},
                "annotations": context.resource_metadata()
            },
            "spec": {
                "accessModes": ["ReadWriteOnce"],
                "resources": {"requests": {"storage": size}}
            }
        })
    }

    async fn read_request(stream: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 4096];
        let (head, offset, length) = loop {
            let count = stream.read(&mut chunk).await.expect("read");
            assert!(count > 0);
            bytes.extend_from_slice(&chunk[..count]);
            if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&bytes[..end]).into_owned();
                let length = head
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().expect("length"))
                    })
                    .unwrap_or(0);
                break (head, end + 4, length);
            }
        };
        while bytes.len() < offset + length {
            let count = stream.read(&mut chunk).await.expect("body");
            assert!(count > 0);
            bytes.extend_from_slice(&chunk[..count]);
        }
        (head, bytes[offset..offset + length].to_vec())
    }

    async fn write_reply(
        stream: &mut tokio::net::TcpStream,
        status: u16,
        body: &serde_json::Value,
    ) {
        let body = serde_json::to_vec(body).expect("reply body");
        stream
            .write_all(
                format!(
                    "HTTP/1.1 {status} Result\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .expect("reply head");
        stream.write_all(&body).await.expect("reply body");
    }

    #[tokio::test]
    async fn existing_smaller_owned_pvc_reused_when_no_explicit_target() {
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let address = listener.local_addr().expect("address");
            drop(rustls::crypto::ring::default_provider().install_default());
            let config = kube::Config::new(format!("http://{address}").parse().expect("URI"));
            let runtime = runtime(kube::Client::try_from(config).expect("client"));
            let context = context();
            let name = runtime
                .workspace_pvc_name(&context.app_id, &ServiceType::Userapp)
                .expect("PVC name");
            let server_name = name.clone();
            let pvc = owned_pvc(&server_name, "40Gi", &context);
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("GET");
                let (head, _) = read_request(&mut stream).await;
                assert!(
                    head.starts_with("GET ") && head.contains(&server_name),
                    "{head}"
                );
                write_reply(&mut stream, 200, &pvc).await;
                assert!(
                    tokio::time::timeout(std::time::Duration::from_millis(250), listener.accept())
                        .await
                        .is_err(),
                    "reuse without explicit target must not patch capacity"
                );
            });
            runtime
                .ensure_owned_workspace_pvc(&context, &ServiceType::Userapp, None)
                .await
                .expect("40Gi PVC reused without default 100Gi comparison");
            server.await.expect("wire assertions");
        })
        .await
        .expect("bounded reuse scenario");
    }

    #[tokio::test]
    async fn smaller_explicit_owned_target_is_ignored_without_blocking() {
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let address = listener.local_addr().expect("address");
            drop(rustls::crypto::ring::default_provider().install_default());
            let config = kube::Config::new(format!("http://{address}").parse().expect("URI"));
            let runtime = runtime(kube::Client::try_from(config).expect("client"));
            let context = context();
            let name = runtime
                .workspace_pvc_name(&context.app_id, &ServiceType::Userapp)
                .expect("PVC name");
            let server_name = name.clone();
            let pvc = owned_pvc(&server_name, "40Gi", &context);
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("GET");
                drop(read_request(&mut stream).await);
                write_reply(&mut stream, 200, &pvc).await;
                assert!(
                    tokio::time::timeout(std::time::Duration::from_millis(250), listener.accept())
                        .await
                        .is_err(),
                    "shrink target must not patch the PVC"
                );
            });
            runtime
                .ensure_owned_workspace_pvc(&context, &ServiceType::Userapp, Some("20Gi"))
                .await
                .expect("smaller explicit target ignored");
            server.await.expect("wire assertions");
        })
        .await
        .expect("bounded shrink scenario");
    }

    #[tokio::test]
    async fn larger_explicit_owned_target_expands_existing_pvc() {
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let address = listener.local_addr().expect("address");
            drop(rustls::crypto::ring::default_provider().install_default());
            let config = kube::Config::new(format!("http://{address}").parse().expect("URI"));
            let runtime = runtime(kube::Client::try_from(config).expect("client"));
            let context = context();
            let name = runtime
                .workspace_pvc_name(&context.app_id, &ServiceType::Userapp)
                .expect("PVC name");
            let server_name = name.clone();
            let pvc = owned_pvc(&server_name, "40Gi", &context);
            let grown_pvc = owned_pvc(&server_name, "80Gi", &context);
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("GET");
                drop(read_request(&mut stream).await);
                write_reply(&mut stream, 200, &pvc).await;

                let (mut stream, _) = listener.accept().await.expect("PATCH");
                let (head, body) = read_request(&mut stream).await;
                assert!(head.starts_with("PATCH "), "{head}");
                let patch: serde_json::Value = serde_json::from_slice(&body).expect("patch");
                assert_eq!(patch["metadata"]["uid"], "owned-pvc-uid");
                assert_eq!(patch["metadata"]["resourceVersion"], "47");
                assert_eq!(patch["spec"]["resources"]["requests"]["storage"], "80Gi");
                write_reply(&mut stream, 200, &grown_pvc).await;
            });
            runtime
                .ensure_owned_workspace_pvc(&context, &ServiceType::Userapp, Some("80Gi"))
                .await
                .expect("explicit grow expands existing PVC");
            server.await.expect("wire assertions");
        })
        .await
        .expect("bounded grow scenario");
    }
}
