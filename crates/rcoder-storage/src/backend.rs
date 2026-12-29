//! ProjectStoreBackend：存储后端枚举（静态分发）
//!
//! 后端在启动时由配置决定、运行期不变，枚举 match 即静态分发（无虚表），
//! 且新增后端时穷尽性检查强制补全（对比泛型 `AppState<S>` 的类型参数传染、
//! `Arc<dyn>` 的虚表开销，枚举是该场景的惯用解）。
//!
//! - [`ProjectStoreBackend::Memory`]：DashMap 纯内存（docker compose / 单节点默认）
//! - [`ProjectStoreBackend::Postgres`]：内存镜像 + PG write-behind（cfg(feature="pg")，
//!   k8s 部署路径；内部复用 ProjectAdapter 作镜像，持久化见 pg 模块）

use std::sync::Arc;

use shared_types::{
    AgentStatusObservation, ContainerBasicInfo, ContainerLookup, ProjectAndContainerInfo,
    ProjectStore, ServiceType, StorageStats,
};

use crate::adapter::ProjectAdapter;

/// 存储后端（AppState.projects 的具体类型，经 `Arc<ProjectStoreBackend>` 共享）
pub enum ProjectStoreBackend {
    /// DashMap 纯内存实现（Arc 与 Postgres 变体对称：枚举恒为单指针大小）
    Memory(Arc<ProjectAdapter>),
    /// PG 持久化实现（内存镜像 + write-behind writer + 启动全量加载）。
    /// Arc 包装：sync/leader/shadow 等后台任务需要独立句柄（pg 子树不反依赖本门面）
    #[cfg(feature = "pg")]
    Postgres(Arc<crate::pg::PgStore>),
}

impl ProjectStoreBackend {
    /// Freeze a registration hint from its authoritative backend without
    /// publishing a routing mirror or authorizing a physical deletion.
    pub async fn capture_builder_registry_identity(
        &self,
        app_id: &str,
    ) -> anyhow::Result<Option<shared_types::BuilderRegistryIdentity>> {
        match self {
            Self::Memory(inner) => inner.capture_builder_registry_identity(app_id),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => store.capture_builder_registry_identity(app_id).await,
        }
    }

    /// Verify current ownership and references before the original physical deletion.
    pub async fn check_captured_builder_registration(
        &self,
        target: &shared_types::BuilderControlTarget,
        original: Option<&shared_types::BuilderRegistryIdentity>,
    ) -> anyhow::Result<()> {
        match self {
            Self::Memory(inner) => inner.check_captured_builder_registration(target, original),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => store.check_captured_builder_registration(target).await,
        }
    }

    /// Retire only the registration of the independently captured builder.
    /// Ordinary project epochs are not physical identities.
    pub async fn retire_captured_builder_registration(
        &self,
        target: &shared_types::BuilderControlTarget,
        original: Option<&shared_types::BuilderRegistryIdentity>,
    ) -> anyhow::Result<()> {
        match self {
            Self::Memory(inner) => inner.retire_captured_builder_registration(target, original),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => store.retire_captured_builder_registration(target).await,
        }
    }

    pub async fn capture_project_stop_registration(
        &self,
        project_id: &str,
    ) -> anyhow::Result<Option<crate::ProjectStopFrame>> {
        let source = match self {
            Self::Memory(inner) => inner.get(project_id),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => store.capture_project_stop_registration(project_id).await?,
        };
        Ok(source.map(crate::ProjectStopFrame::capture))
    }

