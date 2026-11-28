//! P0 演练（`#[ignore]`，需要 `RCODER_PG_TEST_DSN` 指向可丢弃的超级用户 PG）。
//!
//! 问题：OpenSandbox 门面的存储放在哪里，才不会影响存量 E2B（Sandbox 组件）的 schema？
//! 候选是"独立数据库"或"同库独立 schema"。这里用**现有代码的真实路径**验证两者：
//! `PgSandboxStore::connect` → `db::postgres::open` → `schema::initialize`。
//! 机制上 Sandbox 组件与将来的 OpenSandbox 组件是同一种东西（一个带自己 DDL 的组件），
//! 所以拿 Sandbox 充当"新组件"做等价演练。
//!
//! 运行（nextest 的 `test(…)` 是精确匹配，按二进制过滤）：
//! RCODER_PG_TEST_DSN=postgres://… cargo nextest run -p rcoder-storage --features pg \
//!         -E 'binary(osb_isolation_rehearsal)' --run-ignored ignored-only
//!
//! 对象命名：`legacy<uuid>` / `fresh<uuid>` / `shared<uuid>`（schema）与 `osb<uuid>`（数据库）
//! 为本文件专用；每个用例开头先清掉上次运行失败可能留下的同名前缀对象。
//! 这个 PG 可能同时被别的测试使用，所以不做"全库清单不变"这类有竞争的断言。
//!
//! 用到的 `PgSandboxStore` / `PostgresConfig` / `tokio_postgres` 都在 `pg` feature 之后，
//! 所以整个文件随 feature 编译：不开 `pg` 时（CI 的默认 feature 腿）是一个空的测试二进制。
#![cfg(feature = "pg")]

use rcoder_storage::config::PostgresConfig;
use rcoder_storage::sandbox_store::PgSandboxStore;
use tokio_postgres::NoTls;

const DSN_ENV: &str = "RCODER_PG_TEST_DSN";
/// 三个用例在 nextest 里是三个进程并行跑的；用一把 PG 咨询锁串行化，
/// 否则一个用例刚建的对象会被另一个用例开头的清理当成遗留对象。连接断开即释放。
const REHEARSAL_LOCK: i64 = 727_263_642;
const STALE_SCHEMA_PATTERN: &str = "^(legacy|fresh|shared)[0-9a-f]{32}$";
const STALE_DATABASE_PATTERN: &str = "^osb[0-9a-f]{32}$";

type Ledger = Vec<(String, String, String, String, String)>;

struct Admin {
    client: tokio_postgres::Client,
    task: tokio::task::JoinHandle<()>,
    dsn: String,
}

impl Admin {
    async fn connect(dsn: &str) -> Self {
        let (client, connection) = tokio_postgres::connect(dsn, NoTls)
            .await
            .expect("admin connection");
        let task = tokio::spawn(async move {
            let _unused = connection.await;
        });
        Self {
            client,
            task,
            dsn: dsn.to_owned(),
        }
    }

    /// 私有 schema：与现有 PG 测试同款，靠 `search_path` 隔离（账本与表都按 current_schema() 管理）。
    fn config_for_schema(&self, schema: &str) -> PostgresConfig {
        let separator = if self.dsn.contains('?') { '&' } else { '?' };
        PostgresConfig {
            url: Some(format!(
                "{}{}options=-csearch_path%3D{}",
                self.dsn, separator, schema
            )),
            ..Default::default()
        }
    }

    /// 独立数据库：把 DSN 末段的库名换成新建的库。
    fn config_for_database(&self, name: &str) -> PostgresConfig {
        let (head, _) = self.dsn.rsplit_once('/').expect("dsn with a database path");
        let (head, query) = match head.split_once('?') {
            Some((head, query)) => (head.to_owned(), Some(query.to_owned())),
            None => (head.to_owned(), None),
        };
        let mut url = format!("{head}/{name}");
        if let Some(query) = query {
            url.push('?');
            url.push_str(&query);
        }
        PostgresConfig {
            url: Some(url),
            ..Default::default()
        }
    }

