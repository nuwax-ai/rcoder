//! agent-runner 查询/读取（从 k8s_agent_pod.rs 拆出）：cache + 分层解析器查询。
//!
//! - `get_container_info_inner` / `get_container_info_by_identifier_inner`：按 identifier 查
//!   （契约四：经 `k8s_resolution` 分层解析，冲突/未知如实上报；仅普通 agent 保留 svc self-heal）。
//! - `find_container_inner`：cache → 分层解析 → 旧标签兼容三级。
//! - `list_containers_inner`：列举 rcoder-runtime managed pods。
//!
//! 与 k8s_agent_create.rs（创建）、k8s_agent_pod.rs（变更）正交。

use chrono::Utc;
use container_runtime_api::{
    AgentPodDiagnostic, ContainerRuntimeError, ContainerRuntimeResult, ContainerRuntimeStatus,
    RuntimeContainerInfo,
};
use k8s_openapi::api::core::v1::Pod;
use kube::api::ListParams;
use shared_types::{ContainerBasicInfo, ServiceType};
use tracing::warn;

use super::k8s_pod::K8sPodOps;
use super::k8s_service::K8sServiceOps;
use super::kubernetes_runtime::{
    CachedPod, KubernetesRuntime, POD_CACHE_TTL, RUNTIME_MANAGED_LABEL,
};

fn pod_workload_observation(
    info: RuntimeContainerInfo,
    ready: bool,
) -> ContainerRuntimeResult<container_runtime_api::AgentWorkloadObservation> {
    use container_runtime_api::AgentWorkloadObservation;

    Ok(match info.status {
        ContainerRuntimeStatus::Running if ready && !info.container_ip.trim().is_empty() => {
            AgentWorkloadObservation::Running(info)
        }
        ContainerRuntimeStatus::Running | ContainerRuntimeStatus::Pending => {
            AgentWorkloadObservation::Starting {
                workload_uid: info.workload_uid,
            }
        }
        ContainerRuntimeStatus::Succeeded | ContainerRuntimeStatus::Failed => {
            AgentWorkloadObservation::Terminal(info)
        }
        ContainerRuntimeStatus::Unknown(reason) => {
            return Err(ContainerRuntimeError::K8sError(format!(
                "Computer Pod state is unknown: {reason}"
            )));
        }
    })
}

fn pod_ready_for_resources(pod: &Pod, controller_deleting: bool) -> bool {
    if controller_deleting || pod.metadata.deletion_timestamp.is_some() {
        return false;
    }
    pod.status.as_ref().is_some_and(|status| {
        status.conditions.as_ref().is_some_and(|conditions| {
            conditions
                .iter()
                .any(|condition| condition.type_ == "Ready" && condition.status == "True")
        })
    })
}

fn controller_workload_observation(
    workload_uid: Option<String>,
    replicas: Option<i32>,
    deleting: bool,
) -> ContainerRuntimeResult<container_runtime_api::AgentWorkloadObservation> {
    use container_runtime_api::AgentWorkloadObservation;

    if !deleting && replicas == Some(0) {
        return Ok(AgentWorkloadObservation::Absent);
    }
    // A deleting controller is still live execution until its objects are gone.
    Ok(AgentWorkloadObservation::Starting { workload_uid })
}

fn computer_pod_identity_matches(
    pod: &Pod,
    namespace: &str,
    expected_workload: &str,
    expected_labels: &std::collections::BTreeMap<String, String>,
) -> bool {
    let labels_match = expected_labels.iter().all(|(key, value)| {
        pod.metadata
            .labels
            .as_ref()
            .and_then(|labels| labels.get(key))
            == Some(value)
    });
    let has_controller = pod
        .metadata
        .owner_references
        .as_ref()
        .is_some_and(|owners| owners.iter().any(|owner| owner.controller == Some(true)));
    let owner_matches = pod
        .metadata
        .owner_references
        .as_ref()
        .is_some_and(|owners| {
            owners.iter().any(|owner| {
                owner.controller == Some(true)
                    && owner.kind == "StatefulSet"
                    && owner.name == expected_workload
                    && !owner.uid.is_empty()
            })
        });
    pod.metadata.namespace.as_deref() == Some(namespace)
        && if has_controller {
            owner_matches
        } else {
            labels_match
        }
}

