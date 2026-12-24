//! 对账并解除"数据库写入结果未知或尚未记下结果"的部署围栏。
//!
//! 记录有四个 step，分成两个阶段：
//! - 派发前写入身份：`schema_sync_applying`（计划指纹、目标快照摘要、派发时间、预算）、
//!   `database_sql_applying`（文件清单、当前文件、派发时间、单条预算）。进程在写发出之后、
//!   结果记下之前被杀，记录就停在这里。
//! - 结果未知：`schema_sync_result`、`database_sql_blocked`，错误码是
//!   `ERR_OPERATION_OUTCOME_UNKNOWN`。
//!
//! 释放之前必须同时满足两件事，自动对账和人工确认都一样：
//! 1. 原执行者的租约已经消失（没有别的 rcoder 还在跑这次部署）；
//! 2. 原始写入的期限加宽限已经过去（容器里的 worker 在期限终止命令）。
//!
//! 只看第 1 条不够：rcoder 请求超时之后，容器里的 worker 仍可能继续执行原 SQL。
//! 唯一不需要期限证据的情况，是运行时权威地报告应用已经没有物理工作负载——
//! 原命令只可能在那个容器里执行，容器不在，它就不可能还在跑。
//!
//! 库表对齐由 rcoder 自己只读观察（重新下载 dev 快照、导出当前库表、diff）；
//! 观察只是尽力补充证据，做不了也不挡放行。包内 SQL 的效果无法自动观察，
//! 必须由调用方明确确认。两条路都不重放写入。
//! 收束沿用 `settle_fenced_operation`：只释放操作位，不授予新的写权限；
//! 原错误、checkpoint 和对账证据都保留。

#[cfg(test)]
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use sha2::Digest as _;
use shared_types::PgCommandRunner as _;
use shared_types::{
    ERR_OPERATION_OUTCOME_UNKNOWN, ERR_PG_SCHEMA_DOWNLOAD_FAILED, UserAppOperationKind as Kind,
    UserAppOperationRecord, UserAppOperationScope, UserAppOperationState as State,
};

use crate::error::AppOperationError;
use crate::models::{AppResult, SchemaSyncOptions};
use crate::runtime::db::{ContainerHttpPgRunner, RuntimePresence, now_epoch_ms};
use crate::service::AppService;
use crate::utils::map_runtime_error;

use super::super::deploy_schema_sync::SCHEMA_SYNC_RESULT_STEP;

/// 包内 SQL 因"结果未知"或"运行时不支持"让部署失败时写的 step。
pub(crate) const PACKAGE_SQL_BLOCKED_STEP: &str = "database_sql_blocked";
/// 库表 apply 派发前写的 step：写入身份和期限在这里。
pub(crate) const SCHEMA_SYNC_APPLYING_STEP: &str = "schema_sync_applying";
/// 包内 SQL 派发前写的 step：哪一个文件、派发时间、单条命令预算。
pub(crate) const DATABASE_SQL_APPLYING_STEP: &str = "database_sql_applying";

/// 原始写入的期限过去之后，再留这段宽限才认为它已经结束：容器里的 worker 在期限终止
/// psql（进程树停止最多再等 1 秒），服务端在客户端断开后的下一个中断点中止语句。
const DEFAULT_WRITE_SETTLE_GRACE_MS: i64 = 30_000;

/// 宽限毫秒数。默认 30 秒；环境变量 `RCODER_WRITE_SETTLE_GRACE_MS` 只给测试缩短用。
pub(crate) fn write_settle_grace_ms() -> i64 {
    std::env::var("RCODER_WRITE_SETTLE_GRACE_MS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_WRITE_SETTLE_GRACE_MS)
}

/// 一条数据库写入记录所处的阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DatabaseWriteStage {
    /// 写已派发，结果还没记下来：进程可能在这一步被杀。
    Applying,
    /// 写已发出，结果未知。
    OutcomeUnknown,
}

/// 检查点是不是本对账器负责的数据库写入记录，处于哪个阶段。
pub(crate) fn database_write_stage(step: &str, checkpoint: &Value) -> Option<DatabaseWriteStage> {
    let unknown = |code: Option<&str>| {
        (code == Some(ERR_OPERATION_OUTCOME_UNKNOWN)).then_some(DatabaseWriteStage::OutcomeUnknown)
    };
    match step {
        SCHEMA_SYNC_APPLYING_STEP | DATABASE_SQL_APPLYING_STEP => {
            Some(DatabaseWriteStage::Applying)
        }
        SCHEMA_SYNC_RESULT_STEP => unknown(
            checkpoint
                .pointer("/report/error_code")
                .and_then(Value::as_str),
        ),
        PACKAGE_SQL_BLOCKED_STEP => unknown(
            checkpoint
                .pointer("/database_sql_blocked/code")
                .and_then(Value::as_str),
        ),
        _ => None,
    }
}

/// 原始写入的期限上界（epoch 毫秒）：意图记录时间 + 容器端 worker 的命令预算上界。
/// 调用方在 checkpoint 之后从同一个绝对期限倒算真实预算，checkpoint 的耗时不会
/// 额外送给 worker。worker 在预算到期时终止命令，所以期限加宽限过去之后它一定
/// 不再执行。没有派发证据或数值溢出的记录返回 `None`。
pub(crate) fn database_write_deadline_ms(step: &str, checkpoint: &Value) -> Option<i64> {
    let field = |value: Option<&Value>, key: &str| value?.get(key)?.as_i64();
    let (write, budget_key) = match step {
        SCHEMA_SYNC_APPLYING_STEP | SCHEMA_SYNC_RESULT_STEP => {
            (checkpoint.get("apply"), "timeout_secs")
        }
        DATABASE_SQL_APPLYING_STEP => (
            checkpoint.get("database_sql_applying"),
            "per_command_timeout_secs",
        ),
        PACKAGE_SQL_BLOCKED_STEP => (
            checkpoint.get("database_sql_blocked"),
            "per_command_timeout_secs",
        ),
        _ => return None,
    };
    let intent_at_ms = field(write, "intent_at_ms")?;
    if let Some(deadline) = write?.get("deadline_unix_ms").and_then(Value::as_i64) {
        return Some(deadline);
    }
    let budget_ms = field(write, budget_key)?.checked_mul(1000)?;
    intent_at_ms.checked_add(budget_ms)
}

/// 从派发前/结果未知检查点读取写命令身份。旧记录没有这些字段时返回 None。
pub(crate) fn database_write_tracking(
    step: &str,
    checkpoint: &Value,
) -> Option<shared_types::pg_command::PgCommandTracking> {
    let write = match step {
        SCHEMA_SYNC_APPLYING_STEP | SCHEMA_SYNC_RESULT_STEP => checkpoint.get("apply"),
        DATABASE_SQL_APPLYING_STEP => checkpoint.get("database_sql_applying"),
        PACKAGE_SQL_BLOCKED_STEP => checkpoint.get("database_sql_blocked"),
        _ => return None,
    }?;
    Some(shared_types::pg_command::PgCommandTracking {
        command_id: write.get("command_id")?.as_str()?.to_owned(),
        deadline_unix_ms: write.get("deadline_unix_ms")?.as_i64()?,
        instance_id: write.get("instance_id")?.as_str()?.to_owned(),
    })
}

/// 从派发前/结果未知检查点读取原目标入口地址。回执查询直接命中原 Pod，不经过当前入口。
pub(crate) fn database_write_target_base(step: &str, checkpoint: &Value) -> Option<String> {
    let write = match step {
        SCHEMA_SYNC_APPLYING_STEP | SCHEMA_SYNC_RESULT_STEP => checkpoint.get("apply"),
        DATABASE_SQL_APPLYING_STEP => checkpoint.get("database_sql_applying"),
        PACKAGE_SQL_BLOCKED_STEP => checkpoint.get("database_sql_blocked"),
        _ => return None,
    }?;
    write
        .get("target_base")
        .and_then(Value::as_str)
        .filter(|base| !base.is_empty())
        .map(str::to_owned)
}

/// 原始写入的期限（含宽限）是否已经过去；没有期限证据时是 `None`。
pub(crate) fn write_deadline_passed(step: &str, checkpoint: &Value, now_ms: i64) -> Option<bool> {
    database_write_deadline_ms(step, checkpoint).map(|deadline| {
        deadline
            .checked_add(write_settle_grace_ms())
            .is_some_and(|end| now_ms >= end)
    })
}

/// 是不是本对账器负责的部署围栏：部署类操作、还没到终态、停在写入的四个 step 之一。
/// 原执行者仍在运行时（Running 且租约未消失）对账器不会动它，见下面的租约检查。
pub(super) fn is_database_write_fence(operation: &UserAppOperationRecord) -> bool {
    matches!(
        operation.kind,
        Kind::StartDeployment | Kind::RestartDeployment
    ) && matches!(operation.state, State::Running | State::RecoveryRequired)
        && database_write_stage(&operation.step, &operation.checkpoint).is_some()
}

/// 包内 SQL 的效果无法自动观察：没有明确确认就不收束。结果未知、或派发后结果还没记下
/// （进程被杀）都算。
fn require_sql_acceptance(step: &str, accept_unknown_database_write: bool) -> AppResult<()> {
    if matches!(step, PACKAGE_SQL_BLOCKED_STEP | DATABASE_SQL_APPLYING_STEP)
        && !accept_unknown_database_write
    {
        return Err(AppOperationError::InvalidState(
            "A package database SQL write was dispatched but its outcome is unknown. Verify the \
             affected files in the database, then retry the blocking operation with \
             accept_unknown_database_write=true to release the fence. The retry never replays \
             SQL."
                .into(),
        ));
    }
    Ok(())
}

