//! 类型化 PostgreSQL 容器命令（跨 crate 契约）。
//!
//! 同一类型的两种投递形态：
//! - **平台 exec 通道**（runtime exec / docker exec，受信）：[`PgCommand::shell`] 渲染为
//!   `sh -c` 脚本，与历史字符串构造函数（[`crate::pg_utils`]）逐字节一致，prod 行为不变；
//! - **dev 容器 HTTP 通道**：serde JSON 原样传输，容器侧按变体直接起 `psql`/`pg_dump`
//!   进程（不经 shell）。容器网络上不再出现任意命令文本——这是取代容器内
//!   `execute-command` 的唯一通道。
//!
//! 校验分层：rcoder 侧构造前按既有规则校验标识符；容器侧执行前**再次**校验
//! （[`PgCommand::validate`]），不信任请求内容。

use serde::{Deserialize, Serialize};

use crate::PgCommandMode;
use crate::pg_utils::{
    PG_APPLY_CC_OK_PREFIX, PG_APPLY_CC_RC_PREFIX, PG_APPLY_EXIT_ENV_ERROR,
    PG_APPLY_HEREDOC_DELIMITER, PG_APPLY_TX_RC_PREFIX, PG_SCHEMA_DUMP_FLAGS, pg_alter_password_cmd,
    pg_create_role_cmd, pg_escape_literal, pg_quote_ident, pg_role_exists_cmd, pg_shell_quote,
    pg_verify_credentials_cmd, validate_pg_identifier,
};

/// 单条命令执行预算的上限（秒）。请求级预算与 [`PgCommand::WaitReady`] 自带的等待上限
/// 都受它约束：预算会参与 `Instant + Duration` 运算，来自不可信输入的数值必须先夹住，
/// 否则溢出会让容器进程 panic。
pub const PG_COMMAND_MAX_TIMEOUT_SECS: u64 = 7200;

/// 写命令协议版本。旧运行时不支持这些字段时会在派发前拒绝，不会静默退化。
pub const PG_COMMAND_PROTOCOL_VERSION: u64 = 2;
/// 容器与 rcoder 的墙钟偏差余量；容器会提前这么久停止，恢复器再留同样量级的宽限。
pub const PG_COMMAND_CLOCK_SKEW_MS: i64 = 30_000;

/// 一次写命令的持久化身份。`deadline_unix_ms` 是 rcoder 墙钟下的绝对期限，
/// `instance_id` 把命令绑定到实际执行它的容器进程代次。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct PgCommandTracking {
    pub command_id: String,
    pub deadline_unix_ms: i64,
    pub instance_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PgCommandReceiptState {
    Running,
    Succeeded,
    Failed,
    Cancelled,
    OutcomeUnknown,
    /// 命令已返回，但容器进程树退出/清理未确认，可能仍在运行。
    ExitUnconfirmed,
    NotDispatched,
}

impl PgCommandReceiptState {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running | Self::ExitUnconfirmed)
    }
}

/// 容器内命令回执。终态回执是“原写入已经结束”的直接证据；Running 不能释放围栏。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct PgCommandReceipt {
    pub command_id: String,
    pub instance_id: String,
    pub state: PgCommandReceiptState,
    pub started_at_unix_ms: i64,
    pub finished_at_unix_ms: Option<i64>,
    pub exit_code: Option<i64>,
    pub stderr: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct PgCommandCapabilities {
    pub instance_id: String,
    pub protocol_version: u64,
}

/// 快照下载的退出码契约（HTTP 执行器与 shell 形态共用，rcoder 按码归类）。
/// 97 = 容器内下载器自身故障（临时文件/请求构造）；98 = 下载完成后发现超过大小上限；
/// 63 = 已知长度超限、传输中途停止；22 = HTTP 状态错误（404 等）；28 = 超时；7 = 连接/传输失败。
/// 与原 curl 脚本的退出码保持一致（curl：22 HTTP 错误、28 超时、63 超过 max-filesize、7 连接失败）。
pub const EXIT_DOWNLOAD_LOCAL: i64 = 97;
pub const EXIT_DOWNLOAD_OVERSIZED: i64 = 98;
pub const EXIT_DOWNLOAD_STOPPED: i64 = 63;
pub const EXIT_DOWNLOAD_HTTP_STATUS: i64 = 22;
pub const EXIT_DOWNLOAD_TIMEOUT: i64 = 28;
pub const EXIT_DOWNLOAD_TRANSPORT: i64 = 7;

/// 包内 SQL 文件路径（相对代码根）每段允许的字符：与平台既有的文件名白名单一致。
fn is_safe_sql_path_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 255
        && segment != "."
        && segment != ".."
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// 包内 SQL 文件路径校验：相对代码根、`/` 分隔、每段白名单（防 `..`/注入/特殊字符）。
pub fn validate_sql_file_path(path: &str) -> Result<(), String> {
    let invalid = |reason: &str| format!("sql file path {reason}");
    if path.is_empty() {
        return Err(invalid("must not be empty"));
    }
    if path.len() > 512 {
        return Err(invalid("must not exceed 512 bytes"));
    }
    if path.starts_with('/') {
        return Err(invalid("must be relative to the code root"));
    }
    let segments: Vec<&str> = path.split('/').collect();
    if segments.iter().any(|s| !is_safe_sql_path_segment(s)) {
        return Err(invalid(
            "segments must be non-empty, not `.`/`..`, and use only [A-Za-z0-9._-]",
        ));
    }
    if !path.ends_with(".sql") {
        return Err(invalid("must be a .sql file"));
    }
    Ok(())
}

