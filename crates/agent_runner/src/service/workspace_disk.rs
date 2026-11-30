//! 工作区文件系统采样：`GetContainerStatus` 响应里可选的 `workspace_disk`。
//!
//! 什么时候采：调用方显式要求（`include_workspace_disk`），并且本容器是
//! per-agent 卷形态（rcoder 注入了 [`shared_types::AGENT_BOUND_USER_ID_ENV`]）。
//! 共享卷形态下 `/home/user` 只是共享卷里的一个子目录，`statvfs` 读到的是
//! 整个共享卷，所以不采。
//!
//! 三个数取自同一次 `statvfs`，乘数是 `f_frsize`（块计数的单位；`f_bsize` 是
//! "首选传输块大小"，在别的文件系统上两者不一定相等）：
//!
//! ```text
//! total     = f_blocks * f_frsize
//! used      = (f_blocks - f_bfree) * f_frsize    与 `df` 的 Used 相同
//! available = f_bavail * f_frsize                与 `df` 的 Avail 相同
//! ```
//!
//! 采样放在阻塞线程池里并限制同时进行的数量：文件系统卡住时 `statvfs` 不会
//! 返回，这种读取没法中断。超时只是放弃这一轮的结果，名额要等读取真正返回
//! 才释放，所以卡住的读取最多只有 [`MAX_IN_FLIGHT`] 个。

use std::fmt;
use std::io;
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use shared_types::grpc::WorkspaceFilesystemSample;
use tokio::sync::Semaphore;
use tracing::{debug, warn};

/// 一轮采样最多等多久。
const SAMPLE_BUDGET: Duration = Duration::from_secs(2);
/// 同时还没返回的读取上限。
const MAX_IN_FLIGHT: usize = 8;
/// 同一类失败两次告警之间的最小间隔。资源接口 2 秒查一轮，不去重会刷屏。
const WARN_INTERVAL: Duration = Duration::from_secs(60);

static SAMPLER: LazyLock<Sampler> =
    LazyLock::new(|| Sampler::new(MAX_IN_FLIGHT, SAMPLE_BUDGET, WARN_INTERVAL));

/// 采样入口，返回这一轮的样本。
///
/// 不满足门控、名额已满、读取失败、超时，都返回 `None`：磁盘信息不可用，
/// 不影响 `GetContainerStatus` 的其它字段。明确的失败（卷没挂上、读取出错、
/// 超时）按类别限频告警；门控不满足和名额已满只是 debug。
pub(crate) async fn sample_workspace_disk(requested: bool) -> Option<WorkspaceFilesystemSample> {
    SAMPLER
        .sample(
            requested,
            shared_types::agent_bound_user_id().as_deref(),
            read_workspace_sample,
        )
        .await
}

/// 门控是否放行：调用方显式要求，且本容器是 per-agent 卷形态。
fn gate(requested: bool, bound_user: Option<&str>) -> bool {
    requested && bound_user.is_some_and(|value| !value.is_empty())
}

/// 采样器：名额、预算和告警限频。生产用 [`SAMPLER`]；测试用更小的预算和名额。
struct Sampler {
    permits: Arc<Semaphore>,
    budget: Duration,
    warnings: WarnLimiter,
}

/// 阻塞线程里那次读取的结果。
type ReadOutcome = Result<WorkspaceFilesystemSample, SampleError>;

impl Sampler {
    fn new(permits: usize, budget: Duration, warn_interval: Duration) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(permits)),
            budget,
            warnings: WarnLimiter::new(warn_interval),
        }
    }

    #[cfg(test)]
    fn available_permits(&self) -> usize {
        self.permits.available_permits()
    }

    async fn sample<F>(
        &self,
        requested: bool,
        bound_user: Option<&str>,
        read: F,
    ) -> Option<WorkspaceFilesystemSample>
    where
        F: FnOnce() -> ReadOutcome + Send + 'static,
    {
        if !gate(requested, bound_user) {
            return None;
        }
        // 名额不排队：拿不到说明已有足够多的读取卡着，这一轮直接跳过。
        let permit = match self.permits.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                debug!(
                    event = "workspace_disk.skipped",
                    reason = "permits_exhausted",
                    "workspace disk sample skipped: too many reads still in flight"
                );
                return None;
            }
        };
        // 名额随闭包走：闭包返回（或 panic 展开）时才释放。下面的超时只是不再
        // 等它的结果，不会让还在内核里的读取把名额吐出来。
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            read()
        });
        let started = Instant::now();
        match tokio::time::timeout(self.budget, task).await {
            Ok(Ok(Ok(sample))) => Some(sample),
            Ok(Ok(Err(error))) => {
                self.report_failure(error.kind(), &error, started);
                None
            }
            Ok(Err(error)) => {
                self.report_failure(WarnKind::Task, &error, started);
                None
            }
            Err(_) => {
                self.report_failure(
                    WarnKind::Timeout,
                    &"no result within the sample budget; the read is still running",
                    started,
                );
                None
            }
        }
    }

    fn report_failure(&self, kind: WarnKind, detail: &dyn fmt::Display, started: Instant) {
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let message = kind.message();
        if self.warnings.allow(kind) {
            warn!(
                event = "workspace_disk.unavailable",
                reason = kind.reason(),
                error = %detail,
                elapsed_ms,
                "{message}"
            );
        } else {
            debug!(
                event = "workspace_disk.unavailable",
                reason = kind.reason(),
                error = %detail,
                elapsed_ms,
                "suppressed (same kind reported recently): {message}"
            );
        }
    }
}