/// 原命令的期限还没过：谁都不能放行，包括运维的显式确认——确认"结果"不等于确认"已结束"。
fn deadline_not_reached(step: &str, checkpoint: &Value) -> AppOperationError {
    let when = database_write_deadline_ms(step, checkpoint)
        .and_then(|deadline| {
            chrono::DateTime::from_timestamp_millis(deadline.checked_add(write_settle_grace_ms())?)
                .map(|time| time.to_rfc3339())
        })
        .unwrap_or_else(|| "an unknown time".to_owned());
    AppOperationError::Conflict(format!(
        "A database write for this application may still be running: its budget ends at \
         {when}. Nothing was released and nothing was replayed; retry after that time."
    ))
}

fn no_deadline_evidence() -> AppOperationError {
    AppOperationError::InvalidState(
        "This record carries no dispatch deadline evidence, so the original write cannot be \
         proven finished. Verify the database, then retry the blocking operation with \
         accept_unknown_database_write=true to release the fence; the retry never replays \
         the write."
            .into(),
    )
}

/// 库表对齐收束时的说明：放行依据的是"原命令的期限已过"，只读观察只决定能不能多
/// 说一句结果。观察不了、快照变了，都不挡放行——下一次部署会按当前库表重新计划。
fn schema_release_note(evidence: &Value) -> String {
    const TAIL: &str = "; no write was replayed";
    let runtime_absent =
        evidence.pointer("/runtime/state").and_then(Value::as_str) == Some("absent");
    if runtime_absent {
        return format!(
            "the application has no running container, so the original command is not running; \
             the apply outcome was not observed{TAIL}; the next deployment plans from the \
             current schema"
        );
    }
    match evidence.get("remaining_changes").and_then(Value::as_u64) {
        Some(0) => format!(
            "schema apply outcome verified by read-only re-export: converged{TAIL}; remaining \
             deployment steps were not run"
        ),
        Some(remaining) => format!(
            "schema apply outcome unknown; read-only re-export found {remaining} remaining \
             changes{TAIL}; the next deployment plans from the current schema"
        ),
        None => {
            let reason = evidence
                .get("observation_error")
                .and_then(Value::as_str)
                .unwrap_or("not observed");
            format!(
                "schema apply outcome not observed ({reason}); the original command's budget \
                 has ended{TAIL}; the next deployment plans from the current schema"
            )
        }
    }
}

enum ReceiptVerification {
    Terminated(Value),
    Running,
    ExitUnconfirmed(Value),
    Unavailable(Value),
}

fn receipt_unavailable() -> AppOperationError {
    AppOperationError::InvalidState(
        "the original database write has no verifiable terminal receipt. A deadline alone \
         cannot prove the container worker exited. Verify the database, then retry with \
         accept_unknown_database_write=true to release the fence; the retry never replays \
         the write."
            .into(),
    )
}

fn exit_unconfirmed() -> AppOperationError {
    AppOperationError::InvalidState(
        "the original database process exited unconfirmed and may still be running. Verify \
         that the process has terminated, then retry with \
         accept_unknown_database_write=true to release the fence; the retry never replays \
         the write."
            .into(),
    )
}

impl AppService {
    /// 对账并解除围栏。返回 `Ok(false)` = 现在还不能收束（记录已变化、原执行者的租约
    /// 仍在等），调用方保留原来的阻塞错误；`Ok(true)` = 已收束为失败并释放操作位。
    /// 返回 `Err` = 对账器给出了明确原因（原命令的期限没到、需要运维确认），调用方应把
    /// 原因原样交给用户。
    ///
    /// 释放操作位必须同时满足：
    /// 1. 原执行者的租约已经消失（没有别的 rcoder 还在跑这次部署）；
    /// 2. 原始写入的期限加宽限已经过去。只看第 1 条不够：rcoder 请求超时或进程被杀之后，
    ///    容器里的 worker 仍会把自己的预算跑完。
    ///
    /// `accept_unknown_database_write` 表示调用方已经人工核对了数据库写入的结果。
    /// 包内 SQL 始终需要它；库表对齐只在记录没有派发证据时才需要。它不跳过上面两条，
    /// 也不会重放写入。
    pub(in crate::lifecycle) async fn reconcile_unknown_database_write(
        &self,
        snapshot: &UserAppOperationRecord,
        accept_unknown_database_write: bool,
    ) -> AppResult<bool> {
        self.reconcile_database_write(snapshot, accept_unknown_database_write, false)
            .await
    }

