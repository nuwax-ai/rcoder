//! E2B 控制面的运行时契约：请求经过真实的 axum 路由与鉴权中间件，核心换成替身。
//!
//! 钉住的是改造前在 31.45 上实测到的行为（specs/opensandbox-e2b-baseline）：鉴权失败的 401 与
//! 错误码、create 的校验顺序、线格式的字段集合（含显式的 null 与空串）、列表不带令牌、
//! connect 的 Ready 检查、不支持的能力回 501，以及 axum 自己的 400 / 422 / 415。

mod common;

use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, Method, Request, StatusCode};
use common::{Call, CreateSandboxParams, DOMAIN, FakeCore, GetFailure, KEY};
use http_body_util::BodyExt;
use sandbox_e2b::{SandboxCore, SandboxDeps, routes};
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;

/// `CREATED_AT_US` 与 `EXPIRES_AT_US` 的 RFC3339 形式。
const STARTED_AT: &str = "2023-11-14T22:13:20+00:00";
const EXPIRES_AT: &str = "2023-11-14T22:18:20+00:00";
const NOT_SUPPORTED: &str = "{\"code\":501,\"message\":\"capability not supported: e2b sandbox M1 does not support this capability\"}";

fn app(core: Arc<FakeCore>) -> axum::Router {
    routes(SandboxDeps::new(
        SandboxCore::new(core),
        vec![49983],
        DOMAIN.to_string(),
    ))
}

