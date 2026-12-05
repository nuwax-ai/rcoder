//! 回收器与重启恢复。
//!
//! 回收器每一轮收敛这几类实例，一轮之内走到终态：
//! - Running 且已到期 → 撤销、删 Pod、置 Terminated；
//! - Running 但 Pod 已不在（节点故障、被驱逐或抢占）→ 撤销、置 Failed，不等 TTL；
//! - Pending 且过了创建预算 → 撤销并记下原因（创建方中途死掉，或预算内没走完），落 Failed；
//! - WarmReady 且过了闲置窗口 → 撤销、删 Pod、置 Terminated（没人认领不是失败）；
//! - WarmReady 但不再该保温（模板升了修订号、被拿掉、温池被关掉）→ 同上，不等闲置窗口；
//! - Stopping → 删 Pod，然后终态化。
//!
//! 都走 CAS：并发续期 / 销毁 / 认领改了版本号就放弃，不误杀刚续上的实例。
//! 补池器收"不再该保温"的与超额的实例也走同一个入口
//! （[`Retirement::WarmStale`] / [`Retirement::WarmExcess`]）。
//! 池子里的实例每收掉一个，补池器就被叫醒马上去看水位。

use std::sync::Arc;
use std::time::Duration;

use shared_types::sandbox::{
    OpensandboxInstanceRecord, OpensandboxInstanceState, SandboxStoreError,
};

use super::{OpensandboxManager, now_us, warm};

/// 回收器撤销一个实例的理由。带原因文本的，终态落 Failed 并把原因留在行上；
/// 不带的是正常退役，终态 Terminated。
#[derive(Debug, Clone, Copy)]
pub(super) enum Retirement {
    /// Running 且已到期。
    Expired,
    /// Pending 且过了创建预算：创建方中途死掉，或预算内没走完。
    CreateOverdue,
    /// 进程在创建途中重启，实例再也没人推进。
    CreateInterrupted,
    /// 运行中的实例丢了 Pod（节点故障、被驱逐）：到不了期就没了，按失败收尾。
    PodGone,
    /// 保温实例闲置到期，没人认领。
    WarmIdle,
    /// 保温实例所属的模板修订不再保温（升了修订号、被拿掉、停用，或温池被关掉）。
    WarmStale,
    /// 池子超过了目标数量：滚动发布时并存的两个进程各补各的，补多了。
    WarmExcess,
    /// 保温实例丢了 Pod：拿去认领也用不了。
    WarmPodGone,
}

impl Retirement {
    fn failure_reason(self) -> Option<&'static str> {
        match self {
            Self::Expired | Self::WarmIdle | Self::WarmStale | Self::WarmExcess => None,
            Self::CreateOverdue => Some("creation exceeded its budget"),
            Self::CreateInterrupted => Some("creation interrupted by a restart"),
            Self::PodGone => Some("pod is no longer running"),
            Self::WarmPodGone => Some("warm instance lost its pod"),
        }
    }
}

