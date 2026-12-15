//! 计划收敛性：对只含"累加"语句的计划，`current + 计划 SQL` 重放后的模型必须等于 target。
//! 带 DROP 的计划由真实 PG 集成测试（`pg_roundtrip.rs`）验证。

use pg_schema_diff::{DiffOptions, build_plan, parse_snapshot};
use shared_types::pg_schema::model::SchemaModel;

fn canonical(mut model: SchemaModel) -> SchemaModel {
    for table in &mut model.tables {
        for constraint in &mut table.constraints {
            constraint.name_is_generated = false;
        }
    }
    model.ignored.clear();
    model.warnings.clear();
    model.statement_count = 0;
    model
}

#[test]
fn additive_plan_replays_into_target_model() {
    let current = r#"
CREATE TABLE public.t (a int PRIMARY KEY);
"#;
    let target = r#"
CREATE SCHEMA IF NOT EXISTS auth;
CREATE EXTENSION IF NOT EXISTS pg_trgm WITH SCHEMA public;
CREATE TYPE public.kind AS ENUM ('a', 'b');
CREATE DOMAIN public.zip AS text CHECK (VALUE ~ '^\d{6}$');
CREATE SEQUENCE public.s;
CREATE TABLE public.t (
    a int PRIMARY KEY,
    b serial NOT NULL,
    c text DEFAULT 'x',
    d numeric(12,2),
    status text,
    CONSTRAINT status_check CHECK (status IN ('new', 'paid'))
);
CREATE UNIQUE INDEX t_b_idx ON public.t (b) INCLUDE (c) WHERE (status <> 'cancelled');
CREATE TABLE public.u (id int PRIMARY KEY, t_a int, kind public.kind, zip public.zip);
ALTER TABLE public.u ADD CONSTRAINT u_fk FOREIGN KEY (t_a) REFERENCES public.t (a) ON DELETE CASCADE;
"#;
    let current_model = parse_snapshot(current).unwrap();
    let target_model = parse_snapshot(target).unwrap();
    let plan = build_plan(&current_model, &target_model, DiffOptions::default());
    assert!(
        plan.changes.iter().all(|c| c.sql.is_some()),
        "manual items: {:?}",
        plan.changes
    );
    assert!(
        plan.changes
            .iter()
            .all(|c| c.change != shared_types::pg_schema::plan::ChangeKind::Drop),
        "additive plan must not drop: {:#?}",
        plan.changes
    );
    let replayed = format!(
        "{current}\n{}\n{}",
        plan.transactional_sql, plan.concurrent_sql
    );
    let replayed_model =
        canonical(parse_snapshot(&replayed).unwrap_or_else(|e| panic!("{e}\n{replayed}")));
    if replayed_model != canonical(target_model.clone()) {
        let a = serde_json::to_value(&replayed_model).unwrap();
        let b = serde_json::to_value(canonical(target_model.clone())).unwrap();
        panic!(
            "replayed plan differs: {}\n{replayed}",
            first_difference(&a, &b, String::new()).unwrap_or_default()
        );
    }
    // 收敛后再 diff 必须为空
    let again = build_plan(
        &parse_snapshot(&replayed).unwrap(),
        &target_model,
        DiffOptions::default(),
    );
    assert!(again.is_empty(), "{:#?}", again.changes);
}

fn first_difference(a: &serde_json::Value, b: &serde_json::Value, path: String) -> Option<String> {
    use serde_json::Value;
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            for (key, av) in x {
                if let Some(found) = first_difference(
                    av,
                    y.get(key).unwrap_or(&Value::Null),
                    format!("{path}.{key}"),
                ) {
                    return Some(found);
                }
            }
            y.keys()
                .find(|k| !x.contains_key(*k))
                .map(|k| format!("{path}.{k}: missing on left"))
        }
        (Value::Array(x), Value::Array(y)) => {
            if x.len() != y.len() {
                return Some(format!("{path}: array length {} != {}", x.len(), y.len()));
            }
            x.iter()
                .zip(y.iter())
                .enumerate()
                .find_map(|(i, (av, bv))| first_difference(av, bv, format!("{path}[{i}]")))
        }
        _ => (a != b).then(|| format!("{path}: {a} != {b}")),
    }
}
