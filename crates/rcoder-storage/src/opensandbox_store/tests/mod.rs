//! OpenSandbox 存储的 PG 用例。
//!
//! 需要可破坏的 PG（`RCODER_PG_TEST_DSN`）；未设置时跳过，CI 的 postgres service 下真跑。
//! 每个用例一套私有 schema，可并发、可反复跑。

use std::collections::BTreeMap;

use shared_types::sandbox::{
    OpensandboxApiKeyRecord, OpensandboxInstanceRecord, OpensandboxInstanceState, OpensandboxStore,
    OpensandboxTemplateSpec, SandboxStoreError,
};

use super::PgOpensandboxStore;
use crate::db::schema::Component;
use crate::pg::test_support;

mod ledger;
mod template_seed;
mod warm_pool;

const NOW: i64 = 1_700_000_000_000_000;

/// 建一个私有 schema 并返回它的名字。名字带用例标签：同一用例上次运行失败时
/// 没走到清理，留下的 schema 这次先清掉，免得在共享的测试库里越积越多。
/// nextest 每个用例一个进程，同一用例不会和自己并发，所以按标签清是安全的——前提是
/// 只清自己标签的：模式锚定到"标签 + 恰好 32 位十六进制"，标签 `a_b` 不会把并发用例的
/// `a_b_c_…` 当成自己的残留删掉（删掉的话，对方初始化到一半就没了 schema）。
async fn fresh_schema(dsn: &str, label: &str) -> String {
    // 标签是测试代码里的字面量：只许小写字母、数字、下划线，直接拼进 SQL。
    assert!(
        label
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
        "invalid schema label {label:?}"
    );
    let prefix = format!("opensandbox_store_{label}_");
    // 名字必须原样放得下：PG 把超过 63 字节的标识符悄悄截断（只有一条 NOTICE），
    // 截断后的名字与下面的模式对不上，残留就永远清不掉了。
    assert!(
        prefix.len() + 32 <= 63,
        "schema label {label:?} is too long for the schema name"
    );
    let mut admin = toasty::Db::builder().connect(dsn).await.unwrap();
    // 查系统表有两处驱动做不了类型推断，都要绕开：模式的绑定参数，以及 `nspname` 的 `name` 类型（转成 text）。
    let stale = toasty::sql::query(format!(
        "SELECT nspname::text FROM pg_namespace WHERE nspname::text ~ '^{prefix}[0-9a-f]{{32}}$'"
    ))
    .exec(&mut admin)
    .await
    .unwrap();
    for value in stale {
        let toasty_core::stmt::Value::Record(record) = value else {
            panic!("unexpected schema row");
        };
        let [toasty_core::stmt::Value::String(schema)] = record.fields.as_slice() else {
            panic!("unexpected schema row");
        };
        drop(
            toasty::sql::statement(format!("DROP SCHEMA {schema} CASCADE"))
                .exec(&mut admin)
                .await,
        );
    }
    let schema = format!("{prefix}{}", uuid::Uuid::new_v4().simple());
    toasty::sql::statement(format!("CREATE SCHEMA {schema}"))
        .exec(&mut admin)
        .await
        .unwrap();
    schema
}

async fn drop_schema(dsn: &str, schema: String) {
    let mut admin = toasty::Db::builder().connect(dsn).await.unwrap();
    drop(
        toasty::sql::statement(format!("DROP SCHEMA {schema} CASCADE"))
            .exec(&mut admin)
            .await,
    );
}

struct Fixture {
    store: PgOpensandboxStore,
    dsn: String,
    schema: String,
}

impl Fixture {
    /// `label` 用用例名：这个用例上次失败留下的 schema 会先被清掉。
    async fn new(dsn: &str, label: &str) -> Self {
        let schema = fresh_schema(dsn, label).await;
        let store = PgOpensandboxStore::connect(&scoped_config(dsn, &schema))
            .await
            .unwrap();
        Self {
            store,
            dsn: dsn.to_string(),
            schema,
        }
    }

