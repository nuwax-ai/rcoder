//! 二期对象（视图 / 函数 / 触发器 / 行级安全 / 策略 / 注释）的计划：依赖顺序、风险分级、
//! 身份匹配（函数重载、返回类型变化）、状态类变更、注释与 CONCURRENTLY 索引的分组。

use pg_schema_diff::{DiffOptions, build_plan, parse_snapshot};
use shared_types::pg_schema::model::{SchemaModel, TriggerEnabled};
use shared_types::pg_schema::plan::{ChangeKind, ObjectKind, Risk, SchemaPlan};

/// 一份覆盖全部二期对象的快照（语句顺序按 pg_dump 习惯：被表引用的函数在表之前）。
const FULL: &str = r#"
CREATE FUNCTION public.default_price() RETURNS integer LANGUAGE sql IMMUTABLE AS $$ SELECT 100 $$;
CREATE TABLE public.orders (
    id integer PRIMARY KEY,
    price integer DEFAULT public.default_price(),
    note text,
    user_id integer
);
CREATE FUNCTION public.fn_touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
CREATE FUNCTION public.total(order_id integer) RETURNS integer LANGUAGE plpgsql STABLE AS $$ BEGIN RETURN 0; END $$;
CREATE FUNCTION public.total(order_id integer, tax numeric) RETURNS numeric LANGUAGE sql AS $$ SELECT 0 $$;
CREATE VIEW public.v_prices AS SELECT id, price FROM public.orders;
CREATE VIEW public.v_summary AS SELECT count(*) AS n FROM public.v_prices;
CREATE TRIGGER tr_orders_audit AFTER INSERT ON public.orders FOR EACH ROW WHEN (NEW.price > 0) EXECUTE FUNCTION public.fn_touch();
CREATE TRIGGER tr_orders_disabled BEFORE UPDATE ON public.orders FOR EACH ROW EXECUTE FUNCTION public.fn_touch();
ALTER TABLE public.orders DISABLE TRIGGER tr_orders_disabled;
ALTER TABLE public.orders ENABLE ROW LEVEL SECURITY;
CREATE POLICY p_orders_select ON public.orders FOR SELECT TO public, app_user USING (user_id > 0);
COMMENT ON TABLE public.orders IS '订单 (orders) -- note';
COMMENT ON COLUMN public.orders.price IS 'price ''quoted''';
COMMENT ON VIEW public.v_prices IS 'prices';
COMMENT ON FUNCTION public.total(integer) IS 'total';
COMMENT ON INDEX orders_pkey IS 'pk (index)';
"#;

const EMPTY: &str = "";

fn position(haystack: &str, needle: &str) -> usize {
    let Some(index) = haystack.find(needle) else {
        panic!("missing {needle:?} in:\n{haystack}")
    };
    index
}

fn change_sql<'a>(plan: &'a SchemaPlan, kind: ObjectKind, needle: &str) -> &'a str {
    plan.changes
        .iter()
        .find(|c| c.object_kind == kind && c.sql.as_deref().is_some_and(|sql| sql.contains(needle)))
        .and_then(|c| c.sql.as_deref())
        .unwrap_or_else(|| {
            panic!(
                "no {kind:?} change containing {needle:?}: {:#?}",
                plan.changes
            )
        })
}

