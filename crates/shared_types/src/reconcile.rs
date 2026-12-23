//! 沙箱镜像追平的操作记录（`/computer/pod/restart-all`）。
//!
//! 契约放这里：持久化实现在 rcoder-storage，编排在 http-server。
//! 一次调用（含只演练）是一条记录，每个沙箱一个条目。条目的动作和结局都是
//! 穷尽枚举，分类与分发用 `match`，新增变体在编译期暴露。

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// 记录保留天数，过期由写入方顺带清理。
pub const RECONCILE_RETENTION_DAYS: i64 = 30;
/// 执行期间刷新心跳的间隔（秒）。
pub const RECONCILE_HEARTBEAT_SECONDS: u64 = 30;
/// `running` 记录超过这个秒数没有更新，按中断报告。
pub const RECONCILE_STALE_RUNNING_SECONDS: i64 = 180;

/// 一次调用是只演练还是执行。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReconcileOperationKind {
    DryRun,
    Execute,
}

impl ReconcileOperationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DryRun => "dry_run",
            Self::Execute => "execute",
        }
    }
}

/// 操作的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReconcileOperationStatus {
    /// 只演练完成。
    Planned,
    Running,
    /// 执行完成，没有失败也没有待处理。
    Succeeded,
    /// 有沙箱追平失败，按规则停止。
    Failed,
    /// 达到 `limit`，其余没轮到。
    Incomplete,
    /// rcoder 退出或 leader 变更，其余没轮到；或持有者失联。
    Interrupted,
}

impl ReconcileOperationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Incomplete => "incomplete",
            Self::Interrupted => "interrupted",
        }
    }
}

/// 盘点时工作负载的分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReconcileWorkloadState {
    /// 镜像一致。
    Current,
    /// 在运行，镜像落后。
    Stale,
    /// 在运行，镜像落后：K8s 已缩容到 0，Docker 容器已停止。下次启动自动更新。
    StaleStopped,
    /// 判断不了，原因在条目里。
    Unknown,
}

/// 任务状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReconcileBusyState {
    Idle,
    Busy,
    Unknown,
}

/// 条目为什么落到现在这个位置。分类和分发都用穷尽 `match`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReconcileAction {
    /// 将要追平，或已经处理过。结局看 `outcome`。
    Reconcile,
    /// 镜像已经一致。
    SkipAligned,
    /// 已停止（K8s 缩容到 0、Docker 容器不在运行），下次启动自动更新。
    SkipStopped,
    /// 判断不了镜像状态，原因在条目里。
    SkipUnknownState,
    /// 不在点名的标识里。
    SkipNotSelected,
    /// 创建未满保护期。
    SkipProtected,
    /// 未就绪。
    SkipNotReady,
    /// 任务在跑。
    SkipBusy,
    /// 任务状态判断不了。未知不等于没有任务。
    SkipUnknownBusy,
    /// 另一个操作正持有这个沙箱的准入。
    SkipAdmissionHeld,
    /// limits 无法原样保留。
    SkipSpecUnverifiable,
    /// Docker 容器带着匿名卷：重建会换一个新的空卷，里面的数据不会跟过来。
    SkipAnonymousVolume,
    /// 身份信息不完整，拼不出重启请求。
    SkipInvalid,
    /// 动手之前复核时现场和计划对不上。
    SkipChanged,
    /// 追平请求发出后，重启本身报错。
    Failed,
}

impl ReconcileAction {
    /// 动作对应的结局。`Reconcile` 的结局由执行结果决定，这里是它还没执行时的值。
    pub fn outcome(self) -> ReconcileItemOutcome {
        match self {
            Self::Reconcile => ReconcileItemOutcome::Pending,
            Self::Failed => ReconcileItemOutcome::Failed,
            Self::SkipAligned
            | Self::SkipStopped
            | Self::SkipUnknownState
            | Self::SkipNotSelected
            | Self::SkipProtected
            | Self::SkipNotReady
            | Self::SkipBusy
            | Self::SkipUnknownBusy
            | Self::SkipAdmissionHeld
            | Self::SkipSpecUnverifiable
            | Self::SkipAnonymousVolume
            | Self::SkipInvalid
            | Self::SkipChanged => ReconcileItemOutcome::Skipped,
        }
    }
}

/// 条目的结局。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReconcileItemOutcome {
    Restarted,
    Skipped,
    Failed,
    Pending,
}

