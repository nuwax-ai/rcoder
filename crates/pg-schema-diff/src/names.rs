//! 名字与类型的归一化：标识符大小写（按原文是否加引号）、限定名补 schema、
//! `pg_catalog.` 前缀剥离、未命名约束的 PG 默认名。

use pg_query::protobuf::node::Node as NodeEnum;
use pg_query::protobuf::{Node, RangeVar, TypeName};
use shared_types::pg_schema::model::{
    ConstraintKind, IndexColumn, IndexTarget, PgColumn, PgType, QualifiedName,
};

use crate::error::{SnapshotInvalid, SnapshotResult};

/// 解析名字时的上下文：当前语句原文与未限定名的默认 schema。
#[derive(Debug, Clone)]
pub(crate) struct NameContext<'a> {
    /// 当前语句原文（偏移量以此为准）。
    pub src: &'a str,
    /// `search_path` 首个有效项；未设置时为 `public`。
    pub default_schema: &'a str,
}

/// 原文中的标识符 token。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Token {
    /// 去掉引号、`""` 已还原的文本。
    pub text: String,
    pub quoted: bool,
    /// token 之后的位置。
    pub next: usize,
}

/// 从 `pos` 起读一个标识符 token（跳过前导空白）。
pub(crate) fn read_token(src: &str, pos: usize) -> Option<Token> {
    let bytes = src.as_bytes();
    let mut i = pos;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b'"' {
        let mut text = String::new();
        let mut j = i + 1;
        loop {
            if j >= bytes.len() {
                return None;
            }
            if bytes[j] == b'"' {
                if bytes.get(j + 1) == Some(&b'"') {
                    text.push('"');
                    j += 2;
                    continue;
                }
                j += 1;
                break;
            }
            let ch = src[j..].chars().next()?;
            text.push(ch);
            j += ch.len_utf8();
        }
        return Some(Token {
            text,
            quoted: true,
            next: j,
        });
    }
    let start = i;
    let mut j = i;
    while j < bytes.len() {
        let ch = src[j..].chars().next()?;
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '$' {
            j += ch.len_utf8();
        } else {
            break;
        }
    }
    if j == start {
        return None;
    }
    Some(Token {
        text: src[start..j].to_owned(),
        quoted: false,
        next: j,
    })
}

/// 从 `pos` 起读 `a.b.c` 形式的限定名。
pub(crate) fn read_qualified_tokens(src: &str, pos: usize) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut cursor = pos;
    while let Some(token) = read_token(src, cursor) {
        tokens.push(token.clone());
        let mut after = token.next;
        while after < src.len() && src.as_bytes()[after] == b' ' {
            after += 1;
        }
        if src.as_bytes().get(after) == Some(&b'.') {
            cursor = after + 1;
            continue;
        }
        break;
    }
    tokens
}

/// 归一化标识符：原文该偏移处是 `"` 则保留大小写，否则折叠小写（与 PG 一致）。
pub(crate) fn ident_at(name: &str, location: i32, src: &str) -> String {
    if location >= 0
        && let Some(&b) = src.as_bytes().get(location as usize)
        && b == b'"'
    {
        return name.to_owned();
    }
    name.to_lowercase()
}

/// 无位置信息的标识符：在原文里找 `KEYWORD` 后的第一个标识符，按是否加引号归一；
/// 找不到时折叠小写（极少数情况下会与加引号的混合大小写名不等，记 warning）。
pub(crate) fn ident_after_keyword(src: &str, keyword: &str, skip: &[&str]) -> Option<String> {
    let keyword = keyword.to_ascii_lowercase();
    // 在屏蔽注释后的文本里找关键字：计划文本的标记行 `-- [n] Index ...` 会误导搜索
    let lower = mask_comments(src).to_ascii_lowercase();
    let mut search_from = 0;
    while let Some(pos) = lower[search_from..].find(keyword.as_str()) {
        let start = search_from + pos;
        let end = start + keyword.len();
        let before_ok = start == 0 || !is_ident_char(lower.as_bytes()[start - 1]);
        let after_ok = end >= lower.len() || !is_ident_char(lower.as_bytes()[end]);
        if before_ok && after_ok {
            let mut cursor = end;
            loop {
                let token = read_token(src, cursor)?;
                let bare = token.text.to_ascii_lowercase();
                if skip.iter().any(|s| *s == bare) {
                    cursor = token.next;
                    continue;
                }
                return Some(if token.quoted {
                    token.text
                } else {
                    token.text.to_lowercase()
                });
            }
        }
        search_from = end;
    }
    None
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'"' || b == b'$'
}

