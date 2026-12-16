//! `POST /api/v1/userapp/db/{app_stage}/schema/export|apply` 与
//! `POST /api/v1/userapp/db/schema/diff` 的请求/响应契约。
//!
//! 快照源有两种：直接给 SQL 内容，或让服务端从指定环境导出（`pg_dump --schema-only`）。
//! 两份快照都按"完整快照"语义解析，不接受增量迁移文件。

use serde::{Deserialize, Serialize};

use super::plan::SchemaPlan;
use super::{IgnoredStatement, ObjectKind, SchemaChange};

/// 快照大小上限的默认值（字节）：16 MiB。实际值由 rcoder-engine 配置决定。
pub const DEFAULT_SCHEMA_SNAPSHOT_MAX_BYTES: usize = 16 * 1024 * 1024;

/// 从指定环境导出快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SnapshotExportSource {
    /// `dev` 或 `prod`。
    pub app_stage: String,
    /// 缺省为容器内 `$POSTGRES_DB`；须过 PG 标识符白名单。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
}

/// 快照源：`sql` 与 `export` 二选一。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SnapshotSource {
    /// 快照 SQL 全文（`pg_dump --schema-only` 导出或同形态文件）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql: Option<String>,
    /// 由服务端从指定环境导出；提供时需要请求体带 `app_id`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export: Option<SnapshotExportSource>,
}

impl SnapshotSource {
    /// 结构校验：二选一、内容非空、环境名/库名合法。
    pub fn validate(&self, field: &str) -> Result<(), String> {
        match (&self.sql, &self.export) {
            (Some(_), Some(_)) => Err(format!("{field}: provide either sql or export, not both")),
            (None, None) => Err(format!("{field}: one of sql or export is required")),
            (Some(sql), None) => {
                if sql.trim().is_empty() {
                    return Err(format!("{field}.sql must not be empty"));
                }
                Ok(())
            }
            (None, Some(export)) => {
                if crate::UserappStage::parse(&export.app_stage).is_none() {
                    return Err(format!(
                        "{field}.export.app_stage: {}",
                        crate::invalid_app_stage_error(&export.app_stage)
                    ));
                }
                if let Some(database) = &export.database {
                    crate::pg_utils::validate_pg_identifier(database)
                        .map_err(|e| format!("{field}.export.database: {e}"))?;
                }
                Ok(())
            }
        }
    }

    /// 需要 `app_id` 的源（export）。
    pub fn requires_app_id(&self) -> bool {
        self.export.is_some()
    }
}

/// diff / apply 选项。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SchemaDiffOptions {
    /// `CREATE INDEX` / `DROP INDEX` 加 `CONCURRENTLY`：不进事务、单独逐条执行，不锁写。
    #[serde(default)]
    pub index_concurrently: bool,
}

/// `POST /api/v1/userapp/db/{app_stage}/schema/export` 请求体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UserappDbSchemaExportRequest {
    /// 应用 ID（定位 dev=开发容器 / prod=运行容器）
    pub app_id: String,
    /// 缺省为容器内 `$POSTGRES_DB`；须过 PG 标识符白名单。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
}

impl UserappDbSchemaExportRequest {
    /// Validate before resolving or waking any physical resource.
    pub fn validate(&self) -> Result<(), String> {
        crate::validate_identifier(&self.app_id, "app_id")?;
        if let Some(database) = &self.database {
            crate::pg_utils::validate_pg_identifier(database)?;
        }
        Ok(())
    }
}

/// 导出结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct UserappDbSchemaExportResponse {
    /// `pg_dump --schema-only` 原文（含头注释与 psql 元命令行）。
    pub sql: String,
    pub bytes: usize,
    /// 实际导出的库名（缺省时为容器内 `$POSTGRES_DB` 的值）。
    pub database: String,
    /// 取自 `-- Dumped from database version` 头。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_version: Option<String>,
    /// 去掉 psql 元命令行后的语句数。
    pub statement_count: usize,
}

/// `POST /api/v1/userapp/db/schema/diff` 请求体（纯计算，不触碰数据库）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UserappDbSchemaDiffRequest {
    /// 任一快照源为 `export` 时必填。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    pub current: SnapshotSource,
    pub target: SnapshotSource,
    #[serde(default)]
    pub options: SchemaDiffOptions,
}

impl UserappDbSchemaDiffRequest {
    pub fn validate(&self) -> Result<(), String> {
        self.current.validate("current")?;
        self.target.validate("target")?;
        if (self.current.requires_app_id() || self.target.requires_app_id())
            && let Some(app_id) = &self.app_id
        {
            crate::validate_identifier(app_id, "app_id")?;
        }
        Ok(())
    }
}

/// diff 响应：计划 + 两份快照各自被忽略的语句与告警。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct UserappDbSchemaDiffResponse {
    pub plan_hash: String,
    pub summary: super::plan::DiffSummary,
    pub changes: Vec<SchemaChange>,
    pub transactional_sql: String,
    pub concurrent_sql: String,
    pub current_ignored: Vec<IgnoredStatement>,
    pub target_ignored: Vec<IgnoredStatement>,
    pub warnings: Vec<String>,
}

impl UserappDbSchemaDiffResponse {
    pub fn new(
        plan: &SchemaPlan,
        current_ignored: Vec<IgnoredStatement>,
        target_ignored: Vec<IgnoredStatement>,
        warnings: Vec<String>,
    ) -> Self {
        Self {
            plan_hash: plan.plan_hash.clone(),
            summary: plan.summary.clone(),
            changes: plan.changes.clone(),
            transactional_sql: plan.transactional_sql.clone(),
            concurrent_sql: plan.concurrent_sql.clone(),
            current_ignored,
            target_ignored,
            warnings,
        }
    }
}