/// 一个沙箱在这次操作里的情况。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ReconcileItemRecord {
    /// 工作负载名（K8s：StatefulSet 或 Deployment 名；Docker：容器名）。
    pub name: String,
    /// 服务类型名。
    pub service_type: String,
    /// `statefulset`、`deployment`（K8s）或 `container`（Docker Compose）。
    pub kind: String,
    /// 标识：computer 是 user_id，web 是 project_id，userapp 两类是 app_id。
    pub identifier: String,
    /// 盘点时的镜像。
    pub image: String,
    /// 期望镜像。取不到时为空，原因在 `state_reason`。
    pub desired_image: String,
    /// 盘点分类：`current` / `stale` / `stale_stopped` / `unknown`
    pub state: ReconcileWorkloadState,
    /// 分类为 `unknown` 时的原因。
    pub state_reason: Option<String>,
    /// 环境变量差异的提示。
    pub env_hints: Vec<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub ready: bool,
    /// 数据卷的 PVC claim 名。Docker 容器没有，为空。
    pub claim: Option<String>,
    /// 指向这个 claim 的全部 subPath 挂载，没有 subPath 时为空。
    pub sub_paths: Vec<String>,
    /// Docker 容器重建前后核对过的数据挂载，写成 `<类型>:<源> -> <容器内路径>`；
    /// 每次重建都换新目录的日志挂载不在其中。K8s 上的工作负载为空。
    pub mounts: Vec<String>,
    /// 动作：`reconcile` / `skip_aligned` / `skip_stopped` / `skip_unknown_state` /
    /// `skip_not_selected` / `skip_protected` / `skip_not_ready` / `skip_busy` /
    /// `skip_unknown_busy` / `skip_admission_held` / `skip_spec_unverifiable` /
    /// `skip_anonymous_volume` / `skip_invalid` / `skip_changed` / `failed`
    pub action: ReconcileAction,
    /// 结局：`restarted` / `skipped` / `failed` / `pending`
    pub outcome: ReconcileItemOutcome,
    /// 跳过或失败的原因。
    pub reason: Option<String>,
    /// 任务状态：`idle` / `busy` / `unknown`
    pub busy: Option<ReconcileBusyState>,
    pub image_before: Option<String>,
    pub image_after: Option<String>,
    /// 数值有变化的 requests，写成 `<旧> -> <新>`。
    pub requests_changed: BTreeMap<String, String>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// 一次调用。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReconcileOperationRecord {
    pub operation_id: String,
    pub kind: ReconcileOperationKind,
    pub status: ReconcileOperationStatus,
    /// CAS 用。每次 `save` 自增。
    pub revision: i64,
    /// 调用时的参数。
    pub params: serde_json::Value,
    pub requested_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
    /// 范围内各服务类型的期望镜像。
    pub target_images: BTreeMap<String, String>,
    pub items: Vec<ReconcileItemRecord>,
}

impl ReconcileOperationRecord {
    /// 汇总。
    pub fn summary(&self) -> ReconcileSummary {
        ReconcileSummary::of(&self.items)
    }

    /// `running` 但超过 [`RECONCILE_STALE_RUNNING_SECONDS`] 没有更新：持有者已经不在。
    pub fn is_stale_running(&self, now: DateTime<Utc>) -> bool {
        self.status == ReconcileOperationStatus::Running
            && now.signed_duration_since(self.updated_at).num_seconds()
                > RECONCILE_STALE_RUNNING_SECONDS
    }
}

/// 汇总。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ReconcileSummary {
    /// 范围内的工作负载数。
    pub total: usize,
    /// 其中镜像落后的。
    pub stale: usize,
    pub restarted: usize,
    pub skipped: usize,
    pub failed: usize,
    pub pending: usize,
}

impl ReconcileSummary {
    /// 一组条目的汇总。`stale` 只数在运行且镜像落后的。
    pub fn of(items: &[ReconcileItemRecord]) -> Self {
        let mut summary = Self::default();
        for item in items {
            summary.total += 1;
            if item.state == ReconcileWorkloadState::Stale {
                summary.stale += 1;
            }
            match item.outcome {
                ReconcileItemOutcome::Restarted => summary.restarted += 1,
                ReconcileItemOutcome::Skipped => summary.skipped += 1,
                ReconcileItemOutcome::Failed => summary.failed += 1,
                ReconcileItemOutcome::Pending => summary.pending += 1,
            }
        }
        summary
    }
}

/// 存储错误。
#[derive(Debug, thiserror::Error)]
pub enum ReconcileStoreError {
    /// 存储不可用，或这条记录读写失败。
    #[error("reconcile operation store unavailable: {0}")]
    Unavailable(String),
    /// revision 不匹配：记录已被别人改过。
    #[error("reconcile operation conflict: {0}")]
    Conflict(String),
    /// 存下来的记录读不懂。
    #[error("reconcile operation record is invalid: {0}")]
    Invalid(String),
}

