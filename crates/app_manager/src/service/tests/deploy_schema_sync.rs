//! 部署链库表结构对齐：dev 快照 URL → 容器内下载 → 导出 prod → 执行 → 核对。
//! 缺省 `strict=false`：失败只进 `StartAppResult.schema_sync`，部署照常成功。
use super::*;
use crate::error::AppOperationError;
use shared_types::{
    ERR_PG_SCHEMA_DOWNLOAD_FAILED, SchemaSyncOptions, SchemaSyncSkipped, SchemaSyncStage,
};
use std::sync::{Arc, atomic::Ordering};

const APPLIED: &str = "RCODER_APPLY_TX_RC=0\nRCODER_APPLY_CC_OK=0\nRCODER_APPLY_CC_RC=0\n";

fn reply(exit_code: i64, stdout: &str, stderr: &str) -> container_runtime_api::ExecResult {
    container_runtime_api::ExecResult {
        exit_code,
        stdout: stdout.to_owned(),
        stderr: stderr.to_owned(),
    }
}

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
    let current = "CREATE TABLE public.t (a int);";
    let target = "CREATE TABLE public.t (a int, b text);";
    for r in [
        reply(0, target, ""),    // 容器内下载 dev 快照
        reply(0, "", ""),        // pg 就绪
        reply(0, current, ""),   // 导出 prod
        reply(0, "appdb\n", ""), // current_database()
        reply(0, APPLIED, ""),   // 执行
        reply(0, target, ""),    // 核对导出
        reply(0, "appdb\n", ""),
    ] {
        runtime.exec_replies.lock().unwrap().push_back(Ok(r));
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

    let commands = runtime.exec_commands.lock().unwrap().clone();
    assert_eq!(
        commands.len(),
        7,
        "download + ready + export(+db) + apply + verify(+db)"
    );
    assert!(commands[0][2].contains("-- 'https://files.example/dev-schema.sql'"));
    assert!(commands[0][2].contains("curl -fsSL"));
    assert!(commands[1][2].contains("psql -h /var/run/postgresql"));
    assert!(commands[2][2].starts_with("pg_dump"));
    assert!(commands[4][2].contains("psql -X -q -U \"$POSTGRES_USER\""));
    assert!(commands[4][2].contains("ADD COLUMN \"b\" text"));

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
    let (service, runtime) = created_app_service(directory.path(), "schemafail").await;
    runtime.exec_replies.lock().unwrap().push_back(Err(
        container_runtime_api::ContainerRuntimeError::ContainerExecError("transport closed".into()),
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
    assert!(
        report.error_code.is_some() && report.error.is_some(),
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
    let (strict_service, strict_runtime) =
        created_app_service(directory.path(), "schemastrict").await;
    strict_runtime
        .exec_replies
        .lock()
        .unwrap()
        .push_back(Ok(reply(7, "", "curl: (7) Failed to connect")));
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
    assert!(message.contains("curl exited with 7"), "{message}");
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
}

#[tokio::test]
async fn deploy_schema_sync_refuses_destructive_plan_when_disallowed() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "schemarefuse").await;
    for r in [
        reply(0, "CREATE TABLE public.t (a int);", ""), // 下载 dev 快照（没有 old 表）
        reply(0, "", ""),                               // pg 就绪
        reply(
            0,
            "CREATE TABLE public.t (a int); CREATE TABLE public.old (a int);",
            "",
        ), // 导出 prod（多一张 old 表 → 计划含 DROP）
        reply(0, "appdb\n", ""),
    ] {
        runtime.exec_replies.lock().unwrap().push_back(Ok(r));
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
    assert_eq!(
        runtime.exec_commands.lock().unwrap().len(),
        4,
        "no write command may be issued"
    );
}

#[tokio::test]
async fn deploy_without_schema_url_does_not_touch_the_exec_channel() {
    restart_image_env();
    let directory = tempfile::tempdir().expect("directory");
    let (service, runtime) = created_app_service(directory.path(), "nosync").await;
    let result = service
        .start_app_enhanced("nosync", StartAppRequest::default())
        .await
        .expect("deploy");
    assert!(result.schema_sync.is_none());
    assert!(runtime.exec_commands.lock().unwrap().is_empty());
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

    let current = "CREATE TABLE public.t (a int);";
    let target = "CREATE TABLE public.t (a int, b text);";
    for r in [
        reply(0, target, ""),
        reply(0, "", ""),
        reply(0, current, ""),
        reply(0, "appdb\n", ""),
        reply(0, APPLIED, ""),
        reply(0, target, ""),
        reply(0, "appdb\n", ""),
    ] {
        runtime.exec_replies.lock().unwrap().push_back(Ok(r));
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
    let commands = runtime.exec_commands.lock().unwrap().clone();
    assert!(
        commands[0][2].contains("curl -fsSL") && commands[0][2].contains("dev.sql"),
        "{commands:?}"
    );
    assert!(
        commands
            .iter()
            .any(|c| c[2].contains("ADD COLUMN \"b\" text")),
        "apply must run: {commands:?}"
    );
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
}
