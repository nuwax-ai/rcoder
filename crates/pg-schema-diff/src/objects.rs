//! 独立对象的解析：扩展、序列、枚举、域、索引定义、分区键/边界，以及
//! `WITH (...)` 选项的归一化。

use pg_query::protobuf::node::Node as NodeEnum;
use pg_query::protobuf::{
    CreateDomainStmt, CreateEnumStmt, CreateExtensionStmt, DefElem, IndexElem, Node,
    PartitionBoundSpec, PartitionElem, PartitionSpec, SortByDir, SortByNulls,
};
use shared_types::pg_schema::model::PartitionSpec as ModelPartitionSpec;
use shared_types::pg_schema::model::*;

use crate::error::{SnapshotInvalid, SnapshotResult};
use crate::expr;
use crate::names::{self, NameContext};

/// 按名字/类型链找域定义（`names` 是已去 `pg_catalog.` 的类型名链）。
fn find_domain<'a>(data_type: &PgType, domains: &'a [PgDomain]) -> Option<&'a PgDomain> {
    let name = data_type.names.last()?;
    domains
        .iter()
        .find(|d| d.name == *name && (data_type.names.len() == 1 || d.schema == data_type.names[0]))
}

/// 列类型对应的“分析器/ruleutils 会补的显式 cast 目标”：
/// - varchar/text 列补 `::text`（text 上是恒等 cast）；
/// - 域列补 `::<基类型>`（pg_get_constraintdef 会把域列强制成基类型）。
fn cast_target_for_type(data_type: &PgType, domains: &[PgDomain]) -> Option<String> {
    let name = data_type.names.last()?;
    if matches!(name.as_str(), "varchar" | "text") {
        return Some("text".to_owned());
    }
    let domain = find_domain(data_type, domains)?;
    let base = &domain.base_type;
    let base_name = base.names.last()?;
    if matches!(base_name.as_str(), "varchar" | "text") {
        return Some("text".to_owned());
    }
    if find_domain(base, domains).is_some() {
        // 域套域：递归到最终基类型
        return cast_target_for_type(base, domains);
    }
    Some(base_name.clone())
}

/// 表达式的列 cast 上下文：(列名, 允许剥掉的 cast 目标类型)。
pub(crate) fn cast_context(columns: &[PgColumn], domains: &[PgDomain]) -> expr::ExprContext {
    let mut out = Vec::new();
    for column in columns {
        if let Some(target) = cast_target_for_type(&column.data_type, domains) {
            out.push((column.name.clone(), target));
        }
    }
    expr::ExprContext::new(out)
}

/// 域的伪列 `VALUE`：基类型为 varchar/text 时 pg_get_constraintdef 会补 `(VALUE)::text`。
pub(crate) fn domain_cast_context(base_type: &PgType) -> expr::ExprContext {
    let name = base_type.names.last().map(String::as_str).unwrap_or("");
    if matches!(name, "varchar" | "text") {
        expr::ExprContext::new(vec![("value".to_owned(), "text".to_owned())])
    } else {
        expr::ExprContext::default()
    }
}

/// `WITH (...)` / 序列选项：返回 `(defname, Option<值文本>)`。
pub(crate) fn defelem_of(node: &Node) -> Option<(&DefElem, &Node)> {
    match node.node.as_ref()? {
        NodeEnum::DefElem(d) => Some((d, node)),
        _ => None,
    }
}

/// DefElem 的参数值归一为文本：字符串去引号取 sval、整数/浮点/布尔按字面；
/// 无参数（`NO CYCLE`、`OWNED BY NONE`、`CASCADE`）为 None。
pub(crate) fn defelem_value(node: &Node) -> Option<String> {
    match node.node.as_ref()? {
        NodeEnum::String(s) => Some(s.sval.clone()),
        NodeEnum::Integer(i) => Some(i.ival.to_string()),
        NodeEnum::Float(f) => Some(f.fval.clone()),
        NodeEnum::Boolean(b) => Some(b.boolval.to_string()),
        _ => None,
    }
}

