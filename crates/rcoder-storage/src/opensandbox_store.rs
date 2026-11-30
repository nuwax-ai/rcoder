//! OpenSandbox 兼容沙箱的 PG 存储（Component::Opensandbox）。
//!
//! 这些表在独立的数据库里（自己的 ledger），与 E2B 的 schema 互不可见。
//! 读走 Toasty 模型（filter_by_*），CAS 更新走裸语句；变更严格在事务提交之后才返回。

use crate::db::{
    models::{
        OpensandboxApiKey, OpensandboxInstance, OpensandboxTemplate, OpensandboxTemplateRevision,
    },
    owner::DatabaseOwner,
    schema::Component,
};
use futures::future::BoxFuture;
use shared_types::sandbox::{
    ClaimWarm, OpensandboxApiKeyRecord, OpensandboxInstanceRecord, OpensandboxInstanceState,
    OpensandboxStore, OpensandboxTemplateSpec, SandboxStoreError,
};
use toasty::Executor;
use toasty_core::schema::db::Type;

pub struct PgOpensandboxStore {
    owner: DatabaseOwner,
}

fn unavailable<E: std::fmt::Display>(error: E) -> SandboxStoreError {
    SandboxStoreError::Unavailable(error.to_string())
}

fn now_us() -> i64 {
    chrono::Utc::now().timestamp_micros()
}

fn conflict(sandbox_id: &str, expected_revision: i64) -> SandboxStoreError {
    SandboxStoreError::Conflict(format!(
        "opensandbox instance {sandbox_id} CAS failed at revision {expected_revision}"
    ))
}

impl PgOpensandboxStore {
    /// 打开（并在首次运行时初始化）OpenSandbox 的独立数据库。
    pub async fn connect(
        config: &crate::config::PostgresConfig,
    ) -> Result<Self, SandboxStoreError> {
        Ok(Self {
            owner: crate::db::postgres::open(config, vec![Component::Opensandbox])
                .await
                .map_err(unavailable)?,
        })
    }

    pub async fn close(&self) -> Result<(), SandboxStoreError> {
        self.owner.shutdown().await.map_err(unavailable)
    }

    async fn run<T, F>(&self, body: F) -> Result<T, SandboxStoreError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut dyn Executor) -> BoxFuture<'a, Result<T, SandboxStoreError>>
            + Send
            + 'static,
    {
        self.owner
            .execute(move |mut db| async move {
                let mut tx = match db.transaction().await {
                    Ok(tx) => tx,
                    Err(error) => {
                        return Ok(Err(SandboxStoreError::Unavailable(error.to_string())));
                    }
                };
                match body(&mut tx).await {
                    Ok(value) => match tx.commit().await {
                        Ok(()) => Ok(Ok(value)),
                        Err(error) => Ok(Err(SandboxStoreError::Unavailable(error.to_string()))),
                    },
                    Err(error) => {
                        if let Err(rollback) = tx.rollback().await {
                            return Ok(Err(SandboxStoreError::Unavailable(format!(
                                "opensandbox transaction failed ({error}); rollback failed ({rollback}); outcome requires verification"
                            ))));
                        }
                        Ok(Err(error))
                    }
                }
            })
            .await
            .map_err(unavailable)?
    }
}

// ---------- 记录映射（模型 ↔ shared_types） ----------

fn parse_env_json(json: &Option<String>) -> Result<Vec<(String, String)>, SandboxStoreError> {
    match json {
        None => Ok(Vec::new()),
        Some(raw) => serde_json::from_str::<Vec<(String, String)>>(raw)
            .map_err(|error| SandboxStoreError::Corrupt(format!("env json: {error}"))),
    }
}

fn parse_metadata_json(
    json: &Option<String>,
) -> Result<std::collections::BTreeMap<String, String>, SandboxStoreError> {
    match json {
        None => Ok(Default::default()),
        Some(raw) => serde_json::from_str(raw)
            .map_err(|error| SandboxStoreError::Corrupt(format!("metadata json: {error}"))),
    }
}

