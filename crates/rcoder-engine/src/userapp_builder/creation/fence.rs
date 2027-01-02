use super::*;

/// 围栏证据：物理状态只读观察结论。
pub(crate) enum FenceEvidence {
    /// 状态确定且可观察（附留痕）——该生命周期已有一次完成的变更落地，
    /// 后继操作可安全重走完整 admission + capture + precondition 流程。
    Observed(serde_json::Value),
    /// 创建阶段的收束证据：附带的原生栅栏必须持有到终态 CAS（独立评审 P1）。
    /// 第三个字段是该次收束观察到的原生回执的持久绑定，CAS 之后按同一身份
    /// 释放；释放失败由终态租约扫描器重试。
    ObservedWithFence(
        serde_json::Value,
        Box<dyn container_runtime_api::ComputeHandoffGuard>,
        Option<Box<shared_types::UserAppOperationLeaseBinding>>,
    ),
    /// 观察失败/身份不符/kind 无谓词：保持围栏（保守面不变）。
    Insufficient,
}

/// 创建阶段（claimed…creation_result）EnsureBuilder 的收束证据与围栏。
///
/// 这个阶段可能还有未确认的创建写在途，所以先看原执行的物理权威：只有它已
/// 过期或证实缺席才能继续，活租约/外来/无法判断一律保持。观察到的原生回执
/// 先落库，再把原生栅栏拿到手（原互斥对象还在就续约保留；已缺席则以原执行
/// 身份登记一个），最后才用"同生命周期 builder 还活着"作证据。
async fn creation_stage_evidence(
    state: &AppState,
    record: &UserAppOperationRecord,
    context: &shared_types::UserAppExecutionContext,
) -> FenceEvidence {
    use container_runtime_api::UnboundBuilderCreationAuthority;
    let receipt = match state
        .runtime()
        .observe_unbound_builder_creation_authority(context)
        .await
    {
        Ok(UnboundBuilderCreationAuthority::ExpiredOriginal { receipt, .. }) => Some(receipt),
        Ok(UnboundBuilderCreationAuthority::Absent) => None,
        Ok(
            UnboundBuilderCreationAuthority::ActiveOriginal
            | UnboundBuilderCreationAuthority::Foreign { .. }
            | UnboundBuilderCreationAuthority::Unsupported,
        )
        | Err(_) => return FenceEvidence::Insufficient,
    };
    let binding = match fenced_creation_receipt(state, record, context, receipt.as_ref()).await {
        Ok(binding) => binding,
        Err(error) => {
            tracing::warn!(
                operation_id = %record.operation_id,
                app_id = %record.app_id,
                %error,
                "Fence kept: creation lease receipt could not be retained"
            );
            return FenceEvidence::Insufficient;
        }
    };
    let (fence, fence_kind) = match retain_creation_fence(
        state,
        context,
        binding.as_ref().map(|binding| &binding.receipt),
    )
    .await
    {
        Ok(Some(held)) => held,
        Ok(None) => return FenceEvidence::Insufficient,
        Err(error) => {
            tracing::warn!(
                operation_id = %record.operation_id,
                app_id = %record.app_id,
                %error,
                "Fence kept: creation settlement could not hold the native fence"
            );
            return FenceEvidence::Insufficient;
        }
    };
    match crate::userapp_builder::adoption::capture_bound_target(state, context).await {
        Ok(target) if target.workload.is_some() => FenceEvidence::ObservedWithFence(
            serde_json::json!({
                "kind": "live_builder",
                "workload": target.workload,
                "fence": fence_kind,
                "observed_at_us": chrono::Utc::now().timestamp_micros(),
            }),
            fence,
            binding.map(Box::new),
        ),
        _ => FenceEvidence::Insufficient,
    }
}

/// 发布族共用证据：活代 generation + 运行相位。generation == 本操作 =
/// 本次 rollout 已落地（app 154 事故形态：patch 后零 pod 窗口捕获失败，
/// rollout 事后照常完成）；generation 属后来操作 = 被取代（与 builder 族
/// "被另一次操作 ensure"同义）。维持 env 代次 token 口径，勿改
/// `.metadata.generation`（restart 单写会 bump generation 造成误判）。
pub(crate) async fn observe_generation_fence(
    state: &AppState,
    record: &UserAppOperationRecord,
) -> FenceEvidence {
    let Ok(spec) = state.runtime().get_app_container_spec(&record.app_id).await else {
        return FenceEvidence::Insufficient;
    };
    let generation = spec
        .env
        .as_ref()
        .and_then(|env| env.get(shared_types::APP_DEPLOY_GENERATION_ID).cloned());
    let Some(generation) = generation else {
        return FenceEvidence::Insufficient;
    };
    let superseded = generation != record.operation_id;
    match state.app_service.get_app(&record.app_id).await {
        Ok(info) if info.phase == "Running" => FenceEvidence::Observed(serde_json::json!({
            "kind": if superseded { "superseded_by_newer_generation" }
                      else { "rollout_completed" },
            "live_generation": generation,
            "phase": info.phase,
            "ready_replicas": info.ready_replicas,
            "observed_at_us": chrono::Utc::now().timestamp_micros(),
        })),
        // 查询失败或相位未定：保持围栏。
        _ => FenceEvidence::Insufficient,
    }
}

