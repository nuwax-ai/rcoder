//! OpenAPI 聚合文档守卫测试（从 router_docs.rs 内联模块拆出）。

#[test]
fn computer_owner_conflict_is_documented_on_both_registration_entry_points() {
    let document = serde_json::to_value(primary_document()).unwrap();
    for path in ["/computer/chat", "/computer/pod/ensure"] {
        let response = &document["paths"][path]["post"]["responses"]["409"];
        let description = response["description"].as_str().expect("409 response");
        assert!(
            description.contains("ERR_COMPUTER_OWNER_CONFLICT"),
            "{path}"
        );
        assert!(description.contains("retryable=false"), "{path}");
        assert!(!response["content"]["application/json"]["schema"].is_null());
    }
}

#[test]
fn workspace_runtime_diagnostic_schema_survives_formal_document_merges() {
    for (label, document) in [
        ("primary", primary_document()),
        ("file-server", file_server_document()),
    ] {
        let value = serde_json::to_value(document).expect("formal merged OpenAPI");
        let schemas = &value["components"]["schemas"];
        let diagnostic = &schemas["ErrorDetail"]["properties"];
        for field in ["reason_code", "stage", "detail", "hint", "retryable"] {
            assert!(
                !diagnostic[field].is_null(),
                "{label}: shared diagnostic {field}"
            );
        }
        assert!(
            diagnostic["requestId"].is_null(),
            "file body must not replace shared ErrorDetail"
        );
        if label == "primary" {
            // 主文档只选择性合入 UserApp 域，普通 project 文件错误包装不在此。
            // 检查真实 HttpResult 的共享诊断引用仍指向上面验证的 schema。
            let envelopes = schemas
                .as_object()
                .expect("primary schemas")
                .iter()
                .filter(|(name, _)| name.starts_with("HttpResult"))
                .collect::<Vec<_>>();
            assert!(
                !envelopes.is_empty(),
                "primary must document actual HttpResult envelopes"
            );
            for (name, envelope) in envelopes {
                let detail =
                    serde_json::to_string(&envelope["properties"]["error_detail"]).unwrap();
                assert!(
                    detail.contains("#/components/schemas/ErrorDetail"),
                    "primary {name}: shared diagnostic reference {detail}"
                );
            }
            continue;
        }
        let file_error = &schemas["FileServerErrorBody"]["properties"];
        for field in ["type", "message", "timestamp", "requestId"] {
            assert!(
                !file_error[field].is_null(),
                "{label}: file wrapper {field}; actual_schema={}; schema_keys={:?}",
                schemas["FileServerErrorBody"],
                schemas
                    .as_object()
                    .expect("component schemas")
                    .keys()
                    .collect::<Vec<_>>()
            );
        }
        assert!(file_error["reason_code"].is_null());
        let envelope = &schemas["ErrorResponse"]["properties"];
        assert_eq!(
            envelope["error"]["$ref"],
            "#/components/schemas/FileServerErrorBody"
        );
        let detail = serde_json::to_string(&envelope["error_detail"]).unwrap();
        assert!(
            detail.contains("#/components/schemas/ErrorDetail"),
            "{label}: {detail}"
        );
        for field in ["operation_id", "blocker", "tid"] {
            assert!(!envelope[field].is_null(), "{label}: missing {field}");
        }
        let responses = &value["paths"]["/api/project/create-project"]["post"]["responses"];
        for status in ["409", "500", "503", "504"] {
            assert!(
                !responses[status].is_null(),
                "create-project must document {status}"
            );
        }
    }
}

use super::*;
use axum::Router;

#[test]
fn operation_in_progress_data_is_registered_in_actual_http_result_schema() {
    let value = serde_json::to_value(primary_document()).unwrap();
    let schemas = &value["components"]["schemas"];
    let properties = &schemas["OperationInProgressData"]["properties"];
    for field in [
        "holder_operation_id",
        "holder_kind",
        "holder_traffic_wake",
        "holder_state",
        "holder_step",
        "retryable",
        "retry_after_seconds",
    ] {
        assert!(
            !properties[field].is_null(),
            "missing typed conflict field: {field}"
        );
    }
    let restart = &value["paths"]["/api/v1/userapp/{app_id}/restart"]["post"]["responses"]["200"];
    let reference = restart["content"]["application/json"]["schema"]["$ref"]
        .as_str()
        .expect("restart uses actual HttpResult schema");
    let name = reference.strip_prefix("#/components/schemas/").unwrap();
    let data = &schemas[name]["properties"]["data"];
    let body = serde_json::to_string(data).unwrap();
    if body.contains("OperationInProgressData") {
        return;
    }
    // Generic alternatives are registered as a named ApiBody component.
    let alternatives = schemas
        .as_object()
        .unwrap()
        .iter()
        .filter(|(name, _)| name.starts_with("ApiBody"))
        .filter(|(name, _)| body.contains(name.as_str()))
        .map(|(_, schema)| serde_json::to_string(schema).unwrap())
        .collect::<Vec<_>>();
    assert!(
        alternatives
            .iter()
            .any(|schema| schema.contains("OperationInProgressData") && schema.contains("anyOf")),
        "actual restart data must expose business/conflict alternatives: {body}; {alternatives:?}"
    );
}

#[test]
fn opaque_http_result_data_schema_keeps_nonexclusive_holder_alternatives() {
    let value = serde_json::to_value(primary_document()).unwrap();
    let schemas = value["components"]["schemas"].as_object().unwrap();
    let opaque = schemas
        .get("ApiBody_Value")
        .expect("actual Value envelopes register their generic data schema");
    assert!(opaque.get("oneOf").is_none());
    let alternatives = opaque["anyOf"]
        .as_array()
        .expect("opaque business data overlaps holder objects");
    assert_eq!(alternatives.len(), 2);
    assert!(
        alternatives
            .iter()
            .any(|schema| schema["$ref"] == "#/components/schemas/OperationInProgressData")
    );
    let opaque_envelopes = schemas
        .iter()
        .filter(|(name, schema)| {
            name.starts_with("HttpResult")
                && serde_json::to_string(&schema["properties"]["data"])
                    .unwrap()
                    .contains("#/components/schemas/ApiBody_Value")
        })
        .count();
    assert!(
        opaque_envelopes > 0,
        "must inspect actual HttpResult<Value> components"
    );
    assert!(schemas.contains_key("OperationInProgressData"));
}

#[test]
fn computer_progress_and_vnc_documents_match_their_service_routes() {
    let document = primary_document();
    let progress = "/computer/progress/{session_id}";
    assert!(document.paths.paths[progress].get.is_some());
    assert!(
        !document
            .paths
            .paths
            .contains_key("/computer/agent/progress/{session_id}")
    );
    // Check the registered Axum route, not just another copy of the annotation.
    let routes = include_str!("../router/computer.rs");
    assert!(routes.contains(&format!("\"{progress}\"")));
    assert!(!routes.contains("\"/computer/vnc/"));
    assert!(routes.contains("\"/computer/desktop-proxy/{user_id}/{project_id}/{*path}\""));
    let proxy = rcoder_proxy::router::create_router().unwrap();
    for suffix in ["vnc.html", "websockify"] {
        let path = format!("/computer/vnc/user/project/{suffix}");
        assert_eq!(
            *proxy.at(&path).unwrap().value,
            rcoder_proxy::router::RouteType::VncProxy
        );
    }
    let vnc = &document.paths.paths["/computer/vnc/{user_id}/{project_id}/{*path}"];
    assert!(
        vnc.get
            .as_ref()
            .unwrap()
            .description
            .as_deref()
            .unwrap()
            .contains("Pingora")
    );
}