/// `POST /api/v1/userapp/db/{app_stage}/schema/apply` 请求体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UserappDbSchemaApplyRequest {
    pub app_id: String,
    /// 缺省为容器内 `$POSTGRES_DB`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    pub current: SnapshotSource,
    pub target: SnapshotSource,
    /// 可选：与 diff 响应的 `plan_hash` 比对，不一致返回冲突（防止结构已变化）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_plan_hash: Option<String>,
    #[serde(default)]
    pub options: SchemaDiffOptions,
    /// 原请求身份，用于日志关联与重放识别。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// 拒绝已换代的应用生命周期。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_id: Option<String>,
}

impl UserappDbSchemaApplyRequest {
    /// Validate before resolving or waking any physical resource.
    pub fn validate(&self) -> Result<(), String> {
        crate::validate_identifier(&self.app_id, "app_id")?;
        if let Some(database) = &self.database {
            crate::pg_utils::validate_pg_identifier(database)?;
        }
        for value in [&self.request_id, &self.lifecycle_id].into_iter().flatten() {
            crate::validate_identifier(value, "request/lifecycle identity")?;
        }
        self.current.validate("current")?;
        self.target.validate("target")?;
        Ok(())
    }
}

/// 已执行的语句。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ExecutedStatement {
    /// 在 `changes` 中的下标。
    pub index: usize,
    pub sql: String,
    /// 对象类型：`schema` / `extension` / `enum` / `domain` / `sequence` / `table` /
    /// `column` / `constraint` / `index` / `view` / `function` / `trigger` / `policy` /
    /// `row_security` / `comment`。
    pub object_kind: ObjectKind,
    pub qualified_name: String,
}

/// 失败的语句与 PG 错误。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct StatementFailure {
    /// 在 `changes` 中的下标。
    pub index: usize,
    pub sql: String,
    /// 对象类型：`schema` / `extension` / `enum` / `domain` / `sequence` / `table` /
    /// `column` / `constraint` / `index` / `view` / `function` / `trigger` / `policy` /
    /// `row_security` / `comment`。
    pub object_kind: ObjectKind,
    pub qualified_name: String,
    /// psql/PG 错误文本（已去掉命令行回显）。
    pub error: String,
    /// psql 报错所在文件行号（1-based）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub psql_line: Option<usize>,
}

/// 执行后核对：重新导出当前库，与 target 比较。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SchemaVerification {
    /// 一期对象范围内已与 target 一致。
    pub converged: bool,
    /// 未对齐的变更（含 manual 项）。
    pub remaining_changes: Vec<SchemaChange>,
    /// 核对用导出的语句数。
    pub exported_statement_count: usize,
}

/// apply 响应。`applied=true` 仅表示计划全部执行成功；是否一致看 `verification.converged`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct UserappDbSchemaApplyResponse {
    pub applied: bool,
    pub plan_hash: String,
    /// 事务组已执行的语句（失败时为空：事务已回滚）。
    pub executed: Vec<ExecutedStatement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<StatementFailure>,
    /// concurrent 组已执行的语句（逐条生效，不回滚）。
    pub concurrent_executed: Vec<ExecutedStatement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrent_failure: Option<StatementFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<SchemaVerification>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sql_source(sql: &str) -> SnapshotSource {
        SnapshotSource {
            sql: Some(sql.to_owned()),
            export: None,
        }
    }

    #[test]
    fn snapshot_source_requires_exactly_one_variant() {
        assert!(
            sql_source("CREATE TABLE t (a int);")
                .validate("current")
                .is_ok()
        );
        assert!(sql_source("   ").validate("current").is_err());
        let both = SnapshotSource {
            sql: Some("SELECT 1".into()),
            export: Some(SnapshotExportSource {
                app_stage: "prod".into(),
                database: None,
            }),
        };
        assert!(both.validate("current").unwrap_err().contains("not both"));
        let none = SnapshotSource {
            sql: None,
            export: None,
        };
        assert!(none.validate("current").unwrap_err().contains("required"));
    }

    #[test]
    fn snapshot_export_source_validates_stage_and_database() {
        let bad_stage = SnapshotSource {
            sql: None,
            export: Some(SnapshotExportSource {
                app_stage: "staging".into(),
                database: None,
            }),
        };
        assert!(bad_stage.validate("target").is_err());
        let bad_db = SnapshotSource {
            sql: None,
            export: Some(SnapshotExportSource {
                app_stage: "dev".into(),
                database: Some("db; drop".into()),
            }),
        };
        let error = bad_db.validate("target").unwrap_err();
        assert!(error.contains("target.export.database"), "{error}");
        assert!(bad_db.requires_app_id());
        assert!(!sql_source("SELECT 1").requires_app_id());
    }

    #[test]
    fn apply_request_validates_identity_and_sources() {
        let ok = UserappDbSchemaApplyRequest {
            app_id: "app1".into(),
            database: None,
            current: sql_source("CREATE TABLE t (a int);"),
            target: sql_source("CREATE TABLE t (a int, b text);"),
            expected_plan_hash: None,
            options: SchemaDiffOptions::default(),
            request_id: None,
            lifecycle_id: None,
        };
        assert!(ok.validate().is_ok());
        let mut bad = ok.clone();
        bad.database = Some("x'".into());
        assert!(bad.validate().is_err());
        let mut missing_target = ok;
        missing_target.target = SnapshotSource {
            sql: None,
            export: None,
        };
        assert!(missing_target.validate().unwrap_err().contains("target"));
    }
}