    /// 供后台扫描和计算排干使用：先核对原命令回执，终态/实例更换才收束；
    /// 仍在运行、退出未确认或回执不可用一律保持围栏（Ok(false)），不要求运维确认，
    /// 也不让通用运行相位结算它。
    pub async fn reconcile_database_write_for_recovery(
        &self,
        snapshot: &UserAppOperationRecord,
    ) -> AppResult<bool> {
        match self.reconcile_database_write(snapshot, false, true).await {
            Ok(settled) => Ok(settled),
            Err(AppOperationError::Conflict(_) | AppOperationError::InvalidState(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// 记录是否停在数据库写入的派发前/结果未知阶段。
    pub fn is_database_write_fence(&self, record: &UserAppOperationRecord) -> bool {
        is_database_write_fence(record)
    }

    async fn reconcile_database_write(
        &self,
        snapshot: &UserAppOperationRecord,
        accept_unknown_database_write: bool,
        recovery: bool,
    ) -> AppResult<bool> {
        let Some(stage) = is_database_write_fence(snapshot)
            .then(|| database_write_stage(&snapshot.step, &snapshot.checkpoint))
            .flatten()
        else {
            return Ok(false);
        };
        if !recovery {
            require_sql_acceptance(&snapshot.step, accept_unknown_database_write)?;
        }

        let lock = self
            .release_locks
            .entry((snapshot.app_id.clone(), UserAppOperationScope::Prod))
            .or_default()
            .clone();
        let Ok(_local) = lock.try_lock_owned() else {
            return Ok(false);
        };

        let store = &self.metadata.store;
        if store
            .get_operation(&snapshot.app_id, &snapshot.operation_id)
            .await?
            .as_ref()
            != Some(snapshot)
        {
            return Ok(false);
        }
        let Some(identity) = store.get_application(&snapshot.app_id).await? else {
            return Ok(false);
        };
        if identity.state != shared_types::UserAppLifecycleState::Active
            || identity.lifecycle_id != snapshot.lifecycle_id
            || identity.active_operations.prod.as_deref() != Some(snapshot.operation_id.as_str())
        {
            return Ok(false);
        }
        let binding = store
            .get_operation_lease(&snapshot.app_id, &snapshot.operation_id)
            .await?;
        let context = match &binding {
            Some(binding) => {
                let context = binding.context.clone();
                if context.app_id != snapshot.app_id
                    || context.lifecycle_id != snapshot.lifecycle_id
                    || context.operation_id != snapshot.operation_id
                    || Some(&context.executor_id) != snapshot.executor_id.as_ref()
                    || context.request_fingerprint != snapshot.request_fingerprint
                    || *binding.receipt.service_type() != shared_types::ServiceType::Userapp
                {
                    return Ok(false);
                }
                if !self
                    .runtime
                    .app_operation_receipt_holder_dead(&context, &binding.receipt)
                    .await
                    .map_err(|error| map_runtime_error("Observe database write executor", error))?
                {
                    return Ok(false);
                }
                Some(context)
            }
            // 写能派发出去之前一定绑过租约。绑定不在，说明没有任何执行者还持有它：
            // 没有租约可核对，也没有租约可释放。
            None => None,
        };

        let step = snapshot.step.as_str();
        let checkpoint = &snapshot.checkpoint;
        // 租约消失只说明 rcoder 这边没人在这跑这次部署；容器里的 worker 按请求里的预算
        // 执行命令，rcoder 请求超时或进程被杀之后它可能还在跑。原始写入的期限过去之前
        // 不放行，运维的显式确认也不例外。
        let deadline = database_write_deadline_ms(step, checkpoint);
        let reconciled_at_ms = now_epoch_ms();
        if write_deadline_passed(step, checkpoint, reconciled_at_ms) == Some(false) {
            return Err(deadline_not_reached(step, checkpoint));
        }

        let tracking = database_write_tracking(step, checkpoint);
        let is_schema = matches!(step, SCHEMA_SYNC_APPLYING_STEP | SCHEMA_SYNC_RESULT_STEP);
        let mut evidence = json!({
            "stage": format!("{stage:?}"),
            "write_deadline_ms": deadline,
            "reconciled_at_ms": reconciled_at_ms,
            "lease_binding": binding.is_some(),
            "replayed": false,
        });
        if let Some(tracking) = &tracking {
            evidence["command_id"] = json!(tracking.command_id);
            evidence["instance_id"] = json!(tracking.instance_id);
        }
        let target_base = database_write_target_base(step, checkpoint);
        let mut runtime_absent = false;
        let mut receipt_verified = false;
        let mut observed_runner = None;

        if let Some(tracking) = &tracking {
            // 优先直接命中原目标入口：滚动期间当前入口可能是新 Pod，不能拿新实例
            // 的回执代表旧写入。原目标不可达时保留未知，不回退到当前入口猜测。
            let verification = if let Some(base) = &target_base {
                match ContainerHttpPgRunner::at_base(
                    self,
                    &snapshot.app_id,
                    base.clone(),
                    Duration::from_secs(15),
                )
                .await
                {
                    Ok(runner) => self.verify_database_write_receipt(&runner, tracking).await,
                    Err(error) => Ok(ReceiptVerification::Unavailable(json!({
                        "state": "original_target_unreachable",
                        "detail": error.to_string(),
                    }))),
                }
            } else {
                match ContainerHttpPgRunner::locate(self, &snapshot.app_id, Duration::from_secs(15))
                    .await
                {
                    Ok(RuntimePresence::Present(runner)) => {
                        self.verify_database_write_receipt(&runner, tracking).await
                    }
                    // 有 command-id 的记录不能用“当前没有 IP”证明原执行已结束。
                    Ok(RuntimePresence::Absent(error)) => Ok(ReceiptVerification::Unavailable(
                        json!({ "state": "absent", "detail": error.to_string() }),
                    )),
                    Err(error) => Ok(ReceiptVerification::Unavailable(json!({
                        "state": "unresolved",
                        "detail": error.to_string(),
                    }))),
                }
            };
            match verification {
                Ok(ReceiptVerification::Terminated(receipt)) => {
                    evidence["receipt"] = receipt;
                    receipt_verified = true;
                }
                Ok(ReceiptVerification::Running) => {
                    return Err(AppOperationError::Conflict(
                        "the original database write is still running in its container; the \
                         fence stays until the container reports a terminal receipt"
                            .into(),
                    ));
                }
                Ok(ReceiptVerification::ExitUnconfirmed(receipt)) => {
                    evidence["receipt"] = receipt;
                    if !accept_unknown_database_write {
                        return Err(exit_unconfirmed());
                    }
                    receipt_verified = true;
                }
                Ok(ReceiptVerification::Unavailable(receipt)) => {
                    evidence["receipt"] = receipt;
                    if !accept_unknown_database_write {
                        return Err(receipt_unavailable());
                    }
                }
                Err(error) => {
                    evidence["receipt"] = json!({
                        "state": "unavailable",
                        "detail": error.to_string(),
                    });
                    if !accept_unknown_database_write {
                        return Err(receipt_unavailable());
                    }
                }
            }
        } else {
            // 旧记录没有 command-id/目标身份：沿用期限与容器缺席规则。
            match ContainerHttpPgRunner::locate(self, &snapshot.app_id, Duration::from_secs(60))
                .await
            {
                Ok(RuntimePresence::Absent(error)) => {
                    runtime_absent = true;
                    evidence["runtime"] = json!({
                        "state": "absent",
                        "detail": error.to_string(),
                    });
                }
                Ok(RuntimePresence::Present(runner)) => observed_runner = Some(runner),
                Err(error) => {
                    evidence["runtime"] = json!({
                        "state": "unresolved",
                        "detail": error.to_string(),
                    });
                    if !accept_unknown_database_write {
                        return Err(receipt_unavailable());
                    }
                }
            }
        }

        let release_note = if is_schema {
            if deadline.is_none()
                && !runtime_absent
                && !receipt_verified
                && !accept_unknown_database_write
            {
                return Err(no_deadline_evidence());
            }
            if !accept_unknown_database_write && let Some(runner) = observed_runner.as_ref() {
                let observation = self.observe_schema_fence_bounded(runner, snapshot).await;
                if let (Some(object), Some(fields)) =
                    (evidence.as_object_mut(), observation.as_object())
                {
                    for (key, value) in fields {
                        object.insert(key.clone(), value.clone());
                    }
                }
            }
            if accept_unknown_database_write {
                evidence["kind"] = json!("schema_sync_operator_acknowledged");
                evidence["accept_unknown_database_write"] = json!(true);
            }
            schema_release_note(&evidence)
        } else {
            // 包内 SQL 没有确认时，上面 require_sql_acceptance 已经拒绝。
            evidence["kind"] = json!("database_sql_acknowledged");
            evidence["accept_unknown_database_write"] = json!(true);
            "the operator acknowledged the unknown package SQL outcome; no SQL was \
             replayed"
                .to_owned()
        };

        // 记录还停在 Running（进程在写发出之后、结果记下之前被杀）：租约已经消失、期限
        // 已经过去，先把它改成需要恢复，保留原 step 和 checkpoint，再收束。
        let fenced;
        let snapshot = if snapshot.state == State::Running {
            fenced = store
                .advance(&shared_types::UserAppOperationProgress {
                    app_id: snapshot.app_id.clone(),
                    lifecycle_id: snapshot.lifecycle_id.clone(),
                    operation_id: snapshot.operation_id.clone(),
                    expected_revision: snapshot.revision,
                    executor_id: snapshot.executor_id.clone().ok_or_else(|| {
                        AppOperationError::InvalidState(
                            "Database write record has no executor to recover".into(),
                        )
                    })?,
                    state: State::RecoveryRequired,
                    step: snapshot.step.clone(),
                    checkpoint: snapshot.checkpoint.clone(),
                    error_code: Some(ERR_OPERATION_OUTCOME_UNKNOWN.into()),
                    error_message: Some(
                        "the executor lease ended while a database write was in flight; \
                         the outcome is unknown"
                            .into(),
                    ),
                })
                .await?;
            &fenced
        } else {
            snapshot
        };

        // 观察期间记录可能已被别的执行者收束；settle 的完整快照 CAS 也会再校验一次。
        if store
            .get_operation(&snapshot.app_id, &snapshot.operation_id)
            .await?
            .as_ref()
            != Some(snapshot)
        {
            return Ok(false);
        }
        store
            .settle_fenced_operation(snapshot, &evidence, &release_note)
            .await?;
        if let Some(context) = context
            && let Some(binding) = &binding
        {
            self.runtime
                .release_app_operation_receipt(&context, &binding.receipt)
                .await
                .map_err(|error| {
                    map_runtime_error("Release reconciled database write lease", error)
                })?;
            store.forget_operation_lease(binding).await?;
        }
        Ok(true)
    }

    /// 原写命令的容器回执核验。Running 是阻塞证据；终态、实例已更换是收敛证据；
    /// 查不到/协议不支持只是“无法证明”，不能自动放行。
    async fn verify_database_write_receipt(
        &self,
        runner: &ContainerHttpPgRunner,
        tracking: &shared_types::pg_command::PgCommandTracking,
    ) -> AppResult<ReceiptVerification> {
        let verified = tokio::time::timeout(Duration::from_secs(15), async {
            let current_instance = runner.current_instance_id().await?;
            if current_instance != tracking.instance_id {
                return Ok(ReceiptVerification::Terminated(json!({
                    "state": "instance_changed",
                    "original_instance_id": tracking.instance_id,
                    "current_instance_id": current_instance,
                })));
            }
            match runner.command_receipt(&tracking.command_id).await? {
                Some(receipt)
                    if receipt.state
                        == shared_types::pg_command::PgCommandReceiptState::ExitUnconfirmed =>
                {
                    Ok(ReceiptVerification::ExitUnconfirmed(json!(receipt)))
                }
                Some(receipt) if receipt.state.is_terminal() => {
                    Ok(ReceiptVerification::Terminated(json!(receipt)))
                }
                Some(_receipt) => Ok(ReceiptVerification::Running),
                None => Ok(ReceiptVerification::Unavailable(json!({
                    "state": "missing",
                    "command_id": tracking.command_id,
                    "instance_id": tracking.instance_id,
                }))),
            }
        })
        .await;
        match verified {
            Ok(verified) => verified,
            Err(_) => Ok(ReceiptVerification::Unavailable(json!({
                "state": "timeout",
                "command_id": tracking.command_id,
            }))),
        }
    }

    /// 只读导出核对共用 60 秒上限；运行环境已由调用方解析并核验过回执。
    async fn observe_schema_fence_bounded(
        &self,
        runner: &ContainerHttpPgRunner,
        snapshot: &UserAppOperationRecord,
    ) -> Value {
        match tokio::time::timeout(
            Duration::from_secs(60),
            self.observe_schema_sync_fence(runner, snapshot),
        )
        .await
        {
            Ok(Ok(observation)) => observation,
            Ok(Err(error)) => json!({"observation_error": error.to_string()}),
            Err(_) => json!({
                "observation_error": "read-only schema observation exceeded 60 seconds"
            }),
        }
    }

    /// 库表对齐的只读对账：重新下载 dev 快照，导出当前库表并 diff。
    /// 不授权变更、不执行计划，只把剩余差异和计划指纹留成证据。
    /// 快照的摘要必须与原计划一致：重新下载到的内容不能替代原计划的身份，
    /// 对不上就不下"已收敛"的结论。
    async fn observe_schema_sync_fence(
        &self,
        runner: &ContainerHttpPgRunner,
        snapshot: &UserAppOperationRecord,
    ) -> AppResult<Value> {
        let reconcile = snapshot
            .checkpoint
            .get("reconcile")
            .cloned()
            .unwrap_or(Value::Null);
        let url = reconcile
            .get("dev_schema_sql_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .ok_or_else(|| {
                AppOperationError::InvalidState(
                    "The schema apply record has no dev snapshot URL to observe against".into(),
                )
            })?;
        let options: SchemaSyncOptions = serde_json::from_value(
            reconcile
                .get("schema_sync")
                .cloned()
                .unwrap_or_else(|| json!({})),
        )
        .map_err(|error| {
            AppOperationError::InvalidState(format!(
                "Fenced schema sync reconciliation options are invalid: {error}"
            ))
        })?;
        let config = self.config.schema_sync.clone();
        let downloaded = runner
            .run_pg(&shared_types::PgCommand::DownloadSnapshot {
                url: url.to_owned(),
                max_bytes: config.max_snapshot_bytes,
                timeout_secs: usize::try_from(config.download_timeout_secs).unwrap_or(usize::MAX),
            })
            .await
            .map_err(|error| {
                AppOperationError::Diagnostic(shared_types::WakeFailure::new(
                    error.code,
                    "schema_sync_reconcile",
                    error.detail,
                ))
            })?;
        if downloaded.exit_code != 0 {
            return Err(AppOperationError::Diagnostic(
                shared_types::WakeFailure::new(
                    ERR_PG_SCHEMA_DOWNLOAD_FAILED,
                    "schema_sync_reconcile",
                    format!(
                        "read-only schema observation could not download the dev snapshot: {}",
                        downloaded.stderr.trim()
                    ),
                ),
            ));
        }
        let target_sha256 = sha256_hex(downloaded.stdout.as_bytes());
        let original = snapshot
            .checkpoint
            .pointer("/apply/target_sha256")
            .and_then(Value::as_str);
        if original.is_some_and(|original| original != target_sha256) {
            return Err(AppOperationError::InvalidState(
                "the dev schema snapshot changed after the original plan was computed, so \
                 the original apply cannot be verified against it"
                    .into(),
            ));
        }
        let prepared = pg_schema_diff::sync::prepare_sync(
            runner,
            options.database.as_deref(),
            &downloaded.stdout,
            &options,
            config.max_snapshot_bytes,
        )
        .await
        .map_err(|(stage, error)| {
            AppOperationError::Diagnostic(shared_types::WakeFailure::new(
                error.code(),
                "schema_sync_reconcile",
                format!("read-only schema observation failed at {stage:?}: {error}"),
            ))
        })?;
        Ok(json!({
            "kind": "schema_sync_reconciled",
            "remaining_changes": prepared.report.changes_total,
            "plan_hash": prepared.report.plan_hash,
            "target_sha256": target_sha256,
            "original_plan_hash": snapshot.checkpoint.pointer("/apply/plan_hash"),
            "dev_schema_sql_url": url,
        }))
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn package_sql_requires_explicit_acceptance() {
        let error = require_sql_acceptance(PACKAGE_SQL_BLOCKED_STEP, false)
            .expect_err("an unknown SQL outcome needs human verification");
        assert!(matches!(error, AppOperationError::InvalidState(_)));
        assert!(
            error
                .to_string()
                .contains("accept_unknown_database_write=true")
        );
        assert!(require_sql_acceptance(PACKAGE_SQL_BLOCKED_STEP, true).is_ok());
    }

    #[test]
    fn schema_sync_never_needs_sql_acceptance() {
        assert!(require_sql_acceptance(SCHEMA_SYNC_RESULT_STEP, false).is_ok());
    }

    #[test]
    fn stages_are_detected_in_the_durable_checkpoint_shapes() {
        let schema = json!({"report": {"error_code": ERR_OPERATION_OUTCOME_UNKNOWN}});
        assert_eq!(
            database_write_stage(SCHEMA_SYNC_RESULT_STEP, &schema),
            Some(DatabaseWriteStage::OutcomeUnknown)
        );
        let sql = json!({"database_sql_blocked": {"code": ERR_OPERATION_OUTCOME_UNKNOWN}});
        assert_eq!(
            database_write_stage(PACKAGE_SQL_BLOCKED_STEP, &sql),
            Some(DatabaseWriteStage::OutcomeUnknown)
        );
        // 派发前写入身份的两个 step：进程在这里被杀也认得
        assert_eq!(
            database_write_stage(SCHEMA_SYNC_APPLYING_STEP, &json!({})),
            Some(DatabaseWriteStage::Applying)
        );
        assert_eq!(
            database_write_stage(DATABASE_SQL_APPLYING_STEP, &json!({})),
            Some(DatabaseWriteStage::Applying)
        );
        // 确定性失败不是数据库写入围栏
        assert_eq!(database_write_stage("deployment_completed", &schema), None);
        let unsupported = json!({
            "database_sql_blocked": {"code": shared_types::ERR_PROTOCOL_UNSUPPORTED}
        });
        assert_eq!(
            database_write_stage(PACKAGE_SQL_BLOCKED_STEP, &unsupported),
            None
        );
        let download_failed = json!({
            "report": {"error_code": ERR_PG_SCHEMA_DOWNLOAD_FAILED}
        });
        assert_eq!(
            database_write_stage(SCHEMA_SYNC_RESULT_STEP, &download_failed),
            None
        );
    }

    #[test]
    fn the_deadline_is_the_dispatch_time_plus_the_command_budget() {
        let schema = json!({"apply": {"intent_at_ms": 1_000, "timeout_secs": 600}});
        assert_eq!(
            database_write_deadline_ms(SCHEMA_SYNC_RESULT_STEP, &schema),
            Some(601_000)
        );
        assert_eq!(
            database_write_deadline_ms(SCHEMA_SYNC_APPLYING_STEP, &schema),
            Some(601_000)
        );
        // 包内 SQL：结果未知的那一条命令自己的派发时间和单条预算
        let applying = json!({
            "database_sql_applying": {
                "intent_at_ms": 1_000,
                "per_command_timeout_secs": 120,
                "file": "database/002.sql"
            }
        });
        assert_eq!(
            database_write_deadline_ms(DATABASE_SQL_APPLYING_STEP, &applying),
            Some(121_000)
        );
        let blocked = json!({
            "database_sql_blocked": {
                "code": ERR_OPERATION_OUTCOME_UNKNOWN,
                "intent_at_ms": 1_000,
                "per_command_timeout_secs": 120
            }
        });
        assert_eq!(
            database_write_deadline_ms(PACKAGE_SQL_BLOCKED_STEP, &blocked),
            Some(121_000)
        );
        // 没有派发证据：期限未知
        let unsupported = json!({
            "database_sql_blocked": {
                "code": shared_types::ERR_PROTOCOL_UNSUPPORTED,
                "database_write_dispatched": false
            }
        });
        assert_eq!(
            database_write_deadline_ms(PACKAGE_SQL_BLOCKED_STEP, &unsupported),
            None
        );
        let unevidenced = json!({"report": {"error_code": ERR_OPERATION_OUTCOME_UNKNOWN}});
        assert_eq!(
            database_write_deadline_ms(SCHEMA_SYNC_RESULT_STEP, &unevidenced),
            None
        );
        // 损坏/极端的证据不能导致整数溢出或提前放行
        let overflowing = json!({"apply": {"intent_at_ms": i64::MAX, "timeout_secs": 1}});
        assert_eq!(
            database_write_deadline_ms(SCHEMA_SYNC_RESULT_STEP, &overflowing),
            None
        );
        assert_eq!(
            write_deadline_passed(SCHEMA_SYNC_RESULT_STEP, &overflowing, i64::MAX),
            None
        );
    }

    #[test]
    fn the_fence_is_not_released_before_the_deadline_plus_grace() {
        let schema = json!({"apply": {"intent_at_ms": 1_000, "timeout_secs": 600}});
        let deadline =
            database_write_deadline_ms(SCHEMA_SYNC_RESULT_STEP, &schema).unwrap_or_default();
        // 期限已到、宽限未过：不放行。rcoder 的租约消失不能证明容器里的命令已经结束
        assert_eq!(
            write_deadline_passed(
                SCHEMA_SYNC_RESULT_STEP,
                &schema,
                deadline + write_settle_grace_ms() - 1
            ),
            Some(false)
        );
        assert_eq!(
            write_deadline_passed(
                SCHEMA_SYNC_RESULT_STEP,
                &schema,
                deadline + write_settle_grace_ms()
            ),
            Some(true)
        );
        // 没有派发证据的旧记录：期限未知，不能自动放行
        assert_eq!(
            write_deadline_passed(SCHEMA_SYNC_RESULT_STEP, &json!({}), i64::MAX),
            None
        );
    }

    #[test]
    fn retry_request_defaults_to_not_accepting_unknown_writes() {
        let request: shared_types::UserAppRetryRequest = serde_json::from_value(json!({
            "lifecycle_id": "life",
            "expected_revision": 1
        }))
        .expect("old retry payloads remain valid");
        assert!(!request.accept_unknown_database_write);
    }
}

#[tokio::test]
async fn package_sql_fence_needs_acceptance_then_settles_without_replaying_sql() {
    use crate::test_support::{MockRuntime, test_service};
    use container_runtime_api::UserAppDeploymentRuntime as _;
    use shared_types::{
        UserAppAdmission, UserAppAdmissionOutcome, UserAppControlCommand, UserAppOperationKind,
        UserAppOperationProgress, UserAppOperationState,
    };
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = &service.metadata.store;
    let payload = serde_json::json!({
        "version": 1,
        "request": crate::models::StartAppRequest::default(),
        "params": null,
        "previous": null,
        "restart": false,
        "restart_image": null
    });
    let input = shared_types::UserAppExecutionInput::new(
        serde_json::to_string(&payload).expect("encode deployment input"),
    );
    let admission = UserAppAdmission {
        app_id: "sqlfence".into(),
        lifecycle_id: None,
        operation_id: "sql-fence-operation".into(),
        request_id: Some("sql-fence-request".into()),
        request_fingerprint: "a".repeat(64),
        kind: UserAppOperationKind::StartDeployment,
        command: Some(UserAppControlCommand::Deploy {
            restart: false,
            input_digest: input.digest(),
            serving_recovery: false,
        }),
        metadata: None,
        runtime_policy_on_success: None,
    };
    let pending = match store
        .admit_with_input(&admission, Some(&input))
        .await
        .expect("admit")
    {
        UserAppAdmissionOutcome::Accepted(operation) => operation,
        UserAppAdmissionOutcome::Existing(_) => panic!("fresh operation expected"),
    };
    let running = store
        .advance(&UserAppOperationProgress {
            app_id: pending.app_id.clone(),
            lifecycle_id: pending.lifecycle_id.clone(),
            operation_id: pending.operation_id.clone(),
            expected_revision: pending.revision,
            executor_id: "original-executor".into(),
            state: UserAppOperationState::Running,
            step: "claimed".into(),
            checkpoint: Value::Null,
            error_code: None,
            error_message: None,
        })
        .await
        .expect("claim");
    let context = shared_types::UserAppExecutionContext {
        app_id: running.app_id.clone(),
        lifecycle_id: running.lifecycle_id.clone(),
        operation_id: running.operation_id.clone(),
        executor_id: running.executor_id.clone().expect("executor"),
        request_fingerprint: running.request_fingerprint.clone(),
    };
    let lease = runtime
        .acquire_app_operation(&running.app_id)
        .await
        .expect("acquire")
        .expect("lease");
    store
        .bind_operation_lease(&context, &lease.receipt().expect("receipt"))
        .await
        .expect("bind lease");
    let checkpoint = json!({
        "database_sql_blocked": {
            "code": ERR_OPERATION_OUTCOME_UNKNOWN,
            "message": "package database SQL outcome is unknown for database/002.sql; \
                        completed before it: database/001.sql; not dispatched: database/003.sql",
            // 派发时间在一小时前：原命令的期限早已过去
            "intent_at_ms": now_epoch_ms() - 3_600_000,
            "per_command_timeout_secs": 120
        }
    });
    let blocked = store
        .advance(&UserAppOperationProgress {
            app_id: running.app_id.clone(),
            lifecycle_id: running.lifecycle_id.clone(),
            operation_id: running.operation_id.clone(),
            expected_revision: running.revision,
            executor_id: context.executor_id.clone(),
            state: UserAppOperationState::Running,
            step: PACKAGE_SQL_BLOCKED_STEP.into(),
            checkpoint: checkpoint.clone(),
            error_code: None,
            error_message: None,
        })
        .await
        .expect("record blocked SQL");
    let fenced = store
        .advance(&UserAppOperationProgress {
            app_id: blocked.app_id.clone(),
            lifecycle_id: blocked.lifecycle_id.clone(),
            operation_id: blocked.operation_id.clone(),
            expected_revision: blocked.revision,
            executor_id: context.executor_id.clone(),
            state: UserAppOperationState::RecoveryRequired,
            step: PACKAGE_SQL_BLOCKED_STEP.into(),
            checkpoint,
            error_code: Some(ERR_OPERATION_OUTCOME_UNKNOWN.into()),
            error_message: Some("package database SQL outcome is unknown".into()),
        })
        .await
        .expect("fence");
    runtime.lease_held.store(false, Ordering::SeqCst);

    let retry = |accept| shared_types::UserAppRetryRequest {
        lifecycle_id: fenced.lifecycle_id.clone(),
        expected_revision: fenced.revision,
        accept_unknown_database_write: accept,
    };
    let error = service
        .retry_control_operation("sqlfence", &fenced.operation_id, retry(false))
        .await
        .expect_err("SQL outcomes require explicit human acceptance");
    assert!(matches!(error, AppOperationError::InvalidState(_)));
    assert!(
        error
            .to_string()
            .contains("accept_unknown_database_write=true")
    );
    assert_eq!(
        store
            .get_operation("sqlfence", &fenced.operation_id)
            .await
            .expect("query")
            .expect("record")
            .state,
        UserAppOperationState::RecoveryRequired
    );

    let view = service
        .retry_control_operation("sqlfence", &fenced.operation_id, retry(true))
        .await
        .expect("explicit acceptance settles the fence without replaying SQL");
    assert_eq!(view.state, UserAppOperationState::Failed);
    let settled = store
        .get_operation("sqlfence", &fenced.operation_id)
        .await
        .expect("query")
        .expect("record");
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["kind"],
        "database_sql_acknowledged"
    );
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["replayed"],
        false
    );
    assert!(
        store
            .get_operation_lease("sqlfence", &fenced.operation_id)
            .await
            .expect("lease query")
            .is_none()
    );
    let identity = store
        .get_application("sqlfence")
        .await
        .expect("identity query")
        .expect("identity");
    assert!(identity.active_operations.prod.is_none());
}

#[cfg(test)]
/// 测试夹具：受理一个带执行输入的部署操作、认领并绑定租约。返回认领后的记录和执行上下文。
async fn craft_running_deploy(
    service: &AppService,
    runtime: &Arc<crate::test_support::MockRuntime>,
    app_id: &str,
    operation_id: &str,
) -> (
    UserAppOperationRecord,
    shared_types::UserAppExecutionContext,
) {
    use container_runtime_api::UserAppDeploymentRuntime as _;
    use shared_types::{
        UserAppAdmission, UserAppAdmissionOutcome, UserAppControlCommand, UserAppOperationKind,
        UserAppOperationProgress, UserAppOperationState,
    };
    let store = &service.metadata.store;
    let input = shared_types::UserAppExecutionInput::new(
        serde_json::to_string(&json!({
            "version": 1,
            "request": crate::models::StartAppRequest::default(),
            "params": null,
            "previous": null,
            "restart": false,
            "restart_image": null
        }))
        .expect("encode deployment input"),
    );
    let admission = UserAppAdmission {
        runtime_policy_on_success: None,
        app_id: app_id.into(),
        lifecycle_id: None,
        operation_id: operation_id.into(),
        request_id: Some(format!("{operation_id}-request")),
        request_fingerprint: "a".repeat(64),
        kind: UserAppOperationKind::StartDeployment,
        command: Some(UserAppControlCommand::Deploy {
            restart: false,
            input_digest: input.digest(),
            serving_recovery: false,
        }),
        metadata: None,
    };
    let pending = match store
        .admit_with_input(&admission, Some(&input))
        .await
        .expect("admit")
    {
        UserAppAdmissionOutcome::Accepted(operation) => operation,
        UserAppAdmissionOutcome::Existing(_) => panic!("fresh operation expected"),
    };
    let running = store
        .advance(&UserAppOperationProgress {
            app_id: pending.app_id.clone(),
            lifecycle_id: pending.lifecycle_id.clone(),
            operation_id: pending.operation_id.clone(),
            expected_revision: pending.revision,
            executor_id: "original-executor".into(),
            state: UserAppOperationState::Running,
            step: "claimed".into(),
            checkpoint: Value::Null,
            error_code: None,
            error_message: None,
        })
        .await
        .expect("claim");
    let context = shared_types::UserAppExecutionContext {
        app_id: running.app_id.clone(),
        lifecycle_id: running.lifecycle_id.clone(),
        operation_id: running.operation_id.clone(),
        executor_id: running.executor_id.clone().expect("executor"),
        request_fingerprint: running.request_fingerprint.clone(),
    };
    let lease = runtime
        .acquire_app_operation(app_id)
        .await
        .expect("acquire")
        .expect("lease");
    store
        .bind_operation_lease(&context, &lease.receipt().expect("receipt"))
        .await
        .expect("bind lease");
    (running, context)
}

#[cfg(test)]
/// 把已认领的部署记录推进到指定状态和检查点。
#[allow(clippy::too_many_arguments)]
async fn park_at(
    store: &dyn shared_types::UserAppLifecycleStore,
    running: &UserAppOperationRecord,
    executor_id: &str,
    state: State,
    step: &str,
    checkpoint: Value,
    error: Option<(&str, &str)>,
) -> UserAppOperationRecord {
    store
        .advance(&shared_types::UserAppOperationProgress {
            app_id: running.app_id.clone(),
            lifecycle_id: running.lifecycle_id.clone(),
            operation_id: running.operation_id.clone(),
            expected_revision: running.revision,
            executor_id: executor_id.into(),
            state,
            step: step.into(),
            checkpoint,
            error_code: error.map(|(code, _)| code.into()),
            error_message: error.map(|(_, message)| message.into()),
        })
        .await
        .expect("advance the record")
}

#[cfg(test)]
fn retry_request(
    record: &UserAppOperationRecord,
    accept_unknown_database_write: bool,
) -> shared_types::UserAppRetryRequest {
    shared_types::UserAppRetryRequest {
        lifecycle_id: record.lifecycle_id.clone(),
        expected_revision: record.revision,
        accept_unknown_database_write,
    }
}

#[cfg(test)]
/// 库表 apply 一小时前派出、预算 600 秒：原命令的期限早已过去。
fn expired_schema_apply() -> Value {
    json!({
        "plan_hash": "a".repeat(64),
        "target_sha256": "b".repeat(64),
        "intent_at_ms": now_epoch_ms() - 3_600_000,
        "timeout_secs": 600
    })
}

#[cfg(test)]
fn schema_fence_checkpoint(apply: Option<Value>) -> Value {
    let mut checkpoint = json!({
        "report": {"error_code": ERR_OPERATION_OUTCOME_UNKNOWN},
        "reconcile": {
            "dev_schema_sql_url": "https://files.example/dev.sql",
            "schema_sync": {}
        }
    });
    if let Some(apply) = apply {
        checkpoint["apply"] = apply;
    }
    checkpoint
}

#[cfg(test)]
async fn record(
    store: &dyn shared_types::UserAppLifecycleStore,
    app_id: &str,
    operation_id: &str,
) -> UserAppOperationRecord {
    store
        .get_operation(app_id, operation_id)
        .await
        .expect("operation query")
        .expect("operation record")
}

#[cfg(test)]
async fn assert_slot_released(store: &dyn shared_types::UserAppLifecycleStore, app_id: &str) {
    let identity = store
        .get_application(app_id)
        .await
        .expect("identity query")
        .expect("identity");
    assert!(
        identity.active_operations.prod.is_none(),
        "the admission slot must be free for the next deployment or restart"
    );
}

/// 原命令的期限还没过去时，连运维的显式确认也不放行：确认"结果"不等于确认"已结束"。
/// 期限过去之后才收束。
#[tokio::test]
async fn a_fence_is_not_released_until_the_original_write_budget_has_ended() {
    use crate::test_support::{MockRuntime, test_service};
    use std::sync::atomic::Ordering;

    crate::test_support::restart_image_env();
    // 豁免仅限测试：edition-2024 env 变异是 unsafe；nextest 每个用例独立进程
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var("RCODER_WRITE_SETTLE_GRACE_MS", "0");
    }
    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = service.metadata.store.clone();
    let (running, context) =
        craft_running_deploy(&service, &runtime, "sqldeadline", "sql-deadline-operation").await;
    // 一条文件、单条预算 1 秒，刚派发：rcoder 的租约马上会消失，但容器里的命令还在跑
    let fenced = park_at(
        store.as_ref(),
        &running,
        &context.executor_id,
        State::RecoveryRequired,
        PACKAGE_SQL_BLOCKED_STEP,
        json!({
            "database_sql_blocked": {
                "code": ERR_OPERATION_OUTCOME_UNKNOWN,
                "message": "package database SQL outcome is unknown for database/002.sql",
                "intent_at_ms": now_epoch_ms(),
                "per_command_timeout_secs": 1,
            }
        }),
        Some((
            ERR_OPERATION_OUTCOME_UNKNOWN,
            "package database SQL outcome is unknown",
        )),
    )
    .await;
    runtime.lease_held.store(false, Ordering::SeqCst);

    let error = service
        .retry_control_operation(
            "sqldeadline",
            &fenced.operation_id,
            retry_request(&fenced, true),
        )
        .await
        .expect_err("the original command may still be running");
    assert!(
        error.to_string().contains("may still be running"),
        "{error}"
    );
    // 什么都没动：记录、租约、操作位都保持原样
    assert_eq!(
        record(store.as_ref(), "sqldeadline", &fenced.operation_id)
            .await
            .revision,
        fenced.revision
    );
    assert!(
        store
            .get_operation_lease("sqldeadline", &fenced.operation_id)
            .await
            .expect("lease query")
            .is_some()
    );

    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let view = service
        .retry_control_operation(
            "sqldeadline",
            &fenced.operation_id,
            retry_request(&fenced, true),
        )
        .await
        .expect("released once the original command's budget has ended");
    assert_eq!(view.state, State::Failed);
    let settled = record(store.as_ref(), "sqldeadline", &fenced.operation_id).await;
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["replayed"],
        false
    );
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["stage"],
        "OutcomeUnknown"
    );
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["lease_binding"],
        true
    );
    assert!(
        store
            .get_operation_lease("sqldeadline", &fenced.operation_id)
            .await
            .expect("lease query")
            .is_none()
    );
    assert_slot_released(store.as_ref(), "sqldeadline").await;
}