/// These generated parameters and request bodies are inline. Fail explicitly
/// if that contract changes instead of silently skipping a referenced object.
fn inline<T>(value: &utoipa::openapi::RefOr<T>) -> &T {
    match value {
        utoipa::openapi::RefOr::T(value) => value,
        utoipa::openapi::RefOr::Ref(reference) => {
            panic!(
                "expected an inline OpenAPI object, got {}",
                reference.ref_location
            )
        }
    }
}

fn operations_of(
    item: &utoipa::openapi::PathItem,
) -> Vec<(&'static str, &utoipa::openapi::path::Operation)> {
    fn push<'a>(
        ops: &mut Vec<(&'static str, &'a utoipa::openapi::path::Operation)>,
        method: &'static str,
        op: &'a Option<utoipa::openapi::path::Operation>,
    ) {
        if let Some(op) = op {
            ops.push((method, op));
        }
    }
    let mut ops = Vec::new();
    push(&mut ops, "get", &item.get);
    push(&mut ops, "post", &item.post);
    push(&mut ops, "put", &item.put);
    push(&mut ops, "delete", &item.delete);
    push(&mut ops, "options", &item.options);
    push(&mut ops, "head", &item.head);
    push(&mut ops, "patch", &item.patch);
    push(&mut ops, "trace", &item.trace);
    ops
}

fn assert_summaries_ui_concise(doc_name: &str, document: &utoipa::openapi::OpenApi) {
    const METHODS: [&str; 8] = [
        "GET", "POST", "PUT", "DELETE", "PATCH", "OPTIONS", "HEAD", "TRACE",
    ];
    let mut checked = 0usize;
    for (path, item) in &document.paths.paths {
        for (method, op) in operations_of(item) {
            let Some(summary) = op.summary.as_deref().filter(|s| !s.trim().is_empty()) else {
                panic!(
                    "{doc_name} {method} {path}: summary 缺失（doc comment 首段或显式 summary= 必填）"
                );
            };
            assert!(
                !summary.contains('\n'),
                "{doc_name} {method} {path}: summary 须为单行（多行内容移到空行后的详细段）"
            );
            assert!(
                summary.chars().count() <= 50,
                "{doc_name} {method} {path}: summary 过长（>50 字符），详细内容移入 description: {summary}"
            );
            let method_prefixed =
                summary.starts_with('`') && METHODS.iter().any(|m| summary[1..].starts_with(m));
            assert!(
                !method_prefixed,
                "{doc_name} {method} {path}: summary 不得带方法/路径前缀（UI 已单独显示）: {summary}"
            );
            checked += 1;
        }
    }
    assert!(
        checked >= 60,
        "{doc_name}: sanity 下限未达（至少遍历 60 个 operation，实际 {checked}）"
    );
}

/// 两份对外文档的 operation summary 适配文档 UI（Scalar 左侧菜单与详情区
/// 标题显示它）：非空、单行、≤50 字符、无方法/路径前缀。utoipa 取 doc
/// comment 首段为 summary——首段写长文/带 `` `POST /api/...`` 前缀在此报红。
#[test]
fn operation_summaries_are_ui_concise() {
    assert_summaries_ui_concise("primary", &primary_document());
    assert_summaries_ui_concise("file-server", &file_server_document());
}

#[test]
fn userapp_readiness_documents_dbx_route_and_required_query() {
    let document = serde_json::to_value(primary_document()).expect("OpenAPI document");
    for path in [
        "/api/v1/userapp/{app_id}/{app_stage}/readiness",
        "/api/v1/userapp/{app_id}/{app_stage}/dbx/readiness",
    ] {
        let get = &document["paths"][path]["get"];
        let parameters = get["parameters"].as_array().expect("GET query parameters");
        assert!(
            parameters.iter().any(|parameter| {
                parameter["name"] == "user_id"
                    && parameter["in"] == "query"
                    && parameter["required"] == true
            }),
            "{path}: user_id is required by the HTTP extractor"
        );
        let schema = &get["responses"]["200"]["content"]["application/json"]["schema"];
        assert!(!schema.is_null(), "{path}: missing response schema");
    }
    let schemas = &document["components"]["schemas"];
    let properties = &schemas["DbxReadinessResponse"]["properties"];
    for field in ["ready", "status", "reason_code", "message"] {
        assert!(
            !properties[field].is_null(),
            "DBX response must document {field}"
        );
    }
}

fn sole_tag(
    doc_name: &str,
    document: &utoipa::openapi::OpenApi,
    path: &str,
    method: &str,
) -> String {
    let item = document
        .paths
        .paths
        .get(path)
        .unwrap_or_else(|| panic!("{doc_name}: path {path} 不在文档中"));
    let (_, op) = operations_of(item)
        .into_iter()
        .find(|(m, _)| *m == method)
        .unwrap_or_else(|| panic!("{doc_name}: {path} 无 {method} operation"));
    let mut tags = op.tags.clone().unwrap_or_default();
    assert_eq!(
        tags.len(),
        1,
        "{doc_name} {method} {path}: 期望单 tag，实际 {tags:?}"
    );
    tags.remove(0)
}

