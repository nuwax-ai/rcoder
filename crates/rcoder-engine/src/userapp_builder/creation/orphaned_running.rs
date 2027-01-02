//! 执行者已消失的 `Running` 操作：凭持有者死亡证明有界收束。
//!
//! 恢复扫描器对未终态操作按 step 级恢复分支分发；一条 `Running` 记录既没有分支
//! 认领、也没有终局证据时，此前会被静默跳过（"Running = 执行者活着并在推进"的
//! 假设）。`executor_id` 是每次执行随机生成的 UUID，无法按身份查活；既有的陈旧
//! Running 收束又刻意只对 `EnsureBuilder` 开放。于是执行者在服务滚动重启中消失后，
//! 记录永远停在 `Running`，连同受理槽位一起把该 app 永久围栏（生产 app 521：
//! `Start/claimed`，2026-12-31 起；app 414：`StartDeployment/explicit_pg_applied`，
//! 2026-12-29 起）。
//!
//! 本路径给出持有者死亡的**证明**，再经存储层 sanctioned 路径收束为 Failed：
//! - 有租约回执：运行时探针 [`container_runtime_api::UserAppDeploymentRuntime::app_operation_receipt_holder_dead`]
//!   （K8s = Lease TTL 60s 内未续期 / 对象缺失 / 被接管）。活着的执行者每 20s 续期，
//!   且完成时先写终态再释放租约——"Running ∧ 租约已失效"只可能是执行者已死。
//! - 无租约回执：按契约"已认领的操作不可在没有回执的情况下可观察"，属异常形态
//!   （claim 与绑定之间执行者死亡）；以最近一次状态变更计龄，超过收束宽限才算证明。
//!
//! 探针出错、租约仍被持有、未超宽限 → 一律保持（fail-safe），下一轮再看。
//! 收束一律 Failed（原入口可重试），绝不伪造 Succeeded，不执行任何运行时动作。
//! 只有 [`orphan_settlement_allowed`] 放行的记录才会走到这里：有自有权威协议的
//! kind（含流量唤醒）仅在确定从未派发时开放。

use super::*;

/// 收束留痕说明：执行者已不存在，重试原入口即可。
const ORPHANED_RUNNING_RELEASE_NOTE: &str =
    "executor disappeared without completing the operation; retry the request";

/// 哪些操作允许凭持有者死亡证明收束。租约过期只证明"执行者不再续期"，不证明
/// "已派发的副作用没有落地"——凡是有自己权威协议、需要先核对已派发写结局的 kind
/// 一律只在**确定从未派发**（[`UserAppOperationRecord::never_dispatched`]：`claimed`
/// 且 checkpoint 为空）时开放，其余留给各自的恢复器。
///
/// 确定从未派发之外，不开放：
/// - **流量唤醒**（`Start { traffic: true }`）：`traffic_wake_target` / `traffic_wake_write`
///   可能已有写在途——现行版本在 `before_write` 落库后才派发启动写，但旧版本在
///   `traffic_wake_target` 即可能有 PVC 写在途且 checkpoint 形状无法区分版本，唤醒恢复
///   协议因此明确不对不确定/外来的写按年龄或策略接管（`expired_wake_scan_tests`）；
///   `traffic_wake_observing` 有自带的超时恢复。
/// - 带部署更新回执的记录：归 deadline 到期路径，结局可能是恢复就绪后成功。
/// - 删除族 / 存储销毁与清理 / 数据库密码重置与准备：已派发的写结果未知时不得终态
///   失败，由中断删除恢复器与数据库写围栏的专用恢复器核对。
/// - 采用（AdoptBuilder / AdoptApplication）与热部署：各有 step 级恢复器。
pub(crate) fn orphan_settlement_allowed(record: &UserAppOperationRecord) -> bool {
    if shared_types::userapp_operation_has_deployment_update_receipt(record) {
        return false;
    }
    let never_dispatched = record.never_dispatched();
    match record.kind {
        // 没有自有权威协议的 kind：持有者死亡证明即足够；流量唤醒只在从未派发时开放。
        UserAppOperationKind::EnsureBuilder
        | UserAppOperationKind::Start
        | UserAppOperationKind::StartDeployment
        | UserAppOperationKind::RestartDeployment
        | UserAppOperationKind::Create
        | UserAppOperationKind::Update
        | UserAppOperationKind::Restart
        | UserAppOperationKind::Stop
        | UserAppOperationKind::SetRecyclePolicy
        | UserAppOperationKind::StopBuilder
        | UserAppOperationKind::RestartBuilder => !record.is_traffic_wake() || never_dispatched,
        // 有自有权威协议的 kind：只有确定从未派发的已认领记录才开放。
        UserAppOperationKind::AdoptBuilder
        | UserAppOperationKind::AdoptApplication
        | UserAppOperationKind::HotDeploy
        | UserAppOperationKind::DeleteCompute
        | UserAppOperationKind::PurgeResources
        | UserAppOperationKind::DeleteApplication
        | UserAppOperationKind::DestroyDevStorage
        | UserAppOperationKind::DestroyProdStorage
        | UserAppOperationKind::ClearDevStorage
        | UserAppOperationKind::ClearProdStorage
        | UserAppOperationKind::ResetDevDatabasePassword
        | UserAppOperationKind::ResetProdDatabasePassword
        | UserAppOperationKind::PrepareProdDatabase => never_dispatched,
    }
}

