//! UserApp 库表结构 HTTP 接口：导出 / 对比 / 对齐执行（`/api/v1/userapp/db/.../schema/*`）。
//!
//! 执行 pipeline（导出 → diff → 执行 → 核对）在 `pg_schema_diff::sync`，与 app_manager 的
//! 部署链（start/restart 自动对齐）共用；这里只做 HTTP 编排：环境解析、通道选择（dev/prod）、
//! 快照源解析、错误信封映射。
//!
//! - export：容器内 `pg_dump --schema-only`（固定标志集见 `pg_utils::PG_SCHEMA_DUMP_FLAGS`），
//!   dev/prod 同一形态。
//! - diff：纯计算（`pg-schema-diff`），不触碰数据库；快照源可以是内联 SQL 或 export。
//! - apply：用相同输入重算计划（`expected_plan_hash` 不一致即拒绝），容器内 psql 单事务
//!   执行 + concurrent 组逐条执行；执行后重新导出核对，把 `converged` 与剩余差异返回。
//!   exec 结果未知按 `ERR_OPERATION_OUTCOME_UNKNOWN` 返回，对账路径是重新导出再 diff。
//!
//! 容器内命令与结果标记协议见 `shared_types::pg_utils::pg_apply_schema_script`。

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path, Query, State};
use pg_schema_diff::sync::{self as pipeline, SyncError};
use shared_types::*;
use tracing::info;

use crate::app_state::AppState;
use crate::userapp_forward::db::{
    DbAccessQuery, resolve_exec_target, resolve_exec_target_with_timeout,
};
use crate::userapp_forward::db_password::read_before;
use crate::{AppError, HttpResult};

/// pipeline 错误 → HTTP 错误信封。通道层错误保留原始错误码与诊断（带 stage）；
/// 其余按 [`SyncError::code`] 映射。
fn map_sync_error(stage: &'static str, error: SyncError) -> AppError {
    match error {
        SyncError::Transport(transport) => transport.into_app_error(stage),
        SyncError::Conflict(message) => AppError::conflict(&message),
        other => AppError::with_message(other.code(), other.to_string()),
    }
}

async fn resolve_source(
    runner: Option<&dyn PgCommandRunner>,
    source: &SnapshotSource,
    database: Option<&str>,
    max_bytes: usize,
) -> Result<String, AppError> {
    if let Some(sql) = &source.sql {
        pipeline::check_size(sql, "inline snapshot", max_bytes)
            .map_err(|error| map_sync_error("schema_diff", error))?;
        return Ok(sql.clone());
    }
    let Some(runner) = runner else {
        return Err(AppError::bad_request(
            "app_id is required when a snapshot source is an export",
        ));
    };
    let export = source.export.as_ref().ok_or_else(|| {
        AppError::bad_request("one of sql or export is required for each snapshot source")
    })?;
    let response =
        pipeline::export_snapshot(runner, database.or(export.database.as_deref()), max_bytes)
            .await
            .map_err(|error| map_sync_error("schema_export", error))?;
    Ok(response.sql)
}

/// 两个源里任一是 export 时，取它的环境；两者环境不同则拒绝（diff 不跨环境取数）。
fn export_stage(
    current: &SnapshotSource,
    target: &SnapshotSource,
) -> Result<Option<UserappStage>, AppError> {
    let stages: Vec<Option<UserappStage>> = [current, target]
        .iter()
        .map(|s| {
            s.export
                .as_ref()
                .and_then(|e| UserappStage::parse(&e.app_stage))
        })
        .collect();
    match (stages[0], stages[1]) {
        (Some(a), Some(b)) if a != b => Err(AppError::bad_request(
            "current and target export sources must use the same app_stage",
        )),
        (a, b) => Ok(a.or(b)),
    }
}

/// `POST /api/v1/userapp/db/{app_stage}/schema/export`
#[utoipa::path(
    post,
    path = "/api/v1/userapp/db/{app_stage}/schema/export",
    request_body = UserappDbSchemaExportRequest,
    params(
        ("app_stage" = String, Path, description = "目标环境：`dev`=开发容器（UserappBuilder）内的 PG；`prod`=运行容器（Userapp）内的 PG"),
        ("user_id" = Option<String>, Query, description = "可选归属用户 ID（白名单校验；宿主树 `dev/{user_id}/{app_id}` 分区预留，当前不参与定位）")
    ),
    responses(
        (status = 200, description = "HttpResult：成功时 data.sql 为 `pg_dump --schema-only` 原文；导出失败 ERR_DATABASE_COMMAND_FAILED，快照无效或超大小 ERR_PG_SCHEMA_SNAPSHOT_INVALID", body = HttpResult<UserappDbSchemaExportResponse>)
    ),
    tag = "Userapp · 双态 · 数据库",
    operation_id = "userapp_db_schema_export",
    summary = "导出库表结构快照",
    description = r#"
