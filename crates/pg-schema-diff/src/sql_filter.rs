//! 包内 SQL 过滤器：把部署包 `database/` 目录里的 SQL 按"对齐已覆盖对象的结构语句"与
//! "其余语句"分开。新机制（dev 快照 → prod 对齐）启用时，结构 DDL 由对齐负责，包内 SQL
//! 里的同范围语句不再执行；数据/会话/集群级/未覆盖对象的语句照常执行。
//!
//! 分类依据是 PG 解析树的顶层节点类型（与 [`crate::replay`] 的对象建模同一口径），不是文本
//! 匹配。解析失败的语句不猜：该文件按原文执行并进报告（`unknown`）。

use pg_query::protobuf::node::Node as NodeEnum;
use pg_query::protobuf::{DropStmt, ObjectType, RangeVar, RenameStmt};

use crate::preprocess;
use shared_types::pg_schema::sql_filter::{DroppedStatement, SqlFilterPlan, UnknownStatement};

/// 语句分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// 对齐已覆盖对象的结构语句（含其 DROP / RENAME / SET SCHEMA）：过滤掉。
    Drop,
    /// 其余语句：保留。
    Keep,
}

struct Classified {
    class: Class,
    kind: &'static str,
    name: Option<String>,
}

/// 过滤一份 SQL 文件。
pub fn plan_sql_filter(sql: &str) -> SqlFilterPlan {
    let text = preprocess::strip_psql_meta_commands(sql);
    let statements = match preprocess::split_statements(&text) {
        Ok(statements) => statements,
        Err(error) => {
            return SqlFilterPlan {
                kept_sql: sql.to_owned(),
                dropped: Vec::new(),
                unknown: vec![UnknownStatement {
                    line: 1,
                    reason: error.to_string(),
                    head: crate::error::head_line(sql),
                }],
                statement_count: 0,
            };
        }
    };
    let mut kept = Vec::new();
    let mut dropped = Vec::new();
    let mut unknown = Vec::new();
    // 语句按顺序出现；游标只前进，重复文本的语句也能拿到各自的位置
    let mut cursor = 0usize;
    for statement in &statements {
        // 切分片段带上一条语句结尾的换行/空白：定位到语句本体的第一个非空白字符
        let leading = statement.sql.len() - statement.sql.trim_start().len();
        let offset = match text[cursor.min(text.len())..].find(statement.sql.as_str()) {
            Some(relative) => cursor + relative + leading,
            None => cursor,
        };
        cursor = offset - leading + statement.sql.len();
        let line = 1 + text[..offset].matches('\n').count();
        let head = crate::error::head_line(&statement.sql);
        match classify(&statement.sql) {
            Ok(classified) => match classified.class {
                // 切分片段不带终结符、但保留片段内尾部空白/换行（trim_start 不 trim_end）：
                // 补回的 `;` 落在语句真实末尾——若片段以行注释结尾（`SELECT 1 -- c\n`），
                // `;` 在换行之后，不会被注释吞掉
                Class::Keep => kept.push(format!("{};", statement.sql.trim_start())),
                Class::Drop => dropped.push(DroppedStatement {
                    kind: classified.kind.to_owned(),
                    name: classified.name,
                    line,
                    head,
                }),
            },
            Err(reason) => unknown.push(UnknownStatement { line, reason, head }),
        }
    }
    // 有未知语句：不猜，整文件按原文执行（dropped/unknown 仍进报告供人工核对）
    let kept_sql = if !unknown.is_empty() {
        sql.to_owned()
    } else if kept.is_empty() {
        String::new()
    } else {
        format!("{}\n", kept.join("\n"))
    };
    SqlFilterPlan {
        kept_sql,
        dropped,
        unknown,
        statement_count: statements.len(),
    }
}