/// 主文档按环境维度分组：Userapp 十三个子类 tag（dev 专属 → prod 专属 →
/// 双态 → 访问入口）声明齐全且顺序最前（UI 分组顺序 = tags 声明顺序）、
/// legacy tag（应用管理/应用日志/Computer Agent）全文清零、Userapp 系
/// operation 计数下限、分域锚点逐一断言。
#[test]
fn primary_document_groups_userapp_by_business_domain() {
    let document = primary_document();
    let tag_names: Vec<&str> = document
        .tags
        .iter()
        .flatten()
        .map(|t| t.name.as_str())
        .collect();
    let userapp_tags = [
        "Userapp · dev · 构建任务",
        "Userapp · dev · 工作区与工具链",
        "Userapp · dev · 进程管理",
        "Userapp · dev · 终端工具",
        "Userapp · prod · 部署与启停",
        "Userapp · prod · 应用查询",
        "Userapp · prod · 终端工具",
        "Userapp · 双态 · 文件与存储",
        "Userapp · 双态 · 日志",
        "Userapp · 双态 · 数据库",
        "Userapp · 双态 · 生命周期",
        "Userapp · 访问入口",
    ];
    let mut prev: Option<usize> = None;
    for tag in userapp_tags {
        let pos = tag_names
            .iter()
            .position(|n| *n == tag)
            .unwrap_or_else(|| panic!("tags 声明缺失: {tag}"));
        if let Some(prev_pos) = prev {
            assert!(
                pos > prev_pos,
                "tags 声明顺序异常: {tag}（pos={pos} prev={prev_pos}）"
            );
        }
        prev = Some(pos);
    }
    assert!(
        tag_names.first().is_some_and(|n| n.starts_with("Userapp")),
        "Userapp 子类必须排在 tags 声明最前"
    );
    // 环境维度重组前的旧功能面 tag 视同 legacy：声明与 operation 双清零
    let legacy_tags = [
        "应用管理",
        "应用日志",
        "Computer Agent",
        "Userapp · 生命周期",
        "Userapp · 日志",
        "Userapp · 文件与存储",
        "Userapp · 数据库",
        "Userapp · 终端与代理",
        "Userapp · 开发与构建",
        "Userapp · 生产运维",
    ];
    for legacy in legacy_tags {
        assert!(
            !tag_names.contains(&legacy),
            "legacy tag 声明残留: {legacy}"
        );
    }

    let mut userapp_ops = 0usize;
    for (path, item) in &document.paths.paths {
        for (method, op) in operations_of(item) {
            for tag in op.tags.iter().flatten() {
                let tag = tag.as_str();
                assert!(
                    !legacy_tags.contains(&tag),
                    "{method} {path}: legacy tag 残留: {tag}"
                );
                if tag.starts_with("Userapp") {
                    userapp_ops += 1;
                }
            }
        }
    }
    // 口径（环境维度 tag 重组后同前）：内部剔除 21 条后实测 Userapp 系 op
    // 总数=50（dev/logs、tasks/{id}/logs 先后下线各 -1；pgweb 代理文档随 pgweb 退役 -1；
    // align-credentials 独立接口下线再 -1——对齐能力内嵌 start 部署链），
    // 下限防漂移不设满额
    assert!(
        userapp_ops >= 50,
        "Userapp 系 operation 计数下限（50）未达: {userapp_ops}"
    );

    let tag_of = |path: &str, method: &str| sole_tag("primary", &document, path, method);
    // 环境维度锚点：dev 专属 / prod 专属 / 双态 / 访问入口 各至少一条
    assert_eq!(
        tag_of("/api/v1/userapp/build", "post"),
        "Userapp · dev · 构建任务"
    );
    assert_eq!(
        tag_of("/api/v1/userapp/static/{app_id}", "get"),
        "Userapp · dev · 构建任务"
    );
    assert_eq!(
        tag_of("/api/v1/userapp/dev/stop", "post"),
        "Userapp · dev · 进程管理"
    );
    assert_eq!(
        tag_of("/api/v1/userapp/{app_id}/start", "post"),
        "Userapp · prod · 部署与启停"
    );
    assert_eq!(
        tag_of("/api/v1/userapp/{app_id}/stop", "post"),
        "Userapp · prod · 部署与启停"
    );
    assert_eq!(
        tag_of("/api/v1/userapp/{app_id}/{app_stage}/storage", "get"),
        "Userapp · 双态 · 文件与存储"
    );
    assert_eq!(
        tag_of("/api/v1/userapp/{app_id}/{app_stage}/logs/stream", "post"),
        "Userapp · 双态 · 日志"
    );
    assert_eq!(
        tag_of("/api/v1/userapp/db/{app_stage}/reset-password", "post"),
        "Userapp · 双态 · 数据库"
    );
    assert_eq!(
        tag_of("/api/v1/userapp/{app_id}/{app_stage}/health", "get"),
        "Userapp · 双态 · 生命周期"
    );
    assert_eq!(
        tag_of(
            "/api/v1/userapp/proxy/app/dev/{user_id}/{app_id}/{*path}",
            "get"
        ),
        "Userapp · 访问入口"
    );
    assert_eq!(
        tag_of(
            "/api/v1/userapp/proxy/ttyd/dev/{user_id}/{app_id}/{*path}",
            "get"
        ),
        "Userapp · dev · 终端工具"
    );
    assert_eq!(tag_of("/userapp/routes", "get"), "Userapp · 访问入口");
    assert_eq!(
        tag_of("/computer/db/{user_id}/reset-password", "post"),
        "computer"
    );
}

/// UserApp 接口必须显式携带 app_id；允许恢复请求将原输入放在必填
/// original 对象内。不要求已退役的 user_id，也不把任意可选嵌套字段当作身份。
#[test]
fn userapp_params_app_id_visible() {
    let document = primary_document();
    let schemas = &document.components.as_ref().map(|c| c.schemas.clone());
    /// 列表跨 app 查询类没有单 app 归属。
    const APP_ID_EXEMPT: [&str; 3] = [
        "/api/v1/userapp/query",
        "/api/v1/userapp/runtime",
        "/api/v1/userapp/storage/{app_stage}/query",
    ];
    let mut checked = 0usize;
    for (path, item) in &document.paths.paths {
        if !path.starts_with("/api/v1/userapp") {
            continue;
        }
        for (method, op) in operations_of(item) {
            let params = op.parameters.iter().flatten().map(inline);
            let mut has_app_id =
                APP_ID_EXEMPT.contains(&path.as_str()) || path.contains("{app_id}");
            for p in params {
                // 15 族镜像接口的 camelCase（appId）是永久 TS 契约——
                // 参数名双词表兼容（容器侧 IntoParams serde rename_all camelCase）
                if p.name == "app_id" || p.name == "appId" {
                    has_app_id = true;
                }
            }
            // request body schema 属性兜底（$ref 解引用）
            if !has_app_id {
                let body_ref = op
                    .request_body
                    .as_ref()
                    .map(inline)
                    .and_then(|rb| rb.content.values().next())
                    .map(inline)
                    .and_then(|c| c.schema.as_ref())
                    .and_then(|s| match s {
                        utoipa::openapi::RefOr::Ref(r) => Some(r.clone()),
                        _ => None,
                    });
                if let Some(r) = body_ref
                    && let Some(schemas) = schemas
                    && let Some(utoipa::openapi::RefOr::T(utoipa::openapi::schema::Schema::Object(
                        obj,
                    ))) = schemas.get(&r.ref_location.replace("#/components/schemas/", ""))
                {
                    for k in obj.properties.keys() {
                        if k == "app_id" || k == "appId" {
                            has_app_id = true;
                        }
                    }
                }
            }
            if !has_app_id
                && let Some(schema) = op
                    .request_body
                    .as_ref()
                    .map(inline)
                    .and_then(|body| body.content.values().next())
                    .map(inline)
                    .and_then(|content| content.schema.as_ref())
            {
                fn nested_required_app_id(
                    schema: &serde_json::Value,
                    schemas: &serde_json::Value,
                    depth: usize,
                ) -> bool {
                    if depth == 0 {
                        return false;
                    }
                    if let Some(reference) = schema.get("$ref").and_then(|value| value.as_str()) {
                        return reference
                            .strip_prefix("#/components/schemas/")
                            .and_then(|name| schemas.get(name))
                            .is_some_and(|schema| {
                                nested_required_app_id(schema, schemas, depth - 1)
                            });
                    }
                    schema
                        .get("required")
                        .and_then(|value| value.as_array())
                        .is_some_and(|required| {
                            required.iter().filter_map(|key| key.as_str()).any(|key| {
                                schema
                                    .get("properties")
                                    .and_then(|props| props.get(key))
                                    .is_some_and(|child| {
                                        key == "app_id"
                                            || key == "appId"
                                            || nested_required_app_id(child, schemas, depth - 1)
                                    })
                            })
                        })
                }
                has_app_id = nested_required_app_id(
                    &serde_json::to_value(schema).unwrap(),
                    &serde_json::to_value(schemas).unwrap(),
                    8,
                );
            }
            assert!(
                has_app_id,
                "{method} {path}: 缺 app_id 入参（path/query/body 任一位置）——用户铁律：userApp 接口必须携带"
            );
            checked += 1;
        }
    }
    // 本守卫口径 = 主文档 /api/v1/userapp 前缀 op（tag 口径 51 含部分内部面差异，
    // 此处用本面实测全量 40 作下限——接口只增不减；dev/logs、tasks/{id}/logs 先后下线，
    // align-credentials 独立接口下线——对齐能力内嵌 start 部署链）
    assert!(
        checked >= 40,
        "Userapp 系 operation 计数下限（40）未达: {checked}"
    );
}

