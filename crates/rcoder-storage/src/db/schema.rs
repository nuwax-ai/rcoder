//! Explicit, checksummed first-release baselines. Never adopt an old development
//! database or use Toasty's destructive schema reset/push in production.
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{SystemTime, UNIX_EPOCH},
};
use toasty::db::Transaction;
use toasty_core::{driver::operation::TransactionMode, stmt::Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Backend {
    Postgres,
    Turso,
}
/// Component 枚举的单一数据源：变体列表只在此处定义一次，
/// `name()`/`from_name()`/`ALL` 全部由宏自动生成——新增变体只加一行，
/// 漏配映射是编译错误（match 非穷举），而非运行时 bail。
macro_rules! define_components {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
        pub(crate) enum Component {
            $($variant),+
        }
        impl Component {
            /// 全部变体（迭代/测试用；仅测试消费，非测试构建允许未使用）。
            #[cfg_attr(not(test), allow(dead_code))]
            pub(crate) const ALL: &'static [Component] = &[$(Component::$variant),+];
            fn name(self) -> &'static str {
                match self {
                    $(Component::$variant => $name),+
                }
            }
            fn from_name(name: &str) -> Result<Self> {
                match name {
                    $($name => Ok(Component::$variant)),+,
                    other => bail!("unknown database schema component: {other}"),
                }
            }
        }
    };
}

define_components! {
    Userapp => "userapp",
    Project => "project",
    Preview => "preview",
    // 已下线的 E2B 兼容沙箱。读写这些表的代码已经删除，但启用过它的库里还留着这一行的 ledger
    // 和表：校验按"这个库里记录了哪些组件"来，不认识的组件会让启动直接被拒。
    // 所以继续认识它，DDL 也必须逐字节不变（校验和记在库里）；生产代码不再启用它。
    // 以后要清掉它，账本行和它的表得一起清：校验是双向的，只删表报"缺表"，只删这一行报"多出没人认领的表"，
    // 两种都会让启动被拒。
    Sandbox => "sandbox",
    // OpenSandbox 门面：表在独立的数据库里（D3），主库里不会有它的 ledger 行。
    // 仍然要认识它：校验按"这个库里记录了哪些组件"来，不认识的组件会让启动被拒。
    Opensandbox => "opensandbox",
}

impl Component {
    fn ddl(self, backend: Backend) -> Result<&'static str> {
        match (self, backend) {
            (Self::Userapp, Backend::Postgres) => {
                Ok(include_str!("../../schema/userapp-pg-v1.sql"))
            }
            (Self::Userapp, Backend::Turso) => {
                Ok(include_str!("../../schema/userapp-turso-v1.sql"))
            }
            (Self::Project, Backend::Postgres) => {
                Ok(include_str!("../../schema/project-pg-v1.sql"))
            }
            (Self::Preview, Backend::Postgres) => {
                Ok(include_str!("../../schema/preview-pg-v1.sql"))
            }
            (Self::Sandbox, Backend::Postgres) => {
                Ok(include_str!("../../schema/sandbox-pg-v1.sql"))
            }
            (Self::Opensandbox, Backend::Postgres) => {
                Ok(include_str!("../../schema/opensandbox-pg-v1.sql"))
            }
            _ => bail!("requested database component is unsupported by this backend"),
        }
    }
}

/// Additive migrations own new tables; baseline tables and their fingerprints
/// remain unchanged. Altering existing tables requires an explicit migration
/// strategy, not rewriting a released baseline.
fn migration_ddl(component: Component, backend: Backend, version: i64) -> Result<&'static str> {
    if version == 1 {
        return component.ddl(backend);
    }
    if component == Component::Userapp && version == 2 {
        return Ok(include_str!("../../schema/userapp-compute-control-v2.sql"));
    }
    if component == Component::Userapp && version == 3 {
        return Ok(include_str!("../../schema/userapp-recovery-witness-v3.sql"));
    }
    if component == Component::Userapp && version == 4 {
        return Ok(include_str!("../../schema/userapp-compute-deadline-v4.sql"));
    }
    if component == Component::Project && version == 2 {
        return Ok(include_str!("../../schema/project-agent-bindings-v2.sql"));
    }
    if component == Component::Project && version == 3 {
        return Ok(include_str!("../../schema/project-reconcile-v3.sql"));
    }
    bail!("unsupported/future database schema version")
}
fn latest_version(component: Component) -> i64 {
    match component {
        Component::Userapp => 4,
        Component::Project => 3,
        Component::Preview => 1,
        Component::Sandbox => 1,
        Component::Opensandbox => 1,
    }
}
fn migration_name(component: Component, version: i64) -> &'static str {
    if version == 1 {
        "baseline-v1"
    } else if component == Component::Project && version == 2 {
        "agent-bindings-v2"
    } else if component == Component::Project && version == 3 {
        "reconcile-v3"
    } else if version == 2 {
        "compute-control-v2"
    } else if version == 3 {
        "recovery-witness-v3"
    } else {
        "compute-deadline-v4"
    }
}

