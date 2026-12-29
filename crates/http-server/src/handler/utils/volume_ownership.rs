//! 请求层卷归属判定与共享卷写入准入的共享封装。
//!
//! 实际归属由 `rcoder_engine::utils::resolve_computer_volume_ownership` 给出（共享 /
//! 独占 / 无法确认）。这里把“无法确认”映射为带上下文、可重试的 503，并提供共享卷
//! 写入前“取写准入 → 复核归属”的统一顺序。

use std::sync::Arc;

use rcoder_engine::utils::{ComputerVolumeOwnership, resolve_computer_volume_ownership};
use shared_types::{AppError, ServiceType, error_codes::ERR_RUNTIME_UNAVAILABLE};

use crate::router::AppState;

/// 解析请求对应用户的实际卷归属。
///
/// 运行时读失败或缺少定位信息 → 带上下文的可重试 503（不默认按共享卷处理）。
pub(crate) async fn resolve_request_volume_ownership(
    state: &Arc<AppState>,
    user_id: Option<&str>,
    service_type: &ServiceType,
    pod_id_scoped: bool,
    context: &str,
) -> Result<ComputerVolumeOwnership, AppError> {
    let ownership = resolve_computer_volume_ownership(
        state.runtime().as_ref(),
        user_id,
        service_type,
        pod_id_scoped,
    )
    .await
    .map_err(|error| {
        ownership_unavailable_error(context, &format!("migration state lookup failed: {error}"))
    })?;
    if ownership.is_unknown() {
        return Err(ownership_unavailable_error(
            context,
            if user_id.is_none_or(|value| value.trim().is_empty()) {
                "missing user_id for Computer workspace"
            } else {
                "runtime did not provide a workspace migration state"
            },
        ));
    }
    Ok(ownership)
}

pub(crate) fn ownership_unavailable_error(context: &str, detail: &str) -> AppError {
    AppError::with_message(
        ERR_RUNTIME_UNAVAILABLE,
        format!("cannot determine workspace volume ownership for {context}: {detail}; retry later"),
    )
}

pub(crate) fn ownership_changed_error(context: &str) -> AppError {
    AppError::with_message(
        ERR_RUNTIME_UNAVAILABLE,
        format!("workspace volume ownership changed during {context}; retry later"),
    )
}

/// 写共享卷前取得写准入（与迁移/回滚排空共用同一把进程内门禁）；门禁中返回可
/// 重试 503。持有返回的 guard 直到共享写操作结束。
pub(crate) fn admit_shared_workspace_write(
    user_id: &str,
    context: &str,
) -> Result<shared_types::migration_gate::WriteAdmissionGuard, AppError> {
    match shared_types::migration_gate::admit_write(user_id) {
        shared_types::migration_gate::WriteAdmission::Admitted(guard) => Ok(guard),
        shared_types::migration_gate::WriteAdmission::Gated => Err(AppError::with_message(
            ERR_RUNTIME_UNAVAILABLE,
            format!("workspace migration is in progress for {context}; retry later"),
        )),
    }
}

/// 写共享卷前：取得写准入后重新确认归属仍为共享（防止与切卷/回滚交错，导致写进
/// 已经不该写的共享卷）。
pub(crate) async fn confirm_shared_ownership_after_admission(
    state: &Arc<AppState>,
    user_id: &str,
    service_type: &ServiceType,
    pod_id_scoped: bool,
    context: &str,
) -> Result<(), AppError> {
    let ownership = resolve_request_volume_ownership(
        state,
        Some(user_id),
        service_type,
        pod_id_scoped,
        context,
    )
    .await?;
    if !ownership.is_shared() {
        return Err(ownership_changed_error(context));
    }
    Ok(())
}
