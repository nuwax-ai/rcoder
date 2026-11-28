//! Docker Compose 下的工作区磁盘统计：用户目录的已分配空间（`du`），加承载文件
//! 系统的可用空间（`statvfs`）。
//!
//! 容器里的用户目录是宿主机目录的 bind mount，`statvfs` 读到的是宿主机整块盘，
//! 所以"已用"只能遍历目录来数。这件事交给系统自带的 GNU `du`：按已分配块统计、
//! 稀疏文件按实际占用、硬链接只算一次、不跟随符号链接、隐藏目录和 `.git` 都算。
//! 它不包含"已经删除但文件还被打开"的那部分。
//!
//! 统计只在后台做，结果进观测缓存（规则见 `observation_cache`），请求路径读缓存。
//!
//! `du` 以非零退出时这一轮作废，只有一种例外：工作区正在被增删文件时，`du` 会
//! 报"文件不存在"并以 1 退出，但总量照常可用。见 [`finish`]。
//!
//! `du` 是子进程，能终止。超时或者运行时关闭时杀掉它并等它退出，确认退出之后
//! 这一轮的在途登记和名额才释放。处在不可中断 I/O 里的进程没法保证按时退出，
//! 那种情况下这一轮会一直占着，直到它真的退出——所以预算是"到点不再等结果"，
//! 不是"到点一定结束"。

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use chrono::Utc;
#[cfg(feature = "deploy-host")]
use container_runtime_api::ContainerRuntimeError;
use container_runtime_api::ContainerRuntimeResult;
use shared_types::{ServiceType, WorkspaceDirectorySample};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::Semaphore;
use tracing::debug;

use super::observation_cache::{Closing, ObservationCache, RefreshPolicy};

/// `du` 程序。用的是 GNU coreutils 的选项；镜像里换成别的实现时这条路径会降级，
/// 不会换一种统计口径。
const DU_PROGRAM: &str = "du";
/// `du` 从启动到拿到退出码的总预算。
const DU_BUDGET: Duration = Duration::from_secs(10);
/// 同时在跑的目录统计上限，一整轮算一个。
const MAX_CONCURRENT_SCANS: usize = 2;
/// 可用空间采样一次的等待上限。
const AVAILABLE_BUDGET: Duration = Duration::from_secs(2);
/// 同时还没返回的可用空间采样上限。
const MAX_CONCURRENT_AVAILABLE: usize = 8;
/// 标准输出只需要一个汇总数；超过这个长度说明跑的不是预期的 `du`。
const STDOUT_LIMIT: usize = 8 * 1024;
/// 标准错误要持续排空（不读会把子进程堵在写上），但只留末尾这么多给日志。
const STDERR_TAIL: usize = 4 * 1024;

/// 可用空间采样的名额。`statvfs` 没法中断，名额跟着真实读取走。
static AVAILABLE_PERMITS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_CONCURRENT_AVAILABLE)));

/// 生产用的目录统计缓存。
pub(crate) fn directory_cache() -> ObservationCache<WorkspaceDirectorySample> {
    ScanSpec::production().cache()
}

/// 请求路径：在范围内就读缓存，否则 `None`。只做内存操作。
pub(super) fn disk_usage_for(
    cache: &ObservationCache<WorkspaceDirectorySample>,
    identifier: &str,
    service_type: &ServiceType,
) -> ContainerRuntimeResult<Option<WorkspaceDirectorySample>> {
    if !container_runtime_api::in_computer_workspace_scope(identifier, service_type)? {
        return Ok(None);
    }
    Ok(cache.get(identifier))
}

/// 一轮目录统计需要的全部输入。
#[derive(Clone)]
struct ScanSpec {
    /// 工作区根。`None` = 按部署形态解析。
    workspace_root: Option<PathBuf>,
    du_program: String,
    du_budget: Duration,
}

impl ScanSpec {
    fn production() -> Self {
        Self {
            workspace_root: None,
            du_program: DU_PROGRAM.to_string(),
            du_budget: DU_BUDGET,
        }
    }

    fn cache(&self) -> ObservationCache<WorkspaceDirectorySample> {
        let spec = self.clone();
        ObservationCache::new(
            RefreshPolicy::standard(MAX_CONCURRENT_SCANS),
            Arc::new(move |user_id, closing| Box::pin(spec.clone().run(user_id, closing))),
        )
    }