/// 操作记录的存储契约。
#[async_trait::async_trait]
pub trait ReconcileOperationStore: Send + Sync {
    /// 新建一条记录。`revision` 按传入的值写入。
    async fn insert(&self, record: &ReconcileOperationRecord) -> Result<(), ReconcileStoreError>;
    /// 按 `record.revision` 条件更新整条记录，成功后返回新的 revision。
    async fn save(&self, record: &ReconcileOperationRecord) -> Result<i64, ReconcileStoreError>;
    async fn get(
        &self,
        operation_id: &str,
    ) -> Result<Option<ReconcileOperationRecord>, ReconcileStoreError>;
    /// 全部 `running` 的记录。
    async fn running(&self) -> Result<Vec<ReconcileOperationRecord>, ReconcileStoreError>;
    /// 只刷新更新时间，不改内容，不动 revision。
    async fn touch(&self, operation_id: &str) -> Result<(), ReconcileStoreError>;
    /// 删除早于 `older_than` 的非运行记录，返回删除的行数。
    async fn prune(&self, older_than: DateTime<Utc>) -> Result<u64, ReconcileStoreError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> ReconcileOperationRecord {
        ReconcileOperationRecord {
            operation_id: "op-1".into(),
            kind: ReconcileOperationKind::Execute,
            status: ReconcileOperationStatus::Running,
            revision: 1,
            params: serde_json::json!({"dry_run": false}),
            requested_at: DateTime::parse_from_rfc3339("2026-12-23T02:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            started_at: None,
            finished_at: None,
            updated_at: DateTime::parse_from_rfc3339("2026-12-23T02:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            target_images: BTreeMap::new(),
            items: vec![],
        }
    }

    #[test]
    fn record_round_trips_through_json() {
        let original = record();
        let text = serde_json::to_string(&original).unwrap();
        let parsed: ReconcileOperationRecord = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed, original);
    }

    #[test]
    fn actions_and_outcomes_serialize_in_snake_case() {
        let cases = [
            (ReconcileAction::Reconcile, "reconcile"),
            (ReconcileAction::SkipAligned, "skip_aligned"),
            (ReconcileAction::SkipUnknownBusy, "skip_unknown_busy"),
            (ReconcileAction::Failed, "failed"),
        ];
        for (action, expected) in cases {
            assert_eq!(serde_json::to_value(action).unwrap(), expected);
        }
        assert_eq!(
            serde_json::to_value(ReconcileItemOutcome::Restarted).unwrap(),
            "restarted"
        );
        assert_eq!(
            serde_json::to_value(ReconcileOperationStatus::Interrupted).unwrap(),
            "interrupted"
        );
        assert_eq!(
            serde_json::to_value(ReconcileAction::SkipAnonymousVolume).unwrap(),
            "skip_anonymous_volume"
        );
    }

    #[test]
    fn only_reconcile_resolves_through_execution() {
        assert_eq!(
            ReconcileAction::Reconcile.outcome(),
            ReconcileItemOutcome::Pending
        );
        assert_eq!(
            ReconcileAction::Failed.outcome(),
            ReconcileItemOutcome::Failed
        );
        let skips = [
            ReconcileAction::SkipAligned,
            ReconcileAction::SkipStopped,
            ReconcileAction::SkipUnknownState,
            ReconcileAction::SkipNotSelected,
            ReconcileAction::SkipProtected,
            ReconcileAction::SkipNotReady,
            ReconcileAction::SkipBusy,
            ReconcileAction::SkipUnknownBusy,
            ReconcileAction::SkipAdmissionHeld,
            ReconcileAction::SkipSpecUnverifiable,
            ReconcileAction::SkipAnonymousVolume,
            ReconcileAction::SkipInvalid,
            ReconcileAction::SkipChanged,
        ];
        for skip in skips {
            assert_eq!(skip.outcome(), ReconcileItemOutcome::Skipped, "{skip:?}");
        }
    }

    #[test]
    fn stale_running_needs_both_running_status_and_old_heartbeat() {
        let mut running = record();
        let now = running.updated_at;
        assert!(!running.is_stale_running(now));
        assert!(!running.is_stale_running(now + chrono::Duration::seconds(180)));
        assert!(running.is_stale_running(now + chrono::Duration::seconds(181)));
        running.status = ReconcileOperationStatus::Succeeded;
        assert!(!running.is_stale_running(now + chrono::Duration::seconds(3600)));
    }

    #[test]
    fn summary_counts_every_outcome() {
        let mut operation = record();
        let item = |action: ReconcileAction, state: ReconcileWorkloadState| ReconcileItemRecord {
            name: String::new(),
            service_type: String::new(),
            kind: String::new(),
            identifier: String::new(),
            image: String::new(),
            desired_image: String::new(),
            state,
            state_reason: None,
            env_hints: Vec::new(),
            created_at: None,
            ready: true,
            claim: None,
            sub_paths: Vec::new(),
            mounts: Vec::new(),
            action,
            outcome: action.outcome(),
            reason: None,
            busy: None,
            image_before: None,
            image_after: None,
            requests_changed: BTreeMap::new(),
            started_at: None,
            finished_at: None,
        };
        operation.items = vec![
            item(ReconcileAction::Reconcile, ReconcileWorkloadState::Stale),
            item(ReconcileAction::SkipBusy, ReconcileWorkloadState::Stale),
            item(ReconcileAction::Failed, ReconcileWorkloadState::Stale),
            item(
                ReconcileAction::SkipAligned,
                ReconcileWorkloadState::Current,
            ),
        ];
        assert_eq!(
            operation.summary(),
            ReconcileSummary {
                total: 4,
                stale: 3,
                restarted: 0,
                skipped: 2,
                failed: 1,
                pending: 1,
            }
        );
    }
}
