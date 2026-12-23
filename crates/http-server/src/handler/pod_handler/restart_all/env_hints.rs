//! 盘点时的环境变量差异提示。只对三类 StatefulSet 沙箱做；比较失败只记日志，不影响盘点。

use container_runtime_api::{ContainerCreateParams, ManagedWorkload};
use shared_types::ServiceType;

use super::plan;
use crate::app_state::AppState;

/// 重建期望模板要用的创建参数，和创建沙箱时用的同一套来源。
fn creation_params(workload: &ManagedWorkload) -> Option<ContainerCreateParams> {
    match workload.service_type {
        // 生产实例的模板来自建应用时的请求，不走 agent 的构造函数。
        ServiceType::Userapp => None,
        ServiceType::UserappBuilder => Some(
            ContainerCreateParams::builder()
                .project_id(workload.identifier.clone())
                .builder_app_id(workload.identifier.clone())
                .service_type(ServiceType::UserappBuilder)
                .build(),
        ),
        ServiceType::ComputerAgentRunner
        | ServiceType::ComputerNormalProject
        | ServiceType::WebAgentRunner => {
            let request = plan::restart_request(workload)?;
            let options =
                rcoder_engine::service::computer_container_manager::ContainerCreateOptions {
                    user_id: request.user_id,
                    project_id: request.project_id,
                    resource_limits: None,
                    pod_id: request.pod_id,
                    isolation_type: request.isolation_type,
                    tenant_id: request.tenant_id,
                    space_id: request.space_id,
                    service_type: workload.service_type,
                };
            rcoder_engine::service::ComputerContainerManager::creation_params(&options).ok()
        }
    }
}

pub(super) async fn env_hints(state: &AppState, workload: &ManagedWorkload) -> Vec<String> {
    let Some(params) = creation_params(workload) else {
        return Vec::new();
    };
    match state.runtime().agent_env_drift(workload, &params).await {
        Ok(Some(drift)) => drift.hints(),
        Ok(None) => Vec::new(),
        Err(error) => {
            tracing::warn!(
                name = %workload.name,
                %error,
                "[POD_RESTART_ALL] environment could not be compared; no hints for this workload"
            );
            Vec::new()
        }
    }
}
