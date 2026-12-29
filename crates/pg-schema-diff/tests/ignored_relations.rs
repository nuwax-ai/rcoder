//! 不纳入 diff 的关系（物化视图、`CREATE TABLE AS`）及其附属对象。
//!
//! 这类关系的建语句本身记入 `ignored[]`；挂在它们上面的索引、注释必须跟着忽略——它们不会在
//! 目标端创建，按"引用了未知的表"报错会让整份快照作废。真实场景：`REFRESH MATERIALIZED VIEW
//! CONCURRENTLY` 要求物化视图上有唯一索引，`pg_dump --schema-only` 会把它一起导出。
//!
//! 真正引用不存在的表的语句仍然拒绝，不能因为快照里有被忽略的关系而放宽。

use pg_schema_diff::{DiffOptions, build_plan, parse_snapshot};
use shared_types::pg_schema::model::SchemaModel;

fn parse(sql: &str) -> SchemaModel {
    parse_snapshot(sql).unwrap_or_else(|error| panic!("snapshot must parse: {error}"))
}

/// `ignored[]` 的「语句类型 + 对象名」文本，便于断言。
fn ignored(sql: &str) -> Vec<String> {
    parse(sql)
        .ignored
        .into_iter()
        .map(|s| match s.name {
            Some(name) => format!("{} {name}", s.kind),
            None => s.kind,
        })
        .collect()
}

const ORDERS: &str = "CREATE TABLE public.orders (id integer PRIMARY KEY, owner text);\n";

const MATERIALIZED_VIEW_WITH_INDEX: &str = "\
CREATE MATERIALIZED VIEW public.mv_order_owner AS
  SELECT owner, count(*) AS cnt FROM public.orders GROUP BY owner WITH DATA;
CREATE UNIQUE INDEX idx_mv_order_owner ON public.mv_order_owner USING btree (owner);
";

#[test]
fn index_on_materialized_view_is_ignored_together_with_the_view() {
    let sql = format!(
        "{ORDERS}{MATERIALIZED_VIEW_WITH_INDEX}\
         CREATE INDEX orders_owner_idx ON public.orders USING btree (owner);\n"
    );
    let model = parse(&sql);
    assert!(model.table("public", "orders").is_some());
    assert!(
        model.table("public", "mv_order_owner").is_none(),
        "materialized views stay out of the diff"
    );
    let indexes: Vec<&str> = model.indexes.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(
        indexes,
        ["orders_owner_idx"],
        "only the modelled table keeps its index"
    );
    assert_eq!(
        ignored(&sql),
        [
            "CreateTableAsStmt \"public\".\"mv_order_owner\"",
            "IndexStmt idx_mv_order_owner",
        ]
    );
}

#[test]
fn index_on_create_table_as_is_ignored_together_with_the_table() {
    let sql = format!(
        "{ORDERS}\
         CREATE TABLE public.order_summary AS SELECT owner, count(*) FROM public.orders GROUP BY owner;\n\
         CREATE INDEX order_summary_owner_idx ON public.order_summary (owner);\n"
    );
    let model = parse(&sql);
    assert!(model.table("public", "order_summary").is_none());
    assert!(model.indexes.is_empty(), "{:#?}", model.indexes);
    assert_eq!(
        ignored(&sql),
        [
            "CreateTableAsStmt \"public\".\"order_summary\"",
            "IndexStmt order_summary_owner_idx",
        ]
    );
}

#[test]
fn comments_attached_to_an_ignored_relation_are_ignored() {
    let sql = format!(
        "{ORDERS}{MATERIALIZED_VIEW_WITH_INDEX}\
         COMMENT ON MATERIALIZED VIEW public.mv_order_owner IS 'owner summary';\n\
         COMMENT ON COLUMN public.mv_order_owner.owner IS 'owner key';\n\
         COMMENT ON INDEX public.idx_mv_order_owner IS 'unique per owner';\n\
         COMMENT ON TABLE public.orders IS 'orders';\n"
    );
    let model = parse(&sql);
    let commented: Vec<&str> = model.comments.iter().map(|c| c.target.as_str()).collect();
    assert_eq!(
        commented,
        ["TABLE public.orders"],
        "only comments on modelled relations are kept"
    );
    let ignored_comments = model
        .ignored
        .iter()
        .filter(|s| s.kind == "CommentStmt")
        .count();
    assert_eq!(ignored_comments, 3);
}

#[test]
fn statements_on_a_truly_unknown_relation_are_still_rejected() {
    let sql = "CREATE MATERIALIZED VIEW public.mv AS SELECT 1 AS a WITH NO DATA;\n\
               CREATE INDEX i ON public.nope (a);\n";
    let error = parse_snapshot(sql).unwrap_err();
    let text = error.to_string();
    assert!(text.contains("statement #2"), "{text}");
    assert!(text.contains("index on unknown table"), "{text}");

    // 注释挂在被忽略的关系上才忽略；普通表上的注释照常保留。
    let sql = format!(
        "{ORDERS}{MATERIALIZED_VIEW_WITH_INDEX}\
         COMMENT ON INDEX public.orders_owner_idx IS 'kept';\n\
         CREATE INDEX orders_owner_idx ON public.orders USING btree (owner);\n"
    );
    let model = parse(&sql);
    let commented: Vec<&str> = model.comments.iter().map(|c| c.target.as_str()).collect();
    assert_eq!(commented, ["INDEX public.orders_owner_idx"]);
}

#[test]
fn materialized_view_with_its_index_and_comments_produces_no_plan() {
    let current = parse(ORDERS);
    let target = parse(&format!(
        "{ORDERS}{MATERIALIZED_VIEW_WITH_INDEX}\
         COMMENT ON MATERIALIZED VIEW public.mv_order_owner IS 'owner summary';\n"
    ));
    let forward = build_plan(&current, &target, DiffOptions::default());
    assert!(forward.is_empty(), "{:#?}", forward.changes);
    let backward = build_plan(&target, &current, DiffOptions::default());
    assert!(backward.is_empty(), "{:#?}", backward.changes);
}
