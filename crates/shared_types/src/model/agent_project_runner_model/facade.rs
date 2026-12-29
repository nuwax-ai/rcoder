//! 兼容门面（自 agent_project_runner_model 拆出）：ProjectAndContainerInfo 保持
//! 旧 API 形态，内部委托 ProjectState 内核。

use chrono::{DateTime, Utc};
use std::sync::Arc;

use super::super::{AgentStatus, ModelProviderConfig};
use super::container_info::ContainerBasicInfo;
use imbl::HashSet as ImHashSet;

use super::state::{ProjectCoreState, ProjectExtendedFields, ProjectExtendedState, ProjectState};
use crate::{ContainerEntry, ServiceType};

/// 为了向后兼容，保留原有的 ProjectAndContainerInfo 结构
///
/// 内部使用新的 ProjectState，但保持相同的 API 接口
#[derive(Clone)]
pub struct ProjectAndContainerInfo {
    /// 内部状态管理
    pub(super) state: ProjectState,
    persistence: Arc<crate::persistence::ProjectPersistenceIdentity>,
}

impl ProjectAndContainerInfo {
    pub fn persistence_identity(&self) -> &crate::persistence::ProjectPersistenceIdentity {
        &self.persistence
    }

    pub fn set_persistence_identity(
        &mut self,
        identity: crate::persistence::ProjectPersistenceIdentity,
    ) {
        self.persistence = Arc::new(identity);
    }

    pub fn restore_session_identity(&mut self, session_id: &str, generation: String) {
        self.restore_session(session_id);
        Arc::make_mut(&mut self.persistence)
            .sessions
            .insert(session_id.to_string(), generation);
    }

    /// Restore the persisted selection after membership, without marking user
    /// activity. None is meaningful even when older sessions still exist.
    pub fn restore_latest_session(&mut self, session_id: Option<&str>) -> bool {
        if session_id.is_some_and(|id| !self.sessions().contains(id)) {
            return false;
        }
        self.state.update_core(|core| {
            core.latest_session = session_id.map(str::to_owned);
        });
        true
    }

    pub fn new(project_id: String) -> Self {
        Self {
            state: ProjectState::new(project_id),
            persistence: Arc::new(Default::default()),
        }
    }

    /// 从各部分构造（主要用于测试）
    #[allow(dead_code)]
    pub fn from_parts(
        project_id: String,
        user_id: Option<String>,
        pod_id: Option<String>,
        session_id: Option<String>,
        container: Option<ContainerBasicInfo>,
        fields: ProjectExtendedFields,
    ) -> Self {
        let now = Utc::now();
        // 兼容旧签名：session_id 参数被加入 sessions 集合
        let mut sessions = ImHashSet::new();
        if let Some(ref sid) = session_id {
            sessions.insert(sid.clone());
        }
        let core = ProjectCoreState {
            project_id,
            user_id,
            pod_id,
            tenant_id: fields.tenant_id,
            space_id: fields.space_id,
            isolation_type: fields.isolation_type,
            sessions: Arc::new(sessions),
            latest_session: session_id,
            last_activity: fields.last_activity.unwrap_or(now),
            created_at: fields.created_at.unwrap_or(now),
        };
        let mut extended = ProjectExtendedState::new();
        extended.request_id = fields.request_id;
        // 注册表恒存族代表值（构造器旁路 setter，此处显式归一封口——
        // 与 set_service_type 同一约定）
        extended.service_type = fields.service_type.map(|st| st.family_representative());
        let mut info = Self {
            persistence: Arc::new(Default::default()),
            state: ProjectState {
                core: Arc::new(core),
                extended: Arc::new(extended),
            },
        };
        for sid in info.sessions() {
            Arc::make_mut(&mut info.persistence)
                .sessions
                .insert(sid.clone(), uuid::Uuid::new_v4().to_string());
        }
        // container 包装成 Arc<ContainerEntry>（此时 service_type / container_key 已就绪）
        info.set_container(container);
        info
    }

    /// 添加 session（C2 修复核心 API）
    ///
    /// - 不清除其他 session（多 session 并存）
    /// - 更新 latest_session
    /// - 更新 last_activity
    pub fn add_session(&mut self, session_id: impl Into<String>) {
        let session_id = session_id.into();
        Arc::make_mut(&mut self.persistence)
            .sessions
            .entry(session_id.clone())
            .or_insert_with(|| uuid::Uuid::new_v4().to_string());
        self.state.update_core(|core| {
            core.add_session(session_id);
        });
    }