/// dev 快照 URL 校验：仅 http/https、长度上限、无空白/控制字符（HTTP 与 shell 两种形态共用）。
pub fn validate_snapshot_url(url: &str) -> Result<(), String> {
    let invalid = |reason: &str| format!("snapshot url {reason}");
    if url.is_empty() {
        return Err(invalid("must not be empty"));
    }
    if url.len() > 4096 {
        return Err(invalid("must not exceed 4096 bytes"));
    }
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(invalid("must start with http:// or https://"));
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid("must not contain whitespace or control characters"));
    }
    Ok(())
}

/// 类型化 PostgreSQL 命令。`database` 为 `None` 时取容器 env `POSTGRES_DB`；
/// 为 `Some` 时必须是已过 PG 标识符白名单的库名。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum PgCommand {
    /// 轮询到业务库可连为止（每秒一次）；超时退出码 1。
    WaitReady {
        /// 就绪等待上限（秒）
        timeout_secs: usize,
    },
    /// 查询当前库名（元组形式输出，仅一行）。
    CurrentDatabase,
    /// 导出库表结构（`pg_dump --schema-only` 固定标志集）。
    DumpSchema {
        /// 目标库；`None` = 容器 env `POSTGRES_DB`
        database: Option<String>,
    },
    /// 库表对齐执行：事务组单事务提交，成功后 concurrent 组逐条执行、失败即停；
    /// stdout 输出 `RCODER_APPLY_TX_RC` / `RCODER_APPLY_CC_OK` / `RCODER_APPLY_CC_RC` 标记行。
    ApplySchema {
        /// 目标库；`None` = 容器 env `POSTGRES_DB`
        database: Option<String>,
        /// 事务组 SQL（整体在一个事务里执行）
        transactional_sql: String,
        /// concurrent 组语句（如 `CREATE INDEX CONCURRENTLY`），按顺序逐条执行
        concurrent_sql: Vec<String>,
    },
    /// 库存在性检查：存在输出 `1`，不存在输出空。
    DatabaseExists {
        /// 库名（PG 标识符白名单）
        database: String,
    },
    /// 建库（可选属主）。
    CreateDatabase {
        /// 库名（PG 标识符白名单）
        database: String,
        /// 属主角色名（须已存在）；`None` = 执行者（superuser）
        owner: Option<String>,
    },
    /// 下载快照文件（dev 快照 URL）：仅 http/https（重定向同限）、限大小/超时，内容作为 stdout。
    /// 退出码契约见 [`EXIT_DOWNLOAD_LOCAL`] 等常量。
    DownloadSnapshot {
        /// 快照 URL
        url: String,
        /// 大小上限（字节）；超过即失败，不把超大文件读进内存
        max_bytes: usize,
        /// 整次下载（含重定向）的超时（秒）
        timeout_secs: usize,
    },
    /// 执行代码根（`/home/user/{app_id}/code`）下的一个 SQL 文件：包内 `database/` 目录的
    /// 文件按原样执行，`ON_ERROR_STOP=on`，单文件原子性由 PG 事务语义决定。
    RunSqlFile {
        /// 应用 ID（容器内据此解析代码根）
        app_id: String,
        /// 相对代码根的路径（每段 `[A-Za-z0-9._-]`，不得 `..`，必须是 `.sql`）
        path: String,
    },
    /// 执行一段 SQL 脚本：容器内写入 0600 临时文件 → `psql --set ON_ERROR_STOP=on -f` → 删除。
    /// 用于"过滤掉结构 DDL 后的包内 SQL"。
    ApplySqlScript {
        /// 脚本原文（不得含 NUL；heredoc 分隔符独占行会被拒绝）
        sql: String,
    },
    /// 业务账号 TCP（scram）凭据验证：exit 0 = 传入密码与当前一致。
    VerifyCredentials {
        /// 账号名（PG 标识符白名单）
        username: String,
        /// 待验证的密码（经 `PGPASSWORD` 环境变量传入，不进 argv）
        password: String,
    },
    /// 角色存在性检查（本地 socket trust）：存在输出 `1`，不存在输出空。
    RoleExists {
        /// 账号名（PG 标识符白名单）
        username: String,
    },
    /// 改密（本地 trust）：`ALTER USER … WITH PASSWORD '…'`。
    AlterPassword {
        /// 账号名（PG 标识符白名单）
        username: String,
        /// 新密码
        password: String,
    },
    /// 建号（本地 trust）：`CREATE ROLE … LOGIN PASSWORD '…'`。
    CreateRole {
        /// 账号名（PG 标识符白名单）
        username: String,
        /// 初始密码
        password: String,
    },
}

impl PgCommand {
    /// 构造 apply 命令并做输入校验（heredoc 分隔符独占行会让 shell 渲染截断，直接拒绝）。
    pub fn apply_schema(
        database: Option<&str>,
        transactional_sql: &str,
        concurrent_statements: &[String],
    ) -> Result<Self, String> {
        let command = Self::ApplySchema {
            database: database.map(str::to_owned),
            transactional_sql: transactional_sql.to_owned(),
            concurrent_sql: concurrent_statements.to_vec(),
        };
        command.validate()?;
        Ok(command)
    }

