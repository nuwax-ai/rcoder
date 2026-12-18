//! `PATCH /v1/sandboxes/{id}/metadata` 的契约：RFC 7396 合并补丁的解码与校验。
//!
//! 形状对照上游 rc.4 的 `api/lifecycle.py` + `services/sandbox_service.py`
//! （`_validate_metadata_patch`、`_apply_metadata_patch`），校验错误的形状对照真实 FastAPI。

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::middleware::from_fn_with_state;
use common::{Call, FakeCore, KEY, Wire, request, serve};
use sandbox_opensandbox::{OpensandboxCore, OpensandboxDeps, data_plane_guard, routes};
use serde_json::json;

type Address = std::net::SocketAddr;
const TARGET: &str = "/v1/sandboxes/sbx-1/metadata";

async fn app() -> (Address, Arc<FakeCore>) {
    let core = Arc::new(FakeCore::new());
    let deps = OpensandboxDeps::new(OpensandboxCore::new(core.clone()));
    let router: Router = routes(deps.clone()).layer(from_fn_with_state(deps, data_plane_guard));
    let address = serve(router).await;
    (address, core)
}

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

fn patch_of(call: &Call) -> &BTreeMap<String, Option<String>> {
    let Call::PatchMetadata { patch, .. } = call else {
        panic!("{call:?}")
    };
    patch
}

