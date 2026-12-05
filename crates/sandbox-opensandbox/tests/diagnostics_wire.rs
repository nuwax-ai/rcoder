//! 诊断三个接口的契约：定位信息、主容器日志、运行平台事件。
//!
//! 形状对照 rc.4 的 `specs/diagnostic-api.yml` 与 `api/diagnostics.py`
//! （`DiagnosticContextResponse`、`DiagnosticContentResponse`、scope 必填与 400 的文案）。

mod common;

use std::sync::Arc;

use axum::Router;
use axum::middleware::from_fn_with_state;
use common::{Call, FakeCore, KEY, Wire, request, serve};
use sandbox_opensandbox::{OpensandboxCore, OpensandboxDeps, data_plane_guard, routes};
use serde_json::json;
use shared_types::sandbox::OpensandboxDiagnosticKind;

type Address = std::net::SocketAddr;

async fn app() -> (Address, Arc<FakeCore>) {
    let core = Arc::new(FakeCore::new());
    let deps = OpensandboxDeps::new(OpensandboxCore::new(core.clone()));
    let router: Router = routes(deps.clone()).layer(from_fn_with_state(deps, data_plane_guard));
    let address = serve(router).await;
    (address, core)
}

async fn get(address: Address, target: &str) -> Wire {
    request(
        address,
        "GET",
        target,
        &[("OPEN-SANDBOX-API-KEY", KEY)],
        None,
    )
    .await
}

