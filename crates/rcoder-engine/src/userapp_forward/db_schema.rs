//! UserApp 库表结构：导出 / 对比 / 对齐执行（`/api/v1/userapp/db/.../schema/*`）。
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
use axum::extract::{Path, State};
use shared_types::pg_utils::{parse_pg_apply_markers, pg_apply_schema_script, pg_schema_dump_cmd};
use shared_types::*;
use tracing::{info, warn};

use crate::app_state::AppState;
use crate::userapp_forward::db::{resolve_exec_target, resolve_exec_target_with_timeout};
use crate::userapp_forward::db_password::read_before;
use crate::{AppError, HttpResult};

const MAX_ERROR_BRIEF_CHARS: usize = 2000;

fn invalid(detail: impl Into<String>) -> AppError {
    AppError::with_message(ERR_PG_SCHEMA_SNAPSHOT_INVALID, detail)
}

fn brief(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= MAX_ERROR_BRIEF_CHARS {
        trimmed.to_owned()
    } else {
        trimmed.chars().take(MAX_ERROR_BRIEF_CHARS).collect()
    }
}

/// 容器内导出：`pg_dump` 非零退出、空输出、超大小、导出内容不可解析都明确报错。
pub(crate) async fn export_snapshot(
    runner: &dyn PgCommandRunner,
    database: Option<&str>,
    max_bytes: usize,
) -> Result<UserappDbSchemaExportResponse, AppError> {
    let outcome = runner
        .run(&pg_schema_dump_cmd(database), PgCommandMode::ReadOnly)
        .await
        .map_err(|error| error.into_app_error("schema_export"))?;
    if outcome.exit_code != 0 {
        return Err(AppError::with_message(
            ERR_DATABASE_COMMAND_FAILED,
            format!(
                "pg_dump exited with {}: {}",
                outcome.exit_code,
                brief(&outcome.stderr)
            ),
        ));
    }
    let sql = outcome.stdout;
    if sql.trim().is_empty() {
        return Err(AppError::with_message(
            ERR_DATABASE_COMMAND_FAILED,
            "pg_dump produced no output",
        ));
    }
    check_size(&sql, "exported snapshot", max_bytes)?;
    let model = pg_schema_diff::parse_snapshot(&sql)
        .map_err(|error| invalid(format!("exported snapshot cannot be parsed: {error}")))?;
    let database_name = match database {
        Some(name) => name.to_owned(),
        None => current_database(runner).await?,
    };
    let server_version = sql
        .lines()
        .find_map(|line| line.trim().strip_prefix("-- Dumped from database version "))
        .map(str::to_owned);
    Ok(UserappDbSchemaExportResponse {
        statement_count: model.statement_count,
        bytes: sql.len(),
        database: database_name,
        server_version,
        sql,
    })
}

/// 导出源缺省库名时，问一次 `current_database()`（只读，与 pg_dump 同一通道）。
async fn current_database(runner: &dyn PgCommandRunner) -> Result<String, AppError> {
    let command =
        "psql -X -U \"$POSTGRES_USER\" -d \"$POSTGRES_DB\" -tAc 'select current_database()'";
    let outcome = runner
        .run(command, PgCommandMode::ReadOnly)
        .await
        .map_err(|error| error.into_app_error("schema_export"))?;
    if outcome.exit_code != 0 {
        return Err(AppError::with_message(
            ERR_DATABASE_COMMAND_FAILED,
            format!(
                "current_database() exited with {}: {}",
                outcome.exit_code,
                brief(&outcome.stderr)
            ),
        ));
    }
    let name = outcome.stdout.trim();
    if name.is_empty() || name.contains(['\n', '\r']) {
        return Err(AppError::with_message(
            ERR_DATABASE_COMMAND_FAILED,
            "current_database() returned an unexpected value",
        ));
    }
    Ok(name.to_owned())
}

