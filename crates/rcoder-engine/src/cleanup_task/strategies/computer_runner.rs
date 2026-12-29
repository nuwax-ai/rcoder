//! ComputerAgentRunner 清理策略
//!
//! ComputerAgentRunner 模式: 1容器 = N项目，需要引用计数检查
//!
//! 核心修复：只有当容器的所有项目都闲置时才销毁容器

use super::{CleanupContext, CleanupStrategy, DestroyReason, ProjectInfo};
use anyhow::Result;
use async_trait::async_trait;
use chrono::Utc;
// 存储契约 trait：state.projects（ProjectStoreBackend 枚举）上的方法经此解析
use shared_types::ProjectAndContainerInfo;
use shared_types::ProjectStore as _;
use std::sync::Arc;
use tracing::info;

/// ComputerAgentRunner 清理策略
///
/// 在 ComputerAgentRunner 模式中，一个用户对应一个容器
/// 该容器可能被多个 project_id 共享
///
/// 清理时需要检查：
/// 1. 获取 user_id
/// 2. 查询该用户的所有项目
/// 3. 检查是否还有其他活跃项目
/// 4. 只有所有项目都闲置时才销毁容器
pub struct ComputerRunnerStrategy;

#[async_trait]
impl CleanupStrategy for ComputerRunnerStrategy {
    async fn should_destroy_container(
        &self,
        project_id: &str,
        context: &CleanupContext,
    ) -> Result<Option<DestroyReason>> {
        // 获取当前项目身份（user_id + pod_id 限定同一逻辑工作负载；同用户的独立
        // pod_id 共享容器是另一个容器，不能互相延长保留期）
        let current = context
            .state
            .get_project(project_id)
            .ok_or_else(|| anyhow::anyhow!("Failed to get project: {}", project_id))?;
        let user_id = current
            .user_id()
            .map(|s| s.to_string())
            .ok_or_else(|| anyhow::anyhow!("Failed to get user_id: {}", project_id))?;

        // 查询该用户同一工作负载（相同 pod_id）的 Computer 项目
        let related_projects: Vec<_> = context
            .state
            .projects
            .find_projects_by_user_id(&user_id, &shared_types::ServiceType::ComputerAgentRunner)
            .into_iter()
            .filter(|p| p.pod_id() == current.pod_id())
            .collect();

        // 检查是否还有其他活跃项目（排除当前项目）
        let has_active_refs = related_projects
            .iter()
            .any(|p| p.project_id() != project_id && is_project_active(p, &context.config));

        if has_active_refs {
            // 还有其他活跃项目，不销毁容器
            info!(
                "🛡️ [cleanup] 容器还被其他项目使用，只删除项目记录: project_id={}, user_id={}",
                project_id, user_id
            );
            return Ok(None);
        }

        // 长期闲置销毁必须等**所有**同工作负载关联项目都超过 long_idle_timeout：
        // 否则一个更早闲置的项目（如仅文件访问产生的内部唤醒登记）先到长期阈值时，
        // 会把仍有较新活动的同一容器提前销毁——另一个项目只是超过了 idle_timeout，
        // 远未到长期闲置阈值。
        let now = Utc::now();
        let long_idle_secs = context.config.long_idle_timeout.as_secs() as i64;
        let has_retained_refs = related_projects.iter().any(|p| {
            p.project_id() != project_id && (now - p.last_activity()).num_seconds() < long_idle_secs
        });
        if has_retained_refs {
            info!(
                "🛡️ [cleanup] 容器仍有未达长期闲置阈值的关联项目，保留容器: project_id={}, user_id={}, long_idle={}s",
                project_id, user_id, long_idle_secs
            );
            return Ok(None);
        }

        // 所有项目都闲置，计算最大闲置时间
        let max_idle_duration = related_projects
            .iter()
            .map(|p| (now - p.last_activity()).num_seconds())
            .max()
            .unwrap_or(0);

        let timeout_secs = context.config.idle_timeout.as_secs();

        info!(
            "🔥 [cleanup] 容器所有项目都已闲置，可以销毁: project_id={}, user_id={}",
            project_id, user_id
        );

        Ok(Some(DestroyReason::IdleTimeout {
            idle_duration_secs: max_idle_duration,
            timeout_secs,
        }))
    }

    fn get_container_identifier(&self, project_info: &ProjectInfo) -> Result<String> {
        // Computer 族：pod_id 共享容器用 pod_id，否则用户级容器用 user_id
        project_info
            .pod_id
            .clone()
            .or_else(|| project_info.user_id.clone())
            .ok_or_else(|| anyhow::anyhow!("user_id or pod_id is missing"))
    }
}

/// 判断项目是否活跃
///
/// 使用 idle_timeout 作为判断标准：如果项目的闲置时间小于 idle_timeout，
/// 则认为项目仍然活跃，不应销毁其关联的容器。
/// 这与 scanner 的 idle 判断标准一致，避免出现 scanner 认为项目未超时
/// 但策略却认为项目不活跃的矛盾情况。
pub fn is_project_active(
    project: &Arc<ProjectAndContainerInfo>,
    config: &crate::cleanup_task::config::CleanupConfig,
) -> bool {
    let now = Utc::now();
    let idle_duration = now - project.last_activity();
    idle_duration.num_seconds() < config.idle_timeout.as_secs() as i64
}
