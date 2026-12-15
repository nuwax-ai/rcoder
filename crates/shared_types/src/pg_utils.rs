//! PostgreSQL 标识符与字面量的校验 / 转义工具
//!
//! PG 标识符规则 (SQL 标准 + PG 扩展):
//! - 长度 1..=63 字节 (与 PostgreSQL `NAMEDATALEN - 1` 一致；超长时显式报错)
//! - 首字符: 字母 (a-zA-Z) 或下划线 `_`
//! - 后续字符: 字母 / 数字 / 下划线
//! - 大小写保留 (加双引号时不折叠为小写)
//!
//! 防御原则: 白名单校验为主 + SQL 转义 (replace) 为纵深防御。两者缺一会增加注入面。

use std::result::Result;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PgIdentifierValidationError {
    Empty,
    TooLong,
    InvalidFirstByte,
    InvalidByte,
}

fn validate_pg_identifier_length(length: usize) -> Result<(), PgIdentifierValidationError> {
    if length == 0 {
        return Err(PgIdentifierValidationError::Empty);
    }
    if length > 63 {
        return Err(PgIdentifierValidationError::TooLong);
    }
    Ok(())
}

fn is_pg_identifier_first_byte(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn is_pg_identifier_continuation_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Shared byte-level validation kernel used by the public string API and Kani.
fn validate_pg_identifier_bytes(bytes: &[u8]) -> Result<(), PgIdentifierValidationError> {
    validate_pg_identifier_length(bytes.len())?;

    let Some((&first, rest)) = bytes.split_first() else {
        return Err(PgIdentifierValidationError::Empty);
    };
    if !is_pg_identifier_first_byte(first) {
        return Err(PgIdentifierValidationError::InvalidFirstByte);
    }
    for &byte in rest {
        if !is_pg_identifier_continuation_byte(byte) {
            return Err(PgIdentifierValidationError::InvalidByte);
        }
    }
    Ok(())
}

/// PG 标识符校验 — 白名单, 拒绝即报错
///
/// 规则: `[a-zA-Z_][a-zA-Z0-9_]*`, 长度 1..=63 字节。
/// `str::len()` 返回字节数；当前白名单只允许 ASCII，因此也等于字符数。
pub fn validate_pg_identifier(name: &str) -> Result<(), String> {
    match validate_pg_identifier_bytes(name.as_bytes()) {
        Ok(()) => Ok(()),
        Err(PgIdentifierValidationError::Empty) => {
            Err("PG identifier must be 1..=63 bytes, got 0".to_string())
        }
        Err(PgIdentifierValidationError::TooLong) => Err(format!(
            "PG identifier must be 1..=63 bytes, got {len}",
            len = name.len()
        )),
        Err(PgIdentifierValidationError::InvalidFirstByte) => {
            Err("PG identifier must start with letter or '_'".to_string())
        }
        Err(PgIdentifierValidationError::InvalidByte) => {
            Err("PG identifier: only [a-zA-Z0-9_] allowed after the first char".to_string())
        }
    }
}

/// PG SQL 字符串字面量转义 — 标准 escape `'` → `''`
///
/// 注意: 仅转义单引号。完整防注入需配合 validate 白名单使用；
/// 不能防御 `\` 在 standard_conforming_strings=off 模式下的歧义, 但 PG 14+ 默认 on。
pub fn pg_escape_literal(value: &str) -> String {
    value.replace('\'', "''")
}

// Explicit E strings remain correct even if standard_conforming_strings is off.
fn pg_explicit_literal(value: &str) -> String {
    format!("E'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
}

fn validate_password_operation(
    context: &crate::UserAppExecutionContext,
    scope: crate::UserAppOperationScope,
    username: &str,
) -> Result<&'static str, String> {
    context.validate_identity(&context.app_id)?;
    validate_pg_identifier(username)?;
    match scope {
        crate::UserAppOperationScope::Dev => Ok("dev"),
        crate::UserAppOperationScope::Prod => Ok("prod"),
        crate::UserAppOperationScope::Application => {
            Err("Database writes require dev or prod scope".into())
        }
    }
}

/// PG 标识符转义 — 标识符里 `"` → `""` (配合双引号引用)
pub fn pg_quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// 常见保留字：作为标识符时必须加引号。
const PG_RESERVED_KEYWORDS: [&str; 58] = [
    "all",
    "and",
    "any",
    "array",
    "as",
    "both",
    "case",
    "check",
    "collate",
    "column",
    "constraint",
    "create",
    "current_date",
    "current_time",
    "current_timestamp",
    "current_user",
    "default",
    "deferrable",
    "distinct",
    "else",
    "end",
    "false",
    "for",
    "foreign",
    "from",
    "grant",
    "group",
    "having",
    "in",
    "index",
    "initially",
    "into",
    "key",
    "like",
    "localtime",
    "localtimestamp",
    "not",
    "null",
    "on",
    "only",
    "or",
    "order",
    "primary",
    "references",
    "select",
    "session_user",
    "some",
    "table",
    "then",
    "to",
    "true",
    "union",
    "unique",
    "user",
    "when",
    "where",
    "with",
    // 内部单字节类型 `"char"`（普通 `char` 已被分析器规范化为 bpchar，不受影响）
    "char",
];

/// 与 pg_dump 一致的标识符引用：小写下划线名且非保留字时不加引号，否则加双引号。
/// 用于类型名、`nextval('public.t_id_seq'::regclass)` 这类需要与 pg_dump 文本一致的输出。
pub fn pg_quote_ident_auto(name: &str) -> String {
    let plain = !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !PG_RESERVED_KEYWORDS.contains(&name);
    if plain {
        name.to_owned()
    } else {
        pg_quote_ident(name)
    }
}

/// PG 就绪等待命令（容器内轮询，`timeout_secs` 预算）——
/// 唤醒/刚建的容器 phase=Running 不等于容器内 PG 已可连（initdb/启动窗口），
/// 改密类 exec 前置执行可避免竞态。exit 0=就绪；超时 exit 1（stderr 有原因）。
///
/// 就绪口径 = **业务库可连**（`psql -d "$POSTGRES_DB"` 2xx）而非仅 socket 在听：
/// PG init 中间态（initdb 完成 socket 已监听、业务库 createdb 尚未跑完/曾静默
/// 失败）下 `pg_isready` 会误判就绪，随后业务查询 FATAL "database does not
/// exist"。容器 ENV（POSTGRES_USER/POSTGRES_DB）经 sh -c 展开在。
pub fn pg_wait_ready_cmd(timeout_secs: usize) -> String {
    format!(
        "for i in $(seq 1 {timeout_secs}); do \
psql -h /var/run/postgresql -U \"$POSTGRES_USER\" -d \"$POSTGRES_DB\" -tAc 'select 1' >/dev/null 2>&1 && exit 0; \
sleep 1; done; \
echo \"postgres or business db $POSTGRES_DB not ready\" >&2; exit 1"
    )
}

// ── 容器内 PG 凭据对齐命令构造（userApp dev/prod 双环境共用；经各自执行通道跑 sh -c） ──

/// sh 单引号安全包裹（`'` → `'\''`）——密码等自由文本进 shell 环境变量的标准转义。
///
/// 实现在通用的 [`crate::shell::single_quote`]（迁移 Job 的 rclone 参数用同一
/// 套转义，避免两份实现漂移）；本名保留给 PG 命令构造的既有调用方。
pub fn pg_shell_quote(value: &str) -> String {
    crate::shell::single_quote(value)
}

/// 凭据验证命令（TCP scram 认证）：exit 0 = 传入密码与该账号当前密码一致。
///
/// 走 `-h 127.0.0.1` 强制 TCP（镜像 initdb `--auth-host=scram-sha-256`），
/// 不落 trust 通道；`username` 须先过 [`validate_pg_identifier`] 白名单。
pub fn pg_verify_credentials_cmd(username: &str, password: &str) -> String {
    format!(
        "env -u PGHOSTADDR -u PGSERVICE PGPASSWORD={} PGCONNECT_TIMEOUT=5 PGOPTIONS='-c statement_timeout=5000' psql -X -w -h 127.0.0.1 -U {} -d postgres -v ON_ERROR_STOP=1 -tAc 'SELECT 1'",
        pg_shell_quote(password),
        pg_quote_ident(username)
    )
}

/// Explicit local administration channel, independent from business POSTGRES_USER.
/// Its username must come from the captured PG initialization identity.
#[derive(Debug, Clone)]
pub struct PgAdministrationTarget {
    username: String,
    socket_directory: String,
}

impl PgAdministrationTarget {
    pub fn new(username: String, socket_directory: String) -> Result<Self, String> {
        validate_pg_identifier(&username)?;
        if !socket_directory.starts_with('/') || socket_directory.contains('\0') {
            return Err("PostgreSQL management socket must be an absolute path".into());
        }
        Ok(Self {
            username,
            socket_directory,
        })
    }

    fn command(&self, sql: &str) -> String {
        self.command_with_options(sql, "-c statement_timeout=5000")
    }

    fn command_with_options(&self, sql: &str, options: &str) -> String {
        format!(
            "env -u PGHOSTADDR -u PGSERVICE PGCONNECT_TIMEOUT=5 PGOPTIONS={} psql -X -w -h {} -U {} -d postgres -v ON_ERROR_STOP=1 -qAtc {}",
            pg_shell_quote(options),
            pg_shell_quote(&self.socket_directory),
            pg_shell_quote(&self.username),
            pg_shell_quote(sql)
        )
    }

    pub fn ready_command(&self) -> String {
        self.command("SELECT 1")
    }

    /// Database bootstrap is asynchronous in the image. Verify the business
    /// database through the management socket before applying credentials.
    /// Neither business authentication nor application readiness is required.
    pub fn business_database_ready_command(&self) -> String {
        format!(
            "test -n \"${{POSTGRES_DB:-}}\" && env -u PGHOSTADDR -u PGSERVICE PGCONNECT_TIMEOUT=5 PGOPTIONS='-c statement_timeout=5000' psql -X -w -h {} -U {} -d \"$POSTGRES_DB\" -v ON_ERROR_STOP=1 -tAc 'SELECT 1'",
            pg_shell_quote(&self.socket_directory),
            pg_shell_quote(&self.username)
        )
    }

    /// Password mutation and its immutable receipt commit in the same PG
    /// transaction. A late duplicate observes the original writer transaction
    /// and cannot overwrite a later operation's password.
    pub fn password_operation_command(
        &self,
        context: &crate::UserAppExecutionContext,
        scope: crate::UserAppOperationScope,
        username: &str,
        password: &str,
        create: bool,
    ) -> Result<String, String> {
        let scope = validate_password_operation(context, scope, username)?;
        if password.is_empty() || password.contains('\0') {
            return Err("Password must be nonempty and contain no NUL".into());
        }
        let mut sql = String::from(include_str!("pg_password_receipt_schema.sql"));
        sql.push_str("\nBEGIN ISOLATION LEVEL READ COMMITTED;\n");
        for (key, value) in [
            ("app_id", context.app_id.as_str()),
            ("lifecycle_id", context.lifecycle_id.as_str()),
            ("operation_id", context.operation_id.as_str()),
            ("fingerprint", context.request_fingerprint.as_str()),
            ("scope", scope),
            ("username", username),
            ("private_password", password),
            ("create_role", if create { "true" } else { "false" }),
        ] {
            sql.push_str(&format!(
                "SET LOCAL rcoder.{key} = {};\n",
                pg_explicit_literal(value)
            ));
        }
        sql.push_str(include_str!("pg_password_receipt.sql"));
        sql.push_str("\nCOMMIT;");
        // Session-local log settings prevent a failed compound statement from
        // echoing its private input to the default PostgreSQL error log. The
        // captured initialization administrator has permission to set these.
        Ok(self.command_with_options(&sql,
            "-c statement_timeout=5000 -c idle_in_transaction_session_timeout=5000 -c log_statement=none -c log_min_error_statement=panic -c log_parameter_max_length_on_error=0"))
    }

    /// A missing/failed query is not evidence of rollback. Recovery may only use
    /// a matching committed row; the table deliberately stores no password.
    pub fn password_operation_receipt_command(
        &self,
        context: &crate::UserAppExecutionContext,
        scope: crate::UserAppOperationScope,
        username: &str,
    ) -> Result<String, String> {
        let scope = validate_password_operation(context, scope, username)?;
        Ok(self.command(&format!(
            "SELECT 1 FROM rcoder_management.password_receipts WHERE app_id={} AND lifecycle_id={} AND scope={} AND operation_id={} AND request_fingerprint={} AND target_username={} AND outcome='committed'",
            pg_explicit_literal(&context.app_id), pg_explicit_literal(&context.lifecycle_id),
            pg_explicit_literal(scope), pg_explicit_literal(&context.operation_id),
            pg_explicit_literal(&context.request_fingerprint), pg_explicit_literal(username),
        )))
    }

    /// Fence a delayed writer using the original identity. Callers must retain
    /// the control-plane lease until the transaction has committed and the
    /// returned outcome has been verified. Empty output is an identity conflict.
    pub fn password_operation_cancel_command(
        &self,
        context: &crate::UserAppExecutionContext,
        scope: crate::UserAppOperationScope,
        username: &str,
    ) -> Result<String, String> {
        let scope = validate_password_operation(context, scope, username)?;
        let mut sql = String::from(include_str!("pg_password_receipt_schema.sql"));
        sql.push_str("\nBEGIN ISOLATION LEVEL READ COMMITTED;\n");
        for (key, value) in [
            ("app_id", context.app_id.as_str()),
            ("lifecycle_id", context.lifecycle_id.as_str()),
            ("operation_id", context.operation_id.as_str()),
            ("fingerprint", context.request_fingerprint.as_str()),
            ("scope", scope),
            ("username", username),
        ] {
            sql.push_str(&format!(
                "SET LOCAL rcoder.{key} = {};\n",
                pg_explicit_literal(value)
            ));
        }
        sql.push_str(include_str!("pg_password_cancel.sql"));
        sql.push_str("\nCOMMIT;");
        Ok(self.command_with_options(
            &sql,
            "-c statement_timeout=5000 -c idle_in_transaction_session_timeout=5000",
        ))
    }

    pub fn role_exists_command(&self, username: &str) -> Result<String, String> {
        validate_pg_identifier(username)?;
        Ok(self.command(&format!(
            "SELECT 1 FROM pg_roles WHERE rolname='{}'",
            pg_escape_literal(username)
        )))
    }

    /// Provision a missing business role through the captured initialization identity.
    /// Callers must hold the lifecycle mutation fence before dispatching this command.
    pub fn create_role_command(&self, username: &str, password: &str) -> Result<String, String> {
        validate_pg_identifier(username)?;
        if password.is_empty() {
            return Err("password must not be empty".into());
        }
        Ok(self.command(&format!(
            "CREATE ROLE {} LOGIN PASSWORD '{}'",
            pg_quote_ident(username),
            pg_escape_literal(password)
        )))
    }

    pub fn alter_password_command(&self, username: &str, password: &str) -> Result<String, String> {
        validate_pg_identifier(username)?;
        if password.is_empty() {
            return Err("password must not be empty".into());
        }
        Ok(self.command(&format!(
            "ALTER USER {} WITH PASSWORD '{}'",
            pg_quote_ident(username),
            pg_escape_literal(password)
        )))
    }
}

/// 角色存在检查命令（本地 trust 免密，`$POSTGRES_USER` 为镜像 ENV）。
/// `username` 须先过 [`validate_pg_identifier`] 白名单（调用方保证）；
/// SQL 参数整体单引号包裹作纵深防御。
pub fn pg_role_exists_cmd(username: &str) -> String {
    let sql = format!(
        "SELECT 1 FROM pg_roles WHERE rolname='{}'",
        pg_escape_literal(username)
    );
    format!(
        "psql -U \"$POSTGRES_USER\" -d postgres -tAc {}",
        pg_shell_quote(&sql)
    )
}

/// 密码重置命令（本地 trust 免密 ALTER USER；任意已存在账号）。
///
/// `-c` 的 SQL 参数整体经 [`pg_shell_quote`] 单引号包裹——密码是自由文本，
/// 不能落 shell 双引号（`$`/反引号/`"` 在双引号内保持活性：注入 + 含特殊字符
/// 的密码先被 shell 改写、复验必失败的密码损坏双重问题）。SQL 串内的 `'` 已由
/// [`pg_escape_literal`] 转为 `''`，在 shell 单引号内安全。
pub fn pg_alter_password_cmd(username: &str, password: &str) -> String {
    let sql = format!(
        "ALTER USER {} WITH PASSWORD '{}'",
        pg_quote_ident(username),
        pg_escape_literal(password)
    );
    format!(
        "psql -U \"$POSTGRES_USER\" -d postgres -v ON_ERROR_STOP=1 -c {}",
        pg_shell_quote(&sql)
    )
}

/// 超户自身密码重置命令（本地 trust；重置目标 = 当前连接用户 = `$POSTGRES_USER`）。
///
/// 用 SQL 的 `CURRENT_USER` 取代把 `"$POSTGRES_USER"` 内嵌进命令行——后者依赖
/// shell 双引号开合的巧合展开（POSTGRES_USER 含空格还会分词），前者由 psql 会话
/// 身份直接解析，无变量展开依赖。
pub fn pg_alter_current_user_password_cmd(password: &str) -> String {
    let sql = format!(
        "ALTER USER CURRENT_USER WITH PASSWORD '{}'",
        pg_escape_literal(password)
    );
    format!(
        "psql -U \"$POSTGRES_USER\" -d postgres -v ON_ERROR_STOP=1 -c {}",
        pg_shell_quote(&sql)
    )
}

/// 建号命令（本地 trust `CREATE ROLE ... LOGIN`；userApp 账号 upsert 的"不存在"分支）。
///
/// `username` 须先过 [`validate_pg_identifier`] 白名单（调用方保证）；
/// 标识符经 [`pg_quote_ident`]、密码字面量经 [`pg_escape_literal`]、SQL 整体经
/// [`pg_shell_quote`] 单引号包裹——三层防线与 [`pg_alter_password_cmd`] 同款。
pub fn pg_create_role_cmd(username: &str, password: &str) -> String {
    let sql = format!(
        "CREATE ROLE {} LOGIN PASSWORD '{}'",
        pg_quote_ident(username),
        pg_escape_literal(password)
    );
    format!(
        "psql -U \"$POSTGRES_USER\" -d postgres -v ON_ERROR_STOP=1 -c {}",
        pg_shell_quote(&sql)
    )
}

/// 库存在性检查命令（本地 trust `-tAc`：命中输出 `1`、未命中输出空——
/// 比 CREATE 失败后解析 stderr 稳定，PG 不支持 CREATE DATABASE IF NOT EXISTS）。
/// `db` 须先过 [`validate_pg_identifier`] 白名单；SQL 参数整体单引号包裹作纵深防御。
pub fn pg_database_exists_cmd(db: &str) -> String {
    let sql = format!(
        "SELECT 1 FROM pg_database WHERE datname='{}'",
        pg_escape_literal(db)
    );
    format!(
        "psql -U \"$POSTGRES_USER\" -d postgres -tAc {}",
        pg_shell_quote(&sql)
    )
}

/// 建库命令（本地 trust `CREATE DATABASE`，可选 OWNER）。
/// `db`/`owner` 须先过 [`validate_pg_identifier`] 白名单（调用方保证）。
pub fn pg_create_database_cmd(db: &str, owner: Option<&str>) -> String {
    let owner_clause = owner
        .map(|o| format!(" OWNER {}", pg_quote_ident(o)))
        .unwrap_or_default();
    let sql = format!("CREATE DATABASE {}{owner_clause}", pg_quote_ident(db));
    format!(
        "psql -U \"$POSTGRES_USER\" -d postgres -v ON_ERROR_STOP=1 -c {}",
        pg_shell_quote(&sql)
    )
}

// ---------------------------------------------------------------------------
// 库表结构导出 / 对齐执行（userapp_forward::db_schema）
// ---------------------------------------------------------------------------

/// `pg_dump` 导出库表结构的固定标志集。导出与执行后核对共用同一常量，保证调用方
/// "看过的"与"核对用的"是同一形态。不用 `--no-comments`：注释属二期对象，先留在快照里。
pub const PG_SCHEMA_DUMP_FLAGS: &str = "--schema-only --no-owner --no-privileges --no-security-labels --no-publications --no-subscriptions";

/// 库表结构导出命令（容器内本地 socket trust）。`database` 缺省取容器内 `$POSTGRES_DB`；
/// 提供时须先过 [`validate_pg_identifier`] 白名单（调用方保证）。
pub fn pg_schema_dump_cmd(database: Option<&str>) -> String {
    let db = database
        .map(pg_quote_ident)
        .unwrap_or_else(|| "\"$POSTGRES_DB\"".to_owned());
    format!("pg_dump -U \"$POSTGRES_USER\" -d {db} {PG_SCHEMA_DUMP_FLAGS}")
}

/// apply 脚本写入事务组 SQL 的 heredoc 分隔符。SQL 文本里若出现独占一行的同名串，
/// heredoc 会提前截断，因此生成前检查并拒绝。
pub const PG_APPLY_HEREDOC_DELIMITER: &str = "RCODER_SCHEMA_APPLY_EOF";
/// 脚本 stdout 中的结果标记行：事务组 psql 退出码。
pub const PG_APPLY_TX_RC_PREFIX: &str = "RCODER_APPLY_TX_RC=";
/// 脚本 stdout 中的结果标记行：concurrent 组已成功执行的语句数。
pub const PG_APPLY_CC_OK_PREFIX: &str = "RCODER_APPLY_CC_OK=";
/// 脚本 stdout 中的结果标记行：concurrent 组最后一条语句的退出码。
pub const PG_APPLY_CC_RC_PREFIX: &str = "RCODER_APPLY_CC_RC=";
/// 脚本自身环境错误（mktemp 失败）的退出码，与 psql 退出码区间区分。
pub const PG_APPLY_EXIT_ENV_ERROR: i64 = 97;

/// apply 脚本的执行结果（由 [`parse_pg_apply_markers`] 从 stdout 解析）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PgApplyScriptOutcome {
    /// 事务组 psql 退出码；0 表示单事务已提交。
    pub transactional_rc: i64,
    /// concurrent 组已成功执行的语句数（逐条生效，不回滚）。
    pub concurrent_ok: usize,
    /// concurrent 组最后一条语句的退出码；0 表示全部成功。
    pub concurrent_rc: i64,
}