fn check_size(sql: &str, field: &str, max_bytes: usize) -> Result<(), AppError> {
    if sql.len() > max_bytes {
        return Err(invalid(format!(
            "{field} is {} bytes, exceeding the limit of {max_bytes} bytes",
            sql.len()
        )));
    }
    Ok(())
}

/// 纯计算：两份快照 → 计划响应。
pub(crate) fn diff_snapshots(
    current: &str,
    target: &str,
    options: SchemaDiffOptions,
    max_bytes: usize,
) -> Result<UserappDbSchemaDiffResponse, AppError> {
    check_size(current, "current snapshot", max_bytes)?;
    check_size(target, "target snapshot", max_bytes)?;
    let comparison = pg_schema_diff::compare_snapshots(
        current,
        target,
        pg_schema_diff::DiffOptions {
            index_concurrently: options.index_concurrently,
        },
    )
    .map_err(|error| invalid(error.to_string()))?;
    let mut warnings = Vec::new();
    for (side, model) in [
        ("current", &comparison.current),
        ("target", &comparison.target),
    ] {
        if !model.ignored.is_empty() {
            warnings.push(format!(
                "{side} snapshot contains {} statement(s) outside phase-1 scope (views, functions, triggers, comments, privileges...); consistency is not guaranteed for them",
                model.ignored.len()
            ));
        }
        warnings.extend(model.warnings.iter().cloned());
    }
    Ok(UserappDbSchemaDiffResponse::new(
        &comparison.plan,
        comparison.current.ignored.clone(),
        comparison.target.ignored.clone(),
        warnings,
    ))
}

