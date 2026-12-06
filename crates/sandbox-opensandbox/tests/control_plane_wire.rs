//! 控制面的运行时契约：起真实的路由，按 P0 桩日志里记下的请求原样发，逐项核对响应。
//!
//! 对照的是钉版 release-1.2.1（服务端 `db708c21`）。与上游有意不同的地方在每个用例的说明里。

mod common;

use std::sync::Arc;

use axum::Router;
use axum::middleware::from_fn_with_state;
use common::{Call, FakeCore, KEY, Wire, request, serve};
use sandbox_opensandbox::{OpensandboxCore, OpensandboxDeps, data_plane_guard, routes};
use serde_json::{Value, json};
use shared_types::sandbox::{OpensandboxCreateRequest, OpensandboxListQuery};

/// 钉版 Kotlin SDK 1.2.1 创建沙箱时实际发的请求体（P0 `stub-main.log`）。
const SDK_DEFAULT_BODY: &str = r#"{"image":{"uri":"osb-base","auth":null},"snapshotId":null,"templateId":null,"platform":null,"timeout":600,"resourceLimits":{"cpu":"1","memory":"2Gi"},"resourceRequests":null,"env":{},"metadata":{},"lifecycle":null,"entrypoint":["tail","-f","/dev/null"],"networkPolicy":null,"credentialProxy":null,"secureAccess":false,"volumes":null,"extensions":{}}"#;

type Address = std::net::SocketAddr;

async fn app() -> (Address, Arc<FakeCore>) {
    let core = Arc::new(FakeCore::new());
    let deps = OpensandboxDeps::new(OpensandboxCore::new(core.clone()));
    let router: Router = routes(deps.clone()).layer(from_fn_with_state(deps, data_plane_guard));
    let address = serve(router).await;
    (address, core)
}

/// 带 key 的调用。
async fn call(address: Address, method: &str, target: &str, body: Option<&str>) -> Wire {
    request(
        address,
        method,
        target,
        &[("OPEN-SANDBOX-API-KEY", KEY)],
        body,
    )
    .await
}

