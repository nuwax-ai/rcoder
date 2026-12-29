//! 部署链库表结构对齐：prod 容器内下载 dev 快照 → 导出 prod 当前快照 → diff → 执行 → 核对。
//!
//! 触发：`StartAppRequest.dev_schema_sql_url`。缺省 `strict=false`：任何失败只进
//! `StartAppResult.schema_sync` 报告，不影响部署结果（与 `sql_report` 同契约）；
//! `strict=true` 时按 [`SchemaSyncReport::failed`] 让部署失败（错误码按阶段映射）。
//! 例外：apply 已发出但结果未知时，先做一次只读的重新导出 + diff：没有剩余差异就由观察
//! 确认写已生效，部署继续；仍有差异才无论 strict 让部署失败，围栏交给
//! [`super::recovery::database_write`] 对账解除。绝不自动重放。
//! 执行点在 `deploy_control::execute_deploy_input`：部署段完成之后、包内 database SQL 之前。
//! apply 的执行预算取配置上限和操作剩余预算的较小者；预算耗尽就不派发。
//!
//! 下载由 **prod 容器内 `curl`** 完成（运行时镜像预装 curl），rcoder 服务端不访问该 URL：
//! 与制品包下载同一信任边界，不新增服务端 SSRF 面。URL 不带 sha256，由 diff 引擎的
//! 完整快照校验兜底（无效快照在导出 prod 之前即失败）。
use std::time::{Duration, Instant};

use shared_types::pg_command::{
    EXIT_DOWNLOAD_LOCAL, EXIT_DOWNLOAD_OVERSIZED, EXIT_DOWNLOAD_STOPPED, PgCommand,
};
use shared_types::pg_schema::sync::{SchemaSyncReport, SchemaSyncStage};
use shared_types::{
    ERR_DATABASE_COMMAND_FAILED, ERR_INTERNAL_SERVER_ERROR, ERR_PG_SCHEMA_APPLY_FAILED,
    ERR_PG_SCHEMA_DOWNLOAD_FAILED, ERR_PG_SCHEMA_SNAPSHOT_INVALID, ERR_RUNTIME_TIMEOUT,
    PgCommandRunner as _,
};
use tracing::{info, warn};

use crate::config::SchemaSyncConfig;
use crate::error::{AppOperationError, AppResult};
use crate::models::{SchemaSyncOptions, StartAppRequest};
use crate::runtime::db::{ContainerHttpPgRunner, now_epoch_ms};
use crate::service::{AppOperationGuard, AppService, OwnedOperation};
use pg_schema_diff::sync::MAX_ERROR_BRIEF_CHARS;

use super::recovery::database_write::{
    SCHEMA_SYNC_APPLYING_STEP, database_write_deadline_ms, sha256_hex, write_settle_grace_ms,
};

fn brief(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= MAX_ERROR_BRIEF_CHARS {
        trimmed.to_owned()
    } else {
        trimmed.chars().take(MAX_ERROR_BRIEF_CHARS).collect()
    }
}

/// 下载失败 → 报告（阶段 Download）。超过大小上限按快照无效归类。
fn download_failure(error_code: &str, error: String) -> SchemaSyncReport {
    SchemaSyncReport {
        stage: Some(SchemaSyncStage::Download),
        error_code: Some(error_code.to_owned()),
        error: Some(error),
        ..Default::default()
    }
}

/// `strict=true` 时的失败错误：按阶段/失败形态映射错误码，带结构化诊断。
pub(super) fn strict_failure(report: &SchemaSyncReport) -> AppOperationError {
    let code = match report.stage {
        Some(SchemaSyncStage::Download) => report
            .error_code
            .clone()
            .unwrap_or_else(|| ERR_PG_SCHEMA_DOWNLOAD_FAILED.to_owned()),
        Some(SchemaSyncStage::Parse) => ERR_PG_SCHEMA_SNAPSHOT_INVALID.to_owned(),
        _ if report.failure.is_some() || report.concurrent_failure.is_some() => {
            ERR_PG_SCHEMA_APPLY_FAILED.to_owned()
        }
        _ => report
            .error_code
            .clone()
            .unwrap_or_else(|| ERR_INTERNAL_SERVER_ERROR.to_owned()),
    };
    let detail = report
        .error
        .clone()
        .or_else(|| {
            report
                .failure
                .as_ref()
                .or(report.concurrent_failure.as_ref())
                .map(|failure| failure.error.clone())
        })
        .unwrap_or_default();
    let stage = match report.stage {
        Some(stage) => format!("{stage:?}"),
        None => "apply".to_owned(),
    };
    AppOperationError::Diagnostic(shared_types::WakeFailure::new(
        code,
        "schema_sync",
        format!("schema sync failed at {stage}: {detail}"),
    ))
}

