//! 快照解析与计划生成错误。 Fail Fast：任何无法按快照语义重放的内容都显式拒绝，
//! 并定位到语句序号与首行，不静默忽略。

use std::fmt;

/// 快照无效：语法错误、含增量语句（DROP/RENAME）、无法解析的名字、超大小等。
#[derive(Debug, thiserror::Error)]
pub struct SnapshotInvalid {
    /// 0-based 语句序号（按切分后顺序）。
    pub statement_index: Option<usize>,
    /// 语句首行（已去除首尾空白，最长 120 字符），用于日志与错误展示。
    pub statement_head: Option<String>,
    /// 具体原因。
    pub reason: String,
}

impl SnapshotInvalid {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            statement_index: None,
            statement_head: None,
            reason: reason.into(),
        }
    }

    /// 附加语句定位信息。
    pub fn at(mut self, index: usize, sql: &str) -> Self {
        self.statement_index = Some(index);
        self.statement_head = Some(head_line(sql));
        self
    }
}

impl fmt::Display for SnapshotInvalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.statement_index, &self.statement_head) {
            (Some(index), Some(head)) => {
                write!(f, "statement #{} ({}): {}", index + 1, head, self.reason)
            }
            (Some(index), None) => write!(f, "statement #{}: {}", index + 1, self.reason),
            _ => write!(f, "{}", self.reason),
        }
    }
}

/// 计划生成失败：依赖冲突等无法自动化的差异。
#[derive(Debug, thiserror::Error)]
pub struct PlanUnsupported(pub String);

impl fmt::Display for PlanUnsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid schema snapshot: {0}")]
    SnapshotInvalid(#[from] SnapshotInvalid),
    #[error("unsupported schema plan: {0}")]
    PlanUnsupported(#[from] PlanUnsupported),
}

pub type Result<T> = std::result::Result<T, Error>;

/// 只会因快照无效而失败的内部函数返回值（在 `parse_snapshot` 汇总处转成 [`Error`]）。
pub type SnapshotResult<T> = std::result::Result<T, SnapshotInvalid>;

/// 语句首行：跳过空行与纯注释行（`--` / `/*` / `*`），裁剪到 120 字符，供错误定位展示。
/// 切分出的语句常以 pg_dump 的分节注释开头，首行若是 `--` 就失去了定位作用。
pub(crate) fn head_line(sql: &str) -> String {
    let line = sql
        .lines()
        .map(str::trim)
        .find(|l| {
            !l.is_empty() && !l.starts_with("--") && !l.starts_with("/*") && !l.starts_with('*')
        })
        .unwrap_or("");
    line.chars().take(120).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_invalid_display_points_to_statement() {
        let error = SnapshotInvalid::new("DROP is not allowed in a snapshot").at(
            2,
            "--\n-- Name: logs; Type: TABLE\n--\n\nDROP TABLE public.logs;\n",
        );
        assert_eq!(
            error.to_string(),
            "statement #3 (DROP TABLE public.logs;): DROP is not allowed in a snapshot"
        );
        assert_eq!(error.statement_index, Some(2));
    }
}
