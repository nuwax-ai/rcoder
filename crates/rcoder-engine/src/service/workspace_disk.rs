//! 资源接口里 `disk` 字段的来源，按部署形态分派。
//!
//! | 形态 | 总量、已用、可用 | 申请空间 |
//! |---|---|---|
//! | K8s + per-agent 卷 | agent-runner 在容器内对工作区挂载根做的一次 `statvfs`，随 `GetContainerStatus` 带回 | PVC 容量，读运行时的缓存 |
//! | K8s + 共享卷 | 不支持 | 不支持 |
//! | Docker Compose | 运行时缓存里的统计：用户目录所在宿主机文件系统，后台一次 `statvfs` | 没有配额 |
//!
//! 按形态明确分派，不做"这边没有就换那边"的回退：K8s 上 agent 没带回样本，就是
//! 磁盘信息不可用，不会改去读宿主机文件系统。运行时的两个读取方法都只读内存，所以这里
//! 每个分支都不发 I/O，也不等后台任务。

use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use container_runtime_api::{ContainerRuntime, WorkspaceLayoutHint};
use moka::ops::compute::{CompResult, Op};
use moka::sync::Cache;
use shared_types::grpc::WorkspaceFilesystemSample;
use shared_types::{
    ComputerWorkspaceDisk, ServiceType, WorkspaceDiskSource, WorkspaceFilesystemUsage, used_percent,
};
use tracing::{info, warn};

/// 运行时报告读取出错之后，整个进程多久最多告警一次。
const RUNTIME_ERROR_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// 当前进程的部署形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeploymentForm {
    Kubernetes,
    Docker,
}

/// 进程内只判定一次。判定要读环境变量，而运行时选择每读一次都会打一行日志；
/// 资源流每 2 秒就要问一次形态，不缓存的话每个打开的面板都会刷屏。
static DEPLOYMENT_FORM: LazyLock<DeploymentForm> = LazyLock::new(detect_deployment_form);

fn detect_deployment_form() -> DeploymentForm {
    let kubernetes = shared_types::is_kubernetes_runtime()
        && docker_manager::runtime_selection::RuntimeType::from_env().is_kubernetes();
    if kubernetes {
        DeploymentForm::Kubernetes
    } else {
        DeploymentForm::Docker
    }
}

/// 当前进程跑在哪一种部署形态上。
///
/// 编译期的 feature 和运行时的选择都认 K8s 才算 K8s：用 K8s 构建的镜像被配成
/// Docker 运行时的时候，不能去走 K8s 的分支。
pub fn deployment_form() -> DeploymentForm {
    *DEPLOYMENT_FORM
}

/// 组装 `disk` 需要的东西。
pub struct WorkspaceDiskRequest<'a> {
    pub runtime: &'a Arc<dyn ContainerRuntime>,
    /// computer 族的容器标识，和运行时其它 workspace 方法用的是同一个键：按
    /// user_id 定位的容器它就是 user_id，按 pod_id 定位的共享容器它是 pod_id。
    /// K8s 的工作区 PVC 按它命名。
    pub identifier: &'a str,
    pub service_type: &'a ServiceType,
    /// 按 pod_id 定位的共享容器（创建时带了 pod_id）。K8s 上它有自己的 PVC，
    /// 照常统计；Docker Compose 上它挂的是租户/空间目录，没有按它命名的用户
    /// 目录，见 [`observe_in`]。
    pub shared_container: bool,
    /// 容器实例的标识，只用来给"磁盘信息不可用"的提示去重。
    pub container_id: &'a str,
}

/// 按当前部署形态组装 `disk`。`sample` 是 agent 随这次 `GetContainerStatus`
/// 带回的工作区文件系统样本，K8s 以外的形态不传。
pub async fn observe(
    request: &WorkspaceDiskRequest<'_>,
    sample: Option<&WorkspaceFilesystemSample>,
) -> Option<ComputerWorkspaceDisk> {
    observe_in(deployment_form(), request, sample).await
}

