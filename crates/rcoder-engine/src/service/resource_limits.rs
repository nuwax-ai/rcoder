//! 容器资源限额的统一解析（单一真源）。
//!
//! 所有创建 agent 容器的入口（`/chat`、`/computer/chat`、`/pod/ensure`、
//! `/pod/restart`，以及文件转发层的唤醒 ensure）都必须经这里取最终生效的限额，
//! 避免"同一用户两条创建路径拿到不同 limits"（OOM 行为分裂 + 双真源）。

use docker_manager::runtime_selection::RuntimeType;
use shared_types::{AppError, ServiceResourceLimits, ServiceType};
use tracing::{error, info, warn};

use crate::app_state::AppState;

/// 解析最终生效的资源限制：API 入参优先，缺失字段回退到 configmap 中
/// 该 service_type 的默认配置。
///
/// 背景：Backend 调用容器创建相关接口（`/chat`、`/computer/chat`、`/pod/ensure`、
/// `/pod/restart`）时通常不传 `resource_limits`，直接用 `None` 创建 Pod 会得到
/// 无 requests/limits 的容器（K8s 下 resources 全空）。这里以
/// 默认资源限制的来源按运行时分家（docker/k8s 完全分家 + Fail Fast）:
/// - **K8s 模式**:`kubernetes_config.services[].resource_limits` 是 agent 容器**唯一真源**;
///   service 未配置 → 直接报错(拒绝降级 docker_config,避免"改了 k8s 配置却不生效"的双份真源困惑)。
/// - **Docker 模式**:读 `docker_config.multi_image_config`（K8s 段对 docker 无意义）。
///
/// 无论来源，最终都与 API 显式传入的 `api_limits` 经 `merge_with` 做字段级合并——
/// API 字段优先，未传字段回退默认值。
///
/// 公共核心：直接接受 `ServiceResourceLimits`，所有入口（`/chat`、`/computer/chat`、
/// `/pod/ensure`、`/pod/restart`）统一用 `ServiceResourceLimits`，直接复用本函数。
pub fn resolve_resource_limits_from_config(
    state: &AppState,
    service_type: &ServiceType,
    api_limits: Option<ServiceResourceLimits>,
) -> Result<Option<ServiceResourceLimits>, AppError> {
    // docker/k8s 完全分家 + Fail Fast:
    // - K8s 模式:kubernetes_config.resource_limits 是 agent 容器唯一真源。service 未配置 =
    //   配置错误,直接报错(拒绝降级 docker_config,避免双份真源困惑)。
    // - Docker 模式:读 docker_config(K8s 段对 docker 无意义)。
    let (default_limits, default_source) = if RuntimeType::from_env().is_kubernetes() {
        let k8s_limits = state
            .config
            .kubernetes_config
            .as_ref()
            .and_then(|kc| kc.get_service_config(service_type))
            .map(|sc| sc.resource_limits.clone());
        match k8s_limits {
            Some(l) => (Some(l), "k8s_config"),
            None => {
                error!(
                    "[RESOURCE_LIMITS] K8s 模式下 kubernetes_config 未配置 service {:?} 的 \
                     resource_limits,拒绝降级到 docker_config(完全分家)。请在 config.yml 的 \
                     kubernetes_config.services 段补全该 service。",
                    service_type
                );
                return Err(AppError::with_message(
                    shared_types::error_codes::ERR_VALIDATION,
                    format!(
                        "K8s mode requires resource_limits for service {service_type:?} in kubernetes_config.services"
                    ),
                ));
            }
        }
    } else {
        // 注意：get_multi_image_config 返回 owned MultiImageConfig，需先绑定再借用，
        // clone 出 owned ServiceResourceLimits，避免悬垂引用。
        let docker_limits = state.config.docker_config.as_ref().and_then(|dc| {
            let multi_config = dc.get_multi_image_config();
            multi_config
                .get_service_config(service_type)
                .map(|c| c.resource_limits.clone())
        });
        (docker_limits, "docker_config")
    };

    // 来源标记，便于排查“资源限制静默丢失”问题（none=Pod 将无 resources，需警惕）
    let source = match (&default_limits, &api_limits) {
        (Some(_), Some(_)) => format!("merged(api+{default_source})"),
        (Some(_), None) => default_source.to_string(),
        (None, Some(_)) => "api".to_string(),
        (None, None) => "none".to_string(),
    };

    // 字段级合并：API 字段优先，None 回退默认值
    let result = match (default_limits, api_limits) {
        (Some(default), Some(api)) => Some(default.merge_with(&api)),
        (Some(default), None) => Some(default),
        (None, api) => api,
    };

    // swap 规整:swap < memory 时自动上调到 memory × 2(上游误传兜底,见
    // ServiceResourceLimits::normalize_swap)。在 merge 之后做,基于最终生效值判断。
    let (result, swap_fixed) = match result {
        Some(rl) => {
            let (fixed, changed) = rl.normalize_swap();
            (Some(fixed), changed)
        }
        None => (None, false),
    };
    if swap_fixed && let Some(ref r) = result {
        warn!(
            "[RESOURCE_LIMITS] service_type={:?}: swap < memory,自动修正 swap = memory × 2 \
             (memory={:.1}Gi → swap={:.1}Gi)",
            service_type,
            r.memory.unwrap_or(0.0) / 1024.0 / 1024.0 / 1024.0,
            r.swap.unwrap_or(0.0) / 1024.0 / 1024.0 / 1024.0,
        );
    }

    // 记录最终生效的 memory/cpu（仅这两个字段进 K8s container resources；
    // swap_limit/storage_size 不进 container resources，故不在此记录）
    let mem = result
        .as_ref()
        .and_then(|l| l.memory)
        .map(|b| format!("{:.1}Gi", b / 1024.0 / 1024.0 / 1024.0));
    let cpu = result.as_ref().and_then(|l| l.cpu);
    info!(
        "[RESOURCE_LIMITS] service_type={:?}, source={}, memory={}, cpu={}",
        service_type,
        source,
        mem.as_deref().unwrap_or("none"),
        cpu.map(|c| c.to_string()).as_deref().unwrap_or("none"),
    );

    Ok(result)
}

