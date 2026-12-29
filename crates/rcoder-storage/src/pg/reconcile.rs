//! 沙箱镜像追平的操作记录（`/computer/pod/restart-all`）。
//!
//! Project 组件库上的一张表，整条记录以 JSON 存一列。`revision` 做条件更新：
//! 同一条记录只有执行它的那个任务在写，CAS 用来在写错对象时立刻发现。
//! `touch` 只刷新更新时间，心跳用它，不和内容更新抢 revision。

use std::sync::Arc;

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use shared_types::{
    ReconcileOperationRecord, ReconcileOperationStatus, ReconcileOperationStore,
    ReconcileStoreError,
};
use toasty::Executor;

use crate::db::{models::SandboxReconcileOperation, owner::DatabaseOwner};

pub struct PgReconcileStore {
    database: DatabaseOwner,
}

impl PgReconcileStore {
    pub(crate) fn new(database: DatabaseOwner) -> Self {
        Self { database }
    }

    async fn run<T, F>(&self, body: F) -> Result<T, ReconcileStoreError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut dyn Executor) -> BoxFuture<'a, Result<T, ReconcileStoreError>>
            + Send
            + 'static,
    {
        self.database
            .execute(move |mut db| async move {
                let mut tx = db.transaction().await?;
                match body(&mut tx).await {
                    Ok(value) => {
                        tx.commit().await?;
                        Ok(Ok(value))
                    }
                    Err(error) => {
                        tx.rollback().await.map_err(|rollback| {
                            anyhow::anyhow!(
                                "reconcile transaction failed ({error}); rollback failed ({rollback}); outcome requires verification"
                            )
                        })?;
                        Ok(Err(error))
                    }
                }
            })
            .await
            .map_err(unavailable)?
    }
}

fn unavailable(error: impl std::fmt::Display) -> ReconcileStoreError {
    ReconcileStoreError::Unavailable(error.to_string())
}

fn micros(time: DateTime<Utc>) -> i64 {
    time.timestamp_micros()
}

fn from_micros(value: i64) -> Result<DateTime<Utc>, ReconcileStoreError> {
    DateTime::from_timestamp_micros(value)
        .ok_or_else(|| ReconcileStoreError::Invalid(format!("invalid updated_at_us {value}")))
}

fn encode(record: &ReconcileOperationRecord) -> Result<String, ReconcileStoreError> {
    serde_json::to_string(record).map_err(unavailable)
}

/// 存下来的行 → 记录。revision 和更新时间以列为准，并核对 ID、类型和状态与 JSON 一致。
fn decode(row: SandboxReconcileOperation) -> Result<ReconcileOperationRecord, ReconcileStoreError> {
    let mut record: ReconcileOperationRecord =
        serde_json::from_str(&row.record_json).map_err(|error| {
            ReconcileStoreError::Invalid(format!("operation {}: {error}", row.operation_id))
        })?;
    let consistent = record.operation_id == row.operation_id
        && record.kind.as_str() == row.kind
        && record.status.as_str() == row.status
        && record.revision == row.revision;
    if !consistent {
        return Err(ReconcileStoreError::Invalid(format!(
            "operation {} columns disagree with its record",
            row.operation_id
        )));
    }
    record.updated_at = from_micros(row.updated_at_us)?;
    Ok(record)
}

async fn insert(
    tx: &mut dyn Executor,
    record: &ReconcileOperationRecord,
) -> Result<(), ReconcileStoreError> {
    SandboxReconcileOperation::create()
        .operation_id(&record.operation_id)
        .kind(record.kind.as_str())
        .status(record.status.as_str())
        .revision(record.revision)
        .record_json(encode(record)?)
        .created_at_us(micros(record.requested_at))
        .updated_at_us(micros(record.updated_at))
        .exec(tx)
        .await
        .map_err(unavailable)?;
    Ok(())
}