/// 对齐执行。先重算计划并校验 `expected_plan_hash`，再执行、再导出核对。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_snapshot(
    runner: &dyn PgCommandRunner,
    database: Option<&str>,
    current: &str,
    target: &str,
    expected_plan_hash: Option<&str>,
    options: SchemaDiffOptions,
    max_bytes: usize,
    timeout: Duration,
) -> Result<UserappDbSchemaApplyResponse, AppError> {
    check_size(current, "current snapshot", max_bytes)?;
    check_size(target, "target snapshot", max_bytes)?;
    let comparison = pg_schema_diff::compare_snapshots(
        current,
        target,
        pg_schema_diff::DiffOptions {
            index_concurrently: options.index_concurrently,
        },
    )
    .map_err(|error| invalid(error.to_string()))?;
    let plan = &comparison.plan;
    if let Some(expected) = expected_plan_hash
        && expected != plan.plan_hash
    {
        return Err(AppError::conflict(
            "schema plan changed since the reviewed diff; run diff again",
        ));
    }
    let transactional: Vec<(usize, &SchemaChange)> = plan
        .changes
        .iter()
        .enumerate()
        .filter(|(_, c)| c.transactional && c.sql.is_some())
        .collect();
    let concurrent: Vec<(usize, &SchemaChange)> = plan
        .changes
        .iter()
        .enumerate()
        .filter(|(_, c)| !c.transactional && c.sql.is_some())
        .collect();
    if transactional.is_empty() && concurrent.is_empty() {
        let verification =
            verify_after_apply(runner, database, &comparison.target, max_bytes).await;
        return Ok(UserappDbSchemaApplyResponse {
            applied: true,
            plan_hash: plan.plan_hash.clone(),
            executed: Vec::new(),
            failure: None,
            concurrent_executed: Vec::new(),
            concurrent_failure: None,
            verification,
        });
    }
    let concurrent_sql: Vec<String> = concurrent
        .iter()
        .map(|(_, c)| c.sql.clone().unwrap_or_default())
        .collect();
    let script = pg_apply_schema_script(database, &plan.transactional_sql, &concurrent_sql)
        .map_err(invalid)?;
    let started = Instant::now();
    let outcome = match tokio::time::timeout(timeout, runner.run(&script, PgCommandMode::Write))
        .await
    {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => return Err(error.into_app_error("schema_apply")),
        Err(_) => {
            warn!(
                "schema apply did not return within {}s; treating outcome as unknown",
                timeout.as_secs()
            );
            return Err(AppError::with_message(
                ERR_OPERATION_OUTCOME_UNKNOWN,
                format!(
                    "schema apply did not return within {} seconds; psql may still be running in the container. Export the current schema and diff again to reconcile.",
                    timeout.as_secs()
                ),
            ));
        }
    };
    let Some(markers) = parse_pg_apply_markers(&outcome.stdout) else {
        warn!(
            exit_code = outcome.exit_code,
            "schema apply script ended before reporting a result"
        );
        return Err(AppError::with_message(
            ERR_OPERATION_OUTCOME_UNKNOWN,
            format!(
                "schema apply script exited with {} before reporting a result; export the current schema and diff again to reconcile. {}",
                outcome.exit_code,
                brief(&outcome.stderr)
            ),
        ));
    };
    info!(
        elapsed_ms = started.elapsed().as_millis() as u64,
        transactional = transactional.len(),
        concurrent_ok = markers.concurrent_ok,
        transactional_rc = markers.transactional_rc,
        concurrent_rc = markers.concurrent_rc,
        "schema apply finished"
    );
    let executed = |changes: &[(usize, &SchemaChange)]| -> Vec<ExecutedStatement> {
        changes
            .iter()
            .map(|(index, c)| ExecutedStatement {
                index: *index,
                sql: c.sql.clone().unwrap_or_default(),
                object_kind: c.object_kind,
                qualified_name: c.qualified_name.clone(),
            })
            .collect()
    };
    if markers.transactional_rc != 0 {
        let failure = map_transactional_failure(&outcome.stderr, plan, &transactional);
        return Ok(UserappDbSchemaApplyResponse {
            applied: false,
            plan_hash: plan.plan_hash.clone(),
            executed: Vec::new(),
            failure: Some(failure),
            concurrent_executed: Vec::new(),
            concurrent_failure: None,
            verification: None,
        });
    }
    let concurrent_failure = if markers.concurrent_rc != 0 {
        concurrent
            .get(markers.concurrent_ok)
            .map(|(index, c)| StatementFailure {
                index: *index,
                sql: c.sql.clone().unwrap_or_default(),
                object_kind: c.object_kind,
                qualified_name: c.qualified_name.clone(),
                error: psql_error_text(&outcome.stderr),
                psql_line: None,
            })
            .or_else(|| {
                Some(StatementFailure {
                    index: 0,
                    sql: String::new(),
                    object_kind: ObjectKind::Index,
                    qualified_name: String::new(),
                    error: psql_error_text(&outcome.stderr),
                    psql_line: None,
                })
            })
    } else {
        None
    };
    let verification = verify_after_apply(runner, database, &comparison.target, max_bytes).await;
    Ok(UserappDbSchemaApplyResponse {
        applied: concurrent_failure.is_none(),
        plan_hash: plan.plan_hash.clone(),
        executed: executed(&transactional),
        failure: None,
        concurrent_executed: executed(&concurrent[..markers.concurrent_ok.min(concurrent.len())]),
        concurrent_failure,
        verification,
    })
}

/// 把 psql 的 `psql:<file>:<line>: ERROR: ...` 映射回计划里的语句。
pub(crate) fn map_transactional_failure(
    stderr: &str,
    plan: &SchemaPlan,
    transactional: &[(usize, &SchemaChange)],
) -> StatementFailure {
    let psql_line = stderr.lines().rev().find_map(|line| {
        let rest = line.trim().strip_prefix("psql:")?;
        let mut parts = rest.splitn(3, ':');
        let file = parts.next()?;
        let line = parts.next()?.trim().parse::<usize>().ok()?;
        if file.is_empty() {
            return None;
        }
        Some(line)
    });
    let position = match psql_line {
        Some(line) => plan
            .transactional_lines
            .iter()
            .rposition(|start| *start <= line)
            .unwrap_or(0),
        None => 0,
    };
    let (index, sql, object_kind, qualified_name) = transactional
        .get(position)
        .map(|(index, c)| {
            (
                *index,
                c.sql.clone().unwrap_or_default(),
                c.object_kind,
                c.qualified_name.clone(),
            )
        })
        .unwrap_or((0, String::new(), ObjectKind::Table, String::new()));
    StatementFailure {
        index,
        sql,
        object_kind,
        qualified_name,
        error: psql_error_text(stderr),
        psql_line,
    }
}