    /// 清掉本次的私有 schema（尽力而为；失败不影响断言结论）。
    async fn cleanup(self) {
        drop_schema(&self.dsn, self.schema).await;
    }

    fn spec(template_id: &str, revision: i64, image: &str) -> OpensandboxTemplateSpec {
        OpensandboxTemplateSpec {
            template_id: template_id.to_string(),
            revision,
            image: image.to_string(),
            image_digest: None,
            execd_port: 44772,
            runtime_class: None,
            default_cpu_millicores: 1000,
            default_memory_mib: 2048,
            max_cpu_millicores: 4000,
            max_memory_mib: 8192,
            ttl_max_seconds: 3600,
        }
    }

    fn key(key_id: &str, secret: &str) -> OpensandboxApiKeyRecord {
        OpensandboxApiKeyRecord {
            key_id: key_id.to_string(),
            tenant_id: "tenant-a".to_string(),
            public_prefix: secret.chars().take(8).collect(),
            key_hash: secret.to_string(),
            created_at_us: NOW,
        }
    }

    /// 先落好一把 key 和一个模板，供实例用例使用。
    async fn seeded(dsn: &str, label: &str) -> Self {
        let fixture = Self::new(dsn, label).await;
        fixture
            .store
            .seed_api_key(&Self::key("key-1", "hash-of-secret"))
            .await
            .unwrap();
        fixture
            .store
            .seed_template(&Self::spec("osb-base", 1, "image:v1"), true)
            .await
            .unwrap();
        fixture
    }

    fn instance(sandbox_id: &str, tenant_id: &str) -> OpensandboxInstanceRecord {
        OpensandboxInstanceRecord {
            sandbox_id: sandbox_id.to_string(),
            tenant_id: tenant_id.to_string(),
            key_id: Some("key-1".to_string()),
            template_id: "osb-base".to_string(),
            template_revision: 1,
            image: "image:v1".to_string(),
            image_digest: None,
            runtime_class: None,
            cpu_millicores: 1000,
            memory_mib: 2048,
            execd_port: 44772,
            desired_state: OpensandboxInstanceState::Pending,
            instance_revision: 1,
            namespace: "nuwax-e2b".to_string(),
            pod_name: format!("osb-{sandbox_id}"),
            pod_uid: None,
            execd_token_hash: "token-hash".to_string(),
            encrypted_execd_token: Some("ciphertext".to_string()),
            revoke_generation: 1,
            env: vec![("K".to_string(), "V".to_string())],
            metadata: [("team".to_string(), "core".to_string())]
                .into_iter()
                .collect(),
            failure_reason: None,
            created_at_us: NOW,
            updated_at_us: NOW,
            ready_at_us: None,
            expires_at_us: None,
            hard_deadline_us: Some(NOW + 3_600_000_000),
            create_deadline_us: NOW + 25_000_000,
            terminated_at_us: None,
        }
    }

    async fn state(&self, sandbox_id: &str) -> OpensandboxInstanceRecord {
        self.store
            .get_instance(sandbox_id)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("instance {sandbox_id} missing"))
    }

    async fn insert_running(&self, sandbox_id: &str, tenant_id: &str) -> OpensandboxInstanceRecord {
        self.store
            .insert_instance(&Self::instance(sandbox_id, tenant_id))
            .await
            .unwrap();
        self.store
            .mark_running(sandbox_id, 1, Some("uid-1"), NOW + 1, NOW + 600_000_000)
            .await
            .unwrap()
    }
}

/// 私有 schema 上的连接配置：靠 `search_path` 隔离（账本与表都按 current_schema() 管理）。
fn scoped_config(dsn: &str, schema: &str) -> crate::config::PostgresConfig {
    let separator = if dsn.contains('?') { '&' } else { '?' };
    crate::config::PostgresConfig {
        url: Some(format!("{dsn}{separator}options=-csearch_path%3D{schema}")),
        ..Default::default()
    }
}

