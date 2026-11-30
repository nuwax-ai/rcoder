//! E2B 编排核心用例的两个替身：[`MemoryStore`]（内存存储，与 PG 实现同构——CAS、终态不可再改、
//! 各专用方法的适用状态）与 [`FakeApiServer`]（受控的假 K8s API server）。

mod api_server;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use shared_types::sandbox::{
    ClaimWarmInstance, SandboxApiKeyRecord, SandboxInstanceRecord, SandboxInstanceState,
    SandboxStore, SandboxStoreError, SandboxTemplateSpec, SandboxTemplateSummary,
    SandboxVolumeRecord,
};

pub use api_server::FakeApiServer;

// ---------------------------------------------------------------- 替身：存储

/// 模板 id → 头行与各修订的规格。
type TemplateRegistry =
    BTreeMap<String, (SandboxTemplateSummary, BTreeMap<i64, SandboxTemplateSpec>)>;

#[derive(Default)]
pub struct MemoryStore {
    rows: Mutex<BTreeMap<String, SandboxInstanceRecord>>,
    templates: Mutex<TemplateRegistry>,
    keys: Mutex<Vec<SandboxApiKeyRecord>>,
    /// 下一次通用转移之前把这一行标成 Ready：模拟创建方在"回收器读到这一行"之后、"动手之前"完成了创建。
    ready_before_next_transition: Mutex<BTreeSet<String>>,
    /// 下一次通用转移之前把这一行认领成用户的 Initializing：模拟并发 create 赢得 CAS。
    claim_before_next_transition: Mutex<BTreeSet<String>>,
    /// 下一次对保温实例行的通用转移写不进去（不是版本冲突）：模拟写库失败。
    fail_next_warm_transition: Mutex<bool>,
}

fn conflict(sandbox_id: &str, expected_revision: i64) -> SandboxStoreError {
    SandboxStoreError::Conflict(format!(
        "sandbox {sandbox_id} CAS failed at revision {expected_revision}"
    ))
}

fn now_us() -> i64 {
    chrono::Utc::now().timestamp_micros()
}

impl MemoryStore {
    pub fn row(&self, sandbox_id: &str) -> Option<SandboxInstanceRecord> {
        self.rows.lock().unwrap().get(sandbox_id).cloned()
    }

    pub fn rows(&self) -> Vec<SandboxInstanceRecord> {
        self.rows.lock().unwrap().values().cloned().collect()
    }

    /// 直接落一行（绕过编排核心，模拟上一个进程留下的半成品）。
    pub fn insert(&self, record: SandboxInstanceRecord) {
        self.rows
            .lock()
            .unwrap()
            .insert(record.sandbox_id.clone(), record);
    }

    pub fn mark_ready_before_next_transition(&self, sandbox_id: &str) {
        self.ready_before_next_transition
            .lock()
            .unwrap()
            .insert(sandbox_id.to_string());
    }

    /// 下一次通用转移之前把 WarmReady 认领成用户的 Initializing（版本号 +1）。
    pub fn claim_before_next_transition(&self, sandbox_id: &str) {
        self.claim_before_next_transition
            .lock()
            .unwrap()
            .insert(sandbox_id.to_string());
    }

    /// 下一次对保温实例行（系统租户）的通用转移返回"库不可用"，行保持原样。
    pub fn fail_next_warm_transition(&self) {
        *self.fail_next_warm_transition.lock().unwrap() = true;
    }

    /// 通用转移之前的并发写：被标记的行在这里变成 Ready（版本号 +1），之后的 CAS 撞上它。
    fn write_before_transition(
        &self,
        rows: &mut BTreeMap<String, SandboxInstanceRecord>,
        sandbox_id: &str,
    ) {
        let marked = self
            .ready_before_next_transition
            .lock()
            .unwrap()
            .remove(sandbox_id);
        if marked && let Some(row) = rows.get_mut(sandbox_id) {
            row.desired_state = SandboxInstanceState::Ready;
            row.instance_revision += 1;
            row.updated_at_us = now_us();
            return;
        }
        let claimed = self
            .claim_before_next_transition
            .lock()
            .unwrap()
            .remove(sandbox_id);
        if claimed && let Some(row) = rows.get_mut(sandbox_id) {
            row.desired_state = SandboxInstanceState::Initializing;
            row.tenant_id = "tenant-a".to_string();
            row.key_id = "key-1".to_string();
            row.instance_revision += 1;
            row.updated_at_us = now_us();
        }
    }
}

