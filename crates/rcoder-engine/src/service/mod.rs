//! 服务模块
//!
//! 提供容器管理功能
//!
//! ## 模块说明
//! - `container_manager`: RCoder 模式的容器管理（project_id -> 容器）
//! - `computer_container_manager`: ComputerAgentRunner 模式的容器管理（user_id -> 容器）
//! - `container_status_checker`: 容器状态检查器（定期查询容器状态，防止误杀）
//! - `container_sync`: 容器状态同步任务（定期同步 Docker 容器状态到内存缓存）
//! - `workspace_disk`: 资源接口里工作区磁盘字段（`disk`）的来源与分派

pub mod computer_container_manager;
pub mod container_manager;
pub mod container_status_checker;
pub mod container_sync;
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
pub mod sandbox_manager;
#[cfg(feature = "kubernetes")]
pub mod sandbox_token_cipher;