async fn active_ids(fixture: &Fixture, tenant_id: &str) -> Vec<String> {
    fixture
        .store
        .list_tenant_active(tenant_id)
        .await
        .unwrap()
        .into_iter()
        .map(|record| record.sandbox_id)
        .collect()
}

/// 某个 schema 的 ledger 里登记了哪些行，写成 `组件:版本`，按组件、版本排序。
async fn ledger_rows(dsn: &str, schema: &str) -> Vec<String> {
    let mut db = toasty::Db::builder()
        .connect(&scoped_config(dsn, schema).url.unwrap())
        .await
        .unwrap();
    toasty::sql::query(
        "SELECT component || ':' || CAST(version AS TEXT) FROM rcoder_schema_migrations ORDER BY component, version",
    )
    .exec(&mut db)
    .await
    .unwrap()
    .into_iter()
    .map(|value| match value {
        toasty_core::stmt::Value::Record(record) => match record.fields.as_slice() {
            [toasty_core::stmt::Value::String(row)] => row.clone(),
            other => panic!("unexpected ledger row: {other:?}"),
        },
        other => panic!("unexpected ledger row: {other:?}"),
    })
    .collect()
}

fn assert_conflict<T: std::fmt::Debug>(result: Result<T, SandboxStoreError>, what: &str) {
    match result {
        Err(SandboxStoreError::Conflict(_)) => {}
        other => panic!("{what}: 应当是 CAS 冲突，实际 {other:?}"),
    }
}

/// 轮换生效：同一个 `key_id` 换 secret 后，旧 secret 失效、新 secret 可用。
#[tokio::test]
async fn api_key_seed_is_idempotent_and_rotation_takes_effect() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let fixture = Fixture::new(&dsn, "api_key_seed").await;
    fixture
        .store
        .seed_api_key(&Fixture::key("key-1", "old-hash"))
        .await
        .unwrap();
    fixture
        .store
        .seed_api_key(&Fixture::key("key-1", "old-hash"))
        .await
        .unwrap();
    assert!(
        fixture
            .store
            .find_api_key_by_hash("old-hash")
            .await
            .unwrap()
            .is_some()
    );

    fixture
        .store
        .seed_api_key(&Fixture::key("key-1", "new-hash"))
        .await
        .unwrap();
    assert!(
        fixture
            .store
            .find_api_key_by_hash("new-hash")
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        fixture
            .store
            .find_api_key_by_hash("old-hash")
            .await
            .unwrap()
            .is_none(),
        "换掉 secret 之后旧 secret 必须立刻失效"
    );
    assert!(
        fixture
            .store
            .find_api_key_by_hash("never-seeded")
            .await
            .unwrap()
            .is_none()
    );
    fixture.cleanup().await;
}