    async fn ledger(&self, schema: &str) -> Ledger {
        self.client
            .query(
                &format!(
                    "SELECT component, CAST(version AS TEXT), name, checksum, schema_fingerprint \
                     FROM {schema}.rcoder_schema_migrations ORDER BY component, version"
                ),
                &[],
            )
            .await
            .expect("ledger readable")
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)))
            .collect()
    }

    async fn tables(&self, schema: &str) -> Vec<String> {
        self.client
            .query(
                "SELECT tablename FROM pg_tables WHERE schemaname = $1 ORDER BY tablename",
                &[&schema],
            )
            .await
            .expect("tables readable")
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    /// 取演练锁（见 REHEARSAL_LOCK）。持有到 Admin 被丢弃。
    async fn lock(&self) {
        self.client
            .query("SELECT pg_advisory_lock($1)", &[&REHEARSAL_LOCK])
            .await
            .expect("rehearsal lock");
    }

    /// 清掉上次运行失败可能遗留的对象（断言失败会跳过用例末尾的清理）。
    /// 只处理本文件专用前缀的对象；必须在持有演练锁时调用。
    async fn sweep_stale(&self) {
        let schemas: Vec<String> = self
            .client
            .query(
                "SELECT nspname FROM pg_namespace WHERE nspname ~ $1",
                &[&STALE_SCHEMA_PATTERN],
            )
            .await
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect();
        for schema in schemas {
            self.client
                .batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
                .await
                .unwrap();
        }
        let databases: Vec<String> = self
            .client
            .query(
                "SELECT datname FROM pg_database WHERE datname ~ $1",
                &[&STALE_DATABASE_PATTERN],
            )
            .await
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect();
        for database in databases {
            drop_database(&self.client, &database).await;
        }
    }
}

