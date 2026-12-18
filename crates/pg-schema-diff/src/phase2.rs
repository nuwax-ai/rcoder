//! 二期对象建模：视图 / 函数 / 触发器 / 行级安全策略 / 注释。
//!
//! 身份与比较属性按 [`shared_types::pg_schema::model`] 的结构落模型；`ddl` 保留快照里的语句
//! 原文（解析树 `stmt_location/stmt_len` 定位，去掉前导注释），diff 生成的 DDL 以它为依据——
//! 函数体、视图定义本来就是原文，不重新拼装。比较时只对"无关紧要的写法差异"归一化
//! （`CREATE OR REPLACE` → `CREATE`、空白折叠），两侧同样处理。

use std::collections::BTreeMap;

use pg_query::protobuf;
use pg_query::protobuf::node::Node as NodeEnum;
use shared_types::pg_schema::model::*;

use crate::error::{SnapshotInvalid, SnapshotResult};
use crate::expr::{self, ExprContext};
use crate::names::{self, NameContext};
use crate::objects;

/// 语句原文：按解析树位置取（不含前导注释），去掉结尾分号与空白。
pub(crate) fn statement_text(src: &str, location: i32, len: i32) -> String {
    let start = location.max(0) as usize;
    let end = if len > 0 {
        (start + len as usize).min(src.len())
    } else {
        src.len()
    };
    src.get(start..end)
        .unwrap_or_default()
        .trim()
        .trim_end_matches(';')
        .trim_end()
        .to_owned()
}

/// 空白折叠：连续空白合成一个空格（比较用，两侧同样处理）。
pub(crate) fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(ch);
        }
    }
    out
}

/// `CREATE [OR REPLACE] <KIND> …` 归一为 `CREATE <KIND> …`；首词不是 `CREATE <KIND>` 时
/// 只做空白折叠。只用于生成时的前缀处理与测试，不参与比较。
pub(crate) fn without_replace(ddl: &str, kind: &str) -> String {
    let collapsed = collapse_whitespace(ddl.trim_end().trim_end_matches(';'));
    let tokens: Vec<&str> = collapsed.split(' ').collect();
    if tokens.len() >= 2
        && tokens[0].eq_ignore_ascii_case("CREATE")
        && tokens[1].eq_ignore_ascii_case(kind)
    {
        return format!("CREATE {kind} {}", tokens[2..].join(" "));
    }
    if tokens.len() >= 4
        && tokens[0].eq_ignore_ascii_case("CREATE")
        && tokens[1].eq_ignore_ascii_case("OR")
        && tokens[2].eq_ignore_ascii_case("REPLACE")
        && tokens[3].eq_ignore_ascii_case(kind)
    {
        return format!("CREATE {kind} {}", tokens[4..].join(" "));
    }
    collapsed
}

/// `CREATE [OR REPLACE] <KIND> …` 的 `OR REPLACE` 形态（变更时用：PG 允许原地把视图/函数
/// 换成新定义）。
pub(crate) fn with_replace(ddl: &str, kind: &str) -> String {
    let without = without_replace(ddl, kind);
    without
        .strip_prefix("CREATE ")
        .map(|rest| format!("CREATE OR REPLACE {rest}"))
        .unwrap_or(without)
}

/// 视图。
pub(crate) fn view(
    v: &protobuf::ViewStmt,
    ddl: &str,
    order: usize,
    ctx: &NameContext<'_>,
) -> SnapshotResult<PgView> {
    let rv = v
        .view
        .as_ref()
        .ok_or_else(|| SnapshotInvalid::new("CREATE VIEW without target"))?;
    let qualified = names::qualified_name(rv, ctx)?;
    let options = objects::options_map(&v.options);
    let check_option = options
        .get("check_option")
        .map(|value| match value.as_str() {
            "c" => "cascading".to_owned(),
            "l" => "local".to_owned(),
            other => other.to_owned(),
        });
    let security_barrier = options
        .get("security_barrier")
        .map(|value| value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("on"));
    // 视图体按解析树指纹比较：pg_dump 的 deparse 文本与手写形态、空白无关
    let query = v
        .query
        .as_deref()
        .ok_or_else(|| SnapshotInvalid::new("CREATE VIEW without query"))?;
    let query_fingerprint = expr::fingerprint(query, &ExprContext::new(Vec::new()));
    Ok(PgView {
        schema: qualified.schema,
        name: qualified.name,
        query_fingerprint,
        columns: names::string_list(&v.aliases),
        check_option,
        security_barrier,
        order,
        ddl: ddl.to_owned(),
    })
}