impl AppService {
    /// 部署链里的库表结构对齐步骤。返回 `None` = 未请求。
    ///
    /// 失败是否阻断由 `schema_sync.strict` 决定。apply 已发出但结果未知时先做只读观察：
    /// 已经一致就继续；仍有差异才无论 strict 返回错误，围栏由恢复对账器解除。
    /// 无论哪种，报告都写入 `schema_sync_result` checkpoint。
    pub(super) async fn sync_schema_during_deploy(
        &self,
        app_id: &str,
        request: &StartAppRequest,
        operation: &mut OwnedOperation,
        guard: &AppOperationGuard,
    ) -> AppResult<Option<SchemaSyncReport>> {
        let Some(url) = request
            .dev_schema_sql_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
        else {
            return Ok(None);
        };
        let options = request.schema_sync.clone().unwrap_or_default();
        let config = self.config.schema_sync.clone();
        let started = Instant::now();
        let mut apply = None;
        // 通道解析失败（唤醒/定位/容器内 PG 未就绪/老镜像无 pg-command）也只进报告，
        // 由 strict 决定是否阻断——与后续下载/执行失败同一契约。
        let mut report =
            match ContainerHttpPgRunner::resolve_running(self, app_id, Duration::from_secs(1800))
                .await
            {
                Ok(runner) => {
                    run_schema_sync(
                        self, app_id, &runner, url, &options, &config, operation, guard, &mut apply,
                    )
                    .await
                }
                Err(error) => channel_failure(&error),
            };
        report.elapsed_ms = started.elapsed().as_millis() as u64;
        info!(
            app_id,
            plan_hash = ?report.plan_hash,
            changes = report.changes_total,
            destructive = report.destructive,
            applied = report.applied,
            converged = ?report.converged,
            stage = ?report.stage,
            error_code = ?report.error_code,
            elapsed_ms = report.elapsed_ms,
            "deploy schema sync finished"
        );
        if report.failed() {
            warn!(
                app_id,
                stage = ?report.stage,
                error_code = ?report.error_code,
                error = ?report.error,
                "deploy schema sync failed (strict={})",
                options.strict
            );
        }
        // 对账只需要这两项；持久化在检查点里，不依赖私有执行输入
        let mut evidence = serde_json::json!({
            "report": &report,
            "reconcile": {
                "dev_schema_sql_url": request.dev_schema_sql_url,
                "schema_sync": request.schema_sync.clone().unwrap_or_default(),
            }
        });
        if let Some(apply) = apply {
            evidence["apply"] = apply;
        }
        operation
            .checkpoint(SCHEMA_SYNC_RESULT_STEP, evidence)
            .await?;
        if schema_write_outcome_unknown(&report) {
            // 写已经发出、结果无从判断：可能仍在生效。这不属于"失败只进报告"的范围，
            // 也不随 strict 变化。返回错误后调用方不会再派发包内 SQL，操作以需要恢复收尾，
            // 围栏留到有人对账（重新导出当前库表再 diff）为止。
            return Err(strict_failure(&report));
        }
        if options.strict && report.failed() {
            // 走到这里的一定是确定性失败（下载、导出、计划阶段，或 psql 明确报错）：
            // 没有未知的写需要保护。保留报告作为证据，以终态失败收尾，不留围栏，
            // 这个应用之后的部署和重启照常受理。
            let error = strict_failure(&report);
            operation.fail_finalized_current(&error).await?;
            guard.mark_completed();
            return Err(error);
        }
        Ok(Some(report))
    }
}

/// `sync_schema_during_deploy` 落报告时用的 step 名。部署重放守卫据此认出"apply 结果未知"。
pub(super) const SCHEMA_SYNC_RESULT_STEP: &str = "schema_sync_result";

/// apply 已经发出但结果未知（超时、通道断连、脚本没报告结果）。
/// 下载、导出、计划阶段的失败都发生在写之前，不在此列。
fn schema_write_outcome_unknown(report: &SchemaSyncReport) -> bool {
    report.stage == Some(SchemaSyncStage::Apply)
        && report.error_code.as_deref() == Some(shared_types::ERR_OPERATION_OUTCOME_UNKNOWN)
}