    pub async fn clear_sessions_if_current_durable(
        &self,
        frame: &crate::ProjectStopFrame,
    ) -> anyhow::Result<shared_types::persistence::PersistenceWriteOutcome> {
        use shared_types::persistence::PersistenceWriteOutcome;
        match self {
            Self::Memory(inner) => Ok(if inner.clear_sessions_if_current_frame(frame) {
                PersistenceWriteOutcome::Committed
            } else {
                PersistenceWriteOutcome::Superseded
            }),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => {
                store
                    .clear_sessions_if_current_durable(frame.project())
                    .await
            }
        }
    }
    /// Complete an explicit, registration-only adoption under the same PG
    /// transaction as the lifecycle outcome. No historical creator is invented.
    pub async fn complete_builder_registration_adoption(
        &self,
        expected: &ProjectAndContainerInfo,
        target: &shared_types::BuilderControlTarget,
        container: &ContainerBasicInfo,
        volumes: &[shared_types::AppResourceIdentity],
        progress: &shared_types::UserAppOperationProgress,
    ) -> anyhow::Result<()> {
        match self {
            Self::Memory(_) => {
                let _ = (expected, target, container, volumes, progress);
                anyhow::bail!(
                    "Legacy workload registry adoption requires the durable PostgreSQL registry"
                )
            }
            #[cfg(feature = "pg")]
            Self::Postgres(store) => {
                store
                    .complete_builder_registration_adoption(
                        expected, target, container, volumes, progress,
                    )
                    .await
            }
        }
    }

