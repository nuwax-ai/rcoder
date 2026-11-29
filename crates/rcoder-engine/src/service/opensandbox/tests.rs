//! 核心的用例：存储与运行时都换成替身，create 的预算、失败分类、凭据、回收都不需要集群。
//!
//! 替身只模拟核心依赖的那几件事：CAS 语义的状态机、Pod 从创建到运行的几种走向、
//! execd 的三种姿态（鉴权正常 / 不应答 / 不校验令牌）。

mod config_tests;
mod create_tests;
mod dataplane_tests;
mod lifecycle_tests;
mod reaper_tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use docker_manager::runtime::k8s_sandbox::{SandboxPodParams, SandboxPodStatus, SandboxRuntime};
use shared_types::sandbox::{
    OpensandboxApiKeyRecord, OpensandboxControl, OpensandboxCreateRequest, OpensandboxDataPlane,
    OpensandboxError, OpensandboxInstanceRecord, OpensandboxInstanceState, OpensandboxRoute,
    OpensandboxStore, OpensandboxTarget, OpensandboxTemplateSpec, SandboxPrincipal,
    SandboxStoreError, sha256_hex,
};

use super::{OpensandboxManager, runtime::OpensandboxRuntime};
use crate::config::{
    OpensandboxApiKeySeed, OpensandboxCredentialKeySeed, OpensandboxSandboxConfig,
    OpensandboxTemplateSeed,
};
use crate::service::sandbox_token_cipher::SandboxTokenCipher;

const TOKEN_KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const SIGNING_KEY: &str = "signing-key-one-that-is-long-enough-0123456789";
pub(super) const IMAGE: &str = "registry.example/opensandbox-sandbox:v1";

pub(super) struct Harness {
    pub manager: Arc<OpensandboxManager>,
    pub store: Arc<MemoryStore>,
    pub runtime: Arc<FakeRuntime>,
    cipher: SandboxTokenCipher,
    /// tenant-a 的 key。
    pub principal: SandboxPrincipal,
    /// tenant-b 的 key。
    pub stranger: SandboxPrincipal,
}

impl Harness {
    /// 一份合法的配置：预算与宽限由用例定，其余取用例里的固定值。
    pub fn config(
        create_budget_seconds: u64,
        unschedulable_grace_seconds: u64,
    ) -> OpensandboxSandboxConfig {
        OpensandboxSandboxConfig {
            enabled: true,
            endpoint_authority: "rcoder.example:8087".to_string(),
            create_budget_seconds,
            unschedulable_grace_seconds,
            token_key_hex: TOKEN_KEY.into(),
            credential_keys: vec![OpensandboxCredentialKeySeed {
                key_id: "k1".to_string(),
                secret: SIGNING_KEY.into(),
            }],
            active_credential_key_id: "k1".to_string(),
            api_keys: vec![
                key("key-1", "tenant-a", "secret-a"),
                key("key-2", "tenant-b", "secret-b"),
            ],
            templates: vec![template("osb-base", true), template("osb-off", false)],
            ..Default::default()
        }
    }

    pub async fn new(create_budget_seconds: u64, unschedulable_grace_seconds: u64) -> Self {
        Self::with_config(Self::config(
            create_budget_seconds,
            unschedulable_grace_seconds,
        ))
        .await
    }

    pub async fn with_config(config: OpensandboxSandboxConfig) -> Self {
        let store = Arc::new(MemoryStore::default());
        let runtime = Arc::new(FakeRuntime::default());
        let manager =
            OpensandboxManager::new(store.clone(), runtime.clone(), &config).expect("valid config");
        manager.seed_registry(&config).await.expect("seed");
        Self {
            manager: Arc::new(manager),
            store,
            runtime,
            cipher: SandboxTokenCipher::new(TOKEN_KEY, "test").expect("token key"),
            principal: SandboxPrincipal::new("tenant-a", "key-1"),
            stranger: SandboxPrincipal::new("tenant-b", "key-2"),
        }
    }