/// 通道解析失败 → 报告（阶段 Export：命令尚未派发，PG 未就绪或容器不支持）。
/// 诊断里带 cause_code 的按原码，其余按运行时不可用。
fn channel_failure(error: &AppOperationError) -> SchemaSyncReport {
    let (code, detail) = match error {
        AppOperationError::Diagnostic(failure) => {
            (failure.cause_code.to_string(), failure.message.clone())
        }
        other => (
            shared_types::ERR_RUNTIME_UNAVAILABLE.to_owned(),
            other.to_string(),
        ),
    };
    SchemaSyncReport {
        stage: Some(SchemaSyncStage::Export),
        error_code: Some(code),
        error: Some(detail),
        ..Default::default()
    }
}

/// 主流程：下载 → PG 就绪 → 预备（导出 + 计划）→ checkpoint → 授权 → 执行 → 报告。
/// `apply` 在派发前被设成这次写入的身份（派发时间、预算），调用方把它并入结果检查点。
#[allow(clippy::too_many_arguments)]
async fn run_schema_sync(
    service: &AppService,
    app_id: &str,
    runner: &ContainerHttpPgRunner,
    url: &str,
    options: &SchemaSyncOptions,
    config: &SchemaSyncConfig,
    operation: &mut OwnedOperation,
    guard: &AppOperationGuard,
    apply: &mut Option<serde_json::Value>,
) -> SchemaSyncReport {
    // 1) 容器内下载 dev 快照（只读；类型化下载，退出码契约见 PgCommand::DownloadSnapshot）
    let target_sql = match runner
        .run_pg(&PgCommand::DownloadSnapshot {
            url: url.to_owned(),
            max_bytes: config.max_snapshot_bytes,
            timeout_secs: usize::try_from(config.download_timeout_secs).unwrap_or(usize::MAX),
        })
        .await
    {
        Ok(outcome) if outcome.exit_code == 0 && !outcome.stdout.trim().is_empty() => {
            outcome.stdout
        }
        Ok(outcome) if outcome.exit_code == EXIT_DOWNLOAD_OVERSIZED => {
            return download_failure(ERR_PG_SCHEMA_SNAPSHOT_INVALID, brief(&outcome.stderr));
        }
        Ok(outcome) if outcome.exit_code == EXIT_DOWNLOAD_STOPPED => {
            return download_failure(
                ERR_PG_SCHEMA_SNAPSHOT_INVALID,
                format!(
                    "dev schema snapshot exceeds the limit of {} bytes (stopped early): {}",
                    config.max_snapshot_bytes,
                    brief(&outcome.stderr)
                ),
            );
        }
        Ok(outcome) => {
            let reason = if outcome.exit_code == EXIT_DOWNLOAD_LOCAL {
                format!("download helper failed: {}", brief(&outcome.stderr))
            } else {
                format!(
                    "snapshot download exited with {}: {}",
                    outcome.exit_code,
                    brief(&outcome.stderr)
                )
            };
            return download_failure(ERR_PG_SCHEMA_DOWNLOAD_FAILED, reason);
        }
        Err(error) => {
            return download_failure(error.code, error.detail.clone());
        }
    };

    // 2) PG 就绪（部署段完成时容器内 PG 可能仍在启动窗口）
    match runner
        .run_pg(&PgCommand::WaitReady { timeout_secs: 60 })
        .await
    {
        Ok(outcome) if outcome.exit_code == 0 => {}
        Ok(outcome) => {
            return SchemaSyncReport {
                stage: Some(SchemaSyncStage::Export),
                error_code: Some(ERR_DATABASE_COMMAND_FAILED.to_owned()),
                error: Some(format!("postgres not ready: {}", brief(&outcome.stderr))),
                ..Default::default()
            };
        }
        Err(error) => {
            return SchemaSyncReport {
                stage: Some(SchemaSyncStage::Export),
                error_code: Some(error.code.to_owned()),
                error: Some(error.detail.clone()),
                ..Default::default()
            };
        }
    }

    // 3) 预备：解析 dev 快照 → 导出 prod → 计划（只读）
    let prepared = match pg_schema_diff::sync::prepare_sync(
        runner,
        options.database.as_deref(),
        &target_sql,
        options,
        config.max_snapshot_bytes,
    )
    .await
    {
        Ok(prepared) => prepared,
        Err((stage, error)) => {
            return SchemaSyncReport {
                target_bytes: target_sql.len(),
                stage: Some(stage),
                error_code: Some(error.code().to_owned()),
                error: Some(error.to_string()),
                ..Default::default()
            };
        }
    };
    let executable = prepared.executable;
    let planned = prepared.report.clone();
    if let Err(error) = operation
        .checkpoint(
            "schema_sync_plan",
            serde_json::json!({
                "plan_hash": planned.plan_hash,
                "changes_total": planned.changes_total,
                "destructive": planned.destructive,
                "manual_items": planned.manual_items,
                "skipped": planned.skipped,
                "executable": executable,
            }),
        )
        .await
    {
        let mut report = planned.clone();
        report.stage = Some(SchemaSyncStage::Plan);
        report.error_code = Some(ERR_INTERNAL_SERVER_ERROR.to_owned());
        report.error = Some(format!("persist schema sync plan: {error}"));
        return report;
    }
    if !executable {
        return planned.clone();
    }

    // 4) 预算 → 授权变更（结果未知时不得提前释放租约）→ 执行 + 核对。
    // 预算先于授权：已经耗尽就不派发这次写，也就不为它授权。
    let Some(timeout) = apply_budget(
        Duration::from_secs(config.apply_timeout_secs),
        remaining_budget_ms(service, app_id, operation).await,
    ) else {
        let mut report = planned.clone();
        report.stage = Some(SchemaSyncStage::Apply);
        report.error_code = Some(ERR_RUNTIME_TIMEOUT.to_owned());
        report.error =
            Some("schema apply was not dispatched: the operation time budget is exhausted".into());
        return report;
    };
    if let Err(error) = operation.authorize_mutation().await {
        let mut report = planned.clone();
        report.stage = Some(SchemaSyncStage::Apply);
        report.error_code = Some(ERR_INTERNAL_SERVER_ERROR.to_owned());
        report.error = Some(format!("authorize schema sync: {error}"));
        return report;
    }
    if let Err(error) = guard.mark_mutating() {
        let mut report = planned.clone();
        report.stage = Some(SchemaSyncStage::Apply);
        report.error_code = Some(ERR_INTERNAL_SERVER_ERROR.to_owned());
        report.error = Some(format!("mark schema sync mutation: {error}"));
        return report;
    }
    // 派发前先把这次写入的身份落盘：计划指纹、目标快照摘要、command-id、容器实例和
    // 绝对期限。进程在写发出之后、结果记下之前被杀，记录就停在 schema_sync_applying。
    let intent_at_ms = now_epoch_ms();
    let deadline_ms = intent_at_ms.saturating_add(
        i64::try_from(timeout.as_secs())
            .unwrap_or(i64::MAX)
            .saturating_mul(1000),
    );
    let command_id = uuid::Uuid::new_v4().to_string();
    let tracking = match runner.prepare_tracking(command_id, deadline_ms).await {
        Ok(tracking) => tracking,
        Err(error) => {
            let mut report = planned.clone();
            report.stage = Some(SchemaSyncStage::Apply);
            report.error_code = Some(error.code().to_owned());
            report.error = Some(format!("schema apply was not dispatched: {}", error));
            return report;
        }
    };
    let identity = serde_json::json!({
        "reconcile": {
            "dev_schema_sql_url": url,
            "schema_sync": options,
        },
        "apply": {
            "plan_hash": planned.plan_hash,
            "target_sha256": sha256_hex(target_sql.as_bytes()),
            "intent_at_ms": intent_at_ms,
            "timeout_secs": timeout.as_secs(),
            "command_id": tracking.command_id,
            "deadline_unix_ms": tracking.deadline_unix_ms,
            "instance_id": tracking.instance_id,
            "target_base": runner.base(),
        }
    });
    if let Err(error) = operation
        .checkpoint(SCHEMA_SYNC_APPLYING_STEP, identity.clone())
        .await
    {
        // 身份没落下来就不派发：没有写出去，这是确定性失败。
        let mut report = planned.clone();
        report.stage = Some(SchemaSyncStage::Apply);
        report.error_code = Some(ERR_INTERNAL_SERVER_ERROR.to_owned());
        report.error = Some(format!("persist schema apply intent: {error}"));
        return report;
    }
    // checkpoint 本身可能耗时。真正的命令预算从持久化的绝对期限倒算，不能把
    // checkpoint 的耗时额外送给容器里的 worker。
    let effective_timeout =
        Duration::from_millis(deadline_ms.saturating_sub(now_epoch_ms()).max(0) as u64);
    if effective_timeout < MIN_APPLY_BUDGET {
        let mut report = planned.clone();
        report.stage = Some(SchemaSyncStage::Apply);
        report.error_code = Some(ERR_RUNTIME_TIMEOUT.to_owned());
        report.error = Some(
            "schema apply was not dispatched: the operation time budget was exhausted \
             while persisting the apply intent"
                .into(),
        );
        return report;
    }
    *apply = Some(identity["apply"].clone());
    let bounded = runner.with_command_timeout(effective_timeout);
    match pg_schema_diff::sync::execute_sync_tracked(
        &bounded,
        options.database.as_deref(),
        prepared,
        config.max_snapshot_bytes,
        effective_timeout,
        &tracking,
    )
    .await
    {
        Ok(report) => report,
        Err((stage, error)) => {
            let mut report = planned.clone();
            report.stage = Some(stage);
            report.error_code = Some(error.code().to_owned());
            report.error = Some(error.to_string());
            if stage == SchemaSyncStage::Apply
                && report.error_code.as_deref() == Some(shared_types::ERR_OPERATION_OUTCOME_UNKNOWN)
            {
                // 写已发出但结果未知。只有在原命令的期限加宽限已经过去时才做只读观察：
                // worker 还在跑的时候，重新导出看到的一致不代表它已经结束。期限还远
                // 就不让这次部署干等，保留结果未知，交给对账器之后处理。绝不自动重放。
                let deadline_ms = database_write_deadline_ms(
                    SCHEMA_SYNC_RESULT_STEP,
                    &serde_json::json!({"apply": identity["apply"].clone()}),
                )
                .unwrap_or(0);
                let remaining_ms = deadline_ms
                    .saturating_add(write_settle_grace_ms())
                    .saturating_sub(now_epoch_ms())
                    .max(0);
                if remaining_ms <= EAGER_OBSERVATION_WAIT_CAP_MS {
                    tokio::time::sleep(Duration::from_millis(remaining_ms as u64)).await;
                    match observe_remaining_changes(
                        runner,
                        options.database.as_deref(),
                        &target_sql,
                        options,
                        config.max_snapshot_bytes,
                    )
                    .await
                    {
                        Some(prepared) if prepared.report.changes_total == 0 => {
                            report.stage = Some(SchemaSyncStage::Verify);
                            report.error_code = None;
                            report.error = Some(format!(
                                "{error}; after the original command's budget ended, a \
                                 read-only re-export found no remaining changes, so the apply \
                                 outcome is verified as applied"
                            ));
                            report.applied = true;
                            report.converged = Some(true);
                            report.failure = None;
                            report.concurrent_failure = None;
                        }
                        Some(prepared) => {
                            let remaining = prepared.report.changes_total;
                            report.converged = Some(false);
                            report.error = Some(format!(
                                "{error}; a read-only re-export found {remaining} remaining \
                                 changes; the apply was not replayed"
                            ));
                        }
                        None => {}
                    }
                } else {
                    report.converged = Some(false);
                    report.error = Some(format!(
                        "{error}; the original apply may still be running until its budget \
                         ends, so it was not observed here. The fence is reconciled after that; \
                         nothing was replayed"
                    ));
                }
            }
            report
        }
    }
}