// Only our four fixed DDL files use this splitter. Their grammar excludes SQL
// function bodies and semicolons in literals; reject those instead of guessing.
fn statements(ddl: &str) -> Result<Vec<String>> {
    let ddl = ddl
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut quoted = false;
    for ch in ddl.chars() {
        if ch == '\'' {
            quoted = !quoted;
        }
        ensure!(
            ch != ';' || !quoted,
            "baseline splitter does not support semicolons in literals"
        );
    }
    ensure!(
        !quoted && !ddl.contains("$$") && !ddl.contains("/*"),
        "unsupported baseline SQL grammar"
    );
    Ok(ddl
        .split(';')
        .map(str::trim)
        .filter(|sql| !sql.is_empty())
        .map(str::to_owned)
        .collect())
}
fn tables(ddl: &str) -> Result<BTreeSet<String>> {
    let mut tables = BTreeSet::new();
    for statement in statements(ddl)? {
        if let Some(rest) = statement.strip_prefix("CREATE TABLE ") {
            let name = rest
                .split_whitespace()
                .next()
                .context("missing table name")?;
            ensure!(
                name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "invalid fixed baseline identifier"
            );
            ensure!(tables.insert(name.to_owned()), "duplicate baseline table");
        }
    }
    Ok(tables)
}
fn digest(input: &str) -> String {
    Sha256::digest(input.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
fn string_rows(rows: Vec<Value>) -> Result<Vec<Vec<String>>> {
    rows.into_iter()
        .map(|row| {
            let Value::Record(row) = row else {
                bail!("expected schema catalog record");
            };
            row.fields
                .into_iter()
                .map(|value| match value {
                    Value::String(value) => Ok(value),
                    _ => bail!("unexpected schema catalog column type"),
                })
                .collect()
        })
        .collect()
}

pub(crate) async fn initialize(
    db: &mut toasty::Db,
    backend: Backend,
    enabled: &[Component],
) -> Result<()> {
    ensure!(
        !enabled.is_empty(),
        "database initialization requires an explicit component set"
    );
    let unique: BTreeSet<_> = enabled.iter().copied().collect();
    ensure!(
        unique.len() == enabled.len(),
        "duplicate database component"
    );
    for component in &unique {
        component.ddl(backend)?;
    }
    for component in unique {
        let mut builder = db.transaction_builder();
        if backend == Backend::Turso {
            builder = builder.mode(TransactionMode::Immediate);
        }
        let mut tx = builder.begin().await?;
        let result = initialize_component(&mut tx, backend, component, true).await;
        match result {
            Ok(()) => tx.commit().await.context("commit schema baseline")?,
            Err(error) => {
                if let Err(rollback) = tx.rollback().await {
                    return Err(error.context(format!(
                        "schema rollback failed; connection must be quarantined: {rollback}"
                    )));
                }
                return Err(error);
            }
        }
    }
    Ok(())
}

/// Verify the existing baseline without executing DDL or changing the ledger.
#[cfg(feature = "userapp-turso")]
pub(crate) async fn verify_existing(
    db: &mut toasty::Db,
    backend: Backend,
    component: Component,
) -> Result<()> {
    let mut tx = db.transaction().await?;
    match initialize_component(&mut tx, backend, component, false).await {
        Ok(()) => tx.commit().await.context("finish schema verification"),
        Err(error) => {
            tx.rollback()
                .await
                .context("rollback schema verification")?;
            Err(error)
        }
    }
}

async fn initialize_component(
    tx: &mut Transaction<'_>,
    backend: Backend,
    component: Component,
    allow_create: bool,
) -> Result<()> {
    if backend == Backend::Postgres {
        // Same database-wide transaction lock for every domain and replica,
        // acquired BEFORE creating or inspecting the ledger.
        toasty::sql::statement("SELECT pg_advisory_xact_lock(7272636, 1)")
            .exec(&mut *tx)
            .await?;
    }
    let existing = catalog_tables(tx, backend).await?;
    let ledger_exists = existing.contains("rcoder_schema_migrations");
    if !ledger_exists {
        ensure!(
            allow_create,
            "Offline observer requires an initialized schema ledger"
        );
        ensure!(
            existing.is_empty(),
            "database contains unversioned/old development tables; explicit test-database baseline reset is required"
        );
        toasty::sql::statement("CREATE TABLE rcoder_schema_migrations (component TEXT NOT NULL, version BIGINT NOT NULL CHECK(version>=1), name TEXT NOT NULL, checksum TEXT NOT NULL, schema_fingerprint TEXT NOT NULL, applied_at_us BIGINT NOT NULL, PRIMARY KEY(component,version))").exec(&mut *tx).await?;
    }
    let rows = string_rows(toasty::sql::query("SELECT component, CAST(version AS TEXT), name, checksum, schema_fingerprint FROM rcoder_schema_migrations ORDER BY component,version").exec(&mut *tx).await?)?;
    let mut recorded = BTreeMap::new();
    let mut expected_tables = BTreeSet::from(["rcoder_schema_migrations".to_owned()]);
    for row in rows {
        let [name, version, migration_name, checksum, fingerprint] = row.as_slice() else {
            bail!("invalid migration ledger shape");
        };
        let known = Component::from_name(name)?;
        let version: i64 = version.parse().context("invalid schema version")?;
        let ddl = migration_ddl(known, backend, version)?;
        ensure!(
            migration_name == self::migration_name(known, version),
            "unsupported/future database schema version"
        );
        ensure!(
            *checksum == digest(ddl),
            "database schema checksum differs from executable baseline"
        );
        let component_tables = tables(ddl)?;
        ensure!(
            component_tables.is_subset(&existing),
            "versioned database component has missing tables"
        );
        ensure!(
            *fingerprint == catalog_fingerprint(tx, backend, &component_tables).await?,
            "database component catalog differs from its installed constraints/columns/indexes"
        );
        expected_tables.extend(component_tables);
        ensure!(
            recorded
                .insert((known, version), fingerprint.clone())
                .is_none(),
            "duplicate component migration"
        );
    }
    // Unknown and partly initialized tables are not silently adopted.
    ensure!(
        existing.is_subset(&expected_tables),
        "unexpected tables in RCoder schema"
    );
    for known in [Component::Userapp, Component::Project, Component::Preview] {
        let mut missing = false;
        for version in 1..=latest_version(known) {
            if recorded.contains_key(&(known, version)) {
                ensure!(!missing, "database migration history has a gap");
            } else {
                missing = true;
            }
        }
    }
    for version in 1..=latest_version(component) {
        if recorded.contains_key(&(component, version)) {
            continue;
        }
        ensure!(
            allow_create,
            "Offline observer requires all component migrations"
        );
        let ddl = migration_ddl(component, backend, version)?;
        let new_tables = tables(ddl)?;
        ensure!(
            new_tables.is_disjoint(&expected_tables),
            "additive migration overlaps existing tables"
        );
        for statement in statements(ddl)? {
            toasty::sql::statement(statement).exec(&mut *tx).await?;
        }
        let fingerprint = catalog_fingerprint(tx, backend, &new_tables).await?;
        let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros())
            .context("schema timestamp overflow")?;
        let sql = match backend {
            Backend::Postgres => "INSERT INTO rcoder_schema_migrations VALUES ($1,$2,$3,$4,$5,$6)",
            Backend::Turso => "INSERT INTO rcoder_schema_migrations VALUES (?1,?2,?3,?4,?5,?6)",
        };
        toasty::sql::statement(sql)
            .bind(component.name())
            .bind(version)
            .bind(migration_name(component, version))
            .bind(digest(ddl))
            .bind(fingerprint)
            .bind(now)
            .exec(&mut *tx)
            .await?;
        expected_tables.extend(new_tables);
    }
    Ok(())
}

async fn catalog_tables(tx: &mut Transaction<'_>, backend: Backend) -> Result<BTreeSet<String>> {
    let sql = match backend {
        Backend::Postgres => {
            "SELECT tablename::text FROM pg_catalog.pg_tables WHERE schemaname=current_schema() ORDER BY tablename"
        }
        Backend::Turso => {
            "SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name"
        }
    };
    string_rows(toasty::sql::query(sql).exec(&mut *tx).await?)?
        .into_iter()
        .map(|row| {
            let [name] = row.as_slice() else {
                bail!("invalid table catalog shape");
            };
            Ok(name.clone())
        })
        .collect()
}
async fn catalog_fingerprint(
    tx: &mut Transaction<'_>,
    backend: Backend,
    tables: &BTreeSet<String>,
) -> Result<String> {
    // Names originate only in the fixed manifests and were validated by tables().
    let names = tables
        .iter()
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(",");
    let sql = match backend {
        Backend::Turso => format!(
            "SELECT type || ':' || name || ':' || COALESCE(sql,'') FROM sqlite_schema WHERE tbl_name IN ({names}) ORDER BY type,name"
        ),
        Backend::Postgres => format!(
            r#"SELECT definition FROM (
 SELECT c.relname || ':column:' || a.attnum::text || ':' || a.attname || ':' || pg_catalog.format_type(a.atttypid,a.atttypmod) || ':' || a.attnotnull::text || ':' || COALESCE(pg_get_expr(d.adbin,d.adrelid),'') AS definition
 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace JOIN pg_attribute a ON a.attrelid=c.oid
 LEFT JOIN pg_attrdef d ON d.adrelid=c.oid AND d.adnum=a.attnum
 WHERE n.nspname=current_schema() AND c.relname IN ({names}) AND a.attnum>0 AND NOT a.attisdropped
 UNION ALL SELECT c.relname || ':constraint:' || k.conname || ':' || pg_get_constraintdef(k.oid)
 FROM pg_constraint k JOIN pg_class c ON c.oid=k.conrelid JOIN pg_namespace n ON n.oid=c.relnamespace
 WHERE n.nspname=current_schema() AND c.relname IN ({names})
 UNION ALL SELECT tablename || ':index:' || indexname || ':' || indexdef FROM pg_indexes
 WHERE schemaname=current_schema() AND tablename IN ({names})
 ) catalog ORDER BY definition"#
        ),
    };
    let rows = string_rows(toasty::sql::query(sql).exec(&mut *tx).await?)?;
    ensure!(!rows.is_empty(), "installed database catalog is empty");
    // Length framing prevents ambiguous delimiters in SQL expressions.
    let mut bytes = String::new();
    for row in rows {
        for value in row {
            bytes.push_str(&format!("{}:{value}", value.len()));
        }
    }
    Ok(digest(&bytes))
}