容器内执行 `pg_dump --schema-only --no-owner --no-privileges`（固定标志集），返回可直接作为
`schema/diff` / `schema/apply` 输入的完整快照。dev/prod 同一形态，两端导出后对比不会因格式差异产生假差异。
prod 环境未运行时自动唤醒并等待 PG 就绪；不修改任何数据。快照超过大小上限
（`RCODER_USERAPP_SCHEMA_MAX_BYTES`，默认 16 MiB）直接报错，不截断。
"#,
)]
pub(crate) async fn export_schema(
    State(state): State<Arc<AppState>>,
    Path(app_stage): Path<String>,
    Query(query): Query<DbAccessQuery>,
    Json(body): Json<UserappDbSchemaExportRequest>,
) -> Result<HttpResult<UserappDbSchemaExportResponse>, AppError> {
    query.validate()?;
    let stage = UserappStage::parse(&app_stage)
        .ok_or_else(|| AppError::bad_request(&invalid_app_stage_error(&app_stage)))?;
    body.validate().map_err(|e| AppError::bad_request(&e))?;
    let channel = resolve_exec_target(&state, stage, &body.app_id).await?;
    let response = pipeline::export_snapshot(
        &channel,
        body.database.as_deref(),
        state.config.userapp_storage.schema_max_snapshot_bytes,
    )
    .await
    .map_err(|error| map_sync_error("schema_export", error))?;
    info!(
        app_id = %body.app_id,
        app_stage = stage.as_str(),
        database = %response.database,
        bytes = response.bytes,
        statements = response.statement_count,
        "schema snapshot exported"
    );
    Ok(HttpResult::success(response))
}

/// `POST /api/v1/userapp/db/schema/diff`
#[utoipa::path(
    post,
    path = "/api/v1/userapp/db/schema/diff",
    request_body = UserappDbSchemaDiffRequest,
    params(
        ("user_id" = Option<String>, Query, description = "可选归属用户 ID（白名单校验；宿主树 `dev/{user_id}/{app_id}` 分区预留，当前不参与定位）")
    ),
    responses(
        (status = 200, description = "HttpResult：纯计算，不修改任何数据库；changes 按执行顺序排列，transactional=false 的语句（CREATE INDEX CONCURRENTLY）单独执行。快照含 DROP/RENAME、语法错误或超大小返回 ERR_PG_SCHEMA_SNAPSHOT_INVALID", body = HttpResult<UserappDbSchemaDiffResponse>)
    ),
    tag = "Userapp · 双态 · 数据库",
    operation_id = "userapp_db_schema_diff",
    summary = "对比两份库表结构快照",
    description = r#"