/// `WITH (a = 'x', b = 2)` → 有序去重的 map（值已去引号）。
pub(crate) fn options_map(nodes: &[Node]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for node in nodes {
        if let Some((d, _)) = defelem_of(node) {
            out.insert(
                d.defname.to_lowercase(),
                d.arg.as_deref().and_then(defelem_value).unwrap_or_default(),
            );
        }
    }
    out
}

use std::collections::BTreeMap;

/// 扩展选项：`schema`/`version`。
pub(crate) fn extension(stmt: &CreateExtensionStmt, ctx: &NameContext<'_>) -> PgExtension {
    let mut schema = None;
    let mut version = None;
    for node in &stmt.options {
        if let Some((d, _)) = defelem_of(node) {
            match d.defname.as_str() {
                "schema" | "schemas" => {
                    schema = d
                        .arg
                        .as_deref()
                        .and_then(names::string_of)
                        .map(str::to_lowercase);
                }
                "version" | "old_version" => {
                    version = d
                        .arg
                        .as_deref()
                        .and_then(names::string_of)
                        .map(str::to_owned);
                }
                _ => {}
            }
        }
    }
    let _ = ctx;
    PgExtension {
        name: stmt.extname.to_lowercase(),
        version,
        schema,
    }
}

/// 序列选项（`CreateSeqStmt`/`AlterSeqStmt`）。
#[derive(Debug, Default, Clone)]
pub(crate) struct SequenceOptions {
    pub data_type: Option<String>,
    pub increment: Option<i64>,
    pub min_value: Option<Option<i64>>,
    pub max_value: Option<Option<i64>>,
    pub start: Option<Option<i64>>,
    pub cache: Option<i64>,
    pub cycle: Option<bool>,
    pub owned_by: Option<Option<(QualifiedName, String)>>,
}

fn integer_arg(node: &Node) -> Option<i64> {
    match node.node.as_ref()? {
        NodeEnum::Integer(i) => Some(i.ival as i64),
        NodeEnum::Float(f) => f.fval.parse().ok(),
        NodeEnum::String(s) => s.sval.parse().ok(),
        _ => None,
    }
}

/// 解析序列选项列表。
pub(crate) fn sequence_options(
    nodes: &[Node],
    ctx: &NameContext<'_>,
) -> SnapshotResult<SequenceOptions> {
    let mut out = SequenceOptions::default();
    for node in nodes {
        let Some((d, _)) = defelem_of(node) else {
            return Err(SnapshotInvalid::new("unsupported sequence option"));
        };
        let arg = d.arg.as_deref();
        match d.defname.as_str() {
            "as" => {
                let ty = arg.and_then(|n| n.node.as_ref()).and_then(|en| match en {
                    NodeEnum::TypeName(tn) => names::pg_type(tn).ok(),
                    _ => None,
                });
                let Some(ty) = ty else {
                    return Err(SnapshotInvalid::new("unsupported sequence data type"));
                };
                out.data_type = Some(ty.names.join("."));
            }
            "increment" | "increment_by" => out.increment = arg.and_then(integer_arg),
            "minvalue" => out.min_value = Some(arg.and_then(integer_arg)),
            "maxvalue" => out.max_value = Some(arg.and_then(integer_arg)),
            "start" => out.start = Some(arg.and_then(integer_arg)),
            "cache" => out.cache = arg.and_then(integer_arg),
            "cycle" => {
                out.cycle = Some(match arg.and_then(|n| n.node.as_ref()) {
                    None => true,
                    Some(NodeEnum::Boolean(b)) => b.boolval,
                    Some(NodeEnum::Integer(i)) => i.ival != 0,
                    Some(NodeEnum::String(s)) => {
                        s.sval.eq_ignore_ascii_case("true") || s.sval == "1"
                    }
                    _ => true,
                })
            }
            "owned_by" => {
                out.owned_by = Some(arg.and_then(|n| owned_by(n, ctx).ok().flatten()));
            }
            // identity 序列名（`ADD GENERATED ... AS IDENTITY (SEQUENCE NAME ...)`）不参与结构
            "sequence_name" => {}
            // ALTER SEQUENCE ... RESTART 是数据操作，不属于结构
            "restart" => {}
            other => {
                return Err(SnapshotInvalid::new(format!(
                    "unsupported sequence option {other:?}"
                )));
            }
        }
    }
    Ok(out)
}

