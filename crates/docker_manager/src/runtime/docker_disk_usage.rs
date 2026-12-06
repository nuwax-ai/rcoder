//! Docker Compose 下的工作区磁盘信息：用户目录所在宿主机文件系统的统计。
//!
//! 容器里的用户目录是宿主机目录的 bind mount，和它所在的宿主机盘是同一个文件
//! 系统，没有"这个目录占了多少"的文件系统口径；Compose 也没有配额。所以这里报
//! 的就是那块盘自己的总量、已用、可用——与宿主机上 `df <用户目录>` 相同，由这台
//! 宿主机上的所有沙箱共用，不是某个用户自己的用量。
//!
//! 用户目录从创建 computer 沙箱的同一个工作区根算起：容器看到的是哪块盘，就报哪块盘。
//!
//! 三个数来自同一次 `statvfs`：只读文件系统自己记的计数，不遍历文件，不产生
//! 磁盘负载。
//!
//! 统计只在后台做，结果进观测缓存（规则见 `observation_cache`），请求路径读缓存。
//! `statvfs` 没法中断：读取放在阻塞闭包里并占一个元数据名额，调用方最多等到预算
//! 用完，运行时关闭时立刻不再等；那次读取自己占着名额，直到它真的返回。

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use chrono::Utc;
#[cfg(feature = "deploy-host")]
use container_runtime_api::ContainerRuntimeError;
use container_runtime_api::ContainerRuntimeResult;
use shared_types::{ServiceType, WorkspaceFilesystemUsage};
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tracing::debug;

use super::observation_cache::{Closing, ObservationCache, RefreshPolicy};

/// 一轮统计从解析目录到读到文件系统计数为止的总预算。
const SAMPLE_BUDGET: Duration = Duration::from_secs(2);
/// 同时在跑的后台统计上限。
const MAX_CONCURRENT_SAMPLES: usize = 2;
/// 同时还没返回的文件系统元数据读取上限。
const MAX_CONCURRENT_FS_READS: usize = 8;

/// 文件系统元数据读取的名额。`statvfs` 没法中断，名额跟着真实读取走。
static FS_READ_PERMITS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_CONCURRENT_FS_READS)));

/// 生产用的统计缓存。`workspace_root` 取 [`computer_workspace_root`]。
pub(crate) fn usage_cache(
    workspace_root: Option<PathBuf>,
) -> ObservationCache<WorkspaceFilesystemUsage> {
    Sampler {
        root: WorkspaceRoot::Deployed(workspace_root),
        budget: SAMPLE_BUDGET,
    }
    .cache()
}

/// 创建 computer 沙箱时挂进容器的那个工作区根（rcoder 容器里的路径）：和建容器读同一份
/// 服务配置，定制的部署才不会去统计内置默认位置。服务没有配置就是内置默认值（`None`）。
pub(super) fn computer_workspace_root(images: &shared_types::MultiImageConfig) -> Option<PathBuf> {
    images
        .get_service_config(&ServiceType::ComputerAgentRunner)
        .map(|config| PathBuf::from(config.effective_workspace_resolution_path()))
}

/// 请求路径：在范围内就读缓存，否则 `None`。只做内存操作。
pub(super) fn usage_for(
    cache: &ObservationCache<WorkspaceFilesystemUsage>,
    identifier: &str,
    service_type: &ServiceType,
) -> ContainerRuntimeResult<Option<WorkspaceFilesystemUsage>> {
    if !container_runtime_api::in_computer_workspace_scope(identifier, service_type)? {
        return Ok(None);
    }
    Ok(cache.get(identifier))
}

/// 一轮统计需要的全部输入。
#[derive(Clone)]
struct Sampler {
    root: WorkspaceRoot,
    budget: Duration,
}

/// 用户目录从哪个根算起。
#[derive(Clone)]
enum WorkspaceRoot {
    /// 部署里的工作区根，rcoder 容器里的路径；`None` = 内置默认值。
    Deployed(Option<PathBuf>),
    /// 测试直接给的路径，原样用。
    #[cfg(test)]
    Given(PathBuf),
}

impl WorkspaceRoot {
    /// 用户的工作区目录，rcoder 容器里的路径。
    fn container_dir(&self, user_id: &str) -> PathBuf {
        match self {
            #[cfg(test)]
            Self::Given(root) => root.clone(),
            Self::Deployed(Some(root)) => root.clone(),
            Self::Deployed(None) => {
                Path::new(shared_types::paths::COMPUTER_WORKSPACE_ROOT).to_path_buf()
            }
        }
        .join(user_id)
    }
}