fn template_spec(row: OpensandboxTemplateRevision) -> OpensandboxTemplateSpec {
    OpensandboxTemplateSpec {
        template_id: row.template_id,
        revision: row.revision,
        image: row.image,
        image_digest: row.image_digest,
        execd_port: row.execd_port,
        runtime_class: row.runtime_class,
        default_cpu_millicores: row.default_cpu_millicores,
        default_memory_mib: row.default_memory_mib,
        max_cpu_millicores: row.max_cpu_millicores,
        max_memory_mib: row.max_memory_mib,
        ttl_max_seconds: row.ttl_max_seconds,
    }
}

fn api_key_record(row: OpensandboxApiKey) -> OpensandboxApiKeyRecord {
    OpensandboxApiKeyRecord {
        key_id: row.key_id,
        tenant_id: row.tenant_id,
        public_prefix: row.public_prefix,
        key_hash: row.key_hash,
        created_at_us: row.created_at_us,
    }
}

fn instance_record(
    row: OpensandboxInstance,
) -> Result<OpensandboxInstanceRecord, SandboxStoreError> {
    let desired_state = OpensandboxInstanceState::parse(&row.desired_state)
        .ok_or_else(|| SandboxStoreError::Corrupt(format!("state {}", row.desired_state)))?;
    Ok(OpensandboxInstanceRecord {
        sandbox_id: row.sandbox_id,
        tenant_id: row.tenant_id,
        key_id: row.key_id,
        template_id: row.template_id,
        template_revision: row.template_revision,
        image: row.image,
        image_digest: row.image_digest,
        runtime_class: row.runtime_class,
        cpu_millicores: row.cpu_millicores,
        memory_mib: row.memory_mib,
        execd_port: row.execd_port,
        desired_state,
        instance_revision: row.instance_revision,
        namespace: row.namespace,
        pod_name: row.pod_name,
        pod_uid: row.pod_uid,
        execd_token_hash: row.execd_token_hash,
        encrypted_execd_token: row.encrypted_execd_token,
        revoke_generation: row.revoke_generation,
        env: parse_env_json(&row.env_json)?,
        metadata: parse_metadata_json(&row.metadata_json)?,
        failure_reason: row.failure_reason,
        created_at_us: row.created_at_us,
        updated_at_us: row.updated_at_us,
        ready_at_us: row.ready_at_us,
        expires_at_us: row.expires_at_us,
        hard_deadline_us: row.hard_deadline_us,
        create_deadline_us: row.create_deadline_us,
        terminated_at_us: row.terminated_at_us,
    })
}

async fn read_back(
    tx: &mut dyn Executor,
    sandbox_id: &str,
) -> Result<OpensandboxInstanceRecord, SandboxStoreError> {
    let row = OpensandboxInstance::filter_by_sandbox_id(sandbox_id)
        .first()
        .exec(tx)
        .await
        .map_err(unavailable)?
        .ok_or_else(|| {
            SandboxStoreError::Unavailable(
                "opensandbox instance row vanished in transaction".into(),
            )
        })?;
    instance_record(row)
}

async fn current_revision_spec(
    tx: &mut dyn Executor,
    template_id: &str,
) -> Result<Option<OpensandboxTemplateSpec>, SandboxStoreError> {
    let Some(head) = OpensandboxTemplate::filter_by_template_id(template_id)
        .first()
        .exec(tx)
        .await
        .map_err(unavailable)?
    else {
        return Ok(None);
    };
    if !head.enabled {
        return Ok(None);
    }
    let revisions = OpensandboxTemplateRevision::filter_by_template_id(template_id)
        .exec(tx)
        .await
        .map_err(unavailable)?;
    let row = revisions
        .into_iter()
        .find(|row| row.revision == head.current_revision)
        .ok_or_else(|| {
            SandboxStoreError::Corrupt(format!(
                "template {template_id} missing revision {}",
                head.current_revision
            ))
        })?;
    Ok(Some(template_spec(row)))
}