/// 函数 / 存储过程。
pub(crate) fn function(
    f: &protobuf::CreateFunctionStmt,
    ddl: &str,
    order: usize,
    ctx: &NameContext<'_>,
) -> SnapshotResult<PgFunction> {
    use protobuf::FunctionParameterMode as Mode;
    let qualified = objects::qualified_from_strings(&f.funcname, ctx)?;
    let no_columns = ExprContext::new(Vec::new());
    let mut args = Vec::new();
    for node in &f.parameters {
        let Some(NodeEnum::FunctionParameter(p)) = node.node.as_ref() else {
            return Err(SnapshotInvalid::new("unsupported function parameter"));
        };
        let tn = p
            .arg_type
            .as_ref()
            .ok_or_else(|| SnapshotInvalid::new("function parameter without type"))?;
        let mode = match p.mode() {
            Mode::Undefined | Mode::FuncParamIn | Mode::FuncParamDefault => "in",
            Mode::FuncParamOut => "out",
            Mode::FuncParamInout => "inout",
            Mode::FuncParamVariadic => "variadic",
            Mode::FuncParamTable => "table",
        };
        let default = match p.defexpr.as_deref() {
            Some(node) => Some(expr::expr(node, &no_columns)?),
            None => None,
        };
        args.push(PgFunctionArg {
            name: p.name.clone(),
            data_type: names::pg_type(tn)?,
            mode: mode.to_owned(),
            default,
        });
    }
    let return_type = match f.return_type.as_ref() {
        Some(tn) => Some(names::pg_type(tn)?),
        None => None,
    };
    let mut out = PgFunction {
        schema: qualified.schema,
        name: qualified.name,
        args,
        return_type,
        language: None,
        body: String::new(),
        sql_body_fingerprint: f
            .sql_body
            .as_deref()
            .map(|node| expr::fingerprint(node, &no_columns)),
        is_procedure: f.is_procedure,
        volatility: "volatile".to_owned(),
        strict: false,
        security_definer: false,
        parallel: "unsafe".to_owned(),
        leakproof: false,
        window: false,
        config: BTreeMap::new(),
        extra_options: BTreeMap::new(),
        order,
        before_first_table: false,
        ddl: ddl.to_owned(),
    };
    for node in &f.options {
        let Some((d, _)) = objects::defelem_of(node) else {
            continue;
        };
        let value = d.arg.as_deref().and_then(objects::defelem_value);
        match d.defname.to_lowercase().as_str() {
            "as" => {
                // `AS <body>` 或 `AS <body, link>`；body 是原文字符串
                let body = match d.arg.as_deref().and_then(|n| n.node.as_ref()) {
                    Some(NodeEnum::String(s)) => Some(s.sval.clone()),
                    Some(NodeEnum::List(list)) => list
                        .items
                        .first()
                        .and_then(|n| names::string_of(n))
                        .map(str::to_owned),
                    _ => None,
                };
                out.body = body.unwrap_or_default();
            }
            "language" => out.language = value,
            "volatility" => out.volatility = value.unwrap_or_default(),
            "strict" => out.strict = value.as_deref() == Some("true"),
            "security" => out.security_definer = value.as_deref() == Some("true"),
            "parallel" => out.parallel = value.unwrap_or_else(|| "unsafe".to_owned()),
            "leakproof" => out.leakproof = value.as_deref() == Some("true"),
            "window" => out.window = true,
            "set" => {
                if let Some(NodeEnum::DefElem(setting)) =
                    d.arg.as_deref().and_then(|n| n.node.as_ref())
                {
                    out.config.insert(
                        setting.defname.to_lowercase(),
                        setting
                            .arg
                            .as_deref()
                            .and_then(objects::defelem_value)
                            .unwrap_or_default(),
                    );
                }
            }
            other => {
                out.extra_options
                    .insert(other.to_owned(), value.unwrap_or_default());
            }
        }
    }
    Ok(out)
}

/// 触发器。`table` 是所属表（调用方已解析并确认存在），`expr_ctx` 用该表列上下文。
pub(crate) fn trigger(
    t: &protobuf::CreateTrigStmt,
    ddl: &str,
    order: usize,
    table: QualifiedName,
    expr_ctx: &ExprContext,
    ctx: &NameContext<'_>,
) -> SnapshotResult<PgTrigger> {
    let function = objects::qualified_from_strings(&t.funcname, ctx)?;
    let when_clause = match t.when_clause.as_deref() {
        Some(node) => Some(expr::expr(node, expr_ctx)?),
        None => None,
    };
    let row_bit = if t.row {
        pg_query::TriggerType::Row as i32
    } else {
        0
    };
    Ok(PgTrigger {
        table,
        name: t.trigname.clone(),
        kind_bits: t.timing | t.events | row_bit,
        columns: names::string_list(&t.columns),
        function,
        args: names::string_list(&t.args),
        when_clause,
        enabled: TriggerEnabled::Origin,
        is_constraint: t.isconstraint,
        deferrable: t.deferrable,
        initially_deferred: t.initdeferred,
        order,
        ddl: ddl.to_owned(),
    })
}

