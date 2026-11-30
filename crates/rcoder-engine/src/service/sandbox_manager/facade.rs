//! 门面用到的请求级操作：[`super::SandboxManager`] 对门面契约（`shared_types::sandbox`）的实现。
//! 生命周期的内部机制（CAS 重试、回收、恢复、Pod 删除）留在父模块。

use super::{
    KillReason, SandboxManager, ensure_tenant, k8s_error, random_id, random_token, store_error,
};
use docker_manager::runtime::k8s_sandbox::{SandboxPodParams, SandboxRuntime};
use shared_types::sandbox::{
    CreateSandboxParams, DataPlaneGrant, DataPlaneSelector, E2bDetail, ENVD_PORT, SandboxApiError,
    SandboxControl, SandboxDataPlane, SandboxE2b, SandboxInstanceRecord, SandboxInstanceState,
    SandboxPrincipal, SandboxStoreError, SandboxTemplateSummary, SandboxView, SandboxVolumeView,
    SandboxVolumes, sha256_hex,
};

#[async_trait::async_trait]
impl SandboxControl for SandboxManager {
    async fn list_templates(&self) -> Result<Vec<SandboxTemplateSummary>, SandboxApiError> {
        self.store.list_templates().await.map_err(store_error)
    }

    async fn authenticate(&self, provided_key: &str) -> Result<SandboxPrincipal, SandboxApiError> {
        let record = self
            .store
            .find_api_key_by_hash(&sha256_hex(provided_key))
            .await
            .map_err(store_error)?
            .ok_or(SandboxApiError::Unauthorized)?;
        if record.revoked_at_us.is_some() {
            return Err(SandboxApiError::Unauthorized);
        }
        if record
            .expires_at_us
            .is_some_and(|expires| expires <= chrono::Utc::now().timestamp_micros())
        {
            return Err(SandboxApiError::Unauthorized);
        }
        Ok(SandboxPrincipal::new(record.tenant_id, record.key_id))
    }

    /// 幂等 kill：终态重复调用返回成功。CAS 重试防竞争（续期/回收/并发 kill）。
    /// 撤销 token（状态置 Terminating + expires=0）→ 删 Pod → Deleted。
    async fn kill(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
    ) -> Result<(), SandboxApiError> {
        let record = self
            .store
            .get_instance(sandbox_id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| SandboxApiError::NotFound(sandbox_id.to_string()))?;
        ensure_tenant(&record, principal)?;
        if record.desired_state.terminal() {
            return Ok(());
        }
        self.kill_by_record(&record, KillReason::Explicit).await
    }
}

impl SandboxManager {
    /// get / connect 的响应载荷。密文解不开时令牌留空，不因此让查询失败。
    fn detail(&self, record: &SandboxInstanceRecord) -> E2bDetail {
        E2bDetail {
            sandbox: SandboxView::from_record(record),
            envd_access_token: self.decrypt_token(record).unwrap_or_else(|_| String::new()),
        }
    }
}

