//! 沙箱镜像追平（`/computer/pod/restart-all`）的引擎侧：任务在跑的判定、
//! 互斥准入。编排在 http-server 的 `restart_all`。
//!
//! 运行时无关：K8s 和 Docker Compose 走同一段。差别都在运行时的清单实现里。

pub mod busy;

use std::sync::Arc;
use std::time::Duration;

use rcoder_storage::{WorkloadAdmissionGuard, WorkloadAdmissionMode, WorkloadKey};
use shared_types::{ReconcileOperationStore, ServiceType};
use tokio::time::Instant;

/// 追平执行占用的准入键。它不对应任何真实沙箱，只是借工作负载准入的
/// PG 会话锁做集群级互斥：rcoder 退出锁自动释放。
pub const RECONCILE_ADMISSION_NAME: &str = "rcoder-restart-all";
/// 锁被别人持有时等这么久就放弃，调用方据此返回 409。
pub const RECONCILE_ADMISSION_WAIT: Duration = Duration::from_secs(2);

impl crate::app_state::AppState {
    /// 操作记录。PG 后端持久化；内存后端放在本进程里，随进程消失。
    pub fn reconcile_store(&self) -> Option<&Arc<dyn ReconcileOperationStore>> {
        self.reconcile_store.as_ref()
    }

    /// 拿追平的互斥准入，最多等 [`RECONCILE_ADMISSION_WAIT`]。拿不到时带着原因返回：
    /// 调用方据此区分"别的追平正在执行"和"准入本身不可用"。
    pub async fn acquire_reconcile_admission(&self) -> Result<WorkloadAdmissionGuard, String> {
        let key = WorkloadKey::new(
            &self.runtime().agent_workload_namespace(),
            ServiceType::ComputerAgentRunner,
            RECONCILE_ADMISSION_NAME,
        )
        .map_err(|error| error.to_string())?;
        self.projects
            .acquire_workload_admission(
                key,
                WorkloadAdmissionMode::Exclusive,
                Instant::now() + RECONCILE_ADMISSION_WAIT,
            )
            .await
            .map_err(|error| error.to_string())
    }
}

impl crate::app_state::AppState {
    /// 这个沙箱的独占准入现在能不能马上拿到。拿不到说明别的操作正持有它，
    /// 追平不动它；错误原文一起返回，原因可查。
    pub async fn agent_admission_is_free(
        &self,
        identifier: &str,
        service_type: &ServiceType,
        wait: Duration,
    ) -> Result<(), String> {
        let name = self
            .runtime()
            .agent_workload_name(identifier, service_type)
            .map_err(|error| error.to_string())?;
        let key = WorkloadKey::new(
            &self.runtime().agent_workload_namespace(),
            *service_type,
            &name,
        )
        .map_err(|error| error.to_string())?;
        let guard = self
            .projects
            .acquire_workload_admission(
                key,
                WorkloadAdmissionMode::Exclusive,
                Instant::now() + wait,
            )
            .await
            .map_err(|error| error.to_string())?;
        // 拿到就放：真正的重启路径会自己再拿一次，并在持有期间复核现场。
        drop(guard);
        Ok(())
    }
}