fn owned_by(node: &Node, ctx: &NameContext<'_>) -> SnapshotResult<Option<(QualifiedName, String)>> {
    let items = match node.node.as_ref() {
        Some(NodeEnum::List(l)) => l.items.clone(),
        _ => return Err(SnapshotInvalid::new("unsupported OWNED BY target")),
    };
    let parts = names::string_list(&items);
    match parts.as_slice() {
        [column] => Ok(Some((
            QualifiedName::new(ctx.default_schema, column.to_lowercase()),
            column.to_lowercase(),
        ))),
        [table, column] => Ok(Some((
            QualifiedName::new(ctx.default_schema, table.to_lowercase()),
            column.to_lowercase(),
        ))),
        [schema, table, column] => Ok(Some((
            QualifiedName::new(schema.to_lowercase(), table.to_lowercase()),
            column.to_lowercase(),
        ))),
        _ => Err(SnapshotInvalid::new("unsupported OWNED BY target")),
    }
}

/// 序列数据类型的默认边界。
pub(crate) fn sequence_bounds(data_type: &str) -> (i64, i64) {
    match data_type {
        "int2" | "smallint" => (1, 32767),
        "int4" | "integer" | "int" => (1, 2_147_483_647),
        _ => (1, 9_223_372_036_854_775_807),
    }
}

/// 由序列选项得到有效值（未写的选项按数据类型默认补齐，与 pg_dump 的显式输出等价）。
pub(crate) fn effective_sequence(
    qualified: QualifiedName,
    options: &SequenceOptions,
) -> PgSequence {
    let data_type = options
        .data_type
        .clone()
        .unwrap_or_else(|| "int8".to_owned());
    let (default_min, default_max) = sequence_bounds(&data_type);
    let increment = options.increment.unwrap_or(1);
    let min_value = options.min_value.unwrap_or(None).unwrap_or(default_min);
    let max_value = options.max_value.unwrap_or(None).unwrap_or(default_max);
    let start =
        options
            .start
            .unwrap_or(None)
            .unwrap_or(if increment < 0 { max_value } else { min_value });
    PgSequence {
        schema: qualified.schema,
        name: qualified.name,
        data_type,
        increment,
        min_value,
        max_value,
        start,
        cache: options.cache.unwrap_or(1),
        cycle: options.cycle.unwrap_or(false),
        owned_by: options
            .owned_by
            .clone()
            .flatten()
            .map(|(table, column)| ColumnRef { table, column }),
    }
}

/// identity 列隐式序列的有效选项：未写的按列类型默认边界补齐（与 pg_dump 显式输出等价）。
pub(crate) fn effective_identity_sequence(
    column_type: &PgType,
    options: &SequenceOptions,
) -> IdentitySequence {
    let data_type = column_type
        .names
        .last()
        .map(String::as_str)
        .unwrap_or("int8");
    let (default_min, default_max) = sequence_bounds(data_type);
    let increment = options.increment.unwrap_or(1);
    let min_value = options.min_value.unwrap_or(None).unwrap_or(default_min);
    let max_value = options.max_value.unwrap_or(None).unwrap_or(default_max);
    let start =
        options
            .start
            .unwrap_or(None)
            .unwrap_or(if increment < 0 { max_value } else { min_value });
    IdentitySequence {
        start,
        increment,
        min_value,
        max_value,
        cache: options.cache.unwrap_or(1),
        cycle: options.cycle.unwrap_or(false),
    }
}