#[async_trait::async_trait]
impl SandboxE2b for SandboxManager {
    /// create 全流程：意图 → Pod → Ready → envd /init → Ready 发布。
    async fn create(
        &self,
        principal: &SandboxPrincipal,
        params: &CreateSandboxParams,
    ) -> Result<E2bDetail, SandboxApiError> {
        // 幂等：同 Idempotency-Key 的非终态实例直接返回（网络重试去重）。
        // 仅租户内匹配 + 仅 Ready 视为可复用成功；进行中/清理中返回 409 让
        // 客户端重试（官方幂等语义：创建未完成不得当成功发布）。
        if let Some(idem_key) = &params.idempotency_key
            && let Some(existing) = self
                .store
                .find_by_idempotency_key(principal.tenant_id(), idem_key)
                .await
                .map_err(store_error)?
        {
            return match existing.desired_state {
                SandboxInstanceState::Ready => {
                    tracing::info!(sandbox_id = %existing.sandbox_id, "e2b create 幂等命中，返回已有实例");
                    let token = self.decrypt_token(&existing)?;
                    Ok(E2bDetail {
                        sandbox: SandboxView::from_record(&existing),
                        envd_access_token: token,
                    })
                }
                state => {
                    tracing::info!(?state, "e2b create idempotency conflict");
                    Err(SandboxApiError::ConflictCode(
                        shared_types::error_codes::ERR_E2B_IDEMPOTENCY_IN_PROGRESS,
                    ))
                }
            };
        }

        // 温池认领：找 WarmReady 实例 → 原子认领 → /init → Ready（跳过 Pod 创建）。
        // 卷挂载只能冷启动——温池 Pod 创建时没有任何 PVC。
        if self.warm_pool_enabled
            && params.volume_mounts.is_empty()
            && let Some(outcome) = self.try_claim_warm(principal, params).await?
        {
            return Ok(outcome);
        }

        let spec = self
            .store
            .get_template_spec(&params.template_id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| {
                tracing::info!(template = %params.template_id, "e2b template unavailable");
                SandboxApiError::InvalidCode(
                    shared_types::error_codes::ERR_E2B_TEMPLATE_UNAVAILABLE,
                )
            })?;
        let ttl_seconds = params.timeout_seconds.unwrap_or(self.default_ttl_seconds);
        if ttl_seconds <= 0 {
            return Err(SandboxApiError::InvalidCode(
                shared_types::error_codes::ERR_E2B_TIMEOUT_INVALID,
            ));
        }
        let ttl_cap = self.max_ttl_seconds.min(spec.ttl_max_seconds);
        if ttl_seconds > ttl_cap {
            tracing::info!(ttl_seconds, ttl_cap, "e2b timeout exceeds cap");
            return Err(SandboxApiError::InvalidCode(
                shared_types::error_codes::ERR_E2B_TIMEOUT_EXCEEDS_CAP,
            ));
        }

        let sandbox_id = random_id(12);
        let pod_name = format!("e2b-{sandbox_id}");
        let token = random_token();
        let token_hash = sha256_hex(&token);
        let encrypted_token = self.cipher.encrypt(&token)?;

        let now = chrono::Utc::now().timestamp_micros();
        // hard_deadline：不可续期硬顶 = 创建时刻 + 模板最大存活 + 创建等待余量。
        let hard_deadline_us = now
            + (spec.ttl_max_seconds + self.create_ready_timeout.as_secs() as i64 + 120) * 1_000_000;

        let record = SandboxInstanceRecord {
            sandbox_id: sandbox_id.clone(),
            tenant_id: principal.tenant_id().to_string(),
            key_id: principal.key_id().to_string(),
            template_id: spec.template_id.clone(),
            template_revision: spec.revision,
            image: spec.image.clone(),
            image_digest: spec.image_digest.clone(),
            envd_version: spec.envd_version.clone(),
            runtime_class: spec.runtime_class.clone(),
            cpu_millicores: spec.cpu_millicores,
            memory_mib: spec.memory_mib,
            desired_state: SandboxInstanceState::Provisioning,
            observed_state: None,
            instance_revision: 1,
            namespace: self.k8s.namespace().to_string(),
            pod_name,
            pod_uid: None,
            token_hash,
            encrypted_token: Some(encrypted_token),
            token_generation: 1,
            env: params.env.clone(),
            metadata: params.metadata.clone(),
            idempotency_key: params.idempotency_key.clone(),
            failure_reason: None,
            created_at_us: now,
            updated_at_us: now,
            ready_at_us: None,
            expires_at_us: None,
            hard_deadline_us: Some(hard_deadline_us),
            deleted_at_us: None,
        };
        // Volume 挂载校验前置（纯读操作，insert 之前——卷名错误不泄漏 Provisioning 行）
        let mut resolved_volume_mounts = Vec::new();
        for mount in &params.volume_mounts {
            if !mount.mount_path.starts_with('/') {
                return Err(SandboxApiError::Invalid(format!(
                    "mountPath \"{}\" must start with /",
                    mount.mount_path
                )));
            }
            if mount.mount_path.contains("..") {
                return Err(SandboxApiError::Invalid(
                    "mountPath must not contain path traversal".into(),
                ));
            }
            const SENSITIVE: &[&str] = &["/proc", "/sys", "/dev", "/etc", "/var/run", "/run"];
            if SENSITIVE
                .iter()
                .any(|p| mount.mount_path == *p || mount.mount_path.starts_with(&format!("{}/", p)))
            {
                return Err(SandboxApiError::Invalid(format!(
                    "mountPath \"{}\" must not mount a system path",
                    mount.mount_path
                )));
            }
            let volume = self
                .store
                .find_volume_by_name(principal.tenant_id(), &mount.volume_name)
                .await
                .map_err(store_error)?
                .ok_or_else(|| {
                    SandboxApiError::Invalid(format!(
                        "volume \"{}\" does not exist",
                        mount.volume_name
                    ))
                })?;
            resolved_volume_mounts.push((volume.pvc_name.clone(), mount.mount_path.clone()));
        }

        // 并发同 Idempotency-Key 插入命中条件唯一索引（Conflict）→ 读回已有实例：
        // 仅租户内且 Ready 才按成功返回（跨租户同键/进行中一律 409，绝不解密
        // 他人实例）；与前置 find_by_idempotency_key 构成双保险。
        let record = match self.store.insert_instance(&record).await {
            Ok(inserted) => inserted,
            Err(SandboxStoreError::Conflict(reason)) => {
                if let Some(idem_key) = &params.idempotency_key
                    && let Some(existing) = self
                        .store
                        .find_by_idempotency_key(principal.tenant_id(), idem_key)
                        .await
                        .map_err(store_error)?
                {
                    if existing.desired_state == SandboxInstanceState::Ready {
                        tracing::info!(
                            sandbox_id = %existing.sandbox_id,
                            "e2b create 幂等冲突收敛，返回已有实例"
                        );
                        let token = self.decrypt_token(&existing)?;
                        return Ok(E2bDetail {
                            sandbox: SandboxView::from_record(&existing),
                            envd_access_token: token,
                        });
                    }
                    return Err(SandboxApiError::Conflict(format!(
                        "a sandbox with the same idempotency key is in state {:?}; retry later",
                        existing.desired_state
                    )));
                }
                return Err(SandboxApiError::Conflict(reason));
            }
            Err(error) => return Err(store_error(error)),
        };

        // 外部副作用：Pod 创建 + 等待 Ready。
        let pod_params = SandboxPodParams {
            name: record.pod_name.clone(),
            image: record.image.clone(),
            runtime_class: record.runtime_class.clone(),
            cpu_millicores: record.cpu_millicores,
            memory_mib: record.memory_mib,
            runtime: SandboxRuntime::EnvD { port: ENVD_PORT },
            max_lifetime_seconds: spec.ttl_max_seconds
                + self.create_ready_timeout.as_secs() as i64
                + 120,
            env: Vec::new(),
            volume_mounts: resolved_volume_mounts,
            priority_class_name: None,
        };
        if let Err(error) = self.k8s.create_pod(&pod_params).await {
            return self
                .fail_create(&record, &format!("create pod: {error}"))
                .await;
        }
        let status = match self
            .k8s
            .wait_ready(&record.pod_name, self.create_ready_timeout)
            .await
        {
            Ok(status) => status,
            Err(error) => {
                return self
                    .fail_create(&record, &format!("wait ready: {error}"))
                    .await;
            }
        };
        let revision = record.instance_revision;
        let record = self
            .store
            .transition_state(
                &record.sandbox_id,
                revision,
                SandboxInstanceState::Initializing,
                None,
                Some(&status.phase),
            )
            .await
            .map_err(store_error)?;

        // envd /init（同 token + 新 timestamp 重试；4xx 不重试直接失败）。
        let mut env_map = spec.default_env.clone();
        for (key, value) in &params.env {
            env_map.push((key.clone(), value.clone()));
        }
        let pod_ip = status.pod_ip.clone().unwrap_or_default();
        match self.envd_init(&pod_ip, &token, &spec, &env_map).await {
            Ok(()) => {}
            Err(error) => {
                return self
                    .fail_create(&record, &format!("envd init: {error}"))
                    .await;
            }
        }

        let ready_at = chrono::Utc::now().timestamp_micros();
        let record = self
            .store
            .mark_ready(
                &record.sandbox_id,
                record.instance_revision,
                status.pod_uid.as_deref(),
                ready_at,
                ready_at + ttl_seconds * 1_000_000,
            )
            .await
            .map_err(store_error)?;
        tracing::info!(
            sandbox_id = %record.sandbox_id,
            template = %record.template_id,
            "e2b sandbox ready"
        );
        Ok(E2bDetail {
            sandbox: SandboxView::from_record(&record),
            envd_access_token: token,
        })
    }