/// 返回是否更新到一行。存下去的记录带着新的 revision，读出来两边才对得上。
async fn save(
    tx: &mut dyn Executor,
    record: &ReconcileOperationRecord,
) -> Result<bool, ReconcileStoreError> {
    let next = record.revision + 1;
    let mut stored = record.clone();
    stored.revision = next;
    let count = toasty::sql::statement(
        "UPDATE sandbox_reconcile_operations SET kind=$1,status=$2,revision=$3,record_json=$4,updated_at_us=$5 WHERE operation_id=$6 AND revision=$7",
    )
    .bind(record.kind.as_str())
    .bind(record.status.as_str())
    .bind(next)
    .bind(encode(&stored)?)
    .bind(micros(record.updated_at))
    .bind(&record.operation_id)
    .bind(record.revision)
    .exec(tx)
    .await
    .map_err(unavailable)?;
    Ok(count == 1)
}

async fn get(
    tx: &mut dyn Executor,
    operation_id: &str,
) -> Result<Option<ReconcileOperationRecord>, ReconcileStoreError> {
    let row = SandboxReconcileOperation::filter_by_operation_id(operation_id)
        .first()
        .exec(tx)
        .await
        .map_err(unavailable)?;
    row.map(decode).transpose()
}

async fn running(
    tx: &mut dyn Executor,
) -> Result<Vec<ReconcileOperationRecord>, ReconcileStoreError> {
    SandboxReconcileOperation::filter(
        SandboxReconcileOperation::fields()
            .status()
            .eq(ReconcileOperationStatus::Running.as_str()),
    )
    .order_by(SandboxReconcileOperation::fields().created_at_us().asc())
    .exec(tx)
    .await
    .map_err(unavailable)?
    .into_iter()
    .map(decode)
    .collect()
}

#[async_trait::async_trait]
impl ReconcileOperationStore for PgReconcileStore {
    async fn insert(&self, record: &ReconcileOperationRecord) -> Result<(), ReconcileStoreError> {
        let owned = record.clone();
        self.run(move |tx| {
            let owned = owned;
            Box::pin(async move { insert(tx, &owned).await })
        })
        .await
    }

    async fn save(&self, record: &ReconcileOperationRecord) -> Result<i64, ReconcileStoreError> {
        let owned = record.clone();
        let updated = self
            .run(move |tx| {
                let owned = owned;
                Box::pin(async move { save(tx, &owned).await })
            })
            .await?;
        if !updated {
            return Err(ReconcileStoreError::Conflict(format!(
                "operation {} revision {} was changed by another writer",
                record.operation_id, record.revision
            )));
        }
        Ok(record.revision + 1)
    }

    async fn get(
        &self,
        operation_id: &str,
    ) -> Result<Option<ReconcileOperationRecord>, ReconcileStoreError> {
        let owned = operation_id.to_string();
        self.run(move |tx| {
            let owned = owned;
            Box::pin(async move { get(tx, &owned).await })
        })
        .await
    }

    async fn running(&self) -> Result<Vec<ReconcileOperationRecord>, ReconcileStoreError> {
        self.run(move |tx| Box::pin(running(tx))).await
    }

    async fn touch(&self, operation_id: &str) -> Result<(), ReconcileStoreError> {
        let now = micros(Utc::now());
        let owned = operation_id.to_string();
        self.run(move |tx| {
            let owned = owned;
            Box::pin(async move {
                // 没更新到行说明记录已不在运行，心跳到此为止，不是错误。
                toasty::sql::statement(
                    "UPDATE sandbox_reconcile_operations SET updated_at_us=$1 WHERE operation_id=$2 AND status='running'",
                )
                .bind(now)
                .bind(&owned)
                .exec(tx)
                .await
                .map_err(unavailable)?;
                Ok(())
            })
        })
        .await
    }

    async fn prune(&self, older_than: DateTime<Utc>) -> Result<u64, ReconcileStoreError> {
        self.run(move |tx| {
            Box::pin(async move {
                let count = toasty::sql::statement(
                    "DELETE FROM sandbox_reconcile_operations WHERE status<>'running' AND updated_at_us<$1",
                )
                .bind(micros(older_than))
                .exec(tx)
                .await
                .map_err(unavailable)?;
                Ok(count)
            })
        })
        .await
    }
}

impl super::PgStore {
    /// 镜像追平的操作记录。和注册表共用同一个库连接。
    pub fn reconcile_store(self: &Arc<Self>) -> Arc<dyn ReconcileOperationStore> {
        Arc::new(PgReconcileStore::new(self.database.clone()))
    }
}
