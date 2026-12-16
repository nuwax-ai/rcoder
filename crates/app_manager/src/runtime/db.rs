//! Userapp 容器内 PostgreSQL 管理（从 service.rs 拆出，extension-impl）。
//!
//! 职责：`align_db_credentials`（凭据对齐，流程单头
//! `shared_types::align_pg_credentials`）、`execute_database_sql`（包内 SQL）。
//! 改密/建库 HTTP 面已按拍板下线，统一走 rcoder 转发层
//! `/api/v1/userapp/db/{app_stage}/*`——userapp_forward::db 的 app_stage 双环境 +
//! （dbx 预置连接已改为容器内 socket 免密,与改密链解耦）。
//!
//! PG 命令全部经运行容器内常驻 file-server 的类型化 `pg-command` 接口（容器间网络，
//! 载荷走请求体、容器侧不经 shell），不再经容器 exec 跑 shell 字符串。

use std::time::Duration;

use async_trait::async_trait;
use tracing::info;

use crate::models::*;
use crate::service::AppService;
use crate::utils::*;

/// Userapp 运行容器的类型化 PG 命令通道：唤醒/定位（与文件转发同一寻址）→ 运行容器
/// file-server 的 `POST /api/v1/userapp/pg-command`。请求与证据逻辑在
/// [`shared_types::PgHttpChannel`]。
pub(crate) struct ContainerHttpPgRunner {
    client: &'static reqwest::Client,
    base: String,
    app_id: String,
    credentials: shared_types::FileServerRequestCredentials,
    command_timeout: Duration,
}

impl ContainerHttpPgRunner {
    /// 解析通道（独立请求入口）：唤醒（有请求即唤醒）→ 运行容器 IP → 等容器内 PG 就绪。
    pub(crate) async fn resolve(
        service: &AppService,
        app_id: &str,
        command_timeout: Duration,
    ) -> AppResult<Self> {
        let base = match test_base_override() {
            Some(base) => base,
            None => {
                service
                    .app_files_base(shared_types::UserappStage::Prod, app_id)
                    .await?
            }
        };
        Self::with_base(service, app_id, base, command_timeout).await
    }

    /// 解析通道（部署链内）：调用方已持有操作租约、容器已在运行，只定位不再唤醒——
    /// `ensure_running` 会把当前部署操作自己判成"进行中"而拒绝。
    pub(crate) async fn resolve_running(
        service: &AppService,
        app_id: &str,
        command_timeout: Duration,
    ) -> AppResult<Self> {
        let base = match test_base_override() {
            Some(base) => base,
            None => {
                let runtime = service.get_app(app_id).await?;
                let instance = runtime.health.instance.ok_or_else(|| {
                    AppOperationError::InvalidState(format!(
                        "app {app_id} has no ready runtime IP for PostgreSQL commands"
                    ))
                })?;
                if instance.ip.is_empty() {
                    return Err(AppOperationError::InvalidState(format!(
                        "app {app_id} has no ready runtime IP for PostgreSQL commands"
                    )));
                }
                // deploy-host 形态经 published 注册表拨 127.0.0.1:{host_port}；
                // 容器 / K8s 形态容器 IP 直拨
                shared_types::runtime_file_server_base(&instance.name, &instance.ip).map_err(
                    |error| {
                        AppOperationError::Diagnostic(shared_types::WakeFailure::new(
                            shared_types::ERR_RUNTIME_UNAVAILABLE,
                            "pg_command",
                            error.to_string(),
                        ))
                    },
                )?
            }
        };
        Self::with_base(service, app_id, base, command_timeout).await
    }

    async fn with_base(
        service: &AppService,
        app_id: &str,
        base: String,
        command_timeout: Duration,
    ) -> AppResult<Self> {
        let credentials = service
            .file_request_credentials(
                shared_types::UserappStage::Prod,
                app_id,
                tokio::time::Instant::now() + command_timeout + Duration::from_secs(30),
            )
            .await?;
        let runner = Self {
            client: crate::ops::forward_client(),
            base,
            app_id: app_id.to_string(),
            credentials,
            command_timeout,
        };
        runner.wait_ready().await?;
        Ok(runner)
    }

