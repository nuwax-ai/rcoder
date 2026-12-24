//! 库表结构对齐 pipeline（runner 驱动）：导出 → diff → 执行 → 核对。
//!
//! rcoder-engine 的 HTTP 接口（`/api/v1/userapp/db/.../schema/*`）与 app_manager 的
//! 部署链（start/restart 自动对齐）共用。只依赖 `shared_types` 的通道抽象
//!（[`PgCommandRunner`]）与 `pg_schema` 数据契约，不依赖 HTTP/错误信封类型；
//! 错误以 [`SyncError`] 返回，调用方按 [`SyncError::code`] 映射各自的信封。
//!
//! 容器内命令与结果标记协议见 `shared_types::pg_utils::pg_apply_schema_script`。

use std::time::{Duration, Instant};

use shared_types::pg_schema::http::{
    ExecutedStatement, SchemaDiffOptions, SchemaVerification, StatementFailure,
    UserappDbSchemaApplyResponse, UserappDbSchemaDiffResponse, UserappDbSchemaExportResponse,
};
use shared_types::pg_schema::model::SchemaModel;
use shared_types::pg_schema::plan::{ObjectKind, SchemaChange, SchemaPlan};
use shared_types::pg_schema::sync::{
    SchemaSyncOptions, SchemaSyncReport, SchemaSyncSkipped, SchemaSyncStage,
};
use shared_types::pg_utils::parse_pg_apply_markers;
use shared_types::{
    ERR_CONFLICT, ERR_DATABASE_COMMAND_FAILED, ERR_OPERATION_OUTCOME_UNKNOWN,
    ERR_PG_SCHEMA_SNAPSHOT_INVALID, PgCommand, PgCommandError, PgCommandRunner,
};
use tracing::{info, warn};

use crate::{DiffOptions, SnapshotComparison};

/// 错误/stderr 摘要的最大字符数。
pub const MAX_ERROR_BRIEF_CHARS: usize = 2000;

/// pipeline 错误：调用方按 [`SyncError::code`]（shared_types 错误码）映射各自的错误信封。
#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    /// 快照无效：语法/增量语句/超大小/不可解析。
    #[error("{0}")]
    SnapshotInvalid(String),
    /// 容器内命令明确失败（pg_dump 非零退出、psql 失败、空输出）。
    #[error("{0}")]
    CommandFailed(String),
    /// 执行结果未知（超时、通道断连、脚本未报告结果）：不能当失败也不能当成功。
    #[error("{0}")]
    OutcomeUnknown(String),
    /// 计划与调用方预期不一致。
    #[error("{0}")]
    Conflict(String),
    /// 通道层错误（runtime/HTTP 传输），保留原始错误码与诊断。
    #[error(transparent)]
    Transport(#[from] PgCommandError),
}

impl SyncError {
    /// shared_types 错误码。
    pub fn code(&self) -> &str {
        match self {
            Self::SnapshotInvalid(_) => ERR_PG_SCHEMA_SNAPSHOT_INVALID,
            Self::CommandFailed(_) => ERR_DATABASE_COMMAND_FAILED,
            Self::OutcomeUnknown(_) => ERR_OPERATION_OUTCOME_UNKNOWN,
            Self::Conflict(_) => ERR_CONFLICT,
            Self::Transport(error) => error.code,
        }
    }
}

fn invalid(detail: impl Into<String>) -> SyncError {
    SyncError::SnapshotInvalid(detail.into())
}

fn brief(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= MAX_ERROR_BRIEF_CHARS {
        trimmed.to_owned()
    } else {
        trimmed.chars().take(MAX_ERROR_BRIEF_CHARS).collect()
    }
}

/// 快照大小上限（字节）。
pub fn check_size(sql: &str, field: &str, max_bytes: usize) -> Result<(), SyncError> {
    if sql.len() > max_bytes {
        return Err(invalid(format!(
            "{field} is {} bytes, exceeding the limit of {max_bytes} bytes",
            sql.len()
        )));
    }
    Ok(())
}