输入 `current` 与 `target` 两份**完整快照**（各自为 `{"sql": ...}` 或 `{"export": {"app_stage": ...}}`，
export 源需带 `app_id` 且两源环境一致），生成把 current 变成 target 的 DDL 计划：表、列、主键/唯一/
检查/外键/排他约束、索引（含部分索引、表达式、INCLUDE、WITH）、序列、枚举、域、扩展、schema。
破坏性语句（DROP 等）照常生成并以 `risk=destructive` 标出；PG 无法原地完成的差异（枚举标签删除/
重排、分区键变更等）列为 `manual_reason` 且不生成 SQL。`plan_hash` 用于 apply 时确认执行的就是本次
看过的计划。视图/函数/触发器/行级安全/注释同样参与对比；物化视图、权限/属主、规则、操作符、FDW 等不参与，
列在 `current_ignored`/`target_ignored` 并告警，不保证一致。
"#,
)]
pub(crate) async fn diff_schema(
    State(state): State<Arc<AppState>>,
    Query(query): Query<DbAccessQuery>,
    Json(body): Json<UserappDbSchemaDiffRequest>,
) -> Result<HttpResult<UserappDbSchemaDiffResponse>, AppError> {
    query.validate()?;
    body.validate().map_err(|e| AppError::bad_request(&e))?;
    let max = state.config.userapp_storage.schema_max_snapshot_bytes;
    let needs_export = body.current.requires_app_id() || body.target.requires_app_id();
    let Some(app_id) = body.app_id.as_deref().filter(|_| needs_export) else {
        if needs_export {
            return Err(AppError::bad_request(
                "app_id is required when a snapshot source is an export",
            ));
        }
        let response = pipeline::diff_snapshots(
            body.current.sql.as_deref().unwrap_or(""),
            body.target.sql.as_deref().unwrap_or(""),
            body.options,
            max,
        )
        .map_err(|error| map_sync_error("schema_diff", error))?;
        return Ok(HttpResult::success(response));
    };
    let stage = export_stage(&body.current, &body.target)?.ok_or_else(|| {
        AppError::bad_request("app_stage is required for export snapshot sources")
    })?;
    let channel = resolve_exec_target(&state, stage, app_id).await?;
    let database = body
        .current
        .export
        .as_ref()
        .and_then(|e| e.database.clone())
        .or_else(|| body.target.export.as_ref().and_then(|e| e.database.clone()));
    let current = resolve_source(Some(&channel), &body.current, database.as_deref(), max).await?;
    let target = resolve_source(Some(&channel), &body.target, database.as_deref(), max).await?;
    let response = pipeline::diff_snapshots(&current, &target, body.options, max)
        .map_err(|error| map_sync_error("schema_diff", error))?;
    info!(
        app_id,
        app_stage = stage.as_str(),
        plan_hash = %response.plan_hash,
        changes = response.changes.len(),
        destructive = response.summary.destructive,
        "schema diff computed"
    );
    Ok(HttpResult::success(response))
}

/// `POST /api/v1/userapp/db/{app_stage}/schema/apply`
#[utoipa::path(
    post,
    path = "/api/v1/userapp/db/{app_stage}/schema/apply",
    request_body = UserappDbSchemaApplyRequest,
    params(
        ("app_stage" = String, Path, description = "执行目标环境（典型为 `prod`）；current/target 若为 export 源须与之一致"),
        ("user_id" = Option<String>, Query, description = "可选归属用户 ID（白名单校验；宿主树 `dev/{user_id}/{app_id}` 分区预留，当前不参与定位）")
    ),
    responses(
        (status = 200, description = "HttpResult：data.applied=true 表示计划全部执行；事务组失败时 applied=false、failure 指向失败语句且事务已回滚；concurrent 组逐条生效，concurrent_failure 记录停止位置。verification 为执行后重新导出的核对结果，converged=false 时 remaining_changes 列出未对齐项。计划与 expected_plan_hash 不一致 ERR_CONFLICT；exec 结果未知 ERR_OPERATION_OUTCOME_UNKNOWN（重新导出再 diff 对账）", body = HttpResult<UserappDbSchemaApplyResponse>)
    ),
    tag = "Userapp · 双态 · 数据库",
    operation_id = "userapp_db_schema_apply",
    summary = "按快照对齐库表结构",
    description = r#"