    /// 恢复专用（boot 加载 / sync 重建 / 回源 hydrate）：集合语义同
    /// [`Self::add_session`]，但不触碰 last_activity——恢复动作不代表用户
    /// 活跃，时间戳以持久化行为准（否则重启/回源即把 idle 计时归零）。
    pub fn restore_session(&mut self, session_id: impl Into<String>) {
        let session_id = session_id.into();
        Arc::make_mut(&mut self.persistence)
            .sessions
            .entry(session_id.clone())
            .or_insert_with(|| uuid::Uuid::new_v4().to_string());
        self.state.update_core(|core| {
            core.restore_session(session_id);
        });
    }

    /// 移除指定 session
    ///
    /// 返回 true 表示该 session 之前存在。若移除的是 latest，自动重选。
    pub fn remove_session(&mut self, session_id: &str) -> bool {
        let identity = Arc::make_mut(&mut self.persistence);
        if let Some(generation) = identity.sessions.remove(session_id) {
            identity
                .retired_sessions
                .insert(session_id.to_string(), generation);
        }
        let mut removed = false;
        self.state.update_core(|core| {
            removed = core.remove_session(session_id);
        });
        removed
    }

    /// 返回 sessions 廉价快照
    pub fn sessions(&self) -> ImHashSet<String> {
        self.state.sessions()
    }

    /// 当前活跃 session 数量
    pub fn session_count(&self) -> usize {
        self.state.session_count()
    }

    /// 清空所有 session
    pub fn clear_all_sessions(&mut self) {
        let identity = Arc::make_mut(&mut self.persistence);
        identity
            .retired_sessions
            .extend(std::mem::take(&mut identity.sessions));
        self.state.update_core(|core| {
            core.clear_all_sessions();
        });
    }

    /// 高效更新核心状态（已废弃，转发到 add_session）
    #[deprecated(
        since = "0.0.0",
        note = "use `add_session` instead - 多 session 模型不再覆盖"
    )]
    pub fn update_session(&mut self, session_id: String) {
        self.add_session(session_id);
    }

    /// 高效更新活动时间
    pub fn update_activity(&mut self) {
        self.state.update_core(|core| {
            core.update_activity();
        });
    }

    /// 批量更新扩展状态
    pub fn update_extended_from_request(
        &mut self,
        container: Option<ContainerBasicInfo>,
        model_provider: Option<ModelProviderConfig>,
        request_id: Option<String>,
        service_type: Option<ServiceType>,
    ) {
        // 容器信息包装成 Arc<ContainerEntry>（service_type 用入参或现有值；
        // 入参先归一注册表族代表值——project st 字段写入 update_from_request
        // 前同样归一，与 set_service_type 收口一致）
        let normalized_st = service_type.map(|st| st.family_representative());
        let entry = container.map(|c| {
            let st = normalized_st
                .or(self.service_type())
                .unwrap_or(ServiceType::WebAgentRunner)
                .family_representative();
            let logical_id = self.container_key().to_string();
            Arc::new(ContainerEntry::new(c, st, logical_id))
        });
        self.state.update_extended(|extended| {
            extended.update_from_request(entry, model_provider, request_id, normalized_st);
        });
    }
}

// ========== 为了向后兼容保留的访问器 ==========
impl ProjectAndContainerInfo {
    pub fn project_id(&self) -> &str {
        self.state.project_id()
    }

    /// 获取用户ID（ComputerAgentRunner 模式专用）
    pub fn user_id(&self) -> Option<&str> {
        self.state.core.user_id.as_deref()
    }

    /// 获取 Pod ID（共享容器模式）
    pub fn pod_id(&self) -> Option<&str> {
        self.state.core.pod_id.as_deref()
    }

    /// 获取租户 ID（共享容器隔离下项目所属租户）
    pub fn tenant_id(&self) -> Option<&str> {
        self.state.core.tenant_id.as_deref()
    }

    /// 获取空间 ID（共享容器隔离下项目所属空间）
    pub fn space_id(&self) -> Option<&str> {
        self.state.core.space_id.as_deref()
    }

    /// 获取隔离类型（tenant/space/project）
    pub fn isolation_type(&self) -> Option<&str> {
        self.state.core.isolation_type.as_deref()
    }

