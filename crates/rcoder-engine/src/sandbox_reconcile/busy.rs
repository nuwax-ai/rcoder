//! "任务在跑"的判定。镜像追平只跳过任务在跑的沙箱，页面开着、有保活、连着
//! 终端或桌面都不是跳过的理由。
//!
//! 信号有两个来源，都是旧版 agent 镜像就支持的：
//!
//! - agent 自己报的容器内全部 agent 执行（`GetContainerStatus` 带进程明细）。
//! - rcoder 登记在这个沙箱上的项目，逐个查 `GetStatus`，准备中的项目也报 busy。
//!
//! 任一报 busy 就算在跑。查不到、超时，都算判断不了：未知不等于没有任务。
//! userapp-builder 和 UserApp 生产实例另看 rcoder 自己记录的在途操作。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use container_runtime_api::ManagedWorkload;
use shared_types::{GRPC_DEFAULT_PORT, ProjectStore as _, ServiceType, grpc::GetStatusRequest};
use tokio::time::timeout;

use crate::app_state::AppState;
use crate::grpc::{GrpcChannelPool, status_query};

/// 一次查询的状态探针超时。
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusyVerdict {
    Idle,
    Busy(String),
    Unknown(String),
}

impl BusyVerdict {
    pub fn describe(&self) -> String {
        match self {
            Self::Idle => "idle".to_string(),
            Self::Busy(reason) | Self::Unknown(reason) => reason.clone(),
        }
    }

    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Busy(_))
    }

    pub fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown(_))
    }
}

/// 向沙箱里的 agent 查任务状态。生产实现走 gRPC；测试用替身。
#[async_trait]
pub trait TaskProbe: Send + Sync {
    /// 容器里全部 agent 执行的 `(project_id, status)`。
    async fn executions(
        &self,
        grpc_addr: &str,
        identifier: &str,
    ) -> Result<Vec<(String, String)>, String>;

    /// 按项目查执行状态：`idle`、`busy` 或 `not_found`。
    async fn project_status(&self, grpc_addr: &str, project_id: &str) -> Result<String, String>;
}

pub struct GrpcTaskProbe {
    pool: Arc<GrpcChannelPool>,
    timeout: Duration,
}

impl GrpcTaskProbe {
    pub fn new(pool: Arc<GrpcChannelPool>) -> Self {
        Self {
            pool,
            timeout: PROBE_TIMEOUT,
        }
    }
}

#[async_trait]
impl TaskProbe for GrpcTaskProbe {
    async fn executions(
        &self,
        grpc_addr: &str,
        identifier: &str,
    ) -> Result<Vec<(String, String)>, String> {
        let response = status_query::query_container_status_with_options(
            &self.pool,
            grpc_addr,
            identifier,
            identifier,
            None,
            self.timeout,
            true,
        )
        .await
        .map_err(|error| error.to_string())?;
        Ok(response
            .agents
            .into_iter()
            .map(|agent| (agent.project_id, agent.status))
            .collect())
    }

    async fn project_status(&self, grpc_addr: &str, project_id: &str) -> Result<String, String> {
        let mut client = self
            .pool
            .get_client(grpc_addr)
            .await
            .map_err(|error| error.to_string())?;
        let request = GetStatusRequest {
            project_id: project_id.to_string(),
            session_id: String::new(),
        };
        let response = timeout(self.timeout, client.get_status(request))
            .await
            .map_err(|_| format!("GetStatus {project_id} timed out"))?
            .map_err(|status| format!("GetStatus {project_id}: {status}"))?;
        Ok(response.into_inner().status)
    }
}

/// 查到的事实。`Err` 表示那一路查询失败或超时。
#[derive(Debug)]
pub struct AgentEvidence {
    pub executions: Result<Vec<(String, String)>, String>,
    pub projects: Vec<(String, Result<String, String>)>,
}

/// 认识的执行状态只有这几种（`AgentExecution.status` 与 `GetStatus.status` 的注释）。
/// 别的值不是"在跑"也不是"空闲"，是判断不了，按 Unknown 报，不猜。
enum KnownStatus {
    Idle,
    Busy,
    NotFound,
    Unrecognized,
}

fn classify_status(status: &str) -> KnownStatus {
    match status.trim().to_ascii_lowercase().as_str() {
        "idle" => KnownStatus::Idle,
        "busy" | "processing" | "terminating" | "active" | "pending" => KnownStatus::Busy,
        "not_found" | "notfound" => KnownStatus::NotFound,
        _ => KnownStatus::Unrecognized,
    }
}