/// per-kind 证据谓词。判定规则统一为：**物理状态确定（无死执行者在途写）**，
/// 而非"操作目标已达成"——围栏的职责是防半应用状态上的并发变更，而围栏
/// 落盘时执行者已携带已知错误返回（`OwnedOperation::fail`），不存在在途
/// 写；后继操作自带 admission/capture/precondition 防线。
///
/// **穷尽 match（禁通配臂）**：24 个 kind 全部显式列出——新增 kind 时编译
/// 器强制在此决定证据语义，避免静默落入"无谓词永久围栏"（09-22 用户纪律）。
pub(crate) async fn observe_fence_evidence(
    state: &AppState,
    record: &UserAppOperationRecord,
) -> FenceEvidence {
    match record.kind {
        // dev 族：同 app+lifecycle 的存活 builder（指纹无关观察路径——
        // 被本生命周期另一次操作 ensure 出来的 builder 同样算数，正是
        // "被取代"情形）。
        UserAppOperationKind::EnsureBuilder | UserAppOperationKind::AdoptBuilder => {
            let context = shared_types::UserAppExecutionContext {
                app_id: record.app_id.clone(),
                lifecycle_id: record.lifecycle_id.clone(),
                operation_id: record.operation_id.clone(),
                executor_id: record
                    .executor_id
                    .clone()
                    .unwrap_or_else(|| "fenced-settler".into()),
                request_fingerprint: record.request_fingerprint.clone(),
            };
            // Historical versions fenced a definite read-side PVC identity
            // rejection. Only that acknowledged result, absent compute, and a
            // dead/absent native holder permit closing it as Failed.
            if state.config.userapp_storage.default_recovery_enabled
                && record.is_legacy_builder_preflight_rejection()
                && matches!(
                    state
                        .userapp_store
                        .get_operation_lease(&record.app_id, &record.operation_id)
                        .await,
                    Ok(None)
                )
                && matches!(
                    state
                        .runtime()
                        .verify_absent_builder_recovery(&context)
                        .await,
                    Ok(true)
                )
            {
                return FenceEvidence::Observed(
                    serde_json::json!({"kind":shared_types::LEGACY_BUILDER_PREFLIGHT_ABSENCE_EVIDENCE, "observed_at_us":chrono::Utc::now().timestamp_micros()}),
                );
            }
            if state.config.userapp_storage.default_recovery_enabled
                && record.kind == UserAppOperationKind::EnsureBuilder
                && record.step == "creation_result"
            {
                let progress = record
                    .checkpoint
                    .get("creation_abort")
                    .cloned()
                    .map(serde_json::from_value::<container_runtime_api::CreationProgress>)
                    .transpose();
                let captured = record
                    .checkpoint
                    .get("retained_storage")
                    .cloned()
                    .map(serde_json::from_value::<shared_types::UserAppRetainedStorage>)
                    .transpose();
                if let (Ok(Some(progress)), Ok(Some(captured))) = (progress, captured)
                    && progress.failed_at == container_runtime_api::CreationStage::StorageClaim
                    && let Ok(Some(current)) = state
                        .runtime()
                        .discover_retained_app_storage(
                            &record.app_id,
                            shared_types::UserAppOperationScope::Dev,
                        )
                        .await
                {
                    let same = current.app_id == captured.app_id
                        && current.scope == captured.scope
                        && current
                            .lifecycle_id
                            .as_ref()
                            .is_none_or(|life| life == &record.lifecycle_id)
                        && current.volumes.len() == captured.volumes.len()
                        && current.services.len() == captured.services.len()
                        && current
                            .volumes
                            .iter()
                            .zip(&captured.volumes)
                            .all(|(a, b)| a.kind == b.kind && a.name == b.name && a.uid == b.uid)
                        && current
                            .services
                            .iter()
                            .zip(&captured.services)
                            .all(|(a, b)| a.kind == b.kind && a.name == b.name && a.uid == b.uid);
                    if same
                        && matches!(
                            state
                                .runtime()
                                .verify_absent_builder_recovery(&context)
                                .await,
                            Ok(true)
                        )
                    {
                        return FenceEvidence::Observed(
                            serde_json::json!({"kind":"retained_metadata_claim_no_compute", "volumes":current.volumes,
                                    "observed_at_us":chrono::Utc::now().timestamp_micros()}),
                        );
                    }
                }
            }
            // 创建阶段可能仍有未确认的创建写在途：只有原执行的物理权威已
            // 过期或证实缺席，才能用"同生命周期 builder 还活着"作为收束证据；
            // 且必须把原生栅栏持有到终态 CAS。活租约/外来/无法判断/拿不到栅栏
            // 一律保持围栏（独立评审 P1×2，2026-12-02）。
            if shared_types::userapp_builder_creation_stage(&record.step) {
                return creation_stage_evidence(state, record, &context).await;
            }
            match crate::userapp_builder::adoption::capture_bound_target(state, &context).await {
                // 活体工作负载是唯一可接受证据：identity 不符（Err）或
                // workload 缺失（Ok(None)）都保持围栏。
                Ok(target) if target.workload.is_some() => {
                    FenceEvidence::Observed(serde_json::json!({
                        "kind": "live_builder",
                        "workload": target.workload,
                        "observed_at_us": chrono::Utc::now().timestamp_micros(),
                    }))
                }
                _ => FenceEvidence::Insufficient,
            }
        }
        UserAppOperationKind::StartDeployment | UserAppOperationKind::RestartDeployment => {
            observe_generation_fence(state, record).await
        }
        // Create/Update：什么都没建出来（无部署痕迹）= no_trace（操作留下的
        // 痕迹全无，可安全关闭，app-166 的 prod 面同族）；有部署痕迹 →
        // 与发布族同一 env 代次口径判定。
        UserAppOperationKind::Create | UserAppOperationKind::Update => {
            match state.runtime().get_deployment_status(&record.app_id).await {
                Ok(None) => FenceEvidence::Observed(serde_json::json!({
                    "kind": "no_trace",
                    "observed_at_us": chrono::Utc::now().timestamp_micros(),
                })),
                Ok(Some(_)) => observe_generation_fence(state, record).await,
                Err(_) => FenceEvidence::Insufficient,
            }
        }
        // prod 启停族：相位确定即收束（记录实际相位留痕——目标未达成时
        // 后继显式操作会重新观测并执行，好于永久挡死）。
        UserAppOperationKind::Start if record.is_traffic_wake() => FenceEvidence::Insufficient,
        UserAppOperationKind::Start | UserAppOperationKind::Restart => {
            match state.app_service.get_app(&record.app_id).await {
                Ok(info) => FenceEvidence::Observed(serde_json::json!({
                    "kind": "prod_phase_definite",
                    "phase": info.phase,
                    "replicas": info.replicas,
                    "ready_replicas": info.ready_replicas,
                    "observed_at_us": chrono::Utc::now().timestamp_micros(),
                })),
                Err(_) => FenceEvidence::Insufficient,
            }
        }
        UserAppOperationKind::Stop => match state.app_service.get_app(&record.app_id).await {
            Ok(info) if info.replicas == 0 => FenceEvidence::Observed(serde_json::json!({
                "kind": "prod_stopped",
                "phase": info.phase,
                "observed_at_us": chrono::Utc::now().timestamp_micros(),
            })),
            Ok(info) => FenceEvidence::Observed(serde_json::json!({
                "kind": "prod_still_running",
                "phase": info.phase,
                "replicas": info.replicas,
                "observed_at_us": chrono::Utc::now().timestamp_micros(),
            })),
            Err(_) => FenceEvidence::Insufficient,
        },
        // SetRecyclePolicy：回收注解可读即确定状态（同 Stop 哲学）——
        // desired/observed 双留痕，目标未达成时后继显式操作重放。
        UserAppOperationKind::SetRecyclePolicy => {
            let Some(shared_types::UserAppControlCommand::SetRecyclePolicy { policy }) =
                &record.command
            else {
                return FenceEvidence::Insufficient;
            };
            match state.runtime().get_deployment_status(&record.app_id).await {
                Ok(Some(info)) => {
                    let desired_hit = policy
                        .recycle_enabled
                        .is_none_or(|v| Some(v) == info.recycle_enabled)
                        && policy
                            .idle_timeout_seconds
                            .is_none_or(|v| Some(v) == info.idle_timeout_seconds)
                        && policy
                            .wake_on_traffic
                            .is_none_or(|v| Some(v) == info.wake_on_traffic);
                    FenceEvidence::Observed(serde_json::json!({
                        "kind": if desired_hit { "already_at_desired" } else { "policy_differs" },
                        "desired": policy,
                        "observed": {
                            "recycle_enabled": info.recycle_enabled,
                            "idle_timeout_seconds": info.idle_timeout_seconds,
                            "wake_on_traffic": info.wake_on_traffic,
                        },
                        "observed_at_us": chrono::Utc::now().timestamp_micros(),
                    }))
                }
                Ok(None) | Err(_) => FenceEvidence::Insufficient,
            }
        }
        // Deletion can include detached dev/storage writes. A deployment's
        // presence or absence does not retire those writes; its dedicated
        // recovery path verifies every original captured target instead.
        UserAppOperationKind::DeleteCompute
        | UserAppOperationKind::PurgeResources
        | UserAppOperationKind::DeleteApplication => FenceEvidence::Insufficient,
        // 以下 kind 无只读可判定证据（存储深度/密码远端回执/热部署收敛/
        // 杂项控制）——保守保持围栏，超龄 + holder 死亡由 holder_expired
        // 兜底有界收束。**显式列出（禁通配臂）**：新增 kind 必须在此决定
        // 证据语义。
        UserAppOperationKind::AdoptApplication
        | UserAppOperationKind::HotDeploy
        | UserAppOperationKind::StopBuilder
        | UserAppOperationKind::RestartBuilder
        | UserAppOperationKind::DestroyDevStorage
        | UserAppOperationKind::DestroyProdStorage
        | UserAppOperationKind::ClearDevStorage
        | UserAppOperationKind::ClearProdStorage
        | UserAppOperationKind::ResetDevDatabasePassword
        | UserAppOperationKind::ResetProdDatabasePassword
        | UserAppOperationKind::PrepareProdDatabase => FenceEvidence::Insufficient,
    }
}