/// 进程在库表 apply 发出之后、结果记下之前被杀：记录停在 schema_sync_applying、状态
/// Running。应用已经没有容器，原命令不可能还在跑；期限也早已过去。重试接口自动收束，
/// 不需要运维确认。
#[tokio::test]
async fn a_crash_while_the_apply_is_in_flight_is_recovered_without_an_operator() {
    use crate::test_support::{MockRuntime, test_service};
    use std::sync::atomic::Ordering;

    crate::test_support::restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = service.metadata.store.clone();
    let (running, context) =
        craft_running_deploy(&service, &runtime, "schemacrash", "schema-crash-operation").await;
    let stranded = park_at(
        store.as_ref(),
        &running,
        &context.executor_id,
        State::Running,
        SCHEMA_SYNC_APPLYING_STEP,
        json!({
            "reconcile": {
                "dev_schema_sql_url": "https://files.example/dev.sql",
                "schema_sync": {}
            },
            "apply": expired_schema_apply()
        }),
        None,
    )
    .await;
    assert_eq!(stranded.state, State::Running);
    assert_eq!(
        database_write_stage(&stranded.step, &stranded.checkpoint),
        Some(DatabaseWriteStage::Applying)
    );
    runtime.lease_held.store(false, Ordering::SeqCst);

    let view = service
        .retry_control_operation(
            "schemacrash",
            &stranded.operation_id,
            retry_request(&stranded, false),
        )
        .await
        .expect("a stranded write is recovered without an operator");
    assert_eq!(view.state, State::Failed);
    let settled = record(store.as_ref(), "schemacrash", &stranded.operation_id).await;
    let evidence = &settled.checkpoint["fence_released_evidence"];
    assert_eq!(evidence["stage"], "Applying");
    assert_eq!(evidence["runtime"]["state"], "absent");
    assert_eq!(evidence["replayed"], false);
    assert_eq!(evidence["lease_binding"], true);
    // 收束是诚实的失败：结果未知，不是成功；原始派发证据保留
    assert_eq!(
        settled.error_code.as_deref(),
        Some(ERR_OPERATION_OUTCOME_UNKNOWN)
    );
    assert_eq!(settled.checkpoint["apply"]["timeout_secs"], 600);
    assert!(
        settled
            .error_message
            .as_deref()
            .unwrap_or_default()
            .contains("no running container"),
        "{:?}",
        settled.error_message
    );
    assert_slot_released(store.as_ref(), "schemacrash").await;
}