    /// Complete a MISSING canonical registration from an admitted adoption
    /// confirmation. PG commits registry rows, the binding and the operation
    /// outcome in one transaction; the memory registry (not receipt-gated)
    /// installs the verified workload like `register_completed_builder_replacement`.
    pub async fn complete_missing_builder_registration_adoption(
        &self,
        target: &shared_types::BuilderControlTarget,
        container: &ContainerBasicInfo,
        volumes: &[shared_types::AppResourceIdentity],
        progress: &shared_types::UserAppOperationProgress,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            !volumes.is_empty()
                && volumes.iter().all(|volume| volume.kind
                    == shared_types::AppResourceKind::PersistentVolumeClaim
                    && !volume.name.is_empty()
                    && !volume.uid.is_empty()),
            "Builder registration confirmation requires current PVC identities"
        );
        match self {
            Self::Memory(inner) => {
                let _ = progress;
                let mut project = inner
                    .get(&target.context.app_id)
                    .map(|old| (*old).clone())
                    .unwrap_or_else(|| ProjectAndContainerInfo::new(target.context.app_id.clone()));
                anyhow::ensure!(
                    project.container_info().is_none(),
                    "Builder registration is not missing; confirmation requires an absent registry"
                );
                // First registration opens its own idle observation window,
                // mirroring the ordinary registration rule.
                project.update_activity();
                project.set_service_type(Some(ServiceType::UserappBuilder));
                project.set_container(Some(container.clone()));
                inner.insert(target.context.app_id.clone(), Arc::new(project))
            }
            #[cfg(feature = "pg")]
            Self::Postgres(store) => {
                store
                    .complete_missing_builder_registration_adoption(
                        target, container, volumes, progress,
                    )
                    .await
            }
        }
    }

    pub async fn completed_builder_registration_candidates(
        &self,
        app_id: &str,
        lifecycle_id: &str,
        pod_uid: &str,
        workload_uid: &str,
    ) -> anyhow::Result<Vec<shared_types::UserAppOperationRecord>> {
        match self {
            Self::Memory(_) => {
                let _ = (app_id, lifecycle_id, pod_uid, workload_uid);
                Ok(Vec::new())
            }
            #[cfg(feature = "pg")]
            Self::Postgres(store) => {
                store
                    .completed_builder_registration_candidates(
                        app_id,
                        lifecycle_id,
                        pod_uid,
                        workload_uid,
                    )
                    .await
            }
        }
    }

    /// Install only a workload replacement proven by the original successful
    /// UserApp operation. Ordinary insert keeps its physical identity fence.
    pub async fn register_completed_builder_replacement(
        &self,
        operation: &shared_types::UserAppOperationRecord,
        evidence: &shared_types::BuilderCreationEvidence,
        volumes: &[shared_types::AppResourceIdentity],
    ) -> anyhow::Result<()> {
        evidence
            .validate_registration_replacement(operation, volumes)
            .map_err(anyhow::Error::msg)?;
        match self {
            Self::Memory(inner) => {
                let mut project = inner
                    .get(&operation.app_id)
                    .map(|p| (*p).clone())
                    .unwrap_or_else(|| ProjectAndContainerInfo::new(operation.app_id.clone()));
                project.set_service_type(Some(ServiceType::UserappBuilder));
                project.set_container(Some(evidence.container.clone()));
                match evidence.registration_predecessor.as_ref() {
                    Some(source) => {
                        inner.insert_after_verified_builder_replacement(project, source)
                    }
                    None => inner.insert(operation.app_id.clone(), Arc::new(project)),
                }
            }
            #[cfg(feature = "pg")]
            Self::Postgres(store) => {
                store
                    .register_completed_builder_replacement(operation, evidence, volumes)
                    .await
            }
        }
    }

    /// 取内层 ProjectAdapter（Memory 即自身；Postgres 为其镜像）。
    /// 供需要内存实现特有能力（如 load_from_rows）的装配代码使用。
    pub fn memory_mirror(&self) -> &ProjectAdapter {
        match self {
            Self::Memory(adapter) => adapter,
            #[cfg(feature = "pg")]
            Self::Postgres(store) => store.inner(),
        }
    }

    /// 会话创建的结构性 op **durable 直写**（PG 模式：内存 + Toasty 事务提交，
    /// 方法返回即主库已提交；超时/失败降级 write-behind 队列，chat 不失败）。
    /// Memory 模式等价普通内存写。chat 完成点调用——保证 session_id 返回给
    /// 前端时任何副本回源直查必命中（跨副本可见性契约）。
    pub async fn insert_project_with_session_durable(
        &self,
        project_id: String,
        info: Arc<ProjectAndContainerInfo>,
        session_id: &str,
    ) -> anyhow::Result<()> {
        match self {
            Self::Memory(inner) => inner.insert_with_session(project_id, info, Some(session_id)),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => {
                store
                    .insert_with_session_durable(project_id, info, session_id)
                    .await
            }
        }
    }

    /// Confirm registration before dispatching the first task to a runner.
    /// Deferred registration retains the original immutable fallback command.
    pub async fn insert_project_registration_durable(
        &self,
        project_id: String,
        info: Arc<ProjectAndContainerInfo>,
    ) -> anyhow::Result<shared_types::persistence::PersistenceWriteOutcome> {
        use shared_types::persistence::PersistenceWriteOutcome;
        anyhow::ensure!(
            project_id == info.project_id(),
            "Project registration key differs from its payload"
        );
        match self {
            Self::Memory(inner) => {
                let captured = Arc::clone(&info);
                inner.insert(project_id, info)?;
                Ok(
                    if inner.get(captured.project_id()).is_some_and(|current| {
                        crate::adapter::session_container_matches(&captured, &current)
                    }) {
                        PersistenceWriteOutcome::Committed
                    } else {
                        PersistenceWriteOutcome::Superseded
                    },
                )
            }
            #[cfg(feature = "pg")]
            Self::Postgres(store) => {
                store
                    .insert_project_registration_durable(project_id, info)
                    .await
            }
        }
    }

    /// Complete a dispatched chat by appending only its routing identity to the
    /// same captured runner. Metadata revisions do not invalidate completion.
    pub async fn append_session_for_container_durable(
        &self,
        expected: &ProjectAndContainerInfo,
        session_id: &str,
    ) -> anyhow::Result<shared_types::persistence::PersistenceWriteOutcome> {
        use shared_types::persistence::PersistenceWriteOutcome;
        match self {
            Self::Memory(inner) => Ok(
                if inner.append_session_for_container(expected, session_id)? {
                    PersistenceWriteOutcome::Committed
                } else {
                    PersistenceWriteOutcome::Superseded
                },
            ),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => {
                store
                    .append_session_for_container_durable(expected, session_id)
                    .await
            }
        }
    }

    /// Confirm durability independently of the local accepted-write mirror.
    /// PostgreSQL always reads the authoritative primary transaction here.
    pub async fn is_session_registration_committed(
        &self,
        expected: &ProjectAndContainerInfo,
        session_id: &str,
    ) -> anyhow::Result<bool> {
        match self {
            Self::Memory(inner) => Ok(inner.get_by_session_id(session_id).is_some_and(|current| {
                crate::adapter::session_container_matches(expected, &current)
                    && expected
                        .persistence_identity()
                        .sessions
                        .get(session_id)
                        .is_none_or(|generation| {
                            current.persistence_identity().sessions.get(session_id)
                                == Some(generation)
                        })
            })),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => {
                store
                    .is_session_registration_committed(expected, session_id)
                    .await
            }
        }
    }

    /// Rebind only a replacement whose physical ownership and workspace have
    /// already been verified by the runtime. Keep historical session IDs.
    pub async fn replace_agent_container_registration_durable(
        &self,
        expected: &ProjectAndContainerInfo,
        evidence: &shared_types::VerifiedAgentReplacement,
    ) -> anyhow::Result<shared_types::persistence::PersistenceWriteOutcome> {
        use shared_types::persistence::PersistenceWriteOutcome;
        match self {
            Self::Memory(inner) => Ok(
                if inner.replace_agent_container_registration(expected, evidence)? {
                    PersistenceWriteOutcome::Committed
                } else {
                    PersistenceWriteOutcome::Superseded
                },
            ),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => {
                store
                    .replace_agent_container_registration_durable(expected, evidence)
                    .await
            }
        }
    }

    /// 追加 session 的 durable 变体（/chat 域响应后映射补录）：与
    /// [`Self::insert_project_with_session_durable`] 同契约——返回 `Ok(true)`
    /// 即主库已提交（超时/失败内部降级 write-behind，chat 不失败）。
    /// Memory 模式等价普通内存写。返回 `Ok(false)` = project 不存在。
    pub async fn add_session_durable(
        &self,
        project_id: &str,
        session_id: &str,
    ) -> anyhow::Result<bool> {
        match self {
            Self::Memory(inner) => Ok(inner.add_session_to_project(project_id, session_id)),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => store.add_session_durable(project_id, session_id).await,
        }
    }

    /// Structural deletion captures the project generation before database I/O.
    /// Delayed fallback cannot delete a newer generation. Memory removes locally.
    pub async fn remove_durable(&self, project_id: &str) -> Option<Arc<ProjectAndContainerInfo>> {
        match self {
            Self::Memory(inner) => inner.remove(project_id),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => store.remove_durable(project_id).await,
        }
    }

    /// Remove only the project incarnation captured by the resource operation.
    pub async fn remove_durable_if_generation(
        &self,
        project_id: &str,
        expected_generation: &str,
    ) -> anyhow::Result<bool> {
        match self {
            Self::Memory(inner) => Ok(inner
                .remove_if_generation(project_id, expected_generation)
                .is_some()),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => {
                store
                    .remove_durable_if_generation(project_id, expected_generation)
                    .await
            }
        }
    }

    pub async fn remove_durable_if_container_identity(
        &self,
        project_id: &str,
        expected_generation: &str,
        expected_container_id: &str,
    ) -> anyhow::Result<bool> {
        match self {
            Self::Memory(inner) => Ok(inner
                .remove_if_container_identity(
                    project_id,
                    expected_generation,
                    expected_container_id,
                )
                .is_some()),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => {
                store
                    .remove_durable_if_container_identity(
                        project_id,
                        expected_generation,
                        expected_container_id,
                    )
                    .await
            }
        }
    }

    /// [`Self::remove_durable`] 的 clear_session 同构（stop 清全部会话）。
    pub async fn clear_session_durable(&self, project_id: &str) {
        match self {
            Self::Memory(inner) => inner.clear_session(project_id),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => store.clear_session_durable(project_id).await,
        }
    }

    /// [`Self::remove_durable`] 的单 session 删除同构。
    pub async fn clear_session_one_durable(&self, project_id: &str, session_id: &str) -> bool {
        match self {
            Self::Memory(inner) => inner.clear_session_one(project_id, session_id),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => {
                store
                    .clear_session_one_durable(project_id, session_id)
                    .await
            }
        }
    }

    /// [`Self::remove_durable`] 的容器级删除同构（容器销毁路径）。
    pub async fn delete_container_with_projects_durable(
        &self,
        container_id: &str,
    ) -> (bool, usize) {
        match self {
            Self::Memory(inner) => inner.delete_container_with_projects(container_id),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => {
                store
                    .delete_container_with_projects_durable(container_id)
                    .await
            }
        }
    }

    /// 按 session_id 读（PG 模式 miss 回源直查主库一次并 hydrate 镜像；
    /// Memory 模式仅内存）。SSE lookup 的兜底路径。
    pub async fn get_by_session_with_fetch(
        &self,
        session_id: &str,
    ) -> Option<Arc<ProjectAndContainerInfo>> {
        match self {
            Self::Memory(inner) => inner.get_by_session_id(session_id),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => store.get_by_session_id_with_fetch(session_id).await,
        }
    }

    /// Fallible SSE lookup: an unavailable or invalid database is not a missing
    /// session. Callers translate that failure into a retriable server error.
    pub async fn get_by_session_id_with_fetch_result(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Option<Arc<ProjectAndContainerInfo>>> {
        match self {
            Self::Memory(inner) => Ok(inner.get_by_session_id(session_id)),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => store.get_by_session_id_with_fetch_result(session_id).await,
        }
    }

    /// Refresh one registration from its authoritative store before verifying a
    /// runtime transition. This does not adopt a physical container or relax CAS.
    pub async fn refresh_project_registration(
        &self,
        project_id: &str,
    ) -> anyhow::Result<Option<Arc<ProjectAndContainerInfo>>> {
        match self {
            Self::Memory(inner) => Ok(inner.get(project_id)),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => store.refresh_project_registration(project_id).await,
        }
    }

    /// Adopt the authoritative container identity when the DB row names the
    /// same physical container as `observed` (rejected-registration fallback).
    /// The in-memory backend is single-process and has no cross-replica cursor
    /// to refresh, so it always reports `false`.
    pub async fn refresh_container_registration_authoritative(
        &self,
        name: &str,
        observed: &ContainerBasicInfo,
        service_type: &ServiceType,
    ) -> anyhow::Result<bool> {
        match self {
            Self::Memory(_) => {
                let _ = (name, observed, service_type);
                Ok(false)
            }
            #[cfg(feature = "pg")]
            Self::Postgres(store) => {
                store
                    .refresh_container_registration_authoritative(name, observed, service_type)
                    .await
            }
        }
    }

    /// The user-scoped on-miss refresh hook for the proxy: PG deployments
    /// re-read the user's authoritative rows through the guarded project
    /// read-through; memory-only deployments have nothing to fall back to.
    #[cfg(feature = "pg")]
    pub fn user_refresh(&self) -> Option<Arc<dyn shared_types::ContainerUserRefresh>> {
        match self {
            Self::Memory(_) => None,
            Self::Postgres(store) => Some(store.clone()),
        }
    }

    /// PG 后端引用（P2：sync/leader 等后端特有任务的装配入口；Memory 为 None）。
    /// 返回 &Arc：调用方可 clone 独立句柄传给后台任务
    #[cfg(feature = "pg")]
    pub fn postgres(&self) -> Option<&Arc<crate::pg::PgStore>> {
        match self {
            Self::Memory(_) => None,
            Self::Postgres(store) => Some(store),
        }
    }

    /// 沙箱镜像追平（`/computer/pod/restart-all`）的操作记录。
    /// PG 后端持久化；内存后端放在本进程里，随进程消失。
    pub fn reconcile_store(&self) -> Option<Arc<dyn shared_types::ReconcileOperationStore>> {
        match self {
            Self::Memory(adapter) => Some(adapter.reconcile.clone()),
            #[cfg(feature = "pg")]
            Self::Postgres(store) => Some(store.reconcile_store()),
        }
    }

    /// 顺手清理超过保留期的追平记录。失败只记日志，不影响调用方。
    pub async fn prune_reconcile_operations(&self) {
        let Some(store) = self.reconcile_store() else {
            return;
        };
        let cutoff =
            chrono::Utc::now() - chrono::Duration::days(shared_types::RECONCILE_RETENTION_DAYS);
        if let Err(error) = store.prune(cutoff).await {
            tracing::debug!(%error, "reconcile operation pruning skipped");
        }
    }

    /// 是否 PG 持久化后端（启动/关停行为分叉的判据）
    pub fn is_postgres(&self) -> bool {
        match self {
            Self::Memory(_) => false,
            #[cfg(feature = "pg")]
            Self::Postgres(_) => true,
        }
    }

    /// 优雅关停：PG 模式 flush write-behind 队列（有界等待）；
    /// Memory 模式 no-op 返回 true（参数留待 PG 分支使用）。返回 false = 有结构性 op 未落盘。
    pub async fn shutdown_flush(&self, timeout: std::time::Duration) -> bool {
        self.shutdown_flush_outcome(timeout).await.is_complete()
    }

    pub async fn shutdown_flush_outcome(
        &self,
        _timeout: std::time::Duration,
    ) -> shared_types::FlushOutcome {
        match self {
            Self::Memory(_) => shared_types::FlushOutcome::Complete,
            #[cfg(feature = "pg")]
            Self::Postgres(store) => store.shutdown_flush_outcome(_timeout).await,
        }
    }
}