    /// 获取容器唯一标识
    ///
    /// 根据 service_type 返回不同的标识符：
    /// - WebAgentRunner 模式：返回 pod_id（如果存在，共享容器），否则返回 project_id
    /// - ComputerAgentRunner 模式：返回 pod_id（共享容器）→ user_id（per-user 容器）→ project_id（兜底）
    ///
    /// ## 重要说明
    ///
    /// `ComputerAgentRunner` 默认用 `user_id`（无 pod_id 时容器由 user_id 确认）；
    /// 若提供 `pod_id`，则多个 user 可共享同一容器（pod_id 作为 container_key，
    /// 与容器创建侧 `agent_container_starter` 的 container_id 选择一致）。
    /// `WebAgentRunner` 用 `pod_id` 或 `project_id`，不使用 `user_id`。
    pub fn container_key(&self) -> &str {
        match self.service_type() {
            Some(ServiceType::ComputerAgentRunner) => self
                .pod_id()
                .or_else(|| self.user_id())
                .unwrap_or_else(|| self.project_id()),
            // WebAgentRunner 或 service_type 未设置：使用 pod_id 或 project_id
            _ => self.pod_id().unwrap_or_else(|| self.project_id()),
        }
    }

    pub fn session_id(&self) -> Option<&str> {
        self.state.session_id()
    }

    /// 返回最新添加的 session_id（与 `session_id()` 等价，语义更明确）
    pub fn latest_session(&self) -> Option<&str> {
        self.state.core.latest_session.as_deref()
    }

    pub fn last_activity(&self) -> DateTime<Utc> {
        self.state.last_activity()
    }

    pub fn created_at(&self) -> DateTime<Utc> {
        self.state.core.created_at
    }

    pub fn model_provider(&self) -> Option<&ModelProviderConfig> {
        self.state.extended.model_provider.as_ref()
    }

    /// 获取共享的容器条目引用（与 `ProjectAdapter.containers[name]` 同一 Arc 实例）。
    /// 需要容器字段值时优先用 `container_info()`（owned clone）。
    pub fn container(&self) -> Option<&Arc<ContainerEntry>> {
        self.state.extended.container.as_ref()
    }

    /// 获取容器信息的 owned 克隆（从共享 ContainerEntry 读出）。
    /// 供只需 container_id / container_ip 等字段值的调用方使用。
    pub fn container_info(&self) -> Option<ContainerBasicInfo> {
        self.container().map(|e| e.info())
    }

    pub fn request_id(&self) -> Option<&str> {
        self.state.extended.request_id.as_deref()
    }

    /// 带类型的内部身份：若这是转发层/编排重建写入的内部文件唤醒登记，返回归属 user_id。
    ///
    /// 必须同时满足：内部键（公共 project_id 命名空间之外）、持久化的类型标记、
    /// 登记归属一致且是用户级 Computer agent。旧 `file-wake-*` 记录没有类型标记，
    /// 返回 None，按普通项目保留（不批量认领/迁移/重命名）。
    pub fn internal_wake_user_id(&self) -> Option<&str> {
        let owner = self
            .request_id()?
            .strip_prefix(crate::INTERNAL_WAKE_RECORD_PREFIX)?;
        if owner.is_empty()
            || self.project_id() != crate::internal_wake_project_id(owner)
            || self.user_id() != Some(owner)
            || self.pod_id().is_some()
            || !matches!(
                self.service_type(),
                Some(ServiceType::ComputerAgentRunner | ServiceType::ComputerNormalProject)
            )
        {
            return None;
        }
        Some(owner)
    }

    /// 是否为可辨识的内部文件唤醒登记（见 [`Self::internal_wake_user_id`]）。
    pub fn is_internal_wake_registration(&self) -> bool {
        self.internal_wake_user_id().is_some()
    }

    /// 写入内部文件唤醒登记的类型标记（持久化在 request_id 槽位）。
    pub fn mark_internal_wake_registration(&mut self, user_id: &str) {
        self.set_request_id(Some(crate::internal_wake_record_marker(user_id)));
    }

    pub fn status(&self) -> Option<&AgentStatus> {
        self.state.extended.status.as_ref()
    }

    pub fn service_type(&self) -> Option<ServiceType> {
        self.state.extended.service_type
    }

    // ========== 可变访问器（会触发写时复制） ==========

