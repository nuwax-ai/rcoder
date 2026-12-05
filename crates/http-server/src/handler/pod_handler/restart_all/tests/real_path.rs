//! 走真实重启路径（停旧建新）的运行时替身：停旧按捕获到的身份做，建新记下收到的资源限制。
//!
//! 走到"建新"的用例要有可写的 `/app`（新建前 rcoder 会在 `/app` 下准备用户目录），只能在 Linux 上跑
//! （见 `real_path_tests`）。在独占准入之下的复核处就叫停的用例走不到那一步，各个平台都能跑
//! （见 `review_path_tests`）。

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use container_runtime_api::{
    AgentContainerRuntime, AgentResourceIdentity, AgentResourceKind, AgentStopOutcome,
    AgentStopSnapshot, ContainerCreateParams, ContainerRuntimeResult, DeploymentStatus,
    ManagedWorkload, RuntimeContainerInfo, UserAppDeploymentRuntime, WorkspaceRuntime,
};
use shared_types::{ContainerBasicInfo, ServiceResourceLimits, ServiceType};

use super::{InventoryRuntime, USER, drifted_computer};
use crate::app_state::AppState;

/// 一个走真实重启路径的夹具。
pub(super) struct RealPathFixture {
    pub state: Arc<AppState>,
    pub runtime: Arc<RealPathRuntime>,
    pub inventory: Arc<InventoryRuntime>,
}

/// 清单里只有 `USER` 的一个漂移的 computer 工作负载，项目登记已建好。
pub(super) async fn real_path_fixture() -> RealPathFixture {
    let fixture = crate::handler::userapp_agent_target::test_support::Fixture::new().await;
    let inventory = InventoryRuntime::new(vec![drifted_computer(USER, "2026-11-01T00:00:00Z")]);
    let runtime = Arc::new(RealPathRuntime::new(inventory.clone()));
    let mut state = (*fixture.state).clone();
    state.runtime = runtime.clone();
    let state = Arc::new(state);
    drop(fixture);
    let mut record = shared_types::ProjectAndContainerInfo::new("proj-1".into());
    record.set_user_id(Some(USER.into()));
    record.set_service_type(Some(ServiceType::ComputerAgentRunner));
    state
        .insert_project("proj-1".into(), Arc::new(record))
        .unwrap();
    RealPathFixture {
        state,
        runtime,
        inventory,
    }
}

pub(super) struct RealPathRuntime {
    inventory: Arc<InventoryRuntime>,
    current: Mutex<Option<ContainerBasicInfo>>,
    created_limits: Mutex<Vec<Option<ServiceResourceLimits>>>,
    /// 停旧实例被调用了几次。
    stops: AtomicUsize,
}

impl RealPathRuntime {
    pub fn new(inventory: Arc<InventoryRuntime>) -> Self {
        Self {
            inventory,
            current: Mutex::new(None),
            created_limits: Mutex::new(Vec::new()),
            stops: AtomicUsize::new(0),
        }
    }

    /// 停旧实例被调用了几次。
    pub fn stops(&self) -> usize {
        self.stops.load(Ordering::SeqCst)
    }

    /// 建新时收到的资源限制，按先后次序。
    pub fn created_limits(&self) -> Vec<Option<ServiceResourceLimits>> {
        self.created_limits.lock().unwrap().clone()
    }

    /// 此刻登记的实例。
    pub fn current(&self) -> Option<ContainerBasicInfo> {
        self.current.lock().unwrap().clone()
    }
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
        self.stops.fetch_add(1, Ordering::SeqCst);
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