/// 解析一条语句并分类；语法错误返回 Err（原因）。
fn classify(sql: &str) -> Result<Classified, String> {
    let parsed = pg_query::parse(sql, 0).map_err(|error| format!("syntax error: {error}"))?;
    let raws = &parsed.protobuf.stmts;
    if raws.len() != 1 {
        return Err(format!(
            "expected exactly one statement, got {}",
            raws.len()
        ));
    }
    let node = raws[0]
        .stmt
        .as_deref()
        .ok_or_else(|| "empty statement".to_owned())?;
    let node_enum = node
        .node
        .as_ref()
        .ok_or_else(|| "empty statement".to_owned())?;
    Ok(match node_enum {
        // 对齐已覆盖对象的结构语句
        NodeEnum::CreateSchemaStmt(_) => drop("CreateSchemaStmt", None),
        NodeEnum::CreateExtensionStmt(e) => drop("CreateExtensionStmt", Some(e.extname.clone())),
        NodeEnum::AlterExtensionStmt(e) => drop("AlterExtensionStmt", Some(e.extname.clone())),
        NodeEnum::CreateSeqStmt(s) => drop("CreateSeqStmt", name_of(s.sequence.as_ref())),
        NodeEnum::AlterSeqStmt(s) => drop("AlterSeqStmt", name_of(s.sequence.as_ref())),
        NodeEnum::CreateEnumStmt(e) => drop("CreateEnumStmt", last_string(&e.type_name)),
        NodeEnum::AlterEnumStmt(e) => drop("AlterEnumStmt", last_string(&e.type_name)),
        NodeEnum::CreateDomainStmt(d) => drop("CreateDomainStmt", last_string(&d.domainname)),
        NodeEnum::AlterDomainStmt(d) => drop("AlterDomainStmt", last_string(&d.type_name)),
        NodeEnum::CreateStmt(c) => drop("CreateStmt", name_of(c.relation.as_ref())),
        NodeEnum::AlterTableStmt(a) => {
            // 只有对齐接手的子命令才算结构语句；属主/副本标识/统计存储选项/表空间/规则开关
            // 不在对齐范围（快照以 --no-owner 导出、这些属性记入 ignored），保留
            if alter_table_covered(a) {
                drop("AlterTableStmt", name_of(a.relation.as_ref()))
            } else {
                keep("AlterTableStmt")
            }
        }
        NodeEnum::IndexStmt(i) => drop("IndexStmt", Some(i.idxname.clone())),
        NodeEnum::ViewStmt(v) => drop("ViewStmt", name_of(v.view.as_ref())),
        NodeEnum::CreateFunctionStmt(f) => drop("CreateFunctionStmt", last_string(&f.funcname)),
        NodeEnum::AlterFunctionStmt(f) => drop(
            "AlterFunctionStmt",
            f.func.as_ref().and_then(|func| last_string(&func.objname)),
        ),
        NodeEnum::CreateTrigStmt(t) => drop("CreateTrigStmt", Some(t.trigname.clone())),
        NodeEnum::CreatePolicyStmt(p) => drop("CreatePolicyStmt", Some(p.policy_name.clone())),
        NodeEnum::AlterPolicyStmt(p) => drop("AlterPolicyStmt", Some(p.policy_name.clone())),
        NodeEnum::CommentStmt(c) => {
            // 与 DROP/RENAME 同口径：只过滤对齐已覆盖对象上的注释；角色/库/物化视图/
            // 操作符等未覆盖对象上的 COMMENT 照常执行
            if ObjectType::try_from(c.objtype).is_ok_and(covered_object_type) {
                drop("CommentStmt", None)
            } else {
                keep("CommentStmt")
            }
        }

        // DROP / RENAME / SET SCHEMA：只过滤对齐覆盖的对象类型，
        // 其余（规则、发布订阅、操作符类…对齐不接手的对象）保留
        NodeEnum::DropStmt(d) => classify_drop(d),
        NodeEnum::RenameStmt(r) => classify_rename(r),
        NodeEnum::AlterObjectSchemaStmt(a) => {
            if covered_object_type(a.object_type()) {
                drop("AlterObjectSchemaStmt", None)
            } else {
                keep("AlterObjectSchemaStmt")
            }
        }

        // 其余：数据 / 会话 / 事务 / 权限 / 未覆盖对象（物化视图、规则、组合类型、操作符、
        // FDW、发布订阅…）/ 集群级 / DO 块 → 保留
        _ => keep("Other"),
    })
}

fn drop(kind: &'static str, name: Option<String>) -> Classified {
    Classified {
        class: Class::Drop,
        kind,
        name,
    }
}