    /// 变体自带的读写属性：调用方不再手工声明，避免"只读模式跑写命令"的错配。
    pub fn mode(&self) -> PgCommandMode {
        match self {
            Self::WaitReady { .. }
            | Self::CurrentDatabase
            | Self::DumpSchema { .. }
            | Self::DatabaseExists { .. }
            | Self::DownloadSnapshot { .. }
            | Self::VerifyCredentials { .. }
            | Self::RoleExists { .. } => PgCommandMode::ReadOnly,
            Self::ApplySchema { .. }
            | Self::CreateDatabase { .. }
            | Self::RunSqlFile { .. }
            | Self::ApplySqlScript { .. }
            | Self::AlterPassword { .. }
            | Self::CreateRole { .. } => PgCommandMode::Write,
        }
    }

    /// 执行前校验（容器侧必跑；rcoder 侧构造 apply 时也跑）。标识符白名单 +
    /// apply 输入约束（NUL、heredoc 分隔符独占行）。
    pub fn validate(&self) -> Result<(), String> {
        let database = match self {
            Self::WaitReady { timeout_secs } => {
                // 数值参与 Instant + Duration 运算：越界值在校验层拒绝，不让它走到运算。
                if *timeout_secs == 0 || *timeout_secs as u64 > PG_COMMAND_MAX_TIMEOUT_SECS {
                    return Err(format!(
                        "wait_ready timeout must be 1..={PG_COMMAND_MAX_TIMEOUT_SECS} seconds"
                    ));
                }
                None
            }
            Self::CurrentDatabase => None,
            Self::DumpSchema { database } => database.as_deref(),
            Self::ApplySchema {
                database,
                transactional_sql,
                concurrent_sql,
            } => {
                if transactional_sql
                    .lines()
                    .any(|line| line.trim_end() == PG_APPLY_HEREDOC_DELIMITER)
                {
                    return Err(format!(
                        "transactional sql contains the heredoc delimiter {PG_APPLY_HEREDOC_DELIMITER}"
                    ));
                }
                if transactional_sql.contains('\0')
                    || concurrent_sql.iter().any(|s| s.contains('\0'))
                {
                    return Err("sql must not contain NUL bytes".to_owned());
                }
                database.as_deref()
            }
            Self::DatabaseExists { database } => Some(database.as_str()),
            Self::CreateDatabase { database, owner } => {
                if let Some(owner) = owner {
                    validate_pg_identifier(owner)?;
                }
                Some(database.as_str())
            }
            Self::DownloadSnapshot {
                url,
                max_bytes,
                timeout_secs,
            } => {
                validate_snapshot_url(url)?;
                if *max_bytes == 0 {
                    return Err("max_bytes must be positive".to_owned());
                }
                if *timeout_secs == 0 || *timeout_secs as u64 > PG_COMMAND_MAX_TIMEOUT_SECS {
                    return Err(format!(
                        "download timeout must be 1..={PG_COMMAND_MAX_TIMEOUT_SECS} seconds"
                    ));
                }
                None
            }
            Self::RunSqlFile { app_id, path } => {
                if app_id.is_empty()
                    || !app_id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                {
                    return Err("app_id must be non-empty [A-Za-z0-9_-]".to_owned());
                }
                validate_sql_file_path(path)?;
                None
            }
            Self::ApplySqlScript { sql } => {
                if sql.contains('\0') {
                    return Err("sql must not contain NUL bytes".to_owned());
                }
                if sql
                    .lines()
                    .any(|line| line.trim_end() == PG_APPLY_HEREDOC_DELIMITER)
                {
                    return Err(format!(
                        "sql contains the heredoc delimiter {PG_APPLY_HEREDOC_DELIMITER}"
                    ));
                }
                None
            }
            Self::VerifyCredentials { username, password } => {
                validate_pg_identifier(username)?;
                if password.contains('\0') {
                    return Err("password must not contain NUL".to_owned());
                }
                None
            }
            Self::RoleExists { username } => {
                validate_pg_identifier(username)?;
                None
            }
            Self::AlterPassword { username, password }
            | Self::CreateRole { username, password } => {
                validate_pg_identifier(username)?;
                if password.is_empty() {
                    return Err("password must not be empty".to_owned());
                }
                if password.contains('\0') {
                    return Err("password must not contain NUL".to_owned());
                }
                None
            }
        };
        if let Some(database) = database {
            validate_pg_identifier(database)?;
        }
        Ok(())
    }

