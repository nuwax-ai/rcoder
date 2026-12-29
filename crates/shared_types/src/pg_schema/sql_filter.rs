//! 包内 `database/` SQL 过滤的结果契约（分类器在 `pg_schema_diff::sql_filter`）。

use serde::{Deserialize, Serialize};

/// 一条被过滤掉的结构语句。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DroppedStatement {
    /// 解析树节点类型（如 `CreateStmt` / `IndexStmt` / `CommentStmt`）
    pub kind: String,
    /// 对象名（能取到时）
    pub name: Option<String>,
    /// 语句首行在原文件中的行号（1-based）
    pub line: usize,
    /// 语句首行（≤120 字符），便于人工核对
    pub head: String,
}

/// 无法解析的语句：出现即整文件按原文执行。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct UnknownStatement {
    /// 语句首行在原文件中的行号（1-based）
    pub line: usize,
    /// 解析失败原因
    pub reason: String,
    /// 语句首行（≤120 字符）
    pub head: String,
}

/// 一个文件的过滤结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SqlFilterPlan {
    /// 过滤后保留的 SQL（保留语句原文按顺序拼接，语句间以换行分隔；全部被过滤时为空）。
    pub kept_sql: String,
    pub dropped: Vec<DroppedStatement>,
    pub unknown: Vec<UnknownStatement>,
    /// 原文里的语句总数
    pub statement_count: usize,
}

impl SqlFilterPlan {
    /// 是否可以按过滤结果执行（没有未知语句）。
    pub fn is_executable(&self) -> bool {
        self.unknown.is_empty()
    }
}
