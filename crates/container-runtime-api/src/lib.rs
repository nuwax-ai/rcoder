//! Container Runtime API
//!
//! This crate provides the `ContainerRuntime` trait abstraction for different
//! container runtimes (Docker, Kubernetes, etc.).

pub mod agent_retirement;
pub mod container_params;
pub mod error_diagnostic;
pub mod pod_overview;
pub mod readiness;
pub mod runtime_trait;
pub mod types;
pub mod utils;
pub mod workload_inventory;

// re-export（保持外部引用不变：`container_runtime_api::DeploymentStatus` 等）
pub use agent_retirement::*;
pub use container_params::*;
pub use error_diagnostic::*;
pub use pod_overview::*;
pub use readiness::*;
pub use runtime_trait::*;
pub use types::*;
pub use utils::*;
pub use workload_inventory::*;