/// 环境维度防回归：Userapp 系 operation 的 tag 必须带环境段（dev/prod/双态
/// 三选一）或属于「访问入口」——今后新增接口随手写无环境维度的 tag 即红，
/// 保证 Scalar 分组永远可按 dev 专属 / prod 专属 / 双态辨识。
#[test]
fn userapp_tags_carry_environment_dimension() {
    let document = primary_document();
    let mut userapp_ops = 0usize;
    for (path, item) in &document.paths.paths {
        for (method, op) in operations_of(item) {
            for tag in op.tags.iter().flatten() {
                let tag = tag.as_str();
                if !tag.starts_with("Userapp") {
                    continue;
                }
                userapp_ops += 1;
                let well_formed = tag.starts_with("Userapp · dev · ")
                    || tag.starts_with("Userapp · prod · ")
                    || tag.starts_with("Userapp · 双态 · ")
                    || tag == "Userapp · 访问入口";
                assert!(
                    well_formed,
                    "{method} {path}: Userapp tag 缺环境维度（须为 \
                     `Userapp · dev|prod|双态 · 功能` 或 `Userapp · 访问入口`）: {tag}"
                );
            }
        }
    }
    assert!(
        userapp_ops >= 50,
        "Userapp 系 operation 计数下限（50）未达: {userapp_ops}"
    );
    // 三个环境组都必须非空：分组退化（全塞一组/环境段丢失）当场报红
    for prefix in ["Userapp · dev · ", "Userapp · prod · ", "Userapp · 双态 · "] {
        assert!(
            document
                .tags
                .iter()
                .flatten()
                .any(|t| t.name.starts_with(prefix)),
            "tags 声明缺失环境组: {prefix}"
        );
    }
    // 声明的 Userapp tag 必有 operation 引用：merge 进来的容器域声明遇
    // 整族内部剔除会变空组（UI 空区块），prune_empty_tags 已剪、此处锁死
    let declared: Vec<&str> = document
        .tags
        .iter()
        .flatten()
        .map(|t| t.name.as_str())
        .filter(|n| n.starts_with("Userapp"))
        .collect();
    let used: std::collections::HashSet<&str> = document
        .paths
        .paths
        .values()
        .flat_map(operations_of)
        .flat_map(|(_, op)| op.tags.iter().flatten().map(String::as_str))
        .filter(|t| t.starts_with("Userapp"))
        .collect();
    for tag in declared {
        assert!(
            used.contains(tag),
            "声明了但零 operation 的空 Userapp tag: {tag}"
        );
    }
}

/// 运行时承接面与文档面双向闭包：主文档可见的每个 userapp path 必须被
/// 三张登记表（本地实现 / app_manager / 容器透传）覆盖，透传清单每条必居
/// 「主文档可见」或「INTERNAL 内部剔除」两态——接口上下线忘同步登记表
/// 当场报红（此前透传靠 catch-all 兜底，此类漂移不可见）。
#[test]
fn primary_userapp_paths_are_fully_handled_by_route_tables() {
    use crate::userapp_forward::CONTAINER_PASS_THROUGH_PATHS;
    use crate::userapp_forward::guard_tables::{APP_MANAGER_PATHS, LOCAL_USERAPP_PATHS};
    let document = primary_document();
    for path in document.paths.paths.keys() {
        if !path.starts_with("/api/v1/userapp/") {
            continue;
        }
        assert!(
            LOCAL_USERAPP_PATHS.contains(&path.as_str())
                || APP_MANAGER_PATHS.contains(&path.as_str())
                || CONTAINER_PASS_THROUGH_PATHS.contains(&path.as_str()),
            "primary doc userapp path has no runtime route: {path}"
        );
    }
    for path in CONTAINER_PASS_THROUGH_PATHS.iter().copied() {
        assert!(
            document.paths.paths.contains_key(path) || INTERNAL_USERAPP_PATHS.contains(&path),
            "pass-through path neither in primary doc nor internal-stripped: {path}"
        );
    }
}

/// computer/git 路由与 per-agent RBD 转发清单双向闭包：file-server 文档里每条
/// `/api/computer`、`/api/git` 路径都要登记进 `COMPUTER_PASS_THROUGH_PATHS`
/// （漏登记 = RBD 用户的请求留在本地），转发清单每条都要是已注册路由，且它的每个
/// 方法都要过得了文件入口白名单——转发经容器 :60000 分流代理，`all_rust` 下由它把关。
/// 清单曾把 `fs/roots` 等四条写成连字符，与路由对不上，没有守卫所以没人发现。
#[test]
fn computer_and_git_routes_close_over_the_rbd_forward_table() {
    use crate::computer_forward::{COMPUTER_PASS_THROUGH_PATHS, is_pass_through_path};
    use shared_types::file_entry_policy;
    use std::collections::BTreeMap;

    // OpenAPI 的尾部通配段写作 `{rest}`，axum 路由与转发清单写作 `{*rest}`
    fn canonical(path: &str) -> String {
        path.replace("{*", "{")
    }

    // 把路由模板实例化，入口白名单按具体路径判定
    fn instantiate(template: &str) -> String {
        template
            .split('/')
            .map(|segment| {
                if segment.starts_with("{*") {
                    "a/b.txt"
                } else if segment.starts_with('{') {
                    "sample"
                } else {
                    segment
                }
            })
            .collect::<Vec<_>>()
            .join("/")
    }

    let document = file_server_document();
    let mut registered: BTreeMap<&str, &utoipa::openapi::PathItem> = document
        .paths
        .paths
        .iter()
        .filter(|(path, _)| path.starts_with("/api/computer/") || path.starts_with("/api/git/"))
        .map(|(path, item)| (path.as_str(), item))
        .collect();
    assert!(
        !registered.is_empty(),
        "file-server document lists no computer/git routes"
    );

    // 沙箱文件管理族（/api/sandbox-files/*）只转发、本地没有实现：不在 file-server
    // 文档里，由 sandbox_file_routes_close_over_the_forward_table_and_the_entry_policy
    // 按 TS 路由表守护；这份守卫只核对本地注册的 computer/git 两族。
    for entry in COMPUTER_PASS_THROUGH_PATHS
        .iter()
        .filter(|entry| entry.starts_with("/api/computer/") || entry.starts_with("/api/git/"))
    {
        let document_path = registered
            .keys()
            .copied()
            .find(|path| canonical(path) == canonical(entry))
            .unwrap_or_else(|| panic!("forward entry is not a registered route: {entry}"));
        assert!(
            is_pass_through_path(entry),
            "forward entry does not match itself: {entry}"
        );
        for (method, _operation) in operations_of(registered[document_path]) {
            let method = axum::http::Method::from_bytes(method.to_ascii_uppercase().as_bytes())
                .expect("documented methods are valid HTTP methods");
            assert!(
                file_entry_policy::allows(&method, &instantiate(entry)),
                "forwarded route is rejected by the file entry: {} {}",
                method,
                entry
            );
        }
        registered.remove(document_path);
    }
    let unlisted: Vec<&str> = registered.keys().copied().collect();
    assert!(
        unlisted.is_empty(),
        "registered computer/git route is missing from the forward table: {unlisted:?}"
    );
}