/// 把 `ALTER COLUMN ... SET <sequence_option>` 应用到 identity 序列选项。
pub(crate) fn apply_identity_options(
    seq: &mut IdentitySequence,
    options: &SequenceOptions,
    column_type: &PgType,
) {
    let data_type = column_type
        .names
        .last()
        .map(String::as_str)
        .unwrap_or("int8");
    let (default_min, default_max) = sequence_bounds(data_type);
    if let Some(v) = options.increment {
        seq.increment = v;
    }
    if let Some(v) = options.min_value {
        seq.min_value = v.unwrap_or(default_min);
    }
    if let Some(v) = options.max_value {
        seq.max_value = v.unwrap_or(default_max);
    }
    if let Some(v) = options.start {
        seq.start = v.unwrap_or(if seq.increment < 0 {
            seq.max_value
        } else {
            seq.min_value
        });
    }
    if let Some(v) = options.cache {
        seq.cache = v;
    }
    if let Some(v) = options.cycle {
        seq.cycle = v;
    }
}

/// 修改已有序列（`ALTER SEQUENCE`）。
pub(crate) fn apply_sequence_options(seq: &mut PgSequence, options: &SequenceOptions) {
    if let Some(ty) = &options.data_type {
        seq.data_type = ty.clone();
    }
    if let Some(v) = options.increment {
        seq.increment = v;
    }
    if let Some(v) = options.min_value {
        seq.min_value = v.unwrap_or(sequence_bounds(&seq.data_type).0);
    }
    if let Some(v) = options.max_value {
        seq.max_value = v.unwrap_or(sequence_bounds(&seq.data_type).1);
    }
    if let Some(v) = options.start {
        seq.start = v.unwrap_or(seq.min_value);
    }
    if let Some(v) = options.cache {
        seq.cache = v;
    }
    if let Some(v) = options.cycle {
        seq.cycle = v;
    }
    if let Some(v) = options.owned_by.clone() {
        seq.owned_by = v.map(|(table, column)| ColumnRef { table, column });
    }
}

/// 枚举（`CREATE TYPE ... AS ENUM`）。
pub(crate) fn enumeration(stmt: &CreateEnumStmt, ctx: &NameContext<'_>) -> SnapshotResult<PgEnum> {
    let qualified = qualified_from_strings(&stmt.type_name, ctx)?;
    let labels = names::string_list(&stmt.vals);
    let mut seen = std::collections::BTreeSet::new();
    if let Some(duplicate) = labels.iter().find(|l| !seen.insert((*l).clone())) {
        return Err(SnapshotInvalid::new(format!(
            "enum label {duplicate} is declared twice on type {}",
            qualified.display()
        )));
    }
    Ok(PgEnum {
        schema: qualified.schema,
        name: qualified.name,
        labels,
    })
}

/// 字符串列表 `["public", "order_kind"]` → 限定名（未限定补默认 schema，小写）。
pub(crate) fn qualified_from_strings(
    nodes: &[Node],
    ctx: &NameContext<'_>,
) -> SnapshotResult<QualifiedName> {
    let parts: Vec<String> = nodes
        .iter()
        .filter_map(names::string_of)
        .map(str::to_owned)
        .collect();
    match parts.as_slice() {
        [name] => Ok(QualifiedName::new(ctx.default_schema, name.to_lowercase())),
        [schema, name] => Ok(QualifiedName::new(
            schema.to_lowercase(),
            name.to_lowercase(),
        )),
        _ => Err(SnapshotInvalid::new("unsupported qualified name")),
    }
}

