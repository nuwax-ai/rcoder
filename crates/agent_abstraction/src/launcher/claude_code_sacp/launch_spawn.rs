//! Agent 子进程构建/启动与会话等待
//!
//! 从 `SacpClaudeCodeLauncher::launch` 抽出的进程构建/启动部分：
//! - 子进程构建与启动（平台 cfg 分支集中于此）
//! - stderr 读取任务
//! - session_id 等待（超时/连接失败快速通道/通道关闭三分支）

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use agent_client_protocol::schema::v1::SessionId;
use anyhow::{Context, Result};
use process_wrap::tokio::ChildWrapper;
use process_wrap::tokio::CommandWrap;
#[cfg(unix)]
use process_wrap::tokio::ProcessGroup;
#[cfg(windows)]
use process_wrap::tokio::{CreationFlags, JobObject};
use shared_types::error_codes;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
#[cfg(windows)]
use windows::Win32::System::Threading::PROCESS_CREATION_FLAGS;

#[cfg(windows)]
use super::super::windows_launch::CREATE_NO_WINDOW_FLAG;
use super::process::take_stdio;
use super::startup_precheck::{PrecheckSnapshot, StartupPrecheckState};

/// Agent 子进程启动结果
pub(super) struct SpawnedAgentProcess {
    pub(super) child: Box<dyn ChildWrapper>,
    pub(super) child_pid: u32,
    pub(super) stdin: tokio::process::ChildStdin,
    pub(super) stdout: tokio::process::ChildStdout,
    pub(super) stderr: tokio::process::ChildStderr,
}

/// 启动子进程（使用进程组/Job Object 来管理整个进程树）
/// Unix: ProcessGroup::leader() 创建进程组，确保能够清理所有孙进程
/// Windows: JobObject 管理进程树
pub(super) fn spawn_agent_process(
    command_path: &str,
    command_args: &[String],
    merged_envs: &HashMap<String, String>,
    project_path: &Path,
    full_command_line: &str,
) -> Result<SpawnedAgentProcess> {
    info!(
        "[SACP] Spawning subprocess: cmd=[{}], cwd={}",
        full_command_line,
        project_path.display()
    );
    let mut cmd_wrap = CommandWrap::with_new(command_path, |cmd| {
        cmd.args(command_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .current_dir(project_path);
        cmd.envs(merged_envs);
    });

    #[cfg(unix)]
    let mut child = cmd_wrap
        .wrap(ProcessGroup::leader())
        .spawn()
        .context("[SACP] Failed to start ACP subprocess")?;

    #[cfg(windows)]
    let mut child = cmd_wrap
        .wrap(CreationFlags(PROCESS_CREATION_FLAGS(CREATE_NO_WINDOW_FLAG)))
        .wrap(JobObject)
        .spawn()
        .context("[SACP] Failed to start ACP subprocess")?;

    #[cfg(not(any(unix, windows)))]
    compile_error!("neither unix nor windows");

    let child_pid = child.id().unwrap_or(0);
    info!(
        "[SACP] Claude Code ACP child process already started, PID: {}",
        child_pid
    );

    // 获取 stdio 句柄（process_wrap 使用方法访问 stdio）
    let stdin = take_stdio(child.stdin(), "stdin")?;
    let stdout = take_stdio(child.stdout(), "stdout")?;
    let stderr = take_stdio(child.stderr(), "stderr")?;

    Ok(SpawnedAgentProcess {
        child,
        child_pid,
        stdin,
        stdout,
        stderr,
    })
}

/// 🔥 立即启动 stderr 读取任务（在 session_id 等待之前）
/// 这样即使子进程在初始化阶段就退出，也能捕获 stderr 输出
pub(super) fn spawn_stderr_reader(
    stderr: tokio::process::ChildStderr,
    cancel_token: &CancellationToken,
) -> (
    tokio::task::JoinHandle<()>,
    Arc<std::sync::Mutex<Vec<String>>>,
) {
    let cancel_token_for_stderr = cancel_token.clone();
    let stderr_output_shared = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let stderr_output_clone = stderr_output_shared.clone();
    let stderr_task_handle: tokio::task::JoinHandle<()> = tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut lines = BufReader::new(stderr).lines();

        loop {
            tokio::select! {
                biased; // 优先检查取消信号

                _ = cancel_token_for_stderr.cancelled() => {
                    debug!("[SACP] stderr cancel received");
                    break;
                }
                result = lines.next_line() => {
                    match result {
                        Ok(Some(line)) if !line.trim().is_empty() => {
                            warn!("[SACP] ACP Agent stderr: {}", line.trim());
                            // 存储 stderr 输出，用于错误传播
                            if let Ok(mut buf) = stderr_output_clone.lock() {
                                buf.push(line.trim().to_string());
                                // 限制最多存储 20 行，避免内存膨胀
                                if buf.len() > 20 {
                                    buf.remove(0);
                                }
                            }
                        }
                        Ok(Some(_)) => {} // 空行，忽略
                        Ok(None) => break, // EOF
                        Err(e) => {
                            error!("[SACP] read stderr failed: {}", e);
                            break;
                        }
                    }
                }
            }
        }
    });
    (stderr_task_handle, stderr_output_shared)
}

