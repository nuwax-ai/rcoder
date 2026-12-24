//! 部署链库表结构对齐：dev 快照 URL → 容器内下载 → 导出 prod → 执行 → 核对。
//! PG 操作全部经类型化 `pg-command`（容器间 HTTP），用替身按命令类型脚本化响应。
//! 缺省 `strict=false`：失败只进 `StartAppResult.schema_sync`，部署照常成功。
use super::*;
use crate::error::AppOperationError;
use crate::test_support::{PgCommandFixture, pg_envelope_error, pg_ok};
use shared_types::{
    ERR_PG_SCHEMA_DOWNLOAD_FAILED, SchemaSyncOptions, SchemaSyncSkipped, SchemaSyncStage,
};
use std::sync::{Arc, atomic::Ordering};

const APPLIED: &str = "RCODER_APPLY_TX_RC=0\nRCODER_APPLY_CC_OK=0\nRCODER_APPLY_CC_RC=0\n";
const READY: fn() -> serde_json::Value = || pg_ok(0, "", "");
const CURRENT_DB: fn() -> serde_json::Value = || pg_ok(0, "appdb\n", "");

fn sync_request(url: &str, options: Option<SchemaSyncOptions>) -> StartAppRequest {
    StartAppRequest {
        dev_schema_sql_url: Some(url.to_owned()),
        schema_sync: options,
        ..Default::default()
    }
}

#[tokio::test]
async fn deploy_schema_sync_downloads_exports_applies_and_verifies() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "schemasync").await;
    let fixture = PgCommandFixture::start().await;
    let current = "CREATE TABLE public.t (a int);";
    let target = "CREATE TABLE public.t (a int, b text);";
    for response in [
        READY(),               // 通道解析：等就绪
        pg_ok(0, target, ""),  // 容器内下载 dev 快照
        READY(),               // 部署段完成后的再次等待
        pg_ok(0, current, ""), // 导出 prod
        CURRENT_DB(),          // current_database()
        pg_ok(0, APPLIED, ""), // 执行
        pg_ok(0, target, ""),  // 核对导出
        CURRENT_DB(),
    ] {
        fixture.push(response);
    }
    let result = service
        .start_app_enhanced(
            "schemasync",
            sync_request("https://files.example/dev-schema.sql", None),
        )
        .await
        .expect("deploy must succeed");
    let report = result.schema_sync.expect("schema sync report");
    assert_eq!(report.skipped, None);
    assert_eq!(report.changes_total, 1);
    assert!(report.applied, "{report:?}");
    assert_eq!(report.converged, Some(true));
    assert_eq!(report.executed.len(), 1);
    assert!(!report.failed());
    assert_eq!(report.target_bytes, target.len());

    assert_eq!(
        fixture.ops(),
        [
            "wait_ready",
            "download_snapshot",
            "wait_ready",
            "dump_schema",
            "current_database",
            "apply_schema",
            "dump_schema",
            "current_database"
        ],
        "resolve + download + ready + export(+db) + apply + verify(+db)"
    );
    let bodies = fixture.bodies();
    assert_eq!(
        bodies[1]["command"]["url"],
        "https://files.example/dev-schema.sql"
    );
    assert!(bodies[1]["command"]["max_bytes"].as_u64().unwrap() > 0);
    assert!(bodies[1]["command"]["timeout_secs"].as_u64().unwrap() > 0);
    assert!(bodies[1]["timeout_secs"].as_u64().unwrap() > 0);
    assert_eq!(bodies[1]["app_id"], "schemasync");
    let apply_sql = bodies[5]["command"]["transactional_sql"].as_str().unwrap();
    assert!(apply_sql.contains("ADD COLUMN \"b\" text"), "{apply_sql}");
    // PG 操作不再经 exec：没有任何 shell 命令被下发
    assert!(
        runtime.exec_commands.lock().unwrap().is_empty(),
        "{:?}",
        runtime.exec_commands.lock().unwrap()
    );

    let operation = service
        .metadata
        .store
        .get_operation("schemasync", result.operation_id.as_deref().unwrap())
        .await
        .unwrap()
        .unwrap();
    // checkpoint 保存的是最新一份证据：部署完成时的完整结果里带 schema_sync 报告
    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::Succeeded
    );
    let stored = operation
        .checkpoint
        .get("schema_sync")
        .expect("result checkpoint");
    assert_eq!(stored["converged"], true);
    assert_eq!(stored["applied"], true);
    assert_eq!(stored["changes_total"], 1);
    assert!(
        stored["plan_hash"].as_str().is_some_and(|h| h.len() == 64),
        "{stored}"
    );
}

#[tokio::test]
async fn deploy_schema_sync_download_failure_is_reported_not_fatal_by_default() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (service, _runtime) = created_app_service(directory.path(), "schemafail").await;
    let fixture = PgCommandFixture::start().await;
    fixture.push(READY());
    // 容器侧下载器连接失败：退出码 7 经 data.exit_code 表达，不是 HTTP 错误
    fixture.push(pg_ok(
        7,
        "",
        "snapshot request failed: error sending request",
    ));
    // 通道错误：只进报告，部署照常成功
    let first = service
        .start_app_enhanced(
            "schemafail",
            sync_request("https://files.example/x.sql", None),
        )
        .await
        .expect("deploy must not fail without strict");
    let report = first.schema_sync.expect("report");
    assert!(report.failed());
    assert_eq!(report.stage, Some(SchemaSyncStage::Download));
    assert_eq!(
        report.error_code.as_deref(),
        Some(ERR_PG_SCHEMA_DOWNLOAD_FAILED)
    );
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|e| e.contains("exited with 7") && e.contains("error sending request")),
        "{report:?}"
    );
    assert!(!report.applied);
    let operation = service
        .metadata
        .store
        .get_operation("schemafail", first.operation_id.as_deref().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::Succeeded,
        "non-strict failure must not fail the operation"
    );

    // strict=true：同样的下载失败让部署失败，错误码按阶段映射
    let (strict_service, _strict_runtime) =
        created_app_service(directory.path(), "schemastrict").await;
    fixture.push(READY());
    fixture.push(pg_ok(
        7,
        "",
        "snapshot request failed: error sending request",
    ));
    let error = strict_service
        .start_app_enhanced(
            "schemastrict",
            sync_request(
                "https://files.example/x.sql",
                Some(SchemaSyncOptions {
                    strict: true,
                    ..Default::default()
                }),
            ),
        )
        .await
        .expect_err("strict must fail the deploy");
    let message = error.to_string();
    assert!(message.contains("exited with 7"), "{message}");
    match &error {
        AppOperationError::Operation { source, .. } => match source.as_ref() {
            AppOperationError::Diagnostic(failure) => {
                assert_eq!(failure.cause_code.as_ref(), ERR_PG_SCHEMA_DOWNLOAD_FAILED);
                assert_eq!(failure.stage.as_ref(), "schema_sync");
            }
            other => panic!("expected diagnostic, got {other:?}"),
        },
        other => panic!("expected correlated operation error, got {other:?}"),
    }
    // 确定性失败不留围栏：终态失败、释放操作位，同一应用的下一次部署照常受理
    let operation_id = error
        .operation_id()
        .expect("admitted operation identity")
        .to_owned();
    let settled = strict_service
        .metadata
        .store
        .get_operation("schemastrict", &operation_id)
        .await
        .expect("operation query")
        .expect("operation record");
    assert_eq!(
        settled.state,
        shared_types::UserAppOperationState::Failed,
        "a definitive schema sync failure must not leave a recovery fence"
    );
    let identity = strict_service
        .metadata
        .store
        .get_application("schemastrict")
        .await
        .expect("identity query")
        .expect("identity");
    assert!(identity.active_operations.prod.is_none());
    for response in [
        READY(),
        pg_ok(0, "CREATE TABLE public.t (a int, b text);", ""),
        READY(),
        pg_ok(0, "CREATE TABLE public.t (a int, b text);", ""),
        CURRENT_DB(),
    ] {
        fixture.push(response);
    }
    let next = strict_service
        .start_app_enhanced(
            "schemastrict",
            sync_request(
                "https://files.example/x.sql",
                Some(SchemaSyncOptions {
                    strict: true,
                    ..Default::default()
                }),
            ),
        )
        .await
        .expect("a terminal failure must not block the next deployment");
    assert_eq!(next.schema_sync.expect("report").converged, Some(true));
}