#[cfg(test)]
mod component_tests {
    use super::{Backend, Component};

    /// 所有变体 name↔from_name 往返一致。新增变体忘了加映射会在此测试失败
    /// （不是完美的编译时检查，但比运行时 bail 好得多）。
    #[test]
    fn component_names_round_trip() {
        for &component in Component::ALL {
            let name = component.name();
            assert_eq!(
                Component::from_name(name).unwrap(),
                component,
                "name() 产出 \"{name}\" 但 from_name 无法解析回去"
            );
        }
    }

    /// Project v3：镜像追平的操作记录表。DDL 要能被基线校验解析，表名和版本号对得上。
    /// 已发布的 v1/v2 基线不改（校验和记在库里），新表走增量迁移。
    #[test]
    fn project_reconcile_migration_declares_its_table() {
        let ddl = super::migration_ddl(Component::Project, Backend::Postgres, 3).unwrap();
        assert_eq!(
            super::tables(ddl).unwrap(),
            std::collections::BTreeSet::from(["sandbox_reconcile_operations".to_string()])
        );
        assert!(
            super::statements(ddl)
                .unwrap()
                .iter()
                .all(|statement| !statement.trim().is_empty())
        );
        assert_eq!(super::latest_version(Component::Project), 3);
        assert_eq!(super::migration_name(Component::Project, 3), "reconcile-v3");
        assert!(super::migration_ddl(Component::Project, Backend::Postgres, 4).is_err());
    }

    /// 已下线的 E2B 沙箱基线：启用过它的库把这份 DDL 的校验和记在了 ledger 里。改动这个文件
    /// （哪怕只是一行注释）会让那些库上的 rcoder 以"checksum differs"拒绝启动。
    #[test]
    fn the_retired_sandbox_baseline_is_frozen() {
        let ddl = Component::Sandbox.ddl(Backend::Postgres).unwrap();
        assert_eq!(
            super::digest(ddl),
            "6fcc37c3b48a04d984d6ed2ff074242bc0e2a389952175d02d3ea1508d972183"
        );
    }
}
