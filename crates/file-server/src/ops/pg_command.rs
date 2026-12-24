//! 类型化 PostgreSQL 命令的无 shell 执行（dev 容器 file-server 的 `pg-command` 接口内核）。
//!
//! 与 [`crate::ops::exec`] 的 `execute-command`（任意 `sh -c`）不同：这里只接受
//! [`shared_types::pg_command::PgCommand`]，按变体用显式 argv 直接起 `psql`/`pg_dump`
//! 进程，控制流（就绪轮询、apply 分组执行与结果标记）在 Rust 里实现。
//!
//! 等价性契约：每个变体的进程、参数、stdout 标记行与退出码语义，和
//! [`PgCommand::shell`] 渲染出的 `sh -c` 脚本（prod/平台 exec 通道）一致——rcoder 侧
//! 用同一套解析逻辑（[`shared_types::pg_utils::parse_pg_apply_markers`]）。
//!
//! 安全边界：请求里的 SQL 只有 `ApplySchema` 原样使用（调用方生成的 DDL，且经
//! heredoc/NUL 校验）；`DatabaseExists`/`CreateDatabase` 的 SQL 由容器侧按白名单标识符
//! 重新拼装，不信任请求文本；`database`/`owner` 执行前再过一次白名单。

use std::time::Duration;

use shared_types::PG_COMMAND_MAX_TIMEOUT_SECS;
use shared_types::pg_command::{
    EXIT_DOWNLOAD_HTTP_STATUS, EXIT_DOWNLOAD_LOCAL, EXIT_DOWNLOAD_OVERSIZED, EXIT_DOWNLOAD_STOPPED,
    EXIT_DOWNLOAD_TIMEOUT, EXIT_DOWNLOAD_TRANSPORT, PgCommand, alter_password_sql,
    create_database_sql, create_role_sql, database_exists_sql, role_exists_sql,
    verify_credentials_process,
};
use shared_types::pg_utils::{
    PG_APPLY_CC_OK_PREFIX, PG_APPLY_CC_RC_PREFIX, PG_APPLY_EXIT_ENV_ERROR, PG_APPLY_TX_RC_PREFIX,
    PG_SCHEMA_DUMP_FLAGS,
};

/// 命令执行结果（退出码 + 输出，与 runtime exec 的 `ExecResult` 对齐）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgCommandOutcome {
    pub exit_code: i64,
    pub stdout: String,
    pub stderr: String,
}

/// 单次进程调用规格：由命令变体 + 容器 PG 身份决定，测试可直接断言。
/// 凭据只经 `env`（`PGPASSWORD`）传入，不进 argv。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProcessSpec {
    pub label: &'static str,
    pub program: &'static str,
    pub args: Vec<String>,
    /// 追加的环境变量（如 `PGPASSWORD`、`PGCONNECT_TIMEOUT`）。
    pub env: Vec<(String, String)>,
    /// 显式移除的环境变量（如 `PGHOSTADDR`、`PGSERVICE`，避免环境里的连接参数干扰）。
    pub env_remove: Vec<String>,
}

/// 快照下载器抽象：生产实现走 HTTP 客户端（仅 http/https、重定向同限、限大小/超时）；
/// 测试用替身。退出码契约与 shell 形态（curl 脚本）一致，见 `shared_types::pg_command::EXIT_DOWNLOAD_*`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadFailure {
    pub exit_code: i64,
    pub message: String,
}

#[async_trait::async_trait]
pub trait SnapshotFetcher: Send + Sync {
    async fn fetch(
        &self,
        url: &str,
        max_bytes: usize,
        timeout: Duration,
    ) -> Result<String, DownloadFailure>;
}

/// 快照下载失败 → 命令结果（退出码即契约，stdout 为空）。
fn download_outcome(failure: DownloadFailure) -> PgCommandOutcome {
    PgCommandOutcome {
        exit_code: failure.exit_code,
        stdout: String::new(),
        stderr: failure.message,
    }
}

/// 单次进程的结果（退出码 + 输出）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessResult {
    pub exit_code: i64,
    pub stdout: String,
    pub stderr: String,
}

/// 进程派发结果中的错误证据：未启动与已启动但退出未确认必须分开。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessDispatchError {
    NotDispatched(String),
    OutcomeUnknown(String),
    ExitUnconfirmed(String),
}

impl std::fmt::Display for ProcessDispatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotDispatched(message)
            | Self::OutcomeUnknown(message)
            | Self::ExitUnconfirmed(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for ProcessDispatchError {}

/// PG 命令执行错误。HTTP handler 据此选择“明确拒绝”与“结果未知”信封。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PgCommandExecutionError {
    Validation(String),
    NotDispatched(String),
    OutcomeUnknown(String),
    ExitUnconfirmed(String),
}

impl std::fmt::Display for PgCommandExecutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Validation(message)
            | Self::NotDispatched(message)
            | Self::OutcomeUnknown(message)
            | Self::ExitUnconfirmed(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for PgCommandExecutionError {}

impl From<ProcessDispatchError> for PgCommandExecutionError {
    fn from(error: ProcessDispatchError) -> Self {
        match error {
            ProcessDispatchError::NotDispatched(message) => Self::NotDispatched(message),
            ProcessDispatchError::OutcomeUnknown(message) => Self::OutcomeUnknown(message),
            ProcessDispatchError::ExitUnconfirmed(message) => Self::ExitUnconfirmed(message),
        }
    }
}

/// 进程派发抽象：生产实现走 [`super::process_capture::capture_command`]（超时终止
/// 进程树、输出有界读取）；测试用替身编排结果，不依赖真实 PostgreSQL。
#[async_trait::async_trait]
pub trait PgProcessRunner: Send + Sync {
    /// `timeout` 为本次进程的执行上限；超时由实现负责终止并以非零退出码汇报。
    async fn run(
        &self,
        spec: ProcessSpec,
        timeout: Duration,
    ) -> Result<ProcessResult, ProcessDispatchError>;
}

/// 容器内 PG 身份（镜像 ENV `POSTGRES_USER`/`POSTGRES_DB`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgContainerEnv {
    pub user: String,
    pub database: String,
}

impl PgContainerEnv {
    /// 从当前进程环境读取；缺失即错误（Fail Fast，不猜测默认库）。
    pub fn from_process_env() -> Result<Self, String> {
        let read = |key: &str| {
            std::env::var(key)
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("container environment {key} is not set"))
        };
        Ok(Self {
            user: read("POSTGRES_USER")?,
            database: read("POSTGRES_DB")?,
        })
    }
}

/// 预算耗尽时整个命令的退出码（进程被终止的约定值，区别于 psql 自身的 0/1/3）。
const EXIT_TIMED_OUT: i64 = -1;

