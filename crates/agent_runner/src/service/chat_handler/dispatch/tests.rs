use super::*;
use crate::service::{AGENT_REGISTRY, AgentSessionService, PendingGuard};
use dashmap::DashMap;
use shared_types::ServiceType;
use std::sync::Arc;

fn computer_input(project_id: &str, project_dir: std::path::PathBuf) -> ChatHandlerInput {
    ChatHandlerInput {
        project_id: project_id.to_string(),
        project_dir,
        session_id: None,
        force_new_session: false,
        prompt: "hello".to_string(),
        request_id: "req-dispatch-dir".to_string(),
        attachments: Vec::new(),
        data_source_attachments: Vec::new(),
        model_config: None,
        service_type: ServiceType::ComputerAgentRunner,
        user_id: Some("user_1".to_string()),
        agent_config_override: None,
        system_prompt_override: None,
        user_prompt_template_override: None,
        is_devcomputer: false,
    }
}

/// 单段 work_dir_id（普通 chat，缺省 project_id）在 agent 容器内解析为
/// `{COMPUTER_AGENT_MOUNT_ROOT}/{work_dir_id}`（见 grpc::chat::resolve_project_dir 的
/// `computer_agent_runner_falls_back_to_project_id`）。主容器跳过预创建后，由本阶段
/// create_dir_all 在 agent 容器内兜底建目录，所以跳过主容器侧预创建是安全的。
#[tokio::test]
async fn dispatch_creates_missing_single_segment_project_dir_in_container() {
    let tmp = tempfile::tempdir().unwrap();
    // 临时目录充当容器内挂载根（/home/user）：{root}/{project_id} 即单段 work_dir_id 的结果
    let project_dir = tmp.path().join("proj_1");
    assert!(
        !shared_types::is_absolute_path_like("proj_1"),
        "precondition: single-segment id"
    );
    assert!(
        !project_dir.exists(),
        "precondition: directory deliberately absent like a fresh container volume"
    );

    let input = computer_input("proj_1", project_dir.clone());
    let context = ChatHandlerContext {
        agent_session_service: Arc::new(AgentSessionService::new(
            agent_abstraction::launcher::direct_model_runtime_env_resolver(),
            10,
        )),
        shared_api_key_manager: Arc::new(DashMap::new()),
        project_uuid_map: Arc::new(DashMap::new()),
    };
    let project_id = format!("dispatch-dir-{}", uuid::Uuid::new_v4());
    let preparation = SessionPreparation {
        pending_guard: PendingGuard::new(&AGENT_REGISTRY, &project_id),
        agent_version: None,
        was_reloaded: false,
        resume_session_id: None,
    };

    let agent_request = dispatch_task(
        input,
        &context,
        &project_id,
        &None,
        "req-dispatch-dir",
        &preparation,
    )
    .await
    .unwrap_or_else(|out| panic!("dispatch failed: {:?}", out.error));

    assert!(
        project_dir.is_dir(),
        "dispatch must create the missing project directory inside the agent container"
    );
    assert_eq!(agent_request.prompt_message.project_path, project_dir);
    assert_eq!(agent_request.prompt_message.project_id, project_id);
    assert_eq!(
        agent_request.prompt_message.service_type,
        ServiceType::ComputerAgentRunner
    );
}