/// 容器还在、期限已过，但只读观察对不上原计划（快照变了）：不下"已收敛"的结论，
/// 照样放行——原命令必已结束，下一次部署按当前快照重新计划。观察只读，不发任何写。
#[tokio::test]
async fn an_unobservable_schema_fence_is_released_once_the_original_budget_has_ended() {
    use crate::test_support::{MockRuntime, PgCommandFixture, pg_ok, test_service};
    use std::sync::atomic::Ordering;

    crate::test_support::restart_image_env();
    let fixture = PgCommandFixture::start().await;
    // 观察先等 PG 就绪，再下载一次快照：内容和原计划记录的摘要不一致
    fixture.push(pg_ok(0, "", ""));
    fixture.push(pg_ok(0, "CREATE TABLE public.other (a int);", ""));
    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = service.metadata.store.clone();
    let (running, context) = craft_running_deploy(
        &service,
        &runtime,
        "schemaunseen",
        "schema-unseen-operation",
    )
    .await;
    let fenced = park_at(
        store.as_ref(),
        &running,
        &context.executor_id,
        State::RecoveryRequired,
        SCHEMA_SYNC_RESULT_STEP,
        schema_fence_checkpoint(Some(expired_schema_apply())),
        Some((
            ERR_OPERATION_OUTCOME_UNKNOWN,
            "schema apply outcome is unknown",
        )),
    )
    .await;
    runtime.lease_held.store(false, Ordering::SeqCst);

    let view = service
        .retry_control_operation(
            "schemaunseen",
            &fenced.operation_id,
            retry_request(&fenced, false),
        )
        .await
        .expect("an expired fence is released even when the observation cannot confirm it");
    assert_eq!(view.state, State::Failed);
    let settled = record(store.as_ref(), "schemaunseen", &fenced.operation_id).await;
    let evidence = &settled.checkpoint["fence_released_evidence"];
    assert!(
        evidence["observation_error"]
            .as_str()
            .unwrap_or_default()
            .contains("changed"),
        "{evidence}"
    );
    assert!(
        evidence.get("remaining_changes").is_none(),
        "a failed observation must not claim convergence: {evidence}"
    );
    assert!(evidence.get("runtime").is_none(), "{evidence}");
    assert!(
        settled
            .error_message
            .as_deref()
            .unwrap_or_default()
            .contains("not observed"),
        "{:?}",
        settled.error_message
    );
    assert_eq!(fixture.ops(), ["wait_ready", "download_snapshot"]);
    assert_slot_released(store.as_ref(), "schemaunseen").await;
}