/// 落一条修订行并核对它。修订行不可变：同号已存在时内容必须一致（幂等重放）；
/// 不一致说明配置改了却没升修订号——报冲突，而不是沿用旧行把改动静默吞掉
/// （换镜像忘升修订号时，沙箱会一直用旧镜像，且没有任何报错）。
async fn seed_template_revision(
    tx: &mut dyn Executor,
    spec: &OpensandboxTemplateSpec,
) -> Result<(), SandboxStoreError> {
    toasty::sql::statement(
        "INSERT INTO opensandbox_template_revisions(template_id,revision,image,image_digest,execd_port,runtime_class,default_cpu_millicores,default_memory_mib,max_cpu_millicores,max_memory_mib,ttl_max_seconds,created_at_us) \
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12) ON CONFLICT(template_id,revision) DO NOTHING",
    )
    .bind(&spec.template_id)
    .bind(spec.revision)
    .bind(&spec.image)
    .bind_typed(spec.image_digest.as_deref(), Type::Text)
    .bind(spec.execd_port)
    .bind_typed(spec.runtime_class.as_deref(), Type::Text)
    .bind(spec.default_cpu_millicores)
    .bind(spec.default_memory_mib)
    .bind(spec.max_cpu_millicores)
    .bind(spec.max_memory_mib)
    .bind(spec.ttl_max_seconds)
    .bind(now_us())
    .exec(tx)
    .await
    .map_err(unavailable)?;
    let stored = OpensandboxTemplateRevision::filter_by_template_id(&spec.template_id)
        .exec(tx)
        .await
        .map_err(unavailable)?
        .into_iter()
        .find(|row| row.revision == spec.revision)
        .ok_or_else(|| {
            SandboxStoreError::Corrupt(format!(
                "template {:?} revision {} is missing right after its seed insert",
                spec.template_id, spec.revision
            ))
        })?;
    if let Some(drift) = spec.drift_from(&template_spec(stored)) {
        return Err(SandboxStoreError::Conflict(drift));
    }
    Ok(())
}

#[async_trait::async_trait]
impl OpensandboxStore for PgOpensandboxStore {
    /// 冲突时只跟随配置更新凭据本身（`key_hash` 与其派生的 `public_prefix`）：
    /// 运维换掉同一个 `key_id` 的 secret 后，新 secret 必须生效、旧 secret 立即失效。
    async fn seed_api_key(
        &self,
        record: &OpensandboxApiKeyRecord,
    ) -> Result<(), SandboxStoreError> {
        let record = record.clone();
        self.run(move |tx| {
            Box::pin(async move {
                toasty::sql::statement(
                    "INSERT INTO opensandbox_api_keys(key_id,tenant_id,public_prefix,key_hash,created_at_us) \
                     VALUES($1,$2,$3,$4,$5) \
                     ON CONFLICT(key_id) DO UPDATE SET \
                     key_hash=EXCLUDED.key_hash, public_prefix=EXCLUDED.public_prefix",
                )
                .bind(&record.key_id)
                .bind(&record.tenant_id)
                .bind(&record.public_prefix)
                .bind(&record.key_hash)
                .bind(now_us())
                .exec(tx)
                .await
                .map_err(unavailable)?;
                Ok(())
            })
        })
        .await
    }

    async fn seed_template(
        &self,
        spec: &OpensandboxTemplateSpec,
        enabled: bool,
    ) -> Result<(), SandboxStoreError> {
        let spec = spec.clone();
        self.run(move |tx| {
            Box::pin(async move {
                seed_template_revision(tx, &spec).await?;
                let now = now_us();
                // 头行：配置是唯一事实源。
                toasty::sql::statement(
                    "INSERT INTO opensandbox_templates(template_id,current_revision,enabled,created_at_us,updated_at_us) \
                     VALUES($1,$2,$3,$4,$4) ON CONFLICT(template_id) DO UPDATE SET \
                     current_revision=EXCLUDED.current_revision,enabled=EXCLUDED.enabled,updated_at_us=EXCLUDED.updated_at_us",
                )
                .bind(&spec.template_id)
                .bind(spec.revision)
                .bind(enabled)
                .bind(now)
                .exec(tx)
                .await
                .map_err(unavailable)?;
                Ok(())
            })
        })
        .await
    }