impl ProjectStore for ProjectStoreBackend {
    fn get(&self, project_id: &str) -> Option<Arc<ProjectAndContainerInfo>> {
        match self {
            Self::Memory(inner) => inner.get(project_id),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.get(project_id),
        }
    }

    fn contains_key(&self, project_id: &str) -> bool {
        match self {
            Self::Memory(inner) => inner.contains_key(project_id),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.contains_key(project_id),
        }
    }

    fn iter(&self) -> Vec<(String, Arc<ProjectAndContainerInfo>)> {
        match self {
            Self::Memory(inner) => inner.iter(),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.iter(),
        }
    }

    fn get_by_session_id(&self, session_id: &str) -> Option<Arc<ProjectAndContainerInfo>> {
        match self {
            Self::Memory(inner) => inner.get_by_session_id(session_id),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.get_by_session_id(session_id),
        }
    }

    fn get_container_name_by_session(&self, session_id: &str) -> Option<String> {
        match self {
            Self::Memory(inner) => inner.get_container_name_by_session(session_id),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.get_container_name_by_session(session_id),
        }
    }

    fn get_all_container_records(&self) -> Vec<ContainerBasicInfo> {
        match self {
            Self::Memory(inner) => inner.get_all_container_records(),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.get_all_container_records(),
        }
    }

