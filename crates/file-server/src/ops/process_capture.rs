//! 子进程有界输出捕获。

use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::error::{AppError, AppResult};

const MAX_CAPTURE_BYTES: usize = 50 * 1024 * 1024;

/// 进程捕获错误。`NotDispatched` 证明进程从未启动；`OutcomeUnknown` 表示进程已经
/// 启动，但退出/清理结果无法确认，调用方不得把它当成普通失败继续后续写入。
#[derive(Debug)]
pub enum CaptureError {
    NotDispatched(String),
    OutcomeUnknown(String),
    /// 进程已经启动，但进程树退出/清理未确认，可能仍在运行。
    ExitUnconfirmed(String),
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotDispatched(message)
            | Self::OutcomeUnknown(message)
            | Self::ExitUnconfirmed(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for CaptureError {}

impl From<CaptureError> for AppError {
    fn from(error: CaptureError) -> Self {
        match error {
            CaptureError::NotDispatched(message) => AppError::business(message),
            CaptureError::OutcomeUnknown(message) | CaptureError::ExitUnconfirmed(message) => {
                AppError::system(message)
            }
        }
    }
}

pub struct CaptureResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

pub async fn capture_command(
    mut command: Command,
    label: &str,
    timeout: Duration,
) -> Result<CaptureResult, CaptureError> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let cancellation = process_utils::command_context::CommandContext::current()
        .map(|c| c.cancellation)
        .unwrap_or_default();
    if cancellation.is_cancelled() {
        return Err(CaptureError::NotDispatched(
            "command cancelled before spawn".into(),
        ));
    }
    let record = process_utils::command_context::CommandRecord::prepare()
        .map_err(|e| CaptureError::NotDispatched(format!("persist capture intent: {e}")))?;
    let mut child = match process_utils::guardian::spawn_owned(command, record.as_ref()).await {
        Ok(child) => child,
        Err(error) => {
            if let Some(record) = record {
                record.quiescent().map_err(|e| {
                    CaptureError::NotDispatched(format!("persist spawn failure: {e}"))
                })?;
            }
            return Err(CaptureError::NotDispatched(format!(
                "spawn {label} failed: {error}"
            )));
        }
    };
    if let Some(receipt) = &record
        && let Err(error) = receipt.running(child.id())
    {
        process_utils::command_context::retain_cleanup(Some(child), record);
        return Err(CaptureError::ExitUnconfirmed(format!(
            "persist capture owner: {error}"
        )));
    }
    let (Some(stdout), Some(stderr)) = (child.take_stdout(), child.take_stderr()) else {
        process_utils::command_context::retain_cleanup(Some(child), record);
        return Err(CaptureError::ExitUnconfirmed(format!(
            "{label} output pipe unavailable"
        )));
    };
    let stdout_task = tokio::spawn(read_bounded(stdout));
    let stderr_task = tokio::spawn(read_bounded(stderr));

    let outcome = tokio::select! {
        result = tokio::time::timeout(timeout, child.wait_root()) => match result {
            Ok(result) => result.map(Some).map_err(|e| CaptureError::OutcomeUnknown(format!("{label} wait failed: {e}"))),
            Err(_) => Ok(None),
        },
        () = cancellation.cancelled() => Err(CaptureError::OutcomeUnknown("owned capture command cancelled after spawn".into())),
    };
    let cleanup = child.stop(Duration::from_secs(1)).await;
    if matches!(
        cleanup,
        process_utils::managed_tree::StopOutcome::Unconfirmed
    ) {
        process_utils::command_context::retain_cleanup(Some(child), record);
        return Err(CaptureError::ExitUnconfirmed(
            "capture process-tree cleanup unconfirmed".into(),
        ));
    }
    if let Some(record) = record
        && let Err(error) = record.quiescent()
    {
        process_utils::command_context::retain_cleanup(None, Some(record));
        return Err(CaptureError::OutcomeUnknown(format!(
            "persist capture cleanup: {error}"
        )));
    }
    let status = outcome?;

    let stdout = join_reader(stdout_task, label, "stdout")
        .await
        .map_err(|error| CaptureError::OutcomeUnknown(error.to_string()))?;
    let mut stderr = join_reader(stderr_task, label, "stderr")
        .await
        .map_err(|error| CaptureError::OutcomeUnknown(error.to_string()))?;
    let exit_code = status
        .as_ref()
        .and_then(std::process::ExitStatus::code)
        .unwrap_or(-1);
    if status.is_none() {
        if !stderr.is_empty() && !stderr.ends_with(b"\n") {
            stderr.push(b'\n');
        }
        stderr.extend_from_slice(format!("timed out after {}s", timeout.as_secs_f64()).as_bytes());
    }
    Ok(CaptureResult {
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        exit_code,
    })
}

pub async fn run_capture(
    program: &str,
    args: &[&str],
    cwd: &std::path::Path,
    timeout_secs: u64,
) -> AppResult<(String, String, i32)> {
    let mut command = Command::new(program);
    command.args(args).current_dir(cwd);
    if let Ok(path) = std::env::var("PATH") {
        command.env("PATH", path);
    }
    if let Ok(home) = std::env::var("HOME") {
        command.env("HOME", home);
    }
    command
        .env_remove("CI")
        .env_remove("NPM_CONFIG_PRODUCTION")
        .env("NODE_ENV", "development");
    let result = capture_command(command, program, Duration::from_secs(timeout_secs)).await?;
    Ok((result.stdout, result.stderr, result.exit_code))
}

async fn read_bounded(mut reader: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut stored = Vec::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            return Ok(stored);
        }
        let remaining = MAX_CAPTURE_BYTES.saturating_sub(stored.len());
        if remaining > 0 {
            stored.extend_from_slice(&buffer[..read.min(remaining)]);
        }
        // 超限后继续 drain pipe，防止子进程因管道写满而死锁。
    }
}

async fn join_reader(
    task: tokio::task::JoinHandle<std::io::Result<Vec<u8>>>,
    label: &str,
    stream: &str,
) -> AppResult<Vec<u8>> {
    task.await
        .map_err(|error| AppError::system(format!("{label} {stream} task failed: {error}")))?
        .map_err(|error| AppError::system(format!("read {label} {stream}: {error}")))
}
