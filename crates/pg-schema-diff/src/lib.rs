//! UserApp PostgreSQL 库表结构快照的解析、diff 与 DDL 生成。
//!
//! 输入是两份"完整快照" SQL（平台 `pg_dump --schema-only` 导出，或用户提供的同形态
//! 文件），输出是把 `current` 变成 `target` 所需的 DDL 计划。本 crate 不触碰任何
//! 数据库：解析用 `pg_query`（PG 自带语法），模型与契约类型来自 `shared_types`。
//!
//! 流水线：[`preprocess`]（剔除 psql 元命令、切分）→ [`parse_snapshot`]（逐条解析、按
//! 快照语义重放、归一化）→ [`diff`]（结构化差异）→ [`plan`]（排序、风险分级、事务
//! 分组）→ [`emit`]（DDL 文本）。

pub mod error;

pub mod diff;
pub mod emit;
pub mod expr;
pub mod names;
pub mod objects;
pub mod phase2;
pub mod plan;
pub mod preprocess;
pub mod replay;
pub mod sql_filter;
pub mod sync;

pub use diff::DiffOptions;
pub use error::{Error, Result, SnapshotInvalid, SnapshotResult};
pub use plan::build_plan;
pub use replay::parse_snapshot;
use shared_types::pg_schema::model::SchemaModel;
use shared_types::pg_schema::plan::SchemaPlan;
pub use sql_filter::plan_sql_filter;

/// 两份快照解析 + diff 的结果：计划与两份模型（执行后核对要复用 target 模型）。
#[derive(Debug, Clone)]
pub struct SnapshotComparison {
    pub current: SchemaModel,
    pub target: SchemaModel,
    pub plan: SchemaPlan,
}

/// 一步完成：解析 `current`/`target` 两份完整快照并生成执行计划。
pub fn compare_snapshots(
    current_sql: &str,
    target_sql: &str,
    options: DiffOptions,
) -> Result<SnapshotComparison> {
    let current = parse_snapshot(current_sql)?;
    let target = parse_snapshot(target_sql)?;
    let plan = build_plan(&current, &target, options);
    Ok(SnapshotComparison {
        current,
        target,
        plan,
    })
}