/// 行级安全策略。
pub(crate) fn policy(
    p: &protobuf::CreatePolicyStmt,
    ddl: &str,
    order: usize,
    table: QualifiedName,
    expr_ctx: &ExprContext,
) -> SnapshotResult<PgPolicy> {
    use protobuf::RoleSpecType;
    let mut roles = Vec::new();
    for node in &p.roles {
        let Some(NodeEnum::RoleSpec(r)) = node.node.as_ref() else {
            return Err(SnapshotInvalid::new("unsupported policy role"));
        };
        let role = match r.roletype() {
            RoleSpecType::RolespecCstring => r.rolename.clone(),
            RoleSpecType::RolespecPublic => "public".to_owned(),
            RoleSpecType::RolespecCurrentRole => "current_role".to_owned(),
            RoleSpecType::RolespecCurrentUser => "current_user".to_owned(),
            RoleSpecType::RolespecSessionUser => "session_user".to_owned(),
            RoleSpecType::Undefined => {
                return Err(SnapshotInvalid::new("policy role without type"));
            }
        };
        roles.push(role);
    }
    let using = match p.qual.as_deref() {
        Some(node) => Some(expr::expr(node, expr_ctx)?),
        None => None,
    };
    let check = match p.with_check.as_deref() {
        Some(node) => Some(expr::expr(node, expr_ctx)?),
        None => None,
    };
    Ok(PgPolicy {
        table,
        name: p.policy_name.clone(),
        permissive: p.permissive,
        command: p.cmd_name.to_lowercase(),
        roles,
        using,
        check,
        order,
        ddl: ddl.to_owned(),
    })
}

/// 注释：身份 = `COMMENT ON <TYPE> <object>` 的规范化文本（pg_dump 已限定 schema）。
/// `text` 为空（`IS NULL`）表示"没有注释"，调用方不应登记。
pub(crate) fn comment(span: &str, text: &str, order: usize) -> SnapshotResult<PgComment> {
    let tokens = pg_query::scan_tokens(span)
        .map_err(|error| SnapshotInvalid::new(format!("cannot scan COMMENT ON: {error}")))?;
    let slice = |start: usize, end: usize| span.get(start..end).unwrap_or_default();
    let is_index = tokens
        .iter()
        .enumerate()
        .position(|(index, token)| {
            index >= 3
                // `IS` 在 PG 关键字表里是 TYPE_FUNC_NAME_KEYWORD；按"任意关键字类别 + 文本 IS"识别
                && token.keyword_kind() != protobuf::KeywordKind::NoKeyword
                && slice(token.start as usize, token.end as usize).eq_ignore_ascii_case("IS")
        })
        .ok_or_else(|| SnapshotInvalid::new("COMMENT ON without IS"))?;
    if tokens.len() < 4 || is_index == 3 {
        return Err(SnapshotInvalid::new("COMMENT ON without target object"));
    }
    let target_start = tokens[2].start as usize;
    let is_start = tokens[is_index].start as usize;
    Ok(PgComment {
        object_type: slice(tokens[2].start as usize, tokens[2].end as usize).to_uppercase(),
        target: collapse_whitespace(slice(target_start, is_start)),
        text: text.to_owned(),
        order,
        prefix: span
            .get(..is_start)
            .unwrap_or_default()
            .trim_end()
            .to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_create_or_replace_and_whitespace() {
        let ddl = "\nCREATE OR REPLACE VIEW  public.v\n  AS SELECT a,\n b FROM public.t;\n";
        assert_eq!(
            without_replace(ddl, "VIEW"),
            "CREATE VIEW public.v AS SELECT a, b FROM public.t"
        );
        assert_eq!(
            with_replace("CREATE VIEW public.v AS SELECT 1", "VIEW"),
            "CREATE OR REPLACE VIEW public.v AS SELECT 1"
        );
        assert_eq!(
            with_replace(
                "create or replace function public.f() returns int language sql as $$select 1$$",
                "FUNCTION"
            ),
            "CREATE OR REPLACE FUNCTION public.f() returns int language sql as $$select 1$$"
        );
        // 非该类语句只折叠空白，不改写
        assert_eq!(
            without_replace("CREATE TABLE t (a int)", "VIEW"),
            "CREATE TABLE t (a int)"
        );
    }

    #[test]
    fn statement_text_strips_leading_comments_and_trailing_semicolon() {
        let src = "-- c1\n-- c2\nCREATE VIEW public.v AS SELECT 1;\n";
        let start = src.find("CREATE").unwrap() as i32;
        let len = "CREATE VIEW public.v AS SELECT 1;".len() as i32;
        assert_eq!(
            statement_text(src, start, len),
            "CREATE VIEW public.v AS SELECT 1"
        );
        assert_eq!(statement_text("SELECT 1;", 0, 0), "SELECT 1");
    }

    #[test]
    fn comment_identity_comes_from_the_tokens_before_is() {
        let span = "COMMENT ON COLUMN public.orders.note IS '备注 with IS inside (括号)';\n";
        let parsed = comment(span, "备注 with IS inside (括号)", 7).unwrap();
        assert_eq!(parsed.object_type, "COLUMN");
        assert_eq!(parsed.target, "COLUMN public.orders.note");
        assert_eq!(parsed.prefix, "COMMENT ON COLUMN public.orders.note");
        assert_eq!(parsed.order, 7);
        let span = "COMMENT ON FUNCTION public.f(integer, text) IS NULL";
        let parsed = comment(span, "", 0).unwrap();
        assert_eq!(parsed.target, "FUNCTION public.f(integer, text)");
        assert!(span.contains("IS NULL"));
        assert!(comment("COMMENT ON TABLE public.t", "x", 0).is_err());
    }
}
