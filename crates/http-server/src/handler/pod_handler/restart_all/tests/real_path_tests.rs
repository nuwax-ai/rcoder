//! 走真实重启路径（停旧建新）的端到端用例。新建前 rcoder 会在 `/app` 下准备用户目录，
//! 只能在有可写 `/app` 的 Linux 环境里跑。
#![cfg(target_os = "linux")]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use container_runtime_api::{
    AgentResourceIdentity, AgentResourceKind, AgentStopOutcome, AgentStopSnapshot,
    ContainerCreateParams, ContainerRuntimeResult, DeploymentStatus, ManagedWorkload,
    RuntimeContainerInfo, UserAppDeploymentRuntime, WorkspaceRuntime,
};
use shared_types::{ContainerBasicInfo, ServiceResourceLimits, ServiceType};

use super::*;

/// 走真实重启路径（停旧建新）的端到端用例。新建前 rcoder 会在 `/app` 下准备用户目录，
/// 只能在有可写 `/app` 的 Linux 环境里跑。
struct RealPathRuntime {
    inventory: Arc<InventoryRuntime>,
    current: Mutex<Option<ContainerBasicInfo>>,
    created_limits: Mutex<Vec<Option<ServiceResourceLimits>>>,
}

#[async_trait]
impl AgentContainerRuntime for RealPathRuntime {
    async fn list_agent_workloads(&self) -> ContainerRuntimeResult<Vec<ManagedWorkload>> {
        self.inventory.list()
    }
    fn verify_preserved_limits(
        &self,
        _workload: &ManagedWorkload,
        resolved: &ServiceResourceLimits,
    ) -> Result<(), String> {
        self.inventory.verify(resolved)
    }
    fn agent_workload_name(
        &self,
        identifier: &str,
        _: &ServiceType,
    ) -> ContainerRuntimeResult<String> {
        Ok(format!("owned-{identifier}"))
    }
    async fn capture_agent_stop(
        &self,
        identifier: &str,
        service_type: &ServiceType,
    ) -> ContainerRuntimeResult<AgentStopSnapshot> {
        Ok(AgentStopSnapshot {
            app_id_hint: None,
            namespace: None,
            identifier: identifier.into(),
            service_type: *service_type,
            controller: None,
            pods: vec![],
            services: vec![],
            replicas: None,
            compute_data_protection: None,
            endpoint: None,
            container: self
                .current
                .lock()
                .unwrap()
                .as_ref()
                .map(|basic| AgentResourceIdentity {
                    kind: AgentResourceKind::Container,
                    name: basic.container_name.clone(),
                    uid: basic.container_id.clone(),
                    resource_version: None,
                    created_at: Some(basic.created_at),
                    owner_uid: None,
                }),
        })
    }
    async fn refresh_agent_retirement_fence(
        &self,
        snapshot: &AgentStopSnapshot,
    ) -> ContainerRuntimeResult<AgentStopSnapshot> {
        Ok(snapshot.clone())
    }
    async fn stop_captured_agent(
        &self,
        snapshot: &AgentStopSnapshot,
    ) -> ContainerRuntimeResult<AgentStopOutcome> {
        assert_eq!(snapshot.identifier, USER);
        *self.current.lock().unwrap() = None;
        Ok(AgentStopOutcome::Complete)
    }
    async fn create_container(
        &self,
        params: ContainerCreateParams,
    ) -> ContainerRuntimeResult<ContainerBasicInfo> {
        self.created_limits
            .lock()
            .unwrap()
            .push(params.resource_limits.clone());
        let created = ContainerBasicInfo {
            container_id: "fresh-physical".into(),
            container_name: format!("owned-{}", params.user_id.clone().unwrap_or_default()),
            container_ip: "127.0.0.1".into(),
            internal_port: shared_types::GRPC_DEFAULT_PORT,
            external_port: 0,
            project_id: "proj-1".into(),
            status: "Running".into(),
            created_at: chrono::Utc::now(),
            service_url: "http://127.0.0.1:50051".into(),
            workload_uid: None,
        };
        *self.current.lock().unwrap() = Some(created.clone());
        // 与集群一致：按当前模板重建，requests 走平台策略。
        if let Some(workload) = self
            .inventory
            .lock()
            .iter_mut()
            .find(|workload| workload.identifier == USER)
        {
            workload.image = workload.desired_image.clone();
            workload.requests = [("memory".to_string(), "1Gi".to_string())]
                .into_iter()
                .collect();
        }
        Ok(created)
    }
    async fn get_container_info(
        &self,
        _: &str,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        Ok(self.current.lock().unwrap().clone())
    }
    async fn find_container(
        &self,
        _: &str,
        _: &ServiceType,
    ) -> ContainerRuntimeResult<Option<RuntimeContainerInfo>> {
        Ok(None)
    }
    async fn stop_container(&self, _: &str) -> ContainerRuntimeResult<()> {
        panic!("logical-name stop must never be used")
    }
    async fn is_container_running(&self, _: &str) -> ContainerRuntimeResult<bool> {
        Ok(self.current.lock().unwrap().is_some())
    }
    async fn list_containers(&self) -> ContainerRuntimeResult<Vec<RuntimeContainerInfo>> {
        Ok(vec![])
    }
    async fn cleanup_all(&self) -> ContainerRuntimeResult<()> {
        panic!("global cleanup is forbidden")
    }
    async fn health_check(&self) -> ContainerRuntimeResult<()> {
        Ok(())
    }
}

#[async_trait]
impl WorkspaceRuntime for RealPathRuntime {}

#[async_trait]
impl UserAppDeploymentRuntime for RealPathRuntime {
    async fn list_deployments(&self) -> ContainerRuntimeResult<Vec<DeploymentStatus>> {
        Ok(vec![])
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_real_restart_path_creates_the_container_with_the_preserved_limits() {
    use shared_types::ProjectAndContainerInfo;

    let fixture = crate::handler::userapp_agent_target::test_support::Fixture::new().await;
    let runtime = Arc::new(RealPathRuntime {
        inventory: InventoryRuntime::new(vec![drifted_computer(USER, "2026-11-01T00:00:00Z")]),
        current: Mutex::new(None),
        created_limits: Mutex::new(Vec::new()),
    });
    let mut state = (*fixture.state).clone();
    state.runtime = runtime.clone();
    let state = Arc::new(state);
    drop(fixture);
    let mut record = ProjectAndContainerInfo::new("proj-1".into());
    record.set_user_id(Some(USER.into()));
    record.set_service_type(Some(ServiceType::ComputerAgentRunner));
    state
        .insert_project("proj-1".into(), Arc::new(record))
        .unwrap();

    let (status, body) = call(
        state,
        Request::post("/restart-all")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"dry_run": false}"#))
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], true, "{body}");
    let item = &body["data"]["items"][0];
    assert_eq!(item["action"], execute::ACTION_RESTART, "{body}");
    assert_eq!(
        item["result"]["status"], "ok",
        "{}",
        item["result"]["message"]
    );
    assert_eq!(item["result"]["spec_preserved"], true, "{body}");
    let created = runtime.created_limits.lock().unwrap().clone();
    assert_eq!(created.len(), 1, "exactly one creation");
    let limits = created[0].as_ref().expect("the creation carries limits");
    assert_eq!(limits.cpu, Some(2.0));
    assert_eq!(limits.memory, Some(8.0 * 1024.0 * 1024.0 * 1024.0));
    assert_eq!(limits.ephemeral_storage_limit.as_deref(), Some("10Gi"));
    assert!(runtime.current.lock().unwrap().is_some());
}