/// 沙箱文件管理族（`/api/sandbox-files/*`）由 TS 实现、主 pod 只转发：转发清单与入口
/// 白名单必须与 TS 实际保留的路由逐条一致——少一条，Java 的请求到不了用户容器；
/// 多一条，入口就放行了 TS 没有的路径。
#[test]
fn sandbox_file_routes_close_over_the_forward_table_and_the_entry_policy() {
    use crate::computer_forward::{COMPUTER_PASS_THROUGH_PATHS, is_pass_through_path};
    use shared_types::file_entry_policy;
    use shared_types::file_entry_policy::Method;

    // TS nuwax-file-server 1.6.7 `src/routes/sandboxFileRoutes.js`（去掉多余接口之后）
    let typescript = [
        ("GET", "/api/sandbox-files/config"),
        ("POST", "/api/sandbox-files/copy"),
        ("POST", "/api/sandbox-files/delete"),
        ("GET", "/api/sandbox-files/download"),
        ("POST", "/api/sandbox-files/download-multi"),
        ("GET", "/api/sandbox-files/list"),
        ("POST", "/api/sandbox-files/mkdir"),
        ("POST", "/api/sandbox-files/move"),
        ("POST", "/api/sandbox-files/rename"),
        ("GET", "/api/sandbox-files/search"),
        ("GET", "/api/sandbox-files/stat"),
        ("POST", "/api/sandbox-files/upload"),
    ];

    let mut forwarded: Vec<&str> = COMPUTER_PASS_THROUGH_PATHS
        .iter()
        .copied()
        .filter(|path| file_entry_policy::is_sandbox_files_path(path))
        .collect();
    forwarded.sort_unstable();
    let mut allowed: Vec<&str> = file_entry_policy::ROUTES
        .iter()
        .filter(|route| file_entry_policy::is_sandbox_files_path(route.path))
        .map(|route| route.path)
        .collect();
    allowed.sort_unstable();
    let mut expected: Vec<&str> = typescript.iter().map(|(_, path)| *path).collect();
    expected.sort_unstable();
    assert_eq!(
        forwarded, expected,
        "forward table drifted from the TS routes"
    );
    assert_eq!(
        allowed, expected,
        "file entry policy drifted from the TS routes"
    );

    for (verb, path) in typescript {
        let method = Method::from_bytes(verb.as_bytes()).expect("valid HTTP method");
        assert!(
            file_entry_policy::allows(&method, path),
            "file entry rejects {verb} {path}"
        );
        assert!(
            is_pass_through_path(path),
            "forward table does not match itself: {path}"
        );
    }
}

#[test]
fn primary_log_contract_uses_stage_facade_and_file_server_keeps_dev_targets() {
    let primary = primary_document();
    let container = file_server_document();
    for suffix in ["sources/query", "query", "stream"] {
        let public = format!("/api/v1/userapp/{{app_id}}/{{app_stage}}/logs/{suffix}");
        let implementation = format!("/api/v1/userapp/{{app_id}}/dev/logs/{suffix}");
        assert!(
            primary.paths.paths.contains_key(&public),
            "public log facade missing: {public}"
        );
        assert!(
            !primary.paths.paths.contains_key(&implementation),
            "container target duplicated in public contract: {implementation}"
        );
        assert!(
            container.paths.paths.contains_key(&implementation),
            "file-server log target missing: {implementation}"
        );
        let route = &primary.paths.paths[&public];
        let implementation_route = &container.paths.paths[&implementation];
        assert!(route.post.is_some() && implementation_route.post.is_some());
        assert!(route.get.is_none() && implementation_route.get.is_none());
    }
}

/// 运行日志 SSE 契约锚点：事件清单必须出现在 description 里（同事按 swagger
/// 直读对接，描述被精简回一句话在此报红——对齐 file-server-userapp 同款测试）。
#[test]
fn app_logs_stream_description_carries_sse_contract() {
    let document = ApiDoc::openapi();
    let item = document
        .paths
        .paths
        .get("/api/v1/userapp/{app_id}/{app_stage}/logs/stream")
        .expect("logs/stream path documented");
    let op = item.post.as_ref().expect("POST operation");
    let resp = op
        .responses
        .responses
        .get("200")
        .expect("200 response present");
    let desc = match resp {
        utoipa::openapi::RefOr::Ref(_) => panic!("200 response is a $ref"),
        utoipa::openapi::RefOr::T(r) => r.description.clone(),
    };
    for token in [
        "log",
        "source_error",
        "source_recovered",
        "cursor_reset",
        "checkpoint",
        "heartbeat",
        "cursor",
    ] {
        assert!(
            desc.contains(token),
            "logs/stream 描述缺 SSE 事件锚点 {token}"
        );
    }
}

#[test]
fn userapp_release_log_and_publish_paths_are_documented() {
    let document = ApiDoc::openapi();
    let paths = document.paths.paths;
    for path in [
        // releases 五接口已随 RBD 卷形态删除（部署只走 start+url，见 handbook 10）
        "/api/v1/userapp/{app_id}/{app_stage}/logs/query",
        "/api/v1/userapp/{app_id}/{app_stage}/logs/stream",
        "/api/v1/userapp/{app_id}/start",
    ] {
        assert!(paths.contains_key(path), "OpenAPI path missing: {path}");
    }
    // 删除面防复活：releases + rcoder 侧 publish 任务体系路径不得再出现
    // （构建链收敛为 file-server /api/v1/userapp/* 接口族，rcoder 不再做发布编排）
    for gone in [
        "/api/v1/userapp/{app_id}/releases/prepare",
        "/api/v1/userapp/{app_id}/releases/rollback",
        "/api/v1/userapp/{app_id}/releases/{release_id}/activate",
        "/api/v1/userapp/{app_id}/build",
        "/api/v1/userapp/publish/tasks/query",
        "/api/v1/userapp/publish/tasks/{task_id}",
        "/api/v1/userapp/publish/tasks/{task_id}/stream",
        "/api/v1/userapp/publish/tasks/{task_id}/cancel",
    ] {
        assert!(!paths.contains_key(gone), "deleted path reappeared: {gone}");
    }
}

/// file-server 文档聚合进 rcoder Swagger UI（全量剔除
/// [`INTERNAL_USERAPP_PATHS`] 内部路由面后挂载）。此测试锁定聚合链路活着:
/// 语义锚点 + 动态下限——逐条路径清单由 file-server 自己的 openapi 测试
/// （总数 + contains_key）锁定, 这里不重复维护。
#[test]
fn file_server_document_covers_userapp_and_project_paths() {
    let document = file_server_document();
    let paths = &document.paths.paths;
    // 锚点: 项目创建入口 + Userapp 打包链 (跨域语义关键路径)
    for path in [
        "/api/project/create-project",
        "/api/v1/userapp/build",
        "/api/v1/userapp/dev/start",
    ] {
        assert!(
            paths.contains_key(path),
            "file-server OpenAPI path missing: {path}"
        );
    }
    let userapp_count = paths
        .keys()
        .filter(|p| p.starts_with("/api/v1/userapp/"))
        .count();
    // 内部剔除扩容（13→21：新增 app-files 族五条 + 构建链 dev-only 三条上收）
    // 后实测 userapp 面路径数下降；下限防漂移不设满额
    assert!(paths.len() >= 85, "聚合文档路径总数异常: {}", paths.len());
    assert!(userapp_count >= 14, "userapp 路径数异常: {userapp_count}");
}

