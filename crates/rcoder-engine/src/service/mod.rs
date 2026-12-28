//! 服务模块
//!
//! 提供容器管理功能
//!
//! ## 模块说明
//! - `container_manager`: RCoder 模式的容器管理（project_id -> 容器）
//! - `computer_container_manager`: ComputerAgentRunner 模式的容器管理（user_id -> 容器）
//! - `container_status_checker`: 容器状态检查器（定期查询容器状态，防止误杀）
//! - `container_sync`: 容器状态同步任务（定期同步 Docker 容器状态到内存缓存）
//! - `resource_limits`: 容器资源限额的统一解析（所有创建入口与转发层唤醒共用的单一真源）
//! - `workspace_disk`: 资源接口里工作区磁盘字段（`disk`）的来源与分派

pub mod computer_container_manager;
pub mod computer_wake;
pub mod container_manager;
pub mod container_status_checker;
pub mod container_sync;
pub mod resource_limits;
#[cfg(feature = "kubernetes")]
mod warm_backoff;
pub mod workspace_disk;

#[cfg(test)]
mod container_admission_tests;

pub use computer_container_manager::ComputerContainerManager;
// 以下 re-export 供 binary (main.rs) 使用；lib 内部不直接引用，故抑制 unused_imports
#[allow(unused_imports)]
pub use container_status_checker::{ContainerStatusCheckerConfig, start_container_status_checker};
#[allow(unused_imports)]
pub use container_sync::{ContainerSyncConfig, start_container_sync_task};
#[cfg(feature = "kubernetes")]
pub mod opensandbox;
#[cfg(feature = "kubernetes")]
pub mod sandbox_token_cipher;

#[cfg(all(test, feature = "kubernetes"))]
pub(crate) mod test_support {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use shared_types::sandbox::WarmPoolOwnership;

    /// 所有权固定不变：普通的用例都用"我是 owner"。
    #[derive(Debug, Clone, Copy)]
    pub(crate) struct FixedWarmPoolOwnership(pub bool);

    #[async_trait::async_trait]
    impl WarmPoolOwnership for FixedWarmPoolOwnership {
        fn is_owner(&self) -> bool {
            self.0
        }
    }

    /// 所有权可以在运行中切换；另外记下 `release()` 被调过几次。
    #[derive(Debug, Default)]
    pub(crate) struct MutableWarmPoolOwnership {
        owner: AtomicBool,
        releases: AtomicUsize,
    }

    impl MutableWarmPoolOwnership {
        pub(crate) fn set(&self, owner: bool) {
            self.owner.store(owner, Ordering::Release);
        }

        pub(crate) fn releases(&self) -> usize {
            self.releases.load(Ordering::Acquire)
        }
    }

    #[async_trait::async_trait]
    impl WarmPoolOwnership for MutableWarmPoolOwnership {
        fn is_owner(&self) -> bool {
            self.owner.load(Ordering::Acquire)
        }

        async fn release(&self) -> Result<(), String> {
            self.releases.fetch_add(1, Ordering::AcqRel);
            // 真实的锁一放开就不再是 owner 了。
            self.owner.store(false, Ordering::Release);
            Ok(())
        }
    }
}