    fn get_projects_by_container_id(
        &self,
        container_id: &str,
    ) -> Vec<Arc<ProjectAndContainerInfo>> {
        match self {
            Self::Memory(inner) => inner.get_projects_by_container_id(container_id),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.get_projects_by_container_id(container_id),
        }
    }

    fn get_container_by_user_id(
        &self,
        user_id: &str,
        service_type: &ServiceType,
    ) -> Option<ContainerBasicInfo> {
        match self {
            Self::Memory(inner) => inner.get_container_by_user_id(user_id, service_type),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.get_container_by_user_id(user_id, service_type),
        }
    }

    fn get_container_by_pod_id(&self, pod_id: &str) -> Option<ContainerBasicInfo> {
        match self {
            Self::Memory(inner) => inner.get_container_by_pod_id(pod_id),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.get_container_by_pod_id(pod_id),
        }
    }

    fn find_projects_by_user_id(
        &self,
        user_id: &str,
        service_type: &ServiceType,
    ) -> Vec<Arc<ProjectAndContainerInfo>> {
        match self {
            Self::Memory(inner) => inner.find_projects_by_user_id(user_id, service_type),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.find_projects_by_user_id(user_id, service_type),
        }
    }

    fn find_projects_by_pod_id(&self, pod_id: &str) -> Vec<Arc<ProjectAndContainerInfo>> {
        match self {
            Self::Memory(inner) => inner.find_projects_by_pod_id(pod_id),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.find_projects_by_pod_id(pod_id),
        }
    }

