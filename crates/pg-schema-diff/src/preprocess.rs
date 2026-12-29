//! 预处理：剔除 psql 元命令行，按 PostgreSQL 词法切分语句。
//!
//! pg_dump（2025-08 安全修复后）会在纯文本输出里写 `\restrict <token>` /
//! `\unrestrict <token>`，这些不是 SQL，解析前按行剔除；其它内容原样保留，保证
//! 语句内偏移量（标识符加引号检测）仍然可用。
//!
//! 剔除按词法状态进行：字符串字面量（含 `''` 转义）、`E'...'`（反斜杠转义）、
//! dollar-quoted 字符串（`$$...$$` / `$tag$...$tag$`）、双引号标识符、行注释与块注释
//! 内部以 `\` 开头的行是数据，不能当 psql 元命令删掉。

use crate::error::{Result, SnapshotInvalid};

/// 一条已切分的语句。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    /// 0-based 序号（按切分后的顺序）。
    pub index: usize,
    /// 语句原文（未 trim：解析偏移量以此为准）。
    pub sql: String,
}

/// 扫一行/整段时跟踪的词法状态。
#[derive(Debug, Clone, PartialEq, Eq)]
enum LexState {
    Normal,
    /// 标准字符串 `'...'`（`''` 转义）。
    SingleQuote,
    /// `E'...'`（反斜杠转义）。
    EscapeString,
    /// `$tag$...$tag$`，保存标签（含两侧 `$`）。
    DollarQuote(String),
    /// 双引号标识符 `"..."`（`""` 转义）。
    DoubleQuote,
    /// `/* ... */`（可嵌套，与 PG 一致）。
    BlockComment(usize),
    /// `-- ...` 到行尾。
    LineComment,
}

/// 剔除以 `\` 开头（允许前导空白）的 psql 元命令行；字符串字面量/引号标识符/注释
/// 内部的行原样保留。
pub fn strip_psql_meta_commands(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut state = LexState::Normal;
    for line in sql.split_inclusive('\n') {
        let starts_at_line_begin = matches!(state, LexState::Normal);
        if starts_at_line_begin && line.trim_start().starts_with('\\') {
            continue;
        }
        out.push_str(line);
        advance_state(&mut state, line);
    }
    out
}

/// 用 PostgreSQL 词法规则推进状态。行注释状态在换行后结束。
fn advance_state(state: &mut LexState, text: &str) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match state.clone() {
            LexState::Normal => {
                if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
                    *state = LexState::LineComment;
                    i += 2;
                    continue;
                }
                if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    *state = LexState::BlockComment(1);
                    i += 2;
                    continue;
                }
                if b == b'\'' {
                    // 检查是否为 E'...' 形式：E/e 前一个字符不是标识符字符
                    let escape = i > 0
                        && matches!(bytes[i - 1], b'E' | b'e')
                        && (i == 1
                            || !(bytes[i - 2].is_ascii_alphanumeric()
                                || bytes[i - 2] == b'_'
                                || bytes[i - 2] == b'$'));
                    *state = if escape {
                        LexState::EscapeString
                    } else {
                        LexState::SingleQuote
                    };
                    i += 1;
                    continue;
                }
                if b == b'"' {
                    *state = LexState::DoubleQuote;
                    i += 1;
                    continue;
                }
                if b == b'$'
                    && let Some(tag) = dollar_tag(&text[i..])
                {
                    *state = LexState::DollarQuote(tag.clone());
                    i += tag.len();
                    continue;
                }
                i += 1;
            }
            LexState::SingleQuote => {
                if b == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    *state = LexState::Normal;
                }
                i += 1;
            }
            LexState::EscapeString => {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    *state = LexState::Normal;
                }
                i += 1;
            }
            LexState::DollarQuote(tag) => {
                if b == b'$' && text[i..].starts_with(&tag) {
                    i += tag.len();
                    *state = LexState::Normal;
                    continue;
                }
                i += 1;
            }
            LexState::DoubleQuote => {
                if b == b'"' {
                    if bytes.get(i + 1) == Some(&b'"') {
                        i += 2;
                        continue;
                    }
                    *state = LexState::Normal;
                }
                i += 1;
            }
            LexState::BlockComment(depth) => {
                if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    *state = LexState::BlockComment(depth + 1);
                    i += 2;
                    continue;
                }
                if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    *state = if depth == 1 {
                        LexState::Normal
                    } else {
                        LexState::BlockComment(depth - 1)
                    };
                    i += 2;
                    continue;
                }
                i += 1;
            }
            LexState::LineComment => {
                if b == b'\n' {
                    *state = LexState::Normal;
                }
                i += 1;
            }
        }
    }
    if matches!(state, LexState::LineComment) {
        *state = LexState::Normal;
    }
}