/// 没有派发证据的记录（不是这版代码写的）：期限无从得知。但应用已经没有容器，
/// 原命令不可能还在跑，所以自动收束，不要求运维确认。
#[tokio::test]
async fn a_schema_fence_without_dispatch_evidence_is_released_when_no_container_exists() {
    use crate::test_support::{MockRuntime, test_service};
    use std::sync::atomic::Ordering;

    crate::test_support::restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = service.metadata.store.clone();
    let (running, context) =
        craft_running_deploy(&service, &runtime, "schemaevidence", "schema-evidence-op").await;
    let fenced = park_at(
        store.as_ref(),
        &running,
        &context.executor_id,
        State::RecoveryRequired,
        SCHEMA_SYNC_RESULT_STEP,
        schema_fence_checkpoint(None),
        Some((
            ERR_OPERATION_OUTCOME_UNKNOWN,
            "schema apply outcome is unknown",
        )),
    )
    .await;
    runtime.lease_held.store(false, Ordering::SeqCst);

    let view = service
        .retry_control_operation(
            "schemaevidence",
            &fenced.operation_id,
            retry_request(&fenced, false),
        )
        .await
        .expect("an absent container proves the original command is not running");
    assert_eq!(view.state, State::Failed);
    let settled = record(store.as_ref(), "schemaevidence", &fenced.operation_id).await;
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["runtime"]["state"],
        "absent"
    );
    assert!(
        settled.checkpoint["fence_released_evidence"]
            .get("accept_unknown_database_write")
            .is_none()
    );
    assert_slot_released(store.as_ref(), "schemaevidence").await;
}