#[test]
fn creating_phase2_objects_from_empty_follows_dependency_order() {
    let current = parse_snapshot(EMPTY).unwrap();
    let target = parse_snapshot(FULL).unwrap();
    let plan = build_plan(&current, &target, DiffOptions::default());
    assert!(
        plan.changes.iter().all(|c| c.sql.is_some()),
        "manual items: {:#?}",
        plan.changes
    );
    assert!(
        !plan.changes.iter().any(|c| c.destructive),
        "additive plan must not be destructive: {:#?}",
        plan.changes
    );
    let sql = &plan.transactional_sql;
    // 被表默认值引用的函数先于建表；其余函数在建表之后、视图之前
    let early = position(sql, "CREATE FUNCTION public.default_price()");
    let table = position(sql, "CREATE TABLE \"public\".\"orders\"");
    let touch = position(sql, "CREATE FUNCTION public.fn_touch()");
    assert!(early < table && table < touch, "{sql}");
    // 视图按 target 快照序（pg_dump 的依赖序）：v_prices 先于依赖它的 v_summary
    assert!(
        position(sql, "CREATE VIEW public.v_prices AS")
            < position(sql, "CREATE VIEW public.v_summary AS"),
        "{sql}"
    );
    // 触发器在函数与视图之后；禁用语句在其 CREATE TRIGGER 之后
    let audit = position(sql, "CREATE TRIGGER tr_orders_audit ");
    let disabled_create = position(sql, "CREATE TRIGGER tr_orders_disabled ");
    let disabled = position(
        sql,
        "ALTER TABLE \"public\".\"orders\" DISABLE TRIGGER \"tr_orders_disabled\"",
    );
    assert!(
        touch < audit && audit < disabled_create && disabled_create < disabled,
        "{sql}"
    );
    // 开 RLS 在策略之前；策略在注释之前
    let rls = position(
        sql,
        "ALTER TABLE \"public\".\"orders\" ENABLE ROW LEVEL SECURITY",
    );
    let policy = position(sql, "CREATE POLICY p_orders_select ON public.orders");
    let comment = position(sql, "COMMENT ON TABLE public.orders IS");
    assert!(disabled < rls && rls < policy && policy < comment, "{sql}");
    // 注释文本按字面量转义（'' → '）
    assert!(
        sql.contains("COMMENT ON COLUMN public.orders.price IS 'price ''quoted'''"),
        "{sql}"
    );
    // 对象类型与风险
    for kind in [
        ObjectKind::View,
        ObjectKind::Function,
        ObjectKind::Trigger,
        ObjectKind::Policy,
        ObjectKind::RowSecurity,
        ObjectKind::Comment,
    ] {
        assert!(
            plan.changes.iter().any(|c| c.object_kind == kind),
            "missing {kind:?}"
        );
    }
    let trigger_enable = plan
        .changes
        .iter()
        .find(|c| c.detail == "set trigger enabled = Disabled")
        .expect("trigger enable state change");
    assert_eq!(
        (trigger_enable.risk, trigger_enable.transactional),
        (Risk::Risky, true)
    );
    assert_eq!(
        plan.summary.create.get("Function"),
        Some(&4),
        "{:?}",
        plan.summary
    );
    assert_eq!(plan.summary.create.get("View"), Some(&2));
    assert_eq!(plan.summary.create.get("Trigger"), Some(&2));
    assert_eq!(plan.summary.create.get("Policy"), Some(&1));
    assert_eq!(plan.summary.alter.get("RowSecurity"), Some(&1));
    assert_eq!(plan.summary.alter.get("Comment"), Some(&5));
    assert_eq!(plan.summary.alter.get("Trigger"), Some(&1));
}

#[test]
fn dropping_phase2_objects_reverses_dependency_order_before_the_table() {
    let current = parse_snapshot(FULL).unwrap();
    let target = parse_snapshot(EMPTY).unwrap();
    let plan = build_plan(&current, &target, DiffOptions::default());
    let sql = &plan.transactional_sql;
    // 注释 → 触发器 → 策略 → 关 RLS → 视图（依赖者先）→ 函数（current 反序）→ 表
    let comment_null = position(sql, "COMMENT ON TABLE public.orders IS NULL");
    let constraint_comment = position(sql, "COMMENT ON INDEX orders_pkey IS NULL");
    let drop_trigger = position(
        sql,
        "DROP TRIGGER \"tr_orders_audit\" ON \"public\".\"orders\"",
    );
    let drop_policy = position(
        sql,
        "DROP POLICY \"p_orders_select\" ON \"public\".\"orders\"",
    );
    // 表整体被删时不需要单独关 RLS（随表消失）
    assert!(!sql.contains("ROW LEVEL SECURITY"), "{sql}");
    let drop_v_summary = position(sql, "DROP VIEW \"public\".\"v_summary\"");
    let drop_v_prices = position(sql, "DROP VIEW \"public\".\"v_prices\"");
    let drop_total_overload = position(sql, "DROP FUNCTION \"public\".\"total\"(int4, numeric)");
    let drop_total = position(sql, "DROP FUNCTION \"public\".\"total\"(int4)");
    let drop_default_price = position(sql, "DROP FUNCTION \"public\".\"default_price\"()");
    let drop_table = position(sql, "DROP TABLE \"public\".\"orders\"");
    assert!(
        comment_null < constraint_comment
            && constraint_comment < drop_trigger
            && drop_trigger < drop_policy
            && drop_policy < drop_v_summary
            && drop_v_summary < drop_v_prices
            && drop_v_prices < drop_total_overload
            && drop_total_overload < drop_total
            && drop_total < drop_default_price
            && drop_default_price < drop_table,
        "{sql}"
    );
    let view_drop = plan
        .changes
        .iter()
        .find(|c| c.sql.as_deref() == Some("DROP VIEW \"public\".\"v_prices\""))
        .unwrap();
    assert_eq!(
        (view_drop.change, view_drop.risk, view_drop.destructive),
        (ChangeKind::Drop, Risk::Destructive, true)
    );
    let trigger_drop = plan
        .changes
        .iter()
        .find(|c| c.detail == "drop trigger")
        .unwrap();
    assert_eq!(trigger_drop.risk, Risk::Risky);
    assert_eq!(plan.summary.drop.get("Function"), Some(&4));
    assert_eq!(plan.summary.drop.get("Comment"), Some(&5));
}