/// `CONSTRAINT <name> ...`：解析树里 `Constraint.location` 指向 CONSTRAINT 关键字本身
/// （命名约束）或约束类型关键字（未命名约束）。优先读 location 处关键字之后的 token；
/// 否则在去掉注释的原文里向前找最后一个 CONSTRAINT。计划文本每条语句前有
/// `-- [n] Constraint ...` 标记行，若不屏蔽注释会把 "alter" 误当成名字。
pub(crate) fn constraint_name_at(src: &str, location: i32) -> Option<String> {
    let start = location.max(0) as usize;
    if src[start..]
        .get(..10)
        .is_some_and(|head| head.eq_ignore_ascii_case("constraint"))
    {
        return read_token(src, start + 10).map(normalize_token);
    }
    let masked = mask_comments(src);
    let lower = masked.to_ascii_lowercase();
    let limit = start.min(lower.len());
    let mut found = None;
    let mut search_from = 0;
    while let Some(pos) = lower[search_from..limit].find("constraint") {
        let begin = search_from + pos;
        let end = begin + "constraint".len();
        let before_ok = begin == 0 || !is_ident_char(lower.as_bytes()[begin - 1]);
        let after_ok = end >= lower.len() || !is_ident_char(lower.as_bytes()[end]);
        if before_ok && after_ok {
            found = Some(end);
        }
        search_from = end.max(begin + 1);
    }
    read_token(src, found?).map(normalize_token)
}

fn normalize_token(token: Token) -> String {
    if token.quoted {
        token.text
    } else {
        token.text.to_lowercase()
    }
}

/// 把 `--` 行注释与 `/* */` 块注释内容替换成空格（保持偏移量），字符串字面量不动。
pub(crate) fn mask_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = src.to_owned().into_bytes();
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_string = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => in_string = true,
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    out[i] = b' ';
                    i += 1;
                }
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                out[i] = b' ';
                out[i + 1] = b' ';
                i += 2;
                while i < bytes.len() && !(bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/')) {
                    if bytes[i] != b'\n' {
                        out[i] = b' ';
                    }
                    i += 1;
                }
                if i < bytes.len() {
                    out[i] = b' ';
                    out[i + 1] = b' ';
                    i += 2;
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| src.to_owned())
}

/// 与 pg_dump 一致的标识符引用（策略见 `shared_types::pg_utils::pg_quote_ident_auto`）。
pub(crate) fn auto_quote_ident(name: &str) -> String {
    shared_types::pg_utils::pg_quote_ident_auto(name)
}