/// 采样的失败类别，也是告警限频的槽位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WarnKind {
    /// 工作区目录和根目录在同一个文件系统上：per-agent 卷没有挂上
    NotMounted,
    /// 打开目录或读 `statvfs` 失败，或者读出来的数自相矛盾
    Read,
    /// 这一轮没等到结果
    Timeout,
    /// 阻塞任务本身没跑完（panic 或被取消）
    Task,
}

impl WarnKind {
    const COUNT: usize = 4;

    fn index(self) -> usize {
        match self {
            Self::NotMounted => 0,
            Self::Read => 1,
            Self::Timeout => 2,
            Self::Task => 3,
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::NotMounted => "not_mounted",
            Self::Read => "read_failed",
            Self::Timeout => "timeout",
            Self::Task => "task_failed",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::NotMounted => {
                "workspace disk sample rejected: workspace path is on the container root filesystem"
            }
            Self::Read => "workspace disk sample failed",
            Self::Timeout => "workspace disk sample timed out",
            Self::Task => "workspace disk sample task did not complete",
        }
    }
}

/// 每类失败各自限频：间隔内的重复失败不再告警。
struct WarnLimiter {
    interval: Duration,
    last_reported: [Mutex<Option<Instant>>; WarnKind::COUNT],
}

impl WarnLimiter {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_reported: [const { Mutex::new(None) }; WarnKind::COUNT],
        }
    }

    /// 这次失败要不要告警。返回 `true` 的同时记下时刻。
    fn allow(&self, kind: WarnKind) -> bool {
        let mut last_reported = self.last_reported[kind.index()].lock();
        match *last_reported {
            Some(at) if at.elapsed() < self.interval => false,
            _ => {
                *last_reported = Some(Instant::now());
                true
            }
        }
    }
}