/// 纯判定：任一来源报在跑就是 Busy；任一来源查不到或报了不认识的状态就是 Unknown；
/// 都没有就是 Idle。
pub fn decide(evidence: &AgentEvidence) -> BusyVerdict {
    match &evidence.executions {
        Err(reason) => return BusyVerdict::Unknown(format!("agent status unavailable: {reason}")),
        Ok(executions) => {
            for (project, status) in executions {
                match classify_status(status) {
                    KnownStatus::Idle => {}
                    KnownStatus::Busy => {
                        return BusyVerdict::Busy(format!("agent for {project} is {status}"));
                    }
                    KnownStatus::NotFound | KnownStatus::Unrecognized => {
                        return BusyVerdict::Unknown(format!(
                            "status of project {project} is unrecognized: {status}"
                        ));
                    }
                }
            }
        }
    }
    for (project, status) in &evidence.projects {
        match status {
            Err(reason) => {
                return BusyVerdict::Unknown(format!(
                    "status of project {project} is unknown: {reason}"
                ));
            }
            Ok(status) => match classify_status(status) {
                KnownStatus::Busy => {
                    return BusyVerdict::Busy(format!("agent for {project} is busy"));
                }
                KnownStatus::Idle | KnownStatus::NotFound => {}
                KnownStatus::Unrecognized => {
                    return BusyVerdict::Unknown(format!(
                        "status of project {project} is unrecognized: {status}"
                    ));
                }
            },
        }
    }
    BusyVerdict::Idle
}

/// rcoder 登记在这个沙箱上的项目。
fn registered_projects(state: &AppState, workload: &ManagedWorkload) -> Vec<String> {
    let mut projects: Vec<String> = match workload.service_type {
        ServiceType::ComputerAgentRunner | ServiceType::ComputerNormalProject => state
            .projects
            .find_projects_by_user_id(&workload.identifier, &ServiceType::ComputerAgentRunner)
            .into_iter()
            .chain(state.projects.find_projects_by_pod_id(&workload.identifier))
            .map(|project| project.project_id().to_string())
            .collect(),
        ServiceType::WebAgentRunner | ServiceType::UserappBuilder => {
            vec![workload.identifier.clone()]
        }
        ServiceType::Userapp => Vec::new(),
    };
    projects.sort();
    projects.dedup();
    projects
}

async fn agent_address(state: &AppState, workload: &ManagedWorkload) -> Result<String, String> {
    let info = state
        .runtime()
        .get_container_info_by_identifier(&workload.identifier, &workload.service_type)
        .await
        .map_err(|error| format!("container lookup failed: {error}"))?
        .ok_or_else(|| "container is not registered".to_string())?;
    if info.service_url.trim().is_empty() {
        return Err("container has no service address".to_string());
    }
    crate::utils::extract_grpc_addr_with_port(&info.service_url, GRPC_DEFAULT_PORT)
        .map_err(|error| error.to_string())
}

pub async fn gather(
    state: &AppState,
    probe: &dyn TaskProbe,
    workload: &ManagedWorkload,
) -> AgentEvidence {
    let address = match agent_address(state, workload).await {
        Ok(address) => address,
        Err(reason) => {
            return AgentEvidence {
                executions: Err(reason),
                projects: Vec::new(),
            };
        }
    };
    let executions = probe.executions(&address, &workload.identifier).await;
    let mut evidence = AgentEvidence {
        executions,
        projects: Vec::new(),
    };
    for project in registered_projects(state, workload) {
        let status = probe.project_status(&address, &project).await;
        evidence.projects.push((project, status));
    }
    evidence
}

/// userapp 两类先看 rcoder 自己记录的在途操作。读不到按围栏处理，和 cleaner 一致。
async fn fenced(state: &AppState, app_id: &str) -> Option<BusyVerdict> {
    crate::cleanup_task::cleaner::builder_fenced_by_active_operations(
        state.userapp_store.as_ref(),
        app_id,
    )
    .await
    // 读不到生命周期也按围栏处理，和 cleaner 一致：原因里如实写上两种可能。
    .then(|| {
        BusyVerdict::Busy(
            "an in-flight userapp operation holds this app, or its lifecycle could not be read"
                .to_string(),
        )
    })
}