/// 容器内导出：`pg_dump` 非零退出、空输出、超大小、导出内容不可解析都明确报错。
pub async fn export_snapshot(
    runner: &dyn PgCommandRunner,
    database: Option<&str>,
    max_bytes: usize,
) -> Result<UserappDbSchemaExportResponse, SyncError> {
    let outcome = runner
        .run_pg(&PgCommand::DumpSchema {
            database: database.map(str::to_owned),
        })
        .await?;
    if outcome.exit_code != 0 {
        return Err(SyncError::CommandFailed(format!(
            "pg_dump exited with {}: {}",
            outcome.exit_code,
            brief(&outcome.stderr)
        )));
    }
    let sql = outcome.stdout;
    if sql.trim().is_empty() {
        return Err(SyncError::CommandFailed(
            "pg_dump produced no output".to_owned(),
        ));
    }
    check_size(&sql, "exported snapshot", max_bytes)?;
    let model = crate::parse_snapshot(&sql)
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
async fn current_database(runner: &dyn PgCommandRunner) -> Result<String, SyncError> {
    let outcome = runner.run_pg(&PgCommand::CurrentDatabase).await?;
    if outcome.exit_code != 0 {
        return Err(SyncError::CommandFailed(format!(
            "current_database() exited with {}: {}",
            outcome.exit_code,
            brief(&outcome.stderr)
        )));
    }
    let name = outcome.stdout.trim();
    if name.is_empty() || name.contains(['\n', '\r']) {
        return Err(SyncError::CommandFailed(
            "current_database() returned an unexpected value".to_owned(),
        ));
    }
    Ok(name.to_owned())
}

/// 两份快照的 warnings（二期对象提示 + 解析告警）。
pub fn snapshot_warnings(comparison: &SnapshotComparison) -> Vec<String> {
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
    warnings
}

/// 纯计算：两份快照 → 计划响应。
pub fn diff_snapshots(
    current: &str,
    target: &str,
    options: SchemaDiffOptions,
    max_bytes: usize,
) -> Result<UserappDbSchemaDiffResponse, SyncError> {
    check_size(current, "current snapshot", max_bytes)?;
    check_size(target, "target snapshot", max_bytes)?;
    let comparison = compare(current, target, options)?;
    let warnings = snapshot_warnings(&comparison);
    Ok(UserappDbSchemaDiffResponse::new(
        &comparison.plan,
        comparison.current.ignored.clone(),
        comparison.target.ignored.clone(),
        warnings,
    ))
}

fn compare(
    current: &str,
    target: &str,
    options: SchemaDiffOptions,
) -> Result<SnapshotComparison, SyncError> {
    crate::compare_snapshots(
        current,
        target,
        DiffOptions {
            index_concurrently: options.index_concurrently,
        },
    )
    .map_err(|error| invalid(error.to_string()))
}

/// apply 的完整结果：HTTP 响应 + 核对导出失败的原因（已提交但核对不了时）。
pub struct ApplyOutcome {
    pub response: UserappDbSchemaApplyResponse,
    /// 变更已提交、但执行后的核对导出失败（调用方提示重新导出核对）。
    pub verification_error: Option<SyncError>,
}

/// 对齐执行。先重算计划并校验 `expected_plan_hash`，再执行、再导出核对。
#[allow(clippy::too_many_arguments)]
pub async fn apply_snapshot(
    runner: &dyn PgCommandRunner,
    database: Option<&str>,
    current: &str,
    target: &str,
    expected_plan_hash: Option<&str>,
    options: SchemaDiffOptions,
    max_bytes: usize,
    timeout: Duration,
) -> Result<UserappDbSchemaApplyResponse, SyncError> {
    apply_snapshot_detailed(
        runner,
        database,
        current,
        target,
        expected_plan_hash,
        options,
        max_bytes,
        timeout,
    )
    .await
    .map(|outcome| outcome.response)
}

/// 同 [`apply_snapshot`]，但保留核对导出失败的原因。
#[allow(clippy::too_many_arguments)]
pub async fn apply_snapshot_detailed(
    runner: &dyn PgCommandRunner,
    database: Option<&str>,
    current: &str,
    target: &str,
    expected_plan_hash: Option<&str>,
    options: SchemaDiffOptions,
    max_bytes: usize,
    timeout: Duration,
) -> Result<ApplyOutcome, SyncError> {
    apply_snapshot_detailed_inner(
        runner,
        database,
        current,
        target,
        expected_plan_hash,
        options,
        max_bytes,
        timeout,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn apply_snapshot_detailed_inner(
    runner: &dyn PgCommandRunner,
    database: Option<&str>,
    current: &str,
    target: &str,
    expected_plan_hash: Option<&str>,
    options: SchemaDiffOptions,
    max_bytes: usize,
    timeout: Duration,
    tracking: Option<&shared_types::pg_command::PgCommandTracking>,
) -> Result<ApplyOutcome, SyncError> {
    check_size(current, "current snapshot", max_bytes)?;
    check_size(target, "target snapshot", max_bytes)?;
    let comparison = compare(current, target, options)?;
    let plan = &comparison.plan;
    if let Some(expected) = expected_plan_hash
        && expected != plan.plan_hash
    {
        return Err(SyncError::Conflict(
            "schema plan changed since the reviewed diff; run diff again".to_owned(),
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
        let (verification, verification_error) =
            verify_after_apply(runner, database, &comparison.target, max_bytes).await;
        return Ok(ApplyOutcome {
            response: UserappDbSchemaApplyResponse {
                applied: true,
                plan_hash: plan.plan_hash.clone(),
                executed: Vec::new(),
                failure: None,
                concurrent_executed: Vec::new(),
                concurrent_failure: None,
                verification,
            },
            verification_error,
        });
    }
    let concurrent_sql: Vec<String> = concurrent
        .iter()
        .map(|(_, c)| c.sql.clone().unwrap_or_default())
        .collect();
    let command = PgCommand::apply_schema(database, &plan.transactional_sql, &concurrent_sql)
        .map_err(invalid)?;
    let started = Instant::now();
    let dispatch = async {
        if let Some(tracking) = tracking {
            runner.run_pg_tracked(&command, tracking).await
        } else {
            runner.run_pg(&command).await
        }
    };
    let outcome = match tokio::time::timeout(timeout, dispatch).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => return Err(error.into()),
        Err(_) => {
            warn!(
                "schema apply did not return within {}s; treating outcome as unknown",
                timeout.as_secs()
            );
            return Err(SyncError::OutcomeUnknown(format!(
                "schema apply did not return within {} seconds; psql may still be running in the container. Export the current schema and diff again to reconcile.",
                timeout.as_secs()
            )));
        }
    };
    let Some(markers) = parse_pg_apply_markers(&outcome.stdout) else {
        warn!(
            exit_code = outcome.exit_code,
            "schema apply script ended before reporting a result"
        );
        return Err(SyncError::OutcomeUnknown(format!(
            "schema apply script exited with {} before reporting a result; export the current schema and diff again to reconcile. {}",
            outcome.exit_code,
            brief(&outcome.stderr)
        )));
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
        return Ok(ApplyOutcome {
            response: UserappDbSchemaApplyResponse {
                applied: false,
                plan_hash: plan.plan_hash.clone(),
                executed: Vec::new(),
                failure: Some(failure),
                concurrent_executed: Vec::new(),
                concurrent_failure: None,
                verification: None,
            },
            verification_error: None,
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
    let (verification, verification_error) =
        verify_after_apply(runner, database, &comparison.target, max_bytes).await;
    Ok(ApplyOutcome {
        response: UserappDbSchemaApplyResponse {
            applied: concurrent_failure.is_none(),
            plan_hash: plan.plan_hash.clone(),
            executed: executed(&transactional),
            failure: None,
            concurrent_executed: executed(
                &concurrent[..markers.concurrent_ok.min(concurrent.len())],
            ),
            concurrent_failure,
            verification,
        },
        verification_error,
    })
}

/// 把 psql 的 `psql:<file>:<line>: ERROR: ...` 映射回计划里的语句。
pub fn map_transactional_failure(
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
pub fn psql_error_text(stderr: &str) -> String {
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
/// 不能把已生效的执行结果报成错误——返回 `(None, Some(原因))`，由调用方提示重新导出核对。
async fn verify_after_apply(
    runner: &dyn PgCommandRunner,
    database: Option<&str>,
    target: &SchemaModel,
    max_bytes: usize,
) -> (Option<SchemaVerification>, Option<SyncError>) {
    match verify(runner, database, target, max_bytes).await {
        Ok(verification) => (Some(verification), None),
        Err(error) => {
            warn!(
                error = %error,
                "schema apply committed but the verification export failed; re-export to reconcile"
            );
            (None, Some(error))
        }
    }
}

/// 重新导出当前库并与 target diff。核对失败不伪造成功，返回错误。
pub async fn verify(
    runner: &dyn PgCommandRunner,
    database: Option<&str>,
    target: &SchemaModel,
    max_bytes: usize,
) -> Result<SchemaVerification, SyncError> {
    let exported = export_snapshot(runner, database, max_bytes).await?;
    let model = crate::parse_snapshot(&exported.sql)
        .map_err(|error| invalid(format!("verification snapshot cannot be parsed: {error}")))?;
    let remaining = crate::build_plan(&model, target, DiffOptions::default());
    Ok(SchemaVerification {
        converged: remaining.is_empty(),
        remaining_changes: remaining.changes,
        exported_statement_count: model.statement_count,
    })
}

/// 部署链一体化：导出当前库 → 与 dev 快照 diff → 执行 → 核对。
///
/// 不返回 `Result`：任何失败都落到报告的 `stage` / `error_code` / `error`
///（`applied=false`），由调用方按 `strict` 决定是否让部署失败（见
/// [`SchemaSyncReport::failed`]）。dev 快照在导出 prod 之前先解析：无效快照不碰数据库。
/// 需要在执行前落 checkpoint 的调用方用 [`prepare_sync`] + [`execute_sync`]。
pub async fn sync_database(
    runner: &dyn PgCommandRunner,
    database: Option<&str>,
    target_sql: &str,
    options: &SchemaSyncOptions,
    max_bytes: usize,
    timeout: Duration,
) -> SchemaSyncReport {
    let started = Instant::now();
    let mut report = match prepare_sync(runner, database, target_sql, options, max_bytes).await {
        Err((stage, error)) => failed_report(stage, error),
        Ok(prepared) if !prepared.executable => prepared.report,
        Ok(prepared) => {
            // 执行失败时保留已算出的计划信息（变更数/破坏性数/plan_hash）
            let planned = prepared.report.clone();
            match execute_sync(runner, database, prepared, max_bytes, timeout).await {
                Ok(report) => report,
                Err((stage, error)) => {
                    let mut report = planned;
                    report.stage = Some(stage);
                    report.error_code = Some(error.code().to_owned());
                    report.error = Some(error.to_string());
                    report
                }
            }
        }
    };
    report.target_bytes = target_sql.len();
    report.elapsed_ms = started.elapsed().as_millis() as u64;
    report
}

fn failed_report(stage: SchemaSyncStage, error: SyncError) -> SchemaSyncReport {
    SchemaSyncReport {
        stage: Some(stage),
        error_code: Some(error.code().to_owned()),
        error: Some(error.to_string()),
        ..Default::default()
    }
}

/// [`prepare_sync`] 的产物：已导出的当前快照 + 计划级报告；`executable=false` 表示没有
/// 需要执行的语句（无变更 / 被拒绝 / 只剩 manual 项），报告已完成。
pub struct PreparedSync {
    pub current_sql: String,
    pub target_sql: String,
    pub options: SchemaDiffOptions,
    pub executable: bool,
    pub report: SchemaSyncReport,
}

/// 对齐第一阶段：校验并解析 dev 快照 → 导出 prod 当前快照 → 计算计划。只读，不碰写路径。
pub async fn prepare_sync(
    runner: &dyn PgCommandRunner,
    database: Option<&str>,
    target_sql: &str,
    options: &SchemaSyncOptions,
    max_bytes: usize,
) -> Result<PreparedSync, (SchemaSyncStage, SyncError)> {
    check_size(target_sql, "target snapshot", max_bytes)
        .map_err(|error| (SchemaSyncStage::Parse, error))?;
    crate::parse_snapshot(target_sql).map_err(|error| {
        (
            SchemaSyncStage::Parse,
            invalid(format!("target snapshot cannot be parsed: {error}")),
        )
    })?;
    let diff_options = SchemaDiffOptions {
        index_concurrently: options.index_concurrently,
    };
    let exported = export_snapshot(runner, database, max_bytes)
        .await
        .map_err(|error| (SchemaSyncStage::Export, error))?;
    let current_sql = exported.sql;
    let comparison = compare(&current_sql, target_sql, diff_options)
        .map_err(|error| (SchemaSyncStage::Plan, error))?;
    let plan = &comparison.plan;
    let mut report = SchemaSyncReport {
        target_bytes: target_sql.len(),
        changes_total: plan.changes.len(),
        destructive: plan.summary.destructive,
        manual_items: plan.summary.manual,
        plan_hash: Some(plan.plan_hash.clone()),
        ..Default::default()
    };
    if !options.allow_destructive && plan.summary.destructive > 0 {
        report.skipped = Some(SchemaSyncSkipped::DestructiveRefused);
        return Ok(PreparedSync {
            current_sql,
            target_sql: target_sql.to_owned(),
            options: diff_options,
            executable: false,
            report,
        });
    }
    if !plan.changes.iter().any(|c| c.sql.is_some()) {
        // 只剩 manual 项（或完全一致）：不执行，核对结果按剩余项表达
        if report.manual_items == 0 {
            report.skipped = Some(SchemaSyncSkipped::NoChanges);
        }
        report.converged = Some(report.manual_items == 0);
        report.remaining_changes = plan.changes.clone();
        return Ok(PreparedSync {
            current_sql,
            target_sql: target_sql.to_owned(),
            options: diff_options,
            executable: false,
            report,
        });
    }
    Ok(PreparedSync {
        current_sql,
        target_sql: target_sql.to_owned(),
        options: diff_options,
        executable: true,
        report,
    })
}

/// 对齐第二阶段：执行计划（事务组 + 并发组）并重新导出核对。调用方应在此前完成
/// 变更授权/checkpoint；失败时计划级信息已随 [`PreparedSync`] 交给调用方。
pub async fn execute_sync(
    runner: &dyn PgCommandRunner,
    database: Option<&str>,
    prepared: PreparedSync,
    max_bytes: usize,
    timeout: Duration,
) -> Result<SchemaSyncReport, (SchemaSyncStage, SyncError)> {
    execute_sync_inner(runner, database, prepared, max_bytes, timeout, None).await
}

/// 带持久化 command-id/绝对期限的 apply。容器回执与 rcoder 围栏使用同一个身份。
pub async fn execute_sync_tracked(
    runner: &dyn PgCommandRunner,
    database: Option<&str>,
    prepared: PreparedSync,
    max_bytes: usize,
    timeout: Duration,
    tracking: &shared_types::pg_command::PgCommandTracking,
) -> Result<SchemaSyncReport, (SchemaSyncStage, SyncError)> {
    execute_sync_inner(
        runner,
        database,
        prepared,
        max_bytes,
        timeout,
        Some(tracking),
    )
    .await
}

async fn execute_sync_inner(
    runner: &dyn PgCommandRunner,
    database: Option<&str>,
    prepared: PreparedSync,
    max_bytes: usize,
    timeout: Duration,
    tracking: Option<&shared_types::pg_command::PgCommandTracking>,
) -> Result<SchemaSyncReport, (SchemaSyncStage, SyncError)> {
    let PreparedSync {
        current_sql,
        target_sql,
        options,
        executable: _,
        mut report,
    } = prepared;
    let outcome = apply_snapshot_detailed_inner(
        runner,
        database,
        &current_sql,
        &target_sql,
        None,
        options,
        max_bytes,
        timeout,
        tracking,
    )
    .await
    .map_err(|error| (SchemaSyncStage::Apply, error))?;
    let ApplyOutcome {
        response,
        verification_error,
    } = outcome;
    report.applied = response.applied;
    report.executed = response.executed;
    report.failure = response.failure;
    report.concurrent_executed = response.concurrent_executed;
    report.concurrent_failure = response.concurrent_failure;
    match (response.verification, verification_error) {
        (Some(verification), _) => {
            report.converged = Some(verification.converged);
            report.remaining_changes = verification.remaining_changes;
        }
        (None, Some(error)) => {
            // 变更已提交但核对导出失败：不是执行失败（不设 error_code），提示重新导出核对
            report.stage = Some(SchemaSyncStage::Verify);
            report.error = Some(error.to_string());
        }
        (None, None) => {}
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use super::*;
    use shared_types::pg_schema::plan::{ChangeKind, Risk};
    use shared_types::{CommandOutcome, PgCommandEvidence, PgCommandMode};

    /// 可编排的容器执行替身：按顺序弹出预设结果，并记录收到的命令。
    struct FakeRunner {
        responses: Mutex<VecDeque<Fake>>,
        commands: Arc<Mutex<Vec<String>>>,
    }

    enum Fake {
        Outcome(i64, &'static str, &'static str),
        Error(&'static str),
        Hang,
    }

    impl FakeRunner {
        fn scripted(responses: Vec<Fake>) -> (Self, Arc<Mutex<Vec<String>>>) {
            let commands = Arc::new(Mutex::new(Vec::new()));
            let runner = Self {
                responses: Mutex::new(responses.into()),
                commands: commands.clone(),
            };
            (runner, commands)
        }
    }

    #[async_trait::async_trait]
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

    const DUMP: &str = "-- PostgreSQL database dump\n\\restrict AbC\n-- Dumped from database version 16.10\nSET statement_timeout = 0;\nCREATE TABLE public.t (a integer NOT NULL);\nALTER TABLE ONLY public.t ADD CONSTRAINT t_pkey PRIMARY KEY (a);\n\\unrestrict AbC\n";
    const APPLIED: &str = "RCODER_APPLY_TX_RC=0\nRCODER_APPLY_CC_OK=0\nRCODER_APPLY_CC_RC=0\n";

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
        assert_eq!(error.code(), ERR_DATABASE_COMMAND_FAILED);
        assert!(error.to_string().contains("connection"));
        let (runner, _commands) = FakeRunner::scripted(vec![Fake::Outcome(0, DUMP, "")]);
        let error = export_snapshot(&runner, Some("x"), 16).await.unwrap_err();
        assert_eq!(error.code(), ERR_PG_SCHEMA_SNAPSHOT_INVALID);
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
        assert_eq!(error.code(), ERR_PG_SCHEMA_SNAPSHOT_INVALID);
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
        assert_eq!(error.code(), ERR_CONFLICT);
    }

    #[tokio::test]
    async fn apply_runs_single_transaction_then_verifies_convergence() {
        let target = "CREATE TABLE public.t (a int, b text);";
        let (runner, commands) = FakeRunner::scripted(vec![
            Fake::Outcome(0, APPLIED, ""),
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
        assert_eq!(error.code(), ERR_OPERATION_OUTCOME_UNKNOWN);
        assert!(error.to_string().contains("diff again"));

        // 通道层错误保留原始错误码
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
        assert!(matches!(error, SyncError::Transport(_)));
        assert_eq!(error.code(), ERR_OPERATION_OUTCOME_UNKNOWN);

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
        assert_eq!(error.code(), ERR_OPERATION_OUTCOME_UNKNOWN);
    }

    /// 变更已提交后核对导出失败：不能把已生效的执行报成错误，applied=true 且
    /// verification 为空（调用方按提示重新导出核对）。
    #[tokio::test]
    async fn apply_committed_but_verification_export_failed_is_not_an_error() {
        let target = "CREATE TABLE public.t (a int, b text);";
        let (runner, _commands) = FakeRunner::scripted(vec![
            Fake::Outcome(0, APPLIED, ""),
            Fake::Outcome(3, "", "pg_dump: error: connection to server lost"),
        ]);
        let outcome = apply_snapshot_detailed(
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
        assert!(outcome.response.applied);
        assert_eq!(outcome.response.executed.len(), 1);
        assert!(outcome.response.verification.is_none());
        assert!(outcome.verification_error.is_some());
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

    // ---- sync_database（部署链一体化）----

    #[tokio::test]
    async fn sync_database_exports_then_applies_then_verifies() {
        let current = "CREATE TABLE public.t (a int);";
        let target = "CREATE TABLE public.t (a int, b text);";
        let (runner, commands) = FakeRunner::scripted(vec![
            Fake::Outcome(0, current, ""), // 导出 prod
            Fake::Outcome(0, "appdb\n", ""),
            Fake::Outcome(0, APPLIED, ""), // 执行
            Fake::Outcome(0, target, ""),  // 核对导出
            Fake::Outcome(0, "appdb\n", ""),
        ]);
        let report = sync_database(
            &runner,
            None,
            target,
            &SchemaSyncOptions::default(),
            1 << 20,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(report.skipped, None);
        assert_eq!(report.changes_total, 1);
        assert!(report.applied);
        assert_eq!(report.converged, Some(true));
        assert_eq!(report.executed.len(), 1);
        assert_eq!(report.target_bytes, target.len());
        assert!(!report.failed());
        assert_eq!(report.stage, None);
        assert!(report.plan_hash.as_deref().is_some_and(|h| h.len() == 64));
        let recorded = commands.lock().unwrap();
        assert_eq!(recorded.len(), 5, "export+db, apply, verify export+db");
    }

    #[tokio::test]
    async fn sync_database_reports_no_changes_without_touching_the_write_path() {
        let same = "CREATE TABLE public.t (a int);";
        let (runner, commands) = FakeRunner::scripted(vec![
            Fake::Outcome(0, same, ""),
            Fake::Outcome(0, "appdb\n", ""),
        ]);
        let report = sync_database(
            &runner,
            None,
            same,
            &SchemaSyncOptions::default(),
            1 << 20,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(report.skipped, Some(SchemaSyncSkipped::NoChanges));
        assert!(!report.applied);
        assert_eq!(report.converged, Some(true));
        assert!(!report.failed());
        // 只有只读导出，没有 psql 写
        assert!(
            commands
                .lock()
                .unwrap()
                .iter()
                .all(|c| c.starts_with("pg_dump") || c.starts_with("psql -X -U")),
            "{:?}",
            commands.lock().unwrap()
        );
    }

    #[tokio::test]
    async fn sync_database_refuses_destructive_plan_when_disallowed() {
        let (runner, commands) = FakeRunner::scripted(vec![
            Fake::Outcome(
                0,
                "CREATE TABLE public.t (a int); CREATE TABLE public.old (a int);",
                "",
            ),
            Fake::Outcome(0, "appdb\n", ""),
        ]);
        let report = sync_database(
            &runner,
            None,
            "CREATE TABLE public.t (a int);",
            &SchemaSyncOptions {
                allow_destructive: false,
                ..Default::default()
            },
            1 << 20,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(report.skipped, Some(SchemaSyncSkipped::DestructiveRefused));
        assert_eq!(report.destructive, 1);
        assert!(!report.applied);
        assert!(!report.failed(), "refusal is a decision, not a failure");
        assert_eq!(commands.lock().unwrap().len(), 2, "no write command issued");
    }

    #[tokio::test]
    async fn sync_database_invalid_target_fails_before_export() {
        let (runner, commands) = FakeRunner::scripted(vec![]);
        let report = sync_database(
            &runner,
            None,
            "CREATE TABLE public.t (a int); DROP TABLE public.t;",
            &SchemaSyncOptions::default(),
            1 << 20,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(report.stage, Some(SchemaSyncStage::Parse));
        assert_eq!(
            report.error_code.as_deref(),
            Some(ERR_PG_SCHEMA_SNAPSHOT_INVALID)
        );
        assert!(report.failed());
        assert!(commands.lock().unwrap().is_empty(), "must not touch prod");
    }

    #[tokio::test]
    async fn sync_database_apply_failure_is_attributed_and_marked_failed() {
        let (runner, _commands) = FakeRunner::scripted(vec![
            Fake::Outcome(0, "CREATE TABLE public.t (a int);", ""),
            Fake::Outcome(0, "appdb\n", ""),
            Fake::Outcome(
                3,
                "RCODER_APPLY_TX_RC=3",
                "psql:/tmp/x:4: ERROR:  permission denied\n",
            ),
        ]);
        let report = sync_database(
            &runner,
            None,
            "CREATE TABLE public.t (a int, b text);",
            &SchemaSyncOptions::default(),
            1 << 20,
            Duration::from_secs(5),
        )
        .await;
        assert!(!report.applied);
        assert!(report.failure.is_some());
        assert!(report.failed());
        assert_eq!(
            report.stage, None,
            "apply ran; the failure is in the statement report"
        );
        assert_eq!(report.converged, None);
    }

    #[tokio::test]
    async fn sync_database_committed_but_verification_failed_is_not_failed() {
        let (runner, _commands) = FakeRunner::scripted(vec![
            Fake::Outcome(0, "CREATE TABLE public.t (a int);", ""),
            Fake::Outcome(0, "appdb\n", ""),
            Fake::Outcome(0, APPLIED, ""),
            Fake::Outcome(3, "", "pg_dump: error: connection to server lost"),
        ]);
        let report = sync_database(
            &runner,
            None,
            "CREATE TABLE public.t (a int, b text);",
            &SchemaSyncOptions::default(),
            1 << 20,
            Duration::from_secs(5),
        )
        .await;
        assert!(report.applied);
        assert_eq!(report.stage, Some(SchemaSyncStage::Verify));
        assert!(report.error.is_some());
        assert_eq!(report.error_code, None);
        assert!(!report.failed());
        assert_eq!(report.converged, None);
    }
}