/// 同一次部署里为"期限加宽限"最多等多久。更久就不让部署干等，保留围栏交给对账器。
const EAGER_OBSERVATION_WAIT_CAP_MS: i64 = 30_000;

/// apply 结果未知后的只读观察：重新导出当前库表并 diff。观察本身失败时返回 `None`，
/// 保留原来的"结果未知"错误，不把观察失败当成写失败或写成功。
async fn observe_remaining_changes(
    runner: &ContainerHttpPgRunner,
    database: Option<&str>,
    target_sql: &str,
    options: &SchemaSyncOptions,
    max_snapshot_bytes: usize,
) -> Option<pg_schema_diff::sync::PreparedSync> {
    match tokio::time::timeout(
        Duration::from_secs(120),
        pg_schema_diff::sync::prepare_sync(
            runner,
            database,
            target_sql,
            options,
            max_snapshot_bytes,
        ),
    )
    .await
    {
        Ok(Ok(prepared)) => Some(prepared),
        Ok(Err((stage, error))) => {
            warn!(
                ?stage,
                error = %error,
                "schema apply outcome observation failed; keeping the original unknown outcome"
            );
            None
        }
        Err(_) => {
            warn!(
                "schema apply outcome observation timed out; keeping the original unknown outcome"
            );
            None
        }
    }
}