/// 状态机每一步都是 CAS：过期版本号、重复转移、跳跃都被拒；撤销让代次 +1 并把到期时间置 0。
#[tokio::test]
async fn instance_lifecycle_is_cas_guarded() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let fixture = Fixture::seeded(&dsn, "lifecycle").await;
    let inserted = fixture
        .store
        .insert_instance(&Fixture::instance("sbx1", "tenant-a"))
        .await
        .unwrap();
    assert_eq!(inserted.desired_state, OpensandboxInstanceState::Pending);
    assert_eq!(inserted.instance_revision, 1);
    assert_eq!(inserted.revoke_generation, 1);
    assert_eq!(inserted.env, vec![("K".to_string(), "V".to_string())]);
    assert_eq!(inserted.metadata["team"], "core");

    // 还没就绪不能续期、不能撤销
    assert_conflict(
        fixture.store.set_expires("sbx1", 1, NOW + 5).await,
        "pending 续期",
    );

    let running = fixture
        .store
        .mark_running("sbx1", 1, Some("uid-1"), NOW + 1, NOW + 600_000_000)
        .await
        .unwrap();
    assert_eq!(running.desired_state, OpensandboxInstanceState::Running);
    assert_eq!(running.instance_revision, 2);
    assert_eq!(running.pod_uid.as_deref(), Some("uid-1"));
    assert_eq!(running.expires_at_us, Some(NOW + 600_000_000));
    assert_conflict(
        fixture.store.mark_running("sbx1", 1, None, NOW, NOW).await,
        "重复进入 Running",
    );

    // 续期：只能带最新版本号
    assert_conflict(
        fixture.store.set_expires("sbx1", 1, NOW + 7).await,
        "过期版本号续期",
    );
    let renewed = fixture
        .store
        .set_expires("sbx1", 2, NOW + 1_200_000_000)
        .await
        .unwrap();
    assert_eq!(
        (renewed.instance_revision, renewed.expires_at_us),
        (3, Some(NOW + 1_200_000_000))
    );

    // 撤销：代次 +1、到期时间置 0、状态 Stopping；用户销毁不带原因
    let revoked = fixture.store.revoke("sbx1", 3, None).await.unwrap();
    assert_eq!(revoked.desired_state, OpensandboxInstanceState::Stopping);
    assert_eq!(revoked.revoke_generation, 2);
    assert_eq!(revoked.expires_at_us, Some(0));
    assert_eq!(revoked.instance_revision, 4);
    assert_eq!(revoked.failure_reason, None);
    assert_conflict(fixture.store.revoke("sbx1", 4, None).await, "重复撤销");
    assert_conflict(
        fixture.store.set_expires("sbx1", 4, NOW + 9).await,
        "撤销后续期",
    );

    // 终态化：只在非终态上生效一次
    let terminated = fixture
        .store
        .finish("sbx1", 4, OpensandboxInstanceState::Terminated, None)
        .await
        .unwrap();
    assert_eq!(
        terminated.desired_state,
        OpensandboxInstanceState::Terminated
    );
    assert_eq!(terminated.instance_revision, 5);
    assert!(terminated.terminated_at_us.is_some());
    assert_eq!(terminated.revoke_generation, 2, "终态化不再动撤销代次");
    assert_conflict(
        fixture
            .store
            .finish("sbx1", 5, OpensandboxInstanceState::Failed, Some("late"))
            .await,
        "终态行重复 finish",
    );
    assert_eq!(
        fixture.state("sbx1").await.desired_state,
        OpensandboxInstanceState::Terminated
    );
    fixture.cleanup().await;
}

/// metadata 整体替换（合并补丁的落库）：CAS，仅 Running，版本号 +1。
#[tokio::test]
async fn metadata_replacement_is_cas_guarded_and_only_for_running_rows() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let fixture = Fixture::seeded(&dsn, "metadata").await;
    let inserted = fixture
        .store
        .insert_instance(&Fixture::instance("sbx1", "tenant-a"))
        .await
        .unwrap();
    let metadata = BTreeMap::from([("project".to_string(), "new".to_string())]);

    // 创建中：不收
    assert_conflict(
        fixture
            .store
            .replace_metadata("sbx1", inserted.instance_revision, &metadata)
            .await,
        "创建中改元数据",
    );
    assert_eq!(fixture.state("sbx1").await.metadata["team"], "core");

    fixture
        .store
        .mark_running(
            "sbx1",
            inserted.instance_revision,
            Some("uid-1"),
            NOW + 1,
            NOW + 600_000_000,
        )
        .await
        .unwrap();
    let running = fixture.state("sbx1").await;

    let updated = fixture
        .store
        .replace_metadata("sbx1", running.instance_revision, &metadata)
        .await
        .unwrap();
    assert_eq!(
        updated.metadata, metadata,
        "整体替换：team 没了，只剩 project"
    );
    assert_eq!(updated.instance_revision, running.instance_revision + 1);

    // 过期版本号：冲突，行不动
    assert_conflict(
        fixture
            .store
            .replace_metadata("sbx1", running.instance_revision, &BTreeMap::new())
            .await,
        "过期版本号",
    );
    assert_eq!(fixture.state("sbx1").await.metadata, metadata);

    // 清空也是一次合法替换
    let cleared = fixture
        .store
        .replace_metadata("sbx1", updated.instance_revision, &BTreeMap::new())
        .await
        .unwrap();
    assert!(cleared.metadata.is_empty());

    // 撤销之后不再收
    let revoked = fixture
        .store
        .revoke("sbx1", cleared.instance_revision, None)
        .await
        .unwrap();
    assert_conflict(
        fixture
            .store
            .replace_metadata("sbx1", revoked.instance_revision, &metadata)
            .await,
        "撤销后改元数据",
    );
    assert!(fixture.state("sbx1").await.metadata.is_empty());
    fixture.cleanup().await;
}