服务端用与 diff 相同的输入重新计算计划（确定性），`expected_plan_hash` 不一致即拒绝（防止"看过的"与
"执行的"不是同一份计划）。事务组写入容器临时文件由 `psql -1 -v ON_ERROR_STOP=1` 单事务执行，失败即
整体回滚并返回失败语句与 PG 错误；`CREATE INDEX CONCURRENTLY` 等不能进事务的语句在事务提交后逐条执行，
失败即停并如实报告已成功部分。**包含破坏性语句（DROP 表/列/索引/约束/类型）并照常执行**，调用方应先
审阅 diff 结果。执行成功后自动重新导出并与 target 核对（`verification.converged`）。提供 `lifecycle_id`
时拒绝已换代应用；`request_id` 仅用于日志关联。超时（`RCODER_USERAPP_SCHEMA_APPLY_TIMEOUT_SECONDS`，
默认 600s）按结果未知处理，不会重试。
"#,
)]
pub(crate) async fn apply_schema(
    State(state): State<Arc<AppState>>,
    Path(app_stage): Path<String>,
    Query(query): Query<DbAccessQuery>,
    Json(body): Json<UserappDbSchemaApplyRequest>,
) -> Result<HttpResult<UserappDbSchemaApplyResponse>, AppError> {
    query.validate()?;
    let stage = UserappStage::parse(&app_stage)
        .ok_or_else(|| AppError::bad_request(&invalid_app_stage_error(&app_stage)))?;
    body.validate().map_err(|e| AppError::bad_request(&e))?;
    if let Some(current_stage) = export_stage(&body.current, &body.target)?
        && current_stage != stage
    {
        return Err(AppError::bad_request(
            "snapshot export sources must use the same app_stage as the apply target",
        ));
    }
    if let Some(expected) = &body.lifecycle_id {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let current =
            read_before(deadline, state.userapp_store.get_application(&body.app_id)).await?;
        if current
            .as_ref()
            .is_none_or(|app| &app.lifecycle_id != expected)
        {
            return Err(AppError::conflict(
                "Application lifecycle changed before schema apply",
            ));
        }
    }
    let storage = &state.config.userapp_storage;
    let timeout = Duration::from_secs(storage.schema_apply_timeout_seconds);
    let channel = resolve_exec_target_with_timeout(
        &state,
        stage,
        &body.app_id,
        timeout + Duration::from_secs(30),
    )
    .await?;
    let database = body.database.as_deref();
    let current = resolve_source(
        Some(&channel),
        &body.current,
        database,
        storage.schema_max_snapshot_bytes,
    )
    .await?;
    let target = resolve_source(
        Some(&channel),
        &body.target,
        database,
        storage.schema_max_snapshot_bytes,
    )
    .await?;
    let started = Instant::now();
    let response = pipeline::apply_snapshot(
        &channel,
        database,
        &current,
        &target,
        body.expected_plan_hash.as_deref(),
        body.options,
        storage.schema_max_snapshot_bytes,
        timeout,
    )
    .await
    .map_err(|error| map_sync_error("schema_apply", error))?;
    info!(
        app_id = %body.app_id,
        app_stage = stage.as_str(),
        request_id = ?body.request_id,
        plan_hash = %response.plan_hash,
        applied = response.applied,
        executed = response.executed.len(),
        converged = response.verification.as_ref().map(|v| v.converged),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "schema apply completed"
    );
    Ok(HttpResult::success(response))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pg_schema_diff::sync::SyncError;
    use shared_types::PgCommandError;

    fn inline(sql: &str) -> SnapshotSource {
        SnapshotSource {
            sql: Some(sql.to_owned()),
            export: None,
        }
    }

    fn export(stage: &str) -> SnapshotSource {
        SnapshotSource {
            sql: None,
            export: Some(SnapshotExportSource {
                app_stage: stage.to_owned(),
                database: None,
            }),
        }
    }

    #[test]
    fn export_stage_requires_both_sides_to_agree() {
        assert_eq!(export_stage(&inline(""), &inline(""),).unwrap(), None);
        assert_eq!(
            export_stage(&export("dev"), &inline("")).unwrap(),
            Some(UserappStage::Dev)
        );
        assert_eq!(
            export_stage(&inline(""), &export("prod")).unwrap(),
            Some(UserappStage::Prod)
        );
        let error = export_stage(&export("dev"), &export("prod")).unwrap_err();
        assert!(error.to_string().contains("same app_stage"), "{error}");
    }

    #[tokio::test]
    async fn inline_sources_resolve_without_a_runner() {
        let sql = resolve_source(
            None,
            &inline("CREATE TABLE public.t (a int);"),
            None,
            1 << 20,
        )
        .await
        .unwrap();
        assert_eq!(sql, "CREATE TABLE public.t (a int);");
        let error = resolve_source(None, &export("dev"), None, 1 << 20)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("app_id is required"), "{error}");
        let error = resolve_source(None, &inline("xx"), None, 1)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("exceeding the limit"), "{error}");
    }

    #[test]
    fn sync_errors_map_to_http_codes_and_keep_transport_diagnostics() {
        let error = map_sync_error("schema_export", SyncError::SnapshotInvalid("bad".into()));
        assert!(error.to_string().contains("bad"));
        let conflict = map_sync_error("schema_apply", SyncError::Conflict("changed".into()));
        assert!(conflict.to_string().contains("changed"));
        let transport = map_sync_error(
            "schema_apply",
            SyncError::Transport(PgCommandError::new(
                ERR_OPERATION_OUTCOME_UNKNOWN,
                "channel closed",
                PgCommandEvidence::OutcomeUnknown,
            )),
        );
        assert!(
            transport.to_string().contains("channel closed"),
            "{transport}"
        );
        assert_eq!(
            pipeline::SyncError::OutcomeUnknown("x".into()).code(),
            ERR_OPERATION_OUTCOME_UNKNOWN
        );
    }
}