/// psql 错误文本：最后一条 `ERROR:`/`FATAL:` 及其后的 DETAIL/HINT/LINE 行。
pub(crate) fn psql_error_text(stderr: &str) -> String {
    let lines: Vec<&str> = stderr.lines().collect();
    let Some(start) = lines
        .iter()
        .rposition(|line| line.contains("ERROR:") || line.contains("FATAL:"))
    else {
        return brief(stderr);
    };
    let mut collected: Vec<&str> = Vec::new();
    for line in &lines[start..] {
        let text = line.trim();
        if !collected.is_empty()
            && !(text.starts_with("DETAIL:")
                || text.starts_with("HINT:")
                || text.starts_with("LINE ")
                || text.starts_with("CONTEXT:"))
        {
            break;
        }
        collected.push(text);
    }
    brief(&collected.join("\n"))
}

/// 执行后核对：重新导出当前库并与 target diff。此时变更已经提交，核对失败
/// 不能把已生效的执行结果报成错误——记 warn 并返回 None，由调用方重新导出核对。
async fn verify_after_apply(
    runner: &dyn PgCommandRunner,
    database: Option<&str>,
    target: &SchemaModel,
    max_bytes: usize,
) -> Option<SchemaVerification> {
    match verify(runner, database, target, max_bytes).await {
        Ok(verification) => Some(verification),
        Err(error) => {
            warn!(
                error = %error,
                "schema apply committed but the verification export failed; re-export to reconcile"
            );
            None
        }
    }
}

/// 重新导出当前库并与 target diff。核对失败不伪造成功，返回错误。
async fn verify(
    runner: &dyn PgCommandRunner,
    database: Option<&str>,
    target: &SchemaModel,
    max_bytes: usize,
) -> Result<SchemaVerification, AppError> {
    let exported = export_snapshot(runner, database, max_bytes).await?;
    let model = pg_schema_diff::parse_snapshot(&exported.sql)
        .map_err(|error| invalid(format!("verification snapshot cannot be parsed: {error}")))?;
    let remaining =
        pg_schema_diff::build_plan(&model, target, pg_schema_diff::DiffOptions::default());
    Ok(SchemaVerification {
        converged: remaining.is_empty(),
        remaining_changes: remaining.changes,
        exported_statement_count: model.statement_count,
    })
}