/// holder 死亡兜底的收束留痕说明。
const HOLDER_EXPIRED_RELEASE_NOTE: &str =
    "holder expired, outcome unverifiable; retry the operation";
/// 无执行者声明的围栏收束留痕说明。
const UNCLAIMED_RELEASE_NOTE: &str =
    "unclaimed beyond settle grace; historical preflight rejection verified; retry the operation";
/// 物理状态确定性观察收束的留痕说明。
const DEFINITE_RELEASE_NOTE: &str = "physical state verified definite by recovery scanner";
/// 围栏 holder 死亡兜底的默认超龄门槛（秒）：≫ 操作 deadline + 租约 TTL 60s。
pub(crate) const DEFAULT_FENCE_SETTLE_GRACE_SECS: u64 = 900;
/// Minimum age before inspecting an unclaimed historical preflight rejection.
const DEFAULT_UNCLAIMED_SETTLE_GRACE_SECS: u64 = 60;

/// 时间点是否已早于"当前 − 宽限期"。
///
/// 两条收束路径的计龄基准不同：
/// - holder 死亡兜底用 `created_at`（记录仅暴露该时间；它早于最近状态变更，
///   门槛因此更容易满足——该路径的安全依赖死亡探针，年龄只是下限）；
/// - 无执行者路径按 `updated_at` 退避，是否能收束由已核验的证据决定。
pub(crate) fn aged_beyond(timestamp: chrono::DateTime<chrono::Utc>, grace_secs: u64) -> bool {
    let grace_us = i64::try_from(grace_secs.saturating_mul(1_000_000)).unwrap_or(i64::MAX);
    let now_us = chrono::Utc::now().timestamp_micros();
    now_us.saturating_sub(timestamp.timestamp_micros()) >= grace_us
}