/// Pod 的 IP 就是转发目标，且名为 `workspace` 的卷是 `expected_claim`（纯函数，供单测）。
fn pod_mounts_claim_for_target(pod: &Pod, target_ip: &str, expected_claim: &str) -> bool {
    let pod_ip = pod
        .status
        .as_ref()
        .and_then(|status| status.pod_ip.as_deref());
    if pod_ip != Some(target_ip) {
        return false;
    }
    pod.spec.as_ref().is_some_and(|spec| {
        spec.volumes.iter().flatten().any(|volume| {
            volume.name == "workspace"
                && volume
                    .persistent_volume_claim
                    .as_ref()
                    .is_some_and(|claim| claim.claim_name == expected_claim)
        })
    })
}

#[cfg(test)]
mod pod_mount_tests {
    use super::pod_mounts_claim_for_target;
    use k8s_openapi::api::core::v1::Pod;

    fn pod(ip: Option<&str>, workspace_claim: Option<&str>) -> Pod {
        let mut volumes = Vec::new();
        if let Some(claim) = workspace_claim {
            volumes.push(serde_json::json!({
                "name": "workspace",
                "persistentVolumeClaim": {"claimName": claim}
            }));
        }
        volumes.push(serde_json::json!({"name": "tmp", "emptyDir": {}}));
        serde_json::from_value(serde_json::json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "rcoder-computer-agent-runner-u1-0", "namespace": "ns"},
            "spec": {"containers": [{"name": "agent", "image": "img"}], "volumes": volumes},
            "status": {"phase": "Running", "podIP": ip}
        }))
        .expect("pod fixture")
    }

    const CLAIM: &str = "rcoder-computer-agent-runner-u1-workspace";

    /// 地址对应的 Pod 把该用户的 per-agent PVC 挂为工作区卷 → 通过。
    #[test]
    fn the_target_pod_mounting_the_per_agent_claim_passes() {
        assert!(pod_mounts_claim_for_target(
            &pod(Some("10.42.0.7"), Some(CLAIM)),
            "10.42.0.7",
            CLAIM
        ));
    }

    /// 卷被别的 Pod 持有（迁移 Job / 旧 Pod）时，地址对应的共享卷 agent 不得通过：
    /// Pod 挂的是共享卷、没有工作区卷、或 IP 与转发目标不一致，都判 false。
    #[test]
    fn a_shared_volume_or_foreign_pod_never_passes() {
        let shared = pod(Some("10.42.0.7"), Some("nuwax-rcoder-computer-workspace"));
        assert!(!pod_mounts_claim_for_target(&shared, "10.42.0.7", CLAIM));
        assert!(!pod_mounts_claim_for_target(
            &pod(Some("10.42.0.7"), None),
            "10.42.0.7",
            CLAIM
        ));
        // 卷挂着，但不是地址对应的那个 Pod
        assert!(!pod_mounts_claim_for_target(
            &pod(Some("10.42.0.8"), Some(CLAIM)),
            "10.42.0.7",
            CLAIM
        ));
        assert!(!pod_mounts_claim_for_target(
            &pod(None, Some(CLAIM)),
            "10.42.0.7",
            CLAIM
        ));
        // 别的用户的卷
        assert!(!pod_mounts_claim_for_target(
            &pod(
                Some("10.42.0.7"),
                Some("rcoder-computer-agent-runner-u2-workspace")
            ),
            "10.42.0.7",
            CLAIM
        ));
    }
}