/// 内部路由面防回归: 13 个 [`INTERNAL_USERAPP_PATHS`]（file-server-proxy 分流
/// 代理的上游镜像接口）不得出现在任何一份对外文档；同时保留面锚点仍在
/// （userApp 公开域: dev 生命周期/编译/打包/任务/静态）。
#[test]
fn internal_userapp_paths_are_hidden_from_docs() {
    let primary = primary_document();
    for path in INTERNAL_USERAPP_PATHS {
        assert!(
            !primary.paths.paths.contains_key(path),
            "主文档泄露内部路由: {path}"
        );
    }
    let file_server_doc = file_server_document();
    for path in INTERNAL_USERAPP_PATHS {
        assert!(
            !file_server_doc.paths.paths.contains_key(path),
            "file-server 文档泄露内部路由: {path}"
        );
    }
    // 保留面锚点（不在内部清单的 userApp 公开接口）
    for anchor in [
        "/api/v1/userapp/build",
        "/api/v1/userapp/dev/start",
        "/api/v1/userapp/get-logs",
        "/api/v1/userapp/{app_id}/{app_stage}/projects/detect",
    ] {
        assert!(
            primary.paths.paths.contains_key(anchor),
            "主文档缺 userApp 公开路径: {anchor}"
        );
    }
}

/// HTTP 层验证：两份 openapi.json 均由 Swagger UI 路由实际提供服务。
/// 主文档额外验证 userApp 域已合入（默认打开即可见）。
#[tokio::test]
async fn swagger_ui_serves_both_documents() {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    let app = Router::new().merge(create_swagger_ui());
    for (path, needle) in [
        ("/api/docs/openapi.json", "/api/v1/userapp"),
        ("/api/docs/openapi.json", "/api/v1/userapp/dev/start"),
        ("/api/docs/file-server.json", "/api/v1/userapp/build"),
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "GET {path} 非 200");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains(needle), "{path} 响应缺少 {needle}");
    }
}

/// Scalar 文档页 HTTP 层验证：两个页面均实际提供服务，spec 内嵌于
/// HTML（含各文档语义锚点路径），UI JS 指向编译期内嵌 bundle 的同源
/// 路由（零 CDN 外链，离线可用），静态资产路由实际可达。与 SwaggerUi
/// 同 Router merge 构造即验证 `/api/docs/{*rest}` 通配与 `/api/docs/scalar`
/// static 共存不冲突（冲突会在 merge 时 panic）。
#[tokio::test]
async fn scalar_docs_serve_both_documents() {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    let js_path = format!(
        "/api/docs/scalar/assets/scalar-api-reference-{}.js",
        scalar_assets::SCALAR_ASSET_VERSION
    );
    let app = Router::new()
        .merge(create_swagger_ui())
        .merge(create_scalar_docs());
    for (path, needle) in [
        // 主文档页：本地 bundle 引导脚本 + spec 锚点（应用管理 + userApp）
        ("/api/docs/scalar", js_path.as_str()),
        ("/api/docs/scalar", "/api/v1/userapp"),
        ("/api/docs/scalar", "/api/v1/userapp/dev/start"),
        // file-server 页：全量文档锚点
        ("/api/docs/scalar/file-server", "/api/v1/userapp/build"),
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "GET {path} 非 200");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains(needle), "{path} 响应缺少 {needle}");
        if path == "/api/docs/scalar" {
            // 资源引用必须零外链：spec JSON 内的业务 URL（servers/contact/文档
            // 示例等）不受此约束，只禁页面加载的资源来源。
            assert!(!text.contains("cdn.jsdelivr"), "页面不得从 CDN 加载资源");
            assert!(
                !text.contains("<script src=\"http"),
                "页面不得加载外网脚本: {text}"
            );
        }
    }
    // 内嵌资产路由：bundle 与字体实际可达
    for path in [
        js_path.as_str(),
        "/api/docs/scalar/assets/fonts/inter-latin.woff2",
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "GET {path} 非 200");
    }
    // Swagger UI 原有路由不受 Scalar 挂载影响（static 优先不改变通配兜底）
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/docs/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "GET /api/docs/ 非 200");
}

/// 主文档选择性合入的语义锁定：userApp 域（/api/v1/userapp/*）在、其余
/// file-server 域（project 等）不在（防主文档膨胀）。
#[test]
fn primary_document_merges_userapp_domain_only() {
    let paths = &primary_document().paths.paths;
    for anchor in ["/api/v1/userapp/dev/start", "/api/v1/userapp/build"] {
        assert!(
            paths.contains_key(anchor),
            "主文档缺 userApp 路径: {anchor}"
        );
    }
    assert!(
        !paths.contains_key("/api/project/create-project"),
        "project 域不应合入主文档（留在 file-server.json）"
    );
}

/// Userapp 全部对接端点（`/api/v1/userapp` + `/userapp/` 代理文档接口）的文档质量
/// 防回归：
/// 1. 每个操作必须有非空 summary 或 description（handler `///` doc 注释）；
/// 2. 成功响应（2xx/3xx——/userapp/ 文档接口的成功码是 307）必须有非空 description；
/// 3. 必须声明至少一个 4xx/5xx 错误响应（与 handler 实际错误分支对应）。
///
/// 新增 Userapp 端点未写注释会在此失败——样板见 app_manager/handlers（/api/v1/userapp 族）。
#[test]
fn userapp_openapi_annotations_are_complete() {
    let document = ApiDoc::openapi();
    let mut checked = 0usize;
    for (path, item) in &document.paths.paths {
        // /userapp/routes 速查表是纯静态文档接口（无错误分支），不在质量检查内；
        // 307 代理文档族已并入 /api/v1/userapp/proxy/... 前缀，被 starts_with 天然覆盖
        if !path.starts_with("/api/v1/userapp") {
            continue;
        }
        for operation in [&item.get, &item.post].into_iter().flatten() {
            let described = operation
                .summary
                .as_ref()
                .is_some_and(|s| !s.trim().is_empty())
                || operation
                    .description
                    .as_ref()
                    .is_some_and(|d| !d.trim().is_empty());
            assert!(
                described,
                "OpenAPI 操作缺少 doc 注释（summary/description 均为空）: {path}"
            );

            let responses = &operation.responses.responses;
            let success = responses.keys().find_map(|code| {
                let status = code.trim().parse::<u16>().ok()?;
                (200..400).contains(&status).then_some(code.clone())
            });
            let success =
                success.unwrap_or_else(|| panic!("OpenAPI 操作缺少 2xx/3xx 成功响应: {path}"));
            let utoipa::openapi::RefOr::T(ok) = responses
                .get(&success)
                .unwrap_or_else(|| panic!("OpenAPI 操作缺少 {success} 响应: {path}"))
            else {
                panic!("{success} 响应不应为 $ref: {path}")
            };
            assert!(
                !ok.description.trim().is_empty(),
                "{success} 响应缺少 description: {path}"
            );

            let has_error_code = responses.keys().any(|code| {
                code.trim()
                    .parse::<u16>()
                    .is_ok_and(|c| (400..600).contains(&c))
            });
            if shared_types::userapp_http::is_formal_path(path) {
                assert_eq!(
                    success, "200",
                    "formal UserApp response must be HTTP 200: {path}"
                );
                assert!(
                    !has_error_code,
                    "formal UserApp errors belong in the HTTP 200 envelope: {path}"
                );
                let schema = serde_json::to_string(ok).expect("response schema");
                assert!(
                    schema.contains("HttpResult") || ok.content.contains_key("text/event-stream"),
                    "formal response must document HttpResult or SSE: {path}"
                );
            } else {
                assert!(
                    has_error_code,
                    "legacy/stream operation must document transport errors: {path}"
                );
            }
            checked += 1;
        }
    }
    // 覆盖数下限：app_manager 25（create REST 面 + releases 五接口已删）+
    // app_manager /api/v1/userapp 族 + /userapp/ 代理文档 5（开发域 ttyd/vnc/audio/ime
    // + 运行容器 ttyd）+ dbx 两阶段代理文档 2（dev/prod）。（原 pgweb 1 端点已随 pgweb 退役删除）
    assert!(
        checked >= 32,
        "Userapp OpenAPI 端点覆盖数异常偏少: {checked}"
    );
}