    /// 一整轮后台统计：先 `du`，成功后取可用空间。
    async fn run(
        self,
        user_id: String,
        mut closing: Closing,
    ) -> Result<WorkspaceDirectorySample, String> {
        if closing.is_closed() {
            return Err("the runtime is shutting down".to_string());
        }
        let directory = self.workspace_dir(&user_id).await.map_err(|error| {
            format!("resolve the workspace directory of user {user_id}: {error}")
        })?;
        let used_bytes = run_du(&directory, &mut closing, &self.du_program, self.du_budget)
            .await
            .map_err(|failure| failure.to_string())?;
        let available_bytes = sample_available_space(&directory, closing).await;
        // 两个数不是同一瞬间的：采样时间记整轮完成的时刻。
        Ok(WorkspaceDirectorySample {
            used_bytes,
            available_bytes,
            sampled_at: Utc::now(),
        })
    }

    /// 用户的工作区目录，rcoder 进程视角。只解析，不创建。
    async fn workspace_dir(&self, user_id: &str) -> ContainerRuntimeResult<PathBuf> {
        if let Some(root) = &self.workspace_root {
            return Ok(root.join(user_id));
        }
        let container_path = Path::new(shared_types::paths::COMPUTER_WORKSPACE_ROOT).join(user_id);
        // deploy-host 形态：rcoder 跑在宿主机上，容器里的路径要换成宿主机路径。
        #[cfg(feature = "deploy-host")]
        if shared_types::is_deploy_host() {
            return crate::path::resolve_container_path_to_host(&container_path)
                .await
                .map_err(|error| ContainerRuntimeError::DockerError(error.to_string()));
        }
        Ok(container_path)
    }
}

/// `du` 这一轮的失败。`Display` 之后的文字进日志和缓存的失败原因。
#[derive(Debug)]
struct DuFailure {
    reason: String,
    stderr_tail: Vec<u8>,
}

impl DuFailure {
    fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            stderr_tail: Vec::new(),
        }
    }

    fn with_stderr(reason: impl Into<String>, stderr_tail: Vec<u8>) -> Self {
        Self {
            reason: reason.into(),
            stderr_tail,
        }
    }
}

impl fmt::Display for DuFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "du failed: {}", self.reason)?;
        let tail = String::from_utf8_lossy(&self.stderr_tail);
        let tail = tail.trim();
        if !tail.is_empty() {
            write!(f, " (stderr tail: {tail})")?;
        }
        Ok(())
    }
}

/// 跑一次 `du -s -x -B1 -- <目录>`，返回目录的已分配字节数。
async fn run_du(
    directory: &Path,
    closing: &mut Closing,
    du_program: &str,
    du_budget: Duration,
) -> Result<u64, DuFailure> {
    check_directory_shape(directory).await?;
    let mut child = Command::new(du_program)
        .args(["-s", "-x", "-B1", "--"])
        .arg(directory)
        // 计数不带本地化的千分位。
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // 兜底：`Child` 被放掉时至少发得出终止请求。超时和关闭的正常路径
        // 都在下面显式终止并确认退出。
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| DuFailure::new(format!("start {du_program}: {error}")))?;
    let Some(stdout) = child.stdout.take() else {
        return Err(DuFailure::new("du stdout was not captured"));
    };
    let Some(stderr) = child.stderr.take() else {
        return Err(DuFailure::new("du stderr was not captured"));
    };

    let deadline = tokio::time::sleep(du_budget);
    tokio::pin!(deadline);
    tokio::select! {
        collected = collect(&mut child, stdout, stderr) => match collected {
            Ok((output, stderr_tail, stderr_kind, status)) => {
                finish(&output, stderr_tail, stderr_kind, status)
            }
            Err(error) => {
                // 输出读不下去（超长，或者读本身出错）时子进程还在跑：
                // 先终止并确认退出，再报错。
                terminate(&mut child).await;
                Err(DuFailure::new(format!(
                    "could not read its output: {error}"
                )))
            }
        },
        () = deadline.as_mut() => {
            terminate(&mut child).await;
            Err(DuFailure::new(format!(
                "did not finish within its {} ms budget",
                u64::try_from(du_budget.as_millis()).unwrap_or(u64::MAX)
            )))
        }
        () = closing.wait() => {
            terminate(&mut child).await;
            Err(DuFailure::new("abandoned: the runtime is shutting down"))
        }
    }
}

/// 工作区目录的形态要和预期一致。目录不存在也不创建：这里只统计，不改磁盘。
async fn check_directory_shape(directory: &Path) -> Result<(), DuFailure> {
    let shown = directory.display().to_string();
    let metadata = tokio::fs::symlink_metadata(directory)
        .await
        .map_err(|error| {
            DuFailure::new(format!(
                "workspace path {shown} cannot be inspected: {error}"
            ))
        })?;
    if metadata.file_type().is_symlink() {
        // 末级是符号链接时不去跟：跟过去可能数到别处，或者把整块盘的剩余
        // 当成这个用户的占用。
        return Err(DuFailure::new(format!(
            "workspace path {shown} is a symbolic link"
        )));
    }
    if !metadata.is_dir() {
        return Err(DuFailure::new(format!(
            "workspace path {shown} is not a directory"
        )));
    }
    Ok(())
}