async fn send(app: axum::Router, request: Request<Body>) -> (StatusCode, Vec<u8>) {
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    (
        status,
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
}

fn request(method: Method, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("X-API-Key", KEY)
        .body(Body::empty())
        .unwrap()
}

fn json_request(method: Method, uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("X-API-Key", KEY)
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn with_header(
    mut request: Request<Body>,
    name: &'static str,
    value: HeaderValue,
) -> Request<Body> {
    request
        .headers_mut()
        .insert(HeaderName::from_static(name), value);
    request
}

async fn json(status: StatusCode, body: &[u8]) -> Value {
    serde_json::from_slice(body)
        .unwrap_or_else(|error| panic!("{} 不是 JSON: {error}；状态 {status}", text(body)))
}

/// 门面的错误体：`code` 是 HTTP 状态码，`message` 按错误码与语言解析。
fn error_body(status: u16, code: &str, locale: &str) -> Value {
    json!({
        "code": status,
        "message": shared_types::error_codes::get_error_message(code, locale),
    })
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// 去掉每个请求都有的鉴权，只看业务调用。
fn business_calls(core: &FakeCore) -> Vec<Call> {
    core.calls()
        .into_iter()
        .filter(|call| !matches!(call, Call::Authenticate(_)))
        .collect()
}

/// 断言核心只收到一次 create，并取出主体与参数。
fn the_only_create(core: &FakeCore) -> (String, String, CreateSandboxParams) {
    let mut calls = business_calls(core);
    assert_eq!(calls.len(), 1, "意外的调用序列: {calls:?}");
    match calls.pop() {
        Some(Call::Create {
            tenant,
            key,
            params,
        }) => (tenant, key, params),
        other => panic!("意外的调用: {other:?}"),
    }
}

/// get / connect / 列表项的线格式；`state` 为 Ready 时写成 running。
fn detail_json(sandbox_id: &str, state: &str) -> Value {
    json!({
        "sandboxID": sandbox_id,
        "templateID": "base",
        "clientID": "query",
        "envdVersion": "0.6.13",
        "envdAccessToken": format!("token-{sandbox_id}"),
        "trafficAccessToken": "",
        "domain": "sandbox.test",
        "metadata": {"team": "core"},
        "startedAt": STARTED_AT,
        "endAt": EXPIRES_AT,
        "cpuCount": 1,
        "memoryMB": 1024,
        "state": state,
    })
}

// ---------------------------------------------------------------- 鉴权

#[tokio::test]
async fn a_missing_api_key_is_401() {
    let core = Arc::new(FakeCore::new());
    let (status, body) = send(
        app(core.clone()),
        Request::builder()
            .uri("/sandboxes/sbx-a")
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        json(status, &body).await,
        error_body(
            401,
            shared_types::error_codes::ERR_E2B_API_KEY_MISSING,
            "en-US"
        )
    );
    assert!(core.calls().is_empty(), "缺 key 时不该去核对任何 key");
}

#[tokio::test]
async fn a_wrong_api_key_is_401_without_reaching_the_handlers() {
    let core = Arc::new(FakeCore::new());
    let (status, body) = send(
        app(core),
        with_header(
            request(Method::GET, "/v2/sandboxes"),
            "x-api-key",
            HeaderValue::from_static("not-a-key"),
        ),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        json(status, &body).await,
        error_body(
            401,
            shared_types::error_codes::ERR_E2B_API_KEY_INVALID,
            "en-US"
        )
    );
}

#[tokio::test]
async fn a_disabled_facade_is_401_on_every_control_plane_route() {
    let paths = [
        (Method::GET, "/v2/sandboxes"),
        (Method::POST, "/sandboxes"),
        (Method::GET, "/templates"),
        (Method::POST, "/volumes"),
        (Method::DELETE, "/volumes/vol-1"),
    ];
    for (method, path) in paths {
        let (status, body) = send(routes(SandboxDeps::default()), request(method, path)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(
            json(status, &body).await,
            error_body(401, shared_types::error_codes::ERR_E2B_NOT_ENABLED, "en-US"),
            "{path}"
        );
    }
}

#[tokio::test]
async fn accept_language_only_translates_coded_errors() {
    // 按错误码给出的错误随 Accept-Language 翻译
    let core = Arc::new(FakeCore {
        ready: false,
        ..FakeCore::new()
    });
    let (status, body) = send(
        app(core),
        with_header(
            json_request(Method::POST, "/sandboxes/sbx-a/connect", "{}"),
            "accept-language",
            HeaderValue::from_static("zh-CN"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json(status, &body).await,
        error_body(400, shared_types::error_codes::ERR_E2B_NOT_READY, "zh-CN")
    );

    // 不支持的能力是不带错误码的英文原文，不随语言变化
    let core = Arc::new(FakeCore::new());
    let (status, body) = send(
        app(core),
        with_header(
            json_request(Method::POST, "/sandboxes/sbx-a/pause", "{}"),
            "accept-language",
            HeaderValue::from_static("zh-CN"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(text(&body), NOT_SUPPORTED);
}

// ---------------------------------------------------------------- create

#[tokio::test]
async fn create_returns_the_e2b_wire_shape_and_hands_the_validated_request_to_the_core() {
    let core = Arc::new(FakeCore::new());
    let (status, body) = send(
        app(core.clone()),
        json_request(
            Method::POST,
            "/v2/sandboxes",
            r#"{"templateID":"base","timeout":60,"envVars":{"A":"1","N":5,"B":true,"O":{"k":"v"}},
                "metadata":{"run":7}}"#,
        ),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json(status, &body).await,
        json!({
            "sandboxID": "sbx-created",
            "templateID": "base",
            // create 的 clientID 是沙箱 id 的前 8 位
            "clientID": "sbx-crea",
            "envdVersion": "0.6.13",
            "envdAccessToken": "token-sbx-created",
            "trafficAccessToken": "",
            "domain": "sandbox.test",
            // 元数据是核心记在实例上的那份，不是请求体的回显
            "metadata": {"team": "core"},
            "startedAt": STARTED_AT,
            "endAt": EXPIRES_AT,
        })
    );
    let (tenant, key, params) = the_only_create(&core);
    assert_eq!((tenant.as_str(), key.as_str()), ("tenant-a", "key-1"));
    assert_eq!(params.template_id, "base");
    assert_eq!(params.timeout_seconds, Some(60));
    assert_eq!(params.metadata.as_deref(), Some(r#"{"run":7}"#));
    assert_eq!(params.idempotency_key, None);
    assert!(params.volume_mounts.is_empty());
    // 非字符串的 env 值按 JSON 文本下发
    let mut env = params.env;
    env.sort();
    assert_eq!(
        env,
        vec![
            ("A".to_string(), "1".to_string()),
            ("B".to_string(), "true".to_string()),
            ("N".to_string(), "5".to_string()),
            ("O".to_string(), r#"{"k":"v"}"#.to_string()),
        ]
    );
}

#[tokio::test]
async fn create_defaults_to_the_base_template_and_passes_the_template_through_untouched() {
    let core = Arc::new(FakeCore::new());
    let (status, _) = send(
        app(core.clone()),
        json_request(Method::POST, "/sandboxes", "{}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, _, params) = the_only_create(&core);
    assert_eq!(params.template_id, "base");
    assert_eq!(params.timeout_seconds, None);

    // 别名 template 也认；门面不做 trim，模板名原样交给核心判断
    let core = Arc::new(FakeCore::new());
    let (status, _) = send(
        app(core.clone()),
        json_request(Method::POST, "/sandboxes", r#"{"template":" base "}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, _, params) = the_only_create(&core);
    assert_eq!(params.template_id, " base ");
}

#[tokio::test]
async fn create_mounts_volumes_from_both_wire_shapes() {
    // 官方 REST：[{name, path}]；SDK：{mountPath: volumeName 或 {name}}
    for body in [
        r#"{"volumeMounts":[{"name":"vol-b","path":"/mnt/b"},{"name":"vol-a","path":"/data"}]}"#,
        r#"{"volumeMounts":{"/data":"vol-a","/mnt/b":{"name":"vol-b"}}}"#,
    ] {
        let core = Arc::new(FakeCore::new());
        let (status, _) = send(
            app(core.clone()),
            json_request(Method::POST, "/sandboxes", body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (_, _, params) = the_only_create(&core);
        let mut mounts: Vec<(String, String)> = params
            .volume_mounts
            .into_iter()
            .map(|mount| (mount.mount_path, mount.volume_name))
            .collect();
        mounts.sort();
        assert_eq!(
            mounts,
            vec![
                ("/data".to_string(), "vol-a".to_string()),
                ("/mnt/b".to_string(), "vol-b".to_string()),
            ],
            "{body}"
        );
    }
}

#[tokio::test]
async fn create_passes_the_idempotency_key_to_the_core_up_to_the_official_limit() {
    let longest = "k".repeat(255);
    let core = Arc::new(FakeCore::new());
    let (status, _) = send(
        app(core.clone()),
        with_header(
            json_request(Method::POST, "/sandboxes", "{}"),
            "idempotency-key",
            HeaderValue::from_str(&longest).unwrap(),
        ),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let (_, _, params) = the_only_create(&core);
    assert_eq!(params.idempotency_key.as_deref(), Some(longest.as_str()));
}

#[tokio::test]
async fn create_rejects_invalid_input_before_touching_the_core() {
    const MOUNTS: &str = shared_types::error_codes::ERR_E2B_VOLUME_MOUNTS_INVALID;
    const IDEMPOTENCY: &str = shared_types::error_codes::ERR_E2B_IDEMPOTENCY_KEY_INVALID;
    const TEMPLATE: &str = shared_types::error_codes::ERR_E2B_TEMPLATE_REQUIRED;
    let cases: Vec<(&str, Option<HeaderValue>, &str)> = vec![
        // 只有显式的空串才是"缺模板"（缺字段时门面给默认值 base）
        (r#"{"templateID":""}"#, None, TEMPLATE),
        (r#"{"template":""}"#, None, TEMPLATE),
        // volumeMounts 形态不对一律报错，不静默丢弃
        (r#"{"volumeMounts":[{"path":"/data"}]}"#, None, MOUNTS),
        (
            r#"{"volumeMounts":[{"name":7,"path":"/data"}]}"#,
            None,
            MOUNTS,
        ),
        (r#"{"volumeMounts":{"/data":42}}"#, None, MOUNTS),
        (r#"{"volumeMounts":{"/data":{"name":""}}}"#, None, MOUNTS),
        (r#"{"volumeMounts":"vol-a"}"#, None, MOUNTS),
        (
            r#"{"volumeMounts":[{"name":"","path":"/data"}]}"#,
            None,
            MOUNTS,
        ),
        (
            r#"{"volumeMounts":[{"name":"vol-a","path":""}]}"#,
            None,
            MOUNTS,
        ),
        // Idempotency-Key 头存在但不合规：报 400，不当作没带
        (r#"{}"#, Some(HeaderValue::from_static("")), IDEMPOTENCY),
        (
            r#"{}"#,
            Some(HeaderValue::from_str(&"k".repeat(256)).unwrap()),
            IDEMPOTENCY,
        ),
    ];
    for (body, header, code) in cases {
        let core = Arc::new(FakeCore::new());
        let mut request = json_request(Method::POST, "/sandboxes", body);
        if let Some(value) = header {
            request
                .headers_mut()
                .insert(HeaderName::from_static("idempotency-key"), value);
        }
        let (status, response) = send(app(core.clone()), request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            json(status, &response).await,
            error_body(400, code, "en-US"),
            "{body}"
        );
        // 只有鉴权一次调用：校验失败不落到 create
        assert_eq!(
            core.calls(),
            vec![Call::Authenticate(KEY.to_string())],
            "{body}"
        );
    }
}

#[tokio::test]
async fn create_lets_axum_reject_unparseable_bodies_as_plain_text() {
    let core = Arc::new(FakeCore::new());
    let cases = [
        // JSON 语法错误：400 纯文本
        (
            json_request(Method::POST, "/sandboxes", "{\"templateID\":"),
            StatusCode::BAD_REQUEST,
        ),
        // JSON 合法但对不上字段类型：422 纯文本
        (
            json_request(Method::POST, "/sandboxes", r#"{"timeout":"soon"}"#),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        // Content-Type 不是 JSON：415 纯文本
        (
            with_header(
                request(Method::POST, "/sandboxes"),
                "content-type",
                HeaderValue::from_static("text/plain"),
            ),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
    ];
    for (request, status) in cases {
        let (actual_status, body) = send(app(core.clone()), request).await;
        assert_eq!(actual_status, status, "{}", text(&body));
        assert!(!body.is_empty());
        assert!(
            serde_json::from_slice::<Value>(&body).is_err(),
            "axum 的拒绝响应是纯文本，不是门面的 JSON：{}",
            text(&body)
        );
    }
    assert_eq!(core.calls(), vec![Call::Authenticate(KEY.to_string()); 3]);
}

// ---------------------------------------------------------------- 查询、续期、销毁

#[tokio::test]
async fn get_returns_the_detail_shape_with_the_envd_token() {
    let core = Arc::new(FakeCore::new());
    let (status, body) = send(app(core.clone()), request(Method::GET, "/sandboxes/sbx-a")).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(status, &body).await, detail_json("sbx-a", "running"));
    assert_eq!(
        business_calls(&core),
        vec![Call::Get {
            tenant: "tenant-a".into(),
            key: "key-1".into(),
            sandbox: "sbx-a".into()
        }]
    );
}

#[tokio::test]
async fn core_errors_keep_their_http_semantics_and_hide_internal_details() {
    let cases = [
        (
            GetFailure::NotFound,
            StatusCode::NOT_FOUND,
            // 不带错误码的错误是核心给的英文原文
            json!({"code": 404, "message": "not found: sbx-x"}),
        ),
        (
            GetFailure::Conflict,
            StatusCode::CONFLICT,
            json!({"code": 409, "message": "conflict: busy"}),
        ),
        (
            GetFailure::Unavailable,
            StatusCode::INTERNAL_SERVER_ERROR,
            // 5xx 的内部细节不进响应体
            error_body(
                500,
                shared_types::error_codes::ERR_SERVICE_UNAVAILABLE,
                "en-US",
            ),
        ),
    ];
    for (failure, status, expected) in cases {
        let core = Arc::new(FakeCore {
            get_failure: Some(failure),
            ..FakeCore::new()
        });
        let (actual_status, body) = send(app(core), request(Method::GET, "/sandboxes/sbx-x")).await;
        assert_eq!(actual_status, status);
        assert_eq!(json(actual_status, &body).await, expected);
    }
}

#[tokio::test]
async fn list_is_an_array_without_tokens_and_ignores_the_query() {
    let core = Arc::new(FakeCore::new());
    let (status, body) = send(
        app(core.clone()),
        request(Method::GET, "/v2/sandboxes?state=running&limit=1"),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    // 非 Ready 的实例按状态名原样写出；条目不带令牌
    let mut expected = [
        detail_json("sbx-a", "running"),
        detail_json("sbx-b", "initializing"),
    ];
    for item in &mut expected {
        item["envdAccessToken"] = json!("");
    }
    assert_eq!(json(status, &body).await, json!(expected));
    assert_eq!(
        business_calls(&core),
        vec![Call::List {
            tenant: "tenant-a".into()
        }]
    );
}

#[tokio::test]
async fn connect_requires_a_ready_instance() {
    let core = Arc::new(FakeCore {
        ready: false,
        ..FakeCore::new()
    });
    let (status, body) = send(
        app(core),
        json_request(Method::POST, "/v2/sandboxes/sbx-a/connect", "{}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json(status, &body).await,
        error_body(400, shared_types::error_codes::ERR_E2B_NOT_READY, "en-US")
    );

    let core = Arc::new(FakeCore::new());
    let (status, body) = send(
        app(core.clone()),
        json_request(Method::POST, "/sandboxes/sbx-a/connect", "{}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(status, &body).await, detail_json("sbx-a", "running"));
    assert_eq!(
        business_calls(&core),
        vec![Call::Connect {
            tenant: "tenant-a".into(),
            key: "key-1".into(),
            sandbox: "sbx-a".into()
        }]
    );
}

#[tokio::test]
async fn kill_and_set_timeout_are_204_and_reach_the_core_with_the_principal() {
    let core = Arc::new(FakeCore::new());
    let (status, body) = send(
        app(core.clone()),
        request(Method::DELETE, "/sandboxes/sbx-a"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(body.is_empty());

    let (status, body) = send(
        app(core.clone()),
        json_request(
            Method::POST,
            "/sandboxes/sbx-a/timeout",
            r#"{"timeout":120}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(body.is_empty());

    let identity = ("tenant-a".to_string(), "key-1".to_string());
    assert_eq!(
        business_calls(&core),
        vec![
            Call::Kill {
                tenant: identity.0.clone(),
                key: identity.1.clone(),
                sandbox: "sbx-a".into()
            },
            Call::SetTimeout {
                tenant: identity.0,
                key: identity.1,
                sandbox: "sbx-a".into(),
                seconds: 120,
            },
        ]
    );
}

#[tokio::test]
async fn set_timeout_lets_axum_reject_a_body_without_timeout_as_plain_text_422() {
    let core = Arc::new(FakeCore::new());
    let (status, body) = send(
        app(core.clone()),
        json_request(Method::POST, "/sandboxes/sbx-a/timeout", "{}"),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(serde_json::from_slice::<Value>(&body).is_err());
    assert!(business_calls(&core).is_empty());
}

#[tokio::test]
async fn templates_are_listed_with_an_empty_public_configs() {
    let core = Arc::new(FakeCore::new());
    let (status, body) = send(app(core), request(Method::GET, "/templates")).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json(status, &body).await,
        json!([{"templateID": "base", "name": "Base (runc)", "publicConfigs": []}])
    );
}

#[tokio::test]
async fn unsupported_capabilities_are_501_with_a_plain_english_message() {
    let cases = [
        (Method::POST, "/sandboxes/sbx-a/pause"),
        (Method::POST, "/sandboxes/sbx-a/resume"),
        (Method::POST, "/sandboxes/sbx-a/snapshots"),
        (Method::GET, "/sandboxes/sbx-a/metrics"),
        (Method::PUT, "/sandboxes/sbx-a/network"),
    ];
    for (method, path) in cases {
        let core = Arc::new(FakeCore::new());
        let (status, body) = send(app(core.clone()), request(method, path)).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{path}");
        assert_eq!(text(&body), NOT_SUPPORTED, "{path}");
        assert!(business_calls(&core).is_empty(), "{path}");
    }
}

// ---------------------------------------------------------------- 卷

#[tokio::test]
async fn volumes_round_trip_with_a_default_size_of_one() {
    let core = Arc::new(FakeCore::new());
    let (status, body) = send(
        app(core.clone()),
        json_request(Method::POST, "/volumes", r#"{"name":"data"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        json(status, &body).await,
        json!({"volumeID": "vol-1", "name": "data", "sizeGiB": 1, "createdAt": STARTED_AT})
    );

    let (status, body) = send(
        app(core.clone()),
        json_request(Method::POST, "/volumes", r#"{"name":"big","size":5}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(json(status, &body).await["sizeGiB"], 5);

    let (status, body) = send(app(core.clone()), request(Method::GET, "/volumes")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json(status, &body).await,
        json!([{"volumeID": "vol-1", "name": "data", "sizeGiB": 3, "createdAt": STARTED_AT}])
    );

    let (status, body) = send(app(core.clone()), request(Method::DELETE, "/volumes/vol-9")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(body.is_empty());

    let tenant = "tenant-a".to_string();
    assert_eq!(
        business_calls(&core),
        vec![
            Call::VolumeCreate {
                tenant: tenant.clone(),
                name: "data".into(),
                size_gib: 1
            },
            Call::VolumeCreate {
                tenant: tenant.clone(),
                name: "big".into(),
                size_gib: 5
            },
            Call::List {
                tenant: tenant.clone()
            },
            Call::VolumeDelete {
                tenant,
                volume: "vol-9".into()
            },
        ]
    );
}