/// 老镜像的 prod 容器没有 pg-command：入口返回 404（或被归一成无 data 的校验信封），
/// rcoder 识别为"运行时不支持"并给出明确的原因，不静默回退到 exec。
/// 库表对齐的契约不变：非 strict 时只进报告、不阻断部署。
#[tokio::test]
async fn deploy_schema_sync_reports_containers_without_pg_command_support() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "schemaold").await;
    let fixture = PgCommandFixture::start().await;
    fixture.push(pg_envelope_error("ERR_VALIDATION", "Path not found"));
    let result = service
        .start_app_enhanced(
            "schemaold",
            sync_request("https://files.example/x.sql", None),
        )
        .await
        .expect("non-strict failure must not fail the deploy");
    let report = result.schema_sync.expect("report");
    assert!(report.failed());
    assert_eq!(
        report.error_code.as_deref(),
        Some(shared_types::ERR_PROTOCOL_UNSUPPORTED),
        "an old image is reported as unsupported, not as not-ready: {report:?}"
    );
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|e| e.contains("does not support typed PostgreSQL commands")),
        "{report:?}"
    );
    assert!(
        runtime.exec_commands.lock().unwrap().is_empty(),
        "no exec fallback"
    );
    assert_eq!(fixture.ops(), ["wait_ready"]);
}

#[tokio::test]
async fn deploy_schema_sync_refuses_destructive_plan_when_disallowed() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (service, _runtime) = created_app_service(directory.path(), "schemarefuse").await;
    let fixture = PgCommandFixture::start().await;
    for response in [
        READY(),
        pg_ok(0, "CREATE TABLE public.t (a int);", ""), // 下载 dev 快照（没有 old 表）
        READY(),
        pg_ok(
            0,
            "CREATE TABLE public.t (a int); CREATE TABLE public.old (a int);",
            "",
        ), // 导出 prod（多一张 old 表 → 计划含 DROP）
        CURRENT_DB(),
    ] {
        fixture.push(response);
    }
    let result = service
        .start_app_enhanced(
            "schemarefuse",
            sync_request(
                "https://files.example/dev.sql",
                Some(SchemaSyncOptions {
                    allow_destructive: false,
                    ..Default::default()
                }),
            ),
        )
        .await
        .expect("deploy");
    let report = result.schema_sync.expect("report");
    assert_eq!(report.skipped, Some(SchemaSyncSkipped::DestructiveRefused));
    assert_eq!(report.destructive, 1);
    assert!(!report.applied);
    assert!(!report.failed());
    assert!(
        !fixture.ops().iter().any(|op| op == "apply_schema"),
        "no write command may be issued: {:?}",
        fixture.ops()
    );
}

#[tokio::test]
async fn deploy_without_schema_url_does_not_touch_the_pg_channel() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "nosync").await;
    let fixture = PgCommandFixture::start().await;
    let result = service
        .start_app_enhanced("nosync", StartAppRequest::default())
        .await
        .expect("deploy");
    assert!(result.schema_sync.is_none());
    assert!(runtime.exec_commands.lock().unwrap().is_empty());
    assert!(fixture.ops().is_empty());
    assert_eq!(runtime.create_calls.load(Ordering::SeqCst), 1);
}

