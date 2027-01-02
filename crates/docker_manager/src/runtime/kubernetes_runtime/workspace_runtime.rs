use super::*;

#[cfg(feature = "kubernetes")]
#[async_trait]
impl WorkspaceRuntime for KubernetesRuntime {
    async fn workspace_volume_name(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<String> {
        // RBD 卷 rcoder 不可挂载（无路径视角）——PVC 名即存储事实
        use crate::runtime::k8s_pvc::K8sPvcOps;
        self.workspace_pvc_name(identifier, service_type)
    }

    async fn resolve_workspace_path(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Option<String>> {
        // 阶段2: rcoder 静态 PV 挂 CephFS 根 → {RCODER_CEPHFS_ROOT}/{subvolumePath}
        // (subvolumePath 形如 /volumes/csi/<uuid>/<subuuid>, fs 根绝对路径)。
        // file-server 经此聚合路径访问 agent 数据 (tree/git/skills), 不启动 agent pod。
        let cephfs_root =
            std::env::var("RCODER_CEPHFS_ROOT").unwrap_or_else(|_| "/app/cephfs-root".to_string());
        let subvolume_path = self
            .resolve_subvolume_path(identifier, service_type)
            .await?;
        // subvolumePath 以 / 开头 (fs 绝对路径); trim 防御性处理确保单斜杠拼接
        let sub = subvolume_path.trim_start_matches('/');
        Ok(Some(format!("{cephfs_root}/{sub}")))
    }

    async fn resolve_workspace_path_by_pvcname(
        &self,
        pvc_name: &str,
    ) -> ContainerRuntimeResult<Option<String>> {
        // 阶段3 lazy mv: 与 resolve_workspace_path 同, 但用任意 PVC 名 (共享 PVC 如 rcoder-workspace)
        let cephfs_root =
            std::env::var("RCODER_CEPHFS_ROOT").unwrap_or_else(|_| "/app/cephfs-root".to_string());
        let subvolume_path = self.resolve_subvolume_path_by_pvcname(pvc_name).await?;
        let sub = subvolume_path.trim_start_matches('/');
        Ok(Some(format!("{cephfs_root}/{sub}")))
    }

    /// per-agent workspace PVC 存在性（混住判据读侧, 30s TTL 缓存）。
    ///
    /// PVC 存在 = 该用户已切 RBD（转发层路由依据）；不存在 = 共享用户。
    /// 只读不创建（ensure 会把共享用户误变 RBD 用户——判据必须走本方法）。
    /// TTL 取 30s：迁移 cutover 翻转后最多一个窗口内判据滞后（此时容器已
    /// 按 RBD 起，转发路径不受影响；共享残留窗口只影响"转发 vs 本地"选择）。
    async fn workspace_pvc_exists(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<bool> {
        use crate::runtime::k8s_pvc::K8sPvcOps;
        let cache_key = self.migration_cache_key(identifier, service_type);
        if let Some((exists, _, at)) = self.workspace_exists_cache.read().await.get(&cache_key)
            && at.elapsed() < WORKSPACE_CRITERIA_TTL
        {
            return Ok(*exists);
        }
        // sampled_at 语义同 migration_state(防旧值覆盖 set_state 的即时写)。
        let sampled_at = std::time::Instant::now();
        let pvc_name = self.workspace_pvc_name(identifier, service_type)?;
        // 单次 GET 同时取 exists + annotation(read_migration_annotation 会对
        // 同一 PVC 再发一次全量 GET——合并掉)。
        let (exists, state) = match self.pvcs().get_opt(&pvc_name).await {
            Ok(pvc) => {
                let value = pvc
                    .as_ref()
                    .and_then(|p| p.metadata.annotations.as_ref())
                    .and_then(|a| a.get(shared_types::WORKSPACE_MIGRATION_ANNOTATION))
                    .map(String::as_str);
                (
                    pvc.is_some(),
                    shared_types::WorkspaceMigrationState::from_annotation(value),
                )
            }
            Err(e) => {
                return Err(ContainerRuntimeError::K8sError(format!(
                    "workspace_pvc_exists: get PVC '{pvc_name}' failed: {e}"
                )));
            }
        };
        self.upsert_cache_if_not_stale(&cache_key, (exists, state), sampled_at)
            .await;
        Ok(exists)
    }

    /// 迁移状态（PVC annotation, 30s TTL 缓存——与 exists 同 cache 同口径,
    /// 一次 GET 同时得两个判据; annotation 缺失/无法识别 → NotMigrated）。
    async fn workspace_migration_state(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<shared_types::WorkspaceMigrationState> {
        use crate::runtime::k8s_pvc::K8sPvcOps;
        let cache_key = self.migration_cache_key(identifier, service_type);
        if let Some((_, state, at)) = self.workspace_exists_cache.read().await.get(&cache_key)
            && at.elapsed() < WORKSPACE_CRITERIA_TTL
        {
            return Ok(*state);
        }
        // 单次 GET 同时取 exists + annotation(此前 get_opt 后又全量 GET 同一
        // PVC, 每请求两次 API); miss 后**回写缓存**——此前只读不写导致
        // intercept 每请求都打 API, 快路径名不副实, 且 replacement 冷缓存
        // 对 RBD 用户永远 Conflict 也同根于此。
        // sampled_at 记 GET 发起时刻: 若期间 set_state 已写入更新值(如
        // cutover 翻 Migrated), 本回写不得用旧查询结果覆盖(写时间单调)。
        let sampled_at = std::time::Instant::now();
        let pvc_name = self.workspace_pvc_name(identifier, service_type)?;
        let (exists, state) = match self.pvcs().get_opt(&pvc_name).await {
            Ok(Some(pvc)) => {
                let value = pvc
                    .metadata
                    .annotations
                    .as_ref()
                    .and_then(|a| a.get(shared_types::WORKSPACE_MIGRATION_ANNOTATION))
                    .map(String::as_str);
                (
                    true,
                    shared_types::WorkspaceMigrationState::from_annotation(value),
                )
            }
            Ok(None) => (false, shared_types::WorkspaceMigrationState::NotMigrated),
            Err(e) => {
                return Err(ContainerRuntimeError::K8sError(format!(
                    "get PVC '{pvc_name}': {e}"
                )));
            }
        };
        self.upsert_cache_if_not_stale(&cache_key, (exists, state), sampled_at)
            .await;
        Ok(state)
    }

    /// per-agent PVC 的新鲜读数（迁移标记 + 来源标），不经 30s 判据缓存；读后回写缓存，
    /// 使本副本随后的请求立即按新状态路由（不覆盖比本次查询发起更晚的写入）。
    /// 调用方：转发层在把写放行到共享卷之前 / 需要卷来历时；ensure 在选择卷之前。
    async fn workspace_pvc_fresh_state(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Option<shared_types::legacy_workspace::WorkspacePvcState>> {
        use crate::runtime::k8s_pvc::{K8sPvcOps, pvc_migration_state, pvc_volume_origin};
        let cache_key = self.migration_cache_key(identifier, service_type);
        let sampled_at = std::time::Instant::now();
        let pvc_name = self.workspace_pvc_name(identifier, service_type)?;
        let pvc = self.pvcs().get_opt(&pvc_name).await.map_err(|error| {
            ContainerRuntimeError::K8sError(format!(
                "workspace_pvc_fresh_state: get PVC '{pvc_name}' failed: {error}"
            ))
        })?;
        let fresh = pvc
            .as_ref()
            .map(|pvc| shared_types::legacy_workspace::WorkspacePvcState {
                migration_state: pvc_migration_state(pvc),
                origin: pvc_volume_origin(pvc),
            });
        let cached = match &fresh {
            Some(fresh) => (true, fresh.migration_state),
            None => (false, shared_types::WorkspaceMigrationState::NotMigrated),
        };
        self.upsert_cache_if_not_stale(&cache_key, cached, sampled_at)
            .await;
        Ok(fresh)
    }

    /// 实际转发目标的挂载核验：地址对应的 agent Pod 必须把 `identifier` 的 per-agent
    /// PVC 挂为工作区卷。见 [`crate::runtime::k8s_agent_query`] 的实现说明。
    async fn pod_mounts_workspace_pvc(
        &self,
        pod_ip: &str,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<bool> {
        self.pod_mounts_workspace_pvc_inner(pod_ip, identifier, service_type)
            .await
    }

    /// 翻迁移状态（patch PVC annotation; NotMigrated = 移除 annotation）。
    /// 成功后即时写缓存（否则 30s TTL 窗口内判据滞后——cutover 后首个
    /// 请求可能仍走共享卷）。PVC 不存在 → NotFound。
    async fn mark_workspace_volume_rolled_back(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<()> {
        use crate::runtime::k8s_pvc::K8sPvcOps;
        let pvc_name = self.workspace_pvc_name(identifier, service_type)?;
        // 卷不存在（rollback 前卷已被清理等）→ no-op：标记的对象都缺了，
        // 续接分支自然不成立。
        let Some(existing) =
            self.pvcs().get_opt(&pvc_name).await.map_err(|e| {
                ContainerRuntimeError::K8sError(format!("get PVC '{pvc_name}': {e}"))
            })?
        else {
            return Ok(());
        };
        let origin = existing
            .metadata
            .labels
            .as_ref()
            .and_then(|labels| labels.get(crate::runtime::k8s_pvc::VOLUME_ORIGIN_LABEL))
            .cloned()
            .unwrap_or_default();
        if origin != crate::runtime::k8s_pvc::VOLUME_ORIGIN_FRESH_INIT {
            // 非 fresh-init 卷（phase-a/存量）本就不会被续接分支认领。
            return Ok(());
        }
        let uid = existing.metadata.uid.clone().ok_or_else(|| {
            ContainerRuntimeError::Conflict(format!("PVC '{pvc_name}' has no UID"))
        })?;
        let rv = existing.metadata.resource_version.clone().ok_or_else(|| {
            ContainerRuntimeError::Conflict(format!("PVC '{pvc_name}' has no resourceVersion"))
        })?;
        let patch = serde_json::json!({
            "metadata": {
                "uid": uid,
                "resourceVersion": rv,
                "labels": {crate::runtime::k8s_pvc::VOLUME_ORIGIN_LABEL: crate::runtime::k8s_pvc::VOLUME_ORIGIN_ROLLED_BACK}
            }
        });
        self.pvcs()
            .patch(
                &pvc_name,
                &kube::api::PatchParams::default(),
                &kube::api::Patch::Merge(&patch),
            )
            .await
            .map_err(|e| {
                ContainerRuntimeError::K8sError(format!("patch PVC '{pvc_name}' origin label: {e}"))
            })?;
        Ok(())
    }

    async fn set_workspace_migration_state(
        &self,
        identifier: &str,
        service_type: &ServiceType,
        state: shared_types::WorkspaceMigrationState,
    ) -> ContainerRuntimeResult<()> {
        use crate::runtime::k8s_pvc::K8sPvcOps;
        let pvc_name = self.workspace_pvc_name(identifier, service_type)?;
        let existing = self
            .pvcs()
            .get_opt(&pvc_name)
            .await
            .map_err(|e| ContainerRuntimeError::K8sError(format!("get PVC '{pvc_name}': {e}")))?
            .ok_or_else(|| {
                ContainerRuntimeError::ContainerNotFound(format!(
                    "PVC '{pvc_name}' not found; run phase-a before flipping migration state"
                ))
            })?;
        let uid = existing.metadata.uid.clone().ok_or_else(|| {
            ContainerRuntimeError::Conflict(format!("PVC '{pvc_name}' has no UID"))
        })?;
        let rv = existing.metadata.resource_version.clone().ok_or_else(|| {
            ContainerRuntimeError::Conflict(format!("PVC '{pvc_name}' has no resourceVersion"))
        })?;
        // NotMigrated 必须用显式 null 删除 key——RFC 7386 下空对象 {} 是
        // **无操作**(不删任何 key), 之前的 annotations:{} 导致 rollback 只
        // 改缓存、PVC 上 annotation 保留, 30s TTL 过后判据回弹 migrated
        // (静默假回滚, 比不提供 rollback 更危险)。
        let annotations = match state.as_annotation() {
            Some(value) => serde_json::json!({
                shared_types::WORKSPACE_MIGRATION_ANNOTATION: value
            }),
            None => serde_json::json!({
                shared_types::WORKSPACE_MIGRATION_ANNOTATION: serde_json::Value::Null
            }),
        };
        let patch = serde_json::json!({
            "metadata": {"uid": uid, "resourceVersion": rv, "annotations": annotations}
        });
        self.pvcs()
            .patch(
                &pvc_name,
                &kube::api::PatchParams::default(),
                &kube::api::Patch::Merge(&patch),
            )
            .await
            .map_err(|e| match &e {
                kube::Error::Api(response) if response.code == 404 => {
                    ContainerRuntimeError::ContainerNotFound(format!("PVC '{pvc_name}' vanished"))
                }
                kube::Error::Api(response) if response.code == 409 => {
                    ContainerRuntimeError::Conflict(format!(
                        "PVC '{pvc_name}' changed concurrently; retry"
                    ))
                }
                other => ContainerRuntimeError::K8sError(format!(
                    "patch PVC '{pvc_name}' migration state: {other}"
                )),
            })?;
        // 即时写缓存: cutover 后首个请求就要按新判据路由
        self.workspace_exists_cache.write().await.insert(
            self.migration_cache_key(identifier, service_type),
            (true, state, std::time::Instant::now()),
        );
        Ok(())
    }

    async fn workspace_volume_attached(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<bool> {
        self.workspace_volume_attached_inner(identifier, service_type)
            .await
    }

    /// 申请空间：per-agent PVC 的容量。只读观测缓存，不发 I/O——第一次读是
    /// 空的，后台查询写回之后才有值。
    ///
    /// 缓存键和查询都用 PVC 名（与 [`Self::workspace_pvc_exists`] 同一个命名），
    /// 所以 computer 族的两个类型问到的是同一块卷。
    async fn workspace_provisioned_bytes(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Option<u64>> {
        use crate::runtime::k8s_pvc::K8sPvcOps;
        if !container_runtime_api::in_computer_workspace_scope(identifier, service_type)? {
            return Ok(None);
        }
        let pvc_name = self.workspace_pvc_name(identifier, service_type)?;
        Ok(self.workspace_provisioned.get(&pvc_name))
    }

    fn workspace_layout_hint(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> container_runtime_api::WorkspaceLayoutHint {
        use crate::runtime::k8s_pvc::K8sPvcOps;
        use container_runtime_api::WorkspaceLayoutHint as Hint;
        use shared_types::WorkspaceMigrationState;

        let Ok(cache_key) = self.workspace_pvc_name(identifier, service_type) else {
            return Hint::Unknown;
        };
        // 只凭缓存回答：锁正被别人拿着、或者条目已经过期，都算不知道。这里
        // 绝不为了分类去发 API 请求。
        let Ok(cache) = self.workspace_exists_cache.try_read() else {
            return Hint::Unknown;
        };
        match cache.get(&cache_key) {
            Some((_, state, sampled_at)) if sampled_at.elapsed() < WORKSPACE_CRITERIA_TTL => {
                match state {
                    WorkspaceMigrationState::Migrated => Hint::KnownPerAgent,
                    WorkspaceMigrationState::NotMigrated => Hint::KnownShared,
                }
            }
            _ => Hint::Unknown,
        }
    }

    async fn run_workspace_migration_sync(
        &self,
        identifier: &str,
        service_type: &ServiceType,
        mode: shared_types::WorkspaceSyncMode,
        src_pvc: &str,
    ) -> ContainerRuntimeResult<()> {
        self.run_workspace_migration_sync_inner(identifier, service_type, mode, src_pvc)
            .await
    }

    async fn backfill_workspace(
        &self,
        identifier: &str,
        service_type: &ServiceType,
        backfill: &shared_types::WorkspaceBackfill,
        src_pvc: &str,
    ) -> ContainerRuntimeResult<shared_types::WorkspaceBackfillReport> {
        self.run_workspace_backfill_inner(identifier, service_type, backfill, src_pvc)
            .await
    }

    async fn check_workspace_migration_config(&self) -> ContainerRuntimeResult<()> {
        self.workspace_migration_config_check()
    }

    /// 枚举某 service_type 的所有 per-app PVC，从 PVC 名反解 identifier（app_id）。
    ///
    /// 用于 storage/query 发现"有持久数据"的 app（含已 delete 但 PVC 保留的孤儿）——
    /// `list_deployments` 只能拿运行中的，PVC 才是持久数据的真源。
    /// PVC 名格式见 `workspace_pvc_name`：`{sanitize(container_prefix)}-{identifier(_→-)}-workspace`，
    /// identifier 经 app_id 校验已是 DNS-1123（无下划线），故反解结果即原 identifier。
    async fn list_workspace_identifiers(
        &self,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<Vec<String>> {
        let selector = format!("service_type={}", service_type);
        let list = self
            .pvcs()
            .list(&ListParams::default().labels(&selector))
            .await
            .map_err(|e| {
                ContainerRuntimeError::K8sError(format!(
                    "list_workspace_identifiers: list PVC failed (service_type={}): {}",
                    service_type, e
                ))
            })?;
        // 前缀/后缀与 workspace_pvc_name 保持一致，反解中间段为 identifier
        let prefix = format!(
            "{}-",
            Self::sanitize_k8s_name_part(&self.service_container_prefix(service_type)?)
        );
        let suffix = "-workspace";
        let mut ids = Vec::with_capacity(list.items.len());
        for pvc in list.items {
            if let Some(name) = pvc.metadata.name.as_deref()
                && let Some(mid) = name
                    .strip_prefix(prefix.as_str())
                    .and_then(|s| s.strip_suffix(suffix))
            {
                ids.push(mid.to_string());
            }
        }
        Ok(ids)
    }

    async fn ensure_workspace(
        &self,
        identifier: &str,
        service_type: &ServiceType,
        storage_size: Option<&str>,
    ) -> ContainerRuntimeResult<()> {
        // 复用 K8sPvcOps::ensure_workspace_pvc (幂等: active→复用 / not_found→创建)
        self.ensure_workspace_pvc(identifier, service_type, storage_size)
            .await?;
        // 缓存即时失效: PVC 此刻必存在, 写 true——否则刚创建的 volume 在
        // workspace_pvc_exists 的 30s TTL 窗口内仍可能读到 false（新用户
        // 首个文件请求会落本地共享卷读到空数据）。
        use crate::runtime::k8s_pvc::K8sPvcOps;
        let pvc_name = self.workspace_pvc_name(identifier, service_type)?;
        let state = self
            .read_migration_annotation(&pvc_name)
            .await
            .unwrap_or(shared_types::WorkspaceMigrationState::NotMigrated);
        self.workspace_exists_cache.write().await.insert(
            self.migration_cache_key(identifier, service_type),
            (true, state, std::time::Instant::now()),
        );
        Ok(())
    }

    async fn destroy_app_pvc(&self, app_id: &str) -> ContainerRuntimeResult<()> {
        // 委派 K8sPvcOps::destroy_workspace_pvc (service_type=Userapp; 仅 Userapp 走此路径,
        // agent PVC 永不删)。trait 方法默认 no-op, Docker 不覆盖。
        // 显式消歧: WorkspaceRuntime trait 也定义了同名方法(见下)。
        let snapshot = self.capture_deletion(app_id, None).await?;
        if snapshot
            .resources
            .iter()
            .any(|r| r.kind == shared_types::AppResourceKind::Deployment)
        {
            return Err(ContainerRuntimeError::Conflict(
                "application compute must be deleted before storage".into(),
            ));
        }
        // 兜底回收存量第二块 `-data` PVC（单卷化前的旧布局；新部署不存在=幂等 no-op）。
        // 失败不吞：半清理状态（数据卷残留=孤儿计费）比整体失败更难对账。
        self.delete_captured(&snapshot, true).await
    }

    async fn destroy_app_storage_snapshot(
        &self,
        snapshot: &shared_types::AppDeletionSnapshot,
    ) -> ContainerRuntimeResult<()> {
        self.delete_captured(snapshot, true).await
    }

    async fn destroy_workspace_pvc(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<()> {
        // 消歧: 显式调 K8sPvcOps 同名方法（per-agent PVC 删除的实际实现）
        K8sPvcOps::destroy_workspace_pvc(self, identifier, service_type).await
    }

    async fn capture_app_storage_resize(
        &self,
        context: &shared_types::UserAppExecutionContext,
    ) -> ContainerRuntimeResult<Option<shared_types::UserAppStorageResizeTarget>> {
        self.capture_storage_resize(context).await.map(Some)
    }

    async fn resize_app_storage_target(
        &self,
        target: &shared_types::UserAppStorageResizeTarget,
        new_size: &str,
    ) -> ContainerRuntimeResult<StorageResizeOutcome> {
        self.resize_storage_target(target, new_size, None).await
    }

    async fn resize_app_storage(
        &self,
        app_id: &str,
        new_size: &str,
    ) -> ContainerRuntimeResult<StorageResizeOutcome> {
        // 委派 K8sPvcOps::resize_app_pvc（读当前值→比较→patch/事实拒绝）。
        // trait 方法默认 no-op, Docker 不覆盖（bind 目录无容量语义）。
        K8sPvcOps::resize_app_pvc(self, app_id, new_size).await
    }
}

/// 判据缓存的有效期：迁移 cutover 翻转后最多一个窗口内判据滞后（此时容器
/// 已按 RBD 起，转发路径不受影响；共享残留窗口只影响"转发 vs 本地"的选择）。
const WORKSPACE_CRITERIA_TTL: std::time::Duration = std::time::Duration::from_secs(30);

impl KubernetesRuntime {
    /// 判据缓存键 = 物理 PVC 名（终审 F5）：ComputerAgentRunner 与
    /// ComputerNormalProject 同 PVC 但不同 service_type——此前
    /// `{service_type}/{identifier}` 双键会同一 PVC 返回 Migrated 与
    /// NotMigrated 并存（cutover 只 warm 一个键）。PVC 名是物理唯一键。
    fn migration_cache_key(&self, identifier: &str, service_type: &ServiceType) -> String {
        use crate::runtime::k8s_pvc::K8sPvcOps;
        self.workspace_pvc_name(identifier, service_type)
            .unwrap_or_else(|_| format!("{service_type}/{identifier}"))
    }
    /// 缓存回写防旧值覆盖（并发终审 A）: 若现有条目的写入时刻晚于本次查询
    /// 的发起时刻（如 cutover 的 set_state 即时写入），本次结果作废不回写。
    /// set_state/ensure_workspace 的权威写入不经此守卫（无条件写）。
    async fn upsert_cache_if_not_stale(
        &self,
        cache_key: &str,
        value: (bool, shared_types::WorkspaceMigrationState),
        sampled_at: std::time::Instant,
    ) {
        let mut cache = self.workspace_exists_cache.write().await;
        if let Some((_, _, existing_at)) = cache.get(cache_key)
            && *existing_at > sampled_at
        {
            return; // 期间已有更新写入, 旧查询结果作废
        }
        cache.insert(
            cache_key.to_string(),
            (value.0, value.1, std::time::Instant::now()),
        );
    }

    /// 读 PVC 的迁移 annotation（无法识别的值 → NotMigrated）。私有 helper
    /// （非 WorkspaceRuntime 接口——内部实现细节）。
    async fn read_migration_annotation(
        &self,
        pvc_name: &str,
    ) -> ContainerRuntimeResult<shared_types::WorkspaceMigrationState> {
        let pvc =
            self.pvcs().get(pvc_name).await.map_err(|e| {
                ContainerRuntimeError::K8sError(format!("get PVC '{pvc_name}': {e}"))
            })?;
        let value = pvc
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(shared_types::WORKSPACE_MIGRATION_ANNOTATION))
            .map(String::as_str);
        Ok(shared_types::WorkspaceMigrationState::from_annotation(
            value,
        ))
    }
}

/// [`WorkspaceRuntime::set_workspace_migration_state`] 的 `'static` 版本
/// （第八轮复审 P1）：首建的完成者任务在编排 future 取消后仍要完成
/// marker PATCH + 判据缓存写，门禁（migration_guard）随任务持有至此——
/// 提前放行会让路由缓存（仍 NotMigrated）与 PVC（已 Migrated）分裂，
/// 并发写落旧共享卷。
/// 成功时返回**本次实际读取并 PATCH 的 PVC UID**——对账必须以此身份核对
///（第十二轮 P1：外部再 GET 是另一次采样，同名换代时会认错对象）。
/// marker 写入三态（codex 复审 2026-11-20）：完成者的门禁处置必须区分
/// "从未发出写"与"写已发出结果未知"——前者可直接收束，后者需 RV 栅栏
/// 淘汰在途写后才可放行。
pub(crate) enum MarkerSetOutcome {
    /// PATCH 已确认应用（缓存已写）。携带 setter 自身读到的 PVC UID。
    Applied(String),
    /// 确定没有任何写落地：GET 阶段失败（未发出），或 PATCH 被服务端
    /// 明确拒绝（404 目标消失 / 409 RV 冲突 / 其他 4xx 拒绝）。
    NothingApplied,
    /// PATCH 已发出但结果未知（传输失败/超时/5xx——可能已到达服务端）。
    /// 携带目标对象 UID 与写入前提 RV：完成者据此做 RV 条件的状态推进
    /// 栅栏——对象 RV 越过该值后，此在途写永远 409，不可能再落地。
    Unknown {
        pvc_uid: String,
        resource_version: String,
    },
}

pub(crate) async fn set_migration_state_detached(
    client: Client,
    namespace: String,
    cache: Arc<RwLock<std::collections::HashMap<String, WorkspaceMigrationCacheValue>>>,
    pvc_name: String,
    cache_key: String,
    state: shared_types::WorkspaceMigrationState,
) -> ContainerRuntimeResult<MarkerSetOutcome> {
    let pvcs: kube::Api<k8s_openapi::api::core::v1::PersistentVolumeClaim> =
        kube::Api::namespaced(client, &namespace);
    // codex 复审（2026-11-23）P1：RV 竞争重试必须**内聚锚定**——绑定首次
    // GET 读到的（UID + volume-origin），重试只刷新 RV。否则外层重试的
    // 新一轮 GET 会重新认领同名对象（phase-a 换代卷/被标 rolled-back 的
    // 卷都能被重写成 migrated，撤销并发决策）。
    const RV_RACE_ATTEMPTS: u8 = 3;
    let mut attempt: u8 = 0;
    let mut anchor: Option<(String, Option<String>)> = None;
    loop {
        // GET 阶段的任何失败 = 从未发出写（NotSent）：终态返回，不重试
        // （404 = 卷不在，交上层重新判定；不得把后续同名对象的标记当作
        // 本操作证据——codex 反例：GET 失败后同名替换 PVC 自带 migrated
        // 被误认成功）。
        let existing = match pvcs.get_opt(&pvc_name).await {
            Ok(Some(existing)) => existing,
            Ok(None) => return Ok(MarkerSetOutcome::NothingApplied),
            Err(error) => {
                return Err(ContainerRuntimeError::K8sError(format!(
                    "get PVC '{pvc_name}': {error}"
                )));
            }
        };
        let (Some(uid), Some(rv)) = (
            existing.metadata.uid.clone(),
            existing.metadata.resource_version.clone(),
        ) else {
            return Err(ContainerRuntimeError::Conflict(format!(
                "PVC '{pvc_name}' has no uid/resourceVersion"
            )));
        };
        let origin = existing
            .metadata
            .labels
            .as_ref()
            .and_then(|labels| labels.get(crate::runtime::k8s_pvc::VOLUME_ORIGIN_LABEL))
            .cloned();
        match &anchor {
            None => anchor = Some((uid.clone(), origin)),
            Some((anchored_uid, anchored_origin)) => {
                if anchored_uid != &uid {
                    tracing::warn!(
                        pvc = %pvc_name,
                        anchored_uid = %anchored_uid,
                        current_uid = %uid,
                        "marker write retry saw a replaced same-name PVC; refusing to reclaim"
                    );
                    return Ok(MarkerSetOutcome::NothingApplied);
                }
                if anchored_origin != &origin {
                    tracing::warn!(
                        pvc = %pvc_name,
                        anchored_origin = ?anchored_origin,
                        current_origin = ?origin,
                        "marker write retry saw volume-origin change; refusing to overwrite"
                    );
                    return Ok(MarkerSetOutcome::NothingApplied);
                }
            }
        }
        let annotations = match state.as_annotation() {
            Some(value) => serde_json::json!({
                shared_types::WORKSPACE_MIGRATION_ANNOTATION: value
            }),
            None => serde_json::json!({
                shared_types::WORKSPACE_MIGRATION_ANNOTATION: serde_json::Value::Null
            }),
        };
        let patch = serde_json::json!({
            "metadata": {"uid": uid, "resourceVersion": rv, "annotations": annotations}
        });
        match pvcs
            .patch(
                &pvc_name,
                &kube::api::PatchParams::default(),
                &kube::api::Patch::Merge(&patch),
            )
            .await
        {
            Ok(_) => {
                // 即时写缓存：完成者场景下这是"取消后路由与 PVC 收敛"的关键一步。
                cache
                    .write()
                    .await
                    .insert(cache_key, (true, state, std::time::Instant::now()));
                return Ok(MarkerSetOutcome::Applied(uid));
            }
            Err(kube::Error::Api(response)) if response.code == 409 => {
                // RV 冲突被拒（刚建 PVC 的 CSI binder 注解写入是典型来源）：
                // 服务端证明本次写未落地。锚定身份不变时重 GET 拿新 RV 重试；
                // 预算耗尽按确定未落地终态返回。
                if attempt < RV_RACE_ATTEMPTS {
                    attempt += 1;
                    tracing::warn!(
                        pvc = %pvc_name,
                        attempt,
                        "migration marker PATCH rejected by RV race; retrying with fresh RV"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    continue;
                }
                return Ok(MarkerSetOutcome::NothingApplied);
            }
            Err(kube::Error::Api(response)) if response.code == 404 => {
                // 目标在应用时已消失：本次写确定未落地（终态，不重试）。
                return Ok(MarkerSetOutcome::NothingApplied);
            }
            Err(kube::Error::Api(response)) if (400..500).contains(&response.code) => {
                // 其他 4xx 明确拒绝：未落地（终态）。
                return Ok(MarkerSetOutcome::NothingApplied);
            }
            Err(other) => {
                // 传输失败/超时/5xx：写可能已到达服务端——结果未知。交出写入
                // 前提（UID+RV）供完成者做 RV 栅栏淘汰；原始错误仅记日志。
                tracing::warn!(
                    pvc = %pvc_name,
                    error = %other,
                    "migration marker PATCH outcome unknown; handing UID/RV precondition to completer fence"
                );
                return Ok(MarkerSetOutcome::Unknown {
                    pvc_uid: uid,
                    resource_version: rv,
                });
            }
        }
    }
}
