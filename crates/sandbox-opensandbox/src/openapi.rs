//! OpenSandbox 门面的 OpenAPI 文档。
//!
//! 只覆盖控制面；数据面（`/sandboxes/{id}/port/{port}/…`）是 execd 的接口经代理暴露，
//! 不在本文档里。不支持的路径（快照、模板、卷、网络策略…）也不在文档里。
//! 诊断三个接口来自 rc.4 的 `specs/diagnostic-api.yml`，上游是单独一份文档；这里与生命周期
//! 接口合在一份里，调用方少记一个地址。

use utoipa::OpenApi;

use crate::error::{ErrorBody, ValidationBody};
use crate::handlers::RenewRequestBody;
use crate::routes::HealthWire;
use crate::wire::{
    CreateResponseWire, CreateSandboxBody, DiagnosticContentWire, DiagnosticContextWire,
    EndpointWire, ListResponseWire, PlatformWire, RenewResponseWire, SandboxWire,
};

#[derive(OpenApi)]
#[openapi(
    paths(
        crate::routes::health,
        crate::handlers::create_sandbox,
        crate::handlers::list_sandboxes,
        crate::handlers::get_sandbox,
        crate::handlers::kill_sandbox,
        crate::handlers::renew_expiration,
        crate::handlers::get_endpoint,
        crate::handlers::metrics_events,
        crate::handlers::patch_metadata,
        crate::diagnostics::context,
        crate::diagnostics::logs,
        crate::diagnostics::events,
    ),
    components(schemas(
        CreateSandboxBody,
        CreateResponseWire,
        PlatformWire,
        SandboxWire,
        HealthWire,
        ListResponseWire,
        RenewRequestBody,
        RenewResponseWire,
        EndpointWire,
        DiagnosticContextWire,
        DiagnosticContentWire,
        ErrorBody,
        ValidationBody,
    )),
    tags(
        (name = "opensandbox-sandbox", description = "OpenSandbox 兼容的沙箱控制面：创建 / 查询 / 列表 / 销毁 / 续期 / 端点 / 元数据合并 / 诊断。鉴权用 OPEN-SANDBOX-API-KEY 头。数据面走 /sandboxes/{id}/port/{port}/…，请求头 OpenSandbox-Secure-Access 带端点查询签发的代理凭据"),
    )
)]
pub struct OpensandboxApiDoc;

/// 这些路由的 OpenAPI 文档。这份文档免鉴权对外提供：`info.contact` 是 utoipa 从 workspace
/// 的 `Cargo.toml` 作者栏自动填的个人姓名与邮箱，不带出去。
pub fn document() -> utoipa::openapi::OpenApi {
    let mut document = OpensandboxApiDoc::openapi();
    document.info.contact = None;
    document
}

#[cfg(test)]
mod tests {
    use super::document;
    use utoipa::openapi::{RefOr, Schema};

    fn inline<T>(value: &RefOr<T>) -> &T {
        match value {
            RefOr::T(value) => value,
            RefOr::Ref(reference) => panic!(
                "expected an inline OpenAPI object, got {}",
                reference.ref_location
            ),
        }
    }

    /// 文档里的全部 operation：(方法, 路径)。
    fn operations() -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        for (path, item) in &document().paths.paths {
            for (method, operation) in [
                ("GET", &item.get),
                ("POST", &item.post),
                ("DELETE", &item.delete),
                ("PUT", &item.put),
                ("PATCH", &item.patch),
            ] {
                if operation.is_some() {
                    out.push((method, path.clone()));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn every_supported_route_is_documented_and_nothing_else() {
        assert_eq!(
            operations(),
            vec![
                ("DELETE", "/v1/sandboxes/{sandbox_id}".to_string()),
                ("GET", "/health".to_string()),
                ("GET", "/v1/sandboxes".to_string()),
                ("GET", "/v1/sandboxes/{sandbox_id}".to_string()),
                (
                    "GET",
                    "/v1/sandboxes/{sandbox_id}/diagnostics/context".to_string()
                ),
                (
                    "GET",
                    "/v1/sandboxes/{sandbox_id}/diagnostics/events".to_string()
                ),
                (
                    "GET",
                    "/v1/sandboxes/{sandbox_id}/diagnostics/logs".to_string()
                ),
                (
                    "GET",
                    "/v1/sandboxes/{sandbox_id}/endpoints/{port}".to_string()
                ),
                ("PATCH", "/v1/sandboxes/{sandbox_id}/metadata".to_string()),
                ("POST", "/v1/metrics/events".to_string()),
                ("POST", "/v1/sandboxes".to_string()),
                (
                    "POST",
                    "/v1/sandboxes/{sandbox_id}/renew-expiration".to_string()
                ),
            ]
        );
    }

    #[test]
    fn every_operation_takes_the_api_key_header_and_names_its_error_codes() {
        let document = document();
        for (path, item) in &document.paths.paths {
            // 存活探针免鉴权（上游同款），其余接口都要 key
            if path == "/health" {
                continue;
            }
            for operation in [&item.get, &item.post, &item.delete, &item.patch]
                .into_iter()
                .flatten()
            {
                let takes_key = operation.parameters.as_ref().is_some_and(|parameters| {
                    parameters
                        .iter()
                        .any(|parameter| inline(parameter).name == "OPEN-SANDBOX-API-KEY")
                });
                assert!(takes_key, "{path}");
            }
        }
        let schemas = document
            .components
            .map(|components| components.schemas)
            .unwrap_or_default();
        for name in ["ErrorBody", "ValidationBody", "CreateResponseWire"] {
            let Some(RefOr::T(schema)) = schemas.get(name) else {
                panic!("{name} is missing from the document");
            };
            let Schema::Object(object) = schema else {
                panic!("{name} is not an object schema");
            };
            assert!(!object.properties.is_empty(), "{name}");
        }
    }

    #[test]
    fn the_document_names_no_author_contact() {
        // 文档免鉴权对外提供，不能把 workspace 作者的个人姓名与邮箱带出去
        let contact = document().info.contact;
        assert!(
            contact.is_none(),
            "带出去了：{:?}",
            contact.map(|contact| (contact.name, contact.email))
        );
    }
}