/// `RangeVar` → 限定名：未限定补默认 schema；按原文引号归一大小写。
pub(crate) fn qualified_name(
    rv: &RangeVar,
    ctx: &NameContext<'_>,
) -> SnapshotResult<QualifiedName> {
    if !rv.catalogname.is_empty() {
        return Err(SnapshotInvalid::new(
            "cross-database qualified names are not supported",
        ));
    }
    let tokens = read_qualified_tokens(ctx.src, rv.location.max(0) as usize);
    let schema_quoted;
    let name_quoted;
    if !rv.schemaname.is_empty() {
        match tokens.as_slice() {
            [schema, name, ..]
                if schema.text.eq_ignore_ascii_case(&rv.schemaname)
                    && name.text.eq_ignore_ascii_case(&rv.relname) =>
            {
                schema_quoted = schema.quoted;
                name_quoted = name.quoted;
            }
            _ => {
                schema_quoted = false;
                name_quoted = false;
            }
        }
    } else {
        name_quoted = match tokens.as_slice() {
            [name, ..] if name.text.eq_ignore_ascii_case(&rv.relname) => name.quoted,
            _ => false,
        };
        schema_quoted = false;
    }
    let schema = if rv.schemaname.is_empty() {
        if ctx.default_schema.is_empty() {
            return Err(SnapshotInvalid::new(format!(
                "unqualified name {} cannot be resolved: search_path is empty",
                rv.relname
            )));
        }
        ctx.default_schema.to_owned()
    } else {
        fold(&rv.schemaname, schema_quoted)
    };
    Ok(QualifiedName::new(schema, fold(&rv.relname, name_quoted)))
}

fn fold(name: &str, quoted: bool) -> String {
    if quoted {
        name.to_owned()
    } else {
        name.to_lowercase()
    }
}

/// 字符串节点取值。
pub(crate) fn string_of(node: &Node) -> Option<&str> {
    match node.node.as_ref()? {
        NodeEnum::String(s) => Some(s.sval.as_str()),
        _ => None,
    }
}

/// 字符串节点列表（非字符串项跳过）。
pub(crate) fn string_list(nodes: &[Node]) -> Vec<String> {
    nodes
        .iter()
        .filter_map(string_of)
        .map(str::to_owned)
        .collect()
}

/// `TypeName` → [`PgType`]：类型名小写、去 `pg_catalog.`、typmod 按表达式指纹比较。
pub(crate) fn pg_type(tn: &TypeName) -> SnapshotResult<PgType> {
    if tn.setof {
        return Err(SnapshotInvalid::new(
            "SETOF types are not valid for table columns",
        ));
    }
    let mut names = Vec::new();
    for part in &tn.names {
        let Some(text) = string_of(part) else {
            return Err(SnapshotInvalid::new("unsupported type name expression"));
        };
        let lowered = text.to_lowercase();
        if lowered == "pg_catalog" && names.is_empty() {
            continue;
        }
        names.push(lowered);
    }
    let typmods = tn
        .typmods
        .iter()
        .map(|node| crate::expr::expr(node, &crate::expr::ExprContext::default()))
        .collect::<SnapshotResult<Vec<_>>>()?;
    Ok(PgType {
        names,
        typmods,
        array_depth: tn.array_bounds.len() as u8,
    })
}

/// 判断类型名是否为 serial 系列，返回基础 int 类型。
pub(crate) fn serial_base_type(ty: &PgType) -> Option<&'static str> {
    if ty.typmods.is_empty() && ty.array_depth == 0 && ty.names.len() == 1 {
        match ty.names[0].as_str() {
            "smallserial" => Some("int2"),
            "serial" => Some("int4"),
            "bigserial" => Some("int8"),
            _ => None,
        }
    } else {
        None
    }
}

/// 列目标名（表达式列返回 None）。
pub(crate) fn column_name(col: &IndexColumn) -> Option<&str> {
    match &col.target {
        IndexTarget::Column { name } => Some(name.as_str()),
        IndexTarget::Expression { .. } => None,
    }
}

/// 模拟 PG `ChooseConstraintName`/`ChooseRelationName` 的未命名约束默认名。
/// 冲突序号由调用方按 [`numbered_constraint_name`] 追加（`t_check`、`t_check1`…）。
pub(crate) fn default_constraint_name(
    kind: ConstraintKind,
    table: &str,
    columns: &[IndexColumn],
) -> String {
    let (label, name2): (String, Option<String>) = match kind {
        ConstraintKind::PrimaryKey => ("pkey".to_owned(), None),
        ConstraintKind::Unique | ConstraintKind::Exclusion => {
            let cols: Vec<&str> = columns.iter().filter_map(column_name).collect();
            let label = if kind == ConstraintKind::Unique {
                "key"
            } else {
                "excl"
            };
            (label.to_owned(), (!cols.is_empty()).then(|| cols.join("_")))
        }
        ConstraintKind::ForeignKey => {
            // PG 实测：单列 t_a_fkey，多列 u_x_y_fkey（所有列名拼接），与 UNIQUE 同规则
            let cols: Vec<&str> = columns.iter().filter_map(column_name).collect();
            (
                "fkey".to_owned(),
                (!cols.is_empty()).then(|| cols.join("_")),
            )
        }
        ConstraintKind::Check => ("check".to_owned(), None),
    };
    make_object_name(table, name2.as_deref(), &label, 0)
}