    /// 同一份存储与运行时、换一份配置再组装一个管理器（用例里对照改过的配置项）。
    pub fn reassemble(&self, config: &OpensandboxSandboxConfig) -> OpensandboxManager {
        OpensandboxManager::new(self.store.clone(), self.runtime.clone(), config)
            .expect("valid config")
    }

    pub fn request(template_id: &str) -> OpensandboxCreateRequest {
        OpensandboxCreateRequest {
            template_id: template_id.to_string(),
            timeout_seconds: Some(600),
            cpu_millicores: None,
            memory_mib: None,
            env: [("K".to_string(), "V".to_string())].into_iter().collect(),
            metadata: [("team".to_string(), "core".to_string())]
                .into_iter()
                .collect(),
        }
    }

    pub async fn create(
        &self,
        request: OpensandboxCreateRequest,
    ) -> Result<String, OpensandboxError> {
        self.manager
            .create(&self.principal, request)
            .await
            .map(|view| view.id)
    }

    pub async fn create_ok(&self) -> String {
        self.create(Self::request("osb-base"))
            .await
            .expect("create succeeds")
    }

    /// 不经过 create，直接造一个 Running 实例和它的 Pod（给续期 / 销毁 / 数据面的用例用）。
    pub async fn running(
        &self,
        sandbox_id: &str,
        tenant: &str,
        key_id: &str,
    ) -> OpensandboxInstanceRecord {
        let execd_token = format!("token-{sandbox_id}");
        let pod_name = format!("osb-{sandbox_id}");
        self.runtime
            .create_pod(&pod_params(&pod_name, &execd_token))
            .await
            .expect("fake pod");
        let now = chrono::Utc::now().timestamp_micros();
        self.store
            .insert_instance(&OpensandboxInstanceRecord {
                sandbox_id: sandbox_id.to_string(),
                tenant_id: tenant.to_string(),
                key_id: key_id.to_string(),
                pod_name,
                execd_token_hash: sha256_hex(&execd_token),
                encrypted_execd_token: Some(self.cipher.encrypt(&execd_token).expect("encrypt")),
                env: vec![("K".to_string(), "V".to_string())],
                hard_deadline_us: Some(now + 3_600_000_000),
                ..instance(sandbox_id, tenant, key_id)
            })
            .await
            .expect("insert");
        self.store
            .mark_running(sandbox_id, 1, Some("uid-1"), now, now + 600_000_000)
            .await
            .expect("running");
        self.row(sandbox_id).await
    }

    /// 直接落一个 Pending 行和它的 Pod（模拟创建方还在预算内）。
    pub async fn pending(&self, sandbox_id: &str) -> OpensandboxInstanceRecord {
        let pod_name = format!("osb-{sandbox_id}");
        self.runtime
            .create_pod(&pod_params(&pod_name, "token"))
            .await
            .expect("fake pod");
        self.store
            .insert_instance(&OpensandboxInstanceRecord {
                pod_name,
                ..instance(sandbox_id, "tenant-a", "key-1")
            })
            .await
            .expect("insert");
        self.row(sandbox_id).await
    }

    pub async fn row(&self, sandbox_id: &str) -> OpensandboxInstanceRecord {
        self.store
            .get_instance(sandbox_id)
            .await
            .unwrap()
            .expect("row exists")
    }

    /// 存储里只有一行时取它（终态的也算）。
    pub async fn row_of_only(&self) -> OpensandboxInstanceRecord {
        let rows = self.store.all_rows();
        assert_eq!(
            rows.len(),
            1,
            "exactly one instance is expected, got {rows:?}"
        );
        rows.into_iter().next().unwrap()
    }

    /// 对 Running 实例签发的 44772 端口代理凭据。
    pub async fn credential(&self, sandbox_id: &str, port: u16) -> String {
        self.manager
            .endpoint(&self.principal, sandbox_id, port)
            .await
            .expect("endpoint")
            .credential
    }

    pub async fn authorize(
        &self,
        sandbox_id: &str,
        port: u16,
        credential: &str,
    ) -> Result<OpensandboxTarget, OpensandboxError> {
        self.manager
            .authorize(OpensandboxRoute { sandbox_id, port }, credential)
            .await
    }
}