/// 域（`CREATE DOMAIN`）。
pub(crate) fn domain(stmt: &CreateDomainStmt, ctx: &NameContext<'_>) -> SnapshotResult<PgDomain> {
    let qualified = qualified_from_strings(&stmt.domainname, ctx)?;
    let base_type = stmt
        .type_name
        .as_ref()
        .ok_or_else(|| SnapshotInvalid::new("domain without base type"))
        .and_then(names::pg_type)?;
    let cast = domain_cast_context(&base_type);
    let mut not_null = false;
    let mut default = None;
    let mut checks = Vec::new();
    for node in &stmt.constraints {
        let Some(constraint) = constraint_of(node) else {
            return Err(SnapshotInvalid::new("unsupported domain constraint"));
        };
        match constraint.contype() {
            pg_query::protobuf::ConstrType::ConstrNotnull => not_null = true,
            pg_query::protobuf::ConstrType::ConstrDefault => {
                default = Some(expr::expr(
                    constraint
                        .raw_expr
                        .as_deref()
                        .ok_or_else(|| SnapshotInvalid::new("domain default without expression"))?,
                    &cast,
                )?);
            }
            pg_query::protobuf::ConstrType::ConstrCheck => checks.push(PgConstraint {
                kind: ConstraintKind::Check,
                name: Some(if constraint.conname.is_empty() {
                    format!("{}_check", qualified.name)
                } else {
                    constraint.conname.clone()
                }),
                name_is_generated: constraint.conname.is_empty(),
                columns: vec![],
                expression: Some(expr::expr(
                    constraint
                        .raw_expr
                        .as_deref()
                        .ok_or_else(|| SnapshotInvalid::new("domain check without expression"))?,
                    &cast,
                )?),
                foreign_key: None,
                deferrable: constraint.deferrable,
                initially_deferred: constraint.initdeferred,
                nulls_not_distinct: false,
                no_inherit: constraint.is_no_inherit,
                not_valid: constraint.skip_validation,
                index: None,
            }),
            other => {
                return Err(SnapshotInvalid::new(format!(
                    "unsupported domain constraint type {other:?}"
                )));
            }
        }
    }
    Ok(PgDomain {
        schema: qualified.schema,
        name: qualified.name,
        base_type,
        not_null,
        default,
        checks,
    })
}

pub(crate) fn constraint_of(node: &Node) -> Option<&pg_query::protobuf::Constraint> {
    match node.node.as_ref()? {
        NodeEnum::Constraint(c) => Some(c),
        _ => None,
    }
}

pub(crate) fn column_def_of(node: &Node) -> Option<&pg_query::protobuf::ColumnDef> {
    match node.node.as_ref()? {
        NodeEnum::ColumnDef(c) => Some(c),
        _ => None,
    }
}

/// IndexElem → 模型列定义；`columns` 用于把索引里的列名解析回表里的大小写形式。
pub(crate) fn index_column(
    elem: &IndexElem,
    table_columns: &[PgColumn],
    domains: &[PgDomain],
    ctx: &NameContext<'_>,
) -> SnapshotResult<IndexColumn> {
    let cast = cast_context(table_columns, domains);
    let target = if elem.name.is_empty() {
        let expr = elem
            .expr
            .as_deref()
            .ok_or_else(|| SnapshotInvalid::new("index element without column or expression"))?;
        IndexTarget::Expression {
            expr: expr::expr(expr, &cast)?,
        }
    } else {
        IndexTarget::Column {
            name: names::resolve_column_name(table_columns, &elem.name),
        }
    };
    let opclass_parts: Vec<String> = names::string_list(&elem.opclass)
        .into_iter()
        .filter(|p| p != "pg_catalog")
        .map(|p| p.to_lowercase())
        .collect();
    // 排序/NULL 位置归一为有效值：缺省 ASC → NULLS LAST，DESC → NULLS FIRST，
    // 这样 `b DESC` 与 pg_dump 的 `b DESC NULLS FIRST` 相等。
    let ordering = match elem.ordering() {
        SortByDir::SortbyDesc => SortOrder::Desc,
        SortByDir::SortbyAsc
        | SortByDir::SortbyDefault
        | SortByDir::SortbyUsing
        | SortByDir::Undefined => SortOrder::Asc,
    };
    let nulls = match elem.nulls_ordering() {
        SortByNulls::SortbyNullsFirst => NullsOrdering::First,
        SortByNulls::SortbyNullsLast => NullsOrdering::Last,
        SortByNulls::SortbyNullsDefault | SortByNulls::Undefined => {
            if ordering == SortOrder::Desc {
                NullsOrdering::First
            } else {
                NullsOrdering::Last
            }
        }
    };
    let _ = ctx;
    Ok(IndexColumn {
        target,
        opclass: (!opclass_parts.is_empty()).then(|| opclass_parts.join(".")),
        ordering,
        nulls,
    })
}

