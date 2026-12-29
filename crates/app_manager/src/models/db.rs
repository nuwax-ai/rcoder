//! 数据库管理模型（app-runtime 镜像单容器自带 PG；rcoder exec psql 操作）

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// 重置 PG 密码请求（rcoder exec 容器内 psql ALTER USER，本地 trust 认证绕过当前密码）
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ResetDbPasswordRequest {
    /// 新密码（PG 密码，非空）
    pub password: String,
}

/// 新建 PG 库请求
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateDatabaseRequest {
    /// 新数据库名（PG 标识符规则：字母/数字/下划线，首字符字母/下划线）
    pub database: String,
    /// owner 用户名（可选；默认不指定 = 连接用户 $POSTGRES_USER）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

/// 包内 database SQL 的执行策略（部署链按请求与对齐结果决定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DatabaseSqlPolicy {
    /// 新机制启用且 `schema_sync.filter_database_sql=true`：过滤对齐已覆盖对象的结构语句
    pub filter_schema_ddl: bool,
    /// `schema_sync.database_sql_fallback`：对齐未收敛时回退为原文执行
    pub fallback_on_sync_failure: bool,
    /// 本次部署的结构对齐是否收敛（`schema_sync.converged`）；未请求对齐为 false
    pub sync_converged: bool,
}

impl DatabaseSqlPolicy {
    /// 不带 dev 快照 URL（未请求对齐）：包内 SQL 按原机制执行
    pub const fn original() -> Self {
        Self {
            filter_schema_ddl: false,
            fallback_on_sync_failure: false,
            sync_converged: false,
        }
    }
}

/// 单个文件的结构语句过滤方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseSqlMode {
    /// 已过滤结构语句，执行保留部分
    Filtered,
    /// 按原文执行（未启用过滤 / 回退 / 含无法解析的语句）
    Original,
}

/// 单个文件的过滤记录（进 `StartAppResult.sql_report.filtered`，可审计）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DatabaseSqlFilter {
    /// 相对 code 根路径
    pub file: String,
    /// 执行方式：`filtered`（已过滤结构语句，执行保留部分）/ `original`（按原文执行：
    /// 未启用过滤、回退、或含无法解析的语句）
    pub mode: DatabaseSqlMode,
    /// 按原文执行的原因（回退 / 无法解析）；过滤执行时为 None
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// 被过滤掉的结构语句（即使按原文执行也列出，供人工核对）
    pub dropped: Vec<shared_types::DroppedStatement>,
    /// 无法解析的语句
    pub unknown: Vec<shared_types::UnknownStatement>,
    /// 原文语句总数
    pub statement_count: usize,
}

/// database 目录 SQL 自动执行报告（发布 activate 后执行；失败仅收集不阻断）
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct DatabaseSqlReport {
    /// 执行成功的 SQL 文件（相对 code 根路径，按执行序）
    pub executed: Vec<String>,
    /// 执行失败的 SQL 文件与错误摘要（`{rel}: {stderr}`）
    pub failed: Vec<String>,
    /// 启用结构语句过滤时的逐文件记录；未启用为空
    #[serde(default)]
    pub filtered: Vec<DatabaseSqlFilter>,
}