/// 文档质量防回归：`/computer/pod/*` 接口的 GET 参数与 POST 请求体 DTO 字段
/// 必须有非空 description（doc comment 是 swagger description 唯一来源，
/// 同事看 swagger 对接；pod 域此前零字段级覆盖，userApp 三字段形态
/// service_type=userapp/app_id/app_stage 靠此测试守卫）。
#[test]
fn pod_endpoints_fields_are_documented() {
    let document = ApiDoc::openapi();
    let mut checked_params = 0usize;
    let mut checked_fields = 0usize;
    for (path, item) in &document.paths.paths {
        if !path.starts_with("/computer/pod/") {
            continue;
        }
        for operation in [&item.get, &item.post].into_iter().flatten() {
            if let Some(params) = &operation.parameters {
                for p in params.iter().map(inline) {
                    assert!(
                        p.description.as_ref().is_some_and(|d| !d.trim().is_empty()),
                        "{path} 参数 {:?} 缺少 description（补 doc comment）",
                        p.name
                    );
                    checked_params += 1;
                }
            }
        }
    }
    // 请求体 DTO（POST 五个接口）的 schema 字段（$ref 字段如 resource_limits 跳过）
    for (name, schema) in &document
        .components
        .as_ref()
        .expect("components present")
        .schemas
    {
        if !matches!(
            name.as_str(),
            "EnsurePodRequest"
                | "KeepalivePodRequest"
                | "RestartPodRequest"
                | "StopPodRequest"
                | "RestartAllPodsRequest"
        ) {
            continue;
        }
        let utoipa::openapi::RefOr::T(utoipa::openapi::schema::Schema::Object(obj)) = schema else {
            continue;
        };
        for (field, value) in &obj.properties {
            let utoipa::openapi::RefOr::T(utoipa::openapi::schema::Schema::Object(field_obj)) =
                value
            else {
                continue;
            };
            assert!(
                field_obj
                    .description
                    .as_ref()
                    .is_some_and(|d| !d.trim().is_empty()),
                "schema {name} 字段 {field} 缺少 description（补 doc comment）"
            );
            checked_fields += 1;
        }
    }
    // 动态下限防空转：GET status/vnc-status 各 9 参数（含新增 app_id/app_stage）；
    // 四个 POST DTO 各 6-9 个内联字段（resource_limits 为 $ref 不计）。
    assert!(
        checked_params >= 16,
        "pod 接口参数覆盖数异常偏少: {checked_params}"
    );
    assert!(
        checked_fields >= 24,
        "pod 请求体字段覆盖数异常偏少: {checked_fields}"
    );
}

/// 文档质量防回归：computer/agent 族五接口（status/stop/cancel/notify-resolved/
/// cache/clean）的 userApp 分派三字段（service_type/app_id/app_stage）必须存在
/// 且有非空 description，且描述写明 app_id 分派定位语义——wire 契约核心
/// （独立 app_id 字段，project_id 回归 computer 语义，见 0db3789）靠此守卫钉住。
/// notify-resolved 的请求体为描述性 content（无 schema 引用），其文档由
/// handler 注解描述承载，不在此遍历范围。
#[test]
fn agent_endpoints_userapp_dispatch_fields_are_documented() {
    let document = ApiDoc::openapi();
    let mut checked = 0usize;
    for (name, schema) in &document
        .components
        .as_ref()
        .expect("components present")
        .schemas
    {
        if !matches!(
            name.as_str(),
            "ComputerAgentStatusRequest"
                | "ComputerAgentStopRequest"
                | "ComputerAgentCancelRequest"
                | "CacheCleanRequest"
                | "ComputerChatRequest"
        ) {
            continue;
        }
        let utoipa::openapi::RefOr::T(utoipa::openapi::schema::Schema::Object(obj)) = schema else {
            continue;
        };
        for field in ["service_type", "app_id", "app_stage"] {
            let Some(value) = obj.properties.get(field) else {
                panic!("schema {name} 缺少 userApp 分派字段 {field}");
            };
            let utoipa::openapi::RefOr::T(utoipa::openapi::schema::Schema::Object(field_obj)) =
                value
            else {
                continue;
            };
            let desc = field_obj.description.as_deref().unwrap_or_default().trim();
            assert!(
                !desc.is_empty(),
                "schema {name} 字段 {field} 缺少 description"
            );
            // doc comment 换行会原样进 description——空白归一化后匹配，
            // 防措辞被折行拆开误报
            let flat: String = desc.split_whitespace().collect::<String>();
            if field != "app_stage" {
                assert!(
                    flat.contains("app_id"),
                    "schema {name} 字段 {field} 描述未提及 app_id 分派定位: {desc}"
                );
            }
            if field == "service_type" {
                // 值清单可见性：同事看 swagger 对接，可选值必须直白可见
                assert!(
                    flat.contains("可选值") && flat.contains("userapp"),
                    "schema {name} 的 service_type 描述未列出可选值清单: {desc}"
                );
            }
            if field == "app_id" {
                // 分派定位语义可见性（wire 契约核心：app_id 是定位键）
                assert!(
                    flat.contains("UserappBuilder") || flat.contains("app_id"),
                    "schema {name} 的 app_id 描述未写明分派定位语义: {desc}"
                );
            }
            checked += 1;
        }
    }
    // 五 schema × 三字段 = 15（notify-resolved 无 schema 引用不在遍历内）
    assert!(checked >= 14, "分派字段覆盖数异常偏少: {checked}");
}