    /// 平台 exec 通道渲染（`sh -c` 脚本）。与 [`crate::pg_utils`] 的历史字符串构造函数
    /// 逐字节一致——prod 通道的行为契约由单测钉死。
    ///
    /// 未通过 [`Self::validate`] 的命令不会被静默改写：渲染为立即失败的脚本
    /// （退出码 [`PG_APPLY_EXIT_ENV_ERROR`]，stderr 说明原因），调用方按命令失败处理。
    pub fn shell(&self) -> String {
        if let Err(reason) = self.validate() {
            return format!(
                "echo {} >&2; exit {PG_APPLY_EXIT_ENV_ERROR}",
                pg_shell_quote(&format!("invalid pg command: {reason}"))
            );
        }
        match self {
            Self::WaitReady { timeout_secs } => format!(
                "for i in $(seq 1 {timeout_secs}); do \
psql -h /var/run/postgresql -U \"$POSTGRES_USER\" -d \"$POSTGRES_DB\" -tAc 'select 1' >/dev/null 2>&1 && exit 0; \
sleep 1; done; \
echo \"postgres or business db $POSTGRES_DB not ready\" >&2; exit 1"
            ),
            Self::CurrentDatabase => {
                "psql -X -U \"$POSTGRES_USER\" -d \"$POSTGRES_DB\" -tAc 'select current_database()'"
                    .to_owned()
            }
            Self::DumpSchema { database } => {
                format!(
                    "pg_dump -U \"$POSTGRES_USER\" -d {} {PG_SCHEMA_DUMP_FLAGS}",
                    shell_database(database.as_deref())
                )
            }
            Self::ApplySchema {
                database,
                transactional_sql,
                concurrent_sql,
            } => self.apply_script(database.as_deref(), transactional_sql, concurrent_sql),
            Self::DatabaseExists { database } => format!(
                "psql -U \"$POSTGRES_USER\" -d postgres -tAc {}",
                pg_shell_quote(&database_exists_sql(database))
            ),
            Self::CreateDatabase { database, owner } => format!(
                "psql -U \"$POSTGRES_USER\" -d postgres -v ON_ERROR_STOP=1 -c {}",
                pg_shell_quote(&create_database_sql(database, owner.as_deref()))
            ),
            Self::DownloadSnapshot {
                url,
                max_bytes,
                timeout_secs,
            } => snapshot_download_script(url, *max_bytes, *timeout_secs as u64),
            Self::RunSqlFile { app_id, path } => format!(
                "psql -U \"$POSTGRES_USER\" -d \"$POSTGRES_DB\" --set ON_ERROR_STOP=on -f '{}/{}'",
                crate::paths::app_code_root(app_id),
                path
            ),
            Self::ApplySqlScript { sql } => sql_script(sql),
            Self::VerifyCredentials { username, password } => {
                pg_verify_credentials_cmd(username, password)
            }
            Self::RoleExists { username } => pg_role_exists_cmd(username),
            Self::AlterPassword { username, password } => pg_alter_password_cmd(username, password),
            Self::CreateRole { username, password } => pg_create_role_cmd(username, password),
        }
    }

    fn apply_script(
        &self,
        database: Option<&str>,
        transactional_sql: &str,
        concurrent_statements: &[String],
    ) -> String {
        let db = shell_database(database);
        let mut script = String::from(
            "umask 077\nf=\"\"\nfinish() { rc=\"$1\"; if [ -n \"$f\" ]; then rm -f \"$f\"; fi; exit \"$rc\"; }\n",
        );
        if transactional_sql.trim().is_empty() {
            // 必须 echo：裸写 `RCODER_APPLY_TX_RC=0` 只是 shell 变量赋值，stdout 没有标记，
            // 解析端会按"脚本未报告结果"误判为结果未知（宿主机真实链路回归抓到）。
            script.push_str(&format!("echo \"{PG_APPLY_TX_RC_PREFIX}0\"\n"));
        } else {
            script.push_str("f=\"$(mktemp /tmp/rcoder-schema-apply.XXXXXX)\" || finish 97\n");
            let body = transactional_sql.trim_end();
            script.push_str(&format!(
                "cat > \"$f\" <<'{PG_APPLY_HEREDOC_DELIMITER}'\n{body}\n{PG_APPLY_HEREDOC_DELIMITER}\n"
            ));
            script.push_str(&format!(
                "psql -X -q -U \"$POSTGRES_USER\" -d {db} -v ON_ERROR_STOP=1 -1 -f \"$f\"; rc=$?\n"
            ));
            script.push_str(&format!(
                "echo \"{PG_APPLY_TX_RC_PREFIX}$rc\"; if [ \"$rc\" -ne 0 ]; then finish \"$rc\"; fi\n"
            ));
        }
        script.push_str("ok=0\n");
        for statement in concurrent_statements {
            script.push_str(&format!(
            "psql -X -q -U \"$POSTGRES_USER\" -d {db} -v ON_ERROR_STOP=1 -c {} || {{ rc=$?; echo \"{PG_APPLY_CC_OK_PREFIX}$ok\"; echo \"{PG_APPLY_CC_RC_PREFIX}$rc\"; finish \"$rc\"; }}\n",
            pg_shell_quote(statement)
        ));
            script.push_str("ok=$((ok+1))\n");
        }
        script.push_str(&format!(
            "echo \"{PG_APPLY_CC_OK_PREFIX}$ok\"\necho \"{PG_APPLY_CC_RC_PREFIX}0\"\nfinish 0\n"
        ));
        script
    }
}

/// 快照下载脚本（shell 形态，与 HTTP 执行器的退出码契约一致）：
/// 临时文件 → `curl`（仅 http/https、重定向同限、限时、限大小）→ 再按字节数兜底 → 输出。
pub fn snapshot_download_script(url: &str, max_bytes: usize, timeout_secs: u64) -> String {
    format!(
        "f=$(mktemp /tmp/rcoder-dev-schema.XXXXXX) || exit {local}; \
trap 'rm -f \"$f\"' EXIT; \
curl -fsSL --proto '=http,https' --proto-redir '=http,https' --max-time {timeout} --max-filesize {max} -o \"$f\" -- {url} || exit $?; \
size=$(wc -c <\"$f\") || exit {local}; \
if [ \"$size\" -gt {max} ]; then echo \"dev schema snapshot is $size bytes, exceeding the limit of {max} bytes\" >&2; exit {oversized}; fi; \
cat -- \"$f\"",
        local = EXIT_DOWNLOAD_LOCAL,
        oversized = EXIT_DOWNLOAD_OVERSIZED,
        timeout = timeout_secs,
        url = crate::shell::single_quote(url),
        max = max_bytes,
    )
}