/// 分区键。
pub(crate) fn partition_spec(
    spec: &PartitionSpec,
    table_columns: &[PgColumn],
    domains: &[PgDomain],
    ctx: &NameContext<'_>,
) -> SnapshotResult<ModelPartitionSpec> {
    let strategy = match spec.strategy() {
        pg_query::protobuf::PartitionStrategy::List => PartitionStrategy::List,
        pg_query::protobuf::PartitionStrategy::Range => PartitionStrategy::Range,
        pg_query::protobuf::PartitionStrategy::Hash => PartitionStrategy::Hash,
        _ => return Err(SnapshotInvalid::new("unsupported partition strategy")),
    };
    let mut key = Vec::new();
    for node in &spec.part_params {
        let Some(elem) = partition_elem_of(node) else {
            return Err(SnapshotInvalid::new("unsupported partition key element"));
        };
        let index_elem = IndexElem {
            name: elem.name.clone(),
            expr: elem.expr.clone(),
            indexcolname: String::new(),
            collation: elem.collation.clone(),
            opclass: elem.opclass.clone(),
            opclassopts: vec![],
            ordering: 1,
            nulls_ordering: 1,
        };
        key.push(index_column(&index_elem, table_columns, domains, ctx)?);
    }
    Ok(ModelPartitionSpec { strategy, key })
}

fn partition_elem_of(node: &Node) -> Option<&PartitionElem> {
    match node.node.as_ref()? {
        NodeEnum::PartitionElem(p) => Some(p),
        _ => None,
    }
}

/// 分区边界。PG 17+ 把包含性编码为 lower/upper 列表的首个布尔元素。
pub(crate) fn partition_bound(bound: &PartitionBoundSpec) -> SnapshotResult<PartitionBound> {
    // 范围分区的包含性编码在 lower/upper 列表的首个布尔元素；MINVALUE/MAXVALUE 是
    // isnull 字面量，渲染成对应关键字（指纹用固定标记，不参与表达式比较）。
    let datums = |nodes: &[Node], null_text: &str| -> SnapshotResult<(Option<bool>, Vec<PgExpr>)> {
        let mut values = Vec::new();
        let mut inclusive = None;
        for (i, node) in nodes.iter().enumerate() {
            if i == 0
                && let Some(NodeEnum::Boolean(b)) = node.node.as_ref()
            {
                inclusive = Some(b.boolval);
                continue;
            }
            match node.node.as_ref() {
                Some(NodeEnum::AConst(c)) if c.isnull => values.push(PgExpr {
                    sql: null_text.to_owned(),
                    fingerprint: format!("pg:{null_text}"),
                }),
                _ => values.push(expr::expr(node, &expr::ExprContext::default())?),
            }
        }
        Ok((inclusive, values))
    };
    let (lower_inclusive, lower) = datums(&bound.lowerdatums, "MINVALUE")?;
    let (upper_inclusive, upper) = datums(&bound.upperdatums, "MAXVALUE")?;
    let (_, list_values) = datums(&bound.listdatums, "NULL")?;
    Ok(PartitionBound {
        is_default: bound.is_default,
        lower,
        upper,
        lower_inclusive: lower_inclusive.unwrap_or(true),
        upper_inclusive: upper_inclusive.unwrap_or(false),
        list_values,
        modulus: (bound.modulus != 0).then_some(bound.modulus as i64),
        remainder: (bound.modulus != 0).then_some(bound.remainder as i64),
    })
}