/// 列级 CHECK 的默认名：`{table}_{column}_check`。
pub(crate) fn default_column_check_name(table: &str, column: &str) -> String {
    make_object_name(table, Some(column), "check", 0)
}

/// 带序号的变体：第 n 次冲突（从 1 起）。
pub(crate) fn numbered_constraint_name(base: &str, pass: usize) -> String {
    if pass == 0 {
        base.to_owned()
    } else {
        // PG 把序号接在 label 之后；这里近似为接在末尾（`t_check1`、`t_a_key1`）。
        format!("{base}{pass}")
    }
}

fn make_object_name(name1: &str, name2: Option<&str>, label: &str, pass: usize) -> String {
    let mut name = String::new();
    name.push_str(name1);
    name.push('_');
    if let Some(n2) = name2 {
        name.push_str(n2);
        name.push('_');
    }
    name.push_str(label);
    if pass > 0 {
        name.push_str(&pass.to_string());
    }
    truncate_name(&mut name);
    name
}

/// PG `pg_mbcliplen`：超长时截断到 NAMEDATALEN-1（63 字节）。
fn truncate_name(name: &mut String) {
    if name.len() > 63 {
        let mut cut = 63;
        while !name.is_char_boundary(cut) {
            cut -= 1;
        }
        name.truncate(cut);
    }
}

