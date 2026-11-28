//! E2B 门面的 OpenAPI 文档。
//!
//! 只发布实际支持的路由；pause / resume / snapshots / metrics / network 这些固定回 501 的
//! 路由不在文档里。由宿主合进主文档（http-server 只在 `kubernetes` feature 下挂载这些路由）。

use utoipa::OpenApi;

use crate::handlers::{
    CreateSandboxBody, CreateVolumeBody, ErrorBody, SandboxWire, TemplateWire, TimeoutBody,
    VolumeWire,
};

#[derive(OpenApi)]
#[openapi(
    paths(
        crate::handlers::create_sandbox,
        crate::handlers::list_sandboxes,
        crate::handlers::get_sandbox,
        crate::handlers::connect_sandbox,
        crate::handlers::set_timeout,
        crate::handlers::kill_sandbox,
        crate::handlers::list_templates,
        crate::handlers::create_volume,
        crate::handlers::list_volumes,
        crate::handlers::delete_volume,
    ),
    components(schemas(
        CreateSandboxBody,
        SandboxWire,
        TemplateWire,
        TimeoutBody,
        CreateVolumeBody,
        VolumeWire,
        ErrorBody,
    )),
    tags(
        (name = "e2b-sandbox", description = "E2B 兼容的沙箱控制面：创建 / 查询 / 连接 / 续期 / 销毁。鉴权用 e2b API key（X-API-Key），与 rcoder 服务级 key 不混用。数据面不在本文档：请求带 E2b-Sandbox-Id 头、或走 /sandboxes/{id}/{port}/… 时由守卫授权后转发到沙箱"),
        (name = "e2b-template", description = "E2B 模板（只读）"),
        (name = "e2b-volume", description = "E2B 持久卷：创建 / 列表 / 删除"),
    )
)]
pub struct E2bApiDoc;

/// 供宿主合进主文档。
pub fn document() -> utoipa::openapi::OpenApi {
    E2bApiDoc::openapi()
}

#[cfg(test)]
mod tests {
    use super::document;
    use utoipa::openapi::{Object, RefOr, Schema, path::Operation};

    fn inline<T>(value: &RefOr<T>) -> &T {
        match value {
            RefOr::T(value) => value,
            RefOr::Ref(reference) => {
                panic!(
                    "expected an inline OpenAPI object, got {}",
                    reference.ref_location
                )
            }
        }
    }

    /// 文档里的全部 operation：(方法, 路径, operation)。
    fn operations() -> Vec<(&'static str, String, Operation)> {
        let mut out = Vec::new();
        for (path, item) in &document().paths.paths {
            for (method, operation) in [
                ("GET", &item.get),
                ("PUT", &item.put),
                ("POST", &item.post),
                ("DELETE", &item.delete),
                ("OPTIONS", &item.options),
                ("HEAD", &item.head),
                ("PATCH", &item.patch),
                ("TRACE", &item.trace),
            ] {
                if let Some(operation) = operation {
                    out.push((method, path.clone(), operation.clone()));
                }
            }
        }
        out
    }

    fn object_schema(name: &str) -> Object {
        let document = document();
        let schema = document
            .components
            .as_ref()
            .and_then(|components| components.schemas.get(name))
            .unwrap_or_else(|| panic!("文档里没有 schema {name}"));
        match inline(schema) {
            Schema::Object(object) => object.clone(),
            _ => panic!("{name} 不是对象 schema"),
        }
    }

    /// 属性名（排序后）：文档里的属性表按名字排序，与线格式上的键序无关。
    fn property_names(object: &Object) -> Vec<String> {
        let mut names: Vec<String> = object.properties.keys().cloned().collect();
        names.sort();
        names
    }

    #[test]
    fn documents_exactly_the_supported_routes() {
        let all = operations();
        let mut actual: Vec<(&str, &str)> = all
            .iter()
            .map(|(method, path, _)| (*method, path.as_str()))
            .collect();
        actual.sort();
        let mut expected = [
            ("POST", "/v2/sandboxes"),
            ("GET", "/v2/sandboxes"),
            ("GET", "/sandboxes/{sandbox_id}"),
            ("DELETE", "/sandboxes/{sandbox_id}"),
            ("POST", "/sandboxes/{sandbox_id}/timeout"),
            ("POST", "/v2/sandboxes/{sandbox_id}/connect"),
            ("GET", "/templates"),
            ("POST", "/volumes"),
            ("GET", "/volumes"),
            ("DELETE", "/volumes/{volume_id}"),
        ];
        expected.sort();
        assert_eq!(actual, expected);
    }

    #[test]
    fn every_operation_takes_the_e2b_api_key_and_declares_401() {
        let all = operations();
        assert_eq!(all.len(), 10);
        for (method, path, operation) in &all {
            let api_key = operation
                .parameters
                .iter()
                .flatten()
                .any(|parameter| inline(parameter).name == "X-API-Key");
            assert!(api_key, "{method} {path}: 缺 X-API-Key 头参数");
            assert!(
                operation.responses.responses.contains_key("401"),
                "{method} {path}: 缺 401 响应"
            );
        }
    }

    /// 与主文档同一条约定：summary 单行、不超过 50 字符、不带方法前缀。
    #[test]
    fn summaries_fit_the_documentation_ui() {
        for (method, path, operation) in operations() {
            let summary = operation.summary.as_deref().unwrap_or_default();
            assert!(!summary.trim().is_empty(), "{method} {path}: 缺 summary");
            assert!(
                !summary.contains('\n') && summary.chars().count() <= 50,
                "{method} {path}: {summary}"
            );
        }
    }

    #[test]
    fn wire_schemas_keep_the_sdk_field_names() {
        let sandbox = object_schema("SandboxWire");
        let mut expected = [
            "sandboxID",
            "templateID",
            "clientID",
            "envdVersion",
            "envdAccessToken",
            "trafficAccessToken",
            "domain",
            "metadata",
            "startedAt",
            "endAt",
            "cpuCount",
            "memoryMB",
            "state",
        ];
        expected.sort();
        assert_eq!(property_names(&sandbox), expected);
        // create 的响应里这些键会被省略，所以不能是必填
        for optional in ["cpuCount", "memoryMB", "state", "metadata", "endAt"] {
            assert!(
                !sandbox.required.iter().any(|name| name == optional),
                "{optional} 不应是必填"
            );
        }
        assert_eq!(
            property_names(&object_schema("CreateSandboxBody")),
            [
                "envVars",
                "metadata",
                "templateID",
                "timeout",
                "volumeMounts"
            ]
        );
    }
}