/// 在总创建 deadline 内观察会话 ID 或连接错误；调用者统一停止并回收子进程。
#[allow(clippy::too_many_arguments)]
pub(super) async fn wait_for_session_id(
    project_id: &str,
    session_create_timeout_secs: u64,
    session_id_rx: tokio::sync::oneshot::Receiver<SessionId>,
    mut connection_failed_rx: tokio::sync::oneshot::Receiver<String>,
    connection_task_handle: &tokio::task::JoinHandle<()>,
    stderr_output_shared: &Arc<std::sync::Mutex<Vec<String>>>,
    connection_error_shared: &Arc<std::sync::Mutex<Option<String>>>,
    precheck: &StartupPrecheckState,
    full_command_line: &str,
    child_pid: u32,
    creation_deadline: tokio::time::Instant,
) -> Result<SessionId> {
    info!(
        "[SACP] Waiting for session_id from ACP agent, project_id={}, timeout={}s",
        project_id, session_create_timeout_secs
    );
    let session_id = match tokio::time::timeout_at(
        creation_deadline,
        async {
            tokio::select! {
                result = session_id_rx => {
                    match result {
                        Ok(sid) => Ok(Ok(sid)),
                        Err(e) => Ok(Err(anyhow::anyhow!("channel dropped: {}", e))),
                    }
                }
                failed = &mut connection_failed_rx => {
                    match failed {
                        Ok(err_msg) => Err(anyhow::anyhow!("{}", err_msg)),
                        Err(_) => Ok(Err(anyhow::anyhow!("connection ended without session_id or error"))),
                    }
                }
            }
        },
    )
    .await
    {
        Ok(Ok(Ok(session_id))) => {
            info!(
                "[SACP] Received session_id from ACP agent: {}, project_id={}",
                session_id, project_id
            );
            session_id
        }
        Err(_timeout_elapsed) => {
            // 总创建预算耗尽，连接任务仍可能在等待 ACP 回复。
            let stderr_info = stderr_output_shared.lock().ok()
                .map(|buf| buf.join("\n"))
                .filter(|s| !s.is_empty())
                .map(|s| format!("; stderr: {}", s))
                .unwrap_or_default();
            // 预检预算（25 秒）通常远小于这段等待；但 deadline 也可能只剩一小段，
            // 或者预检已被取消，所以这里读到的是当时的快照，允许出现“未完成”。
            let snapshot = precheck.snapshot();
            error!(
                "[SACP] Agent initialization timeout ({}s), project_id={}, command=[{}], child_pid={}, precheck: {}{} stderr={}",
                session_create_timeout_secs,
                project_id,
                full_command_line,
                child_pid,
                snapshot.summary(),
                precheck_hints(&snapshot),
                stderr_info
            );
            // 只结束协议任务。caller 持有 lifecycle guard，负责发信号和真实
            // child.wait；这里不能在 reaper 之外使用可能已被复用的裸 PID。
            connection_task_handle.abort();
            return Err(anyhow::anyhow!(
                "{}: agent initialization timeout ({}s){}{}",
                error_codes::get_i18n_message_default("error.agent_init_timeout"),
                session_create_timeout_secs,
                precheck_error_text(&snapshot),
                stderr_info
            ));
        }
        Ok(Err(e)) => {
            // 连接任务主动报告了失败，立即返回
            let err_str = e.to_string();
            let stderr_info = stderr_output_shared.lock().ok()
                .map(|buf| buf.join("\n"))
                .filter(|s| !s.is_empty())
                .map(|s| format!("; stderr: {}", s))
                .unwrap_or_default();
            let clean_msg = err_str
                .strip_prefix("connection failed: ")
                .unwrap_or(&err_str);
            error!(
                "[SACP] Agent connection failed early: project_id={}, error={}, stderr={}",
                project_id, err_str, stderr_info
            );
            return Err(anyhow::anyhow!(
                "Agent process failed: {}{}",
                clean_msg,
                stderr_info
            ));
        }
        Ok(Ok(Err(e))) => {
            // channel dropped — 读取连接任务的实际错误原因
            let connection_error = connection_failed_rx.try_recv().ok().or_else(|| {
                connection_error_shared.lock().ok().and_then(|guard| guard.clone())
            }).unwrap_or_else(|| "unknown error".to_string());
            // 读取 stderr 输出
            let stderr_info = stderr_output_shared.lock().ok()
                .map(|buf| buf.join("\n"))
                .filter(|s| !s.is_empty())
                .map(|s| format!("; stderr: {}", s))
                .unwrap_or_default();
            error!(
                "[SACP] session_id channel dropped (connection task failed): recv_error={}, actual_error={}, project_id={}",
                e, connection_error, project_id
            );
            // 连接任务已自行结束，无需 abort
            return Err(anyhow::anyhow!(
                "{}: {}{}",
                error_codes::get_i18n_message_default("error.agent_init_timeout"),
                connection_error,
                stderr_info
            ));
        }
    };

    info!(
        "[SACP] Claude Code ACP Agent service started successfully, session ID: {}",
        session_id
    );

    Ok(session_id)
}