/// 读完两路输出并等到退出。两个管道同时读：先读完一路再读另一路的话，另一路
/// 写满了没人读，子进程就卡死在那儿。
async fn collect(
    child: &mut Child,
    stdout: ChildStdout,
    stderr: ChildStderr,
) -> std::io::Result<(Vec<u8>, Vec<u8>, StderrKind, ExitStatus)> {
    let mut classifier = StderrClassifier::default();
    let (output, stderr_tail) = tokio::try_join!(
        read_up_to(stdout, STDOUT_LIMIT),
        read_stderr(stderr, &mut classifier)
    )?;
    let status = child.wait().await?;
    Ok((output, stderr_tail, classifier.kind, status))
}

/// 一直读到结束，总量超过 `limit` 就报错。
async fn read_up_to<R: AsyncRead + Unpin>(mut reader: R, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            return Ok(buffer);
        }
        if buffer.len() + read > limit {
            return Err(std::io::Error::other("output exceeded the size limit"));
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

/// 一直读到 `du` 的标准错误结束（不读会把子进程堵住）。每一行都交给 `classifier`，
/// 但只保留末尾 [`STDERR_TAIL`] 个字节给日志。
async fn read_stderr<R: AsyncRead + Unpin>(
    mut reader: R,
    classifier: &mut StderrClassifier,
) -> std::io::Result<Vec<u8>> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        classifier.push(&chunk[..read]);
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.len() > STDERR_TAIL {
            let excess = buffer.len() - STDERR_TAIL;
            buffer.drain(..excess);
        }
    }
    classifier.finish_line();
    Ok(buffer)
}

/// `du` 的标准错误属于哪一类。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum StderrKind {
    /// 一行都没有。
    #[default]
    Empty,
    /// 每一行都是"遍历中途文件没了"。
    OnlyVanished,
    /// 有别的内容。
    Other,
}

/// "遍历中途文件没了"的依据：`du` 的诊断以系统错误的原因结尾。只要原因是
/// `No such file or directory`，就是它走到某个条目时那个条目已经被删了。
///
/// 只看结尾的原因，不看前面的 `cannot access`：目录消失时 `du` 的措辞可能不同，
/// 但原因一定是这一句。`du` 以 `LC_ALL=C` 启动，文案是英文。
const VANISHED_REASON: &[u8] = b": No such file or directory";

/// 一行诊断的长度上限。路径再长也远到不了这里；超了就按"不是文件没了"处理。
const MAX_DIAGNOSTIC_LINE: usize = 64 * 1024;

/// 边排空边归类 `du` 的标准错误。
///
/// 归类看的是全部输出，不是留给日志的那一小段尾巴：尾巴里只剩"文件没了"，不能
/// 说明前面没有权限错误。
#[derive(Default)]
struct StderrClassifier {
    kind: StderrKind,
    line: Vec<u8>,
    line_overflowed: bool,
}

impl StderrClassifier {
    fn push(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if byte == b'\n' {
                self.finish_line();
            } else if self.line.len() < MAX_DIAGNOSTIC_LINE {
                self.line.push(byte);
            } else {
                self.line_overflowed = true;
            }
        }
    }

    /// 一行结束（或者输出结束）：按这一行更新归类。
    fn finish_line(&mut self) {
        if !self.line.is_empty() {
            let vanished = !self.line_overflowed && self.line.ends_with(VANISHED_REASON);
            self.kind = match (self.kind, vanished) {
                (StderrKind::Empty, true) | (StderrKind::OnlyVanished, true) => {
                    StderrKind::OnlyVanished
                }
                _ => StderrKind::Other,
            };
        }
        self.line.clear();
        self.line_overflowed = false;
    }
}

/// `du` 因为遍历中途遇到问题而退出时的退出码（GNU coreutils：0 正常，1 一般错误，
/// 2 用法错误）。
const DU_EXIT_TROUBLE: i32 = 1;

/// `collect` 的结果换算成字节数。
///
/// 退出码不是 0 时，总量可能只是"读得到的那部分"（比如某个子目录没有权限读），
/// 所以不采信。只有一种例外：工作区正在被改，`du` 走到某个条目时它刚好被删了。
/// 这时 `du` 以 1 退出并报 `No such file or directory`，但总量仍然是"遍历结束时
/// 还在盘上的东西"——被删掉的文件本来就不占空间了。工作区一有增删这种退出就很
/// 常见，按失败处理的话，磁盘变化最剧烈的时候反而拿不到数。
///
/// 例外只认"标准错误里每一行都是这一种诊断"：混进任何别的内容都还是作废。
///
/// 已知的代价：遍历中途被整个改名的子目录，这一轮会漏算（`du` 在旧名字下扑空，
/// 新名字不在它读到的那份目录快照里），下一次刷新才纠正。
fn finish(
    output: &[u8],
    stderr_tail: Vec<u8>,
    stderr_kind: StderrKind,
    status: ExitStatus,
) -> Result<u64, DuFailure> {
    let only_vanished_entries =
        status.code() == Some(DU_EXIT_TROUBLE) && stderr_kind == StderrKind::OnlyVanished;
    if !status.success() && !only_vanished_entries {
        return Err(DuFailure::with_stderr(
            format!("exited with {status}"),
            stderr_tail,
        ));
    }
    parse_du_output(output).map_err(|detail| {
        DuFailure::with_stderr(format!("unexpected output: {detail}"), stderr_tail)
    })
}