#[tokio::test]
async fn finish_rejects_non_terminal_targets() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let fixture = Fixture::seeded(&dsn, "finish_guard").await;
    fixture
        .store
        .insert_instance(&Fixture::instance("sbx1", "tenant-a"))
        .await
        .unwrap();
    let result = fixture
        .store
        .finish("sbx1", 1, OpensandboxInstanceState::Running, None)
        .await;
    assert!(
        matches!(result, Err(SandboxStoreError::InvalidOperation(_))),
        "终态化只能指向 Terminated / Failed，实际 {result:?}"
    );
    assert_eq!(
        fixture.state("sbx1").await.desired_state,
        OpensandboxInstanceState::Pending
    );
    fixture.cleanup().await;
}

/// 创建失败也可以从 Pending 直接终态化，并保留失败原因。
#[tokio::test]
async fn a_pending_instance_can_fail_with_a_reason() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let fixture = Fixture::seeded(&dsn, "pending_fail").await;
    fixture
        .store
        .insert_instance(&Fixture::instance("sbx1", "tenant-a"))
        .await
        .unwrap();
    let failed = fixture
        .store
        .finish(
            "sbx1",
            1,
            OpensandboxInstanceState::Failed,
            Some("unschedulable"),
        )
        .await
        .unwrap();
    assert_eq!(failed.desired_state, OpensandboxInstanceState::Failed);
    assert_eq!(failed.failure_reason.as_deref(), Some("unschedulable"));
    assert!(
        active_ids(&fixture, "tenant-a").await.is_empty(),
        "终态实例不进租户的活跃列表"
    );
    fixture.cleanup().await;
}

/// 租户的活跃列表按租户分、只含非终态、按创建时间倒序；非终态扫描横跨所有租户。
#[tokio::test]
async fn lists_separate_active_from_terminal_and_tenant_from_tenant() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let fixture = Fixture::seeded(&dsn, "lists").await;
    fixture.insert_running("older", "tenant-a").await;
    let mut newer = Fixture::instance("newer", "tenant-a");
    newer.created_at_us = NOW + 5_000_000;
    fixture.store.insert_instance(&newer).await.unwrap();
    fixture.insert_running("for-b", "tenant-b").await;
    fixture.insert_running("gone", "tenant-a").await;
    fixture.store.revoke("gone", 2, None).await.unwrap();
    fixture
        .store
        .finish("gone", 3, OpensandboxInstanceState::Terminated, None)
        .await
        .unwrap();

    let active_a: Vec<String> = fixture
        .store
        .list_tenant_active("tenant-a")
        .await
        .unwrap()
        .into_iter()
        .map(|record| record.sandbox_id)
        .collect();
    assert_eq!(active_a, ["newer", "older"], "倒序，且不含已销毁的");
    assert_eq!(
        fixture
            .store
            .list_tenant_active("tenant-b")
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        fixture
            .store
            .list_tenant_active("tenant-none")
            .await
            .unwrap()
            .is_empty()
    );

    let mut non_terminal: Vec<String> = fixture
        .store
        .list_non_terminal()
        .await
        .unwrap()
        .into_iter()
        .map(|record| record.sandbox_id)
        .collect();
    non_terminal.sort();
    assert_eq!(non_terminal, ["for-b", "newer", "older"]);
    fixture.cleanup().await;
}