/// 生成容器内对齐执行脚本（`sh -c`）：
/// 1. 事务组写入 0600 临时文件，`psql -X -q -v ON_ERROR_STOP=1 -1 -f`（单事务）；
/// 2. 事务组提交成功后，concurrent 组逐条 `psql -c`（`CREATE INDEX CONCURRENTLY`
///    不能进事务），失败即停；
/// 3. 无论如何都删除临时文件，并以 psql 退出码退出；stdout 打印结果标记行。
///
/// 事务组只含 emit 产物，不拼接调用方原文；heredoc 用带引号分隔符，内容不做 shell
/// 展开。`database` 规则同 [`pg_schema_dump_cmd`]。
pub fn pg_apply_schema_script(
    database: Option<&str>,
    transactional_sql: &str,
    concurrent_statements: &[String],
) -> Result<String, String> {
    if transactional_sql
        .lines()
        .any(|line| line.trim_end() == PG_APPLY_HEREDOC_DELIMITER)
    {
        return Err(format!(
            "transactional sql contains the heredoc delimiter {PG_APPLY_HEREDOC_DELIMITER}"
        ));
    }
    if transactional_sql.contains('\0') || concurrent_statements.iter().any(|s| s.contains('\0')) {
        return Err("sql must not contain NUL bytes".to_owned());
    }
    let db = database
        .map(pg_quote_ident)
        .unwrap_or_else(|| "\"$POSTGRES_DB\"".to_owned());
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
    Ok(script)
}