    fn http(&self) -> shared_types::PgHttpChannel<'_> {
        shared_types::PgHttpChannel {
            client: self.client,
            base: &self.base,
            app_id: &self.app_id,
            credentials: &self.credentials,
            command_timeout: self.command_timeout,
        }
    }

    /// 容器内 PG 就绪等待（唤醒后 initdb/PG 启动窗口内 psql 会撞竞态）；
    /// AlreadyRunning 时首轮即过，开销一次探测。
    ///
    /// 入口本身也可能还没就绪：轻量部署（无 url）刚重建容器时 file-server-proxy 的 60000
    /// 晚于容器 Running 几秒才开始监听（带 url 的部署经部署段等待天然就绪）。连接被拒
    /// （未派发）或传输失败（host 形态 docker-proxy 先接受连接、容器进程尚未监听时的
    /// 重置/非 JSON 响应）都在预算内重试——WaitReady 只读，重试无副作用；只有明确拒绝
    /// （`DefinitivelyRejected`，输入/镜像问题）不重试。不把"入口尚未就绪"误报成失败。
    pub(crate) async fn wait_ready(&self) -> AppResult<()> {
        use shared_types::PgCommandRunner as _;
        let entry_deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let wait = loop {
            match self
                .run_pg(&shared_types::PgCommand::WaitReady { timeout_secs: 60 })
                .await
            {
                Ok(wait) => break wait,
                Err(error)
                    if error.evidence != shared_types::PgCommandEvidence::DefinitivelyRejected
                        && tokio::time::Instant::now() < entry_deadline =>
                {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Err(error) => {
                    return Err(AppOperationError::Diagnostic(
                        shared_types::WakeFailure::new(
                            error.code,
                            "database_readiness",
                            error.detail,
                        ),
                    ));
                }
            }
        };
        if wait.exit_code != 0 {
            return Err(AppOperationError::Diagnostic(
                shared_types::WakeFailure::new(
                    shared_types::ERR_DATABASE_NOT_READY,
                    "database_readiness",
                    format!(
                        "app {} PostgreSQL is not ready: {}",
                        self.app_id,
                        wait.stderr.trim()
                    ),
                ),
            ));
        }
        Ok(())
    }
}

/// 测试注入：把通道基址指向 pg-command 替身（nextest 每个用例独立进程，进程级覆盖安全）。
#[cfg(test)]
static TEST_BASE_OVERRIDE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn test_base_override() -> Option<String> {
    TEST_BASE_OVERRIDE.lock().unwrap().clone()
}

#[cfg(not(test))]
fn test_base_override() -> Option<String> {
    None
}

/// 测试用：覆盖 pg-command 通道基址（`None` 恢复为真实寻址）。
#[cfg(test)]
pub(crate) fn set_pg_command_base_override(base: Option<String>) {
    *TEST_BASE_OVERRIDE.lock().unwrap() = base;
}

#[async_trait]
impl shared_types::PgCommandRunner for ContainerHttpPgRunner {
    async fn run(
        &self,
        _command: &str,
        _mode: shared_types::PgCommandMode,
    ) -> Result<shared_types::CommandOutcome, shared_types::PgCommandError> {
        // 部署链的 PG 操作不再经 exec 跑 shell：字符串命令在派发前拒绝（Fail Fast）
        Err(shared_types::PgCommandError::new(
            shared_types::ERR_RUNTIME_CONFIGURATION,
            "Shell commands cannot be dispatched over the container HTTP channel; use a typed PgCommand",
            shared_types::PgCommandEvidence::NotDispatched,
        ))
    }

    async fn run_pg(
        &self,
        command: &shared_types::PgCommand,
    ) -> Result<shared_types::CommandOutcome, shared_types::PgCommandError> {
        self.http().dispatch(command).await
    }
}