/// hot 模式（deploy_mode=hot）：容器不换（create 不再发生）、原地换应用完成后执行结构对齐。
/// app-cli 用 axum 替身（固定管理端口 3010，与 `prepare_hot_deployment` 的探测地址一致）。
#[tokio::test]
async fn deploy_schema_sync_runs_in_hot_mode_without_replacing_the_container() {
    use axum::{
        Json, Router,
        routing::{get, post},
    };
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    // 不走 created_app_service：让普通 start 经 empty_runtime_request 建容器，
    // 才会注入 APP_CLI_DEPLOY_TOKEN / APP_DEPLOY_GENERATION_ID（热部署前置）。
    let runtime = Arc::new(MockRuntime::default());
    let mut service = test_service(directory.path(), runtime.clone()).await;
    // 热部署的恢复目标捕获要求运行时租约已绑定（mock 只在 K8s 形态登记租约）
    service.config.access_mode = AppAccessMode::Kubernetes;
    service
        .start_app_enhanced("hotsync", StartAppRequest::default())
        .await
        .expect("plain start creates the server-form container");
    // 真实运行时会上报 Pod IP 与容器 env（部署令牌 + 代次）；mock 的通用 create 路径
    // 不登记这两项，这里补上（热部署的前置：可路由地址 + server 形态令牌）。
    runtime
        .deployments
        .get_mut("hotsync")
        .expect("mock deployment")
        .pod_ip = Some("127.0.0.1".into());
    // 宿主机形态下热部署受理经 published 注册表找 app-cli 管理口：按实例 IP 登记。
    crate::test_support::register_prod_entry_direct("hotsync", "127.0.0.1");
    runtime.specs.insert(
        "hotsync".into(),
        container_runtime_api::ContainerSpecSnapshot {
            env: Some(std::collections::HashMap::from([
                ("APP_CLI_DEPLOY_TOKEN".into(), "hot-token".into()),
                (
                    shared_types::APP_DEPLOY_GENERATION_ID.into(),
                    "generation".into(),
                ),
            ])),
            ..Default::default()
        },
    );
    let create_calls = runtime.create_calls.load(Ordering::SeqCst);
    let restart_calls = runtime.restart_calls.load(Ordering::SeqCst);

    let accepted = Arc::new(std::sync::Mutex::new((String::new(), String::new())));
    let accepted_for_status = accepted.clone();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", shared_types::APP_CLI_ADMIN_PORT))
        .await
        .expect("bind app-cli admin port (3010 must be free on the test host)");
    let router = Router::new()
        .route(
            "/v1/deploy",
            post(move |Json(body): Json<serde_json::Value>| {
                let accepted = accepted.clone();
                async move {
                    *accepted.lock().unwrap() = (
                        body["operation_id"].as_str().unwrap_or_default().to_owned(),
                        body["deployment_generation_id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                    );
                    assert_eq!(body["release_id"], "hot-1");
                    axum::http::StatusCode::ACCEPTED
                }
            }),
        )
        .route(
            "/ready",
            get(|| async { Json(serde_json::json!({"status":"ready","phase":"running"})) }),
        )
        .route(
            "/v1/deploy/status",
            get(move || {
                let accepted = accepted_for_status.clone();
                async move {
                    let (operation_id, generation) = accepted.lock().unwrap().clone();
                    Json(serde_json::json!({"data":{
                        "protocol_version":4,"phase":"running","operation":{
                            "operation_id":operation_id,"request_release_id":"hot-1",
                            "deployment_generation_id":generation,"artifact_release_id":"artifact",
                            "deploy_stage":"succeeded","persisted":true,"phase":"running","error":null
                        }
                    }}))
                }
            }),
        );
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.expect("serve");
    });

    let fixture = PgCommandFixture::start().await;
    let current = "CREATE TABLE public.t (a int);";
    let target = "CREATE TABLE public.t (a int, b text);";
    for response in [
        READY(),
        pg_ok(0, target, ""),
        READY(),
        pg_ok(0, current, ""),
        CURRENT_DB(),
        pg_ok(0, APPLIED, ""),
        pg_ok(0, target, ""),
        CURRENT_DB(),
    ] {
        fixture.push(response);
    }
    let result = service
        .start_app_enhanced(
            "hotsync",
            StartAppRequest {
                url: Some("http://artifact.invalid/app.zip".into()),
                release_id: Some("hot-1".into()),
                deploy_mode: Some(DeployMode::Hot),
                dev_schema_sql_url: Some("https://files.example/dev.sql".into()),
                ..Default::default()
            },
        )
        .await
        .expect("hot deploy with schema sync");
    server.abort();

    let report = result.schema_sync.expect("schema sync report");
    assert!(report.applied, "{report:?}");
    assert_eq!(report.converged, Some(true));
    assert_eq!(report.changes_total, 1);
    assert_eq!(
        runtime.create_calls.load(Ordering::SeqCst),
        create_calls,
        "hot mode must not replace the container"
    );
    assert_eq!(runtime.restart_calls.load(Ordering::SeqCst), restart_calls);
    assert_eq!(
        fixture.ops(),
        [
            "wait_ready",
            "download_snapshot",
            "wait_ready",
            "dump_schema",
            "current_database",
            "apply_schema",
            "dump_schema",
            "current_database"
        ]
    );
    let bodies = fixture.bodies();
    assert_eq!(bodies[1]["command"]["url"], "https://files.example/dev.sql");
    let apply_sql = bodies[5]["command"]["transactional_sql"].as_str().unwrap();
    assert!(apply_sql.contains("ADD COLUMN \"b\" text"), "{apply_sql}");
    let operation = service
        .metadata
        .store
        .get_operation("hotsync", result.operation_id.as_deref().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::Succeeded
    );
    assert_eq!(operation.checkpoint["schema_sync"]["applied"], true);
    assert!(
        runtime.exec_commands.lock().unwrap().is_empty(),
        "PG operations never go through exec: {:?}",
        runtime.exec_commands.lock().unwrap()
    );
}

/// 包内 database SQL：目录枚举仍经容器 exec `find`（文件系统操作），每个文件经类型化
/// `run_sql_file` 执行；单文件失败收集进报告继续下一个；通道不可用时按"失败不阻断"返回。
#[tokio::test]
async fn execute_database_sql_runs_package_files_through_typed_commands() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "pkgsql").await;
    let fixture = PgCommandFixture::start().await;
    runtime
        .exec_replies
        .lock()
        .unwrap()
        .push_back(Ok(container_runtime_api::ExecResult {
            exit_code: 0,
            stdout: format!(
                "{}/database/001_init.sql\n{}/backend-go/database/002_seed.sql\n",
                shared_types::paths::app_code_root("pkgsql"),
                shared_types::paths::app_code_root("pkgsql")
            ),
            stderr: String::new(),
        }));
    for response in [
        READY(),
        pg_ok(0, "CREATE TABLE\n", ""),
        pg_ok(3, "", "ERROR: relation \"t\" already exists\n"),
    ] {
        fixture.push(response);
    }
    let report = service
        .execute_database_sql("pkgsql", DatabaseSqlPolicy::original())
        .await
        .expect("failure is collected, not fatal");
    assert_eq!(report.executed, vec!["database/001_init.sql"]);
    assert_eq!(report.failed.len(), 1);
    assert!(
        report.failed[0].starts_with("backend-go/database/002_seed.sql: exit 3:"),
        "{:?}",
        report.failed
    );
    assert_eq!(
        fixture.ops(),
        ["wait_ready", "run_sql_file", "run_sql_file"]
    );
    let bodies = fixture.bodies();
    assert_eq!(bodies[1]["command"]["app_id"], "pkgsql");
    assert_eq!(bodies[1]["command"]["path"], "database/001_init.sql");
    assert_eq!(
        bodies[2]["command"]["path"],
        "backend-go/database/002_seed.sql"
    );
    // 目录枚举只有一条 find（文件系统操作），没有任何 psql/curl shell 命令
    let commands = runtime.exec_commands.lock().unwrap().clone();
    assert_eq!(commands.len(), 1, "{commands:?}");
    assert!(commands[0][2].starts_with("find "), "{commands:?}");

    // 通道不可用（未就绪）：报告带原因，不阻断
    let (other_service, other_runtime) = created_app_service(directory.path(), "pkgsqlold").await;
    fixture.push(pg_ok(1, "", "postgres or business db appdb not ready"));
    let report = other_service
        .execute_database_sql("pkgsqlold", DatabaseSqlPolicy::original())
        .await
        .expect("not fatal");
    assert!(report.executed.is_empty());
    assert!(
        report.failed[0].starts_with("postgres not ready:"),
        "{:?}",
        report.failed
    );
    assert!(other_runtime.exec_commands.lock().unwrap().is_empty());
}

