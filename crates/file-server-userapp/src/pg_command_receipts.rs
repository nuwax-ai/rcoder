//! 容器内 PG 写命令回执。只保存命令身份与终态，不保存 SQL/凭据。
//!
//! 回执按容器进程代次隔离：容器重启后 instance_id 改变，旧 worker 不可能继续存活。
//! 锁只覆盖同步 map 操作，任何 await 都不会发生在持锁期间。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use shared_types::pg_command::{PgCommandReceipt, PgCommandReceiptState};

const RETENTION_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Clone)]
pub(crate) struct PgCommandReceiptStore {
    inner: Arc<Mutex<HashMap<String, PgCommandReceipt>>>,
    instance_id: Arc<str>,
}

impl PgCommandReceiptStore {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            instance_id: Arc::from(uuid::Uuid::new_v4().to_string()),
        }
    }

    pub(crate) fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub(crate) fn begin(&self, command_id: String) {
        let now = chrono::Utc::now().timestamp_millis();
        let mut guard = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        guard.retain(|_, receipt| receipt.started_at_unix_ms >= now - RETENTION_MS);
        guard.insert(
            command_id.clone(),
            PgCommandReceipt {
                command_id,
                instance_id: self.instance_id.to_string(),
                state: PgCommandReceiptState::Running,
                started_at_unix_ms: now,
                finished_at_unix_ms: None,
                exit_code: None,
                stderr: None,
            },
        );
    }

    pub(crate) fn finish(
        &self,
        command_id: &str,
        state: PgCommandReceiptState,
        exit_code: Option<i64>,
        stderr: Option<String>,
    ) {
        let mut guard = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(receipt) = guard.get_mut(command_id) {
            receipt.state = state;
            receipt.finished_at_unix_ms = Some(chrono::Utc::now().timestamp_millis());
            receipt.exit_code = exit_code;
            receipt.stderr = stderr;
        }
    }

    pub(crate) fn get(&self, command_id: &str) -> Option<PgCommandReceipt> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(command_id)
            .cloned()
    }
}