/// holder 死亡兜底判定（围栏有界保证）：**围栏超龄 ∧ 持有者已死**。
///
/// 持有者死亡证明：无租约绑定行（执行者从未取得锁/绑定已被终态清扫），
/// 或运行时死亡探针判定已死（[`container_runtime_api::UserAppDeploymentRuntime::app_operation_receipt_holder_dead`]：
/// K8s=TTL 过期/对象缺失/被接管；Docker=flock 已被内核释放/身份被替换）。
/// 探针极性各后端不同，不得由 validate 推导（Docker flock 的 Ok(true) 是
/// 孤儿 marker 的 authority 残留，推导会把活锁判死、把孤儿判活）。
/// 围栏落盘时执行者已携带已知错误返回（`OwnedOperation::fail`），不存在
/// 正在途写的持有者；探针失败/租约仍持有/未超龄 → 保守保持围栏。
/// 收束一律 Failed（`settle_fenced_operation`），绝不伪造 Succeeded。
pub(crate) async fn holder_expired(state: &AppState, record: &UserAppOperationRecord) -> bool {
    if matches!(
        record.kind,
        UserAppOperationKind::DeleteCompute
            | UserAppOperationKind::PurgeResources
            | UserAppOperationKind::DeleteApplication
    ) {
        // Losing lease authority does not retract an already-issued DELETE.
        return false;
    }
    // Age from admission is an observation threshold, not proof of holder death.
    let grace = state
        .config
        .fence_settle_grace_secs
        .unwrap_or(DEFAULT_FENCE_SETTLE_GRACE_SECS);
    if !aged_beyond(record.created_at, grace) {
        return false;
    }
    match state
        .userapp_store
        .get_operation_lease(&record.app_id, &record.operation_id)
        .await
    {
        Ok(None) => true,
        Ok(Some(binding)) => {
            match state
                .runtime()
                .app_operation_receipt_holder_dead(&binding.context, &binding.receipt)
                .await
            {
                Ok(dead) => dead,
                Err(error) => {
                    tracing::warn!(
                        operation_id = %record.operation_id,
                        app_id = %record.app_id,
                        %error,
                        "Fence kept: holder death probe failed"
                    );
                    false
                }
            }
        }
        Err(error) => {
            tracing::warn!(
                operation_id = %record.operation_id,
                app_id = %record.app_id,
                %error,
                "Fence kept: holder death check failed to read lease binding"
            );
            false
        }
    }
}

