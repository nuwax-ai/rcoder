//! 账本校验的拒绝分支（PG）。启用过 E2B 的库带着已下线的 `sandbox` 组件，校验对它不能只是"认识就行"：
//! 账本里出现不认识的组件、账本之外多出表、已下线组件的表被改过，启动都要被拒；
//! 清理它的时候账本行和表得一起清，只清一边同样被拒。
//! 与同目录其它用例一样需要可破坏的 PG；未设置时跳过。

use super::{drop_schema, ledger_rows, schema_with_the_retired_sandbox_baseline, scoped_config};
use crate::db::schema::Component;
use crate::pg::test_support;

/// 主服务接到这个 schema 上必须启动失败，错误信息里带着 `needle`。
async fn expect_rejected(dsn: &str, schema: &str, needle: &str, what: &str) {
    let error = match crate::db::postgres::open(
        &scoped_config(dsn, schema),
        vec![Component::Project],
    )
    .await
    {
        Ok(owner) => {
            owner.shutdown().await.unwrap();
            panic!("{what} must be rejected");
        }
        Err(error) => format!("{error:#}"),
    };
    assert!(error.contains(needle), "{what}: {error}");
}

/// 恢复原样之后主服务照常打开：补上自己的三行，已下线组件那一行不动。
async fn open_and_check_rows(dsn: &str, schema: &str) {
    let owner = crate::db::postgres::open(&scoped_config(dsn, schema), vec![Component::Project])
        .await
        .unwrap();
    owner.shutdown().await.unwrap();
    assert_eq!(
        ledger_rows(dsn, schema).await,
        ["project:1", "project:2", "project:3", "sandbox:1"]
    );
}

/// `sandbox` 继续留在组件名单里就是为了这个分支：名单里删掉它，启用过 E2B 的库启动即被拒。
#[tokio::test]
async fn an_unknown_component_row_is_rejected() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let schema = schema_with_the_retired_sandbox_baseline(&dsn, "lg_unknown").await;
    let mut admin = toasty::Db::builder().connect(&dsn).await.unwrap();
    toasty::sql::statement(format!(
        "INSERT INTO {schema}.rcoder_schema_migrations VALUES ('probe_future', 1, 'baseline-v1', '0000', '0000', 0)"
    ))
    .exec(&mut admin)
    .await
    .unwrap();
    expect_rejected(
        &dsn,
        &schema,
        "unknown database schema component: probe_future",
        "an unknown component row",
    )
    .await;
    toasty::sql::statement(format!(
        "DELETE FROM {schema}.rcoder_schema_migrations WHERE component = 'probe_future'"
    ))
    .exec(&mut admin)
    .await
    .unwrap();
    open_and_check_rows(&dsn, &schema).await;
    drop_schema(&dsn, schema).await;
}

/// 账本之外的表不被悄悄收编：同一个 schema 里多出一张没有组件认领的表，启动被拒。
#[tokio::test]
async fn a_stray_table_beside_the_retired_component_is_rejected() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let schema = schema_with_the_retired_sandbox_baseline(&dsn, "ledger_stray").await;
    let mut admin = toasty::Db::builder().connect(&dsn).await.unwrap();
    toasty::sql::statement(format!(
        "CREATE TABLE {schema}.probe_stray (id INTEGER PRIMARY KEY)"
    ))
    .exec(&mut admin)
    .await
    .unwrap();
    expect_rejected(
        &dsn,
        &schema,
        "unexpected tables in RCoder schema",
        "a table no component owns",
    )
    .await;
    toasty::sql::statement(format!("DROP TABLE {schema}.probe_stray"))
        .exec(&mut admin)
        .await
        .unwrap();
    open_and_check_rows(&dsn, &schema).await;
    drop_schema(&dsn, schema).await;
}

/// 已下线组件的表照样按指纹核对：被改过（多一列）就拒绝启动，不是只核对账本行。
#[tokio::test]
async fn a_drifted_retired_table_is_rejected() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let schema = schema_with_the_retired_sandbox_baseline(&dsn, "ledger_drift").await;
    let mut admin = toasty::Db::builder().connect(&dsn).await.unwrap();
    toasty::sql::statement(format!(
        "ALTER TABLE {schema}.sandbox_volumes ADD COLUMN probe_column TEXT"
    ))
    .exec(&mut admin)
    .await
    .unwrap();
    expect_rejected(
        &dsn,
        &schema,
        "database component catalog differs",
        "a retired table that was altered",
    )
    .await;
    toasty::sql::statement(format!(
        "ALTER TABLE {schema}.sandbox_volumes DROP COLUMN probe_column"
    ))
    .exec(&mut admin)
    .await
    .unwrap();
    open_and_check_rows(&dsn, &schema).await;
    drop_schema(&dsn, schema).await;
}

/// 清理时账本行和表要一起清：只删表、留着 `sandbox:1` 这一行，启动被拒。
#[tokio::test]
async fn dropping_the_retired_tables_while_the_ledger_row_stays_is_rejected() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let schema = schema_with_the_retired_sandbox_baseline(&dsn, "lg_no_tables").await;
    let mut admin = toasty::Db::builder().connect(&dsn).await.unwrap();
    toasty::sql::statement(format!(
        "DROP TABLE {schema}.sandbox_templates, {schema}.sandbox_template_revisions, \
         {schema}.sandbox_api_keys, {schema}.sandbox_instances, {schema}.sandbox_volumes"
    ))
    .exec(&mut admin)
    .await
    .unwrap();
    expect_rejected(
        &dsn,
        &schema,
        "versioned database component has missing tables",
        "retired tables dropped while their ledger row stays",
    )
    .await;
    drop_schema(&dsn, schema).await;
}

/// 反过来也一样：只删账本行、留着表，那五张表成了没人认领的表，启动同样被拒。
#[tokio::test]
async fn dropping_the_retired_ledger_row_while_the_tables_stay_is_rejected() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let schema = schema_with_the_retired_sandbox_baseline(&dsn, "lg_no_row").await;
    let mut admin = toasty::Db::builder().connect(&dsn).await.unwrap();
    toasty::sql::statement(format!(
        "DELETE FROM {schema}.rcoder_schema_migrations WHERE component = 'sandbox'"
    ))
    .exec(&mut admin)
    .await
    .unwrap();
    expect_rejected(
        &dsn,
        &schema,
        "unexpected tables in RCoder schema",
        "retired ledger row dropped while its tables stay",
    )
    .await;
    drop_schema(&dsn, schema).await;
}
