//! 核心用例的两个替身：内存存储与假运行时。
//!
//! 只模拟核心依赖的那几件事：CAS 语义的状态机（与 PG 实现同构）、Pod 从创建到运行的几种走向、
//! execd 的几种姿态（鉴权正常 / 不应答 / 不校验令牌 / 一律拒绝）。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use docker_manager::runtime::k8s_sandbox::{SandboxPodParams, SandboxPodStatus, SandboxRuntime};
use shared_types::sandbox::{
    ClaimWarm, OpensandboxApiKeyRecord, OpensandboxInstanceRecord, OpensandboxInstanceState,
    OpensandboxStore, OpensandboxTemplateSpec, SandboxStoreError, sha256_hex,
};

use super::super::runtime::OpensandboxRuntime;

// ---------------------------------------------------------------- 替身：存储

#[derive(Default)]
pub struct MemoryStore {
    rows: Mutex<BTreeMap<String, OpensandboxInstanceRecord>>,
    /// 与 PG 同构：修订行不可变；元组的布尔位是"这一行是启用的头"（每个模板至多一行）。
    templates: Mutex<Vec<(OpensandboxTemplateSpec, bool)>>,
    keys: Mutex<Vec<OpensandboxApiKeyRecord>>,
    /// 每次非终态扫描之后把所有行的版本号 +1，模拟"扫描与撤销之间有并发写"。
    bump_after_scan: Mutex<bool>,
    /// "读到行之后、CAS 之前有并发写"的注入：`conflicts_remaining` 次抬版本号（并发续期），
    /// `terminate_next` 把行直接终结（另一次销毁抢先完成）。
    before_cas: Mutex<BeforeCas>,
    /// 接下来这么多次 `insert_instance` 假装撞上了已有的行：读回的是存储里的第一行。
    collide_next_insert: Mutex<usize>,
}

#[derive(Default)]
struct BeforeCas {
    conflicts_remaining: usize,
    terminate_next: bool,
    /// 非 None：下一次 CAS 之前把这些键值并入该行的 metadata。
    metadata_next: Option<Vec<(String, String)>>,
}

impl MemoryStore {
    /// 让下一次 `list_non_terminal` 读到的版本号在读出后立刻过期。
    pub fn touch_rows_after_next_scan(&self) {
        *self.bump_after_scan.lock().unwrap() = true;
    }

    /// 让接下来 `count` 次续期 / 撤销的 CAS 都撞上并发写（版本号被抬）。
    pub fn conflict_cas(&self, count: usize) {
        self.before_cas.lock().unwrap().conflicts_remaining = count;
    }

    /// 让下一次续期 / 撤销的 CAS 撞上"另一次销毁已经终结了这一行"。
    pub fn terminate_before_next_cas(&self) {
        self.before_cas.lock().unwrap().terminate_next = true;
    }

    /// 接下来 `count` 次落行都撞上已有的沙箱 id。
    pub fn collide_times(&self, count: usize) {
        *self.collide_next_insert.lock().unwrap() = count;
    }

    pub async fn clear_rows(&self) {
        self.rows.lock().unwrap().clear();
    }

    pub fn all_rows(&self) -> Vec<OpensandboxInstanceRecord> {
        self.rows.lock().unwrap().values().cloned().collect()
    }

    /// 直接改一行（绕过状态机，模拟数据损坏或外部改动）。
    pub fn edit_row(&self, sandbox_id: &str, edit: impl FnOnce(&mut OpensandboxInstanceRecord)) {
        edit(self.rows.lock().unwrap().get_mut(sandbox_id).expect("row"));
    }

    /// 把一行的到期时间直接改掉，模拟"时间过去了"。
    pub fn expire_now(&self, sandbox_id: &str) {
        self.rows
            .lock()
            .unwrap()
            .get_mut(sandbox_id)
            .expect("row")
            .expires_at_us = Some(chrono::Utc::now().timestamp_micros() - 1);
    }

    pub fn set_metadata(&self, sandbox_id: &str, metadata: &[(String, String)]) {
        self.rows
            .lock()
            .unwrap()
            .get_mut(sandbox_id)
            .expect("row")
            .metadata = metadata.iter().cloned().collect();
    }

    /// 把一行的创建预算改成早就过期。
    pub fn overdue_create(&self, sandbox_id: &str) {
        self.rows
            .lock()
            .unwrap()
            .get_mut(sandbox_id)
            .expect("row")
            .create_deadline_us = 0;
    }

    fn bump_all(&self) {
        for row in self.rows.lock().unwrap().values_mut() {
            row.instance_revision += 1;
            row.updated_at_us += 1;
        }
    }

