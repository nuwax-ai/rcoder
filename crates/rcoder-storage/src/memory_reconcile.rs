//! 内存后端的追平操作记录（`/computer/pod/restart-all`）。
//!
//! Docker Compose 单节点默认不配 PG，项目数据本身就在内存里；操作记录跟着放内存，
//! 接口和 PG 后端完全一样。区别只在保留：rcoder 重启后记录就没了，正在执行的那一次
//! 随进程一起结束——它的互斥准入同样在进程里，一起消失，不会留下"有人在跑"的假象。
//! 新增记录时顺带清理过期的，另外最多留最近 [`MAX_RECORDS`] 条已结束的记录：
//! 每条都带着逐沙箱的明细，长时间运行的进程不能无限攒。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use shared_types::{
    RECONCILE_RETENTION_DAYS, ReconcileOperationRecord, ReconcileOperationStatus,
    ReconcileOperationStore, ReconcileStoreError,
};

/// 最多留这么多条已结束的记录（正在执行的不计入，也不会被挤掉）。
pub const MAX_FINISHED_RECORDS: usize = 200;

#[derive(Clone, Default)]
pub struct MemoryReconcileStore {
    records: Arc<Mutex<HashMap<String, ReconcileOperationRecord>>>,
}

impl MemoryReconcileStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// 锁中毒说明上一个持有者 panic 了，记录可能只写了一半：明确报不可用，不当成空的。
    fn lock(
        &self,
    ) -> Result<MutexGuard<'_, HashMap<String, ReconcileOperationRecord>>, ReconcileStoreError>
    {
        self.records.lock().map_err(|_| {
            ReconcileStoreError::Unavailable(
                "operation records are poisoned by a panicked writer".into(),
            )
        })
    }

    /// 删掉早于 `older_than` 的已结束记录。返回删了几条。
    fn expire(
        records: &mut HashMap<String, ReconcileOperationRecord>,
        older_than: DateTime<Utc>,
    ) -> usize {
        let before = records.len();
        records.retain(|_, record| {
            record.status == ReconcileOperationStatus::Running || record.updated_at >= older_than
        });
        before - records.len()
    }

    /// 马上还要再插一条：插完之后已结束的记录不能超过 [`MAX_FINISHED_RECORDS`]，
    /// 超了从最旧的删起。
    fn trim(records: &mut HashMap<String, ReconcileOperationRecord>) {
        let mut finished: Vec<(DateTime<Utc>, String)> = records
            .iter()
            .filter(|(_, record)| record.status != ReconcileOperationStatus::Running)
            .map(|(id, record)| (record.updated_at, id.clone()))
            .collect();
        if finished.len() < MAX_FINISHED_RECORDS {
            return;
        }
        finished.sort();
        let excess = finished.len() - (MAX_FINISHED_RECORDS - 1);
        for (_, id) in finished.into_iter().take(excess) {
            records.remove(&id);
        }
    }

    fn retention_cutoff() -> DateTime<Utc> {
        Utc::now() - chrono::Duration::days(RECONCILE_RETENTION_DAYS)
    }
}

#[async_trait]
impl ReconcileOperationStore for MemoryReconcileStore {
    async fn insert(&self, record: &ReconcileOperationRecord) -> Result<(), ReconcileStoreError> {
        let mut records = self.lock()?;
        if records.contains_key(&record.operation_id) {
            return Err(ReconcileStoreError::Unavailable(format!(
                "operation {} already exists",
                record.operation_id
            )));
        }
        Self::expire(&mut records, Self::retention_cutoff());
        Self::trim(&mut records);
        records.insert(record.operation_id.clone(), record.clone());
        Ok(())
    }

    async fn save(&self, record: &ReconcileOperationRecord) -> Result<i64, ReconcileStoreError> {
        let mut records = self.lock()?;
        let current = records.get_mut(&record.operation_id).ok_or_else(|| {
            ReconcileStoreError::Conflict(format!(
                "operation {} revision {} was changed by another writer",
                record.operation_id, record.revision
            ))
        })?;
        if current.revision != record.revision {
            return Err(ReconcileStoreError::Conflict(format!(
                "operation {} revision {} was changed by another writer",
                record.operation_id, record.revision
            )));
        }
        // 和 PG 同一个约定：存下去的记录带着新的 revision，读出来两边才对得上。
        let next = record.revision + 1;
        *current = record.clone();
        current.revision = next;
        Ok(next)
    }

    async fn get(
        &self,
        operation_id: &str,
    ) -> Result<Option<ReconcileOperationRecord>, ReconcileStoreError> {
        Ok(self.lock()?.get(operation_id).cloned())
    }

    async fn running(&self) -> Result<Vec<ReconcileOperationRecord>, ReconcileStoreError> {
        let records = self.lock()?;
        let mut running: Vec<ReconcileOperationRecord> = records
            .values()
            .filter(|record| record.status == ReconcileOperationStatus::Running)
            .cloned()
            .collect();
        running.sort_by_key(|record| record.requested_at);
        Ok(running)
    }

    async fn touch(&self, operation_id: &str) -> Result<(), ReconcileStoreError> {
        let mut records = self.lock()?;
        // 记录已不在运行，心跳到此为止，不是错误——和 PG 同一个约定。
        if let Some(record) = records.get_mut(operation_id)
            && record.status == ReconcileOperationStatus::Running
        {
            record.updated_at = Utc::now();
        }
        Ok(())
    }