/// Auto-settle a fenced operation whose physical state is verifiably definite:
/// the interrupted operation is settled as Failed with observation evidence —
/// never Succeeded, because this operation itself did not complete — which
/// frees the admission slot so the next explicit operation proceeds normally.
/// Covers every kind with an evidence predicate (test-env app 151/155: fenced
/// EnsureBuilder blocked every chat with "Container operation failed"; app
/// 154: fenced start_deployment blocked redeploy with ERR_CONFLICT until an
/// operator ran manual SQL). Identity mismatch or absent resources keep the
/// fence protected.
pub(crate) async fn reconcile_fenced_ensure(
    state: &AppState,
    snapshot: &UserAppOperationRecord,
) -> Result<()> {
    if snapshot.state != UserAppOperationState::RecoveryRequired {
        return Ok(());
    }
    if state.app_service.is_database_write_fence(snapshot) {
        // 通用运行相位/超龄证据不能结算数据库写围栏；由专用恢复器核对原命令回执。
        return Ok(());
    }
    if matches!(
        snapshot.kind,
        UserAppOperationKind::DeleteCompute
            | UserAppOperationKind::PurgeResources
            | UserAppOperationKind::DeleteApplication
    ) {
        state
            .app_service
            .reconcile_interrupted_deletion(snapshot)
            .await?;
        return Ok(());
    }
    let Some(_local) = crate::userapp_builder::lifecycle::try_acquire(&snapshot.app_id).await
    else {
        tracing::debug!(
            operation_id = %snapshot.operation_id,
            app_id = %snapshot.app_id,
            "Fence settle skipped: app lifecycle lock is contended this tick"
        );
        return Ok(());
    };
    // Re-read under the lock: another executor may have settled or advanced
    // the operation since the scan snapshot was taken.
    let current = state
        .userapp_store
        .get_operation(&snapshot.app_id, &snapshot.operation_id)
        .await?;
    let Some(record) = current.filter(|record| {
        record.state == UserAppOperationState::RecoveryRequired && record.kind == snapshot.kind
    }) else {
        tracing::debug!(
            operation_id = %snapshot.operation_id,
            app_id = %snapshot.app_id,
            "Fence settle skipped: record advanced or settled concurrently"
        );
        return Ok(());
    };
    if record.is_traffic_wake() {
        let Some(target) = record.captured_wake_write() else {
            // Older checkpoints may name the Deployment even while a PVC
            // write was in flight. They do not identify the write to retire.
            return Ok(());
        };
        let Some(binding) = state
            .userapp_store
            .get_operation_lease(&record.app_id, &record.operation_id)
            .await?
        else {
            return Ok(());
        };
        anyhow::ensure!(
            binding.context == target.context,
            "Captured wake write and original lease belong to different executors"
        );
        if state.runtime().fence_app_wake_write(&target).await? {
            let evidence =
                serde_json::json!({"kind":"captured_wake_write_fenced", "target":target});
            state
                .userapp_store
                .settle_fenced_operation(
                    &record,
                    &evidence,
                    "original traffic wake write version retired",
                )
                .await?;
            release_settlement_receipt(state, None, Some(&binding)).await?;
        }
        return Ok(());
    }
    // Claimed records can already have a native holder or a dispatched write.
    // Only the known historical read-side rejection has affirmative evidence
    // that it was rejected before the write. Also verify physical absence.
    if record.executor_id.is_none() {
        if !state.config.userapp_storage.default_recovery_enabled
            || !record.is_legacy_builder_preflight_rejection()
        {
            tracing::warn!(
                operation_id = %record.operation_id,
                app_id = %record.app_id,
                kind = ?record.kind,
                step = %record.step,
                "Fence kept: unclaimed record has no proof of pre-dispatch state"
            );
            return Ok(());
        }
        let binding = state
            .userapp_store
            .get_operation_lease(&record.app_id, &record.operation_id)
            .await?;
        if binding.is_some() {
            tracing::warn!(
                operation_id = %record.operation_id,
                app_id = %record.app_id,
                "Fence kept: unclaimed record still has an original lease receipt"
            );
            return Ok(());
        }
        // 无任何租约行：计龄取 updated_at（最近一次状态变更 ≈ 落围栏时刻），
        // 读不到就保守保持围栏等下一轮。
        let updated_at = match state
            .userapp_store
            .get_operation_updated_at(&record.app_id, &record.operation_id, record.revision)
            .await
        {
            Ok(Some(updated_at)) => updated_at,
            Ok(None) => {
                tracing::warn!(
                    operation_id = %record.operation_id,
                    app_id = %record.app_id,
                    "Fence kept: unclaimed record has no readable updated_at"
                );
                return Ok(());
            }
            Err(error) => {
                tracing::warn!(
                    operation_id = %record.operation_id,
                    app_id = %record.app_id,
                    %error,
                    "Fence kept: unclaimed record updated_at read failed"
                );
                return Ok(());
            }
        };
        let grace = state
            .config
            .unclaimed_settle_grace_secs
            .unwrap_or(DEFAULT_UNCLAIMED_SETTLE_GRACE_SECS);
        if !aged_beyond(updated_at, grace) {
            tracing::warn!(
                operation_id = %record.operation_id,
                app_id = %record.app_id,
                "Fence kept: unclaimed record within settle grace"
            );
            return Ok(());
        }
        let observation = tokio::time::timeout(
            Duration::from_secs(10),
            observe_fence_evidence(state, &record),
        )
        .await;
        let Ok(FenceEvidence::Observed(evidence)) = observation else {
            return Ok(());
        };
        if evidence.get("kind").and_then(serde_json::Value::as_str)
            != Some(shared_types::LEGACY_BUILDER_PREFLIGHT_ABSENCE_EVIDENCE)
        {
            return Ok(());
        }
        state
            .userapp_store
            .settle_fenced_operation(&record, &evidence, UNCLAIMED_RELEASE_NOTE)
            .await?;
        tracing::warn!(
            operation_id = %record.operation_id,
            app_id = %record.app_id,
            kind = ?record.kind,
            "Fenced operation settled as Failed: unclaimed beyond settle grace"
        );
        return Ok(());
    }
    // 只读观察整体限时：kube 请求无总超时（kube-rs 默认 read_timeout=None），
    // 一个 stall 连接会把恢复任务永久挂死，占满扫描器 8 槽后瘫痪整个
    // 恢复管线（0.1.288 线上 20 围栏零收束的根因形态）。超时=证据不足，
    // 保守保持围栏，下一扫描周期重试。
    let observation = tokio::time::timeout(
        Duration::from_secs(10),
        observe_fence_evidence(state, &record),
    )
    .await;
    let (evidence, held_fence, receipt) = match observation {
        Ok(FenceEvidence::Observed(evidence)) => (evidence, None, None),
        Ok(FenceEvidence::ObservedWithFence(evidence, guard, receipt)) => {
            (evidence, Some(guard), receipt)
        }
        Err(_) => {
            tracing::warn!(
                operation_id = %record.operation_id,
                app_id = %record.app_id,
                "Fence kept: evidence observation timed out (stalled runtime call)"
            );
            return Ok(());
        }
        Ok(FenceEvidence::Insufficient) => {
            // 线上定位锚点：此日志出现说明分发与执行都正常、卡在证据谓词
            // （观察失败或身份不符）。每 app 每扫描周期一条，节流由扫描
            // 器节奏（5s）天然限定。
            tracing::warn!(
                operation_id = %record.operation_id,
                app_id = %record.app_id,
                kind = ?record.kind,
                step = %record.step,
                "Fence kept: evidence predicate returned insufficient"
            );
            // holder 死亡兜底：无据可查但持有者已死（无绑定/租约过期）且
            // 围栏超龄 → 有界收束，不再永久占受理 slot（app-166 事故类：
            // 创建报错落围栏后什么都没建出来，live 证据谓词永不满足）。
            // 创建阶段已走专门的权威+原生栅栏取证；证据不足时绝不按年龄兜底，
            // 否则会绕过原生权威检查（独立评审 P1，2026-12-02）。
            if !(record.kind == UserAppOperationKind::EnsureBuilder
                && shared_types::userapp_builder_creation_stage(&record.step))
                && holder_expired(state, &record).await
            {
                let evidence = serde_json::json!({
                    "kind": "holder_expired",
                    "checked_at_us": chrono::Utc::now().timestamp_micros(),
                });
                state
                    .userapp_store
                    .settle_fenced_operation(&record, &evidence, HOLDER_EXPIRED_RELEASE_NOTE)
                    .await?;
                tracing::warn!(
                    operation_id = %record.operation_id,
                    app_id = %record.app_id,
                    kind = ?record.kind,
                    "Fenced operation settled as Failed: holder expired, outcome unverifiable"
                );
            }
            return Ok(());
        }
    };
    // 经 store 的 sanctioned 终态化路径（内部 Running 跳转满足状态机独占
    // 门，纯记账不授权运行时工作）——直接 advance(Failed) 会被
    // domain::advance 的 RecoveryRequired 转移门拒绝（f49b594d 潜伏 bug：
    // settler 从未真正收束过任何围栏）。
    state
        .userapp_store
        .settle_fenced_operation(&record, &evidence, DEFINITE_RELEASE_NOTE)
        .await?;
    // The record is terminal: the native fence has done its job. The exact
    // receipt is released under its persisted identity; on failure the binding
    // stays and the terminal lease scanner retries it.
    if let Err(error) = release_settlement_receipt(state, held_fence, receipt.as_deref()).await {
        tracing::warn!(
            operation_id = %record.operation_id, %error,
            "Settled creation lease cleanup remains pending for terminal lease discovery"
        );
    }
    tracing::warn!(
        operation_id = %record.operation_id,
        app_id = %record.app_id,
        kind = ?record.kind,
        "Fenced operation settled as Failed: physical state verified definite"
    );
    Ok(())
}