#[async_trait::async_trait]
impl SandboxStore for MemoryStore {
    async fn get_template_spec(
        &self,
        template_id: &str,
    ) -> Result<Option<SandboxTemplateSpec>, SandboxStoreError> {
        let templates = self.templates.lock().unwrap();
        let Some((head, revisions)) = templates.get(template_id) else {
            return Ok(None);
        };
        if !head.enabled {
            return Ok(None);
        }
        Ok(revisions.get(&head.current_revision).cloned())
    }

    async fn list_templates(&self) -> Result<Vec<SandboxTemplateSummary>, SandboxStoreError> {
        Ok(self
            .templates
            .lock()
            .unwrap()
            .values()
            .map(|(head, _)| head.clone())
            .collect())
    }

    async fn seed_api_key(&self, record: &SandboxApiKeyRecord) -> Result<(), SandboxStoreError> {
        let mut keys = self.keys.lock().unwrap();
        keys.retain(|key| key.key_id != record.key_id);
        keys.push(record.clone());
        Ok(())
    }

    async fn seed_template(
        &self,
        summary: &SandboxTemplateSummary,
        spec: &SandboxTemplateSpec,
    ) -> Result<(), SandboxStoreError> {
        let mut templates = self.templates.lock().unwrap();
        let entry = templates
            .entry(summary.template_id.clone())
            .or_insert_with(|| (summary.clone(), BTreeMap::new()));
        entry.0 = summary.clone();
        // 修订行不可变：同号已存在就沿用。
        entry.1.entry(spec.revision).or_insert_with(|| spec.clone());
        Ok(())
    }

    async fn find_api_key_by_hash(
        &self,
        key_hash: &str,
    ) -> Result<Option<SandboxApiKeyRecord>, SandboxStoreError> {
        Ok(self
            .keys
            .lock()
            .unwrap()
            .iter()
            .find(|key| key.key_hash == key_hash)
            .cloned())
    }

    async fn insert_instance(
        &self,
        record: &SandboxInstanceRecord,
    ) -> Result<SandboxInstanceRecord, SandboxStoreError> {
        let mut rows = self.rows.lock().unwrap();
        Ok(rows
            .entry(record.sandbox_id.clone())
            .or_insert_with(|| record.clone())
            .clone())
    }

    async fn get_instance(
        &self,
        sandbox_id: &str,
    ) -> Result<Option<SandboxInstanceRecord>, SandboxStoreError> {
        Ok(self.rows.lock().unwrap().get(sandbox_id).cloned())
    }

    async fn transition_state(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        new_state: SandboxInstanceState,
        failure_reason: Option<&str>,
        observed_state: Option<&str>,
    ) -> Result<SandboxInstanceRecord, SandboxStoreError> {
        // 通用转移只覆盖非终态间的转移；终态化必须走 finish，Ready 必须走 mark_ready。
        if new_state.terminal() || new_state == SandboxInstanceState::Ready {
            return Err(SandboxStoreError::InvalidOperation(format!(
                "invalid transition target {new_state:?}: use finish/mark_ready"
            )));
        }
        let mut rows = self.rows.lock().unwrap();
        self.write_before_transition(&mut rows, sandbox_id);
        let Some(row) = rows.get_mut(sandbox_id) else {
            return Err(conflict(sandbox_id, expected_revision));
        };
        if row.instance_revision != expected_revision {
            return Err(conflict(sandbox_id, expected_revision));
        }
        if row.tenant_id == "_warm_pool" {
            let mut fail = self.fail_next_warm_transition.lock().unwrap();
            if *fail {
                *fail = false;
                return Err(SandboxStoreError::Unavailable(
                    "injected: the warm-ready transition could not be written".to_string(),
                ));
            }
        }
        row.desired_state = new_state;
        row.failure_reason = failure_reason.map(str::to_string);
        row.observed_state = observed_state.map(str::to_string);
        row.instance_revision += 1;
        row.updated_at_us = now_us();
        Ok(row.clone())
    }