    /// 设置 session_id（已废弃，转发到 add_session）
    ///
    /// 历史语义：`set_session_id(Some(x))` 等价"覆盖为 x"。
    /// 新模型下转发为 `add_session(x)` —— **不再清除其他 session**。
    /// 若调用方依赖"覆盖"语义（清除旧 session），应显式调 `clear_all_sessions()` 后再 `add_session`。
    #[deprecated(
        since = "0.0.0",
        note = "use `add_session` instead - 多 session 模型不再覆盖"
    )]
    pub fn set_session_id(&mut self, session_id: Option<String>) {
        if let Some(session_id) = session_id {
            self.add_session(session_id);
        }
    }

    /// 清除所有 session（已废弃，新代码请用 `clear_all_sessions`）
    ///
    /// 历史语义：清除单一 session_id。
    /// 新模型下"清除单一"已不适用，直接清空全部。
    #[deprecated(since = "0.0.0", note = "use `clear_all_sessions` instead")]
    pub fn clear_session_id(&mut self) {
        self.clear_all_sessions();
    }

    /// 设置用户ID（ComputerAgentRunner 模式专用）
    pub fn set_user_id(&mut self, user_id: Option<String>) {
        self.state.update_core(|core| {
            core.user_id = user_id;
        });
    }

    /// 设置项目归属 scope（tenant/space/isolation）。
    ///
    /// 共享容器（tenant/space 隔离）下，终端 cwd 等运行时查询需要按 project_id 反查
    /// 这三个值（见 `ContainerLookup::find_project_scope`）。scope 是 project 创建时
    /// 确定的稳定属性，重复 set 幂等无害。走 `update_core` 写时复制。
    pub fn set_scope(
        &mut self,
        tenant_id: Option<String>,
        space_id: Option<String>,
        isolation_type: Option<String>,
    ) {
        self.state.update_core(|core| {
            core.tenant_id = tenant_id;
            core.space_id = space_id;
            core.isolation_type = isolation_type;
        });
    }

    pub fn set_pod_id(&mut self, pod_id: Option<String>) {
        self.state.update_core(|core| {
            core.pod_id = pod_id;
        });
    }

    pub fn set_model_provider(&mut self, model_provider: Option<ModelProviderConfig>) {
        self.state.update_extended(|extended| {
            extended.model_provider = model_provider;
        });
    }

    /// 设置容器信息（接收裸 ContainerBasicInfo，内部包成 `Arc<ContainerEntry>`）。
    /// Arc 在 insert 时与 `ProjectAdapter.containers[name]` 共享同一实例。
    pub fn set_container(&mut self, container: Option<ContainerBasicInfo>) {
        let entry = container.map(|c| {
            // project 的 st 已在 set_service_type 归一；防御性再归一
            // （project st 可能经反序列化等旁路进入）
            let st = self
                .service_type()
                .unwrap_or(ServiceType::WebAgentRunner)
                .family_representative();
            let logical_id = self.container_key().to_string();
            Arc::new(ContainerEntry::new(c, st, logical_id))
        });
        self.state.update_extended(|extended| {
            extended.container = entry;
        });
    }

    /// 直接设置共享的 `Arc<ContainerEntry>`（insert 在 Occupied/重建场景回写权威 Arc 用）。
    pub fn set_container_arc(&mut self, entry: Option<Arc<ContainerEntry>>) {
        self.state.update_extended(|extended| {
            extended.container = entry;
        });
    }

    pub fn set_request_id(&mut self, request_id: Option<String>) {
        self.state.update_extended(|extended| {
            extended.request_id = request_id;
        });
    }

    pub fn set_status(&mut self, status: Option<AgentStatus>) {
        self.state.update_extended(|extended| {
            extended.status = status;
        });
    }

    pub fn set_service_type(&mut self, service_type: Option<ServiceType>) {
        self.state.update_extended(|extended| {
            if let Some(st) = service_type {
                // 注册表恒存族代表值（物理容器身份；业务本义瞬态传递不落库，
                // 见 ServiceType::family_representative 契约）——所有写入路径
                // （pod ensure/keepalive/restart/chat/session/PG hydrate）经此收口
                extended.service_type = Some(st.family_representative());
            }
        });
    }

    /// 设置时间戳（用于从持久化存储恢复数据）
    ///
    /// 当从持久化存储读取数据时，需要恢复原始的时间戳，
    /// 而不是使用 `new()` 中设置的当前时间。
    ///
    /// # Arguments
    /// * `created_at` - 创建时间
    /// * `last_activity` - 最后活动时间
    pub fn set_timestamps(&mut self, created_at: DateTime<Utc>, last_activity: DateTime<Utc>) {
        self.state.update_core(|core| {
            core.created_at = created_at;
            core.last_activity = last_activity;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_session_set_add_and_latest() {
        let mut info = ProjectAndContainerInfo::new("p1".into());
        assert_eq!(info.session_count(), 0);
        assert!(info.session_id().is_none());
        assert!(info.latest_session().is_none());

        info.add_session("s1");
        assert_eq!(info.session_count(), 1);
        assert_eq!(info.latest_session(), Some("s1"));

        info.add_session("s2");
        assert_eq!(info.session_count(), 2);
        assert_eq!(info.latest_session(), Some("s2"));
        // session_id() 兼容读路径返回 latest
        assert_eq!(info.session_id(), Some("s2"));

        // sessions 快照包含两个
        let snapshot = info.sessions();
        assert!(snapshot.contains("s1"));
        assert!(snapshot.contains("s2"));
    }

    #[test]
    fn test_container_key_by_service_type() {
        // ComputerAgentRunner 无 pod_id：用 user_id（per-user 容器）
        let mut comp = ProjectAndContainerInfo::new("proj-1".into());
        comp.set_service_type(Some(ServiceType::ComputerAgentRunner));
        comp.set_user_id(Some("user-6".into()));
        assert_eq!(comp.container_key(), "user-6");

        // ComputerAgentRunner 有 pod_id：用 pod_id（共享容器，跨 user 复用）
        comp.set_pod_id(Some("pod-shared".into()));
        assert_eq!(comp.container_key(), "pod-shared");

        // WebAgentRunner 无 pod_id：用 project_id
        let mut web = ProjectAndContainerInfo::new("proj-web".into());
        web.set_service_type(Some(ServiceType::WebAgentRunner));
        assert_eq!(web.container_key(), "proj-web");

        // WebAgentRunner 有 pod_id：用 pod_id（共享容器）
        web.set_pod_id(Some("pod-web".into()));
        assert_eq!(web.container_key(), "pod-web");
    }

    #[test]
    fn test_session_remove_and_latest_fallback() {
        let mut info = ProjectAndContainerInfo::new("p1".into());
        info.add_session("s1");
        info.add_session("s2");
        // latest 是 s2

        let removed = info.remove_session("s2");
        assert!(removed);
        assert_eq!(info.session_count(), 1);
        // 移除 latest 后退化到 s1
        assert_eq!(info.latest_session(), Some("s1"));

        // 移除最后一个
        let removed2 = info.remove_session("s1");
        assert!(removed2);
        assert_eq!(info.session_count(), 0);
        assert!(info.latest_session().is_none());

        // 移除不存在的
        let removed3 = info.remove_session("nonexistent");
        assert!(!removed3);
    }

    #[test]
    fn test_clear_all_sessions() {
        let mut info = ProjectAndContainerInfo::new("p1".into());
        info.add_session("s1");
        info.add_session("s2");
        info.add_session("s3");
        assert_eq!(info.session_count(), 3);

        info.clear_all_sessions();
        assert_eq!(info.session_count(), 0);
        assert!(info.latest_session().is_none());
        assert!(info.sessions().is_empty());
    }

    /// 共享验证：Arc<im::HashSet> 的 clone 是 O(1)（仅 Arc 引用计数 bump）
    #[test]
    fn test_sessions_snapshot_is_cheap_clone() {
        let mut info = ProjectAndContainerInfo::new("p1".into());
        for i in 0..100 {
            info.add_session(format!("s{}", i));
        }
        // 多次 clone 快照应该廉价
        let snap1 = info.sessions();
        let snap2 = info.sessions();
        let snap3 = info.sessions();
        assert_eq!(snap1.len(), 100);
        assert_eq!(snap2.len(), 100);
        assert_eq!(snap3.len(), 100);
    }

    /// Arc::make_mut 行为：ref_count > 1 时 clone，否则原地修改
    #[test]
    fn test_core_state_make_mut_behavior() {
        let mut info = ProjectAndContainerInfo::new("p1".into());
        info.add_session("s1");

        // 通过 update_core 修改时，Arc 内部 make_mut
        info.add_session("s2");
        assert_eq!(info.session_count(), 2);
    }

    /// from_parts 兼容性：旧 session_id 参数自动转入 sessions 集合
    #[test]
    fn test_from_parts_legacy_session_id_arg() {
        let info = ProjectAndContainerInfo::from_parts(
            "p1".into(),
            None,
            None,
            Some("legacy-session".into()),
            None,
            ProjectExtendedFields::default(),
        );
        assert_eq!(info.session_count(), 1);
        assert_eq!(info.latest_session(), Some("legacy-session"));
        assert_eq!(info.session_id(), Some("legacy-session"));
    }
}