const REPLACED_TARGET_RELEASE_NOTE: &str = "recorded builder resource was replaced; its completion can never be confirmed; retry the request";

/// 记录的创建目标已被现场替换（见 [`super::observe::creation_target_replaced`]）：
/// 记录的完成结果永远无法被确认，恢复每轮都失败，重试永无止境（生产 app 523：
/// builder Pod 在恢复期间被重建，围栏 8 天、每 5 秒一条告警）。
///
/// 收束条件 = 替换证据 ∧ 围栏超龄 ∧ 持有者已死（[`holder_expired`：无租约回执或
/// 运行时死亡探针判死）。创建阶段"证据不足不按年龄兜底"（独立评审 P1，2026-12-02）
/// 的约束不变——这里收束的依据是替换证据，年龄与持有者死亡只是附加门槛。
/// 收束一律 Failed（可重试），绝不把现场的替代资源伪造成本操作的成功。
///
/// 调用方须已持有该 app 的生命周期锁（与 `reconcile_created` 同一把）。
pub(crate) async fn settle_replaced_creation_target(
    state: &AppState,
    snapshot: &UserAppOperationRecord,
    evidence: &shared_types::BuilderCreationEvidence,
    current: &shared_types::BuilderControlTarget,
) -> Result<bool> {
    let Some(record) = state
        .userapp_store
        .get_operation(&snapshot.app_id, &snapshot.operation_id)
        .await?
        .filter(|record| {
            record.state == UserAppOperationState::RecoveryRequired
                && record.kind == UserAppOperationKind::EnsureBuilder
                && record.step == "builder_created_observed"
                && record.revision == snapshot.revision
        })
    else {
        tracing::debug!(
            operation_id = %snapshot.operation_id,
            app_id = %snapshot.app_id,
            "Replaced creation target not settled: record advanced concurrently"
        );
        return Ok(false);
    };
    if !holder_expired(state, &record).await {
        tracing::debug!(
            operation_id = %record.operation_id,
            app_id = %record.app_id,
            "Fence kept: creation target replaced but the holder is not provably gone or the fence is within the settle grace"
        );
        return Ok(false);
    }
    let binding = state
        .userapp_store
        .get_operation_lease(&record.app_id, &record.operation_id)
        .await?;
    let identity = |identity: Option<&shared_types::AppResourceIdentity>| {
        identity.map(|item| item.uid.clone())
    };
    let pod_identity =
        |identity: Option<&shared_types::BuilderPodIdentity>| identity.map(|item| item.uid.clone());
    let replacement = serde_json::json!({
        "kind": "creation_target_replaced",
        "recorded": {
            "executor_id": evidence.target.context.executor_id,
            "workload_uid": identity(evidence.target.workload.as_ref()),
            "pod_uid": pod_identity(evidence.target.pod.as_ref()),
            "container_id": evidence.container.container_id,
        },
        "observed": {
            "workload_uid": identity(current.workload.as_ref()),
            "pod_uid": pod_identity(current.pod.as_ref()),
        },
        "checked_at_us": chrono::Utc::now().timestamp_micros(),
    });
    state
        .userapp_store
        .settle_fenced_operation(&record, &replacement, REPLACED_TARGET_RELEASE_NOTE)
        .await?;
    // The record is terminal: the native fence has done its job. A failed
    // release stays bound and the terminal lease discovery retries it.
    if let Err(error) = release_settlement_receipt(state, None, binding.as_ref()).await {
        tracing::warn!(
            operation_id = %record.operation_id,
            %error,
            "Settled replaced creation lease cleanup remains pending for terminal lease discovery"
        );
    }
    tracing::warn!(
        operation_id = %record.operation_id,
        app_id = %record.app_id,
        "Fenced EnsureBuilder settled as Failed: the recorded builder resource was replaced; retry is admitted"
    );
    Ok(true)
}

