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

use shared_types::pg_command::{PgCommand, create_database_sql, database_exists_sql};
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSpec {
    pub label: &'static str,
    pub program: &'static str,
    pub args: Vec<String>,
}

/// 单次进程的结果（退出码 + 输出）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessResult {
    pub exit_code: i64,
    pub stdout: String,
    pub stderr: String,
}

/// 进程派发抽象：生产实现走 [`super::process_capture::capture_command`]（超时终止
/// 进程树、输出有界读取）；测试用替身编排结果，不依赖真实 PostgreSQL。
#[async_trait::async_trait]
pub trait PgProcessRunner: Send + Sync {
    /// `timeout` 为本次进程的执行上限；超时由实现负责终止并以非零退出码汇报。
    async fn run(&self, spec: ProcessSpec, timeout: Duration) -> Result<ProcessResult, String>;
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

/// `psql` 找不到等派发失败时与 shell 一致的退出码（`sh: psql: not found` → 127）。
const EXIT_NOT_FOUND: i64 = 127;
/// 预算耗尽时整个命令的退出码（进程被终止的约定值，区别于 psql 自身的 0/1/3）。
const EXIT_TIMED_OUT: i64 = -1;

/// 执行一条类型化命令。`timeout_secs` 是整条命令（含 apply 的多步）的总预算；
/// 每一步进程拿剩余预算，预算耗尽即以 [`EXIT_TIMED_OUT`] 结束。
pub async fn execute_pg_command(
    command: &PgCommand,
    env: &PgContainerEnv,
    timeout_secs: u64,
    runner: &dyn PgProcessRunner,
) -> Result<PgCommandOutcome, String> {
    command.validate()?;
    // 两个预算都夹在契约上限内再参与 Instant + Duration 运算：本函数是公共入口，
    // 不假设调用方已经校验过数值范围（越界值会让 Instant 加法溢出 panic）。
    let timeout_secs = timeout_secs.clamp(1, shared_types::PG_COMMAND_MAX_TIMEOUT_SECS);
    let now = tokio::time::Instant::now();
    let deadline = now + Duration::from_secs(timeout_secs);
    // 就绪轮询的上限取"命令自带的 timeout_secs"与请求预算的较小者，与 shell 版
    // `for i in $(seq 1 N)` 的语义一致（请求预算只是整条命令的硬上限）。
    let wait_deadline = match command {
        PgCommand::WaitReady { timeout_secs } => Some(
            now + Duration::from_secs(
                (*timeout_secs as u64).clamp(1, shared_types::PG_COMMAND_MAX_TIMEOUT_SECS),
            ),
        ),
        PgCommand::CurrentDatabase
        | PgCommand::DumpSchema { .. }
        | PgCommand::ApplySchema { .. }
        | PgCommand::DatabaseExists { .. }
        | PgCommand::CreateDatabase { .. } => None,
    };
    let deadline = wait_deadline.map_or(deadline, |wait| deadline.min(wait));
    let database = |requested: Option<&str>| {
        requested
            .map(str::to_owned)
            .unwrap_or_else(|| env.database.clone())
    };
    let budget = || -> Duration {
        deadline
            .checked_duration_since(tokio::time::Instant::now())
            .unwrap_or_default()
            .max(Duration::from_secs(1))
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
                    },
                    budget(),
                )
                .await;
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
                    },
                    budget(),
                )
                .await;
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

/// 派发一次进程；派发失败（找不到程序等）按 shell 的 127 语义作为命令结果汇报。
async fn dispatch(
    runner: &dyn PgProcessRunner,
    spec: ProcessSpec,
    timeout: Duration,
) -> ProcessResult {
    runner
        .run(spec, timeout)
        .await
        .unwrap_or_else(|error| ProcessResult {
            exit_code: EXIT_NOT_FOUND,
            stdout: String::new(),
            stderr: error,
        })
}

async fn run_single(
    runner: &dyn PgProcessRunner,
    spec: ProcessSpec,
    timeout: Duration,
) -> Result<PgCommandOutcome, String> {
    Ok(dispatch(runner, spec, timeout).await.into())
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
    async fn run(&self, spec: ProcessSpec, timeout: Duration) -> Result<ProcessResult, String> {
        use std::process::Stdio;
        let mut command = tokio::process::Command::new(spec.program);
        command.args(&spec.args).stdin(Stdio::null());
        let result =
            super::process_capture::capture_command(command, spec.label, timeout.as_secs().max(1))
                .await
                .map_err(|error| error.to_string())?;
        Ok(ProcessResult {
            exit_code: i64::from(result.exit_code),
            stdout: result.stdout,
            stderr: result.stderr,
        })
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
        ) -> Result<ProcessResult, String> {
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
            let outcome = execute_pg_command(&command, &env(), 30, fake.as_ref())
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
        let outcome = execute_pg_command(&command, &env(), 60, fake.as_ref())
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
        let outcome = execute_pg_command(&command, &env(), 60, fake.as_ref())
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
        let outcome = execute_pg_command(&command, &env(), 60, fake.as_ref())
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
        let outcome = execute_pg_command(&command, &env(), 60, fake.as_ref())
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
        let outcome =
            execute_pg_command(&PgCommand::CurrentDatabase, &env(), u64::MAX, fake.as_ref())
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
            )
            .await
            .is_err()
        );
    }

    /// 派发失败（psql 不在 PATH）与 shell 的 127 一致；非法输入执行前被拒绝。
    #[tokio::test]
    async fn dispatch_failure_and_validation_match_shell_semantics() {
        struct NotFound;
        #[async_trait::async_trait]
        impl PgProcessRunner for NotFound {
            async fn run(
                &self,
                _spec: ProcessSpec,
                _timeout: Duration,
            ) -> Result<ProcessResult, String> {
                Err("spawn psql failed: No such file or directory".into())
            }
        }
        let outcome = execute_pg_command(&PgCommand::CurrentDatabase, &env(), 30, &NotFound)
            .await
            .unwrap();
        assert_eq!(outcome.exit_code, 127);
        assert_eq!(
            outcome.stderr,
            "spawn psql failed: No such file or directory"
        );

        let injection = PgCommand::DatabaseExists {
            database: "x'; DROP TABLE t;--".into(),
        };
        assert!(
            execute_pg_command(&injection, &env(), 30, &NotFound)
                .await
                .is_err()
        );
    }

    /// 预算耗尽：以 -1 结束并在 stderr 说明，rcoder 侧按结果未知处理。
    #[tokio::test(start_paused = true)]
    async fn apply_reports_timeout_when_the_budget_is_exhausted() {
        let fake = Fake::new(vec![ProcessResult::failed(-1, "timed out after 1s")]);
        let command = PgCommand::apply_schema(None, "select 1", &[]).unwrap();
        let outcome = execute_pg_command(&command, &env(), 1, fake.as_ref())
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
