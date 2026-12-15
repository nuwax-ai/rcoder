//! 部署链库表结构对齐：prod 容器内下载 dev 快照 → 导出 prod 当前快照 → diff → 执行 → 核对。
//!
//! 触发：`StartAppRequest.dev_schema_sql_url`。缺省 `strict=false`：任何失败只进
//! `StartAppResult.schema_sync` 报告，不影响部署结果（与 `sql_report` 同契约）；
//! `strict=true` 时按 [`SchemaSyncReport::failed`] 让部署失败（错误码按阶段映射）。
//! 执行点在 `deploy_control::execute_deploy_input`：部署段完成之后、包内 database SQL 之前。
//!
//! 下载由 **prod 容器内 `curl`** 完成（运行时镜像预装 curl），rcoder 服务端不访问该 URL：
//! 与制品包下载同一信任边界，不新增服务端 SSRF 面。URL 不带 sha256，由 diff 引擎的
//! 完整快照校验兜底（无效快照在导出 prod 之前即失败）。

use std::time::{Duration, Instant};

use shared_types::pg_schema::sync::{SchemaSyncReport, SchemaSyncStage};
use shared_types::pg_utils::pg_wait_ready_cmd;
use shared_types::{
    ERR_DATABASE_COMMAND_FAILED, ERR_INTERNAL_SERVER_ERROR, ERR_PG_SCHEMA_APPLY_FAILED,
    ERR_PG_SCHEMA_DOWNLOAD_FAILED, ERR_PG_SCHEMA_SNAPSHOT_INVALID, PgCommandMode,
    PgCommandRunner as _, WakeFailure,
};
use tracing::{info, warn};

use crate::config::SchemaSyncConfig;
use crate::error::{AppOperationError, AppResult};
use crate::models::{SchemaSyncOptions, StartAppRequest};
use crate::runtime::db::RuntimeExecRunner;
use crate::service::{AppOperationGuard, AppService, OwnedOperation};
use pg_schema_diff::sync::MAX_ERROR_BRIEF_CHARS;

/// 下载脚本自定义退出码：97 = mktemp/wc 等本地步骤失败；98 = 下载后校验超过大小上限。
const EXIT_DOWNLOAD_LOCAL: i64 = 97;
const EXIT_DOWNLOAD_OVERSIZED: i64 = 98;
/// curl `CURLE_FILESIZE_EXCEEDED`：Content-Length 已知且超过 `--max-filesize` 时中途终止。
const CURL_EXIT_FILESIZE_EXCEEDED: i64 = 63;

/// 容器内下载命令：curl 落临时文件 → 校验大小 → 输出内容；退出时清理临时文件。
/// URL 已过 [`crate::lifecycle::start::validate_dev_schema_sql_url`]（仅 http/https、
/// 无空白/控制字符），这里再单引号转义交给 `sh -c`。`--proto`/`--proto-redir` 把初始
/// 请求与重定向都限制在 http/https；`--max-filesize` 让已知长度的超大文件中途终止，
/// 未知长度（chunked）再由下载后的 `wc -c` 校验兜底。
pub(super) fn download_command(url: &str, max_bytes: usize, timeout_secs: u64) -> String {
    format!(
        "f=$(mktemp /tmp/rcoder-dev-schema.XXXXXX) || exit {local}; \
         trap 'rm -f \"$f\"' EXIT; \
         curl -fsSL --proto '=http,https' --proto-redir '=http,https' --max-time {timeout} --max-filesize {max} -o \"$f\" -- {url} || exit $?; \
         size=$(wc -c <\"$f\") || exit {local}; \
         if [ \"$size\" -gt {max} ]; then echo \"dev schema snapshot is $size bytes, exceeding the limit of {max} bytes\" >&2; exit {oversized}; fi; \
         cat -- \"$f\"",
        local = EXIT_DOWNLOAD_LOCAL,
        oversized = EXIT_DOWNLOAD_OVERSIZED,
        timeout = timeout_secs,
        url = shared_types::shell::single_quote(url),
        max = max_bytes,
    )
}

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
    AppOperationError::Diagnostic(WakeFailure::new(
        code,
        "schema_sync",
        format!("schema sync failed at {stage}: {detail}"),
    ))
}

