//! 部署链（start/restart）库表结构自动对齐的契约：选项与报告。
//!
//! 流程在 `pg-schema-diff::sync`（导出 prod 当前快照 → 与 dev 快照 diff → 执行 →
//! 重新导出核对），由 app_manager 的部署链调用。`strict=false`（缺省）时任何失败只进
//! 报告、不阻断部署（与 `sql_report` 同契约）；`strict=true` 时调用方按
//! [`SchemaSyncReport::failed`] 让部署失败。

use serde::{Deserialize, Serialize};

use super::http::{ExecutedStatement, StatementFailure};
use super::plan::SchemaChange;

/// 对齐选项（`StartAppRequest.schema_sync`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SchemaSyncOptions {
    /// 对齐失败是否让部署失败。缺省 false：失败只写入 `schema_sync` 报告，部署继续。
    pub strict: bool,
    /// 计划含破坏性变更（DROP 表/列/索引/约束/类型）时是否执行。缺省 true（保证库表
    /// 一致）；false 时拒绝执行并报告 `skipped=destructive_refused`。
    pub allow_destructive: bool,
    /// `CREATE/DROP INDEX` 加 `CONCURRENTLY`：不进事务、逐条执行，不锁写。
    pub index_concurrently: bool,
    /// 对齐的库名；缺省容器内 `$POSTGRES_DB`。须过 PG 标识符白名单。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// 新机制启用（带 `dev_schema_sql_url`）时，过滤包内 `database/` SQL 里**对齐已覆盖对象**
    /// 的结构语句（表/列/索引/约束/序列/枚举/域/扩展/schema/视图/函数/触发器/RLS/注释及其
    /// DROP/RENAME），其余语句（数据、会话、集群级、未覆盖对象）照常执行。
    /// 缺省 true：结构由对齐负责，包内 SQL 不再重复建/改。不带 URL 时无意义（不过滤）。
    pub filter_database_sql: bool,
    /// 对齐未收敛（失败或核对不一致）时是否回退为按原文执行包内 SQL。
    /// 缺省 false：一律过滤——对齐失败时 prod 不会从包内 SQL 得到结构，`sql_report` 与
    /// 日志会显式标注；关键应用建议开 `strict=true` 或本项。
    pub database_sql_fallback: bool,
}

impl Default for SchemaSyncOptions {
    fn default() -> Self {
        Self {
            strict: false,
            allow_destructive: true,
            index_concurrently: false,
            database: None,
            filter_database_sql: true,
            database_sql_fallback: false,
        }
    }
}

/// 对齐阶段（报告里定位失败发生在哪一步）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SchemaSyncStage {
    /// 容器内下载 dev 快照。
    Download,
    /// dev 快照解析/大小校验。
    Parse,
    /// 导出 prod 当前快照。
    Export,
    /// 计算差异计划。
    Plan,
    /// 执行差异 DDL。
    Apply,
    /// 执行后重新导出核对。
    Verify,
}

/// 未执行的原因（不是错误）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SchemaSyncSkipped {
    /// prod 与 dev 快照在对齐范围内已一致。
    NoChanges,
    /// 计划含破坏性变更且 `allow_destructive=false`。
    DestructiveRefused,
}

/// 对齐报告（`StartAppResult.schema_sync`）。`applied=true` 表示计划全部执行成功；
/// 是否一致看 `converged`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SchemaSyncReport {
    /// 未执行的原因：`no_changes` = 对齐范围内已一致；`destructive_refused` = 计划含破坏性
    /// 变更且 `allow_destructive=false`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<SchemaSyncSkipped>,
    /// dev 快照字节数。
    pub target_bytes: usize,
    /// 计划变更总数（含 manual 项）。
    pub changes_total: usize,
    /// 其中破坏性变更数。
    pub destructive: usize,
    /// 其中无法自动执行、需人工处理的项数（枚举标签删除等）。
    pub manual_items: usize,
    /// 计划指纹（与 diff/apply 接口的 `plan_hash` 同义）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_hash: Option<String>,
    /// 计划是否全部执行成功（并发组中途失败为 false）。
    pub applied: bool,
    /// 执行后核对：true=对齐范围内一致；false=仍有差异（见 `remaining_changes`）；
    /// None=未执行或核对导出失败。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub converged: Option<bool>,
    /// 事务组已执行的语句（事务失败时为空：已回滚）。
    #[serde(default)]
    pub executed: Vec<ExecutedStatement>,
    /// 事务组失败语句（整体已回滚）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<StatementFailure>,
    /// 并发组已执行的语句。
    #[serde(default)]
    pub concurrent_executed: Vec<ExecutedStatement>,
    /// 并发组失败语句（其后的语句未执行）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrent_failure: Option<StatementFailure>,
    /// 核对后仍未对齐的变更。
    #[serde(default)]
    pub remaining_changes: Vec<SchemaChange>,
    /// 失败发生的阶段：`download` / `parse` / `export` / `plan` / `apply` / `verify`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<SchemaSyncStage>,
    /// 失败错误码（shared_types 错误码；下载/解析/导出/执行各阶段）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    /// 失败详情。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// 总耗时。
    pub elapsed_ms: u64,
}

impl SchemaSyncReport {
    /// 是否算失败（`strict=true` 时据此让部署失败）：某阶段出错、事务组回滚、
    /// 或并发组中途失败。`skipped`、manual 项与 `converged=false` 不算失败。
    pub fn failed(&self) -> bool {
        self.error_code.is_some() || self.failure.is_some() || self.concurrent_failure.is_some()
    }
}