impl KubernetesRuntime {
    pub(crate) async fn get_container_info_inner(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        // Try cache first
        // .cloned() 让 cached 成为 owned,读守卫在条件求值结束即释放 —— 否则守卫跨下面
        // build_container_basic_info().await 持续占读锁,卡住写者(stop/cleanup)。
        // 读守卫物化到独立块（guard 跨 await 地雷同 k8s_agent_create.rs 修正注释）。
        // 类型校验：同 identifier 下 STS 族与生产 UserApp 可并存（如 builder 与
        // 生产 Deployment 同 app_id），异族条目视为 miss，防止互串。
        let entry = {
            let guard = self.pod_cache.read().await;
            guard.get(identifier).cloned()
        };
        if let Some(entry) = entry
            // Builder management compares physical UIDs. A TTL cannot prove
            // the cached Pod survived a kubelet/controller replacement.
            && *service_type != ServiceType::UserappBuilder
            && entry.cached_at.elapsed() < POD_CACHE_TTL
            && entry.info.status == ContainerRuntimeStatus::Running
            // 家族归一：Computer 族共享容器，缓存/请求两侧归一后比较
            && entry.service_type.family_representative() == service_type.family_representative()
        {
            return Ok(Some(
                self.build_container_basic_info(identifier, &entry.info)
                    .await?,
            ));
        }

        // Query K8s API —— 契约四分层解析：label 发现 + 身份核验（selector
        // 单一事实源在 k8s_resolution）；冲突/未知如实上报，不盲取首条。
        match self.resolve_pod(identifier, service_type).await {
            super::k8s_resolution::PodResolution::Present { info: boxed, .. } => {
                let mut info = *boxed;
                // 标签直读身份缺槽（bare-pod 等历史形态）按查询类型回填
                let fallback_slots =
                    container_runtime_api::slots_from_identifier(service_type, identifier);
                info.project_id = info.project_id.or(fallback_slots.project_id);
                info.user_id = info.user_id.or(fallback_slots.user_id);
                info.pod_id = info.pod_id.or(fallback_slots.pod_id);
                info.app_id = info.app_id.or(fallback_slots.app_id);
                info.service_type = info.service_type.or(Some(*service_type));

                // Update cache if running
                if info.status == ContainerRuntimeStatus::Running {
                    self.pod_cache.write().await.insert(
                        identifier.to_string(),
                        CachedPod {
                            info: info.clone(),
                            service_type: service_type.family_representative(),
                            cached_at: std::time::Instant::now(),
                        },
                    );
                }

                return Ok(Some(
                    self.build_container_basic_info(identifier, &info).await?,
                ));
            }
            super::k8s_resolution::PodResolution::Conflict { reason } => {
                return Err(ContainerRuntimeError::Conflict(reason));
            }
            super::k8s_resolution::PodResolution::Unknown { reason } => {
                return Err(ContainerRuntimeError::K8sError(reason));
            }
            // Absent / WorkloadWithoutPod：无容器可报（workload 在而 pod 暂缺
            // 对 info 查询同样返回 None——不判停，业务策略由调用方应用）。
            super::k8s_resolution::PodResolution::Absent { .. }
            | super::k8s_resolution::PodResolution::WorkloadWithoutPod { .. } => {}
        }

        Ok(None)
    }

    pub(crate) async fn get_container_info_by_identifier_inner(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        let info = self
            .get_container_info_inner(identifier, service_type)
            .await?;
        if info.is_some() && *service_type == ServiceType::UserappBuilder {
            let name = self.agent_service_name(identifier, service_type)?;
            let api: kube::Api<k8s_openapi::api::core::v1::Service> =
                kube::Api::namespaced(self.client.clone(), &self.namespace);
            let Some(service) = api.get_opt(&name).await.map_err(|error| {
                ContainerRuntimeError::K8sError(format!("Inspect builder Service: {error}"))
            })?
            else {
                // Incomplete routing is not a missing Pod. The admitted ensure
                // path will reuse its bound workload and repair the Service.
                return Ok(None);
            };
            super::k8s_service::validate_builder_service(&service, identifier, false)?;
        }
        // Managed UserApp reads must not issue writes outside the operation
        // lease. Service repair belongs to admitted creation/resume, where its
        // acknowledged result is persisted before releasing the writer.
        if info.is_some()
            && !matches!(
                service_type,
                ServiceType::UserappBuilder | ServiceType::Userapp
            )
        {
            // Self-heal：异常创建（如 OrbStack sandbox 超时）可能留下"pod 在、svc 丢"
            // 的不一致状态——pod 重试后起来了，但 create_agent_service 那步没跑完。
            // 后续 Chat 走 svc FQDN `{pod}-svc:50051` 会 transport error → GRPC_ERROR。
            // create_agent_service 幂等（先 get，存在即返回，缺失才建），此处补建，避免人工删 pod 介入。
            // 失败仅 warn（get 是读操作，自愈失败不应阻塞读）。
            if let Err(e) = self.create_agent_service(identifier, service_type).await {
                warn!(
                    "[K8S] self-heal: 补建 agent service 失败 identifier={}, service_type={:?} (non-fatal): {}",
                    identifier, service_type, e
                );
            }
        }
        Ok(info)
    }