/// 持有者死亡的证明（进入 checkpoint 的 `fence_released_evidence`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HolderDeath {
    /// 原生租约已过期 / 已释放 / 被接管。
    LeaseExpired,
    /// 已认领却没有任何租约回执，且自最近一次状态变更起已超过收束宽限。
    NoReceiptBeyondGrace,
}

impl HolderDeath {
    fn kind(self) -> &'static str {
        match self {
            Self::LeaseExpired => "lease_expired",
            Self::NoReceiptBeyondGrace => "no_receipt_beyond_grace",
        }
    }
}

/// 观察结论：`Err` 表示探针失败（保持记录，交给扫描器的去重告警）。
type HolderObservation = std::result::Result<Option<HolderDeath>, anyhow::Error>;

/// 执行者已消失的 Running 操作的收束入口。由恢复扫描器在所有 step 级恢复分支
/// 都不认领、且没有终局证据时调用。
pub(crate) async fn reconcile_orphaned_running(
    state: &AppState,
    snapshot: &UserAppOperationRecord,
) -> Result<()> {
    // 窄门：只处理已认领的 Running，且 kind 在白名单内（穷尽 match，新增 kind 必须
    // 在此显式决定）。
    if snapshot.state != UserAppOperationState::Running
        || snapshot.executor_id.is_none()
        || !orphan_settlement_allowed(snapshot)
    {
        return Ok(());
    }
    let Some(_local) = crate::userapp_builder::lifecycle::try_acquire(&snapshot.app_id).await
    else {
        tracing::debug!(
            operation_id = %snapshot.operation_id,
            app_id = %snapshot.app_id,
            "Orphaned running settle skipped: app lifecycle lock is contended this tick"
        );
        return Ok(());
    };
    // 锁下重读：快照必须仍精确成立（并发推进/收束由存储 CAS 最终兜底）。
    let current = state
        .userapp_store
        .get_operation(&snapshot.app_id, &snapshot.operation_id)
        .await?;
    let Some(record) = current.filter(|record| {
        record.state == UserAppOperationState::Running
            && record.kind == snapshot.kind
            && record.revision == snapshot.revision
            && record.executor_id.is_some()
    }) else {
        tracing::debug!(
            operation_id = %snapshot.operation_id,
            app_id = %snapshot.app_id,
            "Orphaned running settle skipped: record advanced or settled concurrently"
        );
        return Ok(());
    };
    let binding = state
        .userapp_store
        .get_operation_lease(&record.app_id, &record.operation_id)
        .await?;
    let Some(death) = holder_death(state, &record, binding.as_ref()).await? else {
        tracing::debug!(
            operation_id = %record.operation_id,
            app_id = %record.app_id,
            kind = ?record.kind,
            step = %record.step,
            has_lease_receipt = binding.is_some(),
            "Running operation kept: its holder may still be active or is within the settle grace"
        );
        return Ok(());
    };
    let evidence = serde_json::json!({
        "kind": death.kind(),
        "executor_id": record.executor_id,
        "step": record.step,
        "checked_at_us": chrono::Utc::now().timestamp_micros(),
    });
    state
        .userapp_store
        .settle_orphaned_running_operation(&record, &evidence, ORPHANED_RUNNING_RELEASE_NOTE)
        .await?;
    // The record is terminal: the native lease has done its job. A failed
    // release stays bound and the terminal lease discovery retries it.
    if let Err(error) = release_settlement_receipt(state, None, binding.as_ref()).await {
        tracing::warn!(
            operation_id = %record.operation_id,
            %error,
            "Settled orphaned running lease cleanup remains pending for terminal lease discovery"
        );
    }
    tracing::warn!(
        operation_id = %record.operation_id,
        app_id = %record.app_id,
        kind = ?record.kind,
        step = %record.step,
        proof = death.kind(),
        "Running operation settled as Failed: its executor is provably gone; retry is admitted"
    );
    Ok(())
}

/// 持有者死亡的证明；`Ok(None)` = 没有证明（仍持有 / 未超宽限 / 探针不可得）。
async fn holder_death(
    state: &AppState,
    record: &UserAppOperationRecord,
    binding: Option<&shared_types::UserAppOperationLeaseBinding>,
) -> HolderObservation {
    if let Some(binding) = binding {
        return match state
            .runtime()
            .app_operation_receipt_holder_dead(&binding.context, &binding.receipt)
            .await
        {
            Ok(true) => Ok(Some(HolderDeath::LeaseExpired)),
            Ok(false) => Ok(None),
            Err(error) => Err(error.into()),
        };
    }
    // 无租约回执：以最近一次状态变更计龄。读不到（该 revision 已被并发推进）
    // 就保持——下一轮按新记录再看。
    let updated_at = state
        .userapp_store
        .get_operation_updated_at(&record.app_id, &record.operation_id, record.revision)
        .await?;
    let Some(updated_at) = updated_at else {
        tracing::debug!(
            operation_id = %record.operation_id,
            app_id = %record.app_id,
            "Orphaned running settle skipped: record advanced before its age could be read"
        );
        return Ok(None);
    };
    let grace = state
        .config
        .fence_settle_grace_secs
        .unwrap_or(DEFAULT_FENCE_SETTLE_GRACE_SECS);
    Ok(aged_beyond(updated_at, grace).then_some(HolderDeath::NoReceiptBeyondGrace))
}