/// 过滤开启（缺省）：读原文 → 过滤对齐范围的结构语句 → 只执行保留部分；报告逐条列出被过滤语句。
#[tokio::test]
async fn execute_database_sql_filters_structural_ddl_by_default() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "pkgfilter").await;
    let fixture = PgCommandFixture::start().await;
    runtime
        .exec_replies
        .lock()
        .unwrap()
        .push_back(Ok(container_runtime_api::ExecResult {
            exit_code: 0,
            stdout: format!(
                "{}/database/001_init.sql\n",
                shared_types::paths::app_code_root("pkgfilter")
            ),
            stderr: String::new(),
        }));
    runtime.exec_replies.lock().unwrap().push_back(Ok(container_runtime_api::ExecResult {
        exit_code: 0,
        stdout: "CREATE TABLE public.orders (id int);\nINSERT INTO public.orders VALUES (1);\nCREATE INDEX orders_id_idx ON public.orders (id);\n".to_owned(),
        stderr: String::new(),
    }));
    for response in [READY(), pg_ok(0, "INSERT 0 1\n", "")] {
        fixture.push(response);
    }
    let report = service
        .execute_database_sql(
            "pkgfilter",
            DatabaseSqlPolicy {
                filter_schema_ddl: true,
                fallback_on_sync_failure: false,
                sync_converged: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(report.executed, vec!["database/001_init.sql"]);
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!(fixture.ops(), ["wait_ready", "apply_sql_script"]);
    let bodies = fixture.bodies();
    assert_eq!(
        bodies[1]["command"]["sql"],
        "INSERT INTO public.orders VALUES (1);\n"
    );
    let record = &report.filtered[0];
    assert_eq!(record.file, "database/001_init.sql");
    assert_eq!(record.mode, DatabaseSqlMode::Filtered);
    assert!(record.reason.is_none());
    let kinds: Vec<&str> = record.dropped.iter().map(|d| d.kind.as_str()).collect();
    assert_eq!(kinds, ["CreateStmt", "IndexStmt"]);
    assert_eq!(record.dropped[0].line, 1);
    assert_eq!(record.dropped[1].line, 3);
    assert_eq!(record.statement_count, 3);
    // 文件系统操作（find + cat）经 exec；SQL 执行不经 exec
    let commands = runtime.exec_commands.lock().unwrap().clone();
    assert_eq!(commands.len(), 2, "{commands:?}");
    assert!(commands[0][2].starts_with("find ") && commands[1][0] == "cat");
}

/// 回退：对齐未收敛且 `database_sql_fallback=true` → 原文执行并标注原因；
/// 缺省（false）即使未收敛也照常过滤。
#[tokio::test]
async fn execute_database_sql_fallback_only_when_requested() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "pkgfallback").await;
    let fixture = PgCommandFixture::start().await;
    runtime
        .exec_replies
        .lock()
        .unwrap()
        .push_back(Ok(container_runtime_api::ExecResult {
            exit_code: 0,
            stdout: format!(
                "{}/database/001.sql\n",
                shared_types::paths::app_code_root("pkgfallback")
            ),
            stderr: String::new(),
        }));
    for response in [READY(), pg_ok(0, "", ""), READY(), pg_ok(0, "", "")] {
        fixture.push(response);
    }
    let report = service
        .execute_database_sql(
            "pkgfallback",
            DatabaseSqlPolicy {
                filter_schema_ddl: true,
                fallback_on_sync_failure: true,
                sync_converged: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(fixture.ops(), ["wait_ready", "run_sql_file"]);
    assert_eq!(report.filtered[0].mode, DatabaseSqlMode::Original);
    assert!(
        report.filtered[0]
            .reason
            .as_deref()
            .is_some_and(|r| r.starts_with("schema sync did not converge")),
        "{:?}",
        report.filtered
    );
    // 缺省：未收敛也过滤（第二轮：find + cat 读原文）
    for stdout in [
        format!(
            "{}/database/001.sql\n",
            shared_types::paths::app_code_root("pkgfallback")
        ),
        "CREATE TABLE t (a int);\n".to_owned(),
    ] {
        runtime
            .exec_replies
            .lock()
            .unwrap()
            .push_back(Ok(container_runtime_api::ExecResult {
                exit_code: 0,
                stdout,
                stderr: String::new(),
            }));
    }
    let report = service
        .execute_database_sql(
            "pkgfallback",
            DatabaseSqlPolicy {
                filter_schema_ddl: true,
                fallback_on_sync_failure: false,
                sync_converged: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        fixture.ops(),
        [
            "wait_ready",
            "run_sql_file",
            "wait_ready",
            "apply_sql_script"
        ]
    );
    assert_eq!(report.filtered[0].mode, DatabaseSqlMode::Filtered);
    assert_eq!(report.filtered[0].dropped.len(), 1);
    assert_eq!(report.filtered[0].dropped[0].kind, "CreateStmt");
}

/// 含无法解析的语句：整文件按原文执行，报告列出未知与已识别的结构语句。
#[tokio::test]
async fn execute_database_sql_keeps_files_with_unparsable_statements() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "pkgunknown").await;
    let fixture = PgCommandFixture::start().await;
    runtime
        .exec_replies
        .lock()
        .unwrap()
        .push_back(Ok(container_runtime_api::ExecResult {
            exit_code: 0,
            stdout: format!(
                "{}/database/001.sql\n",
                shared_types::paths::app_code_root("pkgunknown")
            ),
            stderr: String::new(),
        }));
    runtime
        .exec_replies
        .lock()
        .unwrap()
        .push_back(Ok(container_runtime_api::ExecResult {
            exit_code: 0,
            stdout: "CREATE TABLE t (a int);\nthis is not sql;\n".to_owned(),
            stderr: String::new(),
        }));
    for response in [READY(), pg_ok(0, "", "")] {
        fixture.push(response);
    }
    let report = service
        .execute_database_sql(
            "pkgunknown",
            DatabaseSqlPolicy {
                filter_schema_ddl: true,
                fallback_on_sync_failure: false,
                sync_converged: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(fixture.ops(), ["wait_ready", "run_sql_file"]);
    assert_eq!(report.filtered[0].mode, DatabaseSqlMode::Original);
    assert!(
        report.filtered[0]
            .reason
            .as_deref()
            .is_some_and(|r| r.starts_with("unparsable statement at line 2")),
        "{:?}",
        report.filtered
    );
    assert_eq!(report.filtered[0].unknown.len(), 1);
    assert_eq!(report.filtered[0].dropped.len(), 1);
}

/// 入口返回 4xx 且响应体非 JSON（网关/旧镜像的文本 404）：仍是"未派发"的明确拒绝——
/// 立即失败进报告（不在 60s 入口重试窗口里空耗），写命令类别也不按"结果未知"报。
#[tokio::test]
async fn deploy_schema_sync_non_json_404_is_a_definitive_rejection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    restart_image_env();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind raw stub");
    let base = format!("http://{}", listener.local_addr().expect("stub address"));
    let stub = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let _ignored = socket.read(&mut buf).await;
            let _ignored = socket
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\ncontent-type: text/plain\r\ncontent-length: 9\r\nconnection: close\r\n\r\nnot found",
                )
                .await;
        }
    });
    crate::runtime::db::set_pg_command_base_override(Some(base));
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "schemanonjson").await;
    let started = std::time::Instant::now();
    let result = service
        .start_app_enhanced(
            "schemanonjson",
            sync_request("https://files.example/x.sql", None),
        )
        .await
        .expect("non-strict failure must not fail the deploy");
    let elapsed = started.elapsed();
    crate::runtime::db::set_pg_command_base_override(None);
    stub.abort();
    let report = result.schema_sync.expect("report");
    assert!(report.failed(), "{report:?}");
    assert_eq!(report.stage, Some(SchemaSyncStage::Export), "{report:?}");
    assert_eq!(
        report.error_code.as_deref(),
        Some(shared_types::ERR_PROTOCOL_UNSUPPORTED),
        "{report:?}"
    );
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|e| e.contains("HTTP 404 Not Found") && e.contains("non-JSON")),
        "{report:?}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(30),
        "definitive rejection must fail fast, took {elapsed:?}"
    );
    assert!(
        runtime.exec_commands.lock().unwrap().is_empty(),
        "no exec fallback"
    );
}