/// 验证入口传入的资源限制（`/pod/ensure`、`/pod/restart` 与文件转发层 header 共用）。
///
/// 边界与 `/pod/ensure` 历史行为一致：CPU >0 且 ≤128 核、内存 512MB–128GB、
/// swap ≥512MB、storage 走 `validate_k8s_storage_size`（1Gi–100Ti）。范围外的值
/// 必须由调用方 fail-fast 拒绝，不能落成建容器阶段的通用失败。
///
/// # 返回
/// Ok(()) 验证通过，Err(String) 返回错误信息
pub fn validate_resource_limits(limits: &ServiceResourceLimits) -> Result<(), String> {
    // 验证 CPU 限制
    if let Some(cpu) = limits.cpu {
        if cpu <= 0.0 {
            return Err("cpu must be greater than 0".to_string());
        }
        if cpu > 128.0 {
            return Err("cpu cannot exceed 128 cores".to_string());
        }
    }

    // 验证内存限制
    if let Some(memory) = limits.memory {
        if memory < 512_000_000.0 {
            return Err("memory must be at least 512MB".to_string());
        }
        if memory > 128_000_000_000.0 {
            return Err("memory cannot exceed 128GB".to_string());
        }
    }

    // 验证 swap 下限。
    // 注:swap 与 memory 的关系不再校验——改为 resolve 阶段 normalize_swap 自动规整
    // (swap < memory 时上调到 memory × 2),避免上游误传 swap<memory 直接阻塞业务。
    if let Some(swap) = limits.swap
        && swap < 512_000_000.0
    {
        return Err("swap must be at least 512MB".to_string());
    }

    // 验证 storage_size 格式（K8s 资源格式）
    if let Some(ref storage_size) = limits.storage_size {
        container_runtime_api::validate_k8s_storage_size(storage_size)?;
    }

    Ok(())
}

/// 已统一解析并校验的请求级资源规格 header（中间件写入 request extensions，
/// handler / 转发层直接复用，避免各入口重复解析）。
#[derive(Debug, Clone)]
pub struct ResourceLimitHeaders(Result<Option<ServiceResourceLimits>, String>);

impl ResourceLimitHeaders {
    /// 解析并校验当前请求的 `x-resource-*` header；无 header 时得到 `Ok(None)`。
    pub fn parse(headers: &axum::http::HeaderMap) -> Self {
        let parsed = shared_types::parse_resource_limit_headers(headers).and_then(|limits| {
            if let Some(ref limits) = limits {
                validate_resource_limits(limits)?;
            }
            Ok(limits)
        });
        Self(parsed)
    }

    /// 与接口显式传入的 `request_limits` 按字段合并：请求显式字段 > header 字段。
    /// 返回值再由调用方交给 [`resolve_resource_limits_from_config`] 回落配置。
    pub fn merged_with(
        &self,
        request_limits: Option<ServiceResourceLimits>,
    ) -> Result<Option<ServiceResourceLimits>, String> {
        let header_limits = self.0.clone()?;
        Ok(match (header_limits, request_limits) {
            (Some(header_limits), Some(request_limits)) => {
                Some(header_limits.merge_with(&request_limits))
            }
            (Some(header_limits), None) => Some(header_limits),
            (None, request_limits) => request_limits,
        })
    }
}

