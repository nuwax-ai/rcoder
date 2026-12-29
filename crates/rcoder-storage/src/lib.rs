//! rcoder 存储层 crate：project/session/container 映射的内存实现 + 可选 PG 持久化后端
//!
//! 自 rcoder/src/storage 迁出（M1）。提供：
//! - O(1) 热路径访问（DashMap 分片内存镜像）
//! - 引用计数容器管理（共享容器安全）
//! - 元数据退休与物理计算、连接/路由清理解耦
//! - `pg` feature：PostgreSQL write-behind 持久化 + 启动全量加载（Phase 1 M3）
//!
//! 数据契约（StorageStats / IdleContainerInfo / ProjectStore）统一定义在
//! shared_types（跨 crate 契约单一事实源），本 crate 仅转发导出。
//!
//! 模块组织：
//! - adapter: ProjectAdapter 内存实现（project/session CRUD + ContainerLookup）；
//!   实现细节按职责拆为子模块 adapter/{container_ops,lookup,session_ops,store_impl}.rs
//!   （同类型 extension-impl），tests.rs 为单元测试
//! - backend: ProjectStoreBackend 枚举（静态分发）
//! - config: PostgresConfig（rcoder config.yml `[storage.postgres]` 数据模型）
//! - pg（cfg feature="pg"）: PgStore + writer + 启动加载 + write-behind op 模型
//!   （persist_ops）——feature 门控的代码全部收在本子树

#[cfg(any(feature = "pg", feature = "userapp-turso"))]
mod db;

mod adapter;
mod backend;
pub mod config;
mod memory_reconcile;
mod stop_frame;
mod userapp_agent;
mod workload_admission;

#[cfg(feature = "pg")]
pub mod pg;

pub use adapter::ProjectAdapter;
pub use backend::ProjectStoreBackend;
pub use memory_reconcile::MemoryReconcileStore;
pub use shared_types::{ContainerEntry, IdleContainerInfo, StorageStats};
pub use stop_frame::ProjectStopFrame;
pub use workload_admission::{
    AdmissionVerifyError, WorkloadAdmissionGuard, WorkloadAdmissionMode, WorkloadKey,
    WorkloadRegistrationFrame,
};

#[cfg(any(feature = "pg", feature = "userapp-turso"))]
pub mod userapp_lifecycle;

// Custom Page 预览权威注册表（PG 实现；Compose 进程内实现在 preview-coordinator crate）。
#[cfg(feature = "pg")]
pub mod preview_lifecycle;
#[cfg(feature = "pg")]
pub mod warm_pool_ownership;

// OpenSandbox 兼容沙箱的存储（独立的组件与库）。
#[cfg(feature = "pg")]
pub mod opensandbox_store;