    async fn get(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
    ) -> Result<E2bDetail, SandboxApiError> {
        let record = self.record_of(principal, sandbox_id).await?;
        Ok(self.detail(&record))
    }

    async fn connect(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
    ) -> Result<E2bDetail, SandboxApiError> {
        let record = self.record_of(principal, sandbox_id).await?;
        if record.desired_state != SandboxInstanceState::Ready {
            return Err(SandboxApiError::InvalidCode(
                shared_types::error_codes::ERR_E2B_NOT_READY,
            ));
        }
        Ok(self.detail(&record))
    }

    /// 现状保持：不读 query，固定取前 100 条非终态实例。
    async fn list(
        &self,
        principal: &SandboxPrincipal,
    ) -> Result<Vec<SandboxView>, SandboxApiError> {
        let records = self
            .store
            .list_instances(principal.tenant_id(), None, 100)
            .await
            .map_err(store_error)?;
        Ok(records
            .iter()
            .filter(|record| !record.desired_state.terminal())
            .map(SandboxView::from_record)
            .collect())
    }

    async fn set_timeout(
        &self,
        principal: &SandboxPrincipal,
        sandbox_id: &str,
        timeout_seconds: i64,
    ) -> Result<(), SandboxApiError> {
        let record = self.record_of(principal, sandbox_id).await?;
        if record.desired_state != SandboxInstanceState::Ready {
            return Err(SandboxApiError::InvalidCode(
                shared_types::error_codes::ERR_E2B_RENEW_REQUIRES_READY,
            ));
        }
        if timeout_seconds <= 0 {
            return Err(SandboxApiError::InvalidCode(
                shared_types::error_codes::ERR_E2B_TIMEOUT_INVALID,
            ));
        }
        let spec_cap = self.max_ttl_seconds.min(
            self.store
                .get_template_spec(&record.template_id)
                .await
                .map_err(store_error)?
                .map(|spec| spec.ttl_max_seconds)
                .unwrap_or(self.max_ttl_seconds),
        );
        if timeout_seconds > spec_cap {
            // 数值细节只进日志；响应按错误码 + Accept-Language 翻译（en 默认）。
            tracing::info!(
                sandbox_id,
                timeout_seconds,
                spec_cap,
                "e2b set_timeout: timeout exceeds the template cap"
            );
            return Err(SandboxApiError::InvalidCode(
                shared_types::error_codes::ERR_E2B_TIMEOUT_EXCEEDS_CAP,
            ));
        }
        // CAS 重试：续期与回收/kill 可能并发
        let mut record = record;
        for attempt in 0..5 {
            let now = chrono::Utc::now().timestamp_micros();
            let new_expires = now + timeout_seconds * 1_000_000;
            if let Some(hard) = record.hard_deadline_us
                && new_expires > hard
            {
                tracing::info!(
                    sandbox_id,
                    timeout_seconds,
                    hard_deadline_us = hard,
                    "e2b set_timeout: renewal crosses the sandbox hard deadline"
                );
                return Err(SandboxApiError::InvalidCode(
                    shared_types::error_codes::ERR_E2B_RENEW_EXCEEDS_HARD_DEADLINE,
                ));
            }
            match self
                .store
                .set_expires(sandbox_id, record.instance_revision, new_expires)
                .await
            {
                Ok(_) => return Ok(()),
                Err(SandboxStoreError::Conflict(_)) if attempt < 4 => {
                    tracing::debug!(sandbox_id, attempt, "set_timeout CAS 冲突，重读重试");
                    record = self
                        .store
                        .get_instance(sandbox_id)
                        .await
                        .map_err(store_error)?
                        .ok_or_else(|| SandboxApiError::NotFound(sandbox_id.to_string()))?;
                    if record.desired_state != SandboxInstanceState::Ready {
                        return Err(SandboxApiError::InvalidCode(
                            shared_types::error_codes::ERR_E2B_NOT_READY,
                        ));
                    }
                    continue;
                }
                Err(error) => return Err(store_error(error)),
            }
        }
        tracing::warn!(
            sandbox_id,
            attempts = 5,
            "e2b set_timeout: gave up after repeated CAS conflicts"
        );
        Err(SandboxApiError::ConflictCode(
            shared_types::error_codes::ERR_E2B_RENEW_CONFLICT,
        ))
    }
}