fn key(key_id: &str, tenant_id: &str, secret: &str) -> OpensandboxApiKeySeed {
    OpensandboxApiKeySeed {
        key_id: key_id.to_string(),
        tenant_id: tenant_id.to_string(),
        secret: secret.into(),
    }
}

fn template(template_id: &str, enabled: bool) -> OpensandboxTemplateSeed {
    OpensandboxTemplateSeed {
        template_id: template_id.to_string(),
        image: IMAGE.to_string(),
        enabled,
        ..Default::default()
    }
}

fn instance(sandbox_id: &str, tenant: &str, key_id: &str) -> OpensandboxInstanceRecord {
    let now = chrono::Utc::now().timestamp_micros();
    OpensandboxInstanceRecord {
        sandbox_id: sandbox_id.to_string(),
        tenant_id: tenant.to_string(),
        key_id: key_id.to_string(),
        template_id: "osb-base".to_string(),
        template_revision: 1,
        image: IMAGE.to_string(),
        image_digest: None,
        runtime_class: None,
        cpu_millicores: 1000,
        memory_mib: 2048,
        execd_port: 44772,
        desired_state: OpensandboxInstanceState::Pending,
        instance_revision: 1,
        namespace: "nuwax-e2b".to_string(),
        pod_name: String::new(),
        pod_uid: None,
        execd_token_hash: String::new(),
        encrypted_execd_token: None,
        revoke_generation: 1,
        env: Vec::new(),
        metadata: Default::default(),
        failure_reason: None,
        created_at_us: now,
        updated_at_us: now,
        ready_at_us: None,
        expires_at_us: None,
        hard_deadline_us: None,
        create_deadline_us: now + 25_000_000,
        terminated_at_us: None,
    }
}

fn pod_params(pod_name: &str, execd_token: &str) -> SandboxPodParams {
    SandboxPodParams {
        name: pod_name.to_string(),
        image: IMAGE.to_string(),
        runtime_class: None,
        cpu_millicores: 1000,
        memory_mib: 2048,
        runtime: SandboxRuntime::ExecD {
            access_token_hash: sha256_hex(execd_token),
        },
        max_lifetime_seconds: 3_600,
        env: Vec::new(),
        volume_mounts: Vec::new(),
    }
}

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

    /// CAS 之前的并发写：抬版本号，或者直接把行终结。
    fn write_before_cas(
        &self,
        rows: &mut BTreeMap<String, OpensandboxInstanceRecord>,
        sandbox_id: &str,
    ) {
        let mut before_cas = self.before_cas.lock().unwrap();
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
            OpensandboxInstanceState::Pending | OpensandboxInstanceState::Running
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
    /// /ping 200；/metrics 只认自己的令牌，错的 401。
    #[default]
    Ready,
    /// 端口上没人应答。
    Silent,
    /// /metrics 对任何令牌都 200——鉴权没生效。
    NoAuth,
    /// /ping 正常，/metrics 对任何令牌都 401——execd 读到的令牌不是发给它的那个。
    RejectsAll,
}

/// 运行时替身收到的一次 POST。
#[derive(Debug, Clone)]
pub struct Upload {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct FakePod {
    pub pod: SandboxPodParams,
    pub created_at: Instant,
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

    pub fn uploads(&self) -> Vec<Upload> {
        self.state.lock().unwrap().uploads.clone()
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
            start_time_unix: Some(1),
            unschedulable: unschedulable.map(str::to_string),
        })
    }
}

#[async_trait::async_trait]
impl OpensandboxRuntime for FakeRuntime {
    async fn create_pod(&self, params: &SandboxPodParams) -> Result<(), String> {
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
            timeline: if timeline.is_empty() {
                vec![(Duration::ZERO, PodPlan::Running)]
            } else {
                timeline
            },
            execd,
            ip,
        });
        Ok(())
    }

    async fn post(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Result<u16, String> {
        let mut state = self.state.lock().unwrap();
        state.uploads.push(Upload {
            url: url.to_string(),
            headers: headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            body,
        });
        Ok(state.upload_status.unwrap_or(200))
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
        if was_live {
            state.deleted.push(name.to_string());
        }
        Ok(before != state.pods.len())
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