#[tokio::test]
async fn the_patch_reaches_the_core_with_nulls_kept_and_the_whole_sandbox_comes_back() {
    let (address, core) = app().await;
    let wire = call(
        address,
        "PATCH",
        TARGET,
        Some(r#"{"project":"new","team":null,"env":"production"}"#),
    )
    .await;
    assert_eq!(wire.status, 200, "{}", wire.body);
    // 响应是完整的 Sandbox（与 GET 同一个形状），不是只有 metadata
    assert_eq!(
        wire.json(),
        json!({
            "id": "sbx-1",
            "image": {"uri": "registry.example/opensandbox-sandbox:v1"},
            "platform": {"os": "linux", "arch": "amd64"},
            "status": {"state": "Running", "lastTransitionAt": "2023-11-14T22:13:21.123456Z"},
            "metadata": {"project": "new", "env": "production"},
            "entrypoint": ["tail", "-f", "/dev/null"],
            "expiresAt": "2023-11-14T22:23:20Z",
            "createdAt": "2023-11-14T22:13:20Z",
        })
    );
    assert_eq!(
        core.calls(),
        vec![
            Call::Authenticate(KEY.to_string()),
            Call::PatchMetadata {
                tenant: "tenant-a".to_string(),
                sandbox: "sbx-1".to_string(),
                patch: [
                    ("env".to_string(), Some("production".to_string())),
                    ("project".to_string(), Some("new".to_string())),
                    ("team".to_string(), None),
                ]
                .into_iter()
                .collect(),
            },
        ]
    );
}

/// 空补丁与"删一个不存在的键"都是合法请求：合不合并得动由核心判断。
#[tokio::test]
async fn an_empty_patch_and_deleting_an_absent_key_are_passed_through() {
    let (address, core) = app().await;
    for (body, expected) in [
        ("{}", vec![]),
        (r#"{"nope":null}"#, vec![("nope".to_string(), None)]),
    ] {
        let wire = call(address, "PATCH", TARGET, Some(body)).await;
        assert_eq!(wire.status, 200, "{body}: {}", wire.body);
        assert_eq!(
            patch_of(core.calls().last().expect("recorded")),
            &expected.into_iter().collect()
        );
    }
}

#[tokio::test]
async fn schema_problems_look_like_fastapi() {
    let (address, core) = app().await;
    // 必填的请求体没带，或就是 null
    for body in [None, Some("null")] {
        let wire = call(address, "PATCH", TARGET, body).await;
        assert_eq!(wire.status, 422, "body = {body:?}");
        assert_eq!(
            detail(&wire),
            vec![(
                "body".to_string(),
                "missing".to_string(),
                "Field required".to_string()
            )]
        );
    }
    // 不是 JSON
    let broken = call(address, "PATCH", TARGET, Some("{not json")).await;
    assert_eq!(detail(&broken)[0].1, "json_invalid");
    // 不是对象
    for body in ["[1, 2]", "\"abc\"", "7"] {
        let wire = call(address, "PATCH", TARGET, Some(body)).await;
        assert_eq!(wire.status, 422, "{body}");
        assert_eq!(
            detail(&wire),
            vec![(
                "body".to_string(),
                "dict_type".to_string(),
                "Input should be a valid dictionary".to_string()
            )],
            "{body}"
        );
    }
    // 值不是字符串也不是 null：一次报全，指到具体的键
    let typed = call(
        address,
        "PATCH",
        TARGET,
        Some(r#"{"ok":"fine","count":3,"flag":true,"list":[],"map":{}}"#),
    )
    .await;
    assert_eq!(typed.status, 422);
    assert_eq!(
        detail(&typed),
        [
            (
                "body.count",
                "string_type",
                "Input should be a valid string"
            ),
            ("body.flag", "string_type", "Input should be a valid string"),
            ("body.list", "string_type", "Input should be a valid string"),
            ("body.map", "string_type", "Input should be a valid string"),
        ]
        .into_iter()
        .map(|(loc, kind, msg)| (loc.to_string(), kind.to_string(), msg.to_string()))
        .collect::<Vec<_>>()
    );
    assert!(
        core.calls()
            .iter()
            .all(|call| matches!(call, Call::Authenticate(_))),
        "语法问题不碰核心：{:?}",
        core.calls()
    );
}

/// 保留前缀之下的键带了就拒——值为 null（删除）也一样；报错里点出那个键。
#[tokio::test]
async fn reserved_keys_are_rejected_even_as_deletions() {
    let (address, core) = app().await;
    for (body, key) in [
        (r#"{"opensandbox.io/id":"mine"}"#, "opensandbox.io/id"),
        (
            r#"{"team":"x","opensandbox.io/custom-key":null}"#,
            "opensandbox.io/custom-key",
        ),
    ] {
        let wire = call(address, "PATCH", TARGET, Some(body)).await;
        assert_eq!(wire.status, 400, "{body}");
        assert_eq!(
            wire.json(),
            json!({
                "code": "SANDBOX::INVALID_METADATA_LABEL",
                "message": format!("Metadata key '{key}' is reserved (system-managed label prefix)."),
            })
        );
    }
    assert_eq!(core.calls().len(), 2, "每个请求只走到鉴权");
}

/// 只校验要写入的值：null 的不看字符集；要写入的键值沿用 create 的那套规则与文案。
#[tokio::test]
async fn only_the_written_values_are_validated_with_the_create_messages() {
    let (address, core) = app().await;
    // 删除一个名字本来就不合法的键：放行
    let deletion = call(address, "PATCH", TARGET, Some(r#"{"Invalid Key!":null}"#)).await;
    assert_eq!(deletion.status, 200, "{}", deletion.body);

    let (value, key) = (r#"{"app":"web\n"}"#, r#"{"bad key":"v"}"#);
    let wire = call(address, "PATCH", TARGET, Some(value)).await;
    assert_eq!(wire.status, 400);
    assert_eq!(
        wire.json()["message"],
        "Metadata value 'web\n' is invalid: must be 63 characters or less, start/end with an \
         alphanumeric character, and contain only alphanumeric, '-', '_', or '.' characters."
    );
    let wire = call(address, "PATCH", TARGET, Some(key)).await;
    assert_eq!(wire.status, 400);
    assert_eq!(
        wire.json()["message"],
        "Metadata key 'bad key' is invalid: must be either a name or a DNS-subdomain prefix and \
         name separated by /, where the name is up to 63 characters and matches \
         [A-Za-z0-9]([-A-Za-z0-9_.]*[A-Za-z0-9])?, and the optional prefix is a valid DNS \
         subdomain up to 253 characters."
    );
    // 只有那次删除到了核心；两个 400 停在鉴权之后
    assert_eq!(
        core.calls()
            .iter()
            .map(|call| match call {
                Call::Authenticate(_) => "auth",
                Call::PatchMetadata { .. } => "patch",
                other => panic!("{other:?}"),
            })
            .collect::<Vec<_>>(),
        ["auth", "patch", "auth", "auth"]
    );
}

#[tokio::test]
async fn core_decisions_keep_their_status_code_and_message() {
    let (address, core) = app().await;
    let stopping = call(
        address,
        "PATCH",
        "/v1/sandboxes/stopping/metadata",
        Some("{}"),
    )
    .await;
    assert_eq!(stopping.status, 409);
    assert_eq!(stopping.json()["code"], "KUBERNETES::INVALID_STATE");
    assert_eq!(
        stopping.json()["message"],
        "Sandbox 'stopping' is not running"
    );

    let missing = call(
        address,
        "PATCH",
        "/v1/sandboxes/missing/metadata",
        Some("{}"),
    )
    .await;
    assert_eq!(missing.status, 404);
    assert_eq!(missing.json()["code"], "KUBERNETES::SANDBOX_NOT_FOUND");
    assert_eq!(missing.json()["message"], "Sandbox 'missing' not found");
    assert!(matches!(
        core.calls().last(),
        Some(Call::PatchMetadata { sandbox, .. }) if sandbox == "missing"
    ));
}

#[tokio::test]
async fn the_api_key_is_checked_first() {
    let (address, core) = app().await;
    let absent = request(address, "PATCH", TARGET, &[], Some("{}")).await;
    assert_eq!(absent.status, 401);
    assert_eq!(absent.json()["code"], "MISSING_API_KEY");

    let wrong = request(
        address,
        "PATCH",
        TARGET,
        &[("OPEN-SANDBOX-API-KEY", "not-the-key")],
        Some(r#"{"opensandbox.io/id":"x"}"#),
    )
    .await;
    assert_eq!(wrong.status, 401);
    assert_eq!(wrong.json()["code"], "INVALID_API_KEY");
    // 请求体的 400 不抢在鉴权前面；缺头的那个请求连核心都没碰到
    assert_eq!(
        core.calls(),
        vec![Call::Authenticate("not-the-key".to_string())]
    );
}