    async fn prune(&self, older_than: DateTime<Utc>) -> Result<u64, ReconcileStoreError> {
        let mut records = self.lock()?;
        Ok(Self::expire(&mut records, older_than) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared_types::ReconcileOperationKind;

    fn record(
        id: &str,
        status: ReconcileOperationStatus,
        updated: DateTime<Utc>,
    ) -> ReconcileOperationRecord {
        ReconcileOperationRecord {
            operation_id: id.into(),
            kind: ReconcileOperationKind::Execute,
            status,
            revision: 1,
            params: serde_json::json!({}),
            requested_at: updated,
            started_at: None,
            finished_at: None,
            updated_at: updated,
            target_images: Default::default(),
            items: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_record_round_trips_with_compare_and_swap() {
        let store = MemoryReconcileStore::new();
        let original = record("op-1", ReconcileOperationStatus::Running, Utc::now());
        store.insert(&original).await.unwrap();

        let stored = store.get("op-1").await.unwrap().expect("record");
        assert_eq!(stored, original);
        // 同一个 ID 不能插两次。
        assert!(store.insert(&original).await.is_err());

        // 按旧 revision 存成功，revision 前进；再拿旧 revision 存就是冲突。
        let mut next = original.clone();
        next.status = ReconcileOperationStatus::Succeeded;
        assert_eq!(store.save(&next).await.unwrap(), 2);
        assert_eq!(store.get("op-1").await.unwrap().unwrap().revision, 2);
        assert_eq!(
            store.get("op-1").await.unwrap().unwrap().status,
            ReconcileOperationStatus::Succeeded
        );
        assert!(matches!(
            store.save(&next).await,
            Err(ReconcileStoreError::Conflict(_))
        ));

        // 不存在的记录：存不进去，读出来是 None。
        assert!(
            store
                .save(&record(
                    "missing",
                    ReconcileOperationStatus::Running,
                    Utc::now()
                ))
                .await
                .is_err()
        );
        assert_eq!(store.get("missing").await.unwrap(), None);
    }

    #[tokio::test]
    async fn running_touch_and_prune_follow_the_record_state() {
        let store = MemoryReconcileStore::new();
        let now = Utc::now();
        store
            .insert(&record("running", ReconcileOperationStatus::Running, now))
            .await
            .unwrap();
        store
            .insert(&record(
                "old-done",
                ReconcileOperationStatus::Succeeded,
                now - chrono::Duration::days(40),
            ))
            .await
            .unwrap();
        store
            .insert(&record("recent", ReconcileOperationStatus::Failed, now))
            .await
            .unwrap();

        let running = store.running().await.unwrap();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].operation_id, "running");

        // 心跳只动更新时间，不动 revision，也不动已经结束的记录。
        let before = store.get("running").await.unwrap().unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        store.touch("running").await.unwrap();
        store.touch("recent").await.unwrap();
        let after = store.get("running").await.unwrap().unwrap();
        assert_eq!(after.revision, before.revision);
        assert!(after.updated_at > before.updated_at);
        assert_eq!(
            store.get("recent").await.unwrap().unwrap(),
            record("recent", ReconcileOperationStatus::Failed, now)
        );

        // 超过保留期的已结束记录，在下一次新增时就被清掉。
        assert_eq!(store.get("old-done").await.unwrap(), None);

        // 显式清理：早于截止时间的已结束记录全删；正在运行的多旧都不删。
        let removed = store
            .prune(now + chrono::Duration::seconds(1))
            .await
            .unwrap();
        assert_eq!(removed, 1);
        assert_eq!(store.get("recent").await.unwrap(), None);
        assert!(store.get("running").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn inserting_keeps_the_recent_finished_records_bounded() {
        let store = MemoryReconcileStore::new();
        let now = Utc::now();
        // 一条正在运行的最旧：既不过期，也不会被挤掉。
        store
            .insert(&record(
                "running",
                ReconcileOperationStatus::Running,
                now - chrono::Duration::days(3),
            ))
            .await
            .unwrap();
        // done-0 最旧，done-{MAX-1} 最新。
        for index in 0..MAX_FINISHED_RECORDS {
            let age = (MAX_FINISHED_RECORDS - index) as i64;
            let at = now - chrono::Duration::seconds(age);
            store
                .insert(&record(
                    &format!("done-{index}"),
                    ReconcileOperationStatus::Planned,
                    at,
                ))
                .await
                .unwrap();
        }
        assert_eq!(store.running().await.unwrap().len(), 1);

        // 已结束的记录到了上限：再插一条，最旧的被挤掉；正在运行的不算数，也不会被挤掉。
        store
            .insert(&record(
                "expired",
                ReconcileOperationStatus::Succeeded,
                now - chrono::Duration::days(40),
            ))
            .await
            .unwrap();
        assert_eq!(store.get("done-0").await.unwrap(), None);
        assert!(store.get("done-1").await.unwrap().is_some());
        assert!(store.get("running").await.unwrap().is_some());

        // 超过保留期的已结束记录，在下一次新增时被清掉；它腾出的名额正好给新的这一条，
        // 这次不用再挤别人。
        store
            .insert(&record("newest", ReconcileOperationStatus::Succeeded, now))
            .await
            .unwrap();
        assert_eq!(
            store.get("expired").await.unwrap(),
            None,
            "past the retention window"
        );
        assert_eq!(store.get("done-0").await.unwrap(), None);
        assert!(store.get("done-1").await.unwrap().is_some());
        assert!(store.get("done-2").await.unwrap().is_some());
        assert!(store.get("newest").await.unwrap().is_some());
        assert!(store.get("running").await.unwrap().is_some());
        assert_eq!(store.running().await.unwrap().len(), 1);
    }
}