fn keep(kind: &'static str) -> Classified {
    Classified {
        class: Class::Keep,
        kind,
        name: None,
    }
}

/// `ALTER TABLE` 是否含对齐接手的子命令。多子命令混合形态（结构 + 非结构）整条过滤，
/// 非结构部分随之丢失——这种写法极少见，执行前报告里按语句列出，可人工核对。
fn alter_table_covered(a: &pg_query::protobuf::AlterTableStmt) -> bool {
    use pg_query::protobuf::AlterTableType as At;
    a.cmds.iter().any(|node| {
        matches!(
            node.node.as_ref(),
            Some(NodeEnum::AlterTableCmd(cmd)) if matches!(
                cmd.subtype(),
                At::AtAddColumn
                    | At::AtAddColumnToView
                    | At::AtColumnDefault
                    | At::AtDropNotNull
                    | At::AtSetNotNull
                    | At::AtSetExpression
                    | At::AtDropExpression
                    | At::AtDropColumn
                    | At::AtAddIndex
                    | At::AtAddConstraint
                    | At::AtDropConstraint
                    | At::AtAlterColumnType
                    | At::AtEnableTrig
                    | At::AtEnableAlwaysTrig
                    | At::AtEnableReplicaTrig
                    | At::AtDisableTrig
                    | At::AtEnableTrigAll
                    | At::AtDisableTrigAll
                    | At::AtEnableTrigUser
                    | At::AtDisableTrigUser
                    | At::AtAttachPartition
                    | At::AtDetachPartition
                    | At::AtDetachPartitionFinalize
                    | At::AtAddIdentity
                    | At::AtSetIdentity
                    | At::AtDropIdentity
                    | At::AtEnableRowSecurity
                    | At::AtDisableRowSecurity
                    | At::AtForceRowSecurity
                    | At::AtNoForceRowSecurity
            )
        )
    })
}

fn classify_drop(d: &DropStmt) -> Classified {
    let covered = ObjectType::try_from(d.remove_type).is_ok_and(covered_object_type);
    if covered {
        drop("DropStmt", first_string(&d.objects))
    } else {
        keep("DropStmt")
    }
}

fn classify_rename(r: &RenameStmt) -> Classified {
    if covered_object_type(r.rename_type()) {
        drop(
            "RenameStmt",
            (!r.subname.is_empty())
                .then(|| r.subname.clone())
                .or_else(|| name_of(r.relation.as_ref())),
        )
    } else {
        keep("RenameStmt")
    }
}

/// 对齐已覆盖的对象类型（与 replay.rs 的建模范围一致；物化视图、权限、规则、类型族、
/// 操作符、FDW、发布订阅不在内）。
fn covered_object_type(object_type: ObjectType) -> bool {
    use ObjectType as T;
    matches!(
        object_type,
        T::ObjectTable
            | T::ObjectIndex
            | T::ObjectSequence
            | T::ObjectView
            | T::ObjectType
            | T::ObjectDomain
            | T::ObjectExtension
            | T::ObjectSchema
            | T::ObjectFunction
            | T::ObjectProcedure
            | T::ObjectTrigger
            | T::ObjectPolicy
            | T::ObjectTabconstraint
            | T::ObjectDomconstraint
            | T::ObjectColumn
    )
}

fn name_of(rv: Option<&RangeVar>) -> Option<String> {
    rv.map(|rv| rv.relname.clone())
}

fn last_string(nodes: &[pg_query::protobuf::Node]) -> Option<String> {
    nodes
        .last()
        .and_then(crate::names::string_of)
        .map(str::to_owned)
}