/// 枚举字段文档守卫：引用枚举 schema（utoipa 由 Rust enum 生成了 `enum` 值
/// 数组）的字段，其 description（字段级 + oneOf/allOf/anyOf 子项合并）必须
/// 列出**全部**枚举序列化值——同事按 swagger description 对接，Scalar 折叠
/// $ref 时字段行看不到枚举值。2026-09 枚举值缺失 16 处批量补齐后立此守卫，
/// 防空转回退；新增枚举 schema 自动纳入覆盖（清单动态发现，不硬编码）。
#[test]
fn enum_fields_document_all_serialized_values() {
    let document = primary_document();
    let json = serde_json::to_value(&document).expect("openapi to json");
    let schemas = json
        .pointer("/components/schemas")
        .and_then(|v| v.as_object())
        .expect("components.schemas");

    // 动态发现枚举 schema（顶层带 enum 数组）
    let enum_values: std::collections::HashMap<&str, Vec<&str>> = schemas
        .iter()
        .filter_map(|(name, sch)| {
            sch.get("enum").and_then(|e| e.as_array()).map(|vals| {
                (
                    name.as_str(),
                    vals.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>(),
                )
            })
        })
        .collect();
    assert!(
        enum_values.len() >= 10,
        "枚举 schema 动态发现异常偏少: {}",
        enum_values.len()
    );

    let ref_name = |sub: &serde_json::Value| -> Option<String> {
        sub.get("$ref")?
            .as_str()?
            .rsplit('/')
            .next()
            .map(str::to_owned)
    };
    let mut checked = 0usize;
    for (name, sch) in schemas {
        let Some(props) = sch.get("properties").and_then(|p| p.as_object()) else {
            continue;
        };
        for (field, prop) in props {
            // 引用枚举的字段：字段级 $ref 或组合子项 $ref
            let referenced = prop
                .get("$ref")
                .and_then(|r| r.as_str())
                .map(|r| r.rsplit('/').next().unwrap_or(r).to_owned())
                .or_else(|| {
                    ["oneOf", "allOf", "anyOf"].iter().find_map(|comb| {
                        prop.get(comb)
                            .and_then(|c| c.as_array())
                            .and_then(|subs| subs.iter().find_map(ref_name))
                    })
                })
                .and_then(|r| enum_values.get(r.as_str()));
            let Some(values) = referenced else { continue };
            // 合并字段级 + 组合子项 description（Option 枚举的 desc 落在
            // oneOf 的 $ref 子项上——utoipa 生成形态）
            let mut flat = String::new();
            if let Some(d) = prop.get("description").and_then(|d| d.as_str()) {
                flat.push_str(d);
            }
            for comb in ["oneOf", "allOf", "anyOf"] {
                if let Some(subs) = prop.get(comb).and_then(|c| c.as_array()) {
                    for sub in subs {
                        if let Some(d) = sub.get("description").and_then(|d| d.as_str()) {
                            flat.push(' ');
                            flat.push_str(d);
                        }
                    }
                }
            }
            let missing: Vec<&str> = values
                .iter()
                .filter(|v| !flat.contains(**v))
                .copied()
                .collect();
            assert!(
                missing.is_empty(),
                "{name}.{field} 引用枚举但描述未列出全部值（缺 {missing:?}）: {flat}"
            );
            checked += 1;
        }
    }
    assert!(checked >= 15, "枚举引用字段覆盖数异常偏少: {checked}");
}

/// 内嵌 Swagger 资源必须经过实际 Router 提供；同时覆盖构建期 ZIP 依赖升级。
#[tokio::test]
async fn swagger_ui_serves_vendored_assets() {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    let app = Router::new().merge(create_swagger_ui());
    for (path, expected) in [
        ("/api/docs/", "swagger-ui.css"),
        ("/api/docs/swagger-ui.css", ".swagger-ui"),
        ("/api/docs/swagger-ui-bundle.js", "SwaggerUIBundle"),
        ("/api/docs/swagger-initializer.js", "/api/docs/openapi.json"),
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "GET {path} 非 200");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(!body.is_empty(), "GET {path} 返回空资源");
        assert!(
            String::from_utf8_lossy(&body).contains(expected),
            "GET {path} 缺少资源语义锚点 {expected}"
        );
    }
}

/// 重启接口契约锚点：path 已注册，请求与 stop 同形，响应带 resumed_session_id
/// 及其 None 语义说明（前端据此判断上下文是否可恢复）。
#[test]
fn computer_agent_restart_path_documents_resume_contract() {
    let document = ApiDoc::openapi();
    let item = document
        .paths
        .paths
        .get("/computer/agent/restart")
        .expect("restart path documented");
    let op = item.post.as_ref().expect("POST operation");
    let desc = op.description.as_deref().expect("restart description");
    for token in ["保留会话注册", "session/load", "幂等成功", "不销毁容器"] {
        assert!(desc.contains(token), "restart 描述缺契约锚点 {token}");
    }
    let schema = document
        .components
        .as_ref()
        .and_then(|c| c.schemas.get("ComputerAgentRestartResponse"))
        .expect("restart response schema registered");
    let json = serde_json::to_value(schema).unwrap();
    let props = json
        .get("properties")
        .and_then(|p| p.get("resumed_session_id"))
        .expect("resumed_session_id documented");
    assert!(
        serde_json::to_string(props).unwrap().contains("可恢复会话"),
        "resumed_session_id must explain its None semantics"
    );
}

#[test]
fn overview_params_are_complete() {
    let doc = ApiDoc::openapi();
    let item = doc.paths.paths.get("/computer/pod/overview").expect("path");
    let params: Vec<String> = item
        .get
        .as_ref()
        .and_then(|g| g.parameters.as_ref())
        .map(|ps| ps.iter().map(|p| inline(p).name.clone()).collect())
        .unwrap_or_default();
    for want in [
        "search",
        "events_limit",
        "service_type",
        "user_id",
        "app_id",
        "project_id",
        "include_sidecars",
        "limit",
    ] {
        assert!(
            params.iter().any(|p| p == want),
            "缺少参数 {want}: {params:?}"
        );
    }
}

#[test]
fn userapp_db_endpoints_document_optional_query_user_id() {
    let document = serde_json::to_value(primary_document()).unwrap();
    for path in [
        "/api/v1/userapp/db/schema/diff",
        "/api/v1/userapp/db/{app_stage}/create-database",
        "/api/v1/userapp/db/{app_stage}/reset-password",
        "/api/v1/userapp/db/{app_stage}/reset-password/recover",
        "/api/v1/userapp/db/{app_stage}/schema/apply",
        "/api/v1/userapp/db/{app_stage}/schema/export",
        "/api/v1/userapp/deploy-pg/recover",
    ] {
        let params = document["paths"][path]["post"]["parameters"]
            .as_array()
            .unwrap_or_else(|| panic!("{path}: parameters missing"));
        let user_id = params
            .iter()
            .find(|p| p["name"] == "user_id")
            .unwrap_or_else(|| panic!("{path}: user_id query parameter missing: {params:?}"));
        assert_eq!(user_id["in"], "query", "{path}");
        assert_eq!(user_id["required"], false, "{path}");
    }
}

#[test]
fn userapp_dev_build_and_prod_lifecycle_document_optional_query_user_id() {
    let document = serde_json::to_value(primary_document()).unwrap();
    for path in [
        "/api/v1/userapp/build",
        "/api/v1/userapp/dev/start",
        "/api/v1/userapp/dev/stop",
        "/api/v1/userapp/dev/restart",
        "/api/v1/userapp/{app_id}/start",
        "/api/v1/userapp/{app_id}/restart",
    ] {
        let params = document["paths"][path]["post"]["parameters"]
            .as_array()
            .unwrap_or_else(|| panic!("{path}: parameters missing"));
        let user_id = params
            .iter()
            .find(|p| p["name"] == "user_id")
            .unwrap_or_else(|| panic!("{path}: user_id query parameter missing: {params:?}"));
        assert_eq!(user_id["in"], "query", "{path}");
        assert_ne!(
            user_id.get("required"),
            Some(&serde_json::json!(true)),
            "{path}: user_id must be optional"
        );
    }
}
