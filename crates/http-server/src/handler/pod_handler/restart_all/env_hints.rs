//! 盘点时的环境变量差异提示。只对三类 agent 沙箱做；生产实例的模板来自建应用时的请求，
//! 不走 agent 的构造函数，不比较。
//!
//! 比的是 rcoder 创建容器时注入的那部分（服务配置、身份变量、平台固定项）。镜像自带的
//! 变量和挂载派生的日志目录变量不在期望模板里，不比较。
//!
//! 提示只有键名，不带值：它会进操作记录和日志，平台注入的环境变量里可能有凭据。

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

/// 平台环境变量的差异提示。生产实例没有提示；比较失败带着原因返回，由调用方决定
/// 怎么报——选了"把环境变量差异算进去"时，比不了不能当成"没有差异"。
pub(super) async fn env_hints(
    state: &AppState,
    workload: &ManagedWorkload,
) -> Result<Vec<String>, String> {
    let Some(params) = creation_params(workload) else {
        return Ok(Vec::new());
    };
    match state.runtime().agent_env_drift(workload, &params).await {
        Ok(Some(drift)) => Ok(drift.hints()),
        Ok(None) => Ok(Vec::new()),
        Err(error) => Err(error.to_string()),
    }
}