// ---------------------------------------------------------------------------
// 复审修复的反例（specs/prod-release-fix-plan-20261224）：预算耗尽、apply 结果未知、
// 包内 SQL 结果未知、运行时不支持 pg-command。
// ---------------------------------------------------------------------------

fn find_reply(app_id: &str, files: &[&str]) -> container_runtime_api::ExecResult {
    let root = shared_types::paths::app_code_root(app_id);
    let stdout = files
        .iter()
        .map(|file| format!("{root}/{file}\n"))
        .collect::<String>();
    container_runtime_api::ExecResult {
        exit_code: 0,
        stdout,
        stderr: String::new(),
    }
}

fn push_find_reply(runtime: &Arc<MockRuntime>, reply: container_runtime_api::ExecResult) {
    runtime.exec_replies.lock().unwrap().push_back(Ok(reply));
}

const TARGET: &str = "CREATE TABLE public.t (a int, b text);";

const CURRENT: &str = "CREATE TABLE public.t (a int);";

/// 让"原始写入的期限加宽限"很快过去：apply 预算 5 秒，宽限 0。
/// 调用端的等待预算同时也是容器端 worker 的命令预算；留几秒余量给 checkpoint
/// 和测试调度，同一次部署里的只读观察最多等 5 秒。
fn fast_write_settle(service: &mut AppService) {
    // 豁免仅限测试 helper：edition-2024 env 变异是 unsafe；nextest 每个用例独立进程
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var("RCODER_WRITE_SETTLE_GRACE_MS", "0");
    }
    service.config.schema_sync.apply_timeout_secs = 5;
}

fn push_prepare_responses(fixture: &PgCommandFixture) {
    for response in [
        READY(),
        pg_ok(0, TARGET, ""),
        READY(),
        pg_ok(0, CURRENT, ""),
        CURRENT_DB(),
    ] {
        fixture.push(response);
    }
}

async fn operation_of(
    service: &AppService,
    app_id: &str,
    error: &AppOperationError,
) -> shared_types::UserAppOperationRecord {
    let operation_id = error
        .operation_id()
        .expect("a failed admitted operation carries its identity");
    service
        .metadata
        .store
        .get_operation(app_id, operation_id)
        .await
        .expect("operation query")
        .expect("operation record")
}

/// 操作绑定的 deadline 已经用完：apply 不再派发。旧逻辑会带着 1 秒预算把这条写发出去，
/// 然后以"结果未知"收场。
#[tokio::test]
async fn schema_apply_is_not_dispatched_once_the_operation_budget_is_exhausted() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (mut service, _runtime) = created_app_service(directory.path(), "schemaexhausted").await;
    service.config.deploy_budget.absolute_budget_secs = 0;
    let fixture = PgCommandFixture::start().await;
    push_prepare_responses(&fixture);
    // 旧逻辑会继续派发的 apply 和核对：这里一个都不该出现
    fixture.push(pg_ok(0, APPLIED, ""));
    let result = service
        .start_app_enhanced(
            "schemaexhausted",
            sync_request("https://files.example/dev.sql", None),
        )
        .await
        .expect("without strict an exhausted budget is reported, not fatal");
    let report = result.schema_sync.expect("schema sync report");
    assert_eq!(
        report.error_code.as_deref(),
        Some(shared_types::ERR_RUNTIME_TIMEOUT),
        "{report:?}"
    );
    assert!(!report.applied, "{report:?}");
    assert_eq!(
        fixture.ops(),
        [
            "wait_ready",
            "download_snapshot",
            "wait_ready",
            "dump_schema",
            "current_database"
        ],
        "apply_schema must not be dispatched once the budget is exhausted"
    );
}

/// apply 已经发出但没有带回结果：写可能已经生效。这时不能按"失败不阻断"放行部署，
/// `strict=false` 也一样；操作停在需要恢复的状态，后面的步骤不再派发。
#[tokio::test]
async fn schema_apply_with_an_unknown_outcome_fails_the_deploy_even_without_strict() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (mut service, _runtime) = created_app_service(directory.path(), "schemaunknown").await;
    fast_write_settle(&mut service);
    let fixture = PgCommandFixture::start().await;
    push_prepare_responses(&fixture);
    // 容器侧脚本在报告结果之前就退出了：没有任何 RCODER_APPLY_* 标记
    fixture.push(pg_ok(0, "", ""));
    // 旧逻辑会继续派发的核对导出：这里不该出现
    fixture.push(pg_ok(0, TARGET, ""));

    let error = service
        .start_app_enhanced(
            "schemaunknown",
            sync_request("https://files.example/dev.sql", None),
        )
        .await
        .expect_err("an unknown write outcome must not be reported as a successful deployment");
    assert_eq!(
        error.code(),
        shared_types::ERR_OPERATION_OUTCOME_UNKNOWN,
        "{error}"
    );
    assert!(
        error
            .to_string()
            .to_lowercase()
            .contains("export the current schema"),
        "the caller is told how to reconcile: {error}"
    );
    assert_eq!(
        fixture.ops(),
        [
            "wait_ready",
            "download_snapshot",
            "wait_ready",
            "dump_schema",
            "current_database",
            "apply_schema",
            "dump_schema",
            "current_database"
        ],
        "no write may be dispatched after the unknown apply; only the read-only observation runs"
    );
    let apply = fixture
        .bodies()
        .into_iter()
        .find(|body| body["command"]["op"] == "apply_schema")
        .expect("apply request");
    let budget = apply["timeout_secs"].as_u64().expect("command budget");
    assert!(
        (1..=5).contains(&budget),
        "the container receives the bounded command budget, not the channel default: {apply}"
    );
    let operation = operation_of(&service, "schemaunknown", &error).await;
    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::RecoveryRequired,
        "the write fence stays in place"
    );
    assert_eq!(operation.step, "schema_sync_result");
    assert_eq!(operation.checkpoint["apply"]["timeout_secs"], 5);
    assert!(
        operation.checkpoint["apply"]["intent_at_ms"]
            .as_i64()
            .is_some()
    );
    assert_eq!(
        operation.checkpoint["report"]["error_code"],
        shared_types::ERR_OPERATION_OUTCOME_UNKNOWN
    );
}