/// 从脚本 stdout 解析结果标记行。缺事务组标记（脚本未跑到标记输出，如被杀）返回 None。
pub fn parse_pg_apply_markers(stdout: &str) -> Option<PgApplyScriptOutcome> {
    let mut transactional_rc = None;
    let mut concurrent_ok = 0usize;
    let mut concurrent_rc = 0i64;
    for line in stdout.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix(PG_APPLY_TX_RC_PREFIX) {
            transactional_rc = value.trim().parse().ok();
        } else if let Some(value) = line.strip_prefix(PG_APPLY_CC_OK_PREFIX) {
            concurrent_ok = value.trim().parse().unwrap_or(concurrent_ok);
        } else if let Some(value) = line.strip_prefix(PG_APPLY_CC_RC_PREFIX) {
            concurrent_rc = value.trim().parse().unwrap_or(concurrent_rc);
        }
    }
    Some(PgApplyScriptOutcome {
        transactional_rc: transactional_rc?,
        concurrent_ok,
        concurrent_rc,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn business_database_readiness_uses_captured_admin_and_business_database() {
        let admin =
            PgAdministrationTarget::new("initialadmin".into(), "/var/run/postgresql".into())
                .unwrap();
        let command = admin.business_database_ready_command();
        assert!(command.contains("-U 'initialadmin'"));
        assert!(command.contains("-d \"$POSTGRES_DB\""));
        assert!(command.contains("test -n \"${POSTGRES_DB:-}\""));
        assert!(!command.contains("$POSTGRES_USER"));
        assert!(!command.contains("127.0.0.1"));
    }

    #[test]
    fn validate_ok() {
        assert!(validate_pg_identifier("my_db").is_ok());
        assert!(validate_pg_identifier("_hidden").is_ok());
        assert!(validate_pg_identifier("Db123").is_ok());
        assert!(validate_pg_identifier(&"a".repeat(63)).is_ok());
    }

    #[test]
    fn validate_rejects_empty() {
        assert!(validate_pg_identifier("").is_err());
    }

    #[test]
    fn validate_rejects_too_long() {
        assert!(validate_pg_identifier(&"a".repeat(64)).is_err());
        assert_eq!(
            validate_pg_identifier(&"é".repeat(32)).unwrap_err(),
            "PG identifier must be 1..=63 bytes, got 64"
        );
    }

    #[test]
    fn validate_rejects_start_digit() {
        assert!(validate_pg_identifier("1db").is_err());
    }

    #[test]
    fn validate_rejects_dash() {
        assert!(validate_pg_identifier("my-db").is_err());
    }

    #[test]
    fn validate_rejects_space() {
        assert!(validate_pg_identifier("my db").is_err());
    }

    #[test]
    fn validate_rejects_injection() {
        assert!(validate_pg_identifier("foo'; DROP TABLE users;--").is_err());
        assert!(validate_pg_identifier("$(whoami)").is_err());
        assert!(validate_pg_identifier("`id`").is_err());
        assert!(validate_pg_identifier("\"").is_err());
    }

    #[test]
    fn escape_literal() {
        assert_eq!(pg_escape_literal("it's"), "it''s");
        assert_eq!(pg_escape_literal("no_quote"), "no_quote");
        assert_eq!(pg_escape_literal("' OR '1'='1"), "'' OR ''1''=''1");
    }

    #[test]
    fn quote_ident() {
        assert_eq!(pg_quote_ident("my db"), "\"my db\"");
        assert_eq!(pg_quote_ident("weird\"name"), "\"weird\"\"name\"");
    }

    #[test]
    fn shell_quote_escapes_single_quote() {
        assert_eq!(pg_shell_quote("plain"), "'plain'");
        assert_eq!(pg_shell_quote("it's"), r"'it'\''s'");
        assert_eq!(pg_shell_quote("a'; rm -rf /"), r"'a'\''; rm -rf /'");
    }

    #[test]
    fn verify_cmd_forces_tcp_scram() {
        let cmd = pg_verify_credentials_cmd("app", "s3cret");
        assert!(
            cmd.starts_with(
                "env -u PGHOSTADDR -u PGSERVICE PGPASSWORD='s3cret' PGCONNECT_TIMEOUT=5"
            )
        );
        assert!(cmd.contains("psql -X -w -h 127.0.0.1"));
        assert!(cmd.contains("statement_timeout=5000"));
        assert!(cmd.contains("ON_ERROR_STOP=1"));
        assert!(cmd.contains(r#"-U "app""#));
    }

    fn receipt_context() -> crate::UserAppExecutionContext {
        crate::UserAppExecutionContext {
            app_id: "receiptapp".into(),
            lifecycle_id: "receiptlife".into(),
            operation_id: "receiptop".into(),
            executor_id: "receiptworker".into(),
            request_fingerprint: "a".repeat(64),
        }
    }

    #[test]
    fn password_receipt_rejects_invalid_input_before_execution() {
        let admin =
            PgAdministrationTarget::new("admin".into(), "/var/run/postgresql".into()).unwrap();
        let context = receipt_context();
        for password in ["", "bad\0password"] {
            assert!(
                admin
                    .password_operation_command(
                        &context,
                        crate::UserAppOperationScope::Prod,
                        "business",
                        password,
                        false
                    )
                    .is_err()
            );
        }
        assert!(
            admin
                .password_operation_command(
                    &context,
                    crate::UserAppOperationScope::Application,
                    "business",
                    "fixture",
                    false
                )
                .is_err()
        );
        assert!(
            admin
                .password_operation_receipt_command(
                    &context,
                    crate::UserAppOperationScope::Prod,
                    "bad-account"
                )
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn password_receipt_shell_preserves_sql_and_private_literal() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let psql = directory.path().join("psql");
        std::fs::write(
            &psql,
            "#!/bin/sh\nfor arg; do last=$arg; done\nprintf '%s' \"$last\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&psql, std::fs::Permissions::from_mode(0o700)).unwrap();
        let password = "fixture'\\$rcoder_password_operation$; $(touch unwanted)";
        let admin =
            PgAdministrationTarget::new("admin".into(), "/var/run/postgresql".into()).unwrap();
        let command = admin
            .password_operation_command(
                &receipt_context(),
                crate::UserAppOperationScope::Prod,
                "business",
                password,
                false,
            )
            .unwrap();
        let result = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .current_dir(directory.path())
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", directory.path().display()),
            )
            .output()
            .unwrap();
        assert!(result.status.success());
        let sql = String::from_utf8(result.stdout).unwrap();
        assert!(sql.starts_with(include_str!("pg_password_receipt_schema.sql")));
        assert!(sql.contains("BEGIN ISOLATION LEVEL READ COMMITTED;"));
        assert!(sql.ends_with("COMMIT;"));
        assert!(sql.contains(&format!(
            "SET LOCAL rcoder.private_password = {};",
            pg_explicit_literal(password)
        )));
        assert!(sql.contains(include_str!("pg_password_receipt.sql")));
        assert!(!directory.path().join("unwanted").exists());
        assert!(!include_str!("pg_password_receipt.sql").contains("FOR UPDATE"));
    }

    #[cfg(unix)]
    #[test]
    fn postgres_commands_unset_service_instead_of_selecting_empty_service() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("psql");
        std::fs::write(
            &executable,
            "#!/bin/sh\ntest -z \"${PGSERVICE+x}\" && test -z \"${PGHOSTADDR+x}\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let admin =
            PgAdministrationTarget::new("admin".into(), "/var/run/postgresql".into()).unwrap();
        for command in [
            admin.ready_command(),
            admin.business_database_ready_command(),
            pg_verify_credentials_cmd("business", "password"),
        ] {
            let result = std::process::Command::new("sh")
                .args(["-c", &command])
                .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
                .env("POSTGRES_DB", "business")
                .env("PGSERVICE", "unrelated-service")
                .env("PGHOSTADDR", "192.0.2.1")
                .status()
                .unwrap();
            assert!(result.success());
        }
    }

    #[test]
    fn explicit_admin_never_uses_business_identity() {
        let admin =
            PgAdministrationTarget::new("initialadmin".into(), "/var/run/postgresql".into())
                .unwrap();
        for command in [
            admin.ready_command(),
            admin.role_exists_command("business").unwrap(),
            admin.alter_password_command("business", "pa'ss").unwrap(),
        ] {
            assert!(command.contains("-h '/var/run/postgresql' -U 'initialadmin'"));
            assert!(!command.contains("$POSTGRES_USER"));
            assert!(command.contains("-X -w"));
        }
        assert!(admin.alter_password_command("bad-role", "pw").is_err());
        assert!(PgAdministrationTarget::new("admin".into(), "localhost".into()).is_err());
    }

    #[test]
    fn alter_cmd_escapes_password_literal() {
        let cmd = pg_alter_password_cmd("app", "pa'ss");
        // 双层转义正确性：PG 层 ' → ''（SQL 串内），再经 shell 层整体单引号包裹
        // （' → '\''）——期望串用同一构造器合成，避免手算两层叠加
        let sql = format!(
            "ALTER USER {} WITH PASSWORD '{}'",
            pg_quote_ident("app"),
            pg_escape_literal("pa'ss")
        );
        assert!(cmd.contains(&pg_shell_quote(&sql)), "got: {cmd}");
    }

    #[test]
    fn alter_cmd_shell_quotes_sql_argument() {
        // shell 注入面：密码含 $/`/" 时不得在命令行保持活性——SQL 参数须整体单引号包裹。
        // 断言用运行时构造的串，避开 raw 字符串与嵌套引号的定界歧义。
        let password: String = ['a', '$', '`', 'b', '"', 'c'].into_iter().collect();
        let cmd = pg_alter_password_cmd("app", &password);
        let expected_prefix = format!("-c 'ALTER USER {} WITH PASSWORD '", pg_quote_ident("app"));
        assert!(
            cmd.contains(&expected_prefix),
            "SQL 参数未单引号包裹: {cmd}"
        );
        let double_quoted_sql = "-c \"ALTER".to_string();
        assert!(
            !cmd.contains(&double_quoted_sql),
            "不应再有双引号包 SQL: {cmd}"
        );
    }

    #[test]
    fn alter_current_user_cmd_has_no_variable_expansion_dependency() {
        let cmd = pg_alter_current_user_password_cmd("pw");
        assert!(cmd.contains("ALTER USER CURRENT_USER"));
        assert!(cmd.contains(r#"-c 'ALTER"#));
    }

    #[test]
    fn create_role_cmd_shape_and_escaping() {
        let cmd = pg_create_role_cmd("biz_user", "pa'ss");
        // SQL 层：标识符双引号 + 密码 ' → ''；shell 层整体单引号包裹
        let sql = format!(
            "CREATE ROLE {} LOGIN PASSWORD '{}'",
            pg_quote_ident("biz_user"),
            pg_escape_literal("pa'ss")
        );
        assert_eq!(
            cmd,
            format!(
                "psql -U \"$POSTGRES_USER\" -d postgres -v ON_ERROR_STOP=1 -c {}",
                pg_shell_quote(&sql)
            )
        );
        // 注入面：密码里的 shell 元字符被整体关在单引号内
        assert!(cmd.contains(&pg_shell_quote(&sql)));
    }

    #[test]
    fn database_exists_cmd_uses_plain_output() {
        let cmd = pg_database_exists_cmd("mydb");
        // -tAc 纯输出（命中 1/未命中空），不靠 stderr 文本判定；
        // SQL 经 shell 层转义（' → '\''），期望串用同款构造器合成避免手算叠加
        let sql = format!(
            "SELECT 1 FROM pg_database WHERE datname='{}'",
            pg_escape_literal("mydb")
        );
        assert!(cmd.contains(" -tAc "));
        assert!(cmd.contains(&pg_shell_quote(&sql)));
    }

    #[test]
    fn create_database_cmd_owner_clause() {
        let bare = pg_create_database_cmd("mydb", None);
        assert!(bare.contains(r#"CREATE DATABASE "mydb""#));
        assert!(!bare.contains("OWNER"));
        let owned = pg_create_database_cmd("mydb", Some("biz_user"));
        assert!(owned.contains(r#"CREATE DATABASE "mydb" OWNER "biz_user""#));
    }
}

/// Symbolic proof for the exact byte grammar used by `validate_pg_identifier`.
/// String escaping remains covered by concrete nextest cases.
#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn contract_first_byte(byte: u8) -> bool {
        matches!(byte, b'A'..=b'Z' | b'a'..=b'z' | b'_')
    }

    fn contract_continuation_byte(byte: u8) -> bool {
        matches!(byte, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_')
    }

    /// For every byte string of length 0..=64, acceptance matches the complete
    /// 1..=63-byte PostgreSQL identifier grammar. No content assumptions narrow
    /// the symbolic input; length 64 exercises the first rejected boundary.
    #[kani::proof]
    #[kani::unwind(66)]
    fn pg_identifier_symbolic_grammar() {
        let bytes: [u8; 64] = kani::any();
        let symbolic_length: u8 = kani::any();
        kani::assume(symbolic_length <= 64);
        let length = symbolic_length as usize;

        let actual = validate_pg_identifier_bytes(&bytes[..length]).is_ok();
        let mut expected = (1..=63).contains(&length);
        if expected {
            expected = contract_first_byte(bytes[0]);
            let mut index = 1usize;
            while expected && index < length {
                expected = contract_continuation_byte(bytes[index]);
                index += 1;
            }
        }
        assert_eq!(actual, expected);
    }

    /// Length is checked for every machine-sized value, including lengths above
    /// the bounded byte buffer used by the grammar proof.
    #[kani::proof]
    fn pg_identifier_symbolic_length() {
        let length: usize = kani::any();
        let actual = validate_pg_identifier_length(length).is_ok();
        let expected = length >= 1 && length <= 63;
        assert_eq!(actual, expected);
    }
}

#[cfg(test)]
mod pg_schema_tests {
    use super::*;

    #[test]
    fn auto_quote_only_quotes_mixed_case_or_reserved_names() {
        assert_eq!(pg_quote_ident_auto("public"), "public");
        assert_eq!(pg_quote_ident_auto("int4"), "int4");
        assert_eq!(pg_quote_ident_auto("t_id_seq"), "t_id_seq");
        assert_eq!(pg_quote_ident_auto("char"), "\"char\"");
        assert_eq!(pg_quote_ident_auto("order"), "\"order\"");
        assert_eq!(pg_quote_ident_auto("Users"), "\"Users\"");
        assert_eq!(pg_quote_ident_auto("a\"b"), "\"a\"\"b\"");
        assert_eq!(pg_quote_ident_auto(""), "\"\"");
    }

    #[test]
    fn schema_dump_cmd_pins_flags_and_quotes_database() {
        let default = pg_schema_dump_cmd(None);
        assert!(
            default.starts_with("pg_dump -U \"$POSTGRES_USER\" -d \"$POSTGRES_DB\" --schema-only")
        );
        assert!(default.contains("--no-owner --no-privileges"));
        assert!(
            !default.contains("--no-comments"),
            "comments stay in the snapshot for phase 2"
        );
        assert_eq!(default.matches("--schema-only").count(), 1);
        let named = pg_schema_dump_cmd(Some("appdb"));
        assert!(named.contains("-d \"appdb\" "));
        // 不含单引号/反引号/`$(`：标识符已过白名单并加引号，命令行无注入面
        assert!(!named.contains('\'') && !named.contains("$("));
    }

    #[test]
    fn apply_script_runs_transaction_then_concurrent_statements_and_cleans_up() {
        let script = pg_apply_schema_script(
            Some("appdb"),
            "-- [1] table\nCREATE TABLE public.t (a int);\n",
            &["CREATE INDEX CONCURRENTLY i ON public.t (a);".to_owned()],
        )
        .unwrap();
        // 事务组：带引号 heredoc（内容不展开）、单事务、ON_ERROR_STOP
        assert!(script.contains("<<'RCODER_SCHEMA_APPLY_EOF'\n-- [1] table\nCREATE TABLE public.t (a int);\nRCODER_SCHEMA_APPLY_EOF\n"));
        assert!(script.contains(
            "psql -X -q -U \"$POSTGRES_USER\" -d \"appdb\" -v ON_ERROR_STOP=1 -1 -f \"$f\""
        ));
        // concurrent 组：逐条 -c，不进事务
        assert!(
            script.contains(
                "-v ON_ERROR_STOP=1 -c 'CREATE INDEX CONCURRENTLY i ON public.t (a);' || {"
            )
        );
        // 清理与标记行
        assert!(script.contains("rm -f \"$f\""));
        assert!(script.contains("echo \"RCODER_APPLY_TX_RC=$rc\""));
        assert!(script.trim_end().ends_with("finish 0"));
    }

    #[test]
    fn apply_script_empty_transaction_skips_psql_file() {
        let script = pg_apply_schema_script(None, "  \n", &[]).unwrap();
        // 标记必须经 echo 输出：裸写 `RCODER_APPLY_TX_RC=0` 只是变量赋值
        assert!(script.contains("echo \"RCODER_APPLY_TX_RC=0\"\n"));
        assert!(!script.contains("mktemp"));
        assert!(
            !script.contains("psql"),
            "nothing to run: no psql invocation"
        );
        assert!(script.contains("ok=0"));
        assert!(script.trim_end().ends_with("finish 0"));
    }

    #[test]
    fn apply_script_rejects_heredoc_delimiter_line_and_nul() {
        let error = pg_apply_schema_script(
            None,
            "CREATE TABLE t (a text);\nRCODER_SCHEMA_APPLY_EOF  \n",
            &[],
        )
        .unwrap_err();
        assert!(error.contains("heredoc delimiter"));
        let error = pg_apply_schema_script(None, "CREATE TABLE t (a text);\0", &[]).unwrap_err();
        assert!(error.contains("NUL"));
        // 字面量内跨行出现分隔符（非独占一行）不会截断 heredoc，允许
        assert!(
            pg_apply_schema_script(None, "SELECT 'x\nRCODER_SCHEMA_APPLY_EOF; y';", &[]).is_ok()
        );
    }

    #[test]
    fn apply_markers_parse_success_partial_and_missing() {
        let success = parse_pg_apply_markers(
            "CREATE TABLE\nRCODER_APPLY_TX_RC=0\nRCODER_APPLY_CC_OK=2\nRCODER_APPLY_CC_RC=0\n",
        )
        .unwrap();
        assert_eq!(
            success,
            PgApplyScriptOutcome {
                transactional_rc: 0,
                concurrent_ok: 2,
                concurrent_rc: 0
            }
        );
        let tx_failed =
            parse_pg_apply_markers("ERROR:  syntax error\nRCODER_APPLY_TX_RC=3\n").unwrap();
        assert_eq!(tx_failed.transactional_rc, 3);
        assert_eq!(tx_failed.concurrent_ok, 0);
        let cc_failed = parse_pg_apply_markers(
            "RCODER_APPLY_TX_RC=0\nRCODER_APPLY_CC_OK=1\nRCODER_APPLY_CC_RC=3\n",
        )
        .unwrap();
        assert_eq!((cc_failed.concurrent_ok, cc_failed.concurrent_rc), (1, 3));
        assert!(parse_pg_apply_markers("killed before markers").is_none());
    }

    /// 用真实 `/bin/sh` 跑生成的脚本，`psql` 用记录参数的桩替换：三个分支的结果标记
    /// 必须出现在 stdout（宿主机真实链路曾因空事务组未 echo 而被误判为结果未知）。
    #[cfg(unix)]
    fn run_script_with_stub_psql(
        transactional: &str,
        concurrent: &[String],
        fail_on_call: Option<usize>,
    ) -> (i64, String, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("psql.log");
        let stub = dir.path().join("psql");
        let fail = fail_on_call.map(|n| n + 1).unwrap_or(usize::MAX);
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\necho \"$@\" >> {log}\nn=$(wc -l < {log} | tr -d ' ')\nif [ \"$n\" = \"{fail}\" ]; then echo 'ERROR:  stub failure' >&2; exit 3; fi\nexit 0\n",
                log = log.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let script = pg_apply_schema_script(Some("appdb"), transactional, concurrent).unwrap();
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    dir.path().display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("POSTGRES_USER", "stubuser")
            .output()
            .unwrap();
        let calls = std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        (
            output.status.code().unwrap_or(-1) as i64,
            String::from_utf8_lossy(&output.stdout).to_string(),
            calls,
        )
    }

    #[cfg(unix)]
    #[test]
    fn apply_script_reports_markers_for_concurrent_only_plan() {
        let (code, stdout, calls) = run_script_with_stub_psql(
            "",
            &[
                "CREATE INDEX CONCURRENTLY a ON t (x);".to_owned(),
                "CREATE INDEX CONCURRENTLY b ON t (y);".to_owned(),
            ],
            None,
        );
        assert_eq!(code, 0);
        let markers = parse_pg_apply_markers(&stdout).expect("markers must be reported");
        assert_eq!(
            (
                markers.transactional_rc,
                markers.concurrent_ok,
                markers.concurrent_rc
            ),
            (0, 2, 0)
        );
        assert_eq!(calls.len(), 2, "two psql -c invocations: {calls:?}");
        assert!(
            calls
                .iter()
                .all(|c| c.contains("-c ") && c.contains("CONCURRENTLY"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn apply_script_runs_transaction_then_concurrent_and_stops_on_failure() {
        let (code, stdout, calls) = run_script_with_stub_psql(
            "-- [0] table\nCREATE TABLE t (a int);\n",
            &[
                "CREATE INDEX CONCURRENTLY a ON t (a);".to_owned(),
                "CREATE INDEX CONCURRENTLY b ON t (a);".to_owned(),
            ],
            Some(2),
        );
        assert_eq!(code, 3, "third psql call fails: {stdout}");
        let markers = parse_pg_apply_markers(&stdout).expect("markers must be reported");
        assert_eq!(
            (
                markers.transactional_rc,
                markers.concurrent_ok,
                markers.concurrent_rc
            ),
            (0, 1, 3)
        );
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(
            calls[0].contains("-1 -f"),
            "transaction group runs via -1 -f: {}",
            calls[0]
        );
        assert!(calls[1].contains("CONCURRENTLY a"));
        assert!(calls[2].contains("CONCURRENTLY b"));
    }

    #[cfg(unix)]
    #[test]
    fn apply_script_transaction_failure_reports_nonzero_and_skips_concurrent() {
        let (code, stdout, calls) = run_script_with_stub_psql(
            "CREATE TABLE t (a int);\n",
            &["CREATE INDEX CONCURRENTLY a ON t (a);".to_owned()],
            Some(0),
        );
        assert_eq!(code, 3);
        let markers = parse_pg_apply_markers(&stdout).expect("markers must be reported");
        assert_eq!(markers.transactional_rc, 3);
        assert_eq!(
            calls.len(),
            1,
            "concurrent group must not run after rollback: {calls:?}"
        );
    }
}