impl AppService {
    /// 部署链里的库表结构对齐步骤。返回 `None` = 未请求。失败是否阻断由
    /// `schema_sync.strict` 决定；无论哪种，报告都写入 `schema_sync_result` checkpoint。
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
        let runner = RuntimeExecRunner {
            service: self,
            app_id,
        };
        let started = Instant::now();
        let report = run_schema_sync(
            self, app_id, &runner, url, &options, &config, operation, guard,
        )
        .await;
        let mut report = report;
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
        operation
            .checkpoint(
                "schema_sync_result",
                serde_json::to_value(&report).map_err(|error| {
                    AppOperationError::Backend(format!("Encode schema sync report: {error}"))
                })?,
            )
            .await?;
        if options.strict && report.failed() {
            return Err(strict_failure(&report));
        }
        Ok(Some(report))
    }
}

/// 主流程：下载 → PG 就绪 → 预备（导出 + 计划）→ checkpoint → 授权 → 执行 → 报告。
#[allow(clippy::too_many_arguments)]
async fn run_schema_sync(
    service: &AppService,
    app_id: &str,
    runner: &RuntimeExecRunner<'_>,
    url: &str,
    options: &SchemaSyncOptions,
    config: &SchemaSyncConfig,
    operation: &mut OwnedOperation,
    guard: &AppOperationGuard,
) -> SchemaSyncReport {
    // 1) 容器内下载 dev 快照（只读）
    let target_sql = match runner
        .run(
            &download_command(url, config.max_snapshot_bytes, config.download_timeout_secs),
            PgCommandMode::ReadOnly,
        )
        .await
    {
        Ok(outcome) if outcome.exit_code == 0 && !outcome.stdout.trim().is_empty() => {
            outcome.stdout
        }
        Ok(outcome) if outcome.exit_code == EXIT_DOWNLOAD_OVERSIZED => {
            return download_failure(ERR_PG_SCHEMA_SNAPSHOT_INVALID, brief(&outcome.stderr));
        }
        Ok(outcome) if outcome.exit_code == CURL_EXIT_FILESIZE_EXCEEDED => {
            return download_failure(
                ERR_PG_SCHEMA_SNAPSHOT_INVALID,
                format!(
                    "dev schema snapshot exceeds the limit of {} bytes (curl stopped early): {}",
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
                    "curl exited with {}: {}",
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
        .run(&pg_wait_ready_cmd(60), PgCommandMode::ReadOnly)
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

    // 4) 授权变更（结果未知时不得提前释放租约），再执行 + 核对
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
    let timeout = remaining_or_configured(service, app_id, operation, config).await;
    match pg_schema_diff::sync::execute_sync(
        runner,
        options.database.as_deref(),
        prepared,
        config.max_snapshot_bytes,
        timeout,
    )
    .await
    {
        Ok(report) => report,
        Err((stage, error)) => {
            let mut report = planned.clone();
            report.stage = Some(stage);
            report.error_code = Some(error.code().to_owned());
            report.error = Some(error.to_string());
            report
        }
    }
}

/// 执行超时 = min(配置上限, 操作剩余预算)；读不到预算就用配置值。
async fn remaining_or_configured(
    service: &AppService,
    app_id: &str,
    operation: &OwnedOperation,
    config: &SchemaSyncConfig,
) -> Duration {
    let configured = Duration::from_secs(config.apply_timeout_secs);
    let context = operation.execution_context();
    let remaining_ms = match service
        .metadata
        .store
        .operation_deadline(app_id, &context.operation_id)
        .await
    {
        Ok(Some(deadline_ms)) => deadline_ms.saturating_sub(chrono::Utc::now().timestamp_millis()),
        _ => i64::MAX,
    };
    if remaining_ms <= 0 {
        return Duration::from_secs(1);
    }
    configured.min(Duration::from_millis(
        remaining_ms.min(u64::MAX as i64) as u64
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_command_quotes_the_url_and_bounds_size_and_time() {
        let command = download_command("https://files.example/a'b (v2).sql", 4096, 30);
        assert!(command.contains("--max-time 30"), "{command}");
        assert!(command.contains("-gt 4096"), "{command}");
        assert!(
            command.contains("-- 'https://files.example/a'\\''b (v2).sql'"),
            "{command}"
        );
        assert!(
            command.starts_with("f=$(mktemp /tmp/rcoder-dev-schema.XXXXXX) || exit 97"),
            "{command}"
        );
        assert!(command.contains("trap 'rm -f \"$f\"' EXIT"), "{command}");
        assert!(command.contains("--proto '=http,https'"), "{command}");
        assert!(
            command.contains("--proto-redir '=http,https'")
                && command.contains("--max-filesize 4096"),
            "{command}"
        );
        assert!(command.trim_end().ends_with("cat -- \"$f\""), "{command}");
    }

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
}