/// 没有派发证据、容器又还在：无法证明原命令已经结束，只能由运维确认。
#[tokio::test]
async fn a_schema_fence_without_dispatch_evidence_still_needs_acceptance() {
    use crate::test_support::{MockRuntime, PgCommandFixture, pg_ok, test_service};
    use std::sync::atomic::Ordering;

    crate::test_support::restart_image_env();
    let fixture = PgCommandFixture::start().await;
    // 通道解析先等 PG 就绪；下载没有脚本响应，观察失败但只影响证据
    fixture.push(pg_ok(0, "", ""));
    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = service.metadata.store.clone();
    let (running, context) =
        craft_running_deploy(&service, &runtime, "schemaevidence", "schema-evidence-op").await;
    let fenced = park_at(
        store.as_ref(),
        &running,
        &context.executor_id,
        State::RecoveryRequired,
        SCHEMA_SYNC_RESULT_STEP,
        schema_fence_checkpoint(None),
        Some((
            ERR_OPERATION_OUTCOME_UNKNOWN,
            "schema apply outcome is unknown",
        )),
    )
    .await;
    runtime.lease_held.store(false, Ordering::SeqCst);

    let error = service
        .retry_control_operation(
            "schemaevidence",
            &fenced.operation_id,
            retry_request(&fenced, false),
        )
        .await
        .expect_err("no deadline evidence cannot be released automatically");
    assert!(
        error
            .to_string()
            .contains("accept_unknown_database_write=true"),
        "{error}"
    );
    assert_eq!(
        record(store.as_ref(), "schemaevidence", &fenced.operation_id)
            .await
            .revision,
        fenced.revision
    );
    let view = service
        .retry_control_operation(
            "schemaevidence",
            &fenced.operation_id,
            retry_request(&fenced, true),
        )
        .await
        .expect("explicit acceptance releases it");
    assert_eq!(view.state, State::Failed);
    let settled = record(store.as_ref(), "schemaevidence", &fenced.operation_id).await;
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["kind"],
        "schema_sync_operator_acknowledged"
    );
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["write_deadline_ms"],
        Value::Null
    );
    assert!(
        fixture
            .ops()
            .iter()
            .all(|op| matches!(op.as_str(), "wait_ready" | "download_snapshot")),
        "reconciliation is read-only: {:?}",
        fixture.ops()
    );
    assert_slot_released(store.as_ref(), "schemaevidence").await;
}

/// 包内 SQL 的效果无法观察：进程在某个文件执行途中被杀、应用已经没有容器、期限早已过去，
/// 仍然要运维确认。
#[tokio::test]
async fn a_crash_while_package_sql_is_in_flight_still_needs_acceptance() {
    use crate::test_support::{MockRuntime, test_service};
    use std::sync::atomic::Ordering;

    crate::test_support::restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = service.metadata.store.clone();
    let (running, context) =
        craft_running_deploy(&service, &runtime, "sqlcrash", "sql-crash-operation").await;
    let stranded = park_at(
        store.as_ref(),
        &running,
        &context.executor_id,
        State::Running,
        DATABASE_SQL_APPLYING_STEP,
        json!({
            "database_sql_applying": {
                "files": ["database/001.sql", "database/002.sql"],
                "index": 1,
                "file": "database/002.sql",
                "intent_at_ms": now_epoch_ms() - 3_600_000,
                "per_command_timeout_secs": 120
            }
        }),
        None,
    )
    .await;
    runtime.lease_held.store(false, Ordering::SeqCst);

    let error = service
        .retry_control_operation(
            "sqlcrash",
            &stranded.operation_id,
            retry_request(&stranded, false),
        )
        .await
        .expect_err("package SQL always needs acceptance");
    assert!(
        error
            .to_string()
            .contains("accept_unknown_database_write=true"),
        "{error}"
    );
    // 没有确认就什么都不动：记录还停在 Running 的"正在写"
    assert_eq!(
        record(store.as_ref(), "sqlcrash", &stranded.operation_id)
            .await
            .revision,
        stranded.revision
    );
    let view = service
        .retry_control_operation(
            "sqlcrash",
            &stranded.operation_id,
            retry_request(&stranded, true),
        )
        .await
        .expect("explicit acceptance recovers the stranded record");
    assert_eq!(view.state, State::Failed);
    let settled = record(store.as_ref(), "sqlcrash", &stranded.operation_id).await;
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["kind"],
        "database_sql_acknowledged"
    );
    assert_eq!(
        settled.checkpoint["database_sql_applying"]["file"],
        "database/002.sql"
    );
    assert_slot_released(store.as_ref(), "sqlcrash").await;
}

/// 原执行者还活着：租约未消失，运维的显式确认也不放行、不改动任何记录。
#[tokio::test]
async fn a_live_executor_keeps_the_fence_even_with_acceptance() {
    use crate::test_support::{MockRuntime, test_service};

    crate::test_support::restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = service.metadata.store.clone();
    let (running, context) =
        craft_running_deploy(&service, &runtime, "schemalive", "schema-live-operation").await;
    let fenced = park_at(
        store.as_ref(),
        &running,
        &context.executor_id,
        State::RecoveryRequired,
        SCHEMA_SYNC_RESULT_STEP,
        schema_fence_checkpoint(Some(expired_schema_apply())),
        Some((
            ERR_OPERATION_OUTCOME_UNKNOWN,
            "schema apply outcome is unknown",
        )),
    )
    .await;

    assert!(
        service
            .retry_control_operation(
                "schemalive",
                &fenced.operation_id,
                retry_request(&fenced, true),
            )
            .await
            .is_err(),
        "a live executor keeps the fence"
    );
    let current = record(store.as_ref(), "schemalive", &fenced.operation_id).await;
    assert_eq!(current.revision, fenced.revision);
    assert_eq!(current.state, State::RecoveryRequired);
    assert!(current.checkpoint.get("fence_released_evidence").is_none());
    assert!(
        store
            .get_operation_lease("schemalive", &fenced.operation_id)
            .await
            .expect("lease query")
            .is_some()
    );
    let identity = store
        .get_application("schemalive")
        .await
        .expect("identity query")
        .expect("identity");
    assert_eq!(
        identity.active_operations.prod.as_deref(),
        Some(fenced.operation_id.as_str())
    );
}

#[test]
fn the_schema_release_note_tells_what_was_and_was_not_observed() {
    let converged = json!({"remaining_changes": 0});
    assert!(schema_release_note(&converged).contains("converged"));
    let remaining = json!({"remaining_changes": 3});
    let note = schema_release_note(&remaining);
    assert!(note.contains("3 remaining changes") && !note.contains("converged"));
    let unobserved = json!({"observation_error": "the snapshot changed"});
    let note = schema_release_note(&unobserved);
    assert!(note.contains("not observed (the snapshot changed)"));
    let absent = json!({"observation_error": "unused", "runtime": {"state": "absent"}});
    let note = schema_release_note(&absent);
    assert!(note.contains("no running container") && !note.contains("unused"));
    // 运行时暂时查不到不等于容器不在
    let unresolved = json!({"runtime": {"state": "unresolved"}});
    assert!(schema_release_note(&unresolved).contains("not observed"));
    for evidence in [&converged, &remaining, &unobserved, &absent] {
        assert!(schema_release_note(evidence).contains("no write was replayed"));
    }
}

#[cfg(test)]
fn tracked_schema_fence_checkpoint() -> Value {
    let mut checkpoint = schema_fence_checkpoint(Some(expired_schema_apply()));
    checkpoint["apply"]["command_id"] = json!("cmd-receipt");
    checkpoint["apply"]["deadline_unix_ms"] = json!(now_epoch_ms() - 60_000);
    checkpoint["apply"]["instance_id"] = json!("fixture-instance");
    checkpoint
}

/// 期限虽过，但容器回执明确 Running：不能放行，运维确认也不能覆盖真实在跑的原写入。
#[tokio::test]
async fn a_running_container_receipt_keeps_the_schema_fence() {
    use crate::test_support::{MockRuntime, PgCommandFixture, test_service};
    use std::sync::atomic::Ordering;

    crate::test_support::restart_image_env();
    let fixture = PgCommandFixture::start().await;
    fixture.set_receipt_state("cmd-receipt", "running");
    fixture.push(crate::test_support::pg_ok(0, "", "")); // presence: wait_ready
    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = service.metadata.store.clone();
    let (running, context) =
        craft_running_deploy(&service, &runtime, "schemarunning", "schema-running-op").await;
    let fenced = park_at(
        store.as_ref(),
        &running,
        &context.executor_id,
        State::RecoveryRequired,
        SCHEMA_SYNC_RESULT_STEP,
        tracked_schema_fence_checkpoint(),
        Some((
            ERR_OPERATION_OUTCOME_UNKNOWN,
            "schema apply outcome is unknown",
        )),
    )
    .await;
    runtime.lease_held.store(false, Ordering::SeqCst);

    let error = service
        .retry_control_operation(
            "schemarunning",
            &fenced.operation_id,
            retry_request(&fenced, true),
        )
        .await
        .expect_err("a running receipt is stronger than the deadline");
    assert!(error.to_string().contains("still running"), "{error}");
    assert_eq!(
        record(store.as_ref(), "schemarunning", &fenced.operation_id)
            .await
            .revision,
        fenced.revision
    );
    assert!(
        store
            .get_operation_lease("schemarunning", &fenced.operation_id)
            .await
            .expect("lease query")
            .is_some()
    );
}

