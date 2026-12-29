//! 表达式：规范化 SQL 文本 + 结构指纹。
//!
//! pg_query 不能直接 deparse 表达式节点，这里把它包进合成的 `SELECT` 再 deparse。
//! 指纹 = 解析树 JSON 去掉位置信息、剥掉字面量外的冗余 `::cast` 与 varchar 列比较时
//! 分析器补上的 `(col)::text`、把同一语义的不同写法（`IN (...)` ↔ `= ANY (ARRAY[...])`、
//! `NOT IN` ↔ `<> ALL (ARRAY[...])`、`ILIKE` ↔ `~~*`、`BETWEEN` ↔ `>= AND <=`、
//! `CURRENT_TIMESTAMP` ↔ `now()`）归一后的 sha256。pg_dump 输出的是经分析器改写过的
//! 表达式，手写快照是原始形态；这些归一让两边在常见写法上相等。

use pg_query::protobuf::node::Node as NodeEnum;
use pg_query::protobuf::{Node, ParseResult, RawStmt, ResTarget, SelectStmt};
use pg_query::{DeparseOptions, Error as PgQueryError};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use shared_types::pg_schema::model::PgExpr;

use crate::error::{SnapshotInvalid, SnapshotResult};

use std::result::Result as StdResult;

/// 不参与指纹的位置/长度字段。
const POSITIONAL_KEYS: [&str; 8] = [
    "location",
    "rexpr_list_start",
    "rexpr_list_end",
    "arg_location",
    "stmt_location",
    "stmt_len",
    "list_start",
    "list_end",
];

/// 表达式所在表/域的列类型上下文。PG 分析器/ruleutils 会在表达式里给列补显式转换：
/// - varchar 列与字符串字面量比较时补 `(col)::text`；
/// - 域（domain）列参与运算时补 `(col)::<基类型>`。
///
/// 指纹比较时需要把这类与列类型对应的 cast 剥掉，否则手写 `c = 'x'` 与 pg_dump 的
/// `(c)::text = 'x'::text` 永远不等、apply 后核对永不收敛。
#[derive(Debug, Clone, Default)]
pub(crate) struct ExprContext {
    /// (列名, 允许剥掉的 cast 目标类型名)，列名大小写不敏感。
    cast_columns: Vec<(String, String)>,
}

impl ExprContext {
    pub(crate) fn new(cast_columns: Vec<(String, String)>) -> Self {
        Self { cast_columns }
    }

    fn expected_cast(&self, name: &str) -> Option<&str> {
        self.cast_columns
            .iter()
            .find(|(column, _)| column.eq_ignore_ascii_case(name))
            .map(|(_, target)| target.as_str())
    }
}

/// 由表达式节点构造 [`PgExpr`]。
pub(crate) fn expr(node: &Node, ctx: &ExprContext) -> SnapshotResult<PgExpr> {
    let stripped = strip_literal_casts(node);
    let raw = deparse_expr(&stripped)
        .map_err(|error| SnapshotInvalid::new(format!("cannot render expression: {error}")))?;
    let sql = canonical_sql(&raw);
    let fingerprint = fingerprint(&stripped, ctx);
    Ok(PgExpr { sql, fingerprint })
}