impl<S> axum::extract::FromRequestParts<S> for ResourceLimitHeaders
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(parts
            .extensions
            .get::<Self>()
            .cloned()
            .unwrap_or_else(|| Self::parse(&parts.headers)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod header_merge_tests {
        use super::*;
        use axum::http::{HeaderMap, HeaderValue};

        fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
            let mut map = HeaderMap::new();
            for (name, value) in pairs {
                map.insert(
                    axum::http::HeaderName::from_bytes(name.as_bytes()).expect("header name"),
                    HeaderValue::from_str(value).expect("header value"),
                );
            }
            map
        }

        #[test]
        fn explicit_request_fields_override_header_fields() {
            let request = ServiceResourceLimits {
                memory: Some(8_589_934_592.0),
                cpu: Some(8.0),
                ..Default::default()
            };
            let merged = ResourceLimitHeaders::parse(&headers(&[
                ("x-resource-memory", "6442450944"),
                ("x-resource-cpu", "4"),
                ("x-resource-swap", "17179869184"),
                ("x-resource-storage", "50Gi"),
            ]))
            .merged_with(Some(request))
            .expect("valid headers")
            .expect("some limits");
            assert_eq!(merged.memory, Some(8_589_934_592.0), "request memory wins");
            assert_eq!(merged.cpu, Some(8.0), "request cpu wins");
            assert_eq!(merged.swap, Some(17_179_869_184.0), "header fills missing");
            assert_eq!(merged.storage_size.as_deref(), Some("50Gi"));
            assert_eq!(merged.ephemeral_storage_limit, None);
        }

        #[test]
        fn no_request_limits_uses_headers_and_absent_headers_stay_none() {
            let from_headers =
                ResourceLimitHeaders::parse(&headers(&[("x-resource-memory", "6442450944")]))
                    .merged_with(None)
                    .expect("valid")
                    .expect("some");
            assert_eq!(from_headers.memory, Some(6_442_450_944.0));

            assert!(
                ResourceLimitHeaders::parse(&HeaderMap::new())
                    .merged_with(None)
                    .expect("empty")
                    .is_none()
            );
        }

        #[test]
        fn invalid_header_fails_fast_even_when_request_field_would_override_it() {
            let request = ServiceResourceLimits {
                memory: Some(8_589_934_592.0),
                ..Default::default()
            };
            let error =
                ResourceLimitHeaders::parse(&headers(&[("x-resource-memory", "not-a-number")]))
                    .merged_with(Some(request))
                    .expect_err("malformed header must be rejected");
            assert!(error.contains("must be a finite"), "{error}");

            let error = ResourceLimitHeaders::parse(&headers(&[("x-resource-cpu", "200")]))
                .merged_with(None)
                .expect_err("out of range header must be rejected");
            assert!(error.contains("cannot exceed 128"), "{error}");
        }
    }

    #[test]
    fn validate_accepts_in_bounds_limits_and_none() {
        assert!(validate_resource_limits(&ServiceResourceLimits::default()).is_ok());
        let limits = ServiceResourceLimits {
            memory: Some(4_294_967_296.0),
            cpu: Some(2.0),
            swap: Some(6_442_450_944.0),
            storage_size: Some("100Gi".to_string()),
            ephemeral_storage_limit: None,
        };
        assert!(validate_resource_limits(&limits).is_ok());
    }

    #[test]
    fn validate_rejects_out_of_range_or_malformed_limits() {
        for (limits, expected) in [
            (
                ServiceResourceLimits {
                    cpu: Some(0.0),
                    ..Default::default()
                },
                "cpu must be greater than 0",
            ),
            (
                ServiceResourceLimits {
                    cpu: Some(129.0),
                    ..Default::default()
                },
                "cpu cannot exceed 128 cores",
            ),
            (
                ServiceResourceLimits {
                    memory: Some(511_000_000.0),
                    ..Default::default()
                },
                "memory must be at least 512MB",
            ),
            (
                ServiceResourceLimits {
                    memory: Some(128_000_000_001.0),
                    ..Default::default()
                },
                "memory cannot exceed 128GB",
            ),
            (
                ServiceResourceLimits {
                    swap: Some(511_000_000.0),
                    ..Default::default()
                },
                "swap must be at least 512MB",
            ),
            (
                ServiceResourceLimits {
                    storage_size: Some("bad".to_string()),
                    ..Default::default()
                },
                "invalid storage_size",
            ),
        ] {
            let error = validate_resource_limits(&limits).expect_err("must reject");
            assert!(error.contains(expected), "{error}");
        }
    }
}
