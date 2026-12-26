//! diff 结果与执行计划：结构化变更、风险分级、可执行 SQL。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 变更涉及的对象类型。
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ObjectKind {
    Schema,
    Extension,
    Enum,
    Domain,
    Sequence,
    Table,
    Column,
    Constraint,
    Index,
    /// 视图
    View,
    /// 函数 / 存储过程
    Function,
    /// 触发器
    Trigger,
    /// 行级安全策略
    Policy,
    /// 行级安全开关（`ENABLE/DISABLE/FORCE ROW LEVEL SECURITY`）
    RowSecurity,
    /// 注释（`COMMENT ON`）
    Comment,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Create,
    Alter,
    Drop,
}

/// 风险分级：safe（纯新增）、risky（改类型/加 NOT NULL 等可能因存量数据失败）、
/// destructive（DROP 或 drop+create）。
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    Safe,
    Risky,
    Destructive,
}

/// 单条变更。`changes` 的顺序即执行顺序：先事务组，后 concurrent 组。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SchemaChange {
    /// 对象类型：`schema` / `extension` / `enum` / `domain` / `sequence` / `table` /
    /// `column` / `constraint` / `index` / `view` / `function` / `trigger` / `policy` /
    /// `row_security` / `comment`
    pub object_kind: ObjectKind,
    /// 恒加引号的展示名 `"public"."orders"`。
    pub qualified_name: String,
    /// 变更种类：`create` / `alter` / `drop`。
    pub change: ChangeKind,
    /// 人读说明，如 `add column note text`、`drop table`。
    pub detail: String,
    /// 风险：`safe`（纯新增）/ `risky`（改类型、加 NOT NULL 等可能因存量数据失败）/
    /// `destructive`（DROP 或 drop+create）。
    pub risk: Risk,
    /// `risk == Destructive` 时为 true，便于前端单独展示。
    pub destructive: bool,
    /// false = 不能进事务（`CREATE INDEX CONCURRENTLY` 等），单独执行。
    pub transactional: bool,
    /// 可执行 SQL；`manual` 项为 None。
    pub sql: Option<String>,
    /// 无法自动化的原因（依赖冲突、PG 不支持原地修改等），此时不生成 SQL。
    pub manual_reason: Option<String>,
}

impl SchemaChange {
    pub fn manual(
        object_kind: ObjectKind,
        qualified_name: impl Into<String>,
        change: ChangeKind,
        detail: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            object_kind,
            qualified_name: qualified_name.into(),
            change,
            detail: detail.into(),
            risk: Risk::Destructive,
            destructive: true,
            transactional: true,
            sql: None,
            manual_reason: Some(reason.into()),
        }
    }
}

/// 按对象类型统计。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DiffSummary {
    pub create: BTreeMap<String, usize>,
    pub alter: BTreeMap<String, usize>,
    pub drop: BTreeMap<String, usize>,
    pub destructive: usize,
    pub manual: usize,
}

/// 执行计划。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SchemaPlan {
    /// `sha256(transactional_sql || concurrent_sql)`；apply 用它保证"看过的"与"执行的"一致。
    pub plan_hash: String,
    pub summary: DiffSummary,
    pub changes: Vec<SchemaChange>,
    /// 单事务执行的部分（含 `-- [n]` 标记注释行）。
    pub transactional_sql: String,
    /// 事务外逐条执行的部分（`CONCURRENTLY`）。
    pub concurrent_sql: String,
    /// 事务组中每条语句在 `transactional_sql` 内的 1-based 起始行，供 psql 错误行映射。
    pub transactional_lines: Vec<usize>,
}

impl SchemaPlan {
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }
}