/// 对 deparse 出的文本做轻量归一：`CURRENT_TIMESTAMP` 写成 `now()`、内部操作符
/// `~~`/`~~*` 写成 `LIKE`/`ILIKE`（pg_dump 的存储形态）。**不做**去 cast 的文本改写：
/// 字面量上的 `::type` 在某些上下文是必需的类型信息（例如
/// `CHECK (status = ANY (ARRAY['a'::my_enum]))`，去掉后数组推断成 text[] 导致比较失败），
/// 而“同一结构不同写法”的相等判断由指纹负责（见 [`fingerprint`]）。
/// pg_query 的 deparse 把 E'...' 统一输出成标准 `'..'` 形式，这里不必处理 `\` 转义串。
pub(crate) fn canonical_sql(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &sql[i..];
        if bytes[i] == b'\'' {
            // 字符串字面量（含 '' 转义），原样复制
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(&sql[start..i]);
            continue;
        }
        if rest.starts_with("current_timestamp")
            && !is_ident_char_at(sql, i.wrapping_sub(1))
            && !is_ident_char_at(sql, i + "current_timestamp".len())
        {
            out.push_str("now()");
            i += "current_timestamp".len();
            continue;
        }
        // pg_dump 把 LIKE/ILIKE 打印成内部操作符 `~~` / `~~*`；`!~~`/`!~~*` 保持不变
        if rest.starts_with("~~*") && !out.ends_with('!') {
            out.push_str("ILIKE");
            i += 3;
            continue;
        }
        if rest.starts_with("~~") && !out.ends_with('!') {
            out.push_str("LIKE");
            i += 2;
            continue;
        }
        let ch = sql[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_ident_char_at(sql: &str, pos: usize) -> bool {
    sql.as_bytes()
        .get(pos)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'"')
}

/// 包进合成 `SELECT` 后 deparse，去掉 `SELECT ` 前缀。
pub(crate) fn deparse_expr(node: &Node) -> StdResult<String, PgQueryError> {
    let select = SelectStmt {
        target_list: vec![Node {
            node: Some(NodeEnum::ResTarget(Box::new(ResTarget {
                name: String::new(),
                indirection: vec![],
                val: Some(Box::new(node.clone())),
                location: 0,
            }))),
        }],
        // SETOP_NONE / LIMIT_OPTION_DEFAULT：C 侧在 debug 构建里对 0 值枚举断言失败
        op: 1,
        limit_option: 1,
        ..Default::default()
    };
    let parse_result = ParseResult {
        version: 180006,
        stmts: vec![RawStmt {
            stmt: Some(Box::new(Node {
                node: Some(NodeEnum::SelectStmt(Box::new(select))),
            })),
            stmt_location: 0,
            stmt_len: 0,
        }],
    };
    let text = pg_query::deparse(
        &parse_result,
        DeparseOptions {
            trailing_newline: false,
            ..Default::default()
        },
    )?;
    Ok(text.strip_prefix("SELECT ").unwrap_or(&text).to_owned())
}

/// 递归剥掉字面量外的显式转换：`'x'::text`、`0::numeric`、`'{}'::jsonb`。
/// 分析器会把未知字面量强制成目标类型，pg_dump 因此带上 cast；手写形态没有。
/// 非字面量的 cast（`col::text`、`now()::text`）保留。
pub(crate) fn strip_literal_casts(node: &Node) -> Node {
    let Some(en) = node.node.as_ref() else {
        return node.clone();
    };
    match en {
        NodeEnum::TypeCast(tc) => {
            if let Some(arg) = &tc.arg
                && matches!(arg.node.as_ref(), Some(NodeEnum::AConst(_)))
            {
                return strip_literal_casts(arg);
            }
            node.clone()
        }
        _ => node.clone(),
    }
}

/// 规范化 JSON（测试与诊断用）。
pub(crate) fn normalized_json(node: &Node, ctx: &ExprContext) -> Value {
    normalize(serde_json::to_value(node).unwrap_or(Value::Null), ctx)
}

/// 结构指纹：规范化 JSON 的 sha256（十六进制）。
pub(crate) fn fingerprint(node: &Node, ctx: &ExprContext) -> String {
    let normalized = normalized_json(node, ctx);
    let canonical = serde_json::to_string(&normalized).unwrap_or_default();
    let digest = Sha256::digest(canonical.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn normalize(value: Value, ctx: &ExprContext) -> Value {
    let value = match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, val) in map {
                if POSITIONAL_KEYS.contains(&key.as_str()) {
                    continue;
                }
                out.insert(key, normalize(val, ctx));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(|v| normalize(v, ctx)).collect()),
        other => other,
    };
    // 只有 `{"node": {"X": ...}}` 包裹层才是一个节点：在这一层剥掉字面量外的显式转换
    // 与 varchar 列的 `(col)::text`（文本只剥根层，见 strip_literal_casts），并做同义写法归一。
    if value.get("node").is_some() {
        if let Some(("TypeCast", body)) = node_variant(&value)
            && let Some(arg) = body.get("arg")
        {
            if matches!(node_variant(arg), Some(("AConst", _))) {
                return normalize(arg.clone(), ctx);
            }
            if is_cast_of_context_column(arg, body, ctx) {
                return normalize(arg.clone(), ctx);
            }
            // `ARRAY[1,2]::bigint[]` 与 pg_dump 输出 `ARRAY[(1)::bigint, (2)::bigint]` 是同一结构：
            // 数组构造器外层的类型转换在归一里剥掉（元素上的字面量 cast 会被下一层剥掉）
            if matches!(node_variant(arg), Some(("AArrayExpr", _))) {
                return normalize(arg.clone(), ctx);
            }
        }
        return unify(&value).unwrap_or(value);
    }
    value
}

/// `(col)::T` 且 T 与上下文里该列允许剥离的类型一致（无 typmod/数组）。
fn is_cast_of_context_column(arg: &Value, cast_body: &Value, ctx: &ExprContext) -> bool {
    let Some(("ColumnRef", column_ref)) = node_variant(arg) else {
        return false;
    };
    let Some(fields) = column_ref.get("fields").and_then(Value::as_array) else {
        return false;
    };
    let [field] = fields.as_slice() else {
        return false;
    };
    let Some(("String", _)) = node_variant(field) else {
        return false;
    };
    let Some(name) = field
        .get("node")
        .and_then(|n| n.get("String"))
        .and_then(|s| s.get("sval"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    let Some(expected) = ctx.expected_cast(name) else {
        return false;
    };
    let Some(type_name) = cast_body.get("type_name") else {
        return false;
    };
    let names = type_name
        .get("names")
        .and_then(Value::as_array)
        .and_then(|n| n.last())
        .and_then(node_variant)
        .filter(|(kind, _)| *kind == "String")
        .and_then(|(_, s)| s.get("sval"))
        .and_then(Value::as_str);
    names == Some(expected)
        && type_name
            .get("typmods")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
        && type_name
            .get("array_bounds")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
}

/// 取节点变体：`{"node": {"X": {...}}}` 的包裹层，或 `{"X": {...}}` 本身。
fn node_variant(value: &Value) -> Option<(&str, &Value)> {
    fn single(candidate: &Value) -> Option<(&str, &Value)> {
        let obj = candidate.as_object()?;
        if obj.len() != 1 {
            return None;
        }
        let (name, body) = obj.iter().next()?;
        body.as_object()?;
        Some((name.as_str(), body))
    }
    value.get("node").and_then(single).or_else(|| single(value))
}

fn aexpr_field<'a>(body: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    body.get(key)
}

fn op_name(body: &Map<String, Value>) -> String {
    body.get("name")
        .and_then(|n| n.as_array())
        .and_then(|items| items.first())
        .and_then(|first| node_variant(first))
        .filter(|(name, _)| *name == "String")
        .and_then(|(_, sval)| sval.get("sval"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// `List{items}` 容器里的元素列表。
fn list_items(value: &Value) -> Option<&Vec<Value>> {
    value
        .get("List")
        .or_else(|| value.get("node")?.get("List"))?
        .get("items")?
        .as_array()
}

/// `AArrayExpr{elements}`，允许外面套一层 `(ARRAY[...])::text[]` 这样的转换。
fn array_elements(value: &Value) -> Option<&Vec<Value>> {
    let array = value
        .get("AArrayExpr")
        .or_else(|| value.get("node")?.get("AArrayExpr"))
        .or_else(|| {
            let cast = value
                .get("TypeCast")
                .or_else(|| value.get("node")?.get("TypeCast"))?;
            cast.get("arg")?.get("node")?.get("AArrayExpr")
        })?;
    array.get("elements")?.as_array()
}

/// `IN (...)` / `NOT IN (...)` / `= ANY (ARRAY[...])` / `<> ALL (ARRAY[...])`：
/// 归一为 `{"in": [lhs, items...]}` 或 `{"not_in": [lhs, items...]}`，操作符参与身份。
fn unify_in(body: &Map<String, Value>) -> Option<Value> {
    let kind = body.get("kind").and_then(Value::as_i64)?;
    let negated = match (kind, op_name(body).as_str()) {
        (7, "=") => false,
        (7, "<>") => true,
        (2, "=") => false,
        (3, "<>") => true,
        _ => return None,
    };
    let lhs = aexpr_field(body, "lexpr")?;
    let rexpr = aexpr_field(body, "rexpr")?;
    let items: Vec<Value> = match kind {
        7 => list_items(rexpr)?.clone(),
        _ => array_elements(rexpr)?.clone(),
    };
    let mut parts = vec![lhs.clone()];
    parts.extend(items);
    Some(Value::Object(
        [(
            if negated { "not_in" } else { "in" }.to_owned(),
            Value::Array(parts),
        )]
        .into_iter()
        .collect(),
    ))
}

/// `BETWEEN lo AND hi` ↔ `(x >= lo) AND (x <= hi)` → `{"between": [x, lo, hi]}`。
fn unify_between(body: &Map<String, Value>) -> Option<Value> {
    let (lhs, lo, hi) = if matches!(
        body.get("kind").and_then(Value::as_i64),
        Some(11) | Some(12)
    ) {
        let lhs = aexpr_field(body, "lexpr")?;
        let items = list_items(aexpr_field(body, "rexpr")?)?;
        (lhs.clone(), items.first()?.clone(), items.get(1)?.clone())
    } else if body.get("boolop").and_then(Value::as_i64) == Some(1) {
        let args = body.get("args")?.as_array()?;
        let [first, second] = args.as_slice() else {
            return None;
        };
        let first_body = node_variant(first)?.1.as_object()?;
        let second_body = node_variant(second)?.1.as_object()?;
        let is_op = |b: &Map<String, Value>, op: &str| {
            b.get("kind").and_then(Value::as_i64) == Some(1) && op_name(b) == op
        };
        if !(is_op(first_body, ">=") && is_op(second_body, "<=")) {
            return None;
        }
        let lhs = aexpr_field(first_body, "lexpr")?;
        let lhs2 = aexpr_field(second_body, "lexpr")?;
        if normalize(lhs.clone(), &ExprContext::default())
            != normalize(lhs2.clone(), &ExprContext::default())
        {
            return None;
        }
        (
            lhs.clone(),
            aexpr_field(first_body, "rexpr")?.clone(),
            aexpr_field(second_body, "rexpr")?.clone(),
        )
    } else {
        return None;
    };
    Some(Value::Object(
        [("between".to_owned(), Value::Array(vec![lhs, lo, hi]))]
            .into_iter()
            .collect(),
    ))
}

fn unify(value: &Value) -> Option<Value> {
    let (name, body) = node_variant(value)?;
    let body = body.as_object()?;
    match name {
        "AExpr" => {
            let kind = body.get("kind").and_then(Value::as_i64)?;
            match kind {
                7 | 2 | 3 => unify_in(body),
                11 => unify_between(body),
                12 => unify_between(body)
                    .map(|inner| Value::Object([("not".to_owned(), inner)].into_iter().collect())),
                9 => Some(Value::Object(
                    [(
                        "ilike".to_owned(),
                        Value::Array(vec![body.get("lexpr")?.clone(), body.get("rexpr")?.clone()]),
                    )]
                    .into_iter()
                    .collect(),
                )),
                8 => Some(Value::Object(
                    [(
                        "like".to_owned(),
                        Value::Array(vec![body.get("lexpr")?.clone(), body.get("rexpr")?.clone()]),
                    )]
                    .into_iter()
                    .collect(),
                )),
                1 => match op_name(body).as_str() {
                    "~~*" => Some(Value::Object(
                        [(
                            "ilike".to_owned(),
                            Value::Array(vec![
                                body.get("lexpr")?.clone(),
                                body.get("rexpr")?.clone(),
                            ]),
                        )]
                        .into_iter()
                        .collect(),
                    )),
                    "~~" => Some(Value::Object(
                        [(
                            "like".to_owned(),
                            Value::Array(vec![
                                body.get("lexpr")?.clone(),
                                body.get("rexpr")?.clone(),
                            ]),
                        )]
                        .into_iter()
                        .collect(),
                    )),
                    _ => None,
                },
                _ => None,
            }
        }
        "BoolExpr" => {
            let boolop = body.get("boolop").and_then(Value::as_i64)?;
            match boolop {
                1 => unify_between(body),
                3 => {
                    // NOT (x >= lo AND x <= hi)  ↔  NOT BETWEEN（子节点已归一成 between）
                    let args = body.get("args")?.as_array()?;
                    let [only] = args.as_slice() else {
                        return None;
                    };
                    if only.get("between").is_some() {
                        Some(Value::Object(
                            [("not".to_owned(), only.clone())].into_iter().collect(),
                        ))
                    } else {
                        None
                    }
                }
                _ => None,
            }
        }
        "FuncCall" => {
            // now()  ↔  CURRENT_TIMESTAMP（pg_dump 把 CURRENT_TIMESTAMP 存成 now()）
            let names = body.get("funcname")?.as_array()?;
            let last = names
                .last()
                .and_then(node_variant)
                .filter(|(n, _)| *n == "String")
                .and_then(|(_, s)| s.get("sval"))
                .and_then(Value::as_str);
            if last == Some("now")
                && body
                    .get("args")
                    .and_then(Value::as_array)
                    .is_none_or(Vec::is_empty)
            {
                return Some(Value::Object(
                    [("now".to_owned(), Value::Bool(true))]
                        .into_iter()
                        .collect(),
                ));
            }
            None
        }
        "SqlvalueFunction" => {
            // op = 4 为 CURRENT_TIMESTAMP（探针实测）。
            if body.get("op").and_then(Value::as_i64) == Some(4) {
                return Some(Value::Object(
                    [("now".to_owned(), Value::Bool(true))]
                        .into_iter()
                        .collect(),
                ));
            }
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_exprs(sql: &str, ctx: &ExprContext) -> Vec<PgExpr> {
        let parsed = pg_query::parse(sql, 0).unwrap();
        let mut out = Vec::new();
        let mut stack = parsed
            .protobuf
            .stmts
            .iter()
            .filter_map(|s| s.stmt.as_deref().cloned())
            .collect::<Vec<_>>();
        while let Some(n) = stack.pop() {
            if matches!(
                n.node.as_ref(),
                Some(
                    NodeEnum::AExpr(_)
                        | NodeEnum::FuncCall(_)
                        | NodeEnum::TypeCast(_)
                        | NodeEnum::BoolExpr(_)
                        | NodeEnum::SqlvalueFunction(_)
                )
            ) {
                out.push(expr(&n, ctx).unwrap());
                continue;
            }
            stack.extend(direct_children(&n));
        }
        out.reverse();
        out
    }

    fn direct_children(node: &Node) -> Vec<Node> {
        let mut out = Vec::new();
        let Some(en) = node.node.as_ref() else {
            return out;
        };
        match en {
            NodeEnum::CreateStmt(c) => out.extend(c.table_elts.iter().cloned()),
            NodeEnum::ColumnDef(c) => {
                out.extend(c.constraints.iter().cloned());
                out.extend(c.raw_default.as_deref().cloned());
            }
            NodeEnum::Constraint(c) => out.extend(c.raw_expr.as_deref().cloned()),
            NodeEnum::AExpr(ae) => {
                out.extend(ae.lexpr.as_deref().cloned());
                out.extend(ae.rexpr.as_deref().cloned());
            }
            NodeEnum::BoolExpr(b) => out.extend(b.args.iter().cloned()),
            NodeEnum::List(l) => out.extend(l.items.iter().cloned()),
            NodeEnum::AArrayExpr(a) => out.extend(a.elements.iter().cloned()),
            NodeEnum::TypeCast(tc) => out.extend(tc.arg.as_deref().cloned()),
            NodeEnum::FuncCall(f) => out.extend(f.args.iter().cloned()),
            _ => {}
        }
        out
    }

    fn fingerprint_of_first(sql: &str) -> PgExpr {
        let mut all = parse_exprs(sql, &ExprContext::default());
        assert!(!all.is_empty(), "no expression in {sql}");
        all.remove(0)
    }

    #[test]
    fn in_list_equals_any_array_with_cast_literals() {
        let raw = parse_exprs(
            "CREATE TABLE t (a text CHECK (status IN ('new', 'paid')), b text CHECK (name ILIKE 'x%'), c int CHECK (c BETWEEN 1 AND 5), d timestamptz DEFAULT now(), e text DEFAULT 'x'::text)",
            &ExprContext::default(),
        );
        let dumped = parse_exprs(
            "CREATE TABLE t (a text CHECK ((status = ANY (ARRAY['new'::text, 'paid'::text]))), b text CHECK ((name ~~* 'x%'::text)), c int CHECK (((c >= 1) AND (c <= 5))), d timestamptz DEFAULT now(), e text DEFAULT 'x'::text)",
            &ExprContext::default(),
        );
        assert_eq!(raw.len(), 5, "{raw:?}");
        assert_eq!(dumped.len(), 5, "{dumped:?}");
        for (r, d) in raw.iter().zip(dumped.iter()) {
            assert_eq!(
                r.fingerprint, d.fingerprint,
                "raw={} dumped={}",
                r.sql, d.sql
            );
        }
        assert_eq!(raw[0].sql, "status IN ('new', 'paid')");
        assert_eq!(raw[4].sql, "'x'");
    }

    #[test]
    fn in_and_not_in_are_distinct_and_match_pg_dump_any_all_forms() {
        let positive =
            fingerprint_of_first("CREATE TABLE t (c varchar(20), CHECK (c IN ('x', 'y')))");
        let negative =
            fingerprint_of_first("CREATE TABLE t (c varchar(20), CHECK (c NOT IN ('p', 'q')))");
        assert_ne!(positive.fingerprint, negative.fingerprint);
        // pg_get_constraintdef 的实际输出（varchar 列）：(c)::text = ANY ((ARRAY[...])::text[])
        let ctx = ExprContext::new(vec![("c".to_owned(), "text".to_owned())]);
        let raw_in = parse_exprs(
            "CREATE TABLE t (c varchar(20), CHECK (c IN ('x', 'y')))",
            &ctx,
        );
        let raw_not_in = parse_exprs(
            "CREATE TABLE t (c varchar(20), CHECK (c NOT IN ('p', 'q')))",
            &ctx,
        );
        let dumped_in = parse_exprs(
            "CREATE TABLE t (c varchar(20), CHECK (((c)::text = ANY ((ARRAY['x'::character varying, 'y'::character varying])::text[]))))",
            &ctx,
        );
        let dumped_not_in = parse_exprs(
            "CREATE TABLE t (c varchar(20), CHECK (((c)::text <> ALL ((ARRAY['p'::character varying, 'q'::character varying])::text[]))))",
            &ctx,
        );
        assert_eq!(
            raw_in[0].fingerprint, dumped_in[0].fingerprint,
            "IN: {} vs {}",
            raw_in[0].sql, dumped_in[0].sql
        );
        assert_eq!(
            raw_not_in[0].fingerprint, dumped_not_in[0].fingerprint,
            "NOT IN: {} vs {}",
            raw_not_in[0].sql, dumped_not_in[0].sql
        );
        assert_ne!(raw_in[0].fingerprint, dumped_not_in[0].fingerprint);
        assert_ne!(raw_not_in[0].fingerprint, dumped_in[0].fingerprint);
        // `<> ANY` 与 `<> ALL` 不是同一语义，不得归一
        let any = fingerprint_of_first("CREATE TABLE t (c int, CHECK (c <> ANY (ARRAY[1, 2])))");
        let all = fingerprint_of_first("CREATE TABLE t (c int, CHECK (c <> ALL (ARRAY[1, 2])))");
        let not_in = fingerprint_of_first("CREATE TABLE t (c int, CHECK (c NOT IN (1, 2)))");
        assert_eq!(all.fingerprint, not_in.fingerprint);
        assert_ne!(any.fingerprint, all.fingerprint);
    }

    #[test]
    fn varchar_column_text_cast_is_stripped_only_with_column_context() {
        let ctx = ExprContext::new(vec![
            ("vc".to_owned(), "text".to_owned()),
            ("Status".to_owned(), "text".to_owned()),
        ]);
        let raw = parse_exprs(
            "CREATE TABLE t (vc varchar(10), CHECK (vc = 'hello'))",
            &ctx,
        );
        let dumped = parse_exprs(
            "CREATE TABLE t (vc varchar(10), CHECK (((vc)::text = 'hello'::text)))",
            &ctx,
        );
        assert_eq!(raw[0].fingerprint, dumped[0].fingerprint);
        // 大小写不敏感匹配列名
        let raw = parse_exprs(
            "CREATE TABLE t (\"Status\" varchar(10), CHECK (\"Status\" <> 'x'))",
            &ctx,
        );
        let dumped = parse_exprs(
            "CREATE TABLE t (\"Status\" varchar(10), CHECK (((\"Status\")::text <> 'x'::text)))",
            &ctx,
        );
        assert_eq!(raw[0].fingerprint, dumped[0].fingerprint);
        // 没有列上下文、或列不是 varchar（如 int）时不能剥：`(i)::text = '1'` 与 `i = '1'` 语义不同
        let no_ctx = ExprContext::default();
        let a = parse_exprs("CREATE TABLE t (i int, CHECK (i::text = '1'))", &no_ctx);
        let b = parse_exprs("CREATE TABLE t (i int, CHECK (i = '1'))", &no_ctx);
        assert_ne!(a[0].fingerprint, b[0].fingerprint);
        // 非 text 目标、带 typmod/数组的 cast 不剥
        let c = parse_exprs(
            "CREATE TABLE t (vc varchar(10), CHECK (vc::varchar(5) = 'x'))",
            &ctx,
        );
        let d = parse_exprs("CREATE TABLE t (vc varchar(10), CHECK (vc = 'x'))", &ctx);
        assert_ne!(c[0].fingerprint, d[0].fingerprint);
    }

    #[test]
    fn between_and_not_between_normalize() {
        let raw = parse_exprs(
            "CREATE TABLE t (c int CHECK (c BETWEEN 1 AND 5), d int CHECK (d NOT BETWEEN 2 AND 3))",
            &ExprContext::default(),
        );
        let dumped = parse_exprs(
            "CREATE TABLE t (c int CHECK (((c >= 1) AND (c <= 5))), d int CHECK (NOT (((d >= 2) AND (d <= 3)))))",
            &ExprContext::default(),
        );
        assert_eq!(raw[0].fingerprint, dumped[0].fingerprint);
        assert_eq!(raw[1].fingerprint, dumped[1].fingerprint);
        assert_ne!(raw[0].fingerprint, raw[1].fingerprint);
    }

    #[test]
    fn current_timestamp_equals_now_and_locations_are_ignored() {
        let a = fingerprint_of_first("CREATE TABLE t (d timestamptz DEFAULT CURRENT_TIMESTAMP)");
        let b = fingerprint_of_first("CREATE TABLE t (d   timestamptz  DEFAULT now()   )");
        assert_eq!(a.fingerprint, b.fingerprint);
        assert_eq!(a.sql, "now()");
        assert_eq!(b.sql, "now()");
    }

    #[test]
    fn canonical_sql_keeps_casts_and_rewrites_operators_only_outside_strings() {
        // 字面量 cast 保留（类型信息在 ARRAY/枚举等上下文是必需的）
        assert_eq!(canonical_sql("'x'::text"), "'x'::text");
        assert_eq!(canonical_sql("('{}'::jsonb)"), "('{}'::jsonb)");
        assert_eq!(
            canonical_sql("nextval('public.t_id_seq'::regclass)"),
            "nextval('public.t_id_seq'::regclass)"
        );
        // 操作符改写只发生在字符串外
        assert_eq!(
            canonical_sql("name ~~* 'x%'::text"),
            "name ILIKE 'x%'::text"
        );
        assert_eq!(
            canonical_sql("name !~~* 'x%'::text"),
            "name !~~* 'x%'::text"
        );
        assert_eq!(canonical_sql("current_timestamp"), "now()");
        assert_eq!(
            canonical_sql("'current_timestamp ::text'"),
            "'current_timestamp ::text'"
        );
    }

    #[test]
    fn different_expressions_have_different_fingerprints() {
        let a = fingerprint_of_first("CREATE TABLE t (c int CHECK (c > 0))");
        let b = fingerprint_of_first("CREATE TABLE t (c int CHECK (c > 1))");
        assert_ne!(a.fingerprint, b.fingerprint);
    }

    #[test]
    fn fingerprint_is_stable() {
        let a = fingerprint_of_first("CREATE TABLE t (c int CHECK (c > 0))");
        let b = fingerprint_of_first("CREATE TABLE t (c int CHECK (c > 0))");
        assert_eq!(a.fingerprint, b.fingerprint);
        assert_eq!(a.fingerprint.len(), 64);
    }
}