    fn get_stats(&self) -> StorageStats {
        match self {
            Self::Memory(inner) => inner.get_stats(),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.get_stats(),
        }
    }

    fn dump_summary(&self) -> String {
        match self {
            Self::Memory(inner) => inner.dump_summary(),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.dump_summary(),
        }
    }

    fn insert(&self, project_id: String, info: Arc<ProjectAndContainerInfo>) -> anyhow::Result<()> {
        match self {
            Self::Memory(inner) => inner.insert(project_id, info),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.insert(project_id, info),
        }
    }

    fn insert_with_session(
        &self,
        project_id: String,
        info: Arc<ProjectAndContainerInfo>,
        session_id: Option<&str>,
    ) -> anyhow::Result<()> {
        match self {
            Self::Memory(inner) => inner.insert_with_session(project_id, info, session_id),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.insert_with_session(project_id, info, session_id),
        }
    }

    fn add_session_to_project(&self, project_id: &str, session_id: &str) -> bool {
        match self {
            Self::Memory(inner) => inner.add_session_to_project(project_id, session_id),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.add_session_to_project(project_id, session_id),
        }
    }

    fn remove(&self, project_id: &str) -> Option<Arc<ProjectAndContainerInfo>> {
        match self {
            Self::Memory(inner) => inner.remove(project_id),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.remove(project_id),
        }
    }

