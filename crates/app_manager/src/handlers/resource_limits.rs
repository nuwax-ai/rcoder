//! `x-resource-*` header 解析（start/restart/update 共用）。

use axum::http::HeaderMap;
use shared_types::AppError;

use crate::models::ResourceLimits;

/// 解析并校验请求头中的容器规格（cpu/memory/storage/swap），转换为 Userapp 资源模型。
///
/// 无 header 返回 `Ok(None)`；格式或范围非法 fail-fast 返回 `ERR_INVALID_RESOURCE_LIMITS`。
pub(crate) fn parse_header_resources(
    headers: &HeaderMap,
) -> Result<Option<ResourceLimits>, AppError> {
    let parsed = shared_types::parse_resource_limit_headers(headers).map_err(|error| {
        AppError::with_message(shared_types::ERR_INVALID_RESOURCE_LIMITS, error)
    })?;
    let Some(limits) = parsed else {
        return Ok(None);
    };
    shared_types::validate_resource_limits(&limits).map_err(|error| {
        AppError::with_message(shared_types::ERR_INVALID_RESOURCE_LIMITS, error)
    })?;
    let resources = ResourceLimits::from_service_limits(&limits);
    if resources.is_empty() {
        // 例如仅携带 swap：Userapp 业务容器没有 swap 字段，视为未提供资源覆盖。
        return Ok(None);
    }
    Ok(Some(resources))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::merge_request_resource_limits;
    use axum::http::HeaderMap;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).expect("header name"),
                axum::http::HeaderValue::from_str(value).expect("header value"),
            );
        }
        map
    }

    #[test]
    fn header_resources_map_cpu_memory_and_storage() {
        let parsed = parse_header_resources(&headers(&[
            ("x-resource-cpu", "4"),
            ("x-resource-memory", "8589934592"),
            ("x-resource-storage", "200Gi"),
            ("x-resource-swap", "17179869184"),
        ]))
        .expect("valid headers")
        .expect("some resources");
        assert_eq!(parsed.cpu.as_deref(), Some("4"));
        assert_eq!(parsed.memory.as_deref(), Some("8589934592"));
        assert_eq!(parsed.storage.as_deref(), Some("200Gi"));
        assert_eq!(parsed.ephemeral_storage, None);
    }

    #[test]
    fn body_resources_take_priority_over_headers_field_by_field() {
        let body = ResourceLimits {
            cpu: Some("8".into()),
            memory: None,
            storage: None,
            ephemeral_storage: Some("20Gi".into()),
        };
        let header = parse_header_resources(&headers(&[
            ("x-resource-cpu", "2"),
            ("x-resource-memory", "6442450944"),
            ("x-resource-storage", "100Gi"),
        ]))
        .expect("valid headers");
        let (merged, storage_from_header) =
            merge_request_resource_limits(Some(&body), header.as_ref());
        assert!(
            storage_from_header,
            "body omitted storage so header supplies it"
        );
        let merged = merged.expect("merged resources");
        assert_eq!(merged.cpu.as_deref(), Some("8"), "body cpu wins");
        assert_eq!(
            merged.memory.as_deref(),
            Some("6442450944"),
            "header fills missing memory"
        );
        assert_eq!(
            merged.storage.as_deref(),
            Some("100Gi"),
            "header fills missing storage"
        );
        assert_eq!(merged.ephemeral_storage.as_deref(), Some("20Gi"));

        let explicit_body = ResourceLimits {
            cpu: None,
            memory: None,
            storage: Some("50Gi".into()),
            ephemeral_storage: None,
        };
        let (merged, storage_from_header) =
            merge_request_resource_limits(Some(&explicit_body), header.as_ref());
        assert!(
            !storage_from_header,
            "explicit body storage keeps shrink-rejected semantics"
        );
        assert_eq!(
            merged.expect("merged").storage.as_deref(),
            Some("50Gi"),
            "body storage wins header"
        );
    }

    #[test]
    fn invalid_header_fails_fast_with_resource_limit_code() {
        for (pairs, expected) in [
            (
                &[("x-resource-memory", "not-a-number")][..],
                "must be a finite",
            ),
            (&[("x-resource-cpu", "200")][..], "cannot exceed 128"),
            (&[("x-resource-storage", "bad")][..], "invalid storage_size"),
        ] {
            let error = parse_header_resources(&headers(pairs))
                .expect_err("invalid header must be rejected");
            let AppError::Structured(detail) = error else {
                panic!("structured error expected");
            };
            assert_eq!(detail.code, shared_types::ERR_INVALID_RESOURCE_LIMITS);
            let message = detail.internal_message.unwrap_or_default();
            assert!(message.contains(expected), "{message}");
        }
    }

    #[test]
    fn absent_or_swap_only_headers_parse_to_none() {
        assert!(
            parse_header_resources(&HeaderMap::new())
                .expect("empty headers")
                .is_none()
        );
        assert!(
            parse_header_resources(&headers(&[("x-resource-swap", "17179869184")]))
                .expect("valid swap-only header")
                .is_none(),
            "Userapp has no swap field; swap-only header must not trigger a resource update"
        );
    }
}