/// 执行一条类型化命令。`timeout_secs` 是整条命令（含 apply 的多步）的总预算；
/// 每一步进程拿剩余预算，预算耗尽即以 [`EXIT_TIMED_OUT`] 结束。
pub async fn execute_pg_command(
    command: &PgCommand,
    env: &PgContainerEnv,
    timeout_secs: u64,
    runner: &dyn PgProcessRunner,
    fetcher: &dyn SnapshotFetcher,
) -> Result<PgCommandOutcome, String> {
    execute_pg_command_typed(command, env, timeout_secs, runner, fetcher)
        .await
        .map_err(|error| error.to_string())
}

/// 结构化错误入口：调用方需要区分“未派发”和“已派发但退出未确认”。
pub async fn execute_pg_command_typed(
    command: &PgCommand,
    env: &PgContainerEnv,
    timeout_secs: u64,
    runner: &dyn PgProcessRunner,
    fetcher: &dyn SnapshotFetcher,
) -> Result<PgCommandOutcome, PgCommandExecutionError> {
    let timeout_secs = timeout_secs.clamp(1, PG_COMMAND_MAX_TIMEOUT_SECS);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    execute_pg_command_until(command, env, timeout_secs, deadline, runner, fetcher).await
}

/// 使用调用方给定的单调期限执行命令。HTTP handler 在收到请求时把绝对 wall-clock
/// 期限转成单调期限，worker 调度延迟不会重新延长它。
pub async fn execute_pg_command_until(
    command: &PgCommand,
    env: &PgContainerEnv,
    timeout_secs: u64,
    deadline: tokio::time::Instant,
    runner: &dyn PgProcessRunner,
    fetcher: &dyn SnapshotFetcher,
) -> Result<PgCommandOutcome, PgCommandExecutionError> {
    command
        .validate()
        .map_err(PgCommandExecutionError::Validation)?;
    let now = tokio::time::Instant::now();
    if now >= deadline {
        return Err(PgCommandExecutionError::NotDispatched(
            "command deadline expired before dispatch".into(),
        ));
    }
    let timeout_secs = timeout_secs.clamp(1, PG_COMMAND_MAX_TIMEOUT_SECS);
    let wait_deadline = match command {
        PgCommand::WaitReady { timeout_secs } => Some(
            now + Duration::from_secs((*timeout_secs as u64).clamp(1, PG_COMMAND_MAX_TIMEOUT_SECS)),
        ),
        PgCommand::CurrentDatabase
        | PgCommand::DumpSchema { .. }
        | PgCommand::ApplySchema { .. }
        | PgCommand::DatabaseExists { .. }
        | PgCommand::CreateDatabase { .. }
        | PgCommand::DownloadSnapshot { .. }
        | PgCommand::RunSqlFile { .. }
        | PgCommand::ApplySqlScript { .. }
        | PgCommand::VerifyCredentials { .. }
        | PgCommand::RoleExists { .. }
        | PgCommand::AlterPassword { .. }
        | PgCommand::CreateRole { .. } => None,
    };
    let deadline = wait_deadline.map_or(deadline, |wait| deadline.min(wait));
    let budget = || -> Duration { deadline.saturating_duration_since(tokio::time::Instant::now()) };
    let database = |requested: Option<&str>| {
        requested
            .map(str::to_owned)
            .unwrap_or_else(|| env.database.clone())
    };
    let user = env.user.clone();
    match command {
        PgCommand::WaitReady { .. } => {
            // 每秒探测一次业务库可连；输出丢弃，与 shell 版 `>/dev/null 2>&1` 一致。
            loop {
                if tokio::time::Instant::now() >= deadline {
                    return Ok(PgCommandOutcome {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: format!("postgres or business db {} not ready", env.database),
                    });
                }
                let spec = ProcessSpec {
                    label: "pg-wait-ready",
                    program: "psql",
                    args: vec![
                        "-h".into(),
                        "/var/run/postgresql".into(),
                        "-U".into(),
                        user.clone(),
                        "-d".into(),
                        env.database.clone(),
                        "-tAc".into(),
                        "select 1".into(),
                    ],
                    ..Default::default()
                };
                let probe = runner
                    .run(spec, budget().min(Duration::from_secs(30)))
                    .await;
                if matches!(probe, Ok(ProcessResult { exit_code: 0, .. })) {
                    return Ok(PgCommandOutcome {
                        exit_code: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                    });
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        PgCommand::CurrentDatabase => {
            run_single(
                runner,
                ProcessSpec {
                    label: "pg-current-database",
                    program: "psql",
                    args: vec![
                        "-X".into(),
                        "-U".into(),
                        user,
                        "-d".into(),
                        database(None),
                        "-tAc".into(),
                        "select current_database()".into(),
                    ],
                    ..Default::default()
                },
                budget(),
            )
            .await
        }
        PgCommand::DumpSchema {
            database: requested,
        } => {
            let mut args = vec![
                "-U".into(),
                user,
                "-d".into(),
                database(requested.as_deref()),
            ];
            args.extend(PG_SCHEMA_DUMP_FLAGS.split(' ').map(str::to_owned));
            run_single(
                runner,
                ProcessSpec {
                    label: "pg-dump-schema",
                    program: "pg_dump",
                    args,
                    ..Default::default()
                },
                budget(),
            )
            .await
        }
        PgCommand::DatabaseExists { database: name } => {
            run_single(
                runner,
                ProcessSpec {
                    label: "pg-database-exists",
                    program: "psql",
                    args: vec![
                        "-U".into(),
                        user,
                        "-d".into(),
                        "postgres".into(),
                        "-tAc".into(),
                        database_exists_sql(name),
                    ],
                    ..Default::default()
                },
                budget(),
            )
            .await
        }
        PgCommand::CreateDatabase {
            database: name,
            owner,
        } => {
            run_single(
                runner,
                ProcessSpec {
                    label: "pg-create-database",
                    program: "psql",
                    args: vec![
                        "-U".into(),
                        user,
                        "-d".into(),
                        "postgres".into(),
                        "-v".into(),
                        "ON_ERROR_STOP=1".into(),
                        "-c".into(),
                        create_database_sql(name, owner.as_deref()),
                    ],
                    ..Default::default()
                },
                budget(),
            )
            .await
        }
        PgCommand::DownloadSnapshot {
            url,
            max_bytes,
            timeout_secs,
        } => {
            let budget = deadline.min(
                now + Duration::from_secs(
                    (*timeout_secs as u64).clamp(1, PG_COMMAND_MAX_TIMEOUT_SECS),
                ),
            );
            let remaining = budget
                .checked_duration_since(tokio::time::Instant::now())
                .unwrap_or_default()
                .max(Duration::from_secs(1));
            Ok(match fetcher.fetch(url, *max_bytes, remaining).await {
                Ok(body) => PgCommandOutcome {
                    exit_code: 0,
                    stdout: body,
                    stderr: String::new(),
                },
                Err(failure) => download_outcome(failure),
            })
        }
        PgCommand::RunSqlFile { app_id, path } => {
            // 容器内按 app_id 解析代码根；路径已在契约层按段白名单校验（无 `..`）
            let full = format!("{}/{}", shared_types::paths::app_code_root(app_id), path);
            run_single(
                runner,
                ProcessSpec {
                    label: "pg-run-sql-file",
                    program: "psql",
                    args: vec![
                        "-U".into(),
                        user,
                        "-d".into(),
                        database(None),
                        "--set".into(),
                        "ON_ERROR_STOP=on".into(),
                        "-f".into(),
                        full,
                    ],
                    ..Default::default()
                },
                budget(),
            )
            .await
        }
        PgCommand::ApplySqlScript { sql } => {
            // 过滤后的包内 SQL：0600 临时文件 → psql -f → 随句柄销毁删除
            let mut file = match tempfile::Builder::new()
                .prefix("rcoder-sql-script.")
                .tempfile()
            {
                Ok(file) => file,
                Err(error) => {
                    return Ok(PgCommandOutcome {
                        exit_code: PG_APPLY_EXIT_ENV_ERROR,
                        stdout: String::new(),
                        stderr: format!("create sql script file: {error}\n"),
                    });
                }
            };
            if let Err(error) = write_apply_file(&mut file, sql) {
                return Ok(PgCommandOutcome {
                    exit_code: PG_APPLY_EXIT_ENV_ERROR,
                    stdout: String::new(),
                    stderr: format!("write sql script file: {error}\n"),
                });
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(timed_out(timeout_secs, String::new(), String::new()));
            }
            let path = file.path().to_string_lossy().to_string();
            let outcome = dispatch(
                runner,
                ProcessSpec {
                    label: "pg-apply-sql-script",
                    program: "psql",
                    args: vec![
                        "-X".into(),
                        "-q".into(),
                        "-U".into(),
                        user.clone(),
                        "-d".into(),
                        database(None),
                        "-v".into(),
                        "ON_ERROR_STOP=on".into(),
                        "-f".into(),
                        path,
                    ],
                    ..Default::default()
                },
                budget(),
            )
            .await?;
            Ok(outcome.into())
        }
        PgCommand::VerifyCredentials { username, password } => {
            let (args, env) = verify_credentials_process(username, password);
            let spec = ProcessSpec {
                label: "pg-verify-credentials",
                program: "psql",
                args,
                env: env
                    .into_iter()
                    .map(|(key, value)| (key.to_owned(), value))
                    .collect(),
                env_remove: vec!["PGHOSTADDR".into(), "PGSERVICE".into()],
            };
            run_single(runner, spec, budget()).await
        }
        PgCommand::RoleExists { username } => {
            run_single(
                runner,
                ProcessSpec {
                    label: "pg-role-exists",
                    program: "psql",
                    args: vec![
                        "-U".into(),
                        user,
                        "-d".into(),
                        "postgres".into(),
                        "-tAc".into(),
                        role_exists_sql(username),
                    ],
                    ..Default::default()
                },
                budget(),
            )
            .await
        }
        PgCommand::AlterPassword { username, password } => {
            run_single(
                runner,
                ProcessSpec {
                    label: "pg-alter-password",
                    program: "psql",
                    args: vec![
                        "-U".into(),
                        user,
                        "-d".into(),
                        "postgres".into(),
                        "-v".into(),
                        "ON_ERROR_STOP=1".into(),
                        "-c".into(),
                        alter_password_sql(username, password),
                    ],
                    ..Default::default()
                },
                budget(),
            )
            .await
        }
        PgCommand::CreateRole { username, password } => {
            run_single(
                runner,
                ProcessSpec {
                    label: "pg-create-role",
                    program: "psql",
                    args: vec![
                        "-U".into(),
                        user,
                        "-d".into(),
                        "postgres".into(),
                        "-v".into(),
                        "ON_ERROR_STOP=1".into(),
                        "-c".into(),
                        create_role_sql(username, password),
                    ],
                    ..Default::default()
                },
                budget(),
            )
            .await
        }
        PgCommand::ApplySchema {
            database: requested,
            transactional_sql,
            concurrent_sql,
        } => {
            let db = database(requested.as_deref());
            let mut stdout = String::new();
            let mut stderr = String::new();
            if tokio::time::Instant::now() >= deadline {
                return Err(PgCommandExecutionError::NotDispatched(
                    "apply deadline expired before the first write".into(),
                ));
            }
            if transactional_sql.trim().is_empty() {
                // 必须输出标记行：解析端以它区分"事务组已跳过"与"脚本未报告结果"。
                stdout.push_str(&format!("{PG_APPLY_TX_RC_PREFIX}0\n"));
            } else {
                // 事务组写 0600 临时文件后单事务执行；临时文件随句柄销毁自动删除
                // （与 shell 版 `finish` 里的 rm -f 对应）。
                let mut file = match tempfile::Builder::new()
                    .prefix("rcoder-schema-apply.")
                    .tempfile()
                {
                    Ok(file) => file,
                    Err(error) => {
                        return Ok(PgCommandOutcome {
                            exit_code: PG_APPLY_EXIT_ENV_ERROR,
                            stdout,
                            stderr: format!("create schema apply file: {error}\n"),
                        });
                    }
                };
                if let Err(error) = write_apply_file(&mut file, transactional_sql) {
                    return Ok(PgCommandOutcome {
                        exit_code: PG_APPLY_EXIT_ENV_ERROR,
                        stdout,
                        stderr: format!("write schema apply file: {error}\n"),
                    });
                }
                let path = file.path().to_string_lossy().to_string();
                if tokio::time::Instant::now() >= deadline {
                    return Ok(timed_out(timeout_secs, stdout, stderr));
                }
                let result = dispatch(
                    runner,
                    ProcessSpec {
                        label: "pg-apply-transactional",
                        program: "psql",
                        args: vec![
                            "-X".into(),
                            "-q".into(),
                            "-U".into(),
                            user.clone(),
                            "-d".into(),
                            db.clone(),
                            "-v".into(),
                            "ON_ERROR_STOP=1".into(),
                            "-1".into(),
                            "-f".into(),
                            path,
                        ],
                        ..Default::default()
                    },
                    budget(),
                )
                .await?;
                stdout.push_str(&result.stdout);
                stderr.push_str(&result.stderr);
                stdout.push_str(&format!("{PG_APPLY_TX_RC_PREFIX}{}\n", result.exit_code));
                if result.exit_code != 0 {
                    return Ok(PgCommandOutcome {
                        exit_code: result.exit_code,
                        stdout,
                        stderr,
                    });
                }
            }
            let mut ok = 0usize;
            for statement in concurrent_sql {
                if tokio::time::Instant::now() >= deadline {
                    stdout.push_str(&format!("{PG_APPLY_CC_OK_PREFIX}{ok}\n"));
                    stdout.push_str(&format!("{PG_APPLY_CC_RC_PREFIX}{EXIT_TIMED_OUT}\n"));
                    return Ok(timed_out(timeout_secs, stdout, stderr));
                }
                let result = dispatch(
                    runner,
                    ProcessSpec {
                        label: "pg-apply-concurrent",
                        program: "psql",
                        args: vec![
                            "-X".into(),
                            "-q".into(),
                            "-U".into(),
                            user.clone(),
                            "-d".into(),
                            db.clone(),
                            "-v".into(),
                            "ON_ERROR_STOP=1".into(),
                            "-c".into(),
                            statement.clone(),
                        ],
                        ..Default::default()
                    },
                    budget(),
                )
                .await?;
                stdout.push_str(&result.stdout);
                stderr.push_str(&result.stderr);
                if result.exit_code != 0 {
                    stdout.push_str(&format!("{PG_APPLY_CC_OK_PREFIX}{ok}\n"));
                    stdout.push_str(&format!("{PG_APPLY_CC_RC_PREFIX}{}\n", result.exit_code));
                    return Ok(PgCommandOutcome {
                        exit_code: result.exit_code,
                        stdout,
                        stderr,
                    });
                }
                ok += 1;
            }
            stdout.push_str(&format!("{PG_APPLY_CC_OK_PREFIX}{ok}\n"));
            stdout.push_str(&format!("{PG_APPLY_CC_RC_PREFIX}0\n"));
            Ok(PgCommandOutcome {
                exit_code: 0,
                stdout,
                stderr,
            })
        }
    }
}

/// 派发一次进程；未启动与已启动但退出未确认保持结构化证据，不能伪装成 shell 127。
async fn dispatch(
    runner: &dyn PgProcessRunner,
    spec: ProcessSpec,
    timeout: Duration,
) -> Result<ProcessResult, ProcessDispatchError> {
    if timeout.is_zero() {
        return Err(ProcessDispatchError::NotDispatched(
            "command deadline expired before process dispatch".into(),
        ));
    }
    runner.run(spec, timeout).await
}

async fn run_single(
    runner: &dyn PgProcessRunner,
    spec: ProcessSpec,
    timeout: Duration,
) -> Result<PgCommandOutcome, PgCommandExecutionError> {
    Ok(dispatch(runner, spec, timeout).await?.into())
}

fn timed_out(timeout_secs: u64, stdout: String, stderr: String) -> PgCommandOutcome {
    PgCommandOutcome {
        exit_code: EXIT_TIMED_OUT,
        stdout,
        stderr: format!("{stderr}timed out after {timeout_secs}s\n"),
    }
}

/// 与 heredoc 形态一致：写入 `trim_end()` 后的正文。
fn write_apply_file(file: &mut tempfile::NamedTempFile, sql: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    file.write_all(sql.trim_end().as_bytes())?;
    file.flush()
}

impl From<ProcessResult> for PgCommandOutcome {
    fn from(result: ProcessResult) -> Self {
        Self {
            exit_code: result.exit_code,
            stdout: result.stdout,
            stderr: result.stderr,
        }
    }
}

/// 生产实现：[`super::process_capture::capture_command`]（超时终止进程树、输出有界）。
pub struct CapturingProcessRunner;

#[async_trait::async_trait]
impl PgProcessRunner for CapturingProcessRunner {
    async fn run(
        &self,
        spec: ProcessSpec,
        timeout: Duration,
    ) -> Result<ProcessResult, ProcessDispatchError> {
        use std::process::Stdio;
        let mut command = tokio::process::Command::new(spec.program);
        command.args(&spec.args).stdin(Stdio::null());
        for (key, value) in &spec.env {
            command.env(key, value);
        }
        for key in &spec.env_remove {
            command.env_remove(key);
        }
        let result = super::process_capture::capture_command(command, spec.label, timeout)
            .await
            .map_err(|error| match error {
                super::process_capture::CaptureError::NotDispatched(message) => {
                    ProcessDispatchError::NotDispatched(message)
                }
                super::process_capture::CaptureError::OutcomeUnknown(message) => {
                    ProcessDispatchError::OutcomeUnknown(message)
                }
                super::process_capture::CaptureError::ExitUnconfirmed(message) => {
                    ProcessDispatchError::ExitUnconfirmed(message)
                }
            })?;
        Ok(ProcessResult {
            exit_code: i64::from(result.exit_code),
            stdout: result.stdout,
            stderr: result.stderr,
        })
    }
}

/// 生产实现：HTTP 客户端下载快照。仅 http/https（初始请求与重定向同限，最多 5 跳）、整体超时、
/// 按字节数限大小（已知 Content-Length 超限立即停止；分块传输边读边计数）。退出码契约与
/// curl 脚本一致：HTTP 状态错误 22、超时 28、连接/传输失败 7、超限中途停止 63、读完后超限 98。
pub struct ReqwestSnapshotFetcher;

#[async_trait::async_trait]
impl SnapshotFetcher for ReqwestSnapshotFetcher {
    async fn fetch(
        &self,
        url: &str,
        max_bytes: usize,
        timeout: Duration,
    ) -> Result<String, DownloadFailure> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 5 {
                    return attempt.error("too many redirects");
                }
                let scheme = attempt.url().scheme().to_owned();
                match scheme.as_str() {
                    "http" | "https" => attempt.follow(),
                    other => attempt.error(format!("redirect to {other} refused")),
                }
            }))
            .timeout(timeout)
            .build()
            .map_err(|error| DownloadFailure {
                exit_code: EXIT_DOWNLOAD_LOCAL,
                message: format!("build http client: {error}"),
            })?;
        let mut response = client.get(url).send().await.map_err(classify_transport)?;
        let status = response.status();
        if !status.is_success() {
            return Err(DownloadFailure {
                exit_code: EXIT_DOWNLOAD_HTTP_STATUS,
                message: format!("HTTP {status} fetching {url}"),
            });
        }
        if response
            .content_length()
            .is_some_and(|length| length as usize > max_bytes)
        {
            return Err(DownloadFailure {
                exit_code: EXIT_DOWNLOAD_STOPPED,
                message: format!(
                    "dev schema snapshot exceeds the limit of {max_bytes} bytes (stopped early)"
                ),
            });
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(classify_transport)? {
            body.extend_from_slice(&chunk);
            if body.len() > max_bytes {
                return Err(DownloadFailure {
                    exit_code: EXIT_DOWNLOAD_OVERSIZED,
                    message: format!(
                        "dev schema snapshot is {} bytes, exceeding the limit of {max_bytes} bytes",
                        body.len()
                    ),
                });
            }
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    }
}

fn classify_transport(error: reqwest::Error) -> DownloadFailure {
    let exit_code = if error.is_timeout() {
        EXIT_DOWNLOAD_TIMEOUT
    } else {
        EXIT_DOWNLOAD_TRANSPORT
    };
    DownloadFailure {
        exit_code,
        message: format!("snapshot request failed: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// 可编排替身：按调用顺序弹出预设结果，并记录收到的调用规格。
    struct Fake {
        results: Mutex<Vec<ProcessResult>>,
        specs: Mutex<Vec<ProcessSpec>>,
    }

    impl Fake {
        fn new(results: Vec<ProcessResult>) -> Arc<Self> {
            Arc::new(Self {
                results: Mutex::new(results),
                specs: Mutex::new(Vec::new()),
            })
        }
        fn specs(&self) -> Vec<ProcessSpec> {
            self.specs.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl PgProcessRunner for Fake {
        async fn run(
            &self,
            spec: ProcessSpec,
            _timeout: Duration,
        ) -> Result<ProcessResult, ProcessDispatchError> {
            self.specs.lock().unwrap().push(spec);
            let mut results = self.results.lock().unwrap();
            Ok(if results.is_empty() {
                ProcessResult::ok()
            } else {
                results.remove(0)
            })
        }
    }

    impl ProcessResult {
        fn ok() -> Self {
            Self {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            }
        }
        fn with_stdout(stdout: &str) -> Self {
            Self {
                stdout: stdout.into(),
                ..Self::ok()
            }
        }
        fn failed(exit_code: i64, stderr: &str) -> Self {
            Self {
                exit_code,
                stderr: stderr.into(),
                ..Self::ok()
            }
        }
    }

    /// 不触网的下载器替身：任何 URL 都按 HTTP 404 失败（退出码 22）。
    struct NoFetch;

    #[async_trait::async_trait]
    impl SnapshotFetcher for NoFetch {
        async fn fetch(
            &self,
            url: &str,
            _max_bytes: usize,
            _timeout: Duration,
        ) -> Result<String, DownloadFailure> {
            Err(DownloadFailure {
                exit_code: EXIT_DOWNLOAD_HTTP_STATUS,
                message: format!("HTTP 404 Not Found fetching {url}"),
            })
        }
    }

    fn env() -> PgContainerEnv {
        PgContainerEnv {
            user: "postgres".into(),
            database: "appdb".into(),
        }
    }

    fn owned(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    /// 变体 → 进程规格：固定程序 + 显式 argv，没有任何 shell 介入；
    /// 存在性/建库的 SQL 由容器侧按白名单标识符重新拼装。
    #[tokio::test]
    async fn variants_map_to_explicit_argv() {
        let cases: Vec<(PgCommand, &'static str, Vec<String>)> = vec![
            (
                PgCommand::CurrentDatabase,
                "psql",
                owned(&[
                    "-X",
                    "-U",
                    "postgres",
                    "-d",
                    "appdb",
                    "-tAc",
                    "select current_database()",
                ]),
            ),
            (
                PgCommand::DumpSchema {
                    database: Some("other".into()),
                },
                "pg_dump",
                owned(&[
                    "-U",
                    "postgres",
                    "-d",
                    "other",
                    "--schema-only",
                    "--no-owner",
                    "--no-privileges",
                    "--no-security-labels",
                    "--no-publications",
                    "--no-subscriptions",
                ]),
            ),
            (
                PgCommand::DumpSchema { database: None },
                "pg_dump",
                owned(&[
                    "-U",
                    "postgres",
                    "-d",
                    "appdb",
                    "--schema-only",
                    "--no-owner",
                    "--no-privileges",
                    "--no-security-labels",
                    "--no-publications",
                    "--no-subscriptions",
                ]),
            ),
            (
                PgCommand::DatabaseExists {
                    database: "newdb".into(),
                },
                "psql",
                owned(&[
                    "-U",
                    "postgres",
                    "-d",
                    "postgres",
                    "-tAc",
                    "SELECT 1 FROM pg_database WHERE datname='newdb'",
                ]),
            ),
            (
                PgCommand::CreateDatabase {
                    database: "newdb".into(),
                    owner: Some("biz".into()),
                },
                "psql",
                owned(&[
                    "-U",
                    "postgres",
                    "-d",
                    "postgres",
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-c",
                    "CREATE DATABASE \"newdb\" OWNER \"biz\"",
                ]),
            ),
        ];
        for (command, program, args) in cases {
            let fake = Fake::new(vec![ProcessResult::with_stdout("out")]);
            let outcome = execute_pg_command(&command, &env(), 30, fake.as_ref(), &NoFetch)
                .await
                .unwrap();
            assert_eq!(outcome.exit_code, 0, "{command:?}");
            assert_eq!(outcome.stdout, "out", "{command:?}");
            let specs = fake.specs();
            assert_eq!(specs.len(), 1, "{command:?}");
            assert_eq!(specs[0].program, program, "{command:?}");
            assert_eq!(specs[0].args, args, "{command:?}");
        }
    }

    /// 就绪轮询：首个成功即返回且输出被丢弃；预算耗尽退出码 1，stderr 给出库名。
    #[tokio::test(start_paused = true)]
    async fn wait_ready_polls_until_success_or_deadline() {
        let not_ready = || ProcessResult::failed(2, "psql: error: connection refused");
        let fake = Fake::new(vec![
            not_ready(),
            not_ready(),
            ProcessResult::with_stdout("1\n"),
        ]);
        let outcome = execute_pg_command(
            &PgCommand::WaitReady { timeout_secs: 10 },
            &env(),
            30,
            fake.as_ref(),
            &NoFetch,
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            PgCommandOutcome {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            }
        );
        let specs = fake.specs();
        assert_eq!(specs.len(), 3);
        assert_eq!(specs[0].label, "pg-wait-ready");
        assert_eq!(specs[0].args[1], "/var/run/postgresql");

        let fake = Fake::new(vec![not_ready(), not_ready(), not_ready(), not_ready()]);
        let outcome = execute_pg_command(
            &PgCommand::WaitReady { timeout_secs: 2 },
            &env(),
            2,
            fake.as_ref(),
            &NoFetch,
        )
        .await
        .unwrap();
        assert_eq!(outcome.exit_code, 1);
        assert_eq!(outcome.stderr, "postgres or business db appdb not ready");
    }

    /// apply：事务组与 concurrent 组的标记行、退出码与 shell 脚本一致；失败即停。
    #[tokio::test]
    async fn apply_schema_emits_the_same_markers_as_the_shell_script() {
        let concurrent = vec![
            "CREATE INDEX CONCURRENTLY a ON t (i)".to_owned(),
            "CREATE INDEX CONCURRENTLY b ON t (j)".to_owned(),
        ];
        let command =
            PgCommand::apply_schema(Some("appdb"), "CREATE TABLE t (i int);\n", &concurrent)
                .unwrap();
        let fake = Fake::new(vec![
            ProcessResult::with_stdout("CREATE TABLE\n"),
            ProcessResult::with_stdout("CREATE INDEX\n"),
            ProcessResult::with_stdout("CREATE INDEX\n"),
        ]);
        let outcome = execute_pg_command(&command, &env(), 60, fake.as_ref(), &NoFetch)
            .await
            .unwrap();
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(
            outcome.stdout,
            "CREATE TABLE\n\
             RCODER_APPLY_TX_RC=0\n\
             CREATE INDEX\nCREATE INDEX\n\
             RCODER_APPLY_CC_OK=2\n\
             RCODER_APPLY_CC_RC=0\n"
        );
        let specs = fake.specs();
        assert_eq!(specs.len(), 3);
        assert_eq!(specs[0].label, "pg-apply-transactional");
        assert_eq!(
            specs[0].args,
            vec![
                "-X",
                "-q",
                "-U",
                "postgres",
                "-d",
                "appdb",
                "-v",
                "ON_ERROR_STOP=1",
                "-1",
                "-f",
                specs[0].args[10].as_str(),
            ]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
        );
        let apply_file = &specs[0].args[10];
        assert!(apply_file.contains("rcoder-schema-apply."), "{apply_file}");
        assert_eq!(specs[1].label, "pg-apply-concurrent");
        assert_eq!(
            specs[1].args.last().unwrap(),
            "CREATE INDEX CONCURRENTLY a ON t (i)"
        );
        // 事务组临时文件随执行结束删除
        assert!(!std::path::Path::new(apply_file).exists());
        // 标记可被 rcoder 侧同一解析器读出
        let parsed = shared_types::pg_utils::parse_pg_apply_markers(&outcome.stdout).unwrap();
        assert_eq!(parsed.transactional_rc, 0);
        assert_eq!(parsed.concurrent_ok, 2);
        assert_eq!(parsed.concurrent_rc, 0);

        // 事务组失败：带 TX 标记、不执行 concurrent、退出码 = psql 退出码
        let fake = Fake::new(vec![ProcessResult::failed(3, "ERROR: syntax error\n")]);
        let outcome = execute_pg_command(&command, &env(), 60, fake.as_ref(), &NoFetch)
            .await
            .unwrap();
        assert_eq!(outcome.exit_code, 3);
        assert_eq!(outcome.stdout, "RCODER_APPLY_TX_RC=3\n");
        assert_eq!(outcome.stderr, "ERROR: syntax error\n");
        assert_eq!(fake.specs().len(), 1);

        // concurrent 第二条失败：CC_OK=1、CC_RC=退出码，停止后续
        let fake = Fake::new(vec![
            ProcessResult::ok(),
            ProcessResult::ok(),
            ProcessResult::failed(1, "canceling statement due to lock timeout\n"),
        ]);
        let outcome = execute_pg_command(&command, &env(), 60, fake.as_ref(), &NoFetch)
            .await
            .unwrap();
        assert_eq!(outcome.exit_code, 1);
        let parsed = shared_types::pg_utils::parse_pg_apply_markers(&outcome.stdout).unwrap();
        assert_eq!(parsed.transactional_rc, 0);
        assert_eq!(parsed.concurrent_ok, 1);
        assert_eq!(parsed.concurrent_rc, 1);
        assert_eq!(fake.specs().len(), 3);

        // 空事务组：直接输出 TX_RC=0，不派发任何进程
        let command = PgCommand::apply_schema(None, "  \n", &[]).unwrap();
        let fake = Fake::new(vec![]);
        let outcome = execute_pg_command(&command, &env(), 60, fake.as_ref(), &NoFetch)
            .await
            .unwrap();
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(
            outcome.stdout,
            "RCODER_APPLY_TX_RC=0\nRCODER_APPLY_CC_OK=0\nRCODER_APPLY_CC_RC=0\n"
        );
        assert!(fake.specs().is_empty());
    }

    /// 预算数值在契约上限内夹住：越界的请求预算不会让 Instant 加法溢出，
    /// 越界的命令级等待上限在校验层就被拒绝。
    #[tokio::test]
    async fn timeouts_are_clamped_before_date_arithmetic() {
        let fake = Fake::new(vec![ProcessResult::with_stdout("appdb")]);
        let outcome = execute_pg_command(
            &PgCommand::CurrentDatabase,
            &env(),
            u64::MAX,
            fake.as_ref(),
            &NoFetch,
        )
        .await
        .unwrap();
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(outcome.stdout, "appdb");
        assert!(
            execute_pg_command(
                &PgCommand::WaitReady {
                    timeout_secs: usize::MAX
                },
                &env(),
                30,
                fake.as_ref(),
                &NoFetch,
            )
            .await
            .is_err()
        );
    }

    /// 未派发（psql 不在 PATH）保持结构化证据；非法输入执行前被拒绝。
    #[tokio::test]
    async fn dispatch_failure_and_validation_keep_structured_evidence() {
        struct NotFound;
        #[async_trait::async_trait]
        impl PgProcessRunner for NotFound {
            async fn run(
                &self,
                _spec: ProcessSpec,
                _timeout: Duration,
            ) -> Result<ProcessResult, ProcessDispatchError> {
                Err(ProcessDispatchError::NotDispatched(
                    "spawn psql failed: No such file or directory".into(),
                ))
            }
        }
        let error =
            execute_pg_command_typed(&PgCommand::CurrentDatabase, &env(), 30, &NotFound, &NoFetch)
                .await
                .unwrap_err();
        assert_eq!(
            error,
            PgCommandExecutionError::NotDispatched(
                "spawn psql failed: No such file or directory".into()
            )
        );

        let injection = PgCommand::DatabaseExists {
            database: "x'; DROP TABLE t;--".into(),
        };
        assert!(
            execute_pg_command(&injection, &env(), 30, &NotFound, &NoFetch)
                .await
                .is_err()
        );
    }

    /// 进程已启动但退出未确认：保留 ExitUnconfirmed，不能变成 127，也不能继续并发语句。
    #[tokio::test]
    async fn unconfirmed_process_exit_stops_apply_with_exit_unconfirmed() {
        struct Unconfirmed;
        #[async_trait::async_trait]
        impl PgProcessRunner for Unconfirmed {
            async fn run(
                &self,
                _spec: ProcessSpec,
                _timeout: Duration,
            ) -> Result<ProcessResult, ProcessDispatchError> {
                Err(ProcessDispatchError::ExitUnconfirmed(
                    "capture process-tree cleanup unconfirmed".into(),
                ))
            }
        }
        let error = execute_pg_command_typed(
            &PgCommand::ApplySchema {
                database: None,
                transactional_sql: "CREATE TABLE public.t (a int);".into(),
                concurrent_sql: vec!["CREATE INDEX CONCURRENTLY t_a_idx ON public.t (a);".into()],
            },
            &env(),
            30,
            &Unconfirmed,
            &NoFetch,
        )
        .await
        .unwrap_err();
        assert_eq!(
            error,
            PgCommandExecutionError::ExitUnconfirmed(
                "capture process-tree cleanup unconfirmed".into()
            )
        );
    }

    /// 绝对期限已经过去：worker 再晚启动也不能派发进程。
    #[tokio::test]
    async fn expired_absolute_deadline_never_dispatches() {
        struct MustNotRun(std::sync::atomic::AtomicUsize);
        #[async_trait::async_trait]
        impl PgProcessRunner for MustNotRun {
            async fn run(
                &self,
                _spec: ProcessSpec,
                _timeout: Duration,
            ) -> Result<ProcessResult, ProcessDispatchError> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(ProcessResult::ok())
            }
        }
        let runner = MustNotRun(std::sync::atomic::AtomicUsize::new(0));
        let error = execute_pg_command_until(
            &PgCommand::CurrentDatabase,
            &env(),
            30,
            tokio::time::Instant::now() - Duration::from_secs(1),
            &runner,
            &NoFetch,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, PgCommandExecutionError::NotDispatched(_)));
        assert_eq!(runner.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// 预算耗尽：以 -1 结束并在 stderr 说明，rcoder 侧按结果未知处理。
    #[tokio::test(start_paused = true)]
    async fn apply_reports_timeout_when_the_budget_is_exhausted() {
        let fake = Fake::new(vec![ProcessResult::failed(-1, "timed out after 1s")]);
        let command = PgCommand::apply_schema(None, "select 1", &[]).unwrap();
        let outcome = execute_pg_command(&command, &env(), 1, fake.as_ref(), &NoFetch)
            .await
            .unwrap();
        assert_eq!(outcome.exit_code, -1);
        assert_eq!(outcome.stdout, "RCODER_APPLY_TX_RC=-1\n");
        assert!(outcome.stderr.contains("timed out after 1s"));
    }

    /// 就绪轮询上限取命令自带的 timeout_secs（与请求预算取较小者），不会因为请求预算更大
    /// 而多等——与 shell 版 `seq 1 N` 语义一致。
    #[tokio::test(start_paused = true)]
    async fn wait_ready_honours_its_own_timeout_below_the_request_budget() {
        let fake = Fake::new(vec![ProcessResult::failed(2, "connection refused"); 10]);
        let started = tokio::time::Instant::now();
        let outcome = execute_pg_command(
            &PgCommand::WaitReady { timeout_secs: 3 },
            &env(),
            60,
            fake.as_ref(),
            &NoFetch,
        )
        .await
        .unwrap();
        assert_eq!(outcome.exit_code, 1);
        assert_eq!(started.elapsed(), Duration::from_secs(3));
        assert_eq!(
            fake.specs().len(),
            3,
            "one probe per second until its own deadline"
        );
    }

    /// 部署链新变体 → 显式 argv：路径按 app_id 解析代码根；凭据验证的密码只经 PGPASSWORD；
    /// 建号/改密的 SQL 由容器侧按白名单标识符重拼；连接干扰变量显式移除。
    #[tokio::test]
    async fn deploy_chain_variants_map_to_explicit_argv_without_shell() {
        let cases: Vec<(PgCommand, &'static str, Vec<String>)> = vec![
            (
                PgCommand::RunSqlFile {
                    app_id: "app-1".into(),
                    path: "database/001_init.sql".into(),
                },
                "psql",
                owned(&[
                    "-U",
                    "postgres",
                    "-d",
                    "appdb",
                    "--set",
                    "ON_ERROR_STOP=on",
                    "-f",
                    "/home/user/app-1/code/database/001_init.sql",
                ]),
            ),
            (
                PgCommand::RoleExists {
                    username: "biz".into(),
                },
                "psql",
                owned(&[
                    "-U",
                    "postgres",
                    "-d",
                    "postgres",
                    "-tAc",
                    "SELECT 1 FROM pg_roles WHERE rolname='biz'",
                ]),
            ),
            (
                PgCommand::AlterPassword {
                    username: "biz".into(),
                    password: "p'w".into(),
                },
                "psql",
                owned(&[
                    "-U",
                    "postgres",
                    "-d",
                    "postgres",
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-c",
                    "ALTER USER \"biz\" WITH PASSWORD 'p''w'",
                ]),
            ),
            (
                PgCommand::CreateRole {
                    username: "newbie".into(),
                    password: "p".into(),
                },
                "psql",
                owned(&[
                    "-U",
                    "postgres",
                    "-d",
                    "postgres",
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-c",
                    "CREATE ROLE \"newbie\" LOGIN PASSWORD 'p'",
                ]),
            ),
        ];
        for (command, program, args) in cases {
            let fake = Fake::new(vec![ProcessResult::ok()]);
            let outcome = execute_pg_command(&command, &env(), 30, fake.as_ref(), &NoFetch)
                .await
                .unwrap();
            assert_eq!(outcome.exit_code, 0, "{command:?}");
            let specs = fake.specs();
            assert_eq!(specs.len(), 1, "{command:?}");
            assert_eq!(specs[0].program, program, "{command:?}");
            assert_eq!(specs[0].args, args, "{command:?}");
            assert!(specs[0].env.is_empty(), "{command:?}");
            assert!(specs[0].env_remove.is_empty(), "{command:?}");
        }
        // 凭据验证：TCP + scram，密码在环境变量里，不在 argv
        let fake = Fake::new(vec![ProcessResult::with_stdout("1\n")]);
        let outcome = execute_pg_command(
            &PgCommand::VerifyCredentials {
                username: "biz".into(),
                password: "peer-secret".into(),
            },
            &env(),
            30,
            fake.as_ref(),
            &NoFetch,
        )
        .await
        .unwrap();
        assert_eq!(outcome.stdout, "1\n");
        let specs = fake.specs();
        assert_eq!(
            specs[0].args,
            owned(&[
                "-X",
                "-w",
                "-h",
                "127.0.0.1",
                "-U",
                "\"biz\"",
                "-d",
                "postgres",
                "-v",
                "ON_ERROR_STOP=1",
                "-tAc",
                "SELECT 1",
            ])
        );
        assert_eq!(
            specs[0].env,
            vec![
                ("PGPASSWORD".to_owned(), "peer-secret".to_owned()),
                ("PGCONNECT_TIMEOUT".to_owned(), "5".to_owned()),
                (
                    "PGOPTIONS".to_owned(),
                    "-c statement_timeout=5000".to_owned()
                ),
            ]
        );
        assert_eq!(
            specs[0].env_remove,
            vec!["PGHOSTADDR".to_owned(), "PGSERVICE".to_owned()]
        );
        assert!(
            !specs[0].args.iter().any(|a| a.contains("peer-secret")),
            "password must not appear in argv"
        );
        // 非法路径/注入在建进程前被拒
        assert!(
            execute_pg_command(
                &PgCommand::RunSqlFile {
                    app_id: "a".into(),
                    path: "../x.sql".into()
                },
                &env(),
                30,
                fake.as_ref(),
                &NoFetch,
            )
            .await
            .is_err()
        );
    }

    /// 下载：成功 → 内容进 stdout；失败 → 退出码即契约、stdout 为空；预算取请求与命令的较小者。
    #[tokio::test]
    async fn download_snapshot_maps_fetch_results_to_the_exit_code_contract() {
        struct Fixed(Vec<Result<String, DownloadFailure>>);
        #[async_trait::async_trait]
        impl SnapshotFetcher for Fixed {
            async fn fetch(
                &self,
                _url: &str,
                _max_bytes: usize,
                _timeout: Duration,
            ) -> Result<String, DownloadFailure> {
                self.0.first().cloned().unwrap_or(Ok(String::new()))
            }
        }
        let command = PgCommand::DownloadSnapshot {
            url: "http://files.example/dev.sql".into(),
            max_bytes: 1024,
            timeout_secs: 5,
        };
        let fake = Fake::new(vec![]);
        let outcome = execute_pg_command(
            &command,
            &env(),
            30,
            fake.as_ref(),
            &Fixed(vec![Ok("CREATE TABLE t (i int);\n".into())]),
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            PgCommandOutcome {
                exit_code: 0,
                stdout: "CREATE TABLE t (i int);\n".into(),
                stderr: String::new(),
            }
        );
        for code in [
            EXIT_DOWNLOAD_HTTP_STATUS,
            EXIT_DOWNLOAD_OVERSIZED,
            EXIT_DOWNLOAD_STOPPED,
            EXIT_DOWNLOAD_TIMEOUT,
            EXIT_DOWNLOAD_TRANSPORT,
            EXIT_DOWNLOAD_LOCAL,
        ] {
            let outcome = execute_pg_command(
                &command,
                &env(),
                30,
                fake.as_ref(),
                &Fixed(vec![Err(DownloadFailure {
                    exit_code: code,
                    message: format!("failure {code}"),
                })]),
            )
            .await
            .unwrap();
            assert_eq!(outcome.exit_code, code);
            assert!(outcome.stdout.is_empty());
            assert_eq!(outcome.stderr, format!("failure {code}"));
        }
        // 下载不派发任何进程
        assert!(fake.specs().is_empty());
    }

    /// ApplySqlScript：临时文件 + psql -f；退出码透传；临时文件随执行删除。
    #[tokio::test]
    async fn apply_sql_script_runs_through_a_private_temporary_file() {
        let fake = Fake::new(vec![ProcessResult::with_stdout("INSERT 0 1\n")]);
        let outcome = execute_pg_command(
            &PgCommand::ApplySqlScript {
                sql: "INSERT INTO t VALUES (1);\n".into(),
            },
            &env(),
            30,
            fake.as_ref(),
            &NoFetch,
        )
        .await
        .unwrap();
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(outcome.stdout, "INSERT 0 1\n");
        let specs = fake.specs();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].label, "pg-apply-sql-script");
        assert_eq!(
            &specs[0].args[..8],
            &owned(&[
                "-X",
                "-q",
                "-U",
                "postgres",
                "-d",
                "appdb",
                "-v",
                "ON_ERROR_STOP=on"
            ])[..]
        );
        assert_eq!(specs[0].args[8], "-f");
        assert!(
            specs[0].args[9].contains("rcoder-sql-script."),
            "{}",
            specs[0].args[9]
        );
        assert!(!std::path::Path::new(&specs[0].args[9]).exists());
        // psql 失败：退出码透传，报告失败语句所在文件已清理
        let fake = Fake::new(vec![ProcessResult::failed(3, "ERROR: syntax error\n")]);
        let outcome = execute_pg_command(
            &PgCommand::ApplySqlScript {
                sql: "select (;".into(),
            },
            &env(),
            30,
            fake.as_ref(),
            &NoFetch,
        )
        .await
        .unwrap();
        assert_eq!(outcome.exit_code, 3);
        assert_eq!(outcome.stderr, "ERROR: syntax error\n");
    }

    /// 真实 HTTP 下载器：本地起原始 HTTP/1.1 服务，验证 200 / 404 / 已知长度超限 / 实际正文超限
    /// 各自落到契约退出码（不访问外网）。
    #[tokio::test]
    async fn http_snapshot_fetcher_maps_real_responses_to_exit_codes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        async fn serve(response: String) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0u8; 4096];
                let _ignored = socket.read(&mut request).await;
                socket.write_all(response.as_bytes()).await.unwrap();
            });
            format!("http://{address}/dev.sql")
        }
        let fetcher = ReqwestSnapshotFetcher;
        let url = serve(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nCREATE TABLE t (i int);\n"
                .to_owned(),
        )
        .await;
        assert_eq!(
            fetcher
                .fetch(&url, 1024, Duration::from_secs(5))
                .await
                .unwrap(),
            "CREATE TABLE t (i int);\n"
        );
        let url = serve("HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\nnope".to_owned()).await;
        let failure = fetcher
            .fetch(&url, 1024, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(failure.exit_code, EXIT_DOWNLOAD_HTTP_STATUS);
        assert!(failure.message.contains("404"), "{}", failure.message);
        // Content-Length 已知且超限：不读正文直接停止（63）
        let url = serve(
            "HTTP/1.1 200 OK\r\nContent-Length: 99999999\r\nConnection: close\r\n\r\n".to_owned(),
        )
        .await;
        let failure = fetcher
            .fetch(&url, 1024, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(failure.exit_code, EXIT_DOWNLOAD_STOPPED);
        // 无 Content-Length、正文超过上限：边读边计数（98）
        let url = serve(format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
            "x".repeat(2048)
        ))
        .await;
        let failure = fetcher
            .fetch(&url, 1024, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(failure.exit_code, EXIT_DOWNLOAD_OVERSIZED);
        // 重定向到非 http(s)：拒绝（传输失败 7）
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(_) => break,
                };
                let mut request = [0u8; 4096];
                let _ignored = socket.read(&mut request).await;
                let response = "HTTP/1.1 302 Found\r\nLocation: file:///etc/passwd\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ignored = socket.write_all(response.as_bytes()).await;
            }
        });
        let url = format!("http://{address}/redirect.sql");
        let failure = fetcher
            .fetch(&url, 1024, Duration::from_secs(5))
            .await
            .unwrap_err();
        // 非 http(s) 的重定向目标不会被跟随：最终不是 2xx（302 → HTTP 状态错误）或
        // 重定向策略报错（传输失败），两种都算失败，绝不会读到 file://
        assert!(
            matches!(
                failure.exit_code,
                EXIT_DOWNLOAD_HTTP_STATUS | EXIT_DOWNLOAD_TRANSPORT
            ),
            "{}",
            failure.exit_code
        );
        assert!(
            !failure.message.contains("/etc/passwd\n"),
            "{}",
            failure.message
        );
    }

    /// 容器 PG 身份缺失时 Fail Fast。
    #[test]
    fn container_env_requires_postgres_identity() {
        let error = PgContainerEnv::from_process_env().unwrap_err();
        assert!(
            error.contains("POSTGRES_USER") || error.contains("POSTGRES_DB"),
            "{error}"
        );
    }
}
