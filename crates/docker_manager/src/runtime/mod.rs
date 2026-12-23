//! Runtime abstraction module
//!
//! This module provides container runtime abstraction to support both
//! Docker and Kubernetes backends.

pub(crate) mod builder_completion;
mod builder_creation_receipt;
mod docker_agent_retirement;
mod docker_agent_stop;
mod docker_app_configuration;
pub(crate) mod docker_app_create;
pub(crate) mod docker_app_mounts;
mod docker_app_restart;
pub(crate) mod docker_app_runtime;
mod docker_builder_control;
mod docker_builder_restart;
mod docker_compute_receipt;

/// prod 应用换镜像重建经假 daemon
#[cfg(test)]
mod docker_app_recreate_tests;
/// 测试用的假 Docker daemon
#[cfg(test)]
pub(crate) mod fake_daemon;
/// 测试用的假 K8s API 与运行时夹具
#[cfg(all(test, feature = "kubernetes", feature = "deploy-host"))]
pub(crate) mod fake_kube_api;

pub(crate) mod docker_disk_usage;
mod docker_readiness;
pub mod docker_runtime;
mod docker_workload_inventory;
pub(crate) mod docker_workspace;
mod idle_builder_retirement;
#[cfg(feature = "kubernetes")]
mod k8s_builder_control;
#[cfg(feature = "kubernetes")]
mod k8s_builder_restart;
#[cfg(feature = "kubernetes")]
mod k8s_creation_receipt;
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_native_domain;
pub(crate) mod k8s_runtime_helpers;
pub mod kubernetes_runtime;
pub mod manager;

#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_agent_create;
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_agent_env;
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_agent_pod;
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_agent_query;
#[cfg(feature = "kubernetes")]
mod k8s_agent_replacement;
#[cfg(feature = "kubernetes")]
mod k8s_agent_retirement;
#[cfg(feature = "kubernetes")]
mod k8s_app_adoption;
#[cfg(feature = "kubernetes")]
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_app_create;
#[cfg(feature = "kubernetes")]
mod k8s_app_deletion;
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_app_expose;
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_app_helpers;
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_app_lifecycle;
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_app_observation;
#[cfg(feature = "kubernetes")]
mod k8s_app_operation;
#[cfg(feature = "kubernetes")]
mod k8s_app_pod;
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_app_query;
#[cfg(feature = "kubernetes")]
mod k8s_app_restart;
#[cfg(feature = "kubernetes")]
mod k8s_app_status_derive;
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_deployment;
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_event_publisher;
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_observation;
pub(crate) mod k8s_pod;
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_pvc;
#[cfg(feature = "kubernetes")]
mod k8s_readiness;
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_resolution;
#[cfg(feature = "kubernetes")]
pub mod k8s_sandbox;
#[cfg(feature = "kubernetes")]
pub mod k8s_sandbox_diagnostics;
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_service;
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_statefulset;
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_translate;
pub(crate) mod k8s_userapp_impl;
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_workload_inventory;
pub(crate) mod observation_cache;

pub use docker_runtime::DockerRuntime;
#[cfg(feature = "kubernetes")]
pub use kubernetes_runtime::KubernetesRuntime;
pub use manager::RuntimeManager;

mod docker_builder_deletion;
#[cfg(feature = "kubernetes")]
mod k8s_builder_deletion;

mod lifecycle_discovery;

#[cfg(feature = "kubernetes")]
mod k8s_default_recovery;
#[cfg(feature = "kubernetes")]
pub(crate) mod k8s_drift_watch;