#[test]
fn function_overloads_are_distinct_and_return_type_change_drops_then_creates() {
    let current = parse_snapshot(
        "CREATE FUNCTION public.f(a integer) RETURNS integer LANGUAGE sql IMMUTABLE AS $$ SELECT a $$;\n",
    )
    .unwrap();
    let target = parse_snapshot(
        "CREATE FUNCTION public.f(a integer) RETURNS bigint LANGUAGE sql IMMUTABLE AS $$ SELECT a::bigint $$;\n\
         CREATE FUNCTION public.f(a integer, b text) RETURNS integer LANGUAGE sql IMMUTABLE AS $$ SELECT a $$;\n",
    )
    .unwrap();
    let plan = build_plan(&current, &target, DiffOptions::default());
    let sql = &plan.transactional_sql;
    let drop = position(sql, "DROP FUNCTION \"public\".\"f\"(int4)");
    let replace_create = position(sql, "CREATE FUNCTION public.f(a integer) RETURNS bigint");
    let overload = position(
        sql,
        "CREATE FUNCTION public.f(a integer, b text) RETURNS integer",
    );
    assert!(drop < replace_create && replace_create < overload, "{sql}");
    let replaced = plan
        .changes
        .iter()
        .find(|c| c.detail == "drop function (return type changed)")
        .unwrap();
    assert!(replaced.destructive);
    // 同签名只改体：CREATE OR REPLACE，risky 不 destructive
    let target_body = parse_snapshot(
        "CREATE FUNCTION public.f(a integer) RETURNS integer LANGUAGE sql IMMUTABLE AS $$ SELECT a + 1 $$;\n",
    )
    .unwrap();
    let plan = build_plan(&current, &target_body, DiffOptions::default());
    assert_eq!(plan.changes.len(), 1, "{:#?}", plan.changes);
    let change = &plan.changes[0];
    assert_eq!(
        (change.change, change.risk, change.destructive),
        (ChangeKind::Alter, Risk::Risky, false)
    );
    assert_eq!(
        change.sql.as_deref(),
        Some(
            "CREATE OR REPLACE FUNCTION public.f(a integer) RETURNS integer LANGUAGE sql IMMUTABLE AS $$ SELECT a + 1 $$"
        )
    );
}

#[test]
fn trigger_policy_rls_and_comment_state_changes_are_minimal() {
    let current = parse_snapshot(FULL).unwrap();
    // 启用被禁用的触发器；改策略；关 RLS 并 FORCE；改两条注释、删一条注释
    let edited = FULL
        .replace("ALTER TABLE public.orders DISABLE TRIGGER tr_orders_disabled;\n", "")
        .replace("USING (user_id > 0)", "USING (user_id > 10)")
        .replace(
            "ALTER TABLE public.orders ENABLE ROW LEVEL SECURITY;",
            "ALTER TABLE public.orders DISABLE ROW LEVEL SECURITY;\nALTER TABLE public.orders FORCE ROW LEVEL SECURITY;",
        )
        .replace("IS 'prices'", "IS 'prices (v2)'")
        .replace("COMMENT ON FUNCTION public.total(integer) IS 'total';\n", "");
    assert_ne!(edited, FULL);
    let target = parse_snapshot(&edited).unwrap();
    let plan = build_plan(&current, &target, DiffOptions::default());
    let sql = &plan.transactional_sql;
    assert_eq!(
        change_sql(&plan, ObjectKind::Trigger, "tr_orders_disabled"),
        "ALTER TABLE \"public\".\"orders\" ENABLE TRIGGER \"tr_orders_disabled\""
    );
    assert!(
        sql.contains("DROP POLICY \"p_orders_select\" ON \"public\".\"orders\"")
            && sql.contains("CREATE POLICY p_orders_select ON public.orders FOR SELECT TO public, app_user USING (user_id > 10)"),
        "{sql}"
    );
    assert!(
        sql.contains("ALTER TABLE \"public\".\"orders\" DISABLE ROW LEVEL SECURITY")
            && sql.contains("ALTER TABLE \"public\".\"orders\" FORCE ROW LEVEL SECURITY"),
        "{sql}"
    );
    assert!(
        sql.contains("COMMENT ON VIEW public.v_prices IS 'prices (v2)'"),
        "{sql}"
    );
    assert!(
        sql.contains("COMMENT ON FUNCTION public.total(integer) IS NULL"),
        "{sql}"
    );
    // 只动了这些：没有 DROP TRIGGER / 触发器重建
    assert!(
        !sql.contains("DROP TRIGGER") && !sql.contains("CREATE TRIGGER"),
        "{sql}"
    );
    let enabled = target
        .triggers
        .iter()
        .find(|t| t.name == "tr_orders_disabled")
        .unwrap();
    assert_eq!(enabled.enabled, TriggerEnabled::Origin);
}