pub(crate) async fn reconcile_default_recovery_before_ensure(
    state: &AppState,
    app: &shared_types::UserAppLifecycleRecord,
) -> Result<()> {
    if !state.config.userapp_storage.default_recovery_enabled {
        return Ok(());
    }
    if let Some(id) = &app.active_operations.dev
        && let Some(operation) = state.userapp_store.get_operation(&app.app_id, id).await?
        && operation.kind == UserAppOperationKind::EnsureBuilder
        && operation.state == UserAppOperationState::RecoveryRequired
    {
        reconcile_fenced_ensure(state, &operation).await?;
    }
    Ok(())
}

#[cfg(test)]
mod settle_grace_tests {
    use super::*;
    use shared_types::{
        UserAppOperationKind, UserAppOperationRecord, UserAppOperationScope, UserAppOperationState,
    };

    fn record_aged_secs(age_secs: i64) -> UserAppOperationRecord {
        UserAppOperationRecord {
            runtime_policy_on_success: None,
            command: None,
            admitted_metadata: None,
            operation_id: "op-grace".into(),
            app_id: "app-grace".into(),
            lifecycle_id: "life".into(),
            request_id: None,
            request_fingerprint: "a".repeat(64),
            kind: UserAppOperationKind::EnsureBuilder,
            scope: UserAppOperationScope::Dev,
            state: UserAppOperationState::RecoveryRequired,
            revision: 3,
            executor_id: None,
            step: "runtime_updated".into(),
            checkpoint: serde_json::Value::Null,
            error_code: None,
            error_message: None,
            created_at: chrono::Utc::now() - chrono::Duration::seconds(age_secs),
        }
    }

    #[test]
    fn holder_grace_defaults_to_900s() {
        assert!(!aged_beyond(
            record_aged_secs(899).created_at,
            DEFAULT_FENCE_SETTLE_GRACE_SECS
        ));
        assert!(aged_beyond(
            record_aged_secs(901).created_at,
            DEFAULT_FENCE_SETTLE_GRACE_SECS
        ));
    }

    #[test]
    fn unclaimed_grace_defaults_to_60s() {
        assert!(!aged_beyond(
            record_aged_secs(59).created_at,
            DEFAULT_UNCLAIMED_SETTLE_GRACE_SECS
        ));
        assert!(aged_beyond(
            record_aged_secs(61).created_at,
            DEFAULT_UNCLAIMED_SETTLE_GRACE_SECS
        ));
    }

    #[test]
    fn zero_grace_settles_any_aged_record() {
        assert!(aged_beyond(record_aged_secs(1).created_at, 0));
    }
}