fn first_string(nodes: &[pg_query::protobuf::Node]) -> Option<String> {
    nodes
        .first()
        .and_then(crate::names::string_of)
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structural_statements_are_dropped_and_the_rest_kept() {
        let sql = "\
-- seed
CREATE TABLE public.orders (id int PRIMARY KEY);
INSERT INTO public.orders VALUES (1);
CREATE INDEX orders_id_idx ON public.orders (id);
ALTER TABLE public.orders ADD COLUMN note text;
SET statement_timeout = 0;
CREATE VIEW public.v AS SELECT id FROM public.orders;
CREATE FUNCTION public.f() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$;
CREATE TRIGGER tr AFTER INSERT ON public.orders FOR EACH ROW EXECUTE FUNCTION public.f();
ALTER TABLE public.orders ENABLE ROW LEVEL SECURITY;
CREATE POLICY p ON public.orders USING (true);
COMMENT ON TABLE public.orders IS '订单 (orders)';
CREATE TYPE public.kind AS ENUM ('a');
DROP INDEX IF EXISTS public.old_idx;
ALTER TABLE public.orders RENAME COLUMN note TO memo;
UPDATE public.orders SET id = 2;
";
        let plan = plan_sql_filter(sql);
        assert!(plan.is_executable(), "{plan:#?}");
        let kinds: Vec<&str> = plan.dropped.iter().map(|d| d.kind.as_str()).collect();
        assert_eq!(
            kinds,
            [
                "CreateStmt",
                "IndexStmt",
                "AlterTableStmt",
                "ViewStmt",
                "CreateFunctionStmt",
                "CreateTrigStmt",
                "AlterTableStmt",
                "CreatePolicyStmt",
                "CommentStmt",
                "CreateEnumStmt",
                "DropStmt",
                "RenameStmt",
            ],
            "{plan:#?}"
        );
        assert_eq!(plan.dropped[0].name.as_deref(), Some("orders"));
        assert_eq!(plan.dropped[1].name.as_deref(), Some("orders_id_idx"));
        assert_eq!(plan.dropped[1].line, 4, "1-based line of the statement");
        assert!(plan.dropped[7].head.contains("CREATE POLICY p"));
        assert_eq!(plan.dropped[11].name.as_deref(), Some("note"));
        // 保留：数据 / 会话
        assert!(
            plan.kept_sql
                .contains("INSERT INTO public.orders VALUES (1);")
        );
        assert!(plan.kept_sql.contains("SET statement_timeout = 0;"));
        assert!(plan.kept_sql.contains("UPDATE public.orders SET id = 2;"));
        for needle in [
            "CREATE TABLE",
            "CREATE INDEX",
            "CREATE VIEW",
            "COMMENT ON",
            "DROP INDEX",
        ] {
            assert!(
                !plan.kept_sql.contains(needle),
                "{needle} in {}",
                plan.kept_sql
            );
        }
        assert_eq!(plan.statement_count, 15);
    }

    #[test]
    fn uncovered_objects_and_cluster_statements_are_kept() {
        let sql = "\
CREATE MATERIALIZED VIEW public.mv AS SELECT 1 WITH NO DATA;
CREATE RULE r AS ON INSERT TO public.t DO INSTEAD NOTHING;
CREATE TYPE public.complex AS (a int, b text);
CREATE OPERATOR === (LEFTARG = int, RIGHTARG = int, PROCEDURE = int4eq);
CREATE PUBLICATION pub FOR TABLE public.t;
CREATE ROLE app_reader LOGIN;
CREATE DATABASE extra;
GRANT SELECT ON public.t TO app_reader;
ALTER TABLE public.t OWNER TO app_reader;
DO $$ BEGIN RAISE NOTICE 'x'; END $$;
BEGIN;
COMMIT;
";
        let plan = plan_sql_filter(sql);
        assert!(plan.is_executable(), "{plan:#?}");
        assert!(plan.dropped.is_empty(), "{plan:#?}");
        assert_eq!(plan.statement_count, 12);
        // 未覆盖对象的 DROP / RENAME 也保留
        let plan = plan_sql_filter(
            "DROP RULE r ON public.t;\nDROP PUBLICATION pub;\nDROP VIEW public.v;\nALTER RULE r ON public.t RENAME TO r2;\n",
        );
        assert_eq!(plan.dropped.len(), 1, "{plan:#?}");
        assert_eq!(plan.dropped[0].kind, "DropStmt");
        assert!(plan.kept_sql.contains("DROP RULE") && plan.kept_sql.contains("DROP PUBLICATION"));
        assert!(plan.kept_sql.contains("ALTER RULE"));
    }

    #[test]
    fn unparsable_statements_keep_the_whole_file_and_are_reported() {
        let sql = "CREATE TABLE public.t (a int);\nthis is not sql;\n";
        let plan = plan_sql_filter(sql);
        assert!(!plan.is_executable());
        assert_eq!(plan.unknown.len(), 1);
        assert_eq!(plan.unknown[0].line, 2);
        assert!(plan.unknown[0].reason.contains("syntax error"));
        // 整文件按原文执行；已识别的结构语句仍列在 dropped 里供人工核对
        assert_eq!(plan.kept_sql, sql);
        assert_eq!(plan.dropped.len(), 1);
    }

    #[test]
    fn psql_meta_commands_and_dollar_quotes_survive() {
        let sql = "\\restrict XyZ\nSET statement_timeout = 0;\n\\\n\\unrestrict XyZ\nCREATE TABLE t (a text DEFAULT 'x;y');\nCREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$ SELECT 1; SELECT 2 $$;\n";
        let plan = plan_sql_filter(sql);
        assert!(plan.is_executable(), "{plan:#?}");
        assert_eq!(plan.dropped.len(), 2);
        assert!(plan.kept_sql.contains("SET statement_timeout = 0;"));
        assert!(!plan.kept_sql.contains("\\restrict"));
    }

    #[test]
    fn line_numbers_are_reported_for_multiline_and_repeated_statements() {
        let sql = "INSERT INTO t\nVALUES (1);\nCREATE TABLE t2 (\n  a int\n);\nCREATE TABLE t2 (\n  a int\n);\n";
        let plan = plan_sql_filter(sql);
        assert_eq!(plan.dropped[0].line, 3);
        assert_eq!(plan.dropped[1].line, 6, "repeated text must not collide");
    }

    #[test]
    fn trailing_line_comment_before_terminator_still_terminates() {
        // 分号独占一行、前一行是行注释：补回的 `;` 必须在换行之后
        let plan = plan_sql_filter("SELECT 1 -- note\n;\nINSERT INTO t VALUES (1) -- tail\n;\n");
        assert!(plan.is_executable());
        assert_eq!(
            plan.kept_sql, "SELECT 1 -- note\n;\nINSERT INTO t VALUES (1) -- tail\n;\n",
            "{:?}",
            plan.kept_sql
        );
        // 再喂回分类器：保留文本自身语句数不变（`;` 没有被注释吞掉）
        let again = plan_sql_filter(&plan.kept_sql);
        assert!(again.is_executable());
        assert_eq!(again.statement_count, 2, "{again:?}");
    }

    #[test]
    fn comments_follow_the_covered_object_scope() {
        let sql = "\
COMMENT ON TABLE public.t IS 'covered table';
COMMENT ON COLUMN public.t.c IS 'covered column';
COMMENT ON POLICY p ON public.t IS 'covered policy';
COMMENT ON MATERIALIZED VIEW public.mv IS 'not covered';
COMMENT ON ROLE app_reader IS 'not covered';
COMMENT ON DATABASE dev IS 'not covered';
COMMENT ON OPERATOR public.+ (int, int) IS 'not covered';
";
        let plan = plan_sql_filter(sql);
        assert!(plan.is_executable(), "{plan:#?}");
        let dropped: Vec<&str> = plan.dropped.iter().map(|d| d.kind.as_str()).collect();
        assert_eq!(
            dropped,
            ["CommentStmt", "CommentStmt", "CommentStmt"],
            "{plan:#?}"
        );
        for needle in [
            "MATERIALIZED VIEW",
            "ROLE app_reader",
            "DATABASE dev",
            "OPERATOR",
        ] {
            assert!(
                plan.kept_sql.contains(needle),
                "{needle} missing in {}",
                plan.kept_sql
            );
        }
        for needle in ["covered table", "covered column", "covered policy"] {
            assert!(
                !plan.kept_sql.contains(needle),
                "{needle} in {}",
                plan.kept_sql
            );
        }
    }

    #[test]
    fn everything_filtered_yields_an_empty_script() {
        let plan = plan_sql_filter("CREATE TABLE t (a int);\n");
        assert!(plan.is_executable());
        assert!(plan.kept_sql.is_empty());
        assert_eq!(plan.dropped.len(), 1);
    }
}