    /// 让下一次 CAS 之前有"别的请求改了元数据"：并入这些键值并抬版本号。
    pub fn metadata_before_cas(&self, changes: &[(&str, &str)]) {
        self.before_cas.lock().unwrap().metadata_next = Some(
            changes
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        );
    }

    /// CAS 之前的并发写：抬版本号，或者直接把行终结。
    fn write_before_cas(
        &self,
        rows: &mut BTreeMap<String, OpensandboxInstanceRecord>,
        sandbox_id: &str,
    ) {
        let mut before_cas = self.before_cas.lock().unwrap();
        if let Some(changes) = before_cas.metadata_next.take() {
            if let Some(row) = rows.get_mut(sandbox_id) {
                for (key, value) in changes {
                    row.metadata.insert(key, value);
                }
                row.instance_revision += 1;
            }
            return;
        }
        let terminate = if std::mem::take(&mut before_cas.terminate_next) {
            true
        } else if before_cas.conflicts_remaining > 0 {
            before_cas.conflicts_remaining -= 1;
            false
        } else {
            return;
        };
        if let Some(row) = rows.get_mut(sandbox_id) {
            row.instance_revision += 1;
            if terminate {
                row.desired_state = OpensandboxInstanceState::Terminated;
            }
        }
    }
}

fn conflict(sandbox_id: &str, expected_revision: i64) -> SandboxStoreError {
    SandboxStoreError::Conflict(format!(
        "{sandbox_id} CAS failed at revision {expected_revision}"
    ))
}

#[async_trait::async_trait]
impl OpensandboxStore for MemoryStore {
    async fn seed_api_key(
        &self,
        record: &OpensandboxApiKeyRecord,
    ) -> Result<(), SandboxStoreError> {
        let mut keys = self.keys.lock().unwrap();
        keys.retain(|key| key.key_id != record.key_id);
        keys.push(record.clone());
        Ok(())
    }

    async fn seed_template(
        &self,
        spec: &OpensandboxTemplateSpec,
        enabled: bool,
    ) -> Result<(), SandboxStoreError> {
        let is_same_revision = |existing: &OpensandboxTemplateSpec| {
            existing.template_id == spec.template_id && existing.revision == spec.revision
        };
        let mut templates = self.templates.lock().unwrap();
        if let Some((existing, _)) = templates
            .iter()
            .find(|(existing, _)| is_same_revision(existing))
        {
            // 修订行不可变：同号必须同内容。
            if let Some(drift) = spec.drift_from(existing) {
                return Err(SandboxStoreError::Conflict(drift));
            }
        } else {
            templates.push((spec.clone(), false));
        }
        // 头行以配置为准：同模板的其它修订不再是头。
        for (existing, is_head) in templates.iter_mut() {
            if existing.template_id == spec.template_id {
                *is_head = is_same_revision(existing) && enabled;
            }
        }
        Ok(())
    }

    async fn find_api_key_by_hash(
        &self,
        key_hash: &str,
    ) -> Result<Option<OpensandboxApiKeyRecord>, SandboxStoreError> {
        Ok(self
            .keys
            .lock()
            .unwrap()
            .iter()
            .find(|key| key.key_hash == key_hash)
            .cloned())
    }

    async fn get_template(
        &self,
        template_id: &str,
    ) -> Result<Option<OpensandboxTemplateSpec>, SandboxStoreError> {
        // 头行启用的模板对外存在；停用的、被别的修订取代的都不存在。
        Ok(self
            .templates
            .lock()
            .unwrap()
            .iter()
            .find(|(spec, is_head)| spec.template_id == template_id && *is_head)
            .map(|(spec, _)| spec.clone()))
    }

    async fn list_templates(&self) -> Result<Vec<OpensandboxTemplateSpec>, SandboxStoreError> {
        let _unused = self.templates.lock().unwrap();
        Ok(Vec::new())
    }