impl AppService {
    /// PG 凭据对齐（Userapp 运行容器内，prod 环境）：验证传入密码与账号当前密码
    /// 是否一致（TCP scram），不一致则本地 trust ALTER USER 重置并复验。
    /// 流程单头 [`shared_types::align_pg_credentials`]；密码不落日志。
    pub async fn align_db_credentials(
        &self,
        app_id: &str,
        req: shared_types::AlignCredentialsRequest,
    ) -> AppResult<shared_types::AlignCredentialsOutcome> {
        validate_app_id(app_id)?;
        // 路径参数与 body.app_id 双头：不一致即拒（防路由键与语义键分裂）
        if req.app_id != app_id {
            return Err(AppOperationError::Validation(format!(
                "path app_id {app_id} != body app_id {}",
                req.app_id
            )));
        }
        let runner = ContainerHttpPgRunner::resolve(self, app_id, Duration::from_secs(90)).await?;
        let outcome = shared_types::align_pg_credentials(&runner, &req.username, &req.password)
            .await
            .map_err(|error| AppOperationError::credential_failure(error, &req.password))?;
        info!(
            "[APP] PG credentials aligned (prod): app_id={}, username={}, reset_performed={}",
            app_id, req.username, outcome.reset_performed
        );
        Ok(outcome)
    }