pub(crate) async fn observe_in(
    form: DeploymentForm,
    request: &WorkspaceDiskRequest<'_>,
    sample: Option<&WorkspaceFilesystemSample>,
) -> Option<ComputerWorkspaceDisk> {
    if !request.service_type.is_computer_family() {
        // web agent、userapp 开发容器不在范围内：不读缓存、不触发后台统计，也不提示。
        return None;
    }
    match form {
        DeploymentForm::Kubernetes => observe_volume(request, sample).await,
        // Compose 下这种容器的工作区是 `{租户}/{空间}[/{项目}]` 目录，不是
        // `COMPUTER_WORKSPACE_DIR/{pod_id}`，按 pod_id 解析不到它的目录。本批不统计。
        DeploymentForm::Docker if request.shared_container => None,
        DeploymentForm::Docker => observe_host_filesystem(request).await,
    }
}

/// K8s：样本是主角，申请空间是附属的展示字段。
async fn observe_volume(
    request: &WorkspaceDiskRequest<'_>,
    sample: Option<&WorkspaceFilesystemSample>,
) -> Option<ComputerWorkspaceDisk> {
    let Some(validated) = validate_sample(sample) else {
        report_unavailable(request);
        return None;
    };
    // 样本有效才去读申请空间。样本都没有时不单独展示申请空间，也不为它触发
    // PVC 的查询。
    let provisioned_bytes = match request
        .runtime
        .workspace_provisioned_bytes(request.identifier, request.service_type)
        .await
    {
        Ok(bytes) => bytes,
        Err(error) => {
            // 读不到就空着，不影响样本里的三个数。
            warn_rate_limited("workspace_provisioned_bytes", &error);
            None
        }
    };
    volume_disk(validated, provisioned_bytes)
}

/// Docker Compose：整组数字都来自运行时缓存里的一次宿主机文件系统统计。
async fn observe_host_filesystem(
    request: &WorkspaceDiskRequest<'_>,
) -> Option<ComputerWorkspaceDisk> {
    match request
        .runtime
        .workspace_disk_usage(request.identifier, request.service_type)
        .await
    {
        // 冷缓存、已过期，或者采样失败：这一轮没有。
        Ok(None) => None,
        Ok(Some(usage)) => host_disk(&usage),
        Err(error) => {
            warn_rate_limited("workspace_disk_usage", &error);
            None
        }
    }
}

/// agent 的样本通过接收侧校验之后的三个数和采样时间。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidatedSample {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    pub sampled_at: DateTime<Utc>,
}

/// 再校验一次 agent 带回的样本，不只看它在不在：三个数不合理，或者采样时间无法
/// 解析，都算不可用。
pub fn validate_sample(sample: Option<&WorkspaceFilesystemSample>) -> Option<ValidatedSample> {
    let sample = sample?;
    if sample.total_bytes == 0 || sample.used_bytes > sample.total_bytes {
        return None;
    }
    let unallocated = sample.total_bytes - sample.used_bytes;
    if sample.available_bytes > unallocated {
        return None;
    }
    let sampled_at = DateTime::from_timestamp_millis(sample.sampled_at_unix_ms)?;
    validate_counts(
        sample.total_bytes,
        sample.used_bytes,
        sample.available_bytes,
        sampled_at,
    )
}

/// 三个数要么整组有效，要么整组不用：总量为 0、已用超过总量、可用超过"总量减已用"，
/// 都算不可用。两种形态的数字在交出去之前都过这一道。
fn validate_counts(
    total_bytes: u64,
    used_bytes: u64,
    available_bytes: u64,
    sampled_at: DateTime<Utc>,
) -> Option<ValidatedSample> {
    if total_bytes == 0 || used_bytes > total_bytes {
        return None;
    }
    let unallocated = total_bytes - used_bytes;
    if available_bytes > unallocated {
        return None;
    }
    Some(ValidatedSample {
        total_bytes,
        used_bytes,
        available_bytes,
        sampled_at,
    })
}

/// 校验过的三个数换成对外的对象。使用率算不出来（总量为 0——校验过的样本不会
/// 这样，但 `ValidatedSample` 的字段是公开的）就没有对象，不拿默认值凑一个。
fn disk_of(sample: ValidatedSample, source: WorkspaceDiskSource) -> Option<ComputerWorkspaceDisk> {
    Some(ComputerWorkspaceDisk {
        total_bytes: sample.total_bytes,
        used_bytes: sample.used_bytes,
        used_percent: used_percent(sample.used_bytes, sample.total_bytes)?,
        available_bytes: sample.available_bytes,
        provisioned_bytes: None,
        source,
        sampled_at: sample.sampled_at,
    })
}