    pub(crate) async fn observe_computer_workload_inner(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<container_runtime_api::AgentWorkloadObservation> {
        match self.resolve_pod(identifier, service_type).await {
            super::k8s_resolution::PodResolution::Present { info, pod } => {
                let expected_workload = self.pod_name(identifier, service_type)?;
                let expected_labels =
                    super::k8s_service::build_selector_labels(identifier, service_type);
                if !computer_pod_identity_matches(
                    &pod,
                    &self.namespace,
                    &expected_workload,
                    &expected_labels,
                ) {
                    return Err(ContainerRuntimeError::Conflict(
                        "Computer Pod has unverified ownership".into(),
                    ));
                }
                let controller_uid = pod
                    .metadata
                    .owner_references
                    .as_ref()
                    .and_then(|owners| owners.iter().find(|owner| owner.controller == Some(true)))
                    .map(|owner| owner.uid.as_str());
                let mut controller_deleting = false;
                if let Some(controller_uid) = controller_uid {
                    let controller = self
                        .statefulsets()
                        .get_opt(&expected_workload)
                        .await
                        .map_err(|error| {
                            ContainerRuntimeError::K8sError(format!(
                                "Inspect Computer Pod controller: {error}"
                            ))
                        })?;
                    let Some(controller) = controller else {
                        return Ok(container_runtime_api::AgentWorkloadObservation::Starting {
                            workload_uid: Some(controller_uid.to_owned()),
                        });
                    };
                    if controller.metadata.uid.as_deref() != Some(controller_uid) {
                        return Err(ContainerRuntimeError::Conflict(
                            "Computer Pod owner StatefulSet UID no longer matches".into(),
                        ));
                    }
                    controller_deleting = controller.metadata.deletion_timestamp.is_some();
                }
                let ready = pod_ready_for_resources(&pod, controller_deleting);
                pod_workload_observation(*info, ready)
            }
            super::k8s_resolution::PodResolution::Absent { .. } => {
                Ok(container_runtime_api::AgentWorkloadObservation::Absent)
            }
            super::k8s_resolution::PodResolution::WorkloadWithoutPod { workload_name } => {
                let Some(workload) =
                    self.statefulsets()
                        .get_opt(&workload_name)
                        .await
                        .map_err(|error| {
                            ContainerRuntimeError::K8sError(format!(
                                "Inspect Computer controller without Pod: {error}"
                            ))
                        })?
                else {
                    // resolve_pod observed the controller and then it was
                    // deleted before this read. This is a replacement window,
                    // not an API error; keep waiting within the caller budget.
                    return Ok(container_runtime_api::AgentWorkloadObservation::Starting {
                        workload_uid: None,
                    });
                };
                let labels = super::k8s_service::build_selector_labels(identifier, service_type);
                if workload.metadata.namespace.as_deref() != Some(self.namespace.as_str())
                    || workload.metadata.name.as_deref() != Some(workload_name.as_str())
                    || workload.metadata.uid.as_deref().is_none_or(str::is_empty)
                    || !labels.iter().all(|(key, value)| {
                        workload
                            .metadata
                            .labels
                            .as_ref()
                            .and_then(|labels| labels.get(key))
                            == Some(value)
                    })
                {
                    return Err(ContainerRuntimeError::Conflict(
                        "Computer controller without Pod has unverified ownership".into(),
                    ));
                }
                controller_workload_observation(
                    workload.metadata.uid,
                    workload.spec.as_ref().and_then(|spec| spec.replicas),
                    workload.metadata.deletion_timestamp.is_some(),
                )
            }
            super::k8s_resolution::PodResolution::Conflict { reason } => {
                Err(ContainerRuntimeError::Conflict(reason))
            }
            super::k8s_resolution::PodResolution::Unknown { reason } => {
                Err(ContainerRuntimeError::K8sError(reason))
            }
        }
    }

    /// 实际转发目标的挂载核验（codex 复核 P1，2026-01-02）。
    ///
    /// 转发层在把全新用户的请求体发出去之前调用。VolumeAttachment 一类的卷级查询只能
    /// 说明"这块卷被某个 Pod 挂着"——迁移 Job 或旧 Pod 持有卷时，共享卷 agent 也能
    /// 通过。这里核对的是**地址对应的那个 Pod**：
    /// - Pod 归属（名称 / 标签）与 `identifier` 一致（与 `observe_computer_workload_inner`
    ///   同一套核验）；
    /// - Pod IP 就是转发目标地址；
    /// - 名为 `workspace` 的卷是 `identifier` 的 per-agent PVC（ensure 建卷时的固定卷名）。
    ///
    /// 任一不满足 → `false`（调用方 503，不转发）；身份冲突 / 观察不完整 → `Err`。
    pub(crate) async fn pod_mounts_workspace_pvc_inner(
        &self,
        pod_ip: &str,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<bool> {
        use crate::runtime::k8s_pvc::K8sPvcOps;
        let expected_claim = self.workspace_pvc_name(identifier, service_type)?;
        match self.resolve_pod(identifier, service_type).await {
            super::k8s_resolution::PodResolution::Present { pod, .. } => {
                let expected_workload = self.pod_name(identifier, service_type)?;
                let expected_labels =
                    super::k8s_service::build_selector_labels(identifier, service_type);
                if !computer_pod_identity_matches(
                    &pod,
                    &self.namespace,
                    &expected_workload,
                    &expected_labels,
                ) {
                    return Ok(false);
                }
                Ok(pod_mounts_claim_for_target(&pod, pod_ip, &expected_claim))
            }
            super::k8s_resolution::PodResolution::Absent { .. }
            | super::k8s_resolution::PodResolution::WorkloadWithoutPod { .. } => Ok(false),
            super::k8s_resolution::PodResolution::Conflict { reason } => {
                Err(ContainerRuntimeError::Conflict(reason))
            }
            super::k8s_resolution::PodResolution::Unknown { reason } => {
                Err(ContainerRuntimeError::K8sError(reason))
            }
        }
    }

    pub(crate) async fn find_container_inner(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Option<RuntimeContainerInfo>> {
        // Check cache first（TTL 未过期才命中，避免外部删除后返旧）。
        // 读守卫物化（同上——guard 不跨下方 pods().get() 的网络 await）。
        // 类型校验：同 identifier 下 STS 族与生产 UserApp 可并存，异族条目视为 miss。
        let cached = {
            let guard = self.pod_cache.read().await;
            guard
                .get(identifier)
                .filter(|entry| {
                    *service_type != ServiceType::UserappBuilder
                        && entry.cached_at.elapsed() < POD_CACHE_TTL
                        && entry.service_type.family_representative()
                            == service_type.family_representative()
                })
                .map(|entry| entry.info.clone())
        };
        if let Some(info) = cached {
            return Ok(Some(info));
        }

        self.find_container_uncached(identifier, service_type).await
    }

    /// Execution admission reads the API server even while ordinary query TTL
    /// entries remain usable. Reuse the resolver and its Pending/Unknown rules.
    pub(crate) async fn find_container_uncached(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Option<RuntimeContainerInfo>> {
        // 契约四分层解析：label 发现 + 身份核验 + STS 规范名兜底 + 缺席证据
        //（细节见 k8s_resolution）。冲突/未知如实上报；仍无候选时保留旧标签
        // 兼容查询（平滑迁移，生产 UserApp Deployment 无这些标签，无撞车面）。
        match self.resolve_pod(identifier, service_type).await {
            super::k8s_resolution::PodResolution::Present { info, .. } => {
                let info = *info;
                self.maybe_cache_running_pod(identifier, service_type, &info)
                    .await;
                return Ok(Some(info));
            }
            super::k8s_resolution::PodResolution::Conflict { reason } => {
                return Err(ContainerRuntimeError::Conflict(reason));
            }
            super::k8s_resolution::PodResolution::Unknown { reason } => {
                return Err(ContainerRuntimeError::K8sError(reason));
            }
            // 无候选：走旧标签兼容查询。Absent 的证据随日志留痕（对账/排障）。
            super::k8s_resolution::PodResolution::Absent { evidence } => {
                tracing::debug!(%evidence, %identifier, "pod resolution: absent");
            }
            super::k8s_resolution::PodResolution::WorkloadWithoutPod { workload_name }
                if service_type.same_container_family(ServiceType::ComputerAgentRunner) =>
            {
                return self
                    .observe_computer_workload_without_pod(identifier, service_type, &workload_name)
                    .await;
            }
            super::k8s_resolution::PodResolution::WorkloadWithoutPod { .. } => {}
        }

        for old_selector in [
            format!("pod_id={}", identifier),
            format!("user_id={}", identifier),
            format!("project_id={}", identifier),
        ] {
            let pods = self
                .pods()
                .list(&ListParams::default().labels(&old_selector).limit(1))
                .await
                .map_err(|e| {
                    ContainerRuntimeError::K8sError(format!(
                        "Failed to list pods with selector '{}': {}",
                        old_selector, e
                    ))
                })?;

            if let Some(pod) = pods.items.into_iter().next() {
                let info = Self::runtime_info_from_pod(&pod);
                self.maybe_cache_running_pod(identifier, service_type, &info)
                    .await;
                return Ok(Some(info));
            }
        }

        Ok(None)
    }

    /// A different RCoder replica may have submitted the controller before
    /// Kubernetes creates its first Pod. Only an explicitly scaled-down, owned
    /// controller permits the ordinary ensure path to resume compute. Starting
    /// or terminating controllers remain live work; neither is creation absence.
    async fn observe_computer_workload_without_pod(
        &self,
        identifier: &str,
        service_type: &ServiceType,
        workload_name: &str,
    ) -> ContainerRuntimeResult<Option<RuntimeContainerInfo>> {
        let Some(workload) = self
            .statefulsets()
            .get_opt(workload_name)
            .await
            .map_err(|error| {
                ContainerRuntimeError::K8sError(format!(
                    "Inspect Computer controller without Pod: {error}"
                ))
            })?
        else {
            return Ok(None);
        };
        let labels = super::k8s_service::build_selector_labels(identifier, service_type);
        if workload.metadata.namespace.as_deref() != Some(self.namespace.as_str())
            || workload.metadata.name.as_deref() != Some(workload_name)
            || workload
                .metadata
                .uid
                .as_deref()
                .is_none_or(|uid| uid.is_empty())
            || !labels.iter().all(|(key, value)| {
                workload
                    .metadata
                    .labels
                    .as_ref()
                    .and_then(|labels| labels.get(key))
                    == Some(value)
            })
        {
            return Err(ContainerRuntimeError::Conflict(
                "Computer controller without Pod has unverified ownership".into(),
            ));
        }
        if workload.metadata.deletion_timestamp.is_some()
            || workload.spec.as_ref().and_then(|spec| spec.replicas) != Some(0)
        {
            return Err(ContainerRuntimeError::ManagementNotRunning);
        }
        Ok(None)
    }

    /// find_container_inner 查询成功且 Running 时回填缓存。
    /// 避免 TTL 过期后每次 find_container 都打 K8s API（status checker 等
    /// 高频调用方）；与 get_container_info_inner 的写入语义一致（仅缓存 Running）。
    async fn maybe_cache_running_pod(
        &self,
        identifier: &str,
        service_type: &ServiceType,
        info: &RuntimeContainerInfo,
    ) {
        if info.status == ContainerRuntimeStatus::Running {
            self.pod_cache.write().await.insert(
                identifier.to_string(),
                CachedPod {
                    info: info.clone(),
                    service_type: service_type.family_representative(),
                    cached_at: std::time::Instant::now(),
                },
            );
        }
    }

    pub(crate) async fn list_containers_inner(
        &self,
    ) -> ContainerRuntimeResult<Vec<RuntimeContainerInfo>> {
        let lp = ListParams::default().labels(RUNTIME_MANAGED_LABEL);
        let pods =
            self.pods().list(&lp).await.map_err(|e| {
                ContainerRuntimeError::K8sError(format!("Failed to list pods: {}", e))
            })?;

        let mut result = Vec::new();
        for p in pods.items {
            let pod: Pod = p;
            let status = Self::extract_pod_status(&pod);
            let metadata = &pod.metadata;

            // 从 Pod 的 labels 中提取环境变量信息 + 结构化身份（标签直读）
            let empty_labels = std::collections::BTreeMap::new();
            let labels = metadata.labels.as_ref().unwrap_or(&empty_labels);
            let mut env_vars = std::collections::HashMap::new();
            if let Some(project_id) = labels.get("project_id") {
                env_vars.insert("PROJECT_ID".to_string(), project_id.clone());
            }
            if let Some(user_id) = labels.get("user_id") {
                env_vars.insert("USER_ID".to_string(), user_id.clone());
            }
            let (service_type, slots) = super::k8s_service::container_identity_from_labels(labels);

            let pod_info = RuntimeContainerInfo {
                container_id: metadata.uid.clone().unwrap_or_default(),
                // 同 get 路径：ownerReference 权威派生 workload 名（契约一）。
                container_name: Self::workload_name_from_pod(metadata),
                container_ip: pod
                    .status
                    .as_ref()
                    .and_then(|s| s.pod_ip.clone())
                    .unwrap_or_default(),
                status,
                created_at: metadata
                    .creation_timestamp
                    .as_ref()
                    .map(|ts| {
                        chrono::DateTime::from_timestamp(
                            ts.0.as_second(),
                            ts.0.subsec_nanosecond() as u32,
                        )
                        .unwrap_or_else(Utc::now)
                    })
                    .unwrap_or_else(Utc::now),
                env_vars: Some(env_vars),
                service_type,
                project_id: slots.project_id,
                user_id: slots.user_id,
                pod_id: slots.pod_id,
                app_id: slots.app_id,
                workload_uid: Self::workload_uid_from_pod_owner(metadata),
            };
            result.push(pod_info);
        }

        Ok(result)
    }

    /// 诊断 agent pod 容器状态(gRPC 连接失败时定位真实根因)。
    ///
    /// 契约四：诊断类消费者必须能返回 Pending/CrashLoopBackOff/未 Ready——
    /// 经分层解析器发现候选（label 优先 + STS 规范名兜底），不只按派生名
    /// GET，标签漂移/换代窗口内同样可诊断。
    /// 取 "agent" 容器 ContainerStatus,解析: restart_count / ready /
    /// last_terminate_reason(OOMKilled)/ last_exit_code / waiting_reason
    /// (CrashLoopBackOff)/ 可读 detail(复用 [`super::k8s_app_query::container_error_message`])。
    /// pod 不存在 → exists=false（workload 在而 pod 暂缺同样 exists=false，
    /// detail 注明，不判停）；冲突/观察不完整 → 向上传播 Err。
    pub(crate) async fn diagnose_agent_pod_inner(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<AgentPodDiagnostic> {
        let pod = match self.resolve_pod(identifier, service_type).await {
            super::k8s_resolution::PodResolution::Present { pod, .. } => pod,
            super::k8s_resolution::PodResolution::Absent { .. } => {
                return Ok(AgentPodDiagnostic {
                    exists: false,
                    ..Default::default()
                });
            }
            super::k8s_resolution::PodResolution::WorkloadWithoutPod { workload_name } => {
                return Ok(AgentPodDiagnostic {
                    exists: false,
                    detail: Some(format!(
                        "workload {workload_name} exists but no pod is scheduled (recreating?)"
                    )),
                    ..Default::default()
                });
            }
            super::k8s_resolution::PodResolution::Conflict { reason } => {
                return Err(ContainerRuntimeError::Conflict(reason));
            }
            super::k8s_resolution::PodResolution::Unknown { reason } => {
                return Err(ContainerRuntimeError::K8sError(reason));
            }
        };

        Ok(pod_diagnostic(&pod))
    }
}

fn pod_diagnostic(pod: &Pod) -> AgentPodDiagnostic {
    const AGENT_CONTAINER: &str = "agent";
    let Some(cs) = pod
        .status
        .as_ref()
        .and_then(|s| s.container_statuses.as_ref())
        .and_then(|list| list.iter().find(|c| c.name == AGENT_CONTAINER))
    else {
        return AgentPodDiagnostic {
            exists: true,
            ready: false,
            detail: Some("agent container status not available yet".to_string()),
            ..Default::default()
        };
    };
    let mut diagnostic = pod_container_diagnostic(cs);
    // evidence（Pod UID + 终止时间戳）属于 Pod 级信息，在这里补上
    let current = cs.state.as_ref().and_then(|s| s.terminated.as_ref());
    let terminated = current.or_else(|| cs.last_state.as_ref().and_then(|s| s.terminated.as_ref()));
    diagnostic.evidence = pod
        .metadata
        .uid
        .clone()
        .filter(|id| !id.is_empty())
        .map(
            |physical_id| container_runtime_api::AgentPodDiagnosticEvidence {
                physical_id,
                termination_finished_at: terminated
                    .and_then(|t| t.finished_at.as_ref())
                    .and_then(|t| chrono::DateTime::from_timestamp_millis(t.0.as_millisecond())),
                current_termination: current.is_some(),
            },
        );
    diagnostic
}

/// 纯函数：单个 ContainerStatus → AgentPodDiagnostic（不含 Pod 级 evidence）。
///
/// 从 `pod_diagnostic` 抽出：`/computer/pod/overview` 要对**任意主容器**
/// （agent/app/rcoder/第一个）做同样的健康提取，写死 "agent" 会漏掉
/// mysql/redis 等非 agent Pod。原 `pod_diagnostic` 改为委托本函数 +
/// 补 evidence，行为零变化（现有 diagnostic_tests 即回归网）。
pub(crate) fn pod_container_diagnostic(
    cs: &k8s_openapi::api::core::v1::ContainerStatus,
) -> AgentPodDiagnostic {
    let current = cs.state.as_ref().and_then(|s| s.terminated.as_ref());
    let terminated = current.or_else(|| cs.last_state.as_ref().and_then(|s| s.terminated.as_ref()));
    AgentPodDiagnostic {
        evidence: None,
        exists: true,
        ready: cs.ready,
        restart_count: u32::try_from(cs.restart_count).unwrap_or(0),
        last_terminate_reason: terminated.and_then(|t| t.reason.clone()),
        last_exit_code: terminated.map(|t| t.exit_code),
        waiting_reason: cs
            .state
            .as_ref()
            .and_then(|s| s.waiting.as_ref())
            .and_then(|w| w.reason.clone()),
        detail: super::k8s_app_query::container_error_message(cs),
    }
}

#[cfg(test)]
#[path = "k8s_agent_query/diagnostic_tests.rs"]
mod diagnostic_tests;
#[cfg(test)]
#[path = "k8s_agent_query/observation_tests.rs"]
mod observation_tests;