/// SQL 脚本的 shell 形态：事务脚本同款的 0600 临时文件 + 带引号 heredoc（不分行展开）。
fn sql_script(sql: &str) -> String {
    format!(
        "umask 077\nf=\"$(mktemp /tmp/rcoder-sql-script.XXXXXX)\" || exit {env_error}\n\
finish() {{ rc=\"$1\"; if [ -n \"$f\" ]; then rm -f \"$f\"; fi; exit \"$rc\"; }}\n\
cat > \"$f\" <<'{delimiter}'\n{body}\n{delimiter}\n\
psql -X -q -U \"$POSTGRES_USER\" -d \"$POSTGRES_DB\" -v ON_ERROR_STOP=on -f \"$f\"; rc=$?\n\
finish \"$rc\"\n",
        env_error = PG_APPLY_EXIT_ENV_ERROR,
        delimiter = PG_APPLY_HEREDOC_DELIMITER,
        body = sql.trim_end(),
    )
}

/// `database` 的 shell 形态：`None` → `"$POSTGRES_DB"`（由 shell 展开）。
fn shell_database(database: Option<&str>) -> String {
    database
        .map(pg_quote_ident)
        .unwrap_or_else(|| "\"$POSTGRES_DB\"".to_owned())
}

/// 凭据验证命令的 psql 参数（与 [`pg_verify_credentials_cmd`] 同一语义；密码经 `PGPASSWORD`
/// 环境变量传入）。
pub fn verify_credentials_process(
    username: &str,
    password: &str,
) -> (Vec<String>, Vec<(&'static str, String)>) {
    let args = vec![
        "-X".to_owned(),
        "-w".to_owned(),
        "-h".to_owned(),
        "127.0.0.1".to_owned(),
        "-U".to_owned(),
        pg_quote_ident(username),
        "-d".to_owned(),
        "postgres".to_owned(),
        "-v".to_owned(),
        "ON_ERROR_STOP=1".to_owned(),
        "-tAc".to_owned(),
        "SELECT 1".to_owned(),
    ];
    let env = vec![
        ("PGPASSWORD", password.to_owned()),
        ("PGCONNECT_TIMEOUT", "5".to_owned()),
        ("PGOPTIONS", "-c statement_timeout=5000".to_owned()),
    ];
    (args, env)
}

/// 库存在性 SQL（rcoder 渲染与容器侧无 shell 执行共用同一拼装）。
pub fn database_exists_sql(database: &str) -> String {
    format!(
        "SELECT 1 FROM pg_database WHERE datname='{}'",
        pg_escape_literal(database)
    )
}

/// 角色存在性 SQL（与 [`pg_role_exists_cmd`] 内嵌的 SQL 同一拼装）。
pub fn role_exists_sql(username: &str) -> String {
    format!(
        "SELECT 1 FROM pg_roles WHERE rolname='{}'",
        pg_escape_literal(username)
    )
}

/// 改密 SQL（与 [`pg_alter_password_cmd`] 内嵌的 SQL 同一拼装）。
pub fn alter_password_sql(username: &str, password: &str) -> String {
    format!(
        "ALTER USER {} WITH PASSWORD '{}'",
        pg_quote_ident(username),
        pg_escape_literal(password)
    )
}

/// 建号 SQL（与 [`pg_create_role_cmd`] 内嵌的 SQL 同一拼装）。
pub fn create_role_sql(username: &str, password: &str) -> String {
    format!(
        "CREATE ROLE {} LOGIN PASSWORD '{}'",
        pg_quote_ident(username),
        pg_escape_literal(password)
    )
}

/// 建库 SQL（rcoder 渲染与容器侧无 shell 执行共用同一拼装）。
pub fn create_database_sql(database: &str, owner: Option<&str>) -> String {
    let owner_clause = owner
        .map(|owner| format!(" OWNER {}", pg_quote_ident(owner)))
        .unwrap_or_default();
    format!("CREATE DATABASE {}{owner_clause}", pg_quote_ident(database))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 旧字符串构造函数（`pg_utils`）的输出 oracle：迁移前用固定输入抓取，
    /// 迁移后 `shell()` 必须逐字节一致——prod/平台 exec 通道行为不变的证据。
    #[test]
    fn shell_matches_legacy_string_builders_byte_for_byte() {
        let concurrent = vec![
            "CREATE INDEX CONCURRENTLY idx ON a (i)".to_owned(),
            "CREATE UNIQUE INDEX CONCURRENTLY u ON a (i) WHERE (i IS NOT NULL)".to_owned(),
        ];
        assert_eq!(
            PgCommand::WaitReady { timeout_secs: 60 }.shell(),
            "for i in $(seq 1 60); do psql -h /var/run/postgresql -U \"$POSTGRES_USER\" -d \"$POSTGRES_DB\" -tAc 'select 1' >/dev/null 2>&1 && exit 0; sleep 1; done; echo \"postgres or business db $POSTGRES_DB not ready\" >&2; exit 1"
        );
        assert_eq!(
            PgCommand::CurrentDatabase.shell(),
            "psql -X -U \"$POSTGRES_USER\" -d \"$POSTGRES_DB\" -tAc 'select current_database()'"
        );
        assert_eq!(
            PgCommand::DumpSchema { database: None }.shell(),
            "pg_dump -U \"$POSTGRES_USER\" -d \"$POSTGRES_DB\" --schema-only --no-owner --no-privileges --no-security-labels --no-publications --no-subscriptions"
        );
        assert_eq!(
            PgCommand::DumpSchema {
                database: Some("appdb".into())
            }
            .shell(),
            "pg_dump -U \"$POSTGRES_USER\" -d \"appdb\" --schema-only --no-owner --no-privileges --no-security-labels --no-publications --no-subscriptions"
        );
        assert_eq!(
            PgCommand::apply_schema(None, "CREATE TABLE a (i int);\n", &concurrent)
                .unwrap()
                .shell(),
            "umask 077\nf=\"\"\nfinish() { rc=\"$1\"; if [ -n \"$f\" ]; then rm -f \"$f\"; fi; exit \"$rc\"; }\n\
f=\"$(mktemp /tmp/rcoder-schema-apply.XXXXXX)\" || finish 97\n\
cat > \"$f\" <<'RCODER_SCHEMA_APPLY_EOF'\nCREATE TABLE a (i int);\nRCODER_SCHEMA_APPLY_EOF\n\
psql -X -q -U \"$POSTGRES_USER\" -d \"$POSTGRES_DB\" -v ON_ERROR_STOP=1 -1 -f \"$f\"; rc=$?\n\
echo \"RCODER_APPLY_TX_RC=$rc\"; if [ \"$rc\" -ne 0 ]; then finish \"$rc\"; fi\n\
ok=0\n\
psql -X -q -U \"$POSTGRES_USER\" -d \"$POSTGRES_DB\" -v ON_ERROR_STOP=1 -c 'CREATE INDEX CONCURRENTLY idx ON a (i)' || { rc=$?; echo \"RCODER_APPLY_CC_OK=$ok\"; echo \"RCODER_APPLY_CC_RC=$rc\"; finish \"$rc\"; }\n\
ok=$((ok+1))\n\
psql -X -q -U \"$POSTGRES_USER\" -d \"$POSTGRES_DB\" -v ON_ERROR_STOP=1 -c 'CREATE UNIQUE INDEX CONCURRENTLY u ON a (i) WHERE (i IS NOT NULL)' || { rc=$?; echo \"RCODER_APPLY_CC_OK=$ok\"; echo \"RCODER_APPLY_CC_RC=$rc\"; finish \"$rc\"; }\n\
ok=$((ok+1))\n\
echo \"RCODER_APPLY_CC_OK=$ok\"\n\
echo \"RCODER_APPLY_CC_RC=0\"\n\
finish 0\n"
        );
        assert_eq!(
            PgCommand::apply_schema(Some("appdb"), "", &[])
                .unwrap()
                .shell(),
            "umask 077\nf=\"\"\nfinish() { rc=\"$1\"; if [ -n \"$f\" ]; then rm -f \"$f\"; fi; exit \"$rc\"; }\n\
echo \"RCODER_APPLY_TX_RC=0\"\n\
ok=0\n\
echo \"RCODER_APPLY_CC_OK=$ok\"\n\
echo \"RCODER_APPLY_CC_RC=0\"\n\
finish 0\n"
        );
        assert_eq!(
            PgCommand::DatabaseExists {
                database: "newdb".into()
            }
            .shell(),
            "psql -U \"$POSTGRES_USER\" -d postgres -tAc 'SELECT 1 FROM pg_database WHERE datname='\\''newdb'\\'''"
        );
        assert_eq!(
            PgCommand::CreateDatabase {
                database: "newdb".into(),
                owner: None,
            }
            .shell(),
            "psql -U \"$POSTGRES_USER\" -d postgres -v ON_ERROR_STOP=1 -c 'CREATE DATABASE \"newdb\"'"
        );
        assert_eq!(
            PgCommand::CreateDatabase {
                database: "newdb".into(),
                owner: Some("biz".into()),
            }
            .shell(),
            "psql -U \"$POSTGRES_USER\" -d postgres -v ON_ERROR_STOP=1 -c 'CREATE DATABASE \"newdb\" OWNER \"biz\"'"
        );
    }

    /// pg_utils 的历史构造函数必须是 `shell()` 的薄包装（单一实现）。
    #[test]
    fn legacy_builders_delegate_to_shell() {
        let concurrent = ["CREATE INDEX CONCURRENTLY i ON a (i)".to_owned()];
        assert_eq!(
            crate::pg_utils::pg_wait_ready_cmd(7),
            PgCommand::WaitReady { timeout_secs: 7 }.shell()
        );
        assert_eq!(
            crate::pg_utils::pg_schema_dump_cmd(Some("appdb")),
            PgCommand::DumpSchema {
                database: Some("appdb".into())
            }
            .shell()
        );
        assert_eq!(
            crate::pg_utils::pg_apply_schema_script(None, "select 1", &concurrent).unwrap(),
            PgCommand::apply_schema(None, "select 1", &concurrent)
                .unwrap()
                .shell()
        );
        assert_eq!(
            crate::pg_utils::pg_database_exists_cmd("newdb"),
            PgCommand::DatabaseExists {
                database: "newdb".into()
            }
            .shell()
        );
        assert_eq!(
            crate::pg_utils::pg_create_database_cmd("newdb", Some("biz")),
            PgCommand::CreateDatabase {
                database: "newdb".into(),
                owner: Some("biz".into())
            }
            .shell()
        );
    }

    #[test]
    fn wire_is_tagged_snake_case_and_rejects_unknown_fields() {
        let dump: PgCommand =
            serde_json::from_str(r#"{"op":"dump_schema","database":"appdb"}"#).unwrap();
        assert_eq!(
            dump,
            PgCommand::DumpSchema {
                database: Some("appdb".into())
            }
        );
        assert_eq!(
            serde_json::to_value(PgCommand::CurrentDatabase).unwrap(),
            serde_json::json!({"op": "current_database"})
        );
        let apply = PgCommand::apply_schema(None, "select 1", &["select 2".to_owned()]).unwrap();
        assert_eq!(
            serde_json::to_value(&apply).unwrap(),
            serde_json::json!({
                "op": "apply_schema",
                "database": null,
                "transactional_sql": "select 1",
                "concurrent_sql": ["select 2"],
            })
        );
        // 未知字段、未知变体、缺字段一律拒绝（容器侧不吞多余输入）
        assert!(
            serde_json::from_str::<PgCommand>(r#"{"op":"dump_schema","database":null,"sql":"x"}"#)
                .is_err()
        );
        assert!(serde_json::from_str::<PgCommand>(r#"{"op":"sh","command":"id"}"#).is_err());
        assert!(serde_json::from_str::<PgCommand>(r#"{"op":"create_database"}"#).is_err());
        assert!(serde_json::from_str::<PgCommand>(r#""ls -la""#).is_err());
    }

    /// 部署链新变体：shell 形态与既有字符串/脚本逐字节一致（旧通道仍可用，行为不变）。
    #[test]
    fn deploy_chain_variants_render_the_legacy_shell_forms() {
        let download = PgCommand::DownloadSnapshot {
            url: "https://files.example/a'b(v2).sql".into(),
            max_bytes: 4096,
            timeout_secs: 30,
        }
        .shell();
        assert_eq!(
            download,
            "f=$(mktemp /tmp/rcoder-dev-schema.XXXXXX) || exit 97; \
trap 'rm -f \"$f\"' EXIT; \
curl -fsSL --proto '=http,https' --proto-redir '=http,https' --max-time 30 --max-filesize 4096 -o \"$f\" -- 'https://files.example/a'\\''b(v2).sql' || exit $?; \
size=$(wc -c <\"$f\") || exit 97; \
if [ \"$size\" -gt 4096 ]; then echo \"dev schema snapshot is $size bytes, exceeding the limit of 4096 bytes\" >&2; exit 98; fi; \
cat -- \"$f\""
        );
        assert_eq!(
            PgCommand::RunSqlFile {
                app_id: "app-1".into(),
                path: "database/001_init.sql".into(),
            }
            .shell(),
            "psql -U \"$POSTGRES_USER\" -d \"$POSTGRES_DB\" --set ON_ERROR_STOP=on -f '/home/user/app-1/code/database/001_init.sql'"
        );
        let script = PgCommand::ApplySqlScript {
            sql: "INSERT INTO t VALUES (1);\n".into(),
        }
        .shell();
        assert!(
            script
                .starts_with("umask 077\nf=\"$(mktemp /tmp/rcoder-sql-script.XXXXXX)\" || exit 97"),
            "{script}"
        );
        assert!(
            script.contains(
                "<<'RCODER_SCHEMA_APPLY_EOF'\nINSERT INTO t VALUES (1);\nRCODER_SCHEMA_APPLY_EOF"
            ),
            "{script}"
        );
        assert!(
            script.contains("--set ON_ERROR_STOP=on") || script.contains("-v ON_ERROR_STOP=on")
        );
        assert_eq!(
            PgCommand::VerifyCredentials {
                username: "biz".into(),
                password: "p'w".into(),
            }
            .shell(),
            pg_verify_credentials_cmd("biz", "p'w")
        );
        assert_eq!(
            PgCommand::RoleExists {
                username: "biz".into()
            }
            .shell(),
            pg_role_exists_cmd("biz")
        );
        assert_eq!(
            PgCommand::AlterPassword {
                username: "biz".into(),
                password: "p'w".into(),
            }
            .shell(),
            pg_alter_password_cmd("biz", "p'w")
        );
        assert_eq!(
            PgCommand::CreateRole {
                username: "newbie".into(),
                password: "p".into(),
            }
            .shell(),
            pg_create_role_cmd("newbie", "p")
        );
    }

    #[test]
    fn deploy_chain_variants_validate_untrusted_input_and_wire_as_snake_case() {
        let ok = |command: &PgCommand| command.validate().is_ok();
        assert!(ok(&PgCommand::DownloadSnapshot {
            url: "http://10.0.0.1:8080/dev.sql".into(),
            max_bytes: 1024,
            timeout_secs: 5,
        }));
        for bad in [
            PgCommand::DownloadSnapshot {
                url: "ftp://x/dev.sql".into(),
                max_bytes: 1024,
                timeout_secs: 5,
            },
            PgCommand::DownloadSnapshot {
                url: "http://x/a b.sql".into(),
                max_bytes: 1024,
                timeout_secs: 5,
            },
            PgCommand::DownloadSnapshot {
                url: "http://x/dev.sql".into(),
                max_bytes: 0,
                timeout_secs: 5,
            },
            PgCommand::DownloadSnapshot {
                url: "http://x/dev.sql".into(),
                max_bytes: 1024,
                timeout_secs: 0,
            },
            PgCommand::RunSqlFile {
                app_id: "app-1".into(),
                path: "../etc/passwd.sql".into(),
            },
            PgCommand::RunSqlFile {
                app_id: "app-1".into(),
                path: "/etc/passwd.sql".into(),
            },
            PgCommand::RunSqlFile {
                app_id: "app-1".into(),
                path: "database/建表.sql".into(),
            },
            PgCommand::RunSqlFile {
                app_id: "app-1".into(),
                path: "database/init.txt".into(),
            },
            PgCommand::RunSqlFile {
                app_id: "app id".into(),
                path: "database/init.sql".into(),
            },
            PgCommand::ApplySqlScript { sql: "a\0b".into() },
            PgCommand::ApplySqlScript {
                sql: "select 1\nRCODER_SCHEMA_APPLY_EOF".into(),
            },
            PgCommand::VerifyCredentials {
                username: "x'; DROP".into(),
                password: "p".into(),
            },
            PgCommand::AlterPassword {
                username: "biz".into(),
                password: String::new(),
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
        assert!(ok(&PgCommand::RunSqlFile {
            app_id: "app-1".into(),
            path: "backend-go/database/V1__init.sql".into(),
        }));
        assert_eq!(
            PgCommand::RunSqlFile {
                app_id: "a".into(),
                path: "p.sql".into(),
            }
            .mode(),
            PgCommandMode::Write
        );
        assert_eq!(
            PgCommand::DownloadSnapshot {
                url: "http://x".into(),
                max_bytes: 1,
                timeout_secs: 1,
            }
            .mode(),
            PgCommandMode::ReadOnly
        );
        let wire = serde_json::to_value(PgCommand::VerifyCredentials {
            username: "biz".into(),
            password: "p".into(),
        })
        .unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"op": "verify_credentials", "username": "biz", "password": "p"})
        );
        assert!(
            serde_json::from_str::<PgCommand>(
                r#"{"op":"run_sql_file","app_id":"a","path":"x.sql","extra":1}"#
            )
            .is_err()
        );
        // 命令级预算与契约常量一致
        assert_eq!(PG_COMMAND_MAX_TIMEOUT_SECS, 7200);
    }

    #[test]
    fn mode_is_derived_from_the_variant() {
        assert_eq!(
            PgCommand::WaitReady { timeout_secs: 1 }.mode(),
            PgCommandMode::ReadOnly
        );
        assert_eq!(PgCommand::CurrentDatabase.mode(), PgCommandMode::ReadOnly);
        assert_eq!(
            PgCommand::DumpSchema { database: None }.mode(),
            PgCommandMode::ReadOnly
        );
        assert_eq!(
            PgCommand::DatabaseExists {
                database: "d".into()
            }
            .mode(),
            PgCommandMode::ReadOnly
        );
        assert_eq!(
            PgCommand::apply_schema(None, "", &[]).unwrap().mode(),
            PgCommandMode::Write
        );
        assert_eq!(
            PgCommand::CreateDatabase {
                database: "d".into(),
                owner: None
            }
            .mode(),
            PgCommandMode::Write
        );
    }

    /// 容器侧执行前校验：标识符白名单与 apply 输入约束，不合法直接拒绝；
    /// 绕过构造器直接建出的非法命令也不会被 `shell()` 静默改写成"看起来正常"的脚本。
    #[test]
    fn validate_rejects_untrusted_input_before_execution() {
        let injection = PgCommand::DatabaseExists {
            database: "db'; DROP TABLE x;--".into(),
        };
        assert!(injection.validate().is_err());
        assert!(
            injection
                .shell()
                .starts_with("echo 'invalid pg command: PG identifier")
        );
        assert!(injection.shell().ends_with("; exit 97"));
        assert!(
            PgCommand::CreateDatabase {
                database: "ok".into(),
                owner: Some("bad-owner".into()),
            }
            .validate()
            .is_err()
        );
        assert!(PgCommand::apply_schema(None, "select 1\nRCODER_SCHEMA_APPLY_EOF", &[]).is_err());
        assert!(PgCommand::apply_schema(None, "a\0b", &[]).is_err());
        assert!(PgCommand::apply_schema(None, "select 1", &["x\0".to_owned()]).is_err());
        assert!(PgCommand::WaitReady { timeout_secs: 0 }.validate().is_err());
        // 来自不可信 JSON 的超大预算：校验层拒绝，不会走到 Instant + Duration 运算
        assert!(
            PgCommand::WaitReady {
                timeout_secs: usize::MAX
            }
            .validate()
            .is_err()
        );
        assert!(
            PgCommand::WaitReady {
                timeout_secs: PG_COMMAND_MAX_TIMEOUT_SECS as usize
            }
            .validate()
            .is_ok()
        );
        assert!(
            PgCommand::apply_schema(Some("appdb"), "select 1", &[])
                .unwrap()
                .validate()
                .is_ok()
        );
    }
}