    async fn insert_instance(
        &self,
        record: &OpensandboxInstanceRecord,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError> {
        let mut rows = self.rows.lock().unwrap();
        if *self.collide_next_insert.lock().unwrap() > 0 {
            *self.collide_next_insert.lock().unwrap() -= 1;
            return Ok(rows
                .values()
                .next()
                .cloned()
                .expect("a row to collide with"));
        }
        Ok(rows
            .entry(record.sandbox_id.clone())
            .or_insert_with(|| record.clone())
            .clone())
    }

    async fn get_instance(
        &self,
        sandbox_id: &str,
    ) -> Result<Option<OpensandboxInstanceRecord>, SandboxStoreError> {
        Ok(self.rows.lock().unwrap().get(sandbox_id).cloned())
    }

    async fn mark_running(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        pod_uid: Option<&str>,
        ready_at_us: i64,
        expires_at_us: i64,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError> {
        let mut rows = self.rows.lock().unwrap();
        let Some(row) = rows.get_mut(sandbox_id) else {
            return Err(conflict(sandbox_id, expected_revision));
        };
        if row.instance_revision != expected_revision
            || row.desired_state != OpensandboxInstanceState::Pending
        {
            return Err(conflict(sandbox_id, expected_revision));
        }
        row.desired_state = OpensandboxInstanceState::Running;
        row.instance_revision += 1;
        row.pod_uid = pod_uid.map(str::to_string);
        row.ready_at_us = Some(ready_at_us);
        row.expires_at_us = Some(expires_at_us);
        Ok(row.clone())
    }

    async fn mark_warm_ready(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        pod_uid: Option<&str>,
        idle_expires_at_us: i64,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError> {
        let mut rows = self.rows.lock().unwrap();
        let Some(row) = rows.get_mut(sandbox_id) else {
            return Err(conflict(sandbox_id, expected_revision));
        };
        if row.instance_revision != expected_revision
            || row.desired_state != OpensandboxInstanceState::Pending
        {
            return Err(conflict(sandbox_id, expected_revision));
        }
        row.desired_state = OpensandboxInstanceState::WarmReady;
        row.instance_revision += 1;
        row.updated_at_us += 1;
        row.pod_uid = pod_uid.map(str::to_string);
        row.expires_at_us = Some(idle_expires_at_us);
        Ok(row.clone())
    }

    async fn claim_warm(
        &self,
        claim: &ClaimWarm,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError> {
        let mut rows = self.rows.lock().unwrap();
        Self::write_before_cas(self, &mut rows, &claim.sandbox_id);
        let Some(row) = rows.get_mut(&claim.sandbox_id) else {
            return Err(conflict(&claim.sandbox_id, claim.expected_revision));
        };
        if row.instance_revision != claim.expected_revision
            || row.desired_state != OpensandboxInstanceState::WarmReady
        {
            return Err(conflict(&claim.sandbox_id, claim.expected_revision));
        }
        row.desired_state = OpensandboxInstanceState::Pending;
        row.tenant_id = claim.tenant_id.clone();
        row.key_id = Some(claim.key_id.clone());
        row.env = claim.env.clone();
        row.metadata = claim.metadata.clone();
        row.expires_at_us = Some(claim.expires_at_us);
        row.hard_deadline_us = Some(claim.hard_deadline_us);
        row.create_deadline_us = claim.create_deadline_us;
        row.instance_revision += 1;
        row.updated_at_us += 1;
        Ok(row.clone())
    }

    async fn list_warm_ready(&self) -> Result<Vec<OpensandboxInstanceRecord>, SandboxStoreError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .values()
            .filter(|row| row.desired_state == OpensandboxInstanceState::WarmReady)
            .cloned()
            .collect())
    }

    async fn set_expires(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        expires_at_us: i64,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError> {
        let mut rows = self.rows.lock().unwrap();
        Self::write_before_cas(self, &mut rows, sandbox_id);
        let Some(row) = rows.get_mut(sandbox_id) else {
            return Err(conflict(sandbox_id, expected_revision));
        };
        if row.instance_revision != expected_revision
            || row.desired_state != OpensandboxInstanceState::Running
        {
            return Err(conflict(sandbox_id, expected_revision));
        }
        row.expires_at_us = Some(expires_at_us);
        row.instance_revision += 1;
        Ok(row.clone())
    }

    async fn replace_metadata(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        metadata: &BTreeMap<String, String>,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError> {
        let mut rows = self.rows.lock().unwrap();
        Self::write_before_cas(self, &mut rows, sandbox_id);
        let Some(row) = rows.get_mut(sandbox_id) else {
            return Err(conflict(sandbox_id, expected_revision));
        };
        if row.instance_revision != expected_revision
            || row.desired_state != OpensandboxInstanceState::Running
        {
            return Err(conflict(sandbox_id, expected_revision));
        }
        row.metadata = metadata.clone();
        row.instance_revision += 1;
        Ok(row.clone())
    }

    async fn revoke(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        failure_reason: Option<&str>,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError> {
        let mut rows = self.rows.lock().unwrap();
        Self::write_before_cas(self, &mut rows, sandbox_id);
        let Some(row) = rows.get_mut(sandbox_id) else {
            return Err(conflict(sandbox_id, expected_revision));
        };
        let revocable = matches!(
            row.desired_state,
            OpensandboxInstanceState::Pending
                | OpensandboxInstanceState::Running
                | OpensandboxInstanceState::WarmReady
        );
        if row.instance_revision != expected_revision || !revocable {
            return Err(conflict(sandbox_id, expected_revision));
        }
        row.desired_state = OpensandboxInstanceState::Stopping;
        row.expires_at_us = Some(0);
        row.revoke_generation += 1;
        row.instance_revision += 1;
        if failure_reason.is_some() {
            row.failure_reason = failure_reason.map(str::to_string);
        }
        Ok(row.clone())
    }

    async fn finish(
        &self,
        sandbox_id: &str,
        expected_revision: i64,
        state: OpensandboxInstanceState,
        failure_reason: Option<&str>,
    ) -> Result<OpensandboxInstanceRecord, SandboxStoreError> {
        let mut rows = self.rows.lock().unwrap();
        let Some(row) = rows.get_mut(sandbox_id) else {
            return Err(conflict(sandbox_id, expected_revision));
        };
        if row.instance_revision != expected_revision || row.desired_state.terminal() {
            return Err(conflict(sandbox_id, expected_revision));
        }
        row.desired_state = state;
        row.failure_reason = failure_reason.map(str::to_string);
        row.instance_revision += 1;
        row.terminated_at_us = Some(chrono::Utc::now().timestamp_micros());
        Ok(row.clone())
    }

    async fn list_tenant_active(
        &self,
        tenant_id: &str,
    ) -> Result<Vec<OpensandboxInstanceRecord>, SandboxStoreError> {
        let mut records: Vec<OpensandboxInstanceRecord> = self
            .rows
            .lock()
            .unwrap()
            .values()
            .filter(|row| row.tenant_id == tenant_id && !row.desired_state.terminal())
            .cloned()
            .collect();
        records.sort_by(|a, b| {
            b.created_at_us
                .cmp(&a.created_at_us)
                .then(b.sandbox_id.cmp(&a.sandbox_id))
        });
        Ok(records)
    }

    async fn list_non_terminal(&self) -> Result<Vec<OpensandboxInstanceRecord>, SandboxStoreError> {
        let records: Vec<OpensandboxInstanceRecord> = self
            .rows
            .lock()
            .unwrap()
            .values()
            .filter(|row| !row.desired_state.terminal())
            .cloned()
            .collect();
        if std::mem::take(&mut *self.bump_after_scan.lock().unwrap()) {
            self.bump_all();
        }
        Ok(records)
    }
}

// ---------------------------------------------------------------- 替身：运行时

/// Pod 在某一时刻的走向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PodPlan {
    /// Running，有 IP。
    Running,
    /// Pending，调度器没报放不下（例如还在拉镜像）。
    Pending,
    /// Pending，调度器报放不下。
    Unschedulable,
    Failed,
    /// Pod 对象不存在了。
    Vanished,
}

/// Pod 从创建起的走向脚本：`(创建后多久, 走向)`，按经过的时间取最后一条已生效的。
pub type Timeline = Vec<(Duration, PodPlan)>;

pub fn at(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

pub fn at_ms(milliseconds: u64) -> Duration {
    Duration::from_millis(milliseconds)
}

/// execd 的姿态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Execd {
    /// /ping 200；受令牌保护的接口只认自己的令牌，错的 401。
    #[default]
    Ready,
    /// 端口上没人应答。
    Silent,
    /// 受令牌保护的接口对任何令牌都 200——鉴权没生效。
    NoAuth,
    /// /ping 正常，受令牌保护的接口对任何令牌都 401——execd 读到的令牌不是发给它的那个。
    RejectsAll,
}

/// 运行时替身收到的一次 POST。
#[derive(Debug, Clone)]
pub struct Upload {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// 这次 POST 的超时（`OpensandboxRuntime::post` 的入参）。
    pub timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct FakePod {
    pub pod: SandboxPodParams,
    pub created_at: Instant,
    /// Pod 的启动时刻（Unix 秒），对应 K8s 的 `status.startTime`。
    pub started_at_unix: i64,
    pub timeline: Timeline,
    pub execd: Execd,
    pub ip: String,
}

#[derive(Default)]
pub struct FakeRuntime {
    pub state: Mutex<FakeState>,
}

#[derive(Default)]
pub struct FakeState {
    pub pods: Vec<FakePod>,
    pub next_ip: u8,
    /// 新建 Pod 的默认走向脚本与 execd 姿态。
    pub default_timeline: Timeline,
    pub default_execd: Execd,
    /// 被真正删掉的 Pod 名字。
    pub deleted: Vec<String>,
    /// 非 None：create_pod 直接失败并返回这段文本。
    pub create_error: Option<String>,
    /// 删 Pod 一律失败（模拟 K8s API 拒绝）。
    pub fail_deletes: bool,
    /// 接下来这么多次状态查询返回错误，模拟 API 抖动。
    pub status_errors: usize,
    /// 接下来这么多次探测请求连不上，模拟 execd 刚起时的瞬时抖动。
    pub probe_errors: usize,
    /// 收到的上传（写 env 文件用）。
    pub uploads: Vec<Upload>,
    /// `Some(status)`：上传一律回这个状态码（默认 200）。
    pub upload_status: Option<u16>,
    /// 还要失败几次上传：到 0 之后清掉 `upload_status`，之后的上传恢复正常。
    pub upload_failures: usize,
    /// 诊断读取：Pod 名 → 主容器日志全文（读取时按请求的行数取末尾，与 kubelet 一致）。
    pub logs: BTreeMap<String, String>,
    /// 诊断读取：Pod 名 → 事件行（读取时按请求的条数取开头，与 API 一致）。
    pub events: BTreeMap<String, Vec<String>>,
    /// 接下来这么多次日志 / 事件读取返回错误，模拟 API 抖动或 RBAC 拒绝。
    pub api_errors: usize,
    /// 收到的日志读取：`(Pod 名, tail_lines)`。
    pub log_requests: Vec<(String, i64)>,
    /// 收到的事件读取：`(Pod 名, limit)`。
    pub event_requests: Vec<(String, u32)>,
    /// 收到的 Pod 截止时间下调：`(Pod 名, activeDeadlineSeconds)`。
    pub deadline_patches: Vec<(String, i64)>,
    /// 接下来这么多次下调失败（模拟 API server 拒绝）。
    pub deadline_patch_errors: usize,
    /// 下调永远不返回（模拟 API server 卡住）。
    pub hang_deadline_patches: bool,
    /// 收到的 `/metrics` 探测次数（真实 execd 上这个接口恒定要 1 秒，就绪链不该再用它）。
    pub metrics_probes: usize,
    /// 收到的就绪链验令牌探测（`/files/info?path=/`）次数。
    pub readiness_probes: usize,
    /// `Some`：建 Pod 的请求挂起，直到 [`FakeRuntime::release_creates`]（模拟 K8s API 慢）。
    held_creates: Option<Arc<tokio::sync::Notify>>,
    /// 下一次真正删掉一个 Pod 之后调用一次：模拟锁会话恰好在一次回收之后断开。
    after_delete: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// 下一次建出一个 Pod 之后调用一次：模拟锁会话在一个保温实例建出来、还没等到就绪时断开。
    after_create: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl FakeRuntime {
    /// 新建 Pod 从创建起一直是这个走向。
    pub fn plan(&self, plan: PodPlan) {
        self.script(vec![(Duration::ZERO, plan)]);
    }

    /// 新建 Pod 从创建起的走向脚本。
    pub fn script(&self, timeline: Timeline) {
        assert!(
            timeline.iter().any(|(after, _)| after.is_zero()),
            "脚本第一幕必须从创建那一刻开始"
        );
        self.state.lock().unwrap().default_timeline = timeline;
    }

    pub fn execd(&self, execd: Execd) {
        self.state.lock().unwrap().default_execd = execd;
    }

    pub fn create_error(&self, error: &str) {
        self.state.lock().unwrap().create_error = Some(error.to_string());
    }

    /// 下一次建出一个 Pod 之后调用一次（模拟一个保温实例建出来之后所有权丢了）。
    pub fn after_next_create(&self, hook: impl FnOnce() + Send + 'static) {
        *self.state.lock().unwrap().after_create.lock().unwrap() = Some(Box::new(hook));
    }

    /// 下一次真正删掉一个 Pod 之后调用一次（模拟一轮进行中所有权丢了）。
    pub fn after_next_delete(&self, hook: impl FnOnce() + Send + 'static) {
        *self.state.lock().unwrap().after_delete.lock().unwrap() = Some(Box::new(hook));
    }

    /// 撤掉 `create_error`：之后的建 Pod 恢复正常。
    pub fn recover_create(&self) {
        self.state.lock().unwrap().create_error = None;
    }

    pub fn fail_deletes(&self) {
        self.state.lock().unwrap().fail_deletes = true;
    }

    pub fn allow_deletes(&self) {
        self.state.lock().unwrap().fail_deletes = false;
    }

    /// 让某个已创建的 Pod 对象消失（节点上的 Pod 被外力删掉）。
    pub fn forget_pod(&self, sandbox_id: &str) {
        let name = format!("osb-{sandbox_id}");
        self.state
            .lock()
            .unwrap()
            .pods
            .retain(|pod| pod.pod.name != name);
    }

    pub fn status_errors(&self, count: usize) {
        self.state.lock().unwrap().status_errors = count;
    }

    pub fn probe_errors(&self, count: usize) {
        self.state.lock().unwrap().probe_errors = count;
    }

    /// 让写 env 文件的上传回这个状态码。
    pub fn upload_status(&self, status: u16) {
        self.state.lock().unwrap().upload_status = Some(status);
    }

    /// 让接下来 `count` 次写 env 文件的上传失败，之后恢复正常（冷启动回落时还要写一次）。
    pub fn upload_failures(&self, status: u16, count: usize) {
        let mut state = self.state.lock().unwrap();
        state.upload_status = Some(status);
        state.upload_failures = count;
    }

    pub fn uploads(&self) -> Vec<Upload> {
        self.state.lock().unwrap().uploads.clone()
    }

    /// 给某个沙箱的 Pod 一段主容器日志（诊断接口读的就是它）。
    pub fn pod_logs(&self, sandbox_id: &str, text: &str) {
        self.state
            .lock()
            .unwrap()
            .logs
            .insert(format!("osb-{sandbox_id}"), text.to_string());
    }

    /// 给某个沙箱的 Pod 一组事件行（已经排好版，每行一条）。
    pub fn pod_events(&self, sandbox_id: &str, lines: &[&str]) {
        self.state.lock().unwrap().events.insert(
            format!("osb-{sandbox_id}"),
            lines.iter().map(|line| line.to_string()).collect(),
        );
    }

    /// 让接下来 `count` 次日志 / 事件读取失败。
    pub fn api_errors(&self, count: usize) {
        self.state.lock().unwrap().api_errors = count;
    }

    /// 诊断接口请求日志时各要了多少行。
    pub fn log_requests(&self) -> Vec<(String, i64)> {
        self.state.lock().unwrap().log_requests.clone()
    }

    /// 诊断接口请求事件时各要了多少条。
    pub fn event_requests(&self) -> Vec<(String, u32)> {
        self.state.lock().unwrap().event_requests.clone()
    }

    /// 收到的 `/metrics` 探测次数。
    pub fn metrics_probes(&self) -> usize {
        self.state.lock().unwrap().metrics_probes
    }

    /// 收到的就绪链验令牌探测次数。
    pub fn readiness_probes(&self) -> usize {
        self.state.lock().unwrap().readiness_probes
    }

    /// 接下来的建 Pod 请求都挂起，直到 [`Self::release_creates`]（模拟 K8s API 慢）。
    pub fn hold_creates(&self) {
        self.state.lock().unwrap().held_creates = Some(Arc::new(tokio::sync::Notify::new()));
    }

    /// 放开被 [`Self::hold_creates`] 挂起的建 Pod 请求；还没走到闸门的请求之后直接过，不再等。
    pub fn release_creates(&self) {
        if let Some(gate) = self.state.lock().unwrap().held_creates.take() {
            gate.notify_one();
        }
    }

    /// 收到的 Pod 截止时间下调。
    pub fn deadline_patches(&self) -> Vec<(String, i64)> {
        self.state.lock().unwrap().deadline_patches.clone()
    }

    /// 让接下来 `count` 次下调 Pod 截止时间失败。
    pub fn deadline_patch_errors(&self, count: usize) {
        self.state.lock().unwrap().deadline_patch_errors = count;
    }

    /// 让下调 Pod 截止时间的那一步永远不返回。
    pub fn hang_deadline_patches(&self) {
        self.state.lock().unwrap().hang_deadline_patches = true;
    }

    /// 把某个 Pod 的启动时刻往前提 `seconds` 秒（它在池子里闲置了这么久）。
    pub fn age_pod(&self, sandbox_id: &str, seconds: i64) {
        let name = format!("osb-{sandbox_id}");
        self.state
            .lock()
            .unwrap()
            .pods
            .iter_mut()
            .find(|pod| pod.pod.name == name)
            .expect("pod")
            .started_at_unix -= seconds;
    }

    /// 改某个已经建好的 Pod 的 execd 姿态（闲置期间它变得不健康了）。
    pub fn set_execd(&self, sandbox_id: &str, execd: Execd) {
        let name = format!("osb-{sandbox_id}");
        self.state
            .lock()
            .unwrap()
            .pods
            .iter_mut()
            .find(|pod| pod.pod.name == name)
            .expect("pod")
            .execd = execd;
    }

    /// 某个沙箱还活着的 Pod。
    pub fn pod_of(&self, sandbox_id: &str) -> Option<FakePod> {
        let name = format!("osb-{sandbox_id}");
        self.state
            .lock()
            .unwrap()
            .pods
            .iter()
            .find(|pod| pod.pod.name == name && Self::plan_of(pod) != PodPlan::Vanished)
            .cloned()
    }

    pub fn pod_count(&self) -> usize {
        self.state
            .lock()
            .unwrap()
            .pods
            .iter()
            .filter(|pod| Self::plan_of(pod) != PodPlan::Vanished)
            .count()
    }

    fn plan_of(pod: &FakePod) -> PodPlan {
        pod.timeline
            .iter()
            .rev()
            .find(|(after, _)| pod.created_at.elapsed() >= *after)
            .map(|(_, plan)| *plan)
            .expect("a pod always has a timeline")
    }

    fn status(pod: &FakePod) -> Option<SandboxPodStatus> {
        let (phase, unschedulable) = match Self::plan_of(pod) {
            PodPlan::Vanished => return None,
            PodPlan::Running => ("Running", None),
            PodPlan::Pending => ("Pending", None),
            PodPlan::Unschedulable => (
                "Pending",
                Some("0/1 nodes are available: 1 Insufficient cpu."),
            ),
            PodPlan::Failed => ("Failed", None),
        };
        Some(SandboxPodStatus {
            phase: phase.to_string(),
            pod_ip: (phase == "Running").then(|| pod.ip.clone()),
            pod_uid: Some(format!("uid-{}", pod.pod.name)),
            start_time_unix: Some(pod.started_at_unix),
            unschedulable: unschedulable.map(str::to_string),
        })
    }
}

#[async_trait::async_trait]
impl OpensandboxRuntime for FakeRuntime {
    async fn create_pod(&self, params: &SandboxPodParams) -> Result<(), String> {
        let gate = self.state.lock().unwrap().held_creates.clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }
        let mut state = self.state.lock().unwrap();
        if let Some(error) = &state.create_error {
            return Err(error.clone());
        }
        let SandboxRuntime::ExecD { access_token_hash } = &params.runtime else {
            return Err("opensandbox pods must use the ExecD runtime".to_string());
        };
        state.next_ip += 1;
        let (timeline, execd) = (state.default_timeline.clone(), state.default_execd);
        let ip = format!("10.0.0.{}", state.next_ip);
        state.pods.push(FakePod {
            pod: SandboxPodParams {
                runtime: SandboxRuntime::ExecD {
                    access_token_hash: access_token_hash.clone(),
                },
                ..params.clone()
            },
            created_at: Instant::now(),
            started_at_unix: chrono::Utc::now().timestamp(),
            timeline: if timeline.is_empty() {
                vec![(Duration::ZERO, PodPlan::Running)]
            } else {
                timeline
            },
            execd,
            ip,
        });
        let hook = state.after_create.lock().unwrap().take();
        drop(state);
        if let Some(hook) = hook {
            hook();
        }
        Ok(())
    }

    async fn post(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
        timeout: Duration,
    ) -> Result<u16, String> {
        let mut state = self.state.lock().unwrap();
        state.uploads.push(Upload {
            url: url.to_string(),
            headers: headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            body,
            timeout,
        });
        let status = state.upload_status.unwrap_or(200);
        if state.upload_failures > 0 {
            state.upload_failures -= 1;
            if state.upload_failures == 0 {
                state.upload_status = None;
            }
        }
        Ok(status)
    }

    async fn pod_status(&self, name: &str) -> Result<Option<SandboxPodStatus>, String> {
        let mut state = self.state.lock().unwrap();
        if state.status_errors > 0 {
            state.status_errors -= 1;
            return Err("the server is currently unable to handle the request".to_string());
        }
        Ok(state
            .pods
            .iter()
            .find(|pod| pod.pod.name == name)
            .and_then(Self::status))
    }

    async fn delete_pod(&self, name: &str) -> Result<bool, String> {
        let mut state = self.state.lock().unwrap();
        if state.fail_deletes {
            return Err("forbidden by RBAC".to_string());
        }
        let before = state.pods.len();
        let was_live = state
            .pods
            .iter()
            .find(|pod| pod.pod.name == name)
            .is_some_and(|pod| Self::plan_of(pod) != PodPlan::Vanished);
        state.pods.retain(|pod| pod.pod.name != name);
        let hook = if was_live {
            state.deleted.push(name.to_string());
            state.after_delete.lock().unwrap().take()
        } else {
            None
        };
        drop(state);
        if let Some(hook) = hook {
            hook();
        }
        Ok(before != self.state.lock().unwrap().pods.len())
    }

    /// 与 K8s 同一条规则：运行中 Pod 的 activeDeadlineSeconds 只能往下调。
    async fn patch_pod_deadline(&self, name: &str, seconds: i64) -> Result<(), String> {
        if self.state.lock().unwrap().hang_deadline_patches {
            return std::future::pending().await;
        }
        let mut state = self.state.lock().unwrap();
        let pod = state
            .pods
            .iter()
            .find(|pod| pod.pod.name == name)
            .ok_or_else(|| format!("pods \"{name}\" not found"))?;
        if pod.timeline.last().map(|(_, plan)| *plan) == Some(PodPlan::Vanished) {
            return Err(format!("pods \"{name}\" not found"));
        }
        if state.deadline_patch_errors > 0 {
            state.deadline_patch_errors -= 1;
            return Err("the API server rejected the patch".to_string());
        }
        let current = pod.pod.max_lifetime_seconds;
        if seconds > current {
            return Err(format!(
                "spec.activeDeadlineSeconds: Invalid value: {seconds}: must be less than or equal to the previous value {current}"
            ));
        }
        state.deadline_patches.push((name.to_string(), seconds));
        Ok(())
    }

    async fn pod_logs(&self, name: &str, tail_lines: i64) -> Result<Option<String>, String> {
        let mut state = self.state.lock().unwrap();
        if state.api_errors > 0 {
            state.api_errors -= 1;
            return Err("the server is currently unable to handle the request".to_string());
        }
        state.log_requests.push((name.to_string(), tail_lines));
        let live = state
            .pods
            .iter()
            .any(|pod| pod.pod.name == name && Self::plan_of(pod) != PodPlan::Vanished);
        // Pod 已经不在：真实适配器把 API 的 404 映射成 None。
        if !live {
            return Ok(None);
        }
        let tail = usize::try_from(tail_lines).unwrap_or(0);
        Ok(Some(
            state
                .logs
                .get(name)
                .map(|text| {
                    let lines: Vec<&str> = text.split_inclusive('\n').collect();
                    lines[lines.len().saturating_sub(tail)..].concat()
                })
                .unwrap_or_default(),
        ))
    }

    async fn pod_events(&self, name: &str, limit: u32) -> Result<Vec<String>, String> {
        let mut state = self.state.lock().unwrap();
        if state.api_errors > 0 {
            state.api_errors -= 1;
            return Err("the server is currently unable to handle the request".to_string());
        }
        state.event_requests.push((name.to_string(), limit));
        Ok(state
            .events
            .get(name)
            .map(|lines| lines.iter().take(limit as usize).cloned().collect())
            .unwrap_or_default())
    }

    async fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<u16, String> {
        // http://10.0.0.N:44772/<path>
        let host = url
            .strip_prefix("http://")
            .and_then(|rest| rest.split('/').next())
            .and_then(|authority| authority.rsplit_once(':'))
            .ok_or_else(|| format!("unexpected probe url {url}"))?;
        let pod = {
            let state = self.state.lock().unwrap();
            state
                .pods
                .iter()
                .find(|pod| pod.ip == host.0 && runtime_port(&pod.pod).to_string() == host.1)
                .cloned()
        }
        .ok_or_else(|| "connection refused".to_string())?;
        if Self::plan_of(&pod) == PodPlan::Vanished {
            return Err("connection refused".to_string());
        }
        {
            let mut state = self.state.lock().unwrap();
            if url.ends_with("/metrics") {
                state.metrics_probes += 1;
            }
            if url.ends_with("/files/info?path=/") {
                state.readiness_probes += 1;
            }
            if state.probe_errors > 0 {
                state.probe_errors -= 1;
                return Err("connection reset by peer".to_string());
            }
        }
        let SandboxRuntime::ExecD { access_token_hash } = pod.pod.runtime else {
            return Err("not an execd pod".to_string());
        };
        match pod.execd {
            Execd::Silent => Err("connection refused".to_string()),
            Execd::Ready | Execd::NoAuth | Execd::RejectsAll if url.ends_with("/ping") => Ok(200),
            Execd::NoAuth => Ok(200),
            Execd::RejectsAll => Ok(401),
            Execd::Ready => {
                let presented = headers
                    .iter()
                    .find(|(name, _)| *name == "X-EXECD-ACCESS-TOKEN")
                    .map(|(_, value)| *value);
                // 与 execd 的校验子一致：Pod 里只有摘要，出示的明文按摘要比对。
                Ok(
                    if presented.is_some_and(|token| sha256_hex(token) == access_token_hash) {
                        200
                    } else {
                        401
                    },
                )
            }
        }
    }
}

/// execd 在这个 Pod 里监听的端口（Pod 参数里带着）。
fn runtime_port(params: &SandboxPodParams) -> i32 {
    match params.runtime {
        SandboxRuntime::ExecD { .. } => 44772,
        SandboxRuntime::EnvD { port } => port,
    }
}