/// K8s 的 `disk`：总量、已用、可用都来自样本，申请空间只展示、不参与计算。
pub fn volume_disk(
    sample: ValidatedSample,
    provisioned_bytes: Option<u64>,
) -> Option<ComputerWorkspaceDisk> {
    let mut disk = disk_of(sample, WorkspaceDiskSource::Volume)?;
    disk.provisioned_bytes = provisioned_bytes;
    Some(disk)
}

/// Docker Compose 的 `disk`：总量、已用、可用是用户目录所在宿主机文件系统的数，
/// 由所有沙箱共用；Compose 没有配额，申请空间为空。
pub fn host_disk(usage: &WorkspaceFilesystemUsage) -> Option<ComputerWorkspaceDisk> {
    let validated = validate_counts(
        usage.total_bytes,
        usage.used_bytes,
        usage.available_bytes,
        usage.sampled_at,
    )?;
    disk_of(validated, WorkspaceDiskSource::HostFilesystem)
}

/// agent 没带回可用的样本。要不要提示，看 rcoder 凭内存里的缓存是否已知这个用户
/// 在 per-agent 卷上：共享卷用户本来就没有样本；缓存里没有也不知道布局，
/// 两种情况都不提示，也不为了分类去查 API。
fn report_unavailable(request: &WorkspaceDiskRequest<'_>) {
    let hint = request
        .runtime
        .workspace_layout_hint(request.identifier, request.service_type);
    if !should_report_unavailable(hint) {
        return;
    }
    let container_id = if request.container_id.is_empty() {
        request.identifier
    } else {
        request.container_id
    };
    if unavailable_reports().first_time(container_id) {
        info!(
            event = "pod_resources.disk_unavailable",
            container_id,
            identifier = request.identifier,
            "the agent returned no usable workspace disk sample; disk stays empty for this container"
        );
    }
}

/// 缺样本值不值得提示。
fn should_report_unavailable(hint: WorkspaceLayoutHint) -> bool {
    hint == WorkspaceLayoutHint::KnownPerAgent
}

/// "磁盘信息不可用"的提示去重：同一个容器实例在一个窗口内只提一次。
///
/// 资源接口 2 秒一轮，旧版本 agent-runner 的每个容器都会缺这个样本，不去重就是
/// 刷屏。窗口按最后一次访问续期：一直被轮询的容器不会再提；没人再查的容器，
/// 条目过期后下一次会被当成新的。容量有上限，不是永久集合。
struct UnavailableReports {
    seen: Cache<String, ()>,
}

impl UnavailableReports {
    fn new(ttl: Duration) -> Self {
        Self {
            seen: Cache::builder()
                .max_capacity(4096)
                .time_to_idle(ttl)
                .build(),
        }
    }

    /// 这个容器是不是第一次被报告。
    fn first_time(&self, container_id: &str) -> bool {
        // `Put` 在空位上是插入、在已有条目上是更新（顺带续期）：只有插入才算第一次。
        matches!(
            self.seen
                .entry(container_id.to_string())
                .and_compute_with(|_entry| Op::Put(())),
            CompResult::Inserted(_)
        )
    }
}

static UNAVAILABLE_REPORTS: LazyLock<UnavailableReports> =
    LazyLock::new(|| UnavailableReports::new(Duration::from_secs(3600)));

fn unavailable_reports() -> &'static UnavailableReports {
    &UNAVAILABLE_REPORTS
}

/// 运行时报告读取出错的告警限频：每个用户都可能失败一次，不去重会刷屏。
static LAST_RUNTIME_ERROR_LOG: LazyLock<Mutex<Option<Instant>>> =
    LazyLock::new(|| Mutex::new(None));

fn warn_rate_limited(source: &'static str, error: &dyn std::fmt::Display) {
    let now = Instant::now();
    let mut last_reported = LAST_RUNTIME_ERROR_LOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if last_reported.is_none_or(|at| now.duration_since(at) >= RUNTIME_ERROR_LOG_INTERVAL) {
        *last_reported = Some(now);
        warn!(
            event = "pod_resources.disk_runtime_error",
            source,
            error = %error,
            "reading workspace disk data from the runtime failed; disk fields degrade"
        );
    }
}

#[cfg(test)]
mod tests;