/// 包内 SQL 的一个文件结果未知：后面的文件不再派发，错误原样返回而不是收进报告。
#[tokio::test]
async fn execute_database_sql_stops_dispatching_after_an_outcome_unknown_file() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "pkgunknownwrite").await;
    let fixture = PgCommandFixture::start().await;
    push_find_reply(
        &runtime,
        find_reply(
            "pkgunknownwrite",
            &["database/001.sql", "database/002.sql", "database/003.sql"],
        ),
    );
    for response in [
        READY(),
        pg_ok(0, "", ""),
        // 成功信封里没有退出状态：命令已发出，结果无从判断
        serde_json::json!({
            "success": true,
            "code": "0000",
            "message": "Operation successful",
            "data": {"stdout": "", "stderr": ""}
        }),
    ] {
        fixture.push(response);
    }
    let error = service
        .execute_database_sql("pkgunknownwrite", DatabaseSqlPolicy::original())
        .await
        .expect_err("an unknown write outcome must not be collected as a report entry");
    assert_eq!(
        error.code(),
        shared_types::ERR_OPERATION_OUTCOME_UNKNOWN,
        "{error}"
    );
    let message = error.to_string();
    assert!(message.contains("database/002.sql"), "{message}");
    assert!(message.contains("database/001.sql"), "{message}");
    assert!(message.contains("database/003.sql"), "{message}");
    assert_eq!(
        fixture.ops(),
        ["wait_ready", "run_sql_file", "run_sql_file"],
        "003.sql must not be dispatched after 002.sql reported no outcome"
    );
}

/// 老镜像的 prod 容器没有 pg-command，包里又有 database SQL：一条都没跑，
/// 不能记成"部署成功、SQL 进报告"。
#[tokio::test]
async fn execute_database_sql_on_a_runtime_without_pg_command_fails_instead_of_skipping_the_files()
{
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "pkgoldruntime").await;
    let fixture = PgCommandFixture::start().await;
    // 老镜像的入口把未知路由归一成"无 data 的校验信封"
    fixture.push(pg_envelope_error("ERR_VALIDATION", "Path not found"));
    push_find_reply(
        &runtime,
        find_reply("pkgoldruntime", &["database/001_init.sql"]),
    );
    let error = service
        .execute_database_sql("pkgoldruntime", DatabaseSqlPolicy::original())
        .await
        .expect_err("requested SQL that could not run at all is not a success");
    assert_eq!(
        error.code(),
        shared_types::ERR_PROTOCOL_UNSUPPORTED,
        "{error}"
    );
    let message = error.to_string();
    assert!(message.contains("database/001_init.sql"), "{message}");
    assert!(
        runtime
            .exec_commands
            .lock()
            .unwrap()
            .iter()
            .all(|command| command[2].starts_with("find ")),
        "only the directory listing may run: no shell fallback for SQL"
    );
}

/// 老镜像上包里没有 database SQL：无事可做，照常是空报告。
#[tokio::test]
async fn execute_database_sql_on_a_runtime_without_pg_command_is_a_no_op_without_package_sql() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "pkgoldempty").await;
    let fixture = PgCommandFixture::start().await;
    fixture.push(pg_envelope_error("ERR_VALIDATION", "Path not found"));
    push_find_reply(&runtime, find_reply("pkgoldempty", &[]));
    let report = service
        .execute_database_sql("pkgoldempty", DatabaseSqlPolicy::original())
        .await
        .expect("nothing to run is not a failure");
    assert!(report.executed.is_empty(), "{report:?}");
    assert!(report.failed.is_empty(), "{report:?}");
    assert!(report.filtered.is_empty(), "{report:?}");
}

/// 对照：PG 只是还没就绪（临时状态）时维持"失败不阻断"的既有契约。
#[tokio::test]
async fn execute_database_sql_keeps_reporting_when_postgres_is_only_not_ready() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "pkgnotready").await;
    let fixture = PgCommandFixture::start().await;
    fixture.push(pg_ok(1, "", "postgres or business db appdb not ready"));
    push_find_reply(&runtime, find_reply("pkgnotready", &["database/001.sql"]));
    let report = service
        .execute_database_sql("pkgnotready", DatabaseSqlPolicy::original())
        .await
        .expect("not ready is not fatal");
    assert!(report.executed.is_empty(), "{report:?}");
    assert!(
        report.failed[0].starts_with("postgres not ready:"),
        "{:?}",
        report.failed
    );
}

/// 入口直接回文本 404（网关/旧镜像）：同样是"运行时不支持"，不是"PG 未就绪"。
#[tokio::test]
async fn execute_database_sql_treats_a_text_404_entry_as_an_unsupported_runtime() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    restart_image_env();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind raw stub");
    let base = format!("http://{}", listener.local_addr().expect("stub address"));
    let stub = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let _ignored = socket.read(&mut buf).await;
            let _ignored = socket
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\ncontent-type: text/plain\r\ncontent-length: 9\r\nconnection: close\r\n\r\nnot found",
                )
                .await;
        }
    });
    crate::runtime::db::set_pg_command_base_override(Some(base));
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "pkgroute404").await;
    push_find_reply(&runtime, find_reply("pkgroute404", &["database/001.sql"]));
    let outcome = service
        .execute_database_sql("pkgroute404", DatabaseSqlPolicy::original())
        .await;
    crate::runtime::db::set_pg_command_base_override(None);
    stub.abort();
    let error = outcome.expect_err("a missing route is not a successful SQL run");
    assert_eq!(
        error.code(),
        shared_types::ERR_PROTOCOL_UNSUPPORTED,
        "{error}"
    );
}

/// apply 已发出但结果未知：rcoder 再做一次只读导出 + diff。没有剩余差异时，写的结果
/// 由观察确认，部署继续，不报失败，也不把结果当成"盲判成功"。
#[tokio::test]
async fn schema_apply_unknown_outcome_is_verified_by_read_only_reexport() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (mut service, _runtime) = created_app_service(directory.path(), "schemaobserveok").await;
    fast_write_settle(&mut service);
    let fixture = PgCommandFixture::start().await;
    push_prepare_responses(&fixture);
    fixture.push(pg_ok(0, "", "")); // apply 没有带回结果
    fixture.push(pg_ok(0, TARGET, "")); // 只读重新导出：已经一致
    fixture.push(CURRENT_DB());

    let result = service
        .start_app_enhanced(
            "schemaobserveok",
            sync_request("https://files.example/dev.sql", None),
        )
        .await
        .expect("a converged read-only observation resolves the unknown outcome");
    let report = result.schema_sync.expect("report");
    assert!(report.applied, "{report:?}");
    assert_eq!(report.converged, Some(true), "{report:?}");
    assert_eq!(report.error_code, None, "{report:?}");
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|error| error.contains("read-only re-export")),
        "{report:?}"
    );
    assert_eq!(
        fixture.ops(),
        [
            "wait_ready",
            "download_snapshot",
            "wait_ready",
            "dump_schema",
            "current_database",
            "apply_schema",
            "dump_schema",
            "current_database"
        ],
        "the apply is never replayed; only export + database name are observed"
    );
}