/// 操作绑定的持久 deadline 还剩多少毫秒；没有绑定记录（或读不到）时为 `None`。
async fn remaining_budget_ms(
    service: &AppService,
    app_id: &str,
    operation: &OwnedOperation,
) -> Option<i64> {
    let context = operation.execution_context();
    match service
        .metadata
        .store
        .operation_deadline(app_id, &context.operation_id)
        .await
    {
        Ok(Some(deadline_ms)) => {
            Some(deadline_ms.saturating_sub(chrono::Utc::now().timestamp_millis()))
        }
        _ => None,
    }
}

/// apply 的预算低于这个值就不再派发：一次写命令连往返都不够，派出去只会以"结果未知"收场。
const MIN_APPLY_BUDGET: Duration = Duration::from_secs(1);

/// 执行超时 = min(配置上限, 操作剩余预算)；`None` = 预算已耗尽，不派发。
/// 读不到预算（没有绑定 deadline 或存储读失败）时用配置上限。
fn apply_budget(configured: Duration, remaining: Option<i64>) -> Option<Duration> {
    let Some(remaining_ms) = remaining else {
        return Some(configured);
    };
    let remaining = Duration::from_millis(remaining_ms.max(0) as u64);
    if remaining < MIN_APPLY_BUDGET {
        return None;
    }
    Some(configured.min(remaining))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_failure_maps_stage_to_error_code() {
        let mut report =
            download_failure(ERR_PG_SCHEMA_DOWNLOAD_FAILED, "curl exited with 7".into());
        let AppOperationError::Diagnostic(failure) = strict_failure(&report) else {
            panic!("expected diagnostic");
        };
        assert_eq!(failure.cause_code.as_ref(), ERR_PG_SCHEMA_DOWNLOAD_FAILED);
        assert_eq!(failure.stage.as_ref(), "schema_sync");
        assert!(
            failure.message.contains("curl exited with 7"),
            "{}",
            failure.message
        );

        report.stage = Some(SchemaSyncStage::Parse);
        report.error_code = Some(ERR_PG_SCHEMA_SNAPSHOT_INVALID.to_owned());
        let AppOperationError::Diagnostic(failure) = strict_failure(&report) else {
            panic!("expected diagnostic");
        };
        assert_eq!(failure.cause_code.as_ref(), ERR_PG_SCHEMA_SNAPSHOT_INVALID);

        let mut applied = SchemaSyncReport {
            stage: None,
            error_code: None,
            ..Default::default()
        };
        applied.failure = Some(shared_types::StatementFailure {
            index: 0,
            sql: "ALTER TABLE t ADD COLUMN c int".into(),
            object_kind: shared_types::ObjectKind::Column,
            qualified_name: "\"public\".\"t\".c".into(),
            error: "ERROR:  permission denied".into(),
            psql_line: Some(3),
        });
        let AppOperationError::Diagnostic(failure) = strict_failure(&applied) else {
            panic!("expected diagnostic");
        };
        assert_eq!(failure.cause_code.as_ref(), ERR_PG_SCHEMA_APPLY_FAILED);
        assert!(
            failure.message.contains("permission denied"),
            "{}",
            failure.message
        );
    }

    const CONFIGURED: Duration = Duration::from_secs(60);

    #[test]
    fn apply_budget_honours_the_remaining_operation_deadline() {
        assert_eq!(
            apply_budget(CONFIGURED, Some(2_000)),
            Some(Duration::from_secs(2))
        );
    }

    #[test]
    fn apply_budget_never_exceeds_the_configured_limit() {
        assert_eq!(apply_budget(CONFIGURED, Some(90_000)), Some(CONFIGURED));
        assert_eq!(apply_budget(CONFIGURED, Some(i64::MAX)), Some(CONFIGURED));
    }

    #[test]
    fn apply_budget_uses_the_configured_limit_without_a_deadline() {
        assert_eq!(apply_budget(CONFIGURED, None), Some(CONFIGURED));
    }

    #[test]
    fn apply_budget_stops_dispatching_once_the_deadline_passes() {
        assert_eq!(apply_budget(CONFIGURED, Some(0)), None);
        assert_eq!(apply_budget(CONFIGURED, Some(-5)), None);
    }

    #[test]
    fn apply_budget_treats_a_sub_second_remainder_as_exhausted() {
        assert_eq!(apply_budget(CONFIGURED, Some(999)), None);
        assert_eq!(
            apply_budget(CONFIGURED, Some(1_000)),
            Some(Duration::from_secs(1))
        );
    }
}