/// 判定一个沙箱现在是否任务在跑。
pub async fn evaluate(
    state: &AppState,
    probe: &dyn TaskProbe,
    workload: &ManagedWorkload,
) -> BusyVerdict {
    match workload.service_type {
        ServiceType::Userapp => fenced(state, &workload.identifier)
            .await
            .unwrap_or(BusyVerdict::Idle),
        ServiceType::UserappBuilder => match fenced(state, &workload.identifier).await {
            Some(verdict) => verdict,
            None => decide(&gather(state, probe, workload).await),
        },
        ServiceType::ComputerAgentRunner
        | ServiceType::ComputerNormalProject
        | ServiceType::WebAgentRunner => decide(&gather(state, probe, workload).await),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn evidence(
        executions: Result<Vec<(&str, &str)>, &str>,
        projects: Vec<(&str, Result<&str, &str>)>,
    ) -> AgentEvidence {
        AgentEvidence {
            executions: executions
                .map(|rows| {
                    rows.into_iter()
                        .map(|(project, status)| (project.to_string(), status.to_string()))
                        .collect()
                })
                .map_err(str::to_string),
            projects: projects
                .into_iter()
                .map(|(project, status)| {
                    (
                        project.to_string(),
                        status.map(str::to_string).map_err(str::to_string),
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn no_agent_and_no_busy_project_is_idle() {
        assert_eq!(
            decide(&evidence(
                Ok(vec![("p1", "Idle")]),
                vec![("p1", Ok("idle")), ("p2", Ok("not_found"))]
            )),
            BusyVerdict::Idle
        );
        assert_eq!(decide(&evidence(Ok(vec![]), vec![])), BusyVerdict::Idle);
    }

    #[test]
    fn any_running_execution_or_busy_project_is_busy() {
        assert_eq!(
            decide(&evidence(
                Ok(vec![("p1", "Idle"), ("p2", "Processing")]),
                vec![]
            )),
            BusyVerdict::Busy("agent for p2 is Processing".to_string())
        );
        assert_eq!(
            decide(&evidence(Ok(vec![("p1", "Terminating")]), vec![])),
            BusyVerdict::Busy("agent for p1 is Terminating".to_string())
        );
        // 容器级的执行列表没报，按项目查到 busy 同样算在跑（准备中的项目）。
        assert_eq!(
            decide(&evidence(
                Ok(vec![]),
                vec![("p1", Ok("idle")), ("p2", Ok("busy"))]
            )),
            BusyVerdict::Busy("agent for p2 is busy".to_string())
        );
    }

    #[test]
    fn an_unrecognized_status_is_unknown_not_idle() {
        let verdict = decide(&evidence(Ok(vec![]), vec![("p1", Ok("error"))]));
        assert!(verdict.is_unknown());
        assert!(
            verdict.describe().contains("unrecognized: error"),
            "{}",
            verdict.describe()
        );

        let verdict = decide(&evidence(Ok(vec![("p1", "weird")]), vec![]));
        assert!(verdict.is_unknown());
    }

    #[test]
    fn a_failed_query_is_unknown_never_idle() {
        let verdict = decide(&evidence(
            Err("connection refused"),
            vec![("p1", Ok("idle"))],
        ));
        assert!(verdict.is_unknown());
        assert!(verdict.describe().contains("connection refused"));

        let verdict = decide(&evidence(
            Ok(vec![]),
            vec![("p1", Ok("idle")), ("p2", Err("timed out"))],
        ));
        assert!(verdict.is_unknown());
        assert!(verdict.describe().contains("p2"));
    }

    #[test]
    fn busy_wins_over_a_later_unknown() {
        let verdict = decide(&evidence(
            Ok(vec![("p1", "Processing")]),
            vec![("p2", Err("down"))],
        ));
        assert!(verdict.is_busy());
    }

    #[test]
    fn every_documented_busy_word_counts_as_busy() {
        for status in ["busy", "Processing", "TERMINATING", "active", "pending"] {
            assert!(
                decide(&evidence(Ok(vec![("p1", status)]), vec![])).is_busy(),
                "{status}"
            );
            assert!(
                decide(&evidence(Ok(vec![]), vec![("p1", Ok(status))])).is_busy(),
                "{status}"
            );
        }
        for status in ["idle", "Idle", "not_found"] {
            assert!(
                !decide(&evidence(Ok(vec![]), vec![("p1", Ok(status))])).is_busy(),
                "{status}"
            );
        }
    }
}