/// 按启用过 E2B 时的做法，给一个私有 schema 装上已下线的 `sandbox` 基线：表和 ledger 行都在。
async fn schema_with_the_retired_sandbox_baseline(dsn: &str, label: &str) -> String {
    let schema = fresh_schema(dsn, label).await;
    let owner = crate::db::postgres::open(&scoped_config(dsn, &schema), vec![Component::Sandbox])
        .await
        .unwrap();
    owner.shutdown().await.unwrap();
    schema
}

/// E2B 门面的代码已经删掉，启用过它的主库里却还留着 `sandbox` 组件的 ledger 行和表。
/// 之后的 rcoder 接到这样的库上必须照常通过 schema 校验——不认识这个组件，启动就会被拒——
/// 并且照常补上自己的迁移，不动那一行。
#[tokio::test]
async fn the_main_service_opens_a_database_that_still_records_the_retired_sandbox_component() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let schema = schema_with_the_retired_sandbox_baseline(&dsn, "retired_main").await;

    let owner = crate::db::postgres::open(&scoped_config(&dsn, &schema), vec![Component::Project])
        .await
        .unwrap();
    owner.shutdown().await.unwrap();

    assert_eq!(
        ledger_rows(&dsn, &schema).await,
        ["project:1", "project:2", "project:3", "sandbox:1"]
    );
    drop_schema(&dsn, schema).await;
}

/// 同一个约束落在 OpenSandbox 的存储上：同一个 schema 里有已下线组件的 ledger 行时照常打开、照常读写。
#[tokio::test]
async fn the_opensandbox_store_opens_a_schema_that_still_records_the_retired_sandbox_component() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let schema = schema_with_the_retired_sandbox_baseline(&dsn, "retired_osb").await;
    let fixture = Fixture {
        store: PgOpensandboxStore::connect(&scoped_config(&dsn, &schema))
            .await
            .unwrap(),
        dsn: dsn.to_string(),
        schema: schema.clone(),
    };

    fixture
        .store
        .seed_template(&Fixture::spec("osb-base", 1, "image:v1"), true)
        .await
        .unwrap();
    assert_eq!(fixture.store.list_templates().await.unwrap().len(), 1);
    assert_eq!(
        ledger_rows(&dsn, &schema).await,
        ["opensandbox:1", "sandbox:1"]
    );
    fixture.cleanup().await;
}

/// 创建途中的实例被放弃：Pending 也能撤销，原因留在行上，回收器据此落 Failed。
#[tokio::test]
async fn a_pending_instance_can_be_revoked_with_a_failure_reason() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let fixture = Fixture::seeded(&dsn, "pend_revoke").await;
    fixture
        .store
        .insert_instance(&Fixture::instance("sbx1", "tenant-a"))
        .await
        .unwrap();
    let revoked = fixture
        .store
        .revoke("sbx1", 1, Some("creation exceeded its budget"))
        .await
        .unwrap();
    assert_eq!(revoked.desired_state, OpensandboxInstanceState::Stopping);
    assert_eq!(revoked.revoke_generation, 2);
    assert_eq!(revoked.expires_at_us, Some(0));
    assert_eq!(
        revoked.failure_reason.as_deref(),
        Some("creation exceeded its budget")
    );
    let failed = fixture
        .store
        .finish(
            "sbx1",
            2,
            OpensandboxInstanceState::Failed,
            revoked.failure_reason.as_deref(),
        )
        .await
        .unwrap();
    assert_eq!(failed.desired_state, OpensandboxInstanceState::Failed);
    assert_eq!(
        failed.failure_reason.as_deref(),
        Some("creation exceeded its budget")
    );
    fixture.cleanup().await;
}