/// 已经过了的到期时刻（没有到期时间的行不算到期）。
fn is_expired(record: &OpensandboxInstanceRecord, now_us: i64) -> bool {
    record
        .expires_at_us
        .is_some_and(|expires| expires <= now_us)
}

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
            let retirement = match record.desired_state {
                OpensandboxInstanceState::Running if is_expired(&record, now_us) => {
                    Some(Retirement::Expired)
                }
                OpensandboxInstanceState::Pending if record.create_deadline_us <= now_us => {
                    Some(Retirement::CreateOverdue)
                }
                OpensandboxInstanceState::WarmReady if is_expired(&record, now_us) => {
                    Some(Retirement::WarmIdle)
                }
                // 不再该保温的（模板升了修订号、被拿掉、温池被关掉）：不等闲置窗口。
                // 这道判定依赖本进程配置，只有池子 owner 才能做；非 owner 仍走下面的 Pod 存活检查。
                OpensandboxInstanceState::WarmReady
                    if self.warm_pool_ownership.is_owner() && !self.warm.keeps(&record) =>
                {
                    Some(Retirement::WarmStale)
                }
                // 还没到期、仍该保温：确认 Pod 还活着。低优先级温池实例可能被 rcoder 或
                // 用户沙箱抢占；行不会自己消失，不清理的话水位被僵尸行占住、池子补不回来。
                OpensandboxInstanceState::WarmReady => {
                    match self.runtime.pod_status(&record.pod_name).await {
                        Ok(Some(status)) if status.phase == "Running" => None,
                        Ok(_) => Some(Retirement::WarmPodGone),
                        Err(error) => {
                            // 查不到不等于没了：API 抖动时保留，下一轮再判。
                            tracing::warn!(
                                sandbox_id = %record.sandbox_id,
                                error = %error,
                                "opensandbox reaper: 查询温池 Pod 失败，保留实例"
                            );
                            None
                        }
                    }
                }
                // 还没到期：确认 Pod 还活着。节点故障、被驱逐或抢占之后行不会自己消失，
                // 不收的话租户在 TTL 内一直看到 Running，数据面却全是 401。
                OpensandboxInstanceState::Running => {
                    match self.runtime.pod_status(&record.pod_name).await {
                        Ok(Some(status)) if status.phase == "Running" => None,
                        Ok(_) => Some(Retirement::PodGone),
                        Err(error) => {
                            // 查不到不等于没了：API 抖动时保留，下一轮再判。
                            tracing::warn!(
                                sandbox_id = %record.sandbox_id,
                                error = %error,
                                "opensandbox reaper: 查询 Pod 失败，保留实例"
                            );
                            None
                        }
                    }
                }
                // 还没到期、还在预算内：这一轮不动。
                OpensandboxInstanceState::Pending => None,
                OpensandboxInstanceState::Stopping => {
                    self.finish_stopping(&record).await;
                    None
                }
                // 扫描只给非终态的行；真出现了也没有可收敛的。
                OpensandboxInstanceState::Terminated | OpensandboxInstanceState::Failed => None,
            };
            if let Some(retirement) = retirement {
                self.revoke_and_finish(&record, retirement).await;
            }
        }
    }

    /// 撤销成功就接着删 Pod、终态化，不留到下一轮。
    pub(super) async fn revoke_and_finish(
        &self,
        record: &OpensandboxInstanceRecord,
        retirement: Retirement,
    ) {
        match self
            .store
            .revoke(
                &record.sandbox_id,
                record.instance_revision,
                retirement.failure_reason(),
            )
            .await
        {
            Ok(revoked) => {
                tracing::info!(
                    sandbox_id = %record.sandbox_id,
                    retirement = ?retirement,
                    "opensandbox: 回收实例"
                );
                self.finish_stopping(&revoked).await;
                // 池子里少了一个（闲置到期、超额、不再保温、在途的被收）：补池器马上看水位。
                // 补池器自己在这一轮里收的也会叫醒自己：多扫一轮，水位不变，没有副作用。
                if record.tenant_id == warm::WARM_POOL_TENANT {
                    self.warm_slot_freed();
                }
            }
            // 版本号变了：并发的续期 / 销毁 / 认领已经动过这一行，以它为准。
            Err(SandboxStoreError::Conflict(_)) => {
                tracing::debug!(
                    sandbox_id = %record.sandbox_id,
                    retirement = ?retirement,
                    "opensandbox: 实例已被并发操作更新，放弃这一次回收"
                );
            }
            Err(error) => {
                tracing::warn!(
                    sandbox_id = %record.sandbox_id,
                    retirement = ?retirement,
                    error = %error,
                    "opensandbox: 撤销失败，下一轮重试"
                );
            }
        }
    }

    /// 实例的 Pod 还在跑吗？`Some(false)` = 确定没了；`None` = 查不到，不算证据。
    async fn pod_is_running(&self, record: &OpensandboxInstanceRecord) -> Option<bool> {
        match self.runtime.pod_status(&record.pod_name).await {
            Ok(status) => Some(status.is_some_and(|status| status.phase == "Running")),
            Err(error) => {
                // 查不到不等于没了：下次重启再对账，这一轮不动它。
                tracing::warn!(
                    sandbox_id = %record.sandbox_id,
                    error = %error,
                    "opensandbox recover: 查询 Pod 失败，保留实例"
                );
                None
            }
        }
    }

    /// 重启恢复：把非终态的行与集群里的 Pod 对账。
    /// 在 `seed_registry` 之后、回收器与补池器启动之前调用。
    pub async fn recover(&self) {
        let records = match self.store.list_non_terminal().await {
            Ok(records) => records,
            Err(error) => {
                tracing::warn!(error = %error, "opensandbox recover: 扫描非终态实例失败");
                return;
            }
        };
        let now_us = now_us();
        for record in records {
            match record.desired_state {
                // 创建方的请求早随进程没了：按放弃的创建收尾。保温途中重启的也一样。
                // 但另一个副本可能正在创建：预算内的 Pending 不能仅因为本进程启动就收掉。
                OpensandboxInstanceState::Pending if record.create_deadline_us <= now_us => {
                    self.revoke_and_finish(&record, Retirement::CreateInterrupted)
                        .await;
                }
                OpensandboxInstanceState::Pending => {}
                OpensandboxInstanceState::Stopping => self.finish_stopping(&record).await,
                OpensandboxInstanceState::Running => {
                    if self.pod_is_running(&record).await == Some(false) {
                        self.revoke_and_finish(&record, Retirement::PodGone).await;
                    }
                }
                // Pod 还在的原样留着，补池器直接接着用；丢了 Pod 的拿去认领也用不了，按失败收尾。
                OpensandboxInstanceState::WarmReady => {
                    if self.pod_is_running(&record).await == Some(false) {
                        self.revoke_and_finish(&record, Retirement::WarmPodGone)
                            .await;
                    }
                }
                OpensandboxInstanceState::Terminated | OpensandboxInstanceState::Failed => {}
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

    /// 补池器（tokio 任务体）。温池没开时只把上一份配置留下的保温实例收走就退出。
    pub async fn run_replenisher(self: Arc<Self>, shutdown: tokio::sync::broadcast::Receiver<()>) {
        warm::run(self, shutdown).await;
    }
}