#[async_trait::async_trait]
impl SandboxVolumes for SandboxManager {
    async fn create(
        &self,
        principal: &SandboxPrincipal,
        name: &str,
        size_gib: i32,
    ) -> Result<SandboxVolumeView, SandboxApiError> {
        if name.is_empty() || name.len() > 64 {
            return Err(SandboxApiError::InvalidCode(
                shared_types::error_codes::ERR_E2B_VOLUME_NAME_INVALID,
            ));
        }
        if size_gib <= 0 || size_gib > self.volume_max_size_gib {
            // 数值细节只进日志；响应按错误码 + Accept-Language 翻译（en 默认）。
            tracing::info!(
                name,
                size_gib,
                volume_max_size_gib = self.volume_max_size_gib,
                "e2b create_volume: size exceeds the allowed range"
            );
            return Err(SandboxApiError::InvalidCode(
                shared_types::error_codes::ERR_E2B_VOLUME_SIZE_INVALID,
            ));
        }
        // 同名检查
        if self
            .store
            .find_volume_by_name(principal.tenant_id(), name)
            .await
            .map_err(store_error)?
            .is_some()
        {
            return Err(SandboxApiError::Conflict(format!(
                "volume \"{name}\" already exists"
            )));
        }
        // 先落行（(tenant,name) 唯一索引承担并发仲裁），再建 PVC——
        // 回收器只删"无行或已软删"的 PVC，这个顺序保证新卷不会被对账误删。
        let volume_id = random_id(12);
        let pvc_name = format!("e2b-vol-{volume_id}");
        let now = chrono::Utc::now().timestamp_micros();
        let record = shared_types::sandbox::SandboxVolumeRecord {
            volume_id: volume_id.clone(),
            tenant_id: principal.tenant_id().to_string(),
            key_id: principal.key_id().to_string(),
            name: name.to_string(),
            pvc_name: pvc_name.clone(),
            storage_class: self.volume_storage_class.clone(),
            size_gib,
            created_at_us: now,
            updated_at_us: now,
            deleted_at_us: None,
        };
        let record = self
            .store
            .insert_volume(&record)
            .await
            .map_err(store_error)?;
        if let Err(error) = self
            .k8s
            .create_pvc(&pvc_name, &self.volume_storage_class, size_gib)
            .await
        {
            // 建卷失败回滚：软删行 + 清理可能半建的 PVC。
            let _unused = self.store.mark_volume_deleted(&volume_id).await;
            let _unused = self.k8s.delete_pvc(&pvc_name).await;
            return Err(k8s_error(error));
        }
        Ok(SandboxVolumeView::from_record(&record))
    }