/// 观察发现仍有差异：保留原来的结果未知错误，不自动重放，并把剩余差异留在报告里。
#[tokio::test]
async fn schema_apply_unknown_outcome_with_remaining_changes_is_not_replayed() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (mut service, _runtime) = created_app_service(directory.path(), "schemaobserveleft").await;
    fast_write_settle(&mut service);
    let fixture = PgCommandFixture::start().await;
    push_prepare_responses(&fixture);
    fixture.push(pg_ok(0, "", ""));
    fixture.push(pg_ok(0, CURRENT, ""));
    fixture.push(CURRENT_DB());

    let error = service
        .start_app_enhanced(
            "schemaobserveleft",
            sync_request("https://files.example/dev.sql", None),
        )
        .await
        .expect_err("remaining changes keep the unknown outcome fenced");
    assert_eq!(
        error.code(),
        shared_types::ERR_OPERATION_OUTCOME_UNKNOWN,
        "{error}"
    );
    let operation = operation_of(&service, "schemaobserveleft", &error).await;
    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::RecoveryRequired
    );
    assert_eq!(operation.step, "schema_sync_result");
    assert_eq!(operation.checkpoint["report"]["converged"], false);
    assert!(
        operation.checkpoint["report"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("found 1 remaining changes")),
        "{}",
        operation.checkpoint
    );
    assert_eq!(
        fixture
            .ops()
            .iter()
            .filter(|op| op.as_str() == "apply_schema")
            .count(),
        1,
        "apply_schema must not be replayed: {:?}",
        fixture.ops()
    );
}

/// 第一次部署结果未知并留下围栏；执行者租约消失后，重试接口只读对账，把原操作收束为
/// 失败并释放操作位。之后的新部署可以正常受理。
#[tokio::test]
async fn retry_reconciles_a_schema_write_fence_and_frees_the_next_deploy() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (mut service, runtime) = created_app_service(directory.path(), "schemaretry").await;
    fast_write_settle(&mut service);
    let fixture = PgCommandFixture::start().await;
    push_prepare_responses(&fixture);
    fixture.push(pg_ok(0, "", "")); // apply 结果未知
    fixture.push(pg_ok(0, CURRENT, "")); // 当场观察：仍有差异
    fixture.push(CURRENT_DB());

    let error = service
        .start_app_enhanced(
            "schemaretry",
            StartAppRequest {
                request_id: Some("schema-unknown-1".into()),
                ..sync_request("https://files.example/dev.sql", None)
            },
        )
        .await
        .expect_err("unknown apply must fail the deployment");
    assert_eq!(error.code(), shared_types::ERR_OPERATION_OUTCOME_UNKNOWN);
    let fenced = operation_of(&service, "schemaretry", &error).await;
    assert_eq!(
        fenced.state,
        shared_types::UserAppOperationState::RecoveryRequired
    );

    // 原执行者的租约还在：不能收束，也不能观察后放行。
    // MockRuntime 的 lease_held 是进程级开关，会被部署链路里的其他租约操作影响，
    // 这里显式模拟原执行者仍然存活。
    runtime.lease_held.store(true, Ordering::SeqCst);
    let live_lease_retry = service
        .retry_control_operation(
            "schemaretry",
            &fenced.operation_id,
            shared_types::UserAppRetryRequest {
                lifecycle_id: fenced.lifecycle_id.clone(),
                expected_revision: fenced.revision,
                accept_unknown_database_write: false,
            },
        )
        .await;
    assert!(
        live_lease_retry.is_err(),
        "a live executor lease must keep the fence"
    );
    assert_eq!(
        service
            .metadata
            .store
            .get_operation("schemaretry", &fenced.operation_id)
            .await
            .expect("query")
            .expect("record")
            .state,
        shared_types::UserAppOperationState::RecoveryRequired
    );

    // 模拟原执行者的租约已经消失（K8s Lease 到期 / Docker flock 释放）
    runtime.lease_held.store(false, Ordering::SeqCst);
    // 对账时重新下载 + 导出：数据库已经与 dev 快照一致
    fixture.push(READY());
    fixture.push(pg_ok(0, TARGET, ""));
    fixture.push(pg_ok(0, TARGET, ""));
    fixture.push(CURRENT_DB());
    let view = service
        .retry_control_operation(
            "schemaretry",
            &fenced.operation_id,
            shared_types::UserAppRetryRequest {
                lifecycle_id: fenced.lifecycle_id.clone(),
                expected_revision: fenced.revision,
                accept_unknown_database_write: false,
            },
        )
        .await
        .expect("retry reconciles the fence without replaying the write");
    assert_eq!(view.state, shared_types::UserAppOperationState::Failed);
    let settled = service
        .metadata
        .store
        .get_operation("schemaretry", &fenced.operation_id)
        .await
        .expect("query")
        .expect("record");
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["kind"],
        "schema_sync_reconciled"
    );
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["remaining_changes"],
        0
    );
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["replayed"],
        false
    );

    // 操作位已经释放：同一个应用的新部署可以正常进来
    for response in [
        READY(),
        pg_ok(0, TARGET, ""),
        READY(),
        pg_ok(0, TARGET, ""),
        CURRENT_DB(),
    ] {
        fixture.push(response);
    }
    let next = service
        .start_app_enhanced(
            "schemaretry",
            StartAppRequest {
                request_id: Some("schema-unknown-2".into()),
                ..sync_request("https://files.example/dev.sql", None)
            },
        )
        .await
        .expect("the reconciled fence must not block the next deployment");
    assert_eq!(next.schema_sync.expect("report").converged, Some(true));
}

/// 新部署到来时被旧的库表对齐围栏挡住：rcoder 自动只读对账并收束旧记录，然后继续受理
/// 这一次新部署，而不是把"操作进行中"原样甩给用户。
#[tokio::test]
async fn a_new_deploy_reconciles_a_blocking_schema_fence_and_proceeds() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (mut service, runtime) = created_app_service(directory.path(), "schemablocked").await;
    fast_write_settle(&mut service);
    let fixture = PgCommandFixture::start().await;
    push_prepare_responses(&fixture);
    fixture.push(pg_ok(0, "", ""));
    fixture.push(pg_ok(0, CURRENT, ""));
    fixture.push(CURRENT_DB());

    let error = service
        .start_app_enhanced(
            "schemablocked",
            StartAppRequest {
                request_id: Some("schema-blocked-1".into()),
                ..sync_request("https://files.example/dev.sql", None)
            },
        )
        .await
        .expect_err("first deployment is fenced");
    let fenced = operation_of(&service, "schemablocked", &error).await;
    runtime.lease_held.store(false, Ordering::SeqCst);

    // 新部署被挡住时，对账器重新下载 + 导出：仍有 1 个差异，收束旧记录、不重放
    fixture.push(READY());
    fixture.push(pg_ok(0, TARGET, ""));
    fixture.push(pg_ok(0, CURRENT, ""));
    fixture.push(CURRENT_DB());
    // 继续受理的新部署：按当前库表重新计划并执行
    for response in [
        READY(),
        pg_ok(0, TARGET, ""),
        READY(),
        pg_ok(0, CURRENT, ""),
        CURRENT_DB(),
        pg_ok(0, APPLIED, ""),
        pg_ok(0, TARGET, ""),
        CURRENT_DB(),
    ] {
        fixture.push(response);
    }

    let next = service
        .start_app_enhanced(
            "schemablocked",
            StartAppRequest {
                request_id: Some("schema-blocked-2".into()),
                ..sync_request("https://files.example/dev.sql", None)
            },
        )
        .await
        .expect("the new deploy reconciles the old fence and proceeds");
    assert!(next.schema_sync.expect("report").applied);

    let settled = service
        .metadata
        .store
        .get_operation("schemablocked", &fenced.operation_id)
        .await
        .expect("query")
        .expect("record");
    assert_eq!(settled.state, shared_types::UserAppOperationState::Failed);
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["remaining_changes"],
        1
    );
    assert_eq!(
        settled.checkpoint["fence_released_evidence"]["replayed"],
        false
    );
}