/// 把解析树里的列名解析回表里的大小写形式（`"Name"` 列在索引/约束里按原名匹配）。
pub(crate) fn resolve_column_name(columns: &[PgColumn], name: &str) -> String {
    columns
        .iter()
        .map(|c| c.name.as_str())
        .find(|n| *n == name)
        .or_else(|| {
            columns
                .iter()
                .map(|c| c.name.as_str())
                .find(|n| n.eq_ignore_ascii_case(name))
        })
        .unwrap_or(name)
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_identifiers_keep_case_and_unquoted_fold() {
        let src = "CREATE TABLE public.\"Users\" (id int)";
        assert_eq!(
            ident_at("Users", src.find("\"Users\"").unwrap() as i32, src),
            "Users"
        );
        assert_eq!(
            ident_at("Users", 13, "CREATE TABLE Users (id int)"),
            "users"
        );
        assert_eq!(
            ident_after_keyword(
                "CREATE SCHEMA IF NOT EXISTS \"Auth\";",
                "SCHEMA",
                &["if", "not", "exists"]
            )
            .as_deref(),
            Some("Auth")
        );
        assert_eq!(
            ident_after_keyword(
                "CREATE SCHEMA IF NOT EXISTS Auth;",
                "SCHEMA",
                &["if", "not", "exists"]
            )
            .as_deref(),
            Some("auth")
        );
        assert_eq!(
            ident_after_keyword("CREATE UNIQUE INDEX IdX ON t (a);", "INDEX", &[]).as_deref(),
            Some("idx")
        );
    }

    #[test]
    fn qualified_name_resolves_default_schema_and_case() {
        let ctx = NameContext {
            src: "ALTER TABLE ONLY \"App\".\"Users\" ALTER COLUMN id SET DEFAULT 1",
            default_schema: "public",
        };
        let rv = RangeVar {
            schemaname: "App".into(),
            relname: "Users".into(),
            location: ctx.src.find("\"App\"").unwrap() as i32,
            ..Default::default()
        };
        assert_eq!(
            qualified_name(&rv, &ctx).unwrap(),
            QualifiedName::new("App", "Users")
        );

        let ctx = NameContext {
            src: "ALTER TABLE ONLY public.Users ALTER COLUMN id SET DEFAULT 1",
            default_schema: "public",
        };
        let rv = RangeVar {
            schemaname: "public".into(),
            relname: "Users".into(),
            location: ctx.src.find("public.Users").unwrap() as i32,
            ..Default::default()
        };
        assert_eq!(
            qualified_name(&rv, &ctx).unwrap(),
            QualifiedName::new("public", "users")
        );

        let ctx = NameContext {
            src: "ALTER TABLE ONLY Logs ALTER COLUMN id SET DEFAULT 1",
            default_schema: "auth",
        };
        let rv = RangeVar {
            relname: "Logs".into(),
            location: ctx.src.find("Logs").unwrap() as i32,
            ..Default::default()
        };
        assert_eq!(
            qualified_name(&rv, &ctx).unwrap(),
            QualifiedName::new("auth", "logs")
        );
    }

    #[test]
    fn constraint_name_ignores_marker_comments_and_reads_after_keyword() {
        let src = "-- [10] Constraint \"public\".\"t\".c: add check constraint\nALTER TABLE \"public\".\"t\" ADD CONSTRAINT \"c\" CHECK ((a > 0));";
        let at = src.rfind("CONSTRAINT").unwrap() as i32;
        assert_eq!(constraint_name_at(src, at).as_deref(), Some("c"));
        // location 指向 CHECK（未命名约束）：回退到前面的 CONSTRAINT 关键字
        let check_at = src.rfind("CHECK").unwrap() as i32;
        assert_eq!(constraint_name_at(src, check_at).as_deref(), Some("c"));
        let named = "ALTER TABLE ONLY public.t ADD CONSTRAINT lower_name UNIQUE (a)";
        assert_eq!(
            constraint_name_at(named, named.find("CONSTRAINT").unwrap() as i32).as_deref(),
            Some("lower_name")
        );
        assert_eq!(
            mask_comments("-- x\nSELECT 'a--b' -- y\n")
                .lines()
                .collect::<Vec<_>>(),
            vec!["    ", "SELECT 'a--b'     "]
        );
        assert_eq!(mask_comments("/* c */ SELECT 1").trim(), "SELECT 1");
    }

    #[test]
    fn default_constraint_names_follow_pg_rules() {
        let col = |name: &str| IndexColumn {
            target: IndexTarget::Column {
                name: name.to_owned(),
            },
            opclass: None,
            ordering: shared_types::pg_schema::model::SortOrder::Default,
            nulls: shared_types::pg_schema::model::NullsOrdering::Default,
        };
        assert_eq!(
            default_constraint_name(ConstraintKind::PrimaryKey, "orders", &[col("id")]),
            "orders_pkey"
        );
        assert_eq!(
            default_constraint_name(ConstraintKind::Unique, "orders", &[col("customer_id")]),
            "orders_customer_id_key"
        );
        assert_eq!(
            default_constraint_name(ConstraintKind::Unique, "orders", &[col("a"), col("b")]),
            "orders_a_b_key"
        );
        assert_eq!(
            default_constraint_name(ConstraintKind::ForeignKey, "orders", &[col("customer_id")]),
            "orders_customer_id_fkey"
        );
        // PG 实测：多列外键默认名把所有列名拼进去（u_x_y_fkey）
        assert_eq!(
            default_constraint_name(ConstraintKind::ForeignKey, "orders", &[col("a"), col("b")]),
            "orders_a_b_fkey"
        );
        assert_eq!(
            default_constraint_name(ConstraintKind::Check, "orders", &[]),
            "orders_check"
        );
        assert_eq!(
            default_column_check_name("orders", "status"),
            "orders_status_check"
        );
        assert_eq!(numbered_constraint_name("orders_check", 1), "orders_check1");
    }
}