/// 把 `{"detail": […]}` 压成 `(位置, 说明)` 的列表，便于逐项比较。
fn detail(wire: &Wire) -> Vec<(String, String)> {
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
                item["msg"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

fn assert_error(wire: &Wire, status: u16, code: &str) -> Value {
    assert_eq!(wire.status, status, "{}", wire.body);
    let body = wire.json();
    assert_eq!(body["code"], code, "{}", wire.body);
    assert_eq!(
        body.as_object().map(|map| map.len()),
        Some(2),
        "错误体只有 code 与 message：{body}"
    );
    body
}

/// SDK 默认请求体改一个字段。`Value::Null` 表示删掉这个字段。
fn sdk_body(field: &str, value: Value) -> String {
    let mut body: Value = serde_json::from_str(SDK_DEFAULT_BODY).unwrap();
    match &value {
        Value::Null => {
            body.as_object_mut().unwrap().remove(field);
        }
        _ => body[field] = value,
    }
    body.to_string()
}

async fn create(address: Address, body: &str) -> Wire {
    call(address, "POST", "/v1/sandboxes", Some(body)).await
}

// ---------------------------------------------------------------- 鉴权

#[tokio::test]
async fn a_missing_or_wrong_api_key_is_rejected_before_anything_else() {
    let (address, core) = app().await;

    let missing = request(address, "GET", "/v1/sandboxes", &[], None).await;
    assert_error(&missing, 401, "MISSING_API_KEY");
    assert_eq!(
        missing.json()["message"],
        "Authentication credentials are missing. Provide API key via OPEN-SANDBOX-API-KEY header."
    );
    let empty = request(
        address,
        "GET",
        "/v1/sandboxes",
        &[("OPEN-SANDBOX-API-KEY", "")],
        None,
    )
    .await;
    assert_error(&empty, 401, "MISSING_API_KEY");

    let wrong = request(
        address,
        "POST",
        "/v1/sandboxes",
        &[("OPEN-SANDBOX-API-KEY", "definitely-wrong")],
        Some(SDK_DEFAULT_BODY),
    )
    .await;
    assert_error(&wrong, 401, "INVALID_API_KEY");
    assert_eq!(
        wrong.json()["message"],
        "Authentication credentials are invalid. Check your API key and try again."
    );
    // 不认识的路径也一样先鉴权：不向未鉴权的调用方泄露路由表
    let unknown = request(address, "GET", "/v1/nope", &[], None).await;
    assert_error(&unknown, 401, "MISSING_API_KEY");

    assert_eq!(
        core.calls(),
        vec![
            Call::Authenticate("definitely-wrong".to_string()),
            // 空 key 当作没带，不交给核心
        ],
        "鉴权失败不进入任何 handler"
    );
}

// ---------------------------------------------------------------- create

#[tokio::test]
async fn create_answers_202_with_the_pinned_shape_once_the_instance_is_running() {
    let (address, core) = app().await;
    let wire = create(address, SDK_DEFAULT_BODY).await;

    assert_eq!(wire.status, 202);
    assert_eq!(wire.header("location"), Some("/v1/sandboxes/sbx-created"));
    assert_eq!(wire.header("content-type"), Some("application/json"));
    assert_eq!(
        wire.json(),
        json!({
            "id": "sbx-created",
            "status": {
                "state": "Running",
                "lastTransitionAt": "2023-11-14T22:13:21.123456Z",
            },
            "metadata": {},
            "platform": {"os": "linux", "arch": "amd64"},
            "entrypoint": ["tail", "-f", "/dev/null"],
            "expiresAt": "2023-11-14T22:23:20Z",
            "createdAt": "2023-11-14T22:13:20Z",
        }),
        "entrypoint 是钉版 SDK 1.2.1 的必填字段；整秒的时间戳不带小数；platform 回显沙箱运行的平台"
    );
    assert_eq!(
        core.calls(),
        vec![
            Call::Authenticate(KEY.to_string()),
            Call::Create {
                tenant: "tenant-a".to_string(),
                key: "key-1".to_string(),
                request: OpensandboxCreateRequest {
                    template_id: "osb-base".to_string(),
                    timeout_seconds: Some(600),
                    cpu_millicores: Some(1000),
                    memory_mib: Some(2048),
                    env: Default::default(),
                    metadata: Default::default(),
                },
            },
        ],
        "SDK 的默认规格 1 CPU / 2Gi 解析成 1000 毫核 / 2048 MiB"
    );
}

#[tokio::test]
async fn create_decodes_quantities_env_and_omitted_fields() {
    let (address, core) = app().await;
    let body = json!({
        "image": {"uri": "osb-kata"},
        "resourceLimits": {"cpu": "1500m", "memory": "1.5Gi"},
        "env": {"A": "1", "B": null, "PATH_HINT": "/usr/bin:$PATH"},
        "metadata": {"team": "core", "env": "prod"},
    })
    .to_string();
    let wire = create(address, &body).await;
    assert_eq!(wire.status, 202, "{}", wire.body);
    let Call::Create { request, .. } = &core.calls()[1] else {
        panic!("{:?}", core.calls());
    };
    assert_eq!(
        (request.cpu_millicores, request.memory_mib),
        (Some(1500), Some(1536))
    );
    assert_eq!(
        request.timeout_seconds, None,
        "省略 timeout：交给核心取模板上限"
    );
    assert_eq!(request.template_id, "osb-kata");
    assert_eq!(
        request.env.iter().collect::<Vec<_>>(),
        vec![
            (&"A".to_string(), &"1".to_string()),
            (&"PATH_HINT".to_string(), &"/usr/bin:$PATH".to_string())
        ],
        "值为 null 的变量等于不设"
    );
    assert_eq!(request.metadata.len(), 2);
    assert_eq!(
        wire.json()["metadata"],
        json!({"team": "core", "env": "prod"})
    );
    // 元数据没带：响应里也不出现
    let bare = create(address, &sdk_body("metadata", Value::Null)).await;
    assert_eq!(bare.status, 202, "{}", bare.body);
    assert!(bare.json().get("metadata").is_none(), "{}", bare.body);
}

/// 上游（Starlette）解析请求体不看 Content-Type：合法 JSON 就收。
#[tokio::test]
async fn create_parses_json_regardless_of_the_content_type() {
    let (address, core) = app().await;
    let wire = request(
        address,
        "POST",
        "/v1/sandboxes",
        &[
            ("OPEN-SANDBOX-API-KEY", KEY),
            ("Content-Type", "text/plain"),
        ],
        Some(SDK_DEFAULT_BODY),
    )
    .await;
    assert_eq!(wire.status, 202, "{}", wire.body);
    assert!(matches!(core.calls().as_slice(), [_, Call::Create { .. }]));
}

#[tokio::test]
async fn create_accepts_the_omitted_resource_limits_entrypoint_and_platform() {
    let (address, core) = app().await;
    for field in ["resourceLimits", "entrypoint"] {
        let wire = create(address, &sdk_body(field, Value::Null)).await;
        assert_eq!(wire.status, 202, "{field}: {}", wire.body);
        assert_eq!(
            wire.json()["entrypoint"],
            json!(["tail", "-f", "/dev/null"]),
            "entrypoint 省略时回缺省值"
        );
    }
    let linux = create(
        address,
        &sdk_body("platform", json!({"os": "Linux", "arch": "AMD64"})),
    )
    .await;
    assert_eq!(linux.status, 202, "{}", linux.body);
    let Call::Create { request, .. } = &core.calls()[1] else {
        panic!("{:?}", core.calls());
    };
    assert_eq!((request.cpu_millicores, request.memory_mib), (None, None));
    // 上游回显的是请求或工作负载模板的平台约束，写成小写：请求省略（上面那个 202 的）与
    // 写成 `Linux` / `AMD64` 的，回的都是同一份
    assert_eq!(
        linux.json()["platform"],
        json!({"os": "linux", "arch": "amd64"})
    );
    let omitted = create(address, SDK_DEFAULT_BODY).await;
    assert_eq!(omitted.status, 202, "{}", omitted.body);
    assert_eq!(omitted.json()["platform"], linux.json()["platform"]);
}

#[tokio::test]
async fn create_reports_schema_problems_the_way_fastapi_does() {
    let (address, core) = app().await;

    // 不是 JSON
    let broken = create(address, "{\"image\": {\"uri\": ").await;
    assert_eq!(broken.status, 422);
    assert_eq!(
        detail(&broken),
        vec![("body".to_string(), "JSON decode error".to_string())]
    );
    assert_eq!(
        broken.header("content-type"),
        Some("application/json"),
        "detail 数组是 JSON，不是纯文本"
    );
    // 不是对象
    let array = create(address, "[1, 2]").await;
    assert_eq!(array.status, 422);
    assert_eq!(
        detail(&array),
        vec![(
            "body".to_string(),
            "Input should be a valid dictionary or object to extract fields from".to_string()
        )]
    );
    // 必填的请求体没带，或就是 null：FastAPI 报的是 missing，不是类型错误
    for body in [None, Some("null")] {
        let absent = call(address, "POST", "/v1/sandboxes", body).await;
        assert_eq!(absent.status, 422, "body = {body:?}");
        assert_eq!(
            detail(&absent),
            vec![("body".to_string(), "Field required".to_string())],
            "body = {body:?}"
        );
    }
    // 类型不对：一次报全，并指到具体字段
    let typed = create(
        address,
        &json!({"image": {"uri": 7}, "timeout": "soon", "entrypoint": "tail", "secureAccess": "yes"})
            .to_string(),
    )
    .await;
    assert_eq!(
        detail(&typed),
        vec![
            (
                "body.image.uri".to_string(),
                "Input should be a valid string".to_string()
            ),
            (
                "body.timeout".to_string(),
                "Input should be a valid integer".to_string()
            ),
            (
                "body.entrypoint".to_string(),
                "Input should be a valid list".to_string()
            ),
            (
                "body.secureAccess".to_string(),
                "Input should be a valid boolean".to_string()
            ),
        ]
    );
    // 约束
    for (field, value, loc, msg) in [
        (
            "timeout",
            json!(59),
            "body.timeout",
            "Input should be greater than or equal to 60",
        ),
        (
            "entrypoint",
            json!([]),
            "body.entrypoint",
            "List should have at least 1 item after validation, not 0",
        ),
    ] {
        let wire = create(address, &sdk_body(field, value)).await;
        assert_eq!(wire.status, 422, "{field}");
        assert_eq!(
            detail(&wire),
            vec![(loc.to_string(), msg.to_string())],
            "{field}"
        );
    }
    // 既没有 image 也没有 snapshotId
    let sourceless = create(
        address,
        &json!({"resourceLimits": {"cpu": "1", "memory": "2Gi"}}).to_string(),
    )
    .await;
    assert_eq!(
        detail(&sourceless)[0],
        (
            "body".to_string(),
            "Value error, Exactly one of image or snapshotId must be provided.".to_string()
        )
    );
    // 平台缺字段
    let platform = create(address, &sdk_body("platform", json!({"os": "linux"}))).await;
    assert_eq!(
        detail(&platform),
        vec![(
            "body.platform.arch".to_string(),
            "Field required".to_string()
        )]
    );
    // 保留的环境变量名
    let reserved = create(
        address,
        &json!({"image": {"uri": "osb-base"}, "env": {"OPENSANDBOX_LIFECYCLE": "{}"}}).to_string(),
    )
    .await;
    assert_eq!(
        detail(&reserved)[0].1,
        "Value error, Environment variable 'OPENSANDBOX_LIFECYCLE' is reserved. Use the lifecycle request field instead."
    );

    assert!(
        core.calls()
            .iter()
            .all(|call| matches!(call, Call::Authenticate(_))),
        "校验失败不碰核心：{:?}",
        core.calls()
    );
}

#[tokio::test]
async fn create_rejects_what_this_platform_cannot_deliver() {
    let (address, core) = app().await;
    for (field, value, status) in [
        ("resourceRequests", json!({"cpu": "1"}), 400),
        ("lifecycle", json!({"idlePolicy": {}}), 400),
        ("networkPolicy", json!({"defaultAction": "allow"}), 400),
        ("credentialProxy", json!({"enabled": true}), 400),
        ("volumes", json!([{"name": "v", "path": "/data"}]), 400),
        ("extensions", json!({"poolRef": "p"}), 400),
        ("secureAccess", json!(true), 400),
    ] {
        let wire = create(address, &sdk_body(field, value)).await;
        assert_error(&wire, status, "SANDBOX::API_NOT_SUPPORTED");
    }
    // 快照：请求体里换成它（image 与 snapshotId 只能有一个）
    let mut snapshot: Value = serde_json::from_str(SDK_DEFAULT_BODY).unwrap();
    snapshot.as_object_mut().unwrap().remove("image");
    snapshot["snapshotId"] = json!("snap-1");
    let snapshot = create(address, &snapshot.to_string()).await;
    assert_error(&snapshot, 400, "SANDBOX::API_NOT_SUPPORTED");

    // fsb 模板走的是另一条创建路径：501
    let template = create(
        address,
        &json!({"templateId": "gold", "timeout": 600}).to_string(),
    )
    .await;
    assert_error(&template, 501, "SANDBOX::API_NOT_SUPPORTED");

    let custom_entrypoint = create(
        address,
        &sdk_body("entrypoint", json!(["python", "app.py"])),
    )
    .await;
    assert_error(&custom_entrypoint, 400, "SANDBOX::API_NOT_SUPPORTED");

    let auth = create(
        address,
        &sdk_body(
            "image",
            json!({"uri": "osb-base", "auth": {"username": "u", "password": "p"}}),
        ),
    )
    .await;
    assert_error(&auth, 400, "SANDBOX::INVALID_PARAMETER");

    assert!(
        core.calls()
            .iter()
            .all(|call| matches!(call, Call::Authenticate(_))),
        "这些都到不了核心：{:?}",
        core.calls()
    );
}

#[tokio::test]
async fn create_says_no_to_unsatisfiable_platforms_limits_and_metadata() {
    let (address, core) = app().await;
    for (field, value, message) in [
        (
            "platform",
            json!({"os": "windows", "arch": "amd64"}),
            "Unsupported platform.os 'windows'. Supported values: ['linux'].",
        ),
        (
            "platform",
            json!({"os": "linux", "arch": "arm64"}),
            "Unsupported platform.arch 'arm64'. Supported values: ['amd64'].",
        ),
    ] {
        let wire = create(address, &sdk_body(field, value)).await;
        let body = assert_error(&wire, 400, "SANDBOX::INVALID_PARAMETER");
        assert_eq!(body["message"], message);
    }
    for (limits, code, message) in [
        (
            json!({"cpu": "fast", "memory": "2Gi"}),
            "SANDBOX::INVALID_PARAMETER",
            "resourceLimits.cpu is not a valid Kubernetes quantity",
        ),
        (
            json!({"cpu": "1", "memory": "2GB"}),
            "SANDBOX::INVALID_PARAMETER",
            "resourceLimits.memory is not a valid Kubernetes quantity",
        ),
        (
            json!({"cpu": "1", "memory": "2Gi", "gpu": "1"}),
            "SANDBOX::API_NOT_SUPPORTED",
            "resourceLimits.gpu is not supported by this platform",
        ),
    ] {
        let wire = create(address, &sdk_body("resourceLimits", limits)).await;
        let body = assert_error(&wire, 400, code);
        assert_eq!(body["message"], message);
    }
    for (metadata, needle) in [
        (
            json!({"opensandbox.io/id": "x"}),
            "uses the reserved prefix 'opensandbox.io/'",
        ),
        (
            json!({"bad key!": "x"}),
            "Metadata key 'bad key!' is invalid",
        ),
        (json!({"team": "值".repeat(64)}), "Metadata value"),
        (
            json!({"team": "has space"}),
            "Metadata value 'has space' is invalid",
        ),
    ] {
        let wire = create(address, &sdk_body("metadata", metadata)).await;
        let body = assert_error(&wire, 400, "SANDBOX::INVALID_METADATA_LABEL");
        assert!(
            body["message"].as_str().unwrap().contains(needle),
            "{}",
            body["message"]
        );
    }
    // 合法的：带前缀的键、空值
    let ok = create(
        address,
        &sdk_body(
            "metadata",
            json!({"example.com/team": "core", "note": "", "a-b_c.d": "1"}),
        ),
    )
    .await;
    assert_eq!(ok.status, 202, "{}", ok.body);
    let calls = core.calls();
    assert!(
        matches!(
            calls.as_slice(),
            [.., Call::Authenticate(_), Call::Create { .. }]
        ),
        "合法请求到最后才碰核心：{} 次调用",
        calls.len()
    );
}

// ---------------------------------------------------------------- 核心错误

#[tokio::test]
async fn errors_from_the_core_keep_their_status_code_and_message() {
    let (address, _) = app().await;
    let missing = call(address, "GET", "/v1/sandboxes/missing", None).await;
    let body = assert_error(&missing, 404, "KUBERNETES::SANDBOX_NOT_FOUND");
    assert_eq!(body["message"], "Sandbox 'missing' not found");

    let late = call(
        address,
        "POST",
        "/v1/sandboxes/late/renew-expiration",
        Some(r#"{"expiresAt":"2023-11-14T22:13:21+08:00"}"#),
    )
    .await;
    let body = assert_error(&late, 400, "DOCKER::INVALID_EXPIRATION");
    assert_eq!(
        body["message"],
        "New expiration time must be in the future."
    );
}

// ---------------------------------------------------------------- get / kill

#[tokio::test]
async fn get_returns_the_sandbox_and_kill_returns_nothing() {
    let (address, core) = app().await;
    let wire = call(address, "GET", "/v1/sandboxes/sbx-a", None).await;
    assert_eq!(wire.status, 200);
    assert_eq!(
        wire.json(),
        json!({
            "id": "sbx-a",
            "image": {"uri": "registry.example/opensandbox-sandbox:v1"},
            "platform": {"os": "linux", "arch": "amd64"},
            "status": {"state": "Running", "lastTransitionAt": "2023-11-14T22:13:21.123456Z"},
            "metadata": {"team": "core"},
            "entrypoint": ["tail", "-f", "/dev/null"],
            "expiresAt": "2023-11-14T22:23:20Z",
            "createdAt": "2023-11-14T22:13:20Z",
        }),
        "image 回的是实际使用的容器镜像（上游同款）"
    );

    let stopping = call(address, "GET", "/v1/sandboxes/stopping", None).await;
    assert_eq!(stopping.json()["status"]["state"], "Stopping");

    let bare = call(address, "GET", "/v1/sandboxes/bare", None).await;
    assert!(bare.json().get("metadata").is_none(), "没有元数据就不出现");
    assert!(
        bare.json().get("expiresAt").is_none(),
        "已撤销的实例没有到期时间"
    );
    assert_eq!(
        bare.json()["status"]["lastTransitionAt"],
        "2023-11-14T22:13:21.123456Z"
    );

    let killed = call(address, "DELETE", "/v1/sandboxes/sbx-a", None).await;
    assert_eq!(killed.status, 204);
    assert_eq!(killed.body, "");
    assert_eq!(
        core.calls(),
        vec![
            Call::Authenticate(KEY.to_string()),
            Call::Get {
                tenant: "tenant-a".to_string(),
                sandbox: "sbx-a".to_string()
            },
            Call::Authenticate(KEY.to_string()),
            Call::Get {
                tenant: "tenant-a".to_string(),
                sandbox: "stopping".to_string()
            },
            Call::Authenticate(KEY.to_string()),
            Call::Get {
                tenant: "tenant-a".to_string(),
                sandbox: "bare".to_string()
            },
            Call::Authenticate(KEY.to_string()),
            Call::Kill {
                tenant: "tenant-a".to_string(),
                sandbox: "sbx-a".to_string()
            },
        ]
    );
}

// ---------------------------------------------------------------- renew

#[tokio::test]
async fn renew_accepts_any_offset_and_answers_in_utc() {
    let (address, core) = app().await;
    // P0 记到的真实请求：本地时区偏移 + 微秒
    let wire = call(
        address,
        "POST",
        "/v1/sandboxes/sbx-6/renew-expiration",
        Some(r#"{"expiresAt":"2026-11-27T23:55:22.701002+08:00"}"#),
    )
    .await;
    assert_eq!(wire.status, 200, "{}", wire.body);
    assert_eq!(
        wire.json(),
        json!({"expiresAt": "2026-11-27T15:55:22.701002Z"})
    );
    match &core.calls()[1] {
        Call::Renew {
            sandbox,
            expires_at,
            ..
        } => {
            assert_eq!(sandbox, "sbx-6");
            assert_eq!(expires_at.to_rfc3339(), "2026-11-27T15:55:22.701002+00:00");
        }
        other => panic!("{other:?}"),
    }

    // 不带偏移的时间按 UTC（pydantic 的做法）
    let naive = call(
        address,
        "POST",
        "/v1/sandboxes/sbx-6/renew-expiration",
        Some(r#"{"expiresAt":"2026-11-27 15:55:22"}"#),
    )
    .await;
    assert_eq!(naive.status, 200, "{}", naive.body);
    assert_eq!(naive.json()["expiresAt"], "2026-11-27T15:55:22Z");
}

#[tokio::test]
async fn renew_validates_its_body_like_upstream() {
    let (address, core) = app().await;
    let missing = call(
        address,
        "POST",
        "/v1/sandboxes/sbx-6/renew-expiration",
        Some("{}"),
    )
    .await;
    assert_eq!(
        detail(&missing),
        vec![("body.expiresAt".to_string(), "Field required".to_string())]
    );
    let extra = call(
        address,
        "POST",
        "/v1/sandboxes/sbx-6/renew-expiration",
        Some(r#"{"expiresAt":"2026-11-27T15:55:22Z","extra":1}"#),
    )
    .await;
    assert_eq!(
        detail(&extra),
        vec![(
            "body.extra".to_string(),
            "Extra inputs are not permitted".to_string()
        )]
    );
    let not_a_time = call(
        address,
        "POST",
        "/v1/sandboxes/sbx-6/renew-expiration",
        Some(r#"{"expiresAt":"tomorrow"}"#),
    )
    .await;
    assert_eq!(detail(&not_a_time)[0].0, "body.expiresAt");
    assert_eq!(not_a_time.status, 422);
    for body in [None, Some("null")] {
        let absent = call(
            address,
            "POST",
            "/v1/sandboxes/sbx-6/renew-expiration",
            body,
        )
        .await;
        assert_eq!(absent.status, 422, "body = {body:?}");
        assert_eq!(
            detail(&absent),
            vec![("body".to_string(), "Field required".to_string())],
            "body = {body:?}"
        );
    }
    assert!(
        core.calls()
            .iter()
            .all(|call| matches!(call, Call::Authenticate(_))),
        "校验失败不碰核心：{:?}",
        core.calls()
    );
}

// ---------------------------------------------------------------- list

#[tokio::test]
async fn list_passes_filters_and_pagination_through_and_echoes_the_page() {
    let (address, core) = app().await;
    let wire = call(address, "GET", "/v1/sandboxes", None).await;
    assert_eq!(wire.status, 200);
    assert_eq!(
        wire.json()["pagination"],
        json!({"page": 1, "pageSize": 20, "totalItems": 3, "totalPages": 2, "hasNextPage": true})
    );
    assert_eq!(
        wire.json()["items"].as_array().map(|items| items.len()),
        Some(2)
    );
    assert_eq!(wire.json()["items"][0]["id"], "sbx-b");
    assert_eq!(wire.json()["items"][1]["status"]["state"], "Pending");
    // 列表项与查询是同一个形状
    for item in wire.json()["items"].as_array().expect("items") {
        assert_eq!(item["platform"], json!({"os": "linux", "arch": "amd64"}));
    }
    match &core.calls()[1] {
        Call::List { tenant, query } => {
            assert_eq!(tenant, "tenant-a");
            assert_eq!(
                query,
                &OpensandboxListQuery {
                    states: Vec::new(),
                    metadata: Vec::new(),
                    page: 1,
                    page_size: 20,
                }
            );
        }
        other => panic!("{other:?}"),
    }

    let filtered = call(
        address,
        "GET",
        "/v1/sandboxes?state=Running&state=Stopping&metadata=team%3Dcore%26env%3Dprod&page=2&pageSize=1",
        None,
    )
    .await;
    assert_eq!(filtered.status, 200, "{}", filtered.body);
    assert_eq!(filtered.json()["pagination"]["hasNextPage"], false);
    match &core.calls()[3] {
        Call::List { query, .. } => {
            assert_eq!(
                query.states,
                vec!["Running".to_string(), "Stopping".to_string()]
            );
            assert_eq!(
                query.metadata,
                vec![
                    ("team".to_string(), "core".to_string()),
                    ("env".to_string(), "prod".to_string())
                ]
            );
            assert_eq!((query.page, query.page_size), (2, 1));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn list_rejects_bad_pagination_and_malformed_metadata_filters() {
    let (address, core) = app().await;
    for (query, loc) in [
        ("page=0", "query.page"),
        ("page=abc", "query.page"),
        ("pageSize=201", "query.pageSize"),
        ("pageSize=0", "query.pageSize"),
    ] {
        let wire = call(address, "GET", &format!("/v1/sandboxes?{query}"), None).await;
        assert_eq!(wire.status, 422, "{query}");
        assert_eq!(detail(&wire)[0].0, loc, "{query}");
    }
    // 标量查询参数重复出现时取最后一个（Starlette 的取法）：前面那个不合法也不看
    let duplicated = call(address, "GET", "/v1/sandboxes?page=abc&page=3", None).await;
    assert_eq!(duplicated.status, 200, "{}", duplicated.body);
    // 这个用例前面已经发过几次被 422 拦下的请求（各记了一次鉴权），所以看最后一次调用
    assert!(matches!(
        core.calls().last(),
        Some(Call::List { query, .. }) if query.page == 3
    ));
    let bad_last = call(address, "GET", "/v1/sandboxes?page=3&page=abc", None).await;
    assert_eq!(bad_last.status, 422);
    assert_eq!(detail(&bad_last)[0].0, "query.page");

    let malformed = call(
        address,
        "GET",
        "/v1/sandboxes?metadata=a%3D1%26broken",
        None,
    )
    .await;
    let body = assert_error(&malformed, 400, "INVALID_METADATA_FORMAT");
    assert_eq!(
        body["message"],
        "Invalid metadata format: bad query field: 'broken'"
    );
}

// ---------------------------------------------------------------- endpoint

#[tokio::test]
async fn endpoint_returns_the_proxy_address_and_its_credential() {
    let (address, core) = app().await;
    // SDK 每次都带 use_server_proxy=false
    let wire = call(
        address,
        "GET",
        "/v1/sandboxes/sbx-0001/endpoints/44772?use_server_proxy=false",
        None,
    )
    .await;
    assert_eq!(wire.status, 200, "{}", wire.body);
    assert_eq!(
        wire.json(),
        json!({
            "endpoint": "rcoder.example:8089/sandboxes/sbx-0001/port/44772",
            "headers": {"OpenSandbox-Secure-Access": "cred-sbx-0001-44772"},
        }),
        "endpoint 不带 scheme：SDK 自己拼 protocol://"
    );
    match &core.calls()[1] {
        Call::Endpoint {
            tenant,
            sandbox,
            port,
        } => {
            assert_eq!(tenant, "tenant-a");
            assert_eq!(sandbox, "sbx-0001");
            assert_eq!(*port, 44772);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn endpoint_rejects_signed_routes_server_proxy_and_bad_ports() {
    let (address, _) = app().await;
    let both = call(
        address,
        "GET",
        "/v1/sandboxes/sbx-1/endpoints/44772?use_server_proxy=true&expires=1800000000",
        None,
    )
    .await;
    let body = assert_error(&both, 400, "SANDBOX::INVALID_PARAMETER");
    assert_eq!(
        body["message"],
        "use_server_proxy cannot be combined with expires; signed endpoints require the gateway route."
    );
    for query in [
        "use_server_proxy=true",
        "use_server_proxy=1",
        "expires=1800000000",
    ] {
        let wire = call(
            address,
            "GET",
            &format!("/v1/sandboxes/sbx-1/endpoints/44772?{query}"),
            None,
        )
        .await;
        assert_error(&wire, 400, "SANDBOX::API_NOT_SUPPORTED");
    }
    let not_a_bool = call(
        address,
        "GET",
        "/v1/sandboxes/sbx-1/endpoints/44772?use_server_proxy=maybe",
        None,
    )
    .await;
    assert_eq!(detail(&not_a_bool)[0].0, "query.use_server_proxy");

    for port in ["0", "65536", "-1", "70000"] {
        let wire = call(
            address,
            "GET",
            &format!("/v1/sandboxes/sbx-1/endpoints/{port}"),
            None,
        )
        .await;
        let body = assert_error(&wire, 400, "DOCKER::INVALID_PORT");
        assert_eq!(body["message"], "Port must be between 1 and 65535.");
    }
    let word = call(address, "GET", "/v1/sandboxes/sbx-1/endpoints/https", None).await;
    assert_eq!(word.status, 422);
    assert_eq!(
        detail(&word),
        vec![(
            "path.port".to_string(),
            "Input should be a valid integer, unable to parse string as an integer".to_string()
        )]
    );
}

// ---------------------------------------------------------------- 其余路径

#[tokio::test]
async fn metrics_events_are_accepted_without_being_read() {
    let (address, core) = app().await;
    let wire = call(
        address,
        "POST",
        "/v1/metrics/events",
        Some(r#"{"eventType":"sandbox.create","createDurationMs":254,"success":true,"sandboxId":"sbx-0001","image":"osb-base"}"#),
    )
    .await;
    assert_eq!(wire.status, 204);
    assert_eq!(wire.body, "");
    // 连不是 JSON 的体也收：事件不落库，没有必要为它报错
    let junk = call(address, "POST", "/v1/metrics/events", Some("not json")).await;
    assert_eq!(junk.status, 204);
    assert!(matches!(
        core.calls().as_slice(),
        [Call::Authenticate(_), Call::Authenticate(_)]
    ));
}

#[tokio::test]
async fn everything_else_under_v1_is_not_supported() {
    let (address, _) = app().await;
    for (method, target) in [
        ("POST", "/v1/sandboxes/sbx-1/pause"),
        ("POST", "/v1/sandboxes/sbx-1/resume"),
        ("POST", "/v1/sandboxes/sbx-1/snapshots"),
        ("PUT", "/v1/sandboxes/sbx-1/networkpolicy"),
        ("GET", "/v1/sandboxes/sbx-1/credential-vault"),
        ("GET", "/v1/sandboxes/sbx-1/diagnostics/inspect"),
        ("GET", "/v1/snapshots"),
    ] {
        let wire = call(address, method, target, None).await;
        let body = assert_error(&wire, 400, "SANDBOX::API_NOT_SUPPORTED");
        assert!(
            body["message"]
                .as_str()
                .unwrap()
                .starts_with(&format!("{method} {target}")),
            "{}",
            body["message"]
        );
    }
    // 模板一族是 fsb 的接口，这里没有等价物：501
    for (method, target) in [
        ("GET", "/v1/templates"),
        ("GET", "/v1/templates/t-1"),
        ("POST", "/v1/templates"),
    ] {
        let wire = call(address, method, target, None).await;
        assert_error(&wire, 501, "SANDBOX::API_NOT_SUPPORTED");
    }
    let elsewhere = call(address, "GET", "/healthz", None).await;
    assert_error(&elsewhere, 404, "NOT_FOUND");

    // GET 路由自动带 HEAD（Starlette 的行为）
    let head = call(address, "HEAD", "/v1/sandboxes", None).await;
    assert_eq!(head.status, 200, "{}", head.body);
}

/// 上游的 `/openapi.json` 免鉴权；文档只列真正支持的路由。
#[tokio::test]
async fn the_openapi_document_is_served_without_authentication() {
    let (address, core) = app().await;
    let wire = request(address, "GET", "/openapi.json", &[], None).await;
    assert_eq!(
        wire.status,
        200,
        "{}",
        &wire.body[..80.min(wire.body.len())]
    );
    let document = wire.json();
    assert_eq!(document["openapi"], "3.1.0");
    let paths = document["paths"].as_object().expect("paths");
    for path in [
        "/v1/sandboxes",
        "/v1/sandboxes/{sandbox_id}",
        "/v1/sandboxes/{sandbox_id}/renew-expiration",
        "/v1/sandboxes/{sandbox_id}/endpoints/{port}",
        "/v1/metrics/events",
    ] {
        assert!(paths.contains_key(path), "{path} missing");
    }
    assert!(!paths.contains_key("/v1/sandboxes/{sandbox_id}/pause"));
    assert!(!paths.contains_key("/v1/snapshots"));
    // 文档免鉴权对外提供：不带 workspace 作者的个人姓名与邮箱
    assert!(
        document["info"].get("contact").is_none(),
        "{}",
        document["info"]
    );
    assert!(core.calls().is_empty(), "取文档不碰核心");
}

/// 上游的 `/health` 免鉴权：存活探针，不做任何检查。
#[tokio::test]
async fn health_answers_without_authentication_and_without_touching_the_core() {
    let (address, core) = app().await;
    for headers in [vec![], vec![("OPEN-SANDBOX-API-KEY", "definitely-wrong")]] {
        let wire = request(address, "GET", "/health", &headers, None).await;
        assert_eq!(wire.status, 200, "{}", wire.body);
        assert_eq!(wire.header("content-type"), Some("application/json"));
        assert_eq!(
            wire.json(),
            json!({"status": "healthy"}),
            "应答体只有 status 一个字段"
        );
    }
    // GET 路由自动带 HEAD（Starlette 的行为）
    let head = request(address, "HEAD", "/health", &[], None).await;
    assert_eq!(head.status, 200, "{}", head.body);
    assert!(head.body.is_empty(), "HEAD 没有应答体");
    // 其余免鉴权之外的路径照旧要 key
    let version = request(address, "GET", "/version", &[], None).await;
    assert_error(&version, 401, "MISSING_API_KEY");
    assert!(core.calls().is_empty(), "探活不碰核心");
}

#[tokio::test]
async fn a_request_id_is_echoed_back() {
    let (address, _) = app().await;
    let wire = request(
        address,
        "GET",
        "/v1/sandboxes",
        &[("OPEN-SANDBOX-API-KEY", KEY), ("X-Request-ID", "req-42")],
        None,
    )
    .await;
    assert_eq!(wire.header("x-request-id"), Some("req-42"));
    let anonymous = call(address, "GET", "/v1/sandboxes", None).await;
    assert!(anonymous.header("x-request-id").is_none(), "没带就不造一个");
}
