//! 操作记录的落库：新建、更新、心跳之外的收尾。
//!
//! 保存用的是 revision 做条件更新。保存失败只记日志不中断执行：记录随后会因心跳停止
//! 被查询方按中断报告，不会一直显示运行中。

use chrono::Utc;
use shared_types::{
    ReconcileItemRecord, ReconcileOperationKind, ReconcileOperationRecord, ReconcileOperationStore,
};
use tracing::warn;

pub(super) fn new_record(
    kind: ReconcileOperationKind,
    params: serde_json::Value,
    target_images: std::collections::BTreeMap<String, String>,
    items: Vec<ReconcileItemRecord>,
) -> ReconcileOperationRecord {
    let now = Utc::now();
    ReconcileOperationRecord {
        operation_id: uuid::Uuid::new_v4().to_string(),
        kind,
        status: shared_types::ReconcileOperationStatus::Running,
        revision: 1,
        params,
        requested_at: now,
        started_at: None,
        finished_at: None,
        updated_at: now,
        target_images,
        items,
    }
}

/// 条目有变化之后保存一次。成功就把新的 revision 记回记录，下次继续在它上面做条件更新。
pub(super) async fn persist(
    store: &dyn ReconcileOperationStore,
    record: &mut ReconcileOperationRecord,
) {
    record.updated_at = Utc::now();
    match store.save(record).await {
        Ok(revision) => record.revision = revision,
        Err(error) => warn!(
            operation_id = %record.operation_id,
            %error,
            "[POD_RESTART_ALL] progress could not be saved"
        ),
    }
}