/// 为包内 SQL 的部署链入口受理一个操作，直接检查派发前/结果未知后的持久化证据。
async fn admitted_package_sql_operation(service: &AppService, app_id: &str) -> OwnedOperation {
    let input = shared_types::UserAppExecutionInput::new(
        serde_json::to_string(&serde_json::json!({
            "version": 1,
            "request": StartAppRequest::default(),
            "params": null,
            "previous": null,
            "restart": false,
            "restart_image": null
        }))
        .expect("encode deployment input"),
    );
    let admission = shared_types::UserAppAdmission {
        runtime_policy_on_success: None,
        app_id: app_id.into(),
        lifecycle_id: None,
        operation_id: format!("{app_id}-operation"),
        request_id: Some(format!("{app_id}-request")),
        request_fingerprint: "a".repeat(64),
        kind: shared_types::UserAppOperationKind::StartDeployment,
        command: Some(shared_types::UserAppControlCommand::Deploy {
            restart: false,
            input_digest: input.digest(),
            serving_recovery: false,
        }),
        metadata: None,
    };
    OwnedOperation::admit_with_input(service.metadata.store.clone(), admission, Some(&input))
        .await
        .expect("admit")
}

/// 包内 SQL 每个文件派发前都留下身份和期限；结果未知时证据指向那个文件。
/// 容器端收到的预算不超过持久化的期限，checkpoint 的耗时不会额外送给 worker。
#[tokio::test]
async fn package_sql_during_deploy_records_each_files_intent_and_bounds_the_budget() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "pkgintent").await;
    let fixture = PgCommandFixture::start().await;
    push_find_reply(
        &runtime,
        find_reply("pkgintent", &["database/001.sql", "database/002.sql"]),
    );
    for response in [
        READY(),
        pg_ok(0, "", ""),
        pg_envelope_error("ERR_INTERNAL_SERVER_ERROR", "worker failed after dispatch"),
    ] {
        fixture.push(response);
    }
    let mut operation = admitted_package_sql_operation(&service, "pkgintent").await;
    let error = service
        .execute_database_sql_during_deploy(
            "pkgintent",
            DatabaseSqlPolicy::original(),
            &mut operation,
        )
        .await
        .expect_err("the second file has an unknown outcome");
    assert_eq!(error.code(), shared_types::ERR_OPERATION_OUTCOME_UNKNOWN);

    let stored = service
        .metadata
        .store
        .get_operation("pkgintent", &operation.execution_context().operation_id)
        .await
        .expect("query")
        .expect("record");
    assert_eq!(stored.step, "database_sql_blocked");
    let blocked = &stored.checkpoint["database_sql_blocked"];
    assert_eq!(blocked["database_write_dispatched"], true);
    assert_eq!(blocked["per_command_timeout_secs"], 120);
    assert!(blocked["intent_at_ms"].as_i64().is_some());
    assert_eq!(blocked["evidence"]["file"], "database/002.sql");
    assert_eq!(
        blocked["evidence"]["completed_before"],
        serde_json::json!(["database/001.sql"])
    );
    assert_eq!(
        fixture.ops(),
        ["wait_ready", "run_sql_file", "run_sql_file"]
    );
    for body in fixture.bodies() {
        if body["command"]["op"] == "run_sql_file" {
            let budget = body["timeout_secs"].as_u64().expect("command budget");
            assert!(
                (1..=120).contains(&budget),
                "budget must be bounded: {body}"
            );
        }
    }
}

/// 包内 SQL 正常结束后记录 `database_sql_completed`，不再停在"正在写"。
#[tokio::test]
async fn package_sql_during_deploy_marks_the_stage_completed() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "pkgdone").await;
    let fixture = PgCommandFixture::start().await;
    push_find_reply(&runtime, find_reply("pkgdone", &["database/001.sql"]));
    fixture.push(READY());
    fixture.push(pg_ok(0, "", ""));
    let mut operation = admitted_package_sql_operation(&service, "pkgdone").await;
    let report = service
        .execute_database_sql_during_deploy(
            "pkgdone",
            DatabaseSqlPolicy::original(),
            &mut operation,
        )
        .await
        .expect("package SQL runs");
    assert_eq!(report.executed, vec!["database/001.sql"]);
    let stored = service
        .metadata
        .store
        .get_operation("pkgdone", &operation.execution_context().operation_id)
        .await
        .expect("query")
        .expect("record");
    assert_eq!(stored.step, "database_sql_completed");
    assert_eq!(stored.checkpoint["database_sql_completed"]["executed"], 1);
    assert_eq!(fixture.ops(), ["wait_ready", "run_sql_file"]);
}

/// 容器进程树退出未确认：HTTP 200 + ERR_INTERNAL_SERVER_ERROR 必须一路保持
/// OutcomeUnknown，Schema Apply 不能进入确定性失败分支。
#[tokio::test]
async fn schema_apply_unconfirmed_process_exit_keeps_the_write_fence() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (mut service, _runtime) = created_app_service(directory.path(), "schemaunconfirmed").await;
    fast_write_settle(&mut service);
    let fixture = PgCommandFixture::start().await;
    push_prepare_responses(&fixture);
    fixture.push(pg_envelope_error(
        "ERR_INTERNAL_SERVER_ERROR",
        "capture process-tree cleanup unconfirmed",
    ));
    // 期限过去后的只读观察：仍有差异，不重放
    fixture.push(READY());
    fixture.push(pg_ok(0, CURRENT, ""));
    fixture.push(CURRENT_DB());

    let error = service
        .start_app_enhanced(
            "schemaunconfirmed",
            sync_request("https://files.example/dev.sql", None),
        )
        .await
        .expect_err("unconfirmed process exit must not be a normal schema failure");
    assert_eq!(error.code(), shared_types::ERR_OPERATION_OUTCOME_UNKNOWN);
    let operation = operation_of(&service, "schemaunconfirmed", &error).await;
    assert_eq!(
        operation.state,
        shared_types::UserAppOperationState::RecoveryRequired
    );
    assert_eq!(operation.step, "schema_sync_result");
    assert!(
        operation.checkpoint["apply"]["command_id"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );
    assert_eq!(
        fixture
            .ops()
            .iter()
            .filter(|op| op.as_str() == "apply_schema")
            .count(),
        1,
        "the apply must not be replayed: {:?}",
        fixture.ops()
    );
}