impl Sampler {
    fn cache(&self) -> ObservationCache<WorkspaceFilesystemUsage> {
        let sampler = self.clone();
        ObservationCache::new(
            RefreshPolicy::standard(MAX_CONCURRENT_SAMPLES),
            Arc::new(move |user_id, closing| Box::pin(sampler.clone().run(user_id, closing))),
        )
    }

    /// 一轮后台统计：解析用户目录，读它所在文件系统的计数。
    async fn run(
        self,
        user_id: String,
        mut closing: Closing,
    ) -> Result<WorkspaceFilesystemUsage, String> {
        if closing.is_closed() {
            return Err("the runtime is shutting down".to_string());
        }
        let deadline = Instant::now() + self.budget;
        let directory = self
            .resolve_directory(&user_id, &mut closing, deadline)
            .await?;
        // 采样时间记发起读取的时刻：读取本身可能要等到预算用完。
        let sampled_at = Utc::now();
        let shown = directory.display().to_string();
        match sample_filesystem(&directory, &mut closing, deadline, |path| {
            filesystem_bytes(&path)
        })
        .await
        {
            Ok(Ok(bytes)) => Ok(WorkspaceFilesystemUsage {
                total_bytes: bytes.total,
                used_bytes: bytes.used,
                available_bytes: bytes.available,
                sampled_at,
            }),
            Ok(Err(error)) => Err(format!("read the filesystem of {shown}: {error}")),
            Err(failure) => Err(read_failure_message(&shown, failure)),
        }
    }

    /// 在 deadline 和关闭信号的约束下解析用户的工作区目录。
    async fn resolve_directory(
        &self,
        user_id: &str,
        closing: &mut Closing,
        deadline: Instant,
    ) -> Result<PathBuf, String> {
        let resolving = self.workspace_dir(user_id);
        tokio::pin!(resolving);
        tokio::select! {
            resolved = &mut resolving => resolved
                .map_err(|error| format!("resolve the workspace directory of user {user_id}: {error}")),
            () = closing.wait() => Err("abandoned: the runtime is shutting down".to_string()),
            () = tokio::time::sleep_until(deadline) => Err(format!(
                "resolving the workspace directory of user {user_id} did not finish within the budget"
            )),
        }
    }

    /// 用户的工作区目录，rcoder 进程视角。只解析，不创建。
    async fn workspace_dir(&self, user_id: &str) -> ContainerRuntimeResult<PathBuf> {
        let container_path = self.root.container_dir(user_id);
        // deploy-host 形态：rcoder 跑在宿主机上，容器里的路径要换成宿主机路径。
        // 测试直接给的已经是本机路径，不映射。
        #[cfg(feature = "deploy-host")]
        if let WorkspaceRoot::Deployed(_) = self.root
            && shared_types::is_deploy_host()
        {
            return crate::path::resolve_container_path_to_host(&container_path)
                .await
                .map_err(|error| ContainerRuntimeError::DockerError(error.to_string()));
        }
        Ok(container_path)
    }
}

/// 一个文件系统的三个数：总量、已用、可用，都是实际字节。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FilesystemBytes {
    total: u64,
    used: u64,
    available: u64,
}

/// 读 `directory` 所在文件系统的计数，最多等到 `deadline`。
///
/// `read` 是真正的读取（测试会换成可控的），放在阻塞闭包里并占一个元数据名额。
/// 没拿到结果时带着原因返回，调用方原样写进这一轮的失败原因——排障的时候要能
/// 分清是到点了、运行时关闭了，还是名额已经用完。
async fn sample_filesystem(
    directory: &Path,
    closing: &mut Closing,
    deadline: Instant,
    read: impl FnOnce(PathBuf) -> std::io::Result<FilesystemBytes> + Send + 'static,
) -> Result<std::io::Result<FilesystemBytes>, ReadFailure> {
    bounded_fs_read(directory, closing, deadline, read).await
}