/// 容器实例已经更换：旧进程不可能继续执行，围栏自动收束。
#[tokio::test]
async fn a_changed_container_instance_releases_the_schema_fence() {
    use crate::test_support::{MockRuntime, PgCommandFixture, test_service};
    use std::sync::atomic::Ordering;

    crate::test_support::restart_image_env();
    let fixture = PgCommandFixture::start().await;
    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = service.metadata.store.clone();
    let (running, context) =
        craft_running_deploy(&service, &runtime, "schemachanged", "schema-changed-op").await;
    let fenced = park_at(
        store.as_ref(),
        &running,
        &context.executor_id,
        State::RecoveryRequired,
        SCHEMA_SYNC_RESULT_STEP,
        tracked_schema_fence_checkpoint(),
        Some((
            ERR_OPERATION_OUTCOME_UNKNOWN,
            "schema apply outcome is unknown",
        )),
    )
    .await;
    runtime.lease_held.store(false, Ordering::SeqCst);
    fixture.set_instance_id("replacement-instance");
    fixture.push(crate::test_support::pg_ok(0, "", "")); // observe: wait_ready
    fixture.push(crate::test_support::pg_ok(
        0,
        "CREATE TABLE public.t (a int, b text);",
        "",
    ));
    fixture.push(crate::test_support::pg_ok(
        0,
        "CREATE TABLE public.t (a int, b text);",
        "",
    ));
    fixture.push(crate::test_support::pg_ok(0, "appdb\n", ""));

    let view = service
        .retry_control_operation(
            "schemachanged",
            &fenced.operation_id,
            retry_request(&fenced, false),
        )
        .await
        .expect("instance change proves the old worker is gone");
    assert_eq!(view.state, State::Failed);
    let settled = record(store.as_ref(), "schemachanged", &fenced.operation_id).await;
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["receipt"]["state"],
        "instance_changed"
    );
    assert_slot_released(store.as_ref(), "schemachanged").await;
}

/// 回执缺失不能仅凭期限自动放行；运维显式确认后按既有出口收束。
#[tokio::test]
async fn a_missing_receipt_requires_operator_acceptance() {
    use crate::test_support::{MockRuntime, PgCommandFixture, test_service};
    use std::sync::atomic::Ordering;

    crate::test_support::restart_image_env();
    let fixture = PgCommandFixture::start().await;
    fixture.push(crate::test_support::pg_ok(0, "", "")); // first presence: wait_ready
    fixture.push(crate::test_support::pg_ok(0, "", "")); // second presence: wait_ready
    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = service.metadata.store.clone();
    let (running, context) =
        craft_running_deploy(&service, &runtime, "schemamissing", "schema-missing-op").await;
    let fenced = park_at(
        store.as_ref(),
        &running,
        &context.executor_id,
        State::RecoveryRequired,
        SCHEMA_SYNC_RESULT_STEP,
        tracked_schema_fence_checkpoint(),
        Some((
            ERR_OPERATION_OUTCOME_UNKNOWN,
            "schema apply outcome is unknown",
        )),
    )
    .await;
    runtime.lease_held.store(false, Ordering::SeqCst);

    let error = service
        .retry_control_operation(
            "schemamissing",
            &fenced.operation_id,
            retry_request(&fenced, false),
        )
        .await
        .expect_err("missing receipt is not proof of termination");
    assert!(
        error
            .to_string()
            .contains("accept_unknown_database_write=true"),
        "{error}"
    );
    assert_eq!(
        record(store.as_ref(), "schemamissing", &fenced.operation_id)
            .await
            .revision,
        fenced.revision
    );
    let view = service
        .retry_control_operation(
            "schemamissing",
            &fenced.operation_id,
            retry_request(&fenced, true),
        )
        .await
        .expect("operator acceptance is the explicit fallback");
    assert_eq!(view.state, State::Failed);
    assert_slot_released(store.as_ref(), "schemamissing").await;
}

/// 进程树退出未确认：不能自动放行；运维确认进程已终止后才收束。
#[tokio::test]
async fn an_exit_unconfirmed_receipt_requires_operator_acceptance() {
    use crate::test_support::{MockRuntime, PgCommandFixture, test_service};
    use std::sync::atomic::Ordering;

    crate::test_support::restart_image_env();
    let fixture = PgCommandFixture::start().await;
    fixture.set_receipt_state("cmd-receipt", "exit_unconfirmed");
    fixture.push(crate::test_support::pg_ok(0, "", "")); // first presence
    fixture.push(crate::test_support::pg_ok(0, "", "")); // second presence
    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = service.metadata.store.clone();
    let (running, context) =
        craft_running_deploy(&service, &runtime, "schemaexitunknown", "schema-exit-op").await;
    let fenced = park_at(
        store.as_ref(),
        &running,
        &context.executor_id,
        State::RecoveryRequired,
        SCHEMA_SYNC_RESULT_STEP,
        tracked_schema_fence_checkpoint(),
        Some((
            ERR_OPERATION_OUTCOME_UNKNOWN,
            "schema apply outcome is unknown",
        )),
    )
    .await;
    runtime.lease_held.store(false, Ordering::SeqCst);

    let error = service
        .retry_control_operation(
            "schemaexitunknown",
            &fenced.operation_id,
            retry_request(&fenced, false),
        )
        .await
        .expect_err("unconfirmed process exit cannot be released automatically");
    assert!(error.to_string().contains("exited unconfirmed"), "{error}");
    assert_eq!(
        record(store.as_ref(), "schemaexitunknown", &fenced.operation_id)
            .await
            .revision,
        fenced.revision
    );
    let view = service
        .retry_control_operation(
            "schemaexitunknown",
            &fenced.operation_id,
            retry_request(&fenced, true),
        )
        .await
        .expect("operator confirmation releases an unconfirmed exit");
    assert_eq!(view.state, State::Failed);
    let settled = record(store.as_ref(), "schemaexitunknown", &fenced.operation_id).await;
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["receipt"]["state"],
        "exit_unconfirmed"
    );
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["replayed"],
        false
    );
    assert_slot_released(store.as_ref(), "schemaexitunknown").await;
}

/// 后台恢复器不要求运维确认：包内 SQL 的回执已终态时可以直接收束。
#[tokio::test]
async fn recovery_reconciler_settles_package_sql_on_terminal_receipt() {
    use crate::test_support::{MockRuntime, PgCommandFixture, test_service};
    use std::sync::atomic::Ordering;

    crate::test_support::restart_image_env();
    let fixture = PgCommandFixture::start().await;
    fixture.set_receipt_state("cmd-receipt", "succeeded");
    fixture.push(crate::test_support::pg_ok(0, "", "")); // locate: wait_ready
    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = service.metadata.store.clone();
    let (running, context) =
        craft_running_deploy(&service, &runtime, "sqlrecovery", "sql-recovery-op").await;
    let mut checkpoint = tracked_schema_fence_checkpoint();
    checkpoint["database_sql_blocked"] = checkpoint["apply"].clone();
    checkpoint["database_sql_blocked"]["code"] = json!(ERR_OPERATION_OUTCOME_UNKNOWN);
    let fenced = park_at(
        store.as_ref(),
        &running,
        &context.executor_id,
        State::RecoveryRequired,
        PACKAGE_SQL_BLOCKED_STEP,
        checkpoint,
        Some((ERR_OPERATION_OUTCOME_UNKNOWN, "package SQL outcome unknown")),
    )
    .await;
    runtime.lease_held.store(false, Ordering::SeqCst);

    assert!(
        service
            .reconcile_database_write_for_recovery(&fenced)
            .await
            .expect("terminal receipt is enough for the background reconciler")
    );
    assert!(
        store
            .get_operation_lease("sqlrecovery", &fenced.operation_id)
            .await
            .expect("lease query")
            .is_none()
    );
    assert_slot_released(store.as_ref(), "sqlrecovery").await;
}

/// 后台恢复器看到 Running 回执时保持围栏，不抛错也不要求确认。
#[tokio::test]
async fn recovery_reconciler_keeps_a_running_receipt() {
    use crate::test_support::{MockRuntime, PgCommandFixture, test_service};
    use std::sync::atomic::Ordering;

    crate::test_support::restart_image_env();
    let fixture = PgCommandFixture::start().await;
    fixture.set_receipt_state("cmd-receipt", "running");
    fixture.push(crate::test_support::pg_ok(0, "", "")); // locate: wait_ready
    let directory = tempfile::tempdir().expect("directory");
    let runtime = Arc::new(MockRuntime::default());
    let service = test_service(directory.path(), runtime.clone()).await;
    let store = service.metadata.store.clone();
    let (running, context) =
        craft_running_deploy(&service, &runtime, "sqlrunning", "sql-running-op").await;
    let fenced = park_at(
        store.as_ref(),
        &running,
        &context.executor_id,
        State::RecoveryRequired,
        SCHEMA_SYNC_RESULT_STEP,
        tracked_schema_fence_checkpoint(),
        Some((
            ERR_OPERATION_OUTCOME_UNKNOWN,
            "schema apply outcome is unknown",
        )),
    )
    .await;
    runtime.lease_held.store(false, Ordering::SeqCst);

    assert!(
        !service
            .reconcile_database_write_for_recovery(&fenced)
            .await
            .expect("a running receipt keeps the fence without an error")
    );
    assert_eq!(
        record(store.as_ref(), "sqlrunning", &fenced.operation_id)
            .await
            .revision,
        fenced.revision
    );
}
