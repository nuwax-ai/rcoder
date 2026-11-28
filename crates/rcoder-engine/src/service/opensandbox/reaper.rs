//! 回收器与重启恢复。
//!
//! 回收器每一轮收敛三类实例，一轮之内走到终态：
//! - Running 且已到期 → 撤销、删 Pod、置 Terminated；
//! - Pending 且过了创建预算 → 撤销并记下原因（创建方中途死掉，或预算内没走完），落 Failed；
//! - Stopping → 删 Pod，然后终态化。
//!
//! 前两类都走 CAS：并发续期 / 销毁改了版本号就放弃，不误杀刚续上的实例。

use std::sync::Arc;
use std::time::Duration;

use shared_types::sandbox::{
    OpensandboxInstanceRecord, OpensandboxInstanceState, SandboxStoreError,
};

use super::{OpensandboxManager, now_us};

/// 创建预算耗尽后仍然停在 Pending 的实例，行上留这句原因。
const OVERDUE_CREATE_REASON: &str = "creation exceeded its budget";
/// 进程在创建途中重启，实例再也没人推进。
const INTERRUPTED_CREATE_REASON: &str = "creation interrupted by a restart";
/// 运行中的实例丢了 Pod（节点故障、被驱逐）：到不了期就没了，按失败收尾。
const POD_GONE_REASON: &str = "pod is no longer running";

impl OpensandboxManager {
    /// 一轮收敛。回收循环与用例都调它。
    pub async fn sweep(&self) {
        let records = match self.store.list_non_terminal().await {
            Ok(records) => records,
            Err(error) => {
                tracing::warn!(error = %error, "opensandbox reaper: 扫描非终态实例失败");
                return;
            }
        };
        let now_us = now_us();
        for record in records {
            match record.desired_state {
                OpensandboxInstanceState::Running
                    if record
                        .expires_at_us
                        .is_some_and(|expires| expires <= now_us) =>
                {
                    self.revoke_as_reaper(&record, None).await;
                }
                OpensandboxInstanceState::Pending if record.create_deadline_us <= now_us => {
                    self.revoke_as_reaper(&record, Some(OVERDUE_CREATE_REASON))
                        .await;
                }
                OpensandboxInstanceState::Stopping => self.finish_stopping(&record).await,
                _ => {}
            }
        }
    }

    /// 撤销成功就接着删 Pod、终态化，不留到下一轮。
    async fn revoke_as_reaper(&self, record: &OpensandboxInstanceRecord, reason: Option<&str>) {
        match self
            .store
            .revoke(&record.sandbox_id, record.instance_revision, reason)
            .await
        {
            Ok(revoked) => {
                tracing::info!(
                    sandbox_id = %record.sandbox_id,
                    reason = reason.unwrap_or("expired"),
                    "opensandbox reaper: 撤销实例"
                );
                self.finish_stopping(&revoked).await;
            }
            // 版本号变了：并发的续期 / 销毁 / 创建收尾已经动过这一行，以它为准。
            Err(SandboxStoreError::Conflict(_)) => {
                tracing::debug!(
                    sandbox_id = %record.sandbox_id,
                    "opensandbox reaper: 实例已被并发操作更新，放弃这一轮"
                );
            }
            Err(error) => {
                tracing::warn!(sandbox_id = %record.sandbox_id, error = %error, "opensandbox reaper: 撤销失败，下一轮重试");
            }
        }
    }

    /// 重启恢复：把非终态的行与集群里的 Pod 对账。
    /// 在 `seed_registry` 之后、回收器启动之前调用。
    pub async fn recover(&self) {
        let records = match self.store.list_non_terminal().await {
            Ok(records) => records,
            Err(error) => {
                tracing::warn!(error = %error, "opensandbox recover: 扫描非终态实例失败");
                return;
            }
        };
        for record in records {
            match record.desired_state {
                // 创建方的请求早随进程没了：按放弃的创建收尾。
                OpensandboxInstanceState::Pending => {
                    tracing::info!(sandbox_id = %record.sandbox_id, "opensandbox recover: 创建中遇到重启，回收实例");
                    if let Ok(revoked) = self
                        .store
                        .revoke(
                            &record.sandbox_id,
                            record.instance_revision,
                            Some(INTERRUPTED_CREATE_REASON),
                        )
                        .await
                    {
                        self.finish_stopping(&revoked).await;
                    }
                }
                OpensandboxInstanceState::Stopping => self.finish_stopping(&record).await,
                OpensandboxInstanceState::Running => {
                    match self.runtime.pod_status(&record.pod_name).await {
                        Ok(Some(status)) if status.phase == "Running" => {}
                        Ok(_) => {
                            tracing::info!(sandbox_id = %record.sandbox_id, "opensandbox recover: 运行中的实例已没有在跑的 Pod，按失败收尾");
                            if let Ok(revoked) = self
                                .store
                                .revoke(
                                    &record.sandbox_id,
                                    record.instance_revision,
                                    Some(POD_GONE_REASON),
                                )
                                .await
                            {
                                self.finish_stopping(&revoked).await;
                            }
                        }
                        // 查不到不等于没了：下次重启再对账，这一轮不动它。
                        Err(error) => {
                            tracing::warn!(sandbox_id = %record.sandbox_id, error = %error, "opensandbox recover: 查询 Pod 失败，保留实例");
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// 回收循环（tokio 任务体）。
    pub async fn run_reaper(
        self: Arc<Self>,
        mut shutdown: tokio::sync::broadcast::Receiver<()>,
        interval_seconds: u64,
    ) {
        let mut ticker = tokio::time::interval(Duration::from_secs(interval_seconds.max(1)));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticker.tick() => {}
                _ = shutdown.recv() => break,
            }
            self.sweep().await;
        }
        tracing::info!("opensandbox reaper stopped");
    }
}