/// 超时日志里接在预检摘要后面的排查提示；没有失败项时为空串。
fn precheck_hints(snapshot: &PrecheckSnapshot) -> String {
    let hints = snapshot.hints();
    if hints.is_empty() {
        return String::new();
    }
    format!("。提示：{}", hints.join(" "))
}

/// 返回给调用方的超时错误里附带的预检结论（含前导分隔符），文案走 i18n。
fn precheck_error_text(snapshot: &PrecheckSnapshot) -> String {
    format!(
        "; {}",
        error_codes::get_agent_init_timeout_precheck_message(
            &snapshot.model_verdict(),
            &snapshot.inotify_verdict(),
            shared_types::DEFAULT_LOCALE
        )
    )
}

#[cfg(test)]
mod startup_error_tests {
    use super::super::startup_precheck::{InotifyFailureKind, InotifyOutcome, ModelOutcome};
    use super::*;

    #[tokio::test]
    async fn queued_setup_error_survives_the_unassigned_identity_sender_closing() {
        let connection = tokio::spawn(async {});
        for _ in 0..64 {
            let (sid_tx, sid_rx) = tokio::sync::oneshot::channel();
            let (failed_tx, failed_rx) = tokio::sync::oneshot::channel();
            let cause =
                "ACP session response contained a preparation state instead of a session ID";
            failed_tx.send(cause.to_owned()).unwrap();
            drop(sid_tx);
            let error = wait_for_session_id(
                "owned-project",
                10,
                sid_rx,
                failed_rx,
                &connection,
                &Arc::new(std::sync::Mutex::new(Vec::new())),
                &Arc::new(std::sync::Mutex::new(None)),
                &StartupPrecheckState::default(),
                "controlled-acp",
                42,
                tokio::time::Instant::now() + std::time::Duration::from_secs(10),
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains(cause), "{error}");
            assert!(!error.to_string().contains("unknown error"));
        }
        connection.await.unwrap();
    }

    /// 初始化超时的错误和日志要带上当时已有的预检结论与 agent stderr，
    /// 排查人不必再翻前后的日志拼因果。
    #[tokio::test]
    async fn init_timeout_error_carries_precheck_verdicts_and_stderr() {
        let (sid_tx, sid_rx) = tokio::sync::oneshot::channel();
        let (failed_tx, failed_rx) = tokio::sync::oneshot::channel();
        let connection = tokio::spawn(std::future::pending());
        let stderr_output = Arc::new(std::sync::Mutex::new(vec![
            "watcher backend selected".to_owned(),
            "then silence".to_owned(),
        ]));
        let precheck = StartupPrecheckState::default();
        precheck.record_inotify(InotifyOutcome::Failed {
            uid: 0,
            errno: "EMFILE".to_owned(),
            raw: 24,
            kind: InotifyFailureKind::UserInstanceOrFdLimit,
        });
        precheck.record_model(ModelOutcome::Ok);

        let error = wait_for_session_id(
            "project-146",
            100,
            sid_rx,
            failed_rx,
            &connection,
            &stderr_output,
            &Arc::new(std::sync::Mutex::new(None)),
            &precheck,
            "nuwaxcode acp",
            31316,
            tokio::time::Instant::now(),
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(
            error.contains("agent initialization timeout (100s)"),
            "{error}"
        );
        assert!(
            error.contains("; Startup precheck: model endpoint ok, inotify failed (EMFILE)."),
            "{error}"
        );
        assert!(
            error.contains("; stderr: watcher backend selected\nthen silence"),
            "{error}"
        );
        drop(sid_tx);
        drop(failed_tx);
        connection.await.unwrap_err();
    }
}