#[test]
fn comments_on_concurrently_created_indexes_follow_the_index() {
    let current = "CREATE TABLE public.t (a int);\n";
    let target = "CREATE TABLE public.t (a int);\nCREATE INDEX t_a_idx ON public.t (a);\nCOMMENT ON INDEX t_a_idx IS 'a (index)';\n";
    let current = parse_snapshot(current).unwrap();
    let target = parse_snapshot(target).unwrap();
    let plan = build_plan(
        &current,
        &target,
        DiffOptions {
            index_concurrently: true,
        },
    );
    assert!(
        !plan.transactional_sql.contains("COMMENT ON INDEX"),
        "{}",
        plan.transactional_sql
    );
    let index = position(&plan.concurrent_sql, "CREATE INDEX CONCURRENTLY");
    let comment = position(
        &plan.concurrent_sql,
        "COMMENT ON INDEX t_a_idx IS 'a (index)'",
    );
    assert!(index < comment, "{}", plan.concurrent_sql);
    let comment_change = plan
        .changes
        .iter()
        .find(|c| c.object_kind == ObjectKind::Comment)
        .unwrap();
    assert!(!comment_change.transactional);
    // 不走 CONCURRENTLY 时注释留在事务组
    let plan = build_plan(&current, &target, DiffOptions::default());
    assert!(
        plan.transactional_sql
            .contains("COMMENT ON INDEX t_a_idx IS 'a (index)'")
    );
    assert!(plan.concurrent_sql.is_empty());
}

/// 结构等价：清掉只影响顺序/原文的字段后比较。
fn canonical(mut model: SchemaModel) -> SchemaModel {
    for table in &mut model.tables {
        for constraint in &mut table.constraints {
            constraint.name_is_generated = false;
        }
    }
    for view in &mut model.views {
        view.order = 0;
        view.ddl = String::new();
    }
    for function in &mut model.functions {
        function.order = 0;
        function.before_first_table = false;
        function.ddl = String::new();
    }
    for trigger in &mut model.triggers {
        trigger.order = 0;
        trigger.ddl = String::new();
    }
    for policy in &mut model.policies {
        policy.order = 0;
        policy.ddl = String::new();
    }
    for comment in &mut model.comments {
        comment.order = 0;
    }
    model.ignored.clear();
    model.warnings.clear();
    model.statement_count = 0;
    model
}

#[test]
fn additive_phase2_plan_replays_into_target_model() {
    let current = parse_snapshot(
        "CREATE TABLE public.orders (\n    id integer PRIMARY KEY,\n    price integer,\n    note text,\n    user_id integer\n);\n",
    )
    .unwrap();
    let target = parse_snapshot(FULL).unwrap();
    let plan = build_plan(&current, &target, DiffOptions::default());
    // 表已存在：price 的 DEFAULT 由列变更补上
    assert!(
        plan.transactional_sql
            .contains("ALTER COLUMN \"price\" SET DEFAULT public.default_price()"),
        "{}",
        plan.transactional_sql
    );
    let replayed = format!(
        "CREATE TABLE public.orders (\n    id integer PRIMARY KEY,\n    price integer,\n    note text,\n    user_id integer\n);\n{}\n{}",
        plan.transactional_sql, plan.concurrent_sql
    );
    let replayed = parse_snapshot(&replayed).unwrap();
    assert_eq!(canonical(replayed), canonical(target));
}