impl Drop for Admin {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn drop_database(client: &tokio_postgres::Client, database: &str) {
    // DROP DATABASE 不能在事务块里执行：两条语句必须分开。
    client
        .execute(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
             WHERE datname = $1 AND pid <> pg_backend_pid()",
            &[&database],
        )
        .await
        .unwrap();
    client
        .batch_execute(&format!("DROP DATABASE IF EXISTS {database}"))
        .await
        .unwrap();
}

fn unique(prefix: &str) -> String {
    format!("{}{}", prefix, uuid::Uuid::new_v4().simple())
}

/// 错误类型没有从 crate 根导出；演练只需要"成功或失败原因"，用装箱的错误即可。
async fn open(
    config: &PostgresConfig,
) -> Result<PgSandboxStore, Box<dyn std::error::Error + Send + Sync>> {
    PgSandboxStore::connect(config).await.map_err(Into::into)
}

/// 新组件在自己的 schema 里初始化：存量 schema 的账本与表完全不变。
#[tokio::test]
#[ignore = "requires a disposable superuser PostgreSQL fixture"]
async fn separate_schema_leaves_the_existing_schema_untouched() {
    let dsn = std::env::var(DSN_ENV).expect("RCODER_PG_TEST_DSN");
    let admin = Admin::connect(&dsn).await;
    admin.lock().await;
    admin.sweep_stale().await;
    let legacy = unique("legacy");
    let fresh = unique("fresh");
    admin
        .client
        .batch_execute(&format!("CREATE SCHEMA {legacy}; CREATE SCHEMA {fresh};"))
        .await
        .unwrap();

    // 存量：现有代码第一次初始化
    let legacy_config = admin.config_for_schema(&legacy);
    let fresh_config = admin.config_for_schema(&fresh);
    let legacy_store = open(&legacy_config)
        .await
        .expect("legacy schema initializes");
    let ledger_before = admin.ledger(&legacy).await;
    let tables_before = admin.tables(&legacy).await;
    assert_eq!(ledger_before.len(), 1, "one component, one version");
    assert_eq!(ledger_before[0].0, "sandbox");
    assert_eq!(tables_before.len(), 6, "ledger + 5 sandbox tables");

    // 新组件在另一个 schema 初始化（与存量同时打开）
    let fresh_store = open(&fresh_config).await.expect("fresh schema initializes");
    let ledger_fresh = admin.ledger(&fresh).await;
    assert_eq!(
        ledger_fresh[0].3, ledger_before[0].3,
        "same DDL → same checksum"
    );
    // 指纹取自 pg_indexes.indexdef，定义里带 schema 名：不同 schema 的指纹不同是预期行为；
    // 它只在"同一个 schema 再次打开"时比较——所以 schema 名一经使用就不能再改。
    assert_ne!(
        ledger_fresh[0].4, ledger_before[0].4,
        "fingerprint embeds the schema name"
    );
    assert_eq!(admin.tables(&fresh).await, tables_before);

    // 存量 schema 前后逐字段一致
    assert_eq!(
        admin.ledger(&legacy).await,
        ledger_before,
        "existing ledger untouched"
    );
    assert_eq!(
        admin.tables(&legacy).await,
        tables_before,
        "existing tables untouched"
    );

    // 两边关掉再打开：各自的账本（含指纹）都不变
    fresh_store.close().await.unwrap();
    legacy_store.close().await.unwrap();
    let legacy_again = open(&legacy_config).await.expect("legacy reopens");
    let fresh_again = open(&fresh_config).await.expect("fresh reopens");
    assert_eq!(
        admin.ledger(&legacy).await,
        ledger_before,
        "existing ledger stable across reopen"
    );
    assert_eq!(
        admin.ledger(&fresh).await,
        ledger_fresh,
        "fresh ledger stable across reopen"
    );
    legacy_again.close().await.unwrap();
    fresh_again.close().await.unwrap();

    admin
        .client
        .batch_execute(&format!(
            "DROP SCHEMA {fresh} CASCADE; DROP SCHEMA {legacy} CASCADE;"
        ))
        .await
        .unwrap();
}

/// 把"别的组件的账本行 / 表"，或对存量表的改动，放进同一个 schema，现有代码会拒绝启动——
/// 这就是为什么不能在存量 schema 里追加迁移，必须另开 schema 或数据库。
#[tokio::test]
#[ignore = "requires a disposable superuser PostgreSQL fixture"]
async fn foreign_rows_tables_or_drift_in_the_same_schema_are_rejected() {
    let dsn = std::env::var(DSN_ENV).expect("RCODER_PG_TEST_DSN");
    let admin = Admin::connect(&dsn).await;
    admin.lock().await;
    admin.sweep_stale().await;
    let shared = unique("shared");
    admin
        .client
        .batch_execute(&format!("CREATE SCHEMA {shared};"))
        .await
        .unwrap();
    let config = admin.config_for_schema(&shared);

    let store = open(&config).await.expect("initializes");
    let baseline = admin.ledger(&shared).await;
    store.close().await.unwrap();

    async fn expect_rejected(config: &PostgresConfig, needle: &str, what: &str) {
        let error = match open(config).await {
            Ok(store) => {
                store.close().await.unwrap();
                panic!("{what} must be rejected")
            }
            Err(error) => format!("{error:#}"),
        };
        assert!(error.contains(needle), "{what}: {error}");
    }

    // 1) 未来组件的账本行出现在同一个 schema
    admin
        .client
        .execute(
            &format!(
                "INSERT INTO {shared}.rcoder_schema_migrations \
                 VALUES ('opensandbox', 1, 'opensandbox-1', '0000', '0000', 0)"
            ),
            &[],
        )
        .await
        .unwrap();
    expect_rejected(
        &config,
        "unknown database schema component: opensandbox",
        "a foreign component row",
    )
    .await;
    admin
        .client
        .execute(
            &format!(
                "DELETE FROM {shared}.rcoder_schema_migrations WHERE component = 'opensandbox'"
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        admin.ledger(&shared).await,
        baseline,
        "removing the row restores the original state"
    );

    // 2) 未来组件的表出现在同一个 schema
    admin
        .client
        .batch_execute(&format!(
            "CREATE TABLE {shared}.opensandbox_instances (id INTEGER PRIMARY KEY);"
        ))
        .await
        .unwrap();
    expect_rejected(
        &config,
        "unexpected tables in RCoder schema",
        "an unknown table",
    )
    .await;
    admin
        .client
        .batch_execute(&format!("DROP TABLE {shared}.opensandbox_instances;"))
        .await
        .unwrap();

    // 3) 存量表被改过（多一列）：指纹对不上——"在存量表上 ALTER 加列"正是这个下场
    admin
        .client
        .batch_execute(&format!(
            "ALTER TABLE {shared}.sandbox_volumes ADD COLUMN probe_column TEXT;"
        ))
        .await
        .unwrap();
    expect_rejected(
        &config,
        "database component catalog differs",
        "a drifted table",
    )
    .await;
    admin
        .client
        .batch_execute(&format!(
            "ALTER TABLE {shared}.sandbox_volumes DROP COLUMN probe_column;"
        ))
        .await
        .unwrap();

    // 清掉之后现有代码照常启动，账本不变
    let store = open(&config).await.expect("opens again after cleanup");
    assert_eq!(admin.ledger(&shared).await, baseline);
    store.close().await.unwrap();
    admin
        .client
        .batch_execute(&format!("DROP SCHEMA {shared} CASCADE;"))
        .await
        .unwrap();
}

/// 新组件放进同一个集群里的另一个数据库：存量库里的 schema 完全不受影响。
#[tokio::test]
#[ignore = "requires a disposable superuser PostgreSQL fixture (CREATEDB)"]
async fn separate_database_is_isolated_from_the_existing_database() {
    let dsn = std::env::var(DSN_ENV).expect("RCODER_PG_TEST_DSN");
    let admin = Admin::connect(&dsn).await;
    admin.lock().await;
    admin.sweep_stale().await;
    let database = unique("osb");
    let legacy = unique("legacy");

    if let Err(error) = admin
        .client
        .batch_execute(&format!("CREATE DATABASE {database}"))
        .await
    {
        eprintln!("skipped: this role cannot CREATE DATABASE ({error})");
        return;
    }
    // 存量库里的对照：现有代码初始化的一个 schema（模拟 E2B 的存储）
    admin
        .client
        .batch_execute(&format!("CREATE SCHEMA {legacy};"))
        .await
        .unwrap();
    let legacy_store = open(&admin.config_for_schema(&legacy))
        .await
        .expect("existing schema initializes");
    let ledger_before = admin.ledger(&legacy).await;
    let tables_before = admin.tables(&legacy).await;

    let config = admin.config_for_database(&database);
    let store = open(&config).await.expect("separate database initializes");
    // 新库自己的账本：只有初始化时指定的那一个组件
    let inside = Admin::connect(config.url.as_deref().expect("dsn")).await;
    let ledger_inside = inside.ledger("public").await;
    assert_eq!(
        ledger_inside.len(),
        1,
        "exactly one component in the new database"
    );
    assert_eq!(
        ledger_inside[0].3, ledger_before[0].3,
        "same DDL → same checksum"
    );
    drop(inside);
    store.close().await.unwrap();

    // 存量 schema 前后逐字段一致
    assert_eq!(
        admin.ledger(&legacy).await,
        ledger_before,
        "existing ledger untouched"
    );
    assert_eq!(
        admin.tables(&legacy).await,
        tables_before,
        "existing tables untouched"
    );
    legacy_store.close().await.unwrap();

    admin
        .client
        .batch_execute(&format!("DROP SCHEMA {legacy} CASCADE;"))
        .await
        .unwrap();
    drop_database(&admin.client, &database).await;
}