    /// database 目录 SQL 自动执行（部署就绪后调用；失败仅收集不阻断）。
    ///
    /// 目录列举经容器内 `find`、过滤时读文件经 `cat`（都是文件系统操作，RBD 卷 rcoder
    /// 不可挂载；SQL 执行本就在容器内，同侧天然一致）：
    /// 1. code 根 `database/`（建库/扩展类，先执行）
    /// 2. 各一级子项目 `{dir}/database/`（目录名排序）
    ///
    /// 目录内按文件名升序。逐文件经类型化 `pg-command` 执行，单文件失败收集进 report
    /// 继续下一文件。执行方式由 [`DatabaseSqlPolicy`] 决定：
    /// - 未启用过滤：`RunSqlFile`（容器内路径 `{app_code_root(app_id)}/{rel}`，原文）；
    /// - 过滤开启且回退条件成立（对齐未收敛 + 允许回退）：原文执行，报告标 `fallback`；
    /// - 过滤开启：读原文 → 按对齐范围过滤结构语句 → `ApplySqlScript` 执行保留部分；
    ///   含无法解析的语句时整文件按原文执行并报告（不猜）。
    ///
    /// find 输出逐段过 `is_shell_safe_path_component` 白名单（与 `RunSqlFile` 契约的
    /// 路径校验同一规则）。
    pub async fn execute_database_sql(
        &self,
        app_id: &str,
        policy: DatabaseSqlPolicy,
    ) -> AppResult<DatabaseSqlReport> {
        validate_app_id(app_id)?;
        // PG 就绪前置：部署链的同步等待点已前移到部署段完成（编排刚启动），
        // 此时容器内 PG 可能仍在启动窗口——显式等待（与容器内编排并行，多数
        // 首轮即过）。通道解析失败/未就绪按"失败不阻断"契约收集进 report 提前返回
        // （PG 不可连时 psql 必然全失败，继续只会产出噪音）。
        let runner =
            match ContainerHttpPgRunner::resolve_running(self, app_id, Duration::from_secs(120))
                .await
            {
                Ok(runner) => runner,
                Err(error) => {
                    let reason = error.to_string();
                    tracing::warn!(
                        "[APP] database sql skipped, postgres channel unavailable: {reason}"
                    );
                    return Ok(DatabaseSqlReport {
                        executed: Vec::new(),
                        failed: vec![format!("postgres not ready: {reason}")],
                        filtered: Vec::new(),
                    });
                }
            };
        // 容器内代码根（workspace 压平挂载 /home/user/{app_id} 之下）
        let code_root = shared_types::paths::app_code_root(app_id);
        // 根 database 先、子项目后（-mindepth 3 排除根目录自身）
        let find_cmd = format!(
            "find {code_root}/database -maxdepth 1 -type f -name '*.sql' 2>/dev/null | sort; \
             find {code_root} -mindepth 3 -maxdepth 3 -type f -path '*/database/*.sql' 2>/dev/null | sort"
        );
        let output = self
            .runtime
            .exec(app_id, vec!["sh".to_string(), "-c".to_string(), find_cmd])
            .await
            .map_err(|e| map_runtime_error("[APP] database sql scan exec failed", e))?;

        let code_prefix = format!("{code_root}/");
        let mut files: Vec<String> = Vec::new();
        let mut scan_errors: Vec<String> = Vec::new();
        if output.exit_code != 0 {
            // "失败不阻断"契约：扫描失败收集进 report（executed 空）继续返回
            scan_errors.push(format!(
                "database scan failed: exit {}: {}",
                output.exit_code,
                output.stderr.trim()
            ));
        } else {
            for line in output.stdout.lines() {
                let rel = line.trim().strip_prefix(&code_prefix).unwrap_or("");
                if rel.is_empty() {
                    continue;
                }
                // 逐段白名单（与旧本地扫描一致：非 [A-Za-z0-9._-] 段拒绝并日志可见）
                if rel.split('/').all(is_shell_safe_path_component) {
                    files.push(rel.to_string());
                } else {
                    tracing::warn!(
                        "[APP] skip database sql with unsafe path segments (not [A-Za-z0-9._-]): {rel}"
                    );
                }
            }
        }

        let filter_enabled = policy.filter_schema_ddl;
        if filter_enabled && !policy.sync_converged && !policy.fallback_on_sync_failure {
            // 一律过滤（缺省）：对齐没收敛时 prod 不会从包内 SQL 得到结构——日志显式标注
            tracing::warn!(
                app_id,
                "database sql runs with structural DDL filtered while schema sync did not converge; \
                 set schema_sync.strict=true or database_sql_fallback=true to avoid missing schema"
            );
        }
        let mut report = DatabaseSqlReport {
            executed: Vec::new(),
            failed: scan_errors,
            filtered: Vec::new(),
        };
        use shared_types::PgCommandRunner as _;
        for rel in files {
            // rel 已过 is_shell_safe_path_component 白名单（收集时过滤），
            // 与 RunSqlFile 契约的路径校验同一规则（容器侧再校验一次）
            let (command, record): (shared_types::PgCommand, Option<DatabaseSqlFilter>) = match self
                .decide_database_sql(app_id, &rel, policy, filter_enabled)
                .await
            {
                Ok(decision) => decision,
                Err(error) => {
                    report
                        .failed
                        .push(format!("{rel}: dispatch failed: {error}"));
                    continue;
                }
            };
            if let Some(record) = record {
                report.filtered.push(record);
            }
            let r = runner.run_pg(&command).await;
            match r {
                Ok(r) if r.exit_code == 0 => report.executed.push(rel),
                Ok(r) => {
                    report
                        .failed
                        .push(format!("{rel}: exit {}: {}", r.exit_code, r.stderr.trim()))
                }
                Err(e) => report.failed.push(format!("{rel}: dispatch failed: {e}")),
            }
        }
        Ok(report)
    }