/// `statvfs` 的计数换成字节，口径与 `df` 相同：
///
/// ```text
/// total     = f_blocks * f_frsize
/// used      = (f_blocks - f_bfree) * f_frsize
/// available = f_bavail * f_frsize
/// ```
///
/// 可用不等于总量减已用：差的是保留块。
/// 先按目录打开，再对这个描述符读计数：`statvfs` 对普通文件同样读得到它所在的文件
/// 系统。用户目录的位置上若是个普通文件，那就不是工作区，读出来的数不能当它交出去。
#[cfg(unix)]
fn filesystem_bytes(directory: &Path) -> std::io::Result<FilesystemBytes> {
    use rustix::fs::{Mode, OFlags};
    let directory = rustix::fs::open(
        directory,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(std::io::Error::from)?;
    let stat = rustix::fs::fstatvfs(&directory).map_err(std::io::Error::from)?;
    bytes_from_counts(stat.f_blocks, stat.f_bfree, stat.f_bavail, stat.f_frsize)
}

#[cfg(not(unix))]
fn filesystem_bytes(_directory: &Path) -> std::io::Result<FilesystemBytes> {
    Err(std::io::Error::other(
        "filesystem sampling is not supported on this platform",
    ))
}

/// `statvfs` 的四个计数换算成字节。乘数 `f_frsize` 为零、计数互相矛盾、乘法溢出、
/// 总量为零，都算读不到——引擎那边不会展示一组不合理的数，这里就不交出去。
fn bytes_from_counts(
    blocks: u64,
    free: u64,
    available: u64,
    frsize: u64,
) -> std::io::Result<FilesystemBytes> {
    let invalid = |reason: &str| std::io::Error::other(reason);
    if frsize == 0 {
        return Err(invalid("f_frsize is zero"));
    }
    if free > blocks {
        return Err(invalid("f_bfree exceeds f_blocks"));
    }
    let scale = |count: u64| {
        count
            .checked_mul(frsize)
            .ok_or_else(|| invalid("byte count overflows u64"))
    };
    let total = scale(blocks)?;
    if total == 0 {
        return Err(invalid("the filesystem reports no space"));
    }
    Ok(FilesystemBytes {
        total,
        used: scale(blocks - free)?,
        available: scale(available)?,
    })
}

/// 读取没拿到结果时，这一轮写进日志和退避里的失败原因。三种原因各有各的文字。
fn read_failure_message(shown: &str, failure: ReadFailure) -> String {
    match failure {
        ReadFailure::Closed => "abandoned: the runtime is shutting down".to_string(),
        ReadFailure::TimedOut => {
            format!("read the filesystem of {shown} did not return within the budget of this round")
        }
        ReadFailure::NotObserved(reason) => {
            format!("read the filesystem of {shown} was not observed: {reason}")
        }
    }
}

/// 一次有界读取没拿到结果的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadFailure {
    /// 运行时在关闭：不再等了。读取若已经启动，会自己占着名额跑到结束。
    Closed,
    /// 到了 deadline 读取还没返回。
    TimedOut,
    /// 没能观察到结果：名额已满所以读取没有启动，或者启动它的任务自己没跑完。
    NotObserved(&'static str),
}

/// 有界地做一次文件系统元数据读取。
///
/// 读取放在阻塞闭包里，闭包持有一个元数据名额。调用方最多等到 `deadline`，运行时
/// 关闭时立刻不再等。读取本身没法中断——放弃等待之后它还占着名额，直到真的返回，
/// 所以卡住的读取不会无限累积，同时最多 [`MAX_CONCURRENT_FS_READS`] 个。
async fn bounded_fs_read<T, F>(
    path: &Path,
    closing: &mut Closing,
    deadline: Instant,
    read: F,
) -> Result<T, ReadFailure>
where
    T: Send + 'static,
    F: FnOnce(PathBuf) -> T + Send + 'static,
{
    let Ok(permit) = Arc::clone(&FS_READ_PERMITS).try_acquire_owned() else {
        return Err(ReadFailure::NotObserved(
            "too many file-system reads are still running",
        ));
    };
    let path = path.to_path_buf();
    let reading = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        read(path)
    });
    tokio::pin!(reading);
    tokio::select! {
        observed = &mut reading => match observed {
            Ok(value) => Ok(value),
            Err(error) => {
                debug!(
                    event = "workspace_fs_read.task_failed",
                    error = %error,
                    "the file-system read task did not complete"
                );
                Err(ReadFailure::NotObserved(
                    "the read task did not complete",
                ))
            }
        },
        () = tokio::time::sleep_until(deadline) => Err(ReadFailure::TimedOut),
        () = closing.wait() => Err(ReadFailure::Closed),
    }
}

#[cfg(test)]
mod tests;