    async fn mark_ready(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        pod_uid: Option<&str>,
        ready_at_us: i64,
        expires_at_us: i64,
    ) -> Result<SandboxInstanceRecord, SandboxStoreError> {
        let mut rows = self.rows.lock().unwrap();
        let Some(row) = rows.get_mut(sandbox_id) else {
            return Err(conflict(sandbox_id, expected_revision));
        };
        if row.instance_revision != expected_revision {
            return Err(conflict(sandbox_id, expected_revision));
        }
        row.desired_state = SandboxInstanceState::Ready;
        row.pod_uid = pod_uid.map(str::to_string);
        row.ready_at_us = Some(ready_at_us);
        row.expires_at_us = Some(expires_at_us);
        row.instance_revision += 1;
        row.updated_at_us = now_us();
        Ok(row.clone())
    }

    async fn set_expires(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        expires_at_us: i64,
    ) -> Result<SandboxInstanceRecord, SandboxStoreError> {
        // 只对 Ready（续期）与 Terminating（kill 置 0）合法。
        let mut rows = self.rows.lock().unwrap();
        let Some(row) = rows.get_mut(sandbox_id) else {
            return Err(conflict(sandbox_id, expected_revision));
        };
        let allowed = matches!(
            row.desired_state,
            SandboxInstanceState::Ready | SandboxInstanceState::Terminating
        );
        if row.instance_revision != expected_revision || !allowed {
            return Err(conflict(sandbox_id, expected_revision));
        }
        row.expires_at_us = Some(expires_at_us);
        row.instance_revision += 1;
        row.updated_at_us = now_us();
        Ok(row.clone())
    }

    async fn finish(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        state: SandboxInstanceState,
        failure_reason: Option<&str>,
    ) -> Result<SandboxInstanceRecord, SandboxStoreError> {
        let mut rows = self.rows.lock().unwrap();
        let Some(row) = rows.get_mut(sandbox_id) else {
            return Err(conflict(sandbox_id, expected_revision));
        };
        if row.instance_revision != expected_revision {
            return Err(conflict(sandbox_id, expected_revision));
        }
        row.desired_state = state;
        row.failure_reason = failure_reason.map(str::to_string);
        row.deleted_at_us = Some(now_us());
        row.instance_revision += 1;
        row.updated_at_us = now_us();
        Ok(row.clone())
    }

    async fn list_instances(
        &self,
        tenant_id: &str,
        before: Option<(i64, &str)>,
        limit: usize,
    ) -> Result<Vec<SandboxInstanceRecord>, SandboxStoreError> {
        let mut records: Vec<SandboxInstanceRecord> = self
            .rows
            .lock()
            .unwrap()
            .values()
            .filter(|row| row.tenant_id == tenant_id)
            .cloned()
            .collect();
        records.sort_by(|a, b| {
            b.created_at_us
                .cmp(&a.created_at_us)
                .then(b.sandbox_id.cmp(&a.sandbox_id))
        });
        let start = match before {
            Some((created_at_us, sandbox_id)) => records
                .iter()
                .position(|row| row.created_at_us == created_at_us && row.sandbox_id == sandbox_id)
                .map(|position| position + 1)
                .unwrap_or(0),
            None => 0,
        };
        Ok(records.into_iter().skip(start).take(limit).collect())
    }