/// 解析一个快照源：内联 SQL 直接返回；export 源经容器导出。
async fn resolve_source(
    runner: Option<&dyn PgCommandRunner>,
    source: &SnapshotSource,
    database: Option<&str>,
    max_bytes: usize,
) -> Result<String, AppError> {
    if let Some(sql) = &source.sql {
        check_size(sql, "inline snapshot", max_bytes)?;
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
        export_snapshot(runner, database.or(export.database.as_deref()), max_bytes).await?;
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
        ("app_stage" = String, Path, description = "目标环境：`dev`=开发容器（UserappBuilder）内的 PG；`prod`=运行容器（Userapp）内的 PG")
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
    Json(body): Json<UserappDbSchemaExportRequest>,
) -> Result<HttpResult<UserappDbSchemaExportResponse>, AppError> {
    let stage = UserappStage::parse(&app_stage)
        .ok_or_else(|| AppError::bad_request(&invalid_app_stage_error(&app_stage)))?;
    body.validate().map_err(|e| AppError::bad_request(&e))?;
    let channel = resolve_exec_target(&state, stage, &body.app_id).await?;
    let response = export_snapshot(
        &channel,
        body.database.as_deref(),
        state.config.userapp_storage.schema_max_snapshot_bytes,
    )
    .await?;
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
看过的计划。二期对象（视图/函数/触发器/RLS/注释/权限）只警告，不保证一致。
"#,
)]
pub(crate) async fn diff_schema(
    State(state): State<Arc<AppState>>,
    Json(body): Json<UserappDbSchemaDiffRequest>,
) -> Result<HttpResult<UserappDbSchemaDiffResponse>, AppError> {
    body.validate().map_err(|e| AppError::bad_request(&e))?;
    let max = state.config.userapp_storage.schema_max_snapshot_bytes;
    let needs_export = body.current.requires_app_id() || body.target.requires_app_id();
    let Some(app_id) = body.app_id.as_deref().filter(|_| needs_export) else {
        if needs_export {
            return Err(AppError::bad_request(
                "app_id is required when a snapshot source is an export",
            ));
        }
        let response = diff_snapshots(
            body.current.sql.as_deref().unwrap_or(""),
            body.target.sql.as_deref().unwrap_or(""),
            body.options,
            max,
        )?;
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
    let response = diff_snapshots(&current, &target, body.options, max)?;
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
        ("app_stage" = String, Path, description = "执行目标环境（典型为 `prod`）；current/target 若为 export 源须与之一致")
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
    Json(body): Json<UserappDbSchemaApplyRequest>,
) -> Result<HttpResult<UserappDbSchemaApplyResponse>, AppError> {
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
    let response = apply_snapshot(
        &channel,
        database,
        &current,
        &target,
        body.expected_plan_hash.as_deref(),
        body.options,
        storage.schema_max_snapshot_bytes,
        timeout,
    )
    .await?;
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
    use std::collections::VecDeque;
    use std::time::Duration;

    use async_trait::async_trait;
    use shared_types::pg_schema::plan::{ChangeKind, ObjectKind, Risk};

    use super::*;

    /// 可编排的容器执行替身：按顺序弹出预设结果，并记录收到的命令。
    struct FakeRunner {
        responses: std::sync::Mutex<VecDeque<Fake>>,
        commands: Arc<std::sync::Mutex<Vec<String>>>,
    }

    enum Fake {
        Outcome(i64, &'static str, &'static str),
        Error(&'static str),
        Hang,
    }

    impl FakeRunner {
        fn scripted(responses: Vec<Fake>) -> (Self, Arc<std::sync::Mutex<Vec<String>>>) {
            let commands = Arc::new(std::sync::Mutex::new(Vec::new()));
            let runner = Self {
                responses: std::sync::Mutex::new(responses.into()),
                commands: commands.clone(),
            };
            (runner, commands)
        }
    }

    #[async_trait]
    impl PgCommandRunner for FakeRunner {
        async fn run(
            &self,
            command: &str,
            _mode: PgCommandMode,
        ) -> Result<CommandOutcome, PgCommandError> {
            self.commands.lock().unwrap().push(command.to_owned());
            let next = self.responses.lock().unwrap().pop_front();
            match next {
                Some(Fake::Outcome(code, stdout, stderr)) => Ok(CommandOutcome {
                    exit_code: code,
                    stdout: stdout.to_owned(),
                    stderr: stderr.to_owned(),
                }),
                Some(Fake::Error(code)) => Err(PgCommandError::new(
                    code,
                    "fake",
                    PgCommandEvidence::OutcomeUnknown,
                )),
                Some(Fake::Hang) => {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    Ok(CommandOutcome {
                        exit_code: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                }
                None => panic!("no scripted response"),
            }
        }
    }

    fn code_of(error: &AppError) -> String {
        match error {
            AppError::Structured(detail) => detail.code.clone(),
            other => other.to_string(),
        }
    }

    const DUMP: &str = "-- PostgreSQL database dump\n\\restrict AbC\n-- Dumped from database version 16.10\nSET statement_timeout = 0;\nCREATE TABLE public.t (a integer NOT NULL);\nALTER TABLE ONLY public.t ADD CONSTRAINT t_pkey PRIMARY KEY (a);\n\\unrestrict AbC\n";

    #[tokio::test]
    async fn export_parses_header_counts_statements_and_resolves_default_database() {
        let (runner, _commands) = FakeRunner::scripted(vec![
            Fake::Outcome(0, DUMP, ""),
            Fake::Outcome(0, "appdb\n", ""),
        ]);
        let response = export_snapshot(&runner, None, 1 << 20).await.unwrap();
        assert_eq!(response.database, "appdb");
        assert_eq!(response.server_version.as_deref(), Some("16.10"));
        assert_eq!(response.statement_count, 3);
        assert!(response.sql.starts_with("-- PostgreSQL database dump"));
        let (runner, _commands) = FakeRunner::scripted(vec![Fake::Outcome(0, DUMP, "")]);
        let response = export_snapshot(&runner, Some("named"), 1 << 20)
            .await
            .unwrap();
        assert_eq!(response.database, "named");
    }

    #[tokio::test]
    async fn export_fails_fast_on_pg_dump_error_and_size_limit() {
        let (runner, _commands) =
            FakeRunner::scripted(vec![Fake::Outcome(3, "", "pg_dump: error: connection")]);
        let error = export_snapshot(&runner, None, 1 << 20).await.unwrap_err();
        assert_eq!(code_of(&error), ERR_DATABASE_COMMAND_FAILED);
        assert!(error.to_string().contains("connection"));
        let (runner, _commands) = FakeRunner::scripted(vec![Fake::Outcome(0, DUMP, "")]);
        let error = export_snapshot(&runner, Some("x"), 16).await.unwrap_err();
        assert_eq!(code_of(&error), ERR_PG_SCHEMA_SNAPSHOT_INVALID);
        assert!(error.to_string().contains("exceeding the limit"));
    }

    #[test]
    fn diff_rejects_drop_statements_and_reports_destructive_plan() {
        let error = diff_snapshots(
            "DROP TABLE public.t;",
            "CREATE TABLE public.t (a int);",
            SchemaDiffOptions::default(),
            1 << 20,
        )
        .unwrap_err();
        assert_eq!(code_of(&error), ERR_PG_SCHEMA_SNAPSHOT_INVALID);
        assert!(error.to_string().contains("statement #1"), "{}", error);

        let response = diff_snapshots(
            "CREATE TABLE public.t (a int); CREATE TABLE public.old (a int);",
            "CREATE TABLE public.t (a int, b text);",
            SchemaDiffOptions::default(),
            1 << 20,
        )
        .unwrap();
        assert_eq!(response.changes.len(), 2);
        let drop = response
            .changes
            .iter()
            .find(|c| c.change == ChangeKind::Drop)
            .unwrap();
        assert_eq!(drop.risk, Risk::Destructive);
        assert!(drop.destructive);
        assert_eq!(drop.qualified_name, "\"public\".\"old\"");
        assert!(
            response
                .transactional_sql
                .contains("DROP TABLE \"public\".\"old\"")
        );
        assert_eq!(response.plan_hash.len(), 64);
    }

    #[tokio::test]
    async fn apply_rejects_plan_hash_mismatch_before_touching_the_container() {
        let (runner, _commands) = FakeRunner::scripted(vec![]);
        let error = apply_snapshot(
            &runner,
            Some("appdb"),
            "CREATE TABLE public.t (a int);",
            "CREATE TABLE public.t (a int, b text);",
            Some("0000000000000000000000000000000000000000000000000000000000000000"),
            SchemaDiffOptions::default(),
            1 << 20,
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert_eq!(code_of(&error), ERR_CONFLICT);
    }

    #[tokio::test]
    async fn apply_runs_single_transaction_then_verifies_convergence() {
        let target = "CREATE TABLE public.t (a int, b text);";
        let (runner, commands) = FakeRunner::scripted(vec![
            Fake::Outcome(
                0,
                "RCODER_APPLY_TX_RC=0\nRCODER_APPLY_CC_OK=0\nRCODER_APPLY_CC_RC=0\n",
                "",
            ),
            Fake::Outcome(0, target, ""),
        ]);
        let response = apply_snapshot(
            &runner,
            Some("appdb"),
            "CREATE TABLE public.t (a int);",
            target,
            None,
            SchemaDiffOptions::default(),
            1 << 20,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(response.applied);
        assert_eq!(response.executed.len(), 1);
        assert_eq!(response.executed[0].object_kind, ObjectKind::Column);
        assert!(response.executed[0].sql.contains("ADD COLUMN \"b\" text"));
        let verification = response.verification.unwrap();
        assert!(verification.converged);
        let recorded = commands.lock().unwrap();
        assert_eq!(recorded.len(), 2, "apply script + verification export");
        assert!(
            recorded[0]
                .contains("psql -X -q -U \"$POSTGRES_USER\" -d \"appdb\" -v ON_ERROR_STOP=1 -1 -f")
        );
        assert!(recorded[0].contains("ADD COLUMN \"b\" text"));
        assert!(recorded[1].starts_with("pg_dump"));
    }

    #[tokio::test]
    async fn apply_transaction_failure_maps_psql_line_to_statement() {
        let current = "CREATE TABLE public.t (a int);";
        let target =
            "CREATE TABLE public.t (a int, b text, c int); CREATE INDEX t_c_idx ON public.t (c);";
        let (runner, _commands) = FakeRunner::scripted(vec![Fake::Outcome(
            3,
            "RCODER_APPLY_TX_RC=3",
            "psql:/tmp/rcoder-schema-apply.abc:5: ERROR:  column \"c\" of relation \"t\" already exists\nLINE 1: ... c integer\n",
        )]);
        let response = apply_snapshot(
            &runner,
            None,
            current,
            target,
            None,
            SchemaDiffOptions::default(),
            1 << 20,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(!response.applied);
        let failure = response.failure.unwrap();
        assert_eq!(failure.psql_line, Some(5));
        assert!(failure.sql.contains("\"c\""), "{}", failure.sql);
        assert!(failure.error.contains("already exists"));
        assert!(response.executed.is_empty());
        assert!(
            response.verification.is_none(),
            "rolled back: nothing to verify"
        );
    }

    #[tokio::test]
    async fn apply_timeout_and_transport_errors_are_outcome_unknown() {
        let (runner, _commands) = FakeRunner::scripted(vec![Fake::Hang]);
        let error = apply_snapshot(
            &runner,
            None,
            "CREATE TABLE public.t (a int);",
            "CREATE TABLE public.t (a int, b text);",
            None,
            SchemaDiffOptions::default(),
            1 << 20,
            Duration::from_millis(20),
        )
        .await
        .unwrap_err();
        assert_eq!(code_of(&error), ERR_OPERATION_OUTCOME_UNKNOWN);
        assert!(error.to_string().contains("diff again"));

        let (runner, _commands) =
            FakeRunner::scripted(vec![Fake::Error(ERR_OPERATION_OUTCOME_UNKNOWN)]);
        let error = apply_snapshot(
            &runner,
            None,
            "CREATE TABLE public.t (a int);",
            "CREATE TABLE public.t (a int, b text);",
            None,
            SchemaDiffOptions::default(),
            1 << 20,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert_eq!(code_of(&error), ERR_OPERATION_OUTCOME_UNKNOWN);

        // 脚本没有打出结果标记（如被杀）：同样按未知处理
        let (runner, _commands) = FakeRunner::scripted(vec![Fake::Outcome(137, "", "Killed")]);
        let error = apply_snapshot(
            &runner,
            None,
            "CREATE TABLE public.t (a int);",
            "CREATE TABLE public.t (a int, b text);",
            None,
            SchemaDiffOptions::default(),
            1 << 20,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert_eq!(code_of(&error), ERR_OPERATION_OUTCOME_UNKNOWN);
    }

    /// 变更已提交后核对导出失败：不能把已生效的执行报成错误，applied=true 且
    /// verification 为空（调用方按提示重新导出核对）。
    #[tokio::test]
    async fn apply_committed_but_verification_export_failed_is_not_an_error() {
        let target = "CREATE TABLE public.t (a int, b text);";
        let (runner, _commands) = FakeRunner::scripted(vec![
            Fake::Outcome(
                0,
                "RCODER_APPLY_TX_RC=0\nRCODER_APPLY_CC_OK=0\nRCODER_APPLY_CC_RC=0\n",
                "",
            ),
            Fake::Outcome(3, "", "pg_dump: error: connection to server lost"),
        ]);
        let response = apply_snapshot(
            &runner,
            Some("appdb"),
            "CREATE TABLE public.t (a int);",
            target,
            None,
            SchemaDiffOptions::default(),
            1 << 20,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(response.applied);
        assert_eq!(response.executed.len(), 1);
        assert!(response.verification.is_none());
    }

    #[tokio::test]
    async fn apply_with_nothing_to_execute_only_verifies() {
        let same = "CREATE TABLE public.t (a int);";
        // 核对导出未指定库名：pg_dump 之后还会问一次 current_database()
        let (runner, _commands) = FakeRunner::scripted(vec![
            Fake::Outcome(0, same, ""),
            Fake::Outcome(0, "appdb\n", ""),
        ]);
        let response = apply_snapshot(
            &runner,
            None,
            same,
            same,
            None,
            SchemaDiffOptions::default(),
            1 << 20,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(response.applied);
        assert!(response.executed.is_empty());
        assert!(response.verification.unwrap().converged);
    }

    #[test]
    fn psql_error_text_collects_detail_and_hint_lines() {
        let stderr = "CREATE TABLE\npsql:/tmp/x:3: ERROR:  relation \"nope\" does not exist\nLINE 1: ALTER TABLE public.nope\nHINT:  check the name\ncontext stuff\n";
        let text = psql_error_text(stderr);
        assert!(text.starts_with("psql:/tmp/x:3: ERROR:  relation \"nope\" does not exist"));
        assert!(text.contains("LINE 1: ALTER TABLE public.nope"));
        assert!(text.contains("HINT:  check the name"));
        assert!(!text.contains("context stuff"));
        assert_eq!(
            psql_error_text("psql: error: connection refused"),
            "psql: error: connection refused"
        );
    }

    #[tokio::test]
    async fn apply_with_concurrent_indexes_runs_them_outside_the_transaction() {
        let current = "CREATE TABLE public.t (a int);";
        let target = "CREATE TABLE public.t (a int); CREATE INDEX t_a_idx ON public.t (a);";
        let (runner, commands) = FakeRunner::scripted(vec![
            Fake::Outcome(
                0,
                "RCODER_APPLY_TX_RC=0\nRCODER_APPLY_CC_OK=1\nRCODER_APPLY_CC_RC=0\n",
                "",
            ),
            Fake::Outcome(0, target, ""),
            Fake::Outcome(0, "appdb\n", ""),
        ]);
        let response = apply_snapshot(
            &runner,
            None,
            current,
            target,
            None,
            SchemaDiffOptions {
                index_concurrently: true,
            },
            1 << 20,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(response.applied);
        assert!(response.executed.is_empty());
        assert_eq!(response.concurrent_executed.len(), 1);
        assert!(
            response.concurrent_executed[0]
                .sql
                .contains("CREATE INDEX CONCURRENTLY")
        );
        let script = commands.lock().unwrap()[0].clone();
        assert!(script.contains("-c 'CREATE INDEX CONCURRENTLY \"t_a_idx\""));
        assert!(response.verification.unwrap().converged);
    }
}
