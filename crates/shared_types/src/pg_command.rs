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
    PG_APPLY_HEREDOC_DELIMITER, PG_APPLY_TX_RC_PREFIX, PG_SCHEMA_DUMP_FLAGS, pg_escape_literal,
    pg_quote_ident, pg_shell_quote, validate_pg_identifier,
};

/// 单条命令执行预算的上限（秒）。请求级预算与 [`PgCommand::WaitReady`] 自带的等待上限
/// 都受它约束：预算会参与 `Instant + Duration` 运算，来自不可信输入的数值必须先夹住，
/// 否则溢出会让容器进程 panic。
pub const PG_COMMAND_MAX_TIMEOUT_SECS: u64 = 7200;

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
            | Self::DatabaseExists { .. } => PgCommandMode::ReadOnly,
            Self::ApplySchema { .. } | Self::CreateDatabase { .. } => PgCommandMode::Write,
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

/// `database` 的 shell 形态：`None` → `"$POSTGRES_DB"`（由 shell 展开）。
fn shell_database(database: Option<&str>) -> String {
    database
        .map(pg_quote_ident)
        .unwrap_or_else(|| "\"$POSTGRES_DB\"".to_owned())
}

/// 库存在性 SQL（rcoder 渲染与容器侧无 shell 执行共用同一拼装）。
pub fn database_exists_sql(database: &str) -> String {
    format!(
        "SELECT 1 FROM pg_database WHERE datname='{}'",
        pg_escape_literal(database)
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