    fn clear_session(&self, project_id: &str) {
        match self {
            Self::Memory(inner) => inner.clear_session(project_id),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.clear_session(project_id),
        }
    }

    fn clear_session_one(&self, project_id: &str, session_id: &str) -> bool {
        match self {
            Self::Memory(inner) => inner.clear_session_one(project_id, session_id),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.clear_session_one(project_id, session_id),
        }
    }

    fn update_activity(&self, project_id: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        match self {
            Self::Memory(inner) => inner.update_activity(project_id),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.update_activity(project_id),
        }
    }

    fn update_activity_if_container_current(
        &self,
        project_id: &str,
        container_id: &str,
        workload_uid: Option<&str>,
    ) -> Option<chrono::DateTime<chrono::Utc>> {
        match self {
            Self::Memory(inner) => {
                inner.update_activity_if_container_current(project_id, container_id, workload_uid)
            }
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => {
                inner.update_activity_if_container_current(project_id, container_id, workload_uid)
            }
        }
    }

    fn update_session_activity(&self, session_id: &str) -> bool {
        match self {
            Self::Memory(inner) => inner.update_session_activity(session_id),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.update_session_activity(session_id),
        }
    }

    fn update_agent_status(&self, project_id: &str, status: i32, message: &str) -> bool {
        match self {
            Self::Memory(inner) => inner.update_agent_status(project_id, status, message),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.update_agent_status(project_id, status, message),
        }
    }

    fn apply_agent_status_observation(
        &self,
        project_id: &str,
        observation: &AgentStatusObservation,
    ) -> bool {
        match self {
            Self::Memory(inner) => inner.apply_agent_status_observation(project_id, observation),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.apply_agent_status_observation(project_id, observation),
        }
    }

    fn delete_container_with_projects(&self, container_id: &str) -> (bool, usize) {
        match self {
            Self::Memory(inner) => inner.delete_container_with_projects(container_id),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.delete_container_with_projects(container_id),
        }
    }
}

impl ContainerLookup for ProjectStoreBackend {
    fn find_by_user_id(&self, user_id: &str, service_type: &ServiceType) -> Option<String> {
        match self {
            Self::Memory(inner) => inner.find_by_user_id(user_id, service_type),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.find_by_user_id(user_id, service_type),
        }
    }