/// 解析 `du -s -B1` 的输出：一行，"<字节数>\\t<路径>"。
fn parse_du_output(output: &[u8]) -> Result<u64, String> {
    let text = std::str::from_utf8(output).map_err(|_| "not valid UTF-8".to_string())?;
    let mut lines = text.lines();
    let first = lines
        .next()
        .ok_or_else(|| "nothing was printed".to_string())?;
    if lines.next().is_some_and(|line| !line.is_empty()) {
        return Err("more than one line was printed".to_string());
    }
    let count = first
        .split_whitespace()
        .next()
        .ok_or_else(|| "the line has no byte count".to_string())?;
    count
        .parse::<u64>()
        .map_err(|_| format!("{count:?} is not a byte count"))
}

/// 请求终止并确认退出。
///
/// 已经退出的直接回收。`kill` 报错也照样 `wait`：结果未知的时候不能当它已经
/// 结束。进程处在不可中断 I/O 里时 `wait` 会一直等，这是有意的——调用方的在途
/// 登记和名额要等它返回才释放。
async fn terminate(child: &mut Child) {
    match child.try_wait() {
        Ok(Some(_)) => return,
        Ok(None) => {
            if let Err(error) = child.kill().await {
                debug!(
                    event = "workspace_du.kill_failed",
                    error = %error,
                    "kill reported an error; waiting for the process to exit anyway"
                );
            }
        }
        Err(error) => {
            debug!(
                event = "workspace_du.probe_failed",
                error = %error,
                "could not tell whether du has exited; waiting for it to exit anyway"
            );
        }
    }
    if let Err(error) = child.wait().await {
        debug!(
            event = "workspace_du.wait_failed",
            error = %error,
            "waiting for du to exit failed"
        );
    }
}

/// 承载文件系统的可用空间。采样放在阻塞线程池里并限数：文件系统卡住时
/// `statvfs` 不返回，名额跟着真实读取走。超时或者关闭就当作没有——已用不受影响。
async fn sample_available_space(directory: &Path, mut closing: Closing) -> Option<u64> {
    if closing.is_closed() {
        return None;
    }
    let permit = match Arc::clone(&AVAILABLE_PERMITS).try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            debug!(
                event = "workspace_available.skipped",
                reason = "permits_exhausted",
                "available-space sample skipped: too many reads still in flight"
            );
            return None;
        }
    };
    let directory = directory.to_path_buf();
    let sampling = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        available_space(&directory)
    });
    let sampled = tokio::time::timeout(AVAILABLE_BUDGET, sampling);
    tokio::pin!(sampled);
    tokio::select! {
        result = sampled.as_mut() => match result {
            Ok(Ok(Ok(bytes))) => Some(bytes),
            Ok(Ok(Err(error))) => {
                debug!(event = "workspace_available.failed", error = %error, "available-space sample failed");
                None
            }
            Ok(Err(error)) => {
                debug!(event = "workspace_available.task_failed", error = %error, "available-space sample task did not complete");
                None
            }
            Err(_) => {
                debug!(
                    event = "workspace_available.timed_out",
                    "available-space sample timed out; the read is still running and keeps its permit"
                );
                None
            }
        },
        () = closing.wait() => None,
    }
}

/// `f_bavail * f_frsize`：普通用户还能写入的量，与 `df` 的 Avail 相同。
#[cfg(unix)]
fn available_space(directory: &Path) -> std::io::Result<u64> {
    let stat = rustix::fs::statvfs(directory).map_err(std::io::Error::from)?;
    if stat.f_frsize == 0 {
        return Err(std::io::Error::other("f_frsize is zero"));
    }
    stat.f_bavail
        .checked_mul(stat.f_frsize)
        .ok_or_else(|| std::io::Error::other("available bytes overflow u64"))
}

#[cfg(not(unix))]
fn available_space(_directory: &Path) -> std::io::Result<u64> {
    Err(std::io::Error::other(
        "available-space sampling is not supported on this platform",
    ))
}

#[cfg(test)]
mod tests;