/// 采样失败的原因。
#[derive(Debug, thiserror::Error)]
enum SampleError {
    /// 工作区目录和根目录在同一个文件系统上。再读下去读到的是容器根盘
    /// （节点磁盘），不是这个用户的卷。
    #[error(
        "workspace path is on the container root filesystem; the per-agent volume is not mounted"
    )]
    NotMounted,
    #[error("workspace path is not a directory, or is a symbolic link")]
    NotDirectory,
    #[error("filesystem counters are inconsistent: {detail}")]
    Inconsistent { detail: &'static str },
    #[cfg(not(unix))]
    #[error("workspace disk sampling is not supported on this platform")]
    Unsupported,
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl SampleError {
    fn kind(&self) -> WarnKind {
        match self {
            Self::NotMounted => WarnKind::NotMounted,
            Self::NotDirectory | Self::Inconsistent { .. } => WarnKind::Read,
            #[cfg(not(unix))]
            Self::Unsupported => WarnKind::Read,
            Self::Io(_) => WarnKind::Read,
        }
    }
}

/// 生产环境这一次读取的全部工作：打开目录、核对设备、读 `statvfs`。
fn read_workspace_sample() -> ReadOutcome {
    let bytes = read_workspace_filesystem()?;
    Ok(WorkspaceFilesystemSample {
        total_bytes: bytes.total,
        used_bytes: bytes.used,
        available_bytes: bytes.available,
        sampled_at_unix_ms: chrono::Utc::now().timestamp_millis(),
    })
}

#[cfg(unix)]
fn read_workspace_filesystem() -> Result<FilesystemBytes, SampleError> {
    read_filesystem_at(
        Path::new(shared_types::paths::COMPUTER_AGENT_MOUNT_ROOT),
        Path::new("/"),
    )
}

#[cfg(not(unix))]
fn read_workspace_filesystem() -> Result<FilesystemBytes, SampleError> {
    Err(SampleError::Unsupported)
}

/// 打开 `workspace` 和 `root` 两个目录，确认它们不在同一个文件系统上，再对
/// **已经打开的** `workspace` 读 `statvfs`。
///
/// 两点讲究：
/// - 打开 `workspace` 时不跟随末级符号链接。先校验一个路径、再对同一个路径
///   字符串读统计，中间路径可能已经被替换；拿着已打开的目录读就没有这个缝。
/// - 设备号相同说明卷没挂上。这个检查只防漏挂，不证明挂上的是哪个用户的卷。
#[cfg(unix)]
fn read_filesystem_at(workspace: &Path, root: &Path) -> Result<FilesystemBytes, SampleError> {
    use rustix::fs::{self, OFlags};

    let directory_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let workspace_dir = open_directory(workspace, directory_flags | OFlags::NOFOLLOW)?;
    let root_dir = open_directory(root, directory_flags)?;
    let workspace_stat = fs::fstat(&workspace_dir).map_err(io_error)?;
    let root_stat = fs::fstat(&root_dir).map_err(io_error)?;
    if device_id(workspace_stat.st_dev) == device_id(root_stat.st_dev) {
        return Err(SampleError::NotMounted);
    }
    let stat = fs::fstatvfs(&workspace_dir).map_err(io_error)?;
    filesystem_bytes(&FsCounts::from(stat))
}

#[cfg(unix)]
fn io_error(errno: rustix::io::Errno) -> SampleError {
    SampleError::Io(errno.into())
}

/// 打开一个目录。路径是符号链接、或者不是目录，单独归为一类：这不是"读不到"，
/// 是工作区路径的形态和预期不符。
#[cfg(unix)]
fn open_directory(
    path: &Path,
    flags: rustix::fs::OFlags,
) -> Result<rustix::fd::OwnedFd, SampleError> {
    rustix::fs::open(path, flags, rustix::fs::Mode::empty()).map_err(|errno| match errno {
        rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR => SampleError::NotDirectory,
        other => io_error(other),
    })
}

/// 设备号在不同平台上宽度不同，统一成 `u64` 再比。
#[cfg(unix)]
fn device_id<T>(device: T) -> u64
where
    u64: TryFrom<T>,
{
    u64::try_from(device).unwrap_or(u64::MAX)
}

/// `statvfs` 里这次要用的四个计数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FsCounts {
    blocks: u64,
    blocks_free: u64,
    blocks_available: u64,
    frsize: u64,
}

#[cfg(unix)]
impl From<rustix::fs::StatVfs> for FsCounts {
    fn from(stat: rustix::fs::StatVfs) -> Self {
        Self {
            blocks: stat.f_blocks,
            blocks_free: stat.f_bfree,
            blocks_available: stat.f_bavail,
            frsize: stat.f_frsize,
        }
    }
}

/// 一次采样换算出来的三个字节数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FilesystemBytes {
    total: u64,
    used: u64,
    available: u64,
}

/// 把 `statvfs` 的计数换算成字节。任何一项说不通都返回错误，不输出半组数字。
fn filesystem_bytes(counts: &FsCounts) -> Result<FilesystemBytes, SampleError> {
    let FsCounts {
        blocks,
        blocks_free,
        blocks_available,
        frsize,
    } = *counts;
    if frsize == 0 {
        return Err(SampleError::Inconsistent {
            detail: "f_frsize is zero",
        });
    }
    if blocks < blocks_free {
        return Err(SampleError::Inconsistent {
            detail: "f_bfree exceeds f_blocks",
        });
    }
    if blocks_available > blocks_free {
        return Err(SampleError::Inconsistent {
            detail: "f_bavail exceeds f_bfree",
        });
    }
    let bytes_per_block = |blocks: u64| {
        blocks.checked_mul(frsize).ok_or(SampleError::Inconsistent {
            detail: "byte count overflows u64",
        })
    };
    let total = bytes_per_block(blocks)?;
    let used = bytes_per_block(blocks - blocks_free)?;
    let available = bytes_per_block(blocks_available)?;
    if total == 0 {
        return Err(SampleError::Inconsistent {
            detail: "filesystem reports zero blocks",
        });
    }
    Ok(FilesystemBytes {
        total,
        used,
        available,
    })
}

#[cfg(test)]
mod tests;