    fn find_by_project_id(&self, project_id: &str, service_type: &ServiceType) -> Option<String> {
        match self {
            Self::Memory(inner) => inner.find_by_project_id(project_id, service_type),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.find_by_project_id(project_id, service_type),
        }
    }

    fn find_by_pod_id(&self, pod_id: &str, service_type: &ServiceType) -> Option<String> {
        match self {
            Self::Memory(inner) => inner.find_by_pod_id(pod_id, service_type),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.find_by_pod_id(pod_id, service_type),
        }
    }

    fn find_app_runtime_addr(&self, app_id: &str) -> Option<String> {
        match self {
            Self::Memory(inner) => inner.find_app_runtime_addr(app_id),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.find_app_runtime_addr(app_id),
        }
    }

    fn find_project_scope(
        &self,
        project_id: &str,
        service_type: &ServiceType,
    ) -> Option<shared_types::ProjectScope> {
        match self {
            Self::Memory(inner) => inner.find_project_scope(project_id, service_type),
            #[cfg(feature = "pg")]
            Self::Postgres(inner) => inner.find_project_scope(project_id, service_type),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 枚举静态分发的最小语义验证：经 ProjectStore trait 调用与直接调用
    /// 内存实现等价（M3 加入 Postgres 变体后，同一测试面将覆盖两变体一致性）。
    #[test]
    fn memory_backend_dispatches_through_trait() {
        let adapter = ProjectAdapter::new("test-ns".into(), "cluster.local".into());
        let backend = ProjectStoreBackend::Memory(Arc::new(adapter));

        let mut info = ProjectAndContainerInfo::new("proj-1".into());
        info.set_service_type(Some(ServiceType::WebAgentRunner));
        info.set_container(Some(ContainerBasicInfo {
            container_id: "c-1".into(),
            container_name: "container-1".into(),
            container_ip: "127.0.0.1".into(),
            internal_port: 8086,
            external_port: 0,
            project_id: "proj-1".into(),
            status: "running".into(),
            created_at: chrono::Utc::now(),
            service_url: "http://container-1".into(),
            workload_uid: None,
        }));
        backend
            .insert_with_session("proj-1".into(), Arc::new(info), Some("sess-1"))
            .expect("insert via trait");

        assert!(backend.contains_key("proj-1"));
        assert_eq!(
            backend.get_container_name_by_session("sess-1").as_deref(),
            Some("container-1")
        );
        assert!(backend.get_by_session_id("sess-1").is_some());
        assert_eq!(backend.get_stats().total_projects, 1);
        assert!(backend.remove("proj-1").is_some());
        assert!(!backend.contains_key("proj-1"));
    }

    /// ContainerLookup 经枚举转发（Pingora 注入路径）。
    #[test]
    fn memory_backend_implements_container_lookup() {
        let adapter = ProjectAdapter::new("test-ns".into(), "cluster.local".into());
        let backend = ProjectStoreBackend::Memory(Arc::new(adapter));

        let mut info = ProjectAndContainerInfo::new("proj-2".into());
        info.set_service_type(Some(ServiceType::WebAgentRunner));
        info.set_user_id(Some("user-1".into()));
        backend
            .insert("proj-2".into(), Arc::new(info))
            .expect("insert");

        let lookup: &dyn ContainerLookup = &backend;
        // 无容器信息的 project：find_by_project_id 返回 None（尚未 ensure 容器）
        assert!(
            lookup
                .find_by_project_id("proj-2", &ServiceType::WebAgentRunner)
                .is_none()
        );
        assert!(
            lookup
                .find_by_user_id("user-1", &ServiceType::WebAgentRunner)
                .is_none()
        );
    }

    /// load_from_rows 不存在于契约（快照构造走 memory_mirror 特有能力）。
    /// 此处仅验证 mirror 访问器返回同一实现的统计语义。
    #[test]
    fn memory_mirror_accessor() {
        let adapter = ProjectAdapter::new("test-ns".into(), "cluster.local".into());
        let backend = ProjectStoreBackend::Memory(Arc::new(adapter));
        assert_eq!(backend.memory_mirror().get_stats().total_projects, 0);
    }
}