    async fn list_expired(
        &self,
        now_us: i64,
    ) -> Result<Vec<SandboxInstanceRecord>, SandboxStoreError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .values()
            .filter(|row| {
                matches!(
                    row.desired_state,
                    SandboxInstanceState::Ready
                        | SandboxInstanceState::WarmReady
                        | SandboxInstanceState::Terminating
                ) && row.expires_at_us.is_some_and(|expires| expires <= now_us)
            })
            .cloned()
            .collect())
    }

    async fn list_cleanup_pending(&self) -> Result<Vec<SandboxInstanceRecord>, SandboxStoreError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .values()
            .filter(|row| row.desired_state == SandboxInstanceState::CleanupPending)
            .cloned()
            .collect())
    }

    async fn list_all_non_terminal(&self) -> Result<Vec<SandboxInstanceRecord>, SandboxStoreError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .values()
            .filter(|row| !row.desired_state.terminal())
            .cloned()
            .collect())
    }

    async fn find_by_idempotency_key(
        &self,
        tenant_id: &str,
        key: &str,
    ) -> Result<Option<SandboxInstanceRecord>, SandboxStoreError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .values()
            .find(|row| {
                row.tenant_id == tenant_id
                    && !row.desired_state.terminal()
                    && row.idempotency_key.as_deref() == Some(key)
            })
            .cloned())
    }

    async fn claim_warm_instance(
        &self,
        claim: ClaimWarmInstance<'_>,
    ) -> Result<SandboxInstanceRecord, SandboxStoreError> {
        let mut rows = self.rows.lock().unwrap();
        let Some(row) = rows.get_mut(claim.sandbox_id) else {
            return Err(conflict(claim.sandbox_id, claim.expected_revision));
        };
        if row.instance_revision != claim.expected_revision
            || row.desired_state != SandboxInstanceState::WarmReady
        {
            return Err(conflict(claim.sandbox_id, claim.expected_revision));
        }
        row.desired_state = SandboxInstanceState::Initializing;
        row.tenant_id = claim.tenant_id.to_string();
        row.key_id = claim.key_id.to_string();
        row.token_hash = claim.token_hash.to_string();
        row.encrypted_token = Some(claim.encrypted_token.to_string());
        row.env = serde_json::from_str(claim.env_json)
            .map_err(|error| SandboxStoreError::Corrupt(error.to_string()))?;
        row.metadata = claim
            .metadata_json
            .map(|json| {
                serde_json::from_str(json)
                    .map_err(|error| SandboxStoreError::Corrupt(error.to_string()))
            })
            .transpose()?;
        row.idempotency_key = claim.idempotency_key.map(str::to_string);
        row.expires_at_us = None;
        row.hard_deadline_us = Some(claim.hard_deadline_us);
        row.instance_revision += 1;
        row.updated_at_us = now_us();
        Ok(row.clone())
    }

    async fn list_warm_ready(&self) -> Result<Vec<SandboxInstanceRecord>, SandboxStoreError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .values()
            .filter(|row| row.desired_state == SandboxInstanceState::WarmReady)
            .cloned()
            .collect())
    }

    async fn insert_volume(
        &self,
        record: &SandboxVolumeRecord,
    ) -> Result<SandboxVolumeRecord, SandboxStoreError> {
        Err(SandboxStoreError::InvalidOperation(format!(
            "insert_volume is not implemented in the test store ({})",
            record.volume_id
        )))
    }

    async fn get_volume(
        &self,
        volume_id: &str,
    ) -> Result<Option<SandboxVolumeRecord>, SandboxStoreError> {
        Err(SandboxStoreError::InvalidOperation(format!(
            "get_volume is not implemented in the test store ({volume_id})"
        )))
    }

    async fn find_volume_by_name(
        &self,
        tenant_id: &str,
        name: &str,
    ) -> Result<Option<SandboxVolumeRecord>, SandboxStoreError> {
        Err(SandboxStoreError::InvalidOperation(format!(
            "find_volume_by_name is not implemented in the test store ({tenant_id}/{name})"
        )))
    }

    async fn list_all_active_volumes(&self) -> Result<Vec<SandboxVolumeRecord>, SandboxStoreError> {
        Ok(Vec::new())
    }

    async fn list_volumes(
        &self,
        tenant_id: &str,
    ) -> Result<Vec<SandboxVolumeRecord>, SandboxStoreError> {
        Err(SandboxStoreError::InvalidOperation(format!(
            "list_volumes is not implemented in the test store ({tenant_id})"
        )))
    }

    async fn mark_volume_deleted(&self, volume_id: &str) -> Result<(), SandboxStoreError> {
        Err(SandboxStoreError::InvalidOperation(format!(
            "mark_volume_deleted is not implemented in the test store ({volume_id})"
        )))
    }
}