/// 识别 `$tag$` 形式的 dollar-quote 起始标签（`$$` 或 `$标识$`）。
fn dollar_tag(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&b'$') {
        return None;
    }
    let mut end = 1;
    while end < bytes.len() {
        match bytes[end] {
            b'$' => {
                return Some(text[..=end].to_owned());
            }
            b if b.is_ascii_alphanumeric() || b == b'_' => end += 1,
            _ => return None,
        }
    }
    None
}

/// 切分语句：去掉空语句（纯注释/空白），切分失败则报快照无效并定位到原文首行。
pub fn split_statements(sql: &str) -> Result<Vec<Statement>> {
    let pieces = pg_query::split_with_scanner(sql)
        .map_err(|error| SnapshotInvalid::new(format!("cannot split statements: {error}")))?;
    let mut statements = Vec::new();
    for piece in pieces {
        if piece.trim().is_empty() {
            continue;
        }
        statements.push(Statement {
            index: statements.len(),
            sql: piece.to_owned(),
        });
    }
    Ok(statements)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_meta_commands_but_keeps_sql_lines() {
        let input =
            "\\restrict qW9pL\nSET statement_timeout = 0;\n\\\n\\unrestrict qW9pL\nSELECT 1;\n";
        let out = strip_psql_meta_commands(input);
        assert_eq!(out, "SET statement_timeout = 0;\nSELECT 1;\n");
    }

    #[test]
    fn keeps_lines_starting_with_backslash_inside_string_literals() {
        // 字符串字面量内部以 \ 开头的行是数据（例如多行注释文本），不是 psql 元命令
        let input = "COMMENT ON TABLE public.t IS 'line one (1)\n\\restrict not-a-meta-command\nline three;\n';\n\\restrict real-token\nSELECT 1;\n";
        let out = strip_psql_meta_commands(input);
        assert!(out.contains("\\restrict not-a-meta-command\n"), "{out}");
        assert!(!out.contains("real-token"), "{out}");
        assert!(out.contains("line three;"), "{out}");
    }

    #[test]
    fn keeps_lines_starting_with_backslash_inside_dollar_quoted_and_escape_strings() {
        let input = "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $fn$\n\\not-meta\nSELECT 1 $fn$;\nCREATE TABLE t (a text DEFAULT E'x\\\n\\not-meta2');\n\\unrestrict tok\nSELECT 2;\n";
        let out = strip_psql_meta_commands(input);
        assert!(out.contains("\\not-meta\n"), "{out}");
        assert!(out.contains("\\not-meta2"), "{out}");
        assert!(!out.contains("tok"), "{out}");
        assert!(out.contains("SELECT 2;"), "{out}");
    }

    #[test]
    fn keeps_backslash_lines_inside_quoted_identifiers_and_block_comments() {
        let input = "CREATE TABLE \"a\\b\" (id int);\n/*\n\\not-meta\n*/\nSELECT 1;\n\\restrict x\nSELECT 2;\n";
        let out = strip_psql_meta_commands(input);
        assert!(out.contains("\"a\\b\""), "{out}");
        assert!(out.contains("\\not-meta"), "{out}");
        assert!(!out.contains("\\restrict x"), "{out}");
    }

    #[test]
    fn splits_on_real_statement_boundaries() {
        let sql = "-- c\nCREATE TABLE t (a text default 'x;y');\nCREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$ SELECT 1; SELECT 2 $$;\n";
        let statements = split_statements(sql).unwrap();
        assert_eq!(statements.len(), 2);
        assert_eq!(statements[1].index, 1);
        assert!(statements[1].sql.contains("$$ SELECT 1; SELECT 2 $$"));
    }
}