    async fn find_api_key_by_hash(
        &self,
        key_hash: &str,
    ) -> Result<Option<OpensandboxApiKeyRecord>, SandboxStoreError> {
        let key_hash = key_hash.to_string();
        self.run(move |tx| {
            Box::pin(async move {
                let row = OpensandboxApiKey::filter_by_key_hash(&key_hash)
                    .first()
                    .exec(tx)
                    .await
                    .map_err(unavailable)?;
                Ok(row.map(api_key_record))
            })
        })
        .await
    }

    async fn get_template(
        &self,
        template_id: &str,
    ) -> Result<Option<OpensandboxTemplateSpec>, SandboxStoreError> {
        let template_id = template_id.to_string();
        self.run(move |tx| Box::pin(async move { current_revision_spec(tx, &template_id).await }))
            .await
    }

    async fn list_templates(&self) -> Result<Vec<OpensandboxTemplateSpec>, SandboxStoreError> {
        self.run(move |tx| {
            Box::pin(async move {
                let heads = OpensandboxTemplate::all()
                    .exec(tx)
                    .await
                    .map_err(unavailable)?;
                let mut specs = Vec::new();
                for head in heads {
                    if !head.enabled {
                        continue;
                    }
                    let row = OpensandboxTemplateRevision::filter_by_template_id(&head.template_id)
                        .exec(tx)
                        .await
                        .map_err(unavailable)?
                        .into_iter()
                        .find(|row| row.revision == head.current_revision)
                        .ok_or_else(|| {
                            SandboxStoreError::Corrupt(format!(
                                "template {} missing revision {}",
                                head.template_id, head.current_revision
                            ))
                        })?;
                    specs.push(template_spec(row));
                }
                Ok(specs)
            })
        })
        .await
    }