    async fn list(
        &self,
        principal: &SandboxPrincipal,
    ) -> Result<Vec<SandboxVolumeView>, SandboxApiError> {
        let records = self
            .store
            .list_volumes(principal.tenant_id())
            .await
            .map_err(store_error)?;
        Ok(records.iter().map(SandboxVolumeView::from_record).collect())
    }

    async fn delete(
        &self,
        principal: &SandboxPrincipal,
        volume_id: &str,
    ) -> Result<(), SandboxApiError> {
        let record = self
            .store
            .get_volume(volume_id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| SandboxApiError::NotFound(volume_id.to_string()))?;
        if record.tenant_id != principal.tenant_id() {
            return Err(SandboxApiError::NotFound(volume_id.to_string()));
        }
        if record.deleted_at_us.is_some() {
            return Ok(()); // 幂等
        }
        // 先软删（防新沙箱挂载），再删 PVC。
        self.store
            .mark_volume_deleted(volume_id)
            .await
            .map_err(store_error)?;
        let _unused = self.k8s.delete_pvc(&record.pvc_name).await; // PVC 删除失败不阻塞（回收器兜底）
        tracing::info!(volume_id = %record.volume_id, "e2b volume deleted");
        Ok(())
    }
}

#[async_trait::async_trait]
impl SandboxDataPlane for SandboxManager {
    /// E2B 的凭据是 envd 访问令牌本身；端口白名单在门面，授权这一步不看端口。
    async fn authorize(
        &self,
        selector: DataPlaneSelector<'_>,
        credential: &str,
    ) -> Result<DataPlaneGrant, SandboxApiError> {
        let record = self
            .authorize_record(selector.sandbox_id, credential)
            .await?;
        Ok(DataPlaneGrant::new(record.pod_name))
    }

    async fn target_address(&self, grant: &DataPlaneGrant) -> Result<String, SandboxApiError> {
        self.pod_ip(grant.pod_name()).await
    }
}