/// 把 `{"detail": […]}` 压成 `(位置, 类别, 说明)` 的列表。
fn detail(wire: &Wire) -> Vec<(String, String, String)> {
    wire.json()["detail"]
        .as_array()
        .unwrap_or_else(|| panic!("not a validation body: {}", wire.body))
        .iter()
        .map(|item| {
            (
                item["loc"]
                    .as_array()
                    .expect("loc")
                    .iter()
                    .map(|part| part.as_str().unwrap_or_default().to_string())
                    .collect::<Vec<_>>()
                    .join("."),
                item["type"].as_str().unwrap_or_default().to_string(),
                item["msg"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

#[tokio::test]
async fn context_is_the_upstream_shape_and_omits_nothing_it_knows() {
    let (address, core) = app().await;
    let wire = get(address, "/v1/sandboxes/sbx-1/diagnostics/context").await;
    assert_eq!(wire.status, 200, "{}", wire.body);
    // 整个响应体逐字段相等：没有多出来的键
    assert_eq!(
        wire.json(),
        json!({
            "sandboxId": "sbx-1",
            "state": "Running",
            "backendType": "kubernetes",
            "backendIdentifiers": {
                "namespace": "nuwax-e2b",
                "podName": "osb-sbx-1",
                "podUid": "uid-1",
            },
        })
    );
    assert_eq!(
        core.calls(),
        vec![
            Call::Authenticate(KEY.to_string()),
            Call::DiagnosticContext {
                tenant: "tenant-a".to_string(),
                sandbox: "sbx-1".to_string(),
            },
        ]
    );

    // 已终结的实例也查得到，状态如实给
    let failed = get(address, "/v1/sandboxes/failed/diagnostics/context").await;
    assert_eq!(failed.status, 200);
    assert_eq!(failed.json()["state"], "Failed");

    let missing = get(address, "/v1/sandboxes/missing/diagnostics/context").await;
    assert_eq!(missing.status, 404);
    assert_eq!(
        missing.json(),
        json!({"code": "KUBERNETES::SANDBOX_NOT_FOUND", "message": "Sandbox 'missing' not found"})
    );
}

#[tokio::test]
async fn logs_and_events_are_inline_descriptors() {
    let (address, core) = app().await;
    let logs = get(
        address,
        "/v1/sandboxes/sbx-1/diagnostics/logs?scope=container",
    )
    .await;
    assert_eq!(logs.status, 200, "{}", logs.body);
    assert_eq!(
        logs.json(),
        json!({
            "sandboxId": "sbx-1",
            "kind": "logs",
            "scope": "container",
            "delivery": "inline",
            "contentType": "text/plain; charset=utf-8",
            "content": "2026-11-29T10:00:00Z execd started\n",
            "contentLength": "2026-11-29T10:00:00Z execd started\n".len(),
            "truncated": false,
        }),
        "没有警告时 warnings 不出现"
    );

    let events = get(
        address,
        "/v1/sandboxes/sbx-1/diagnostics/events?scope=runtime",
    )
    .await;
    assert_eq!(events.status, 200, "{}", events.body);
    assert_eq!(events.json()["kind"], "events");
    assert_eq!(events.json()["scope"], "runtime");
    assert_eq!(events.json()["delivery"], "inline");
    assert_eq!(events.json()["truncated"], false);
    assert!(events.json().get("warnings").is_none());
    assert!(
        events.json()["content"]
            .as_str()
            .unwrap()
            .starts_with("[2026-11-29T10:00:00Z] Normal   Scheduled"),
        "{}",
        events.json()["content"]
    );

    // 核心给出什么状态就回什么：截断标记、all 的警告
    let all = get(address, "/v1/sandboxes/sbx-long/diagnostics/logs?scope=all").await;
    assert_eq!(all.json()["truncated"], true);
    assert_eq!(
        all.json()["warnings"],
        json!(["The current backend only contributes sandbox container logs to the all scope."])
    );
    let events_all = get(address, "/v1/sandboxes/sbx-1/diagnostics/events?scope=all").await;
    assert_eq!(
        events_all.json()["warnings"],
        json!(["The current backend only contributes runtime events to the all scope."])
    );

    // contentLength 是 UTF-8 字节数，不是字符数
    let cjk = get(
        address,
        "/v1/sandboxes/sbx-cjk/diagnostics/logs?scope=container",
    )
    .await;
    let body = cjk.json();
    let content = body["content"].as_str().unwrap();
    assert!(content.contains('沙'));
    assert_eq!(
        cjk.json()["contentLength"],
        content.len(),
        "多字节字符按字节计"
    );

    assert_eq!(
        core.calls()[1..]
            .iter()
            .filter_map(|call| match call {
                Call::Diagnostics {
                    sandbox,
                    kind,
                    scope,
                    ..
                } => {
                    Some((sandbox.as_str(), *kind, scope.as_str()))
                }
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![
            ("sbx-1", OpensandboxDiagnosticKind::Logs, "container"),
            ("sbx-1", OpensandboxDiagnosticKind::Events, "runtime"),
            ("sbx-long", OpensandboxDiagnosticKind::Logs, "all"),
            ("sbx-1", OpensandboxDiagnosticKind::Events, "all"),
            ("sbx-cjk", OpensandboxDiagnosticKind::Logs, "container"),
        ],
        "scope 原样交给核心，归一化在核心里做"
    );
}

#[tokio::test]
async fn scope_is_required_and_the_last_value_wins() {
    let (address, core) = app().await;
    for kind in ["logs", "events"] {
        let absent = get(address, &format!("/v1/sandboxes/sbx-1/diagnostics/{kind}")).await;
        assert_eq!(absent.status, 422, "{kind}");
        assert_eq!(
            detail(&absent),
            vec![(
                "query.scope".to_string(),
                "missing".to_string(),
                "Field required".to_string()
            )]
        );
    }
    // 重复出现取最后一个；空串是合法的字符串，由核心判成不支持的 scope
    let duplicated = get(
        address,
        "/v1/sandboxes/sbx-1/diagnostics/logs?scope=&scope=CONTAINER",
    )
    .await;
    assert_eq!(duplicated.status, 200, "{}", duplicated.body);
    assert_eq!(duplicated.json()["scope"], "container");
    let blank = get(address, "/v1/sandboxes/sbx-1/diagnostics/logs?scope=").await;
    assert_eq!(blank.status, 400);
    assert_eq!(blank.json()["code"], "DIAGNOSTICS_SCOPE_UNSUPPORTED");
    assert!(matches!(
        core.calls().last(),
        Some(Call::Diagnostics { scope, .. }) if scope.is_empty()
    ));
}

/// scope 不支持：400 + 上游同款文案（用的是调用方给的原值，不是归一化之后的）。
#[tokio::test]
async fn an_unsupported_scope_is_a_400_with_the_upstream_message() {
    let (address, core) = app().await;
    for (kind, scope, supported) in [
        ("logs", "lifecycle", "container, all"),
        ("events", "network", "runtime, all"),
        ("logs", "%20Lifecycle%20", "container, all"),
    ] {
        let raw = scope.replace("%20", " ");
        let wire = get(
            address,
            &format!("/v1/sandboxes/sbx-1/diagnostics/{kind}?scope={scope}"),
        )
        .await;
        assert_eq!(wire.status, 400, "{kind} {scope}");
        assert_eq!(
            wire.json(),
            json!({
                "code": "DIAGNOSTICS_SCOPE_UNSUPPORTED",
                "message": format!(
                    "Unsupported {kind} diagnostics scope '{raw}'. Supported scopes: {supported}."
                ),
            })
        );
    }
    // scope 判定在核心里：每个请求 = 一次鉴权 + 一次诊断调用，没有别的
    assert_eq!(
        core.calls()
            .iter()
            .map(|call| match call {
                Call::Authenticate(_) => "auth",
                Call::Diagnostics { .. } => "diagnostics",
                other => panic!("{other:?}"),
            })
            .collect::<Vec<_>>(),
        [
            "auth",
            "diagnostics",
            "auth",
            "diagnostics",
            "auth",
            "diagnostics"
        ]
    );
}

#[tokio::test]
async fn core_failures_keep_their_status_code_and_message() {
    let (address, _) = app().await;
    let missing = get(
        address,
        "/v1/sandboxes/missing/diagnostics/logs?scope=container",
    )
    .await;
    assert_eq!(missing.status, 404);
    assert_eq!(missing.json()["code"], "KUBERNETES::SANDBOX_NOT_FOUND");

    let broken = get(
        address,
        "/v1/sandboxes/broken/diagnostics/logs?scope=container",
    )
    .await;
    assert_eq!(broken.status, 500);
    assert_eq!(
        broken.json(),
        json!({"code": "KUBERNETES::API_ERROR", "message": "Failed to read logs of sandbox 'broken'"})
    );

    // 鉴权在最前面：没有 key 时连"scope 不支持"都不报
    let anonymous = request(
        address,
        "GET",
        "/v1/sandboxes/sbx-1/diagnostics/logs?scope=nope",
        &[],
        None,
    )
    .await;
    assert_eq!(anonymous.status, 401);
    assert_eq!(anonymous.json()["code"], "MISSING_API_KEY");
}