    async fn insert_instance(
        &self,
        record: &OpensandboxInstanceRecord,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError> {
        let record = record.clone();
        self.run(move |tx| {
            Box::pin(async move {
                let env_json = serde_json::to_string(&record.env).map_err(|error| {
                    SandboxStoreError::Corrupt(format!("env json: {error}"))
                })?;
                let metadata_json = serde_json::to_string(&record.metadata).map_err(|error| {
                    SandboxStoreError::Corrupt(format!("metadata json: {error}"))
                })?;
                toasty::sql::statement(
                    "INSERT INTO opensandbox_instances(sandbox_id,tenant_id,key_id,template_id,template_revision,image,image_digest,runtime_class,cpu_millicores,memory_mib,execd_port,desired_state,instance_revision,namespace,pod_name,pod_uid,execd_token_hash,encrypted_execd_token,revoke_generation,env_json,metadata_json,failure_reason,created_at_us,updated_at_us,ready_at_us,expires_at_us,hard_deadline_us,create_deadline_us,terminated_at_us) \
                     VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,'pending',1,$12,$13,NULL,$14,$15,1,$16,$17,NULL,$18,$18,NULL,NULL,$19,$20,NULL) \
                     ON CONFLICT(sandbox_id) DO NOTHING",
                )
                .bind(&record.sandbox_id)
                .bind(&record.tenant_id)
                .bind_typed(record.key_id.as_deref(), Type::Text)
                .bind(&record.template_id)
                .bind(record.template_revision)
                .bind(&record.image)
                .bind_typed(record.image_digest.as_deref(), Type::Text)
                .bind_typed(record.runtime_class.as_deref(), Type::Text)
                .bind(record.cpu_millicores)
                .bind(record.memory_mib)
                .bind(record.execd_port)
                .bind(&record.namespace)
                .bind(&record.pod_name)
                .bind(&record.execd_token_hash)
                .bind_typed(record.encrypted_execd_token.as_deref(), Type::Text)
                .bind(&env_json)
                .bind(&metadata_json)
                .bind(record.created_at_us)
                .bind_typed(record.hard_deadline_us, Type::Integer(8))
                .bind(record.create_deadline_us)
                .exec(tx)
                .await
                .map_err(unavailable)?;
                read_back(tx, &record.sandbox_id).await
            })
        })
        .await
    }

    async fn get_instance(
        &self,
        sandbox_id: &str,
    ) -> Result<Option<OpensandboxInstanceRecord>, SandboxStoreError> {
        let sandbox_id = sandbox_id.to_string();
        self.run(move |tx| {
            Box::pin(async move {
                let row = OpensandboxInstance::filter_by_sandbox_id(&sandbox_id)
                    .first()
                    .exec(tx)
                    .await
                    .map_err(unavailable)?;
                row.map(instance_record).transpose()
            })
        })
        .await
    }

    async fn mark_running(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        pod_uid: Option<&str>,
        ready_at_us: i64,
        expires_at_us: i64,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError> {
        let sandbox_id = sandbox_id.to_string();
        let pod_uid = pod_uid.map(str::to_string);
        self.run(move |tx| {
            let sandbox_id = sandbox_id.clone();
            let pod_uid = pod_uid.clone();
            Box::pin(async move {
                let count = toasty::sql::statement(
                    "UPDATE opensandbox_instances SET desired_state='running',pod_uid=$1,ready_at_us=$2,expires_at_us=$3,instance_revision=instance_revision+1,updated_at_us=$2 WHERE sandbox_id=$4 AND instance_revision=$5 AND desired_state='pending'",
                )
                .bind_typed(pod_uid.as_deref(), Type::Text)
                .bind(ready_at_us)
                .bind(expires_at_us)
                .bind(&sandbox_id)
                .bind(expected_revision)
                .exec(tx)
                .await
                .map_err(unavailable)?;
                if count != 1 {
                    return Err(conflict(&sandbox_id, expected_revision));
                }
                read_back(tx, &sandbox_id).await
            })
        })
        .await
    }

    async fn mark_warm_ready(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        pod_uid: Option<&str>,
        idle_expires_at_us: i64,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError> {
        let sandbox_id = sandbox_id.to_string();
        let pod_uid = pod_uid.map(str::to_string);
        self.run(move |tx| {
            let sandbox_id = sandbox_id.clone();
            let pod_uid = pod_uid.clone();
            Box::pin(async move {
                let count = toasty::sql::statement(
                    "UPDATE opensandbox_instances SET desired_state='warm_ready',pod_uid=$1,expires_at_us=$2,instance_revision=instance_revision+1,updated_at_us=$2 WHERE sandbox_id=$3 AND instance_revision=$4 AND desired_state='pending'",
                )
                .bind_typed(pod_uid.as_deref(), Type::Text)
                .bind(idle_expires_at_us)
                .bind(&sandbox_id)
                .bind(expected_revision)
                .exec(tx)
                .await
                .map_err(unavailable)?;
                if count != 1 {
                    return Err(conflict(&sandbox_id, expected_revision));
                }
                read_back(tx, &sandbox_id).await
            })
        })
        .await
    }

    async fn claim_warm(
        &self,
        claim: &ClaimWarm,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError> {
        let claim = claim.clone();
        let env_json = serde_json::to_string(&claim.env)
            .map_err(|error| SandboxStoreError::Corrupt(format!("env json: {error}")))?;
        let metadata_json = serde_json::to_string(&claim.metadata)
            .map_err(|error| SandboxStoreError::Corrupt(format!("metadata json: {error}")))?;
        self.run(move |tx| {
            let claim = claim.clone();
            Box::pin(async move {
                let count = toasty::sql::statement(
                    "UPDATE opensandbox_instances SET desired_state='pending',tenant_id=$1,key_id=$2,env_json=$3,metadata_json=$4,expires_at_us=$5,hard_deadline_us=$6,create_deadline_us=$7,instance_revision=instance_revision+1,updated_at_us=$8 WHERE sandbox_id=$9 AND instance_revision=$10 AND desired_state='warm_ready'",
                )
                .bind(&claim.tenant_id)
                .bind(&claim.key_id)
                .bind(&env_json)
                .bind(&metadata_json)
                .bind(claim.expires_at_us)
                .bind(claim.hard_deadline_us)
                .bind(claim.create_deadline_us)
                .bind(now_us())
                .bind(&claim.sandbox_id)
                .bind(claim.expected_revision)
                .exec(tx)
                .await
                .map_err(unavailable)?;
                if count != 1 {
                    return Err(conflict(&claim.sandbox_id, claim.expected_revision));
                }
                read_back(tx, &claim.sandbox_id).await
            })
        })
        .await
    }

    async fn list_warm_ready(&self) -> Result<Vec<OpensandboxInstanceRecord>, SandboxStoreError> {
        self.run(move |tx| {
            Box::pin(async move {
                let rows = OpensandboxInstance::filter_by_desired_state("warm_ready")
                    .exec(tx)
                    .await
                    .map_err(unavailable)?;
                rows.into_iter().map(instance_record).collect()
            })
        })
        .await
    }

    async fn set_expires(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        expires_at_us: i64,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError> {
        let sandbox_id = sandbox_id.to_string();
        self.run(move |tx| {
            let sandbox_id = sandbox_id.clone();
            Box::pin(async move {
                let count = toasty::sql::statement(
                    "UPDATE opensandbox_instances SET expires_at_us=$1,instance_revision=instance_revision+1,updated_at_us=$2 WHERE sandbox_id=$3 AND instance_revision=$4 AND desired_state='running'",
                )
                .bind(expires_at_us)
                .bind(now_us())
                .bind(&sandbox_id)
                .bind(expected_revision)
                .exec(tx)
                .await
                .map_err(unavailable)?;
                if count != 1 {
                    return Err(conflict(&sandbox_id, expected_revision));
                }
                read_back(tx, &sandbox_id).await
            })
        })
        .await
    }

    async fn replace_metadata(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        metadata: &std::collections::BTreeMap<String, String>,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError> {
        let sandbox_id = sandbox_id.to_string();
        let metadata_json = serde_json::to_string(metadata)
            .map_err(|error| SandboxStoreError::Corrupt(format!("metadata json: {error}")))?;
        self.run(move |tx| {
            let sandbox_id = sandbox_id.clone();
            Box::pin(async move {
                let count = toasty::sql::statement(
                    "UPDATE opensandbox_instances SET metadata_json=$1,instance_revision=instance_revision+1,updated_at_us=$2 WHERE sandbox_id=$3 AND instance_revision=$4 AND desired_state='running'",
                )
                .bind(metadata_json)
                .bind(now_us())
                .bind(&sandbox_id)
                .bind(expected_revision)
                .exec(tx)
                .await
                .map_err(unavailable)?;
                if count != 1 {
                    return Err(conflict(&sandbox_id, expected_revision));
                }
                read_back(tx, &sandbox_id).await
            })
        })
        .await
    }

    async fn revoke(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        failure_reason: Option<&str>,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError> {
        let sandbox_id = sandbox_id.to_string();
        let failure_reason = failure_reason.map(str::to_string);
        self.run(move |tx| {
            let sandbox_id = sandbox_id.clone();
            let failure_reason = failure_reason.clone();
            Box::pin(async move {
                // expires=0 让数据面凭据立即失效；撤销代次 +1 让此前签发的凭据全部作废。
                // 原因只在给了的时候改写：用户销毁不带原因，被放弃的创建才带。
                let count = toasty::sql::statement(
                    "UPDATE opensandbox_instances SET desired_state='stopping',expires_at_us=0,revoke_generation=revoke_generation+1,instance_revision=instance_revision+1,updated_at_us=$1,failure_reason=COALESCE($4,failure_reason) WHERE sandbox_id=$2 AND instance_revision=$3 AND desired_state IN ('pending','running','warm_ready')",
                )
                .bind(now_us())
                .bind(&sandbox_id)
                .bind(expected_revision)
                .bind_typed(failure_reason.as_deref(), Type::Text)
                .exec(tx)
                .await
                .map_err(unavailable)?;
                if count != 1 {
                    return Err(conflict(&sandbox_id, expected_revision));
                }
                read_back(tx, &sandbox_id).await
            })
        })
        .await
    }

    async fn finish(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        state: OpensandboxInstanceState,
        failure_reason: Option<&str>,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError> {
        if !state.terminal() {
            return Err(SandboxStoreError::InvalidOperation(format!(
                "finish target must be terminal, got {}",
                state.as_str()
            )));
        }
        let sandbox_id = sandbox_id.to_string();
        let state_str = state.as_str().to_string();
        let failure_reason = failure_reason.map(str::to_string);
        self.run(move |tx| {
            let sandbox_id = sandbox_id.clone();
            let state_str = state_str.clone();
            let failure_reason = failure_reason.clone();
            Box::pin(async move {
                // 终态行不可变：重复 finish 落到 0 行 → 冲突。
                let count = toasty::sql::statement(
                    "UPDATE opensandbox_instances SET desired_state=$1,failure_reason=$2,terminated_at_us=$3,instance_revision=instance_revision+1,updated_at_us=$3 WHERE sandbox_id=$4 AND instance_revision=$5 AND desired_state NOT IN ('terminated','failed')",
                )
                .bind(&state_str)
                .bind_typed(failure_reason.as_deref(), Type::Text)
                .bind(now_us())
                .bind(&sandbox_id)
                .bind(expected_revision)
                .exec(tx)
                .await
                .map_err(unavailable)?;
                if count != 1 {
                    return Err(conflict(&sandbox_id, expected_revision));
                }
                read_back(tx, &sandbox_id).await
            })
        })
        .await
    }

    /// v1：租户内全量读，分页与过滤由调用方在内存里做（规模受限的内部使用）。
    async fn list_tenant_active(
        &self,
        tenant_id: &str,
    ) -> Result<Vec<OpensandboxInstanceRecord>, SandboxStoreError> {
        let tenant_id = tenant_id.to_string();
        self.run(move |tx| {
            Box::pin(async move {
                let rows = OpensandboxInstance::filter_by_tenant_id(&tenant_id)
                    .exec(tx)
                    .await
                    .map_err(unavailable)?;
                let mut records = rows
                    .into_iter()
                    .map(instance_record)
                    .collect::<Result<Vec<_>, _>>()?;
                records.retain(|record| !record.desired_state.terminal());
                records.sort_by(|a, b| {
                    b.created_at_us
                        .cmp(&a.created_at_us)
                        .then(b.sandbox_id.cmp(&a.sandbox_id))
                });
                Ok(records)
            })
        })
        .await
    }

    async fn list_non_terminal(&self) -> Result<Vec<OpensandboxInstanceRecord>, SandboxStoreError> {
        self.run(move |tx| {
            Box::pin(async move {
                let mut records = Vec::new();
                for state in ["pending", "running", "warm_ready", "stopping"] {
                    let rows = OpensandboxInstance::filter_by_desired_state(state)
                        .exec(tx)
                        .await
                        .map_err(unavailable)?;
                    for row in rows {
                        records.push(instance_record(row)?);
                    }
                }
                Ok(records)
            })
        })
        .await
    }
}

#[cfg(all(test, feature = "pg"))]
mod tests;