    /// 单个文件的执行方式：原文（`RunSqlFile`）还是过滤后（`ApplySqlScript`）。
    /// 过滤开启时经容器内 `cat` 读原文再按对齐范围分类；错误传播给调用方记入报告。
    async fn decide_database_sql(
        &self,
        app_id: &str,
        rel: &str,
        policy: DatabaseSqlPolicy,
        filter_enabled: bool,
    ) -> AppResult<(shared_types::PgCommand, Option<DatabaseSqlFilter>)> {
        let original = |reason: Option<String>,
                        dropped: Vec<shared_types::DroppedStatement>,
                        unknown: Vec<shared_types::UnknownStatement>,
                        statement_count: usize| {
            (
                shared_types::PgCommand::RunSqlFile {
                    app_id: app_id.to_owned(),
                    path: rel.to_owned(),
                },
                filter_enabled.then(|| DatabaseSqlFilter {
                    file: rel.to_owned(),
                    mode: DatabaseSqlMode::Original,
                    reason,
                    dropped,
                    unknown,
                    statement_count,
                }),
            )
        };
        if !filter_enabled {
            return Ok(original(None, Vec::new(), Vec::new(), 0));
        }
        if policy.fallback_on_sync_failure && !policy.sync_converged {
            return Ok(original(
                Some("schema sync did not converge; fallback to the original file".to_owned()),
                Vec::new(),
                Vec::new(),
                0,
            ));
        }
        let full_path = format!("{}/{}", shared_types::paths::app_code_root(app_id), rel);
        let read = self
            .runtime
            .exec(app_id, vec!["cat".to_string(), "--".to_string(), full_path])
            .await
            .map_err(|e| map_runtime_error("[APP] database sql read exec failed", e))?;
        if read.exit_code != 0 {
            return Err(AppOperationError::Backend(format!(
                "read {rel} failed: exit {}: {}",
                read.exit_code,
                read.stderr.trim()
            )));
        }
        let plan = pg_schema_diff::plan_sql_filter(&read.stdout);
        if !plan.is_executable() {
            let reason = format!(
                "unparsable statement at line {}: {}",
                plan.unknown[0].line, plan.unknown[0].reason
            );
            return Ok(original(
                Some(reason),
                plan.dropped,
                plan.unknown,
                plan.statement_count,
            ));
        }
        let record = DatabaseSqlFilter {
            file: rel.to_owned(),
            mode: DatabaseSqlMode::Filtered,
            reason: None,
            dropped: plan.dropped,
            unknown: plan.unknown,
            statement_count: plan.statement_count,
        };
        Ok((
            shared_types::PgCommand::ApplySqlScript { sql: plan.kept_sql },
            Some(record),
        ))
    }
}

/// 路径段白名单：`[A-Za-z0-9._-]`（防 zip 内恶意文件名破坏 `sh -c` 命令行——
/// 引号/空格/`$`/反斜杠等直接拒绝并日志可见，不做转义容错）。
fn is_shell_safe_path_component(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 源码守卫：部署链（凭据对齐 / 包内 SQL / 库表对齐）不再出现 PG 相关的 exec shell 字符串。
    /// 仍走 exec 的只有身份绑定的恢复/回执流程（database_preparation / runtime_configuration /
    /// recovery/hot / wake）与目录枚举 `find`。
    #[test]
    fn deploy_chain_pg_operations_never_render_shell_commands() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        for relative in ["src/runtime/db.rs", "src/lifecycle/deploy_schema_sync.rs"] {
            let source = std::fs::read_to_string(manifest.join(relative)).unwrap();
            // 只守卫生产代码（测试模块里的字面量是守卫自己的样本）
            let source = match source.find("#[cfg(test)]") {
                Some(index) => &source[..index],
                None => &source,
            };
            for (name, needle) in [
                ("wait-ready shell command", "pg_wait_ready_cmd("),
                ("curl download script", "curl -fsSL"),
                ("psql shell invocation", "\"psql -U"),
                ("exec shell dispatch", "\"sh\".to_string()"),
            ] {
                assert!(
                    !source.contains(needle),
                    "{relative}: deploy-chain PG operation still renders a shell command ({name})"
                );
            }
        }
    }

    #[test]
    fn shell_safe_path_component_whitelist() {
        assert!(is_shell_safe_path_component("001_init.sql"));
        assert!(is_shell_safe_path_component("backend-go"));
        assert!(is_shell_safe_path_component("V1__up.down.sql"));
        // 引号/空格/$/反斜杠/中文 → 拒绝（恶意文件名防注入）
        assert!(!is_shell_safe_path_component("it's.sql"));
        assert!(!is_shell_safe_path_component("a b.sql"));
        assert!(!is_shell_safe_path_component("$(id).sql"));
        assert!(!is_shell_safe_path_component("back\\slash.sql"));
        assert!(!is_shell_safe_path_component("建表.sql"));
        assert!(!is_shell_safe_path_component(""));
        assert!(!is_shell_safe_path_component("."));
        assert!(!is_shell_safe_path_component(".."));
    }
}
