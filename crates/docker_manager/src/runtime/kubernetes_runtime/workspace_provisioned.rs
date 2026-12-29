//! 申请空间：per-agent PVC 的容量，给资源接口的 `disk.provisioned_bytes` 用。
//!
//! 只展示：不参与可用空间和使用率的计算，也不拿来判断一个样本合不合理。卷扩容
//! 之后这里的数字要等下一次刷新才跟上，这段时间文件系统采样里的总量可能比它
//! 大，这是正常的。
//!
//! 读缓存走通用的观测缓存（规则见 `observation_cache`）。这里的后台查询只是一次
//! kube API 的 GET，没有本地资源，关闭时直接放弃即可，不需要收尾。
//!
//! 缓存属于一个运行时实例，实例里的命名空间是常量，所以键只需要 PVC 名。

use std::sync::Arc;
use std::time::Duration;

use k8s_openapi::api::core::v1::PersistentVolumeClaim;
use kube::{Api, Client};

use crate::runtime::observation_cache::{Closing, Loader, ObservationCache, RefreshPolicy};

/// 一次 PVC 查询的总预算，含 SDK 内部的重试等待。
const QUERY_BUDGET: Duration = Duration::from_secs(2);
/// 同时在跑的 PVC 查询上限。
const MAX_CONCURRENT_QUERIES: usize = 4;

/// 给 `KubernetesRuntime::new` 用：接上真实 kube 客户端的申请空间缓存。
pub(super) fn provisioned_cache(client: Client, namespace: String) -> ObservationCache<u64> {
    let loader: Arc<Loader<u64>> = Arc::new(move |pvc_name, closing| {
        let client = client.clone();
        let namespace = namespace.clone();
        Box::pin(query_capacity(client, namespace, pvc_name, closing))
    });
    ObservationCache::new(RefreshPolicy::standard(MAX_CONCURRENT_QUERIES), loader)
}

async fn query_capacity(
    client: Client,
    namespace: String,
    pvc_name: String,
    mut closing: Closing,
) -> Result<u64, String> {
    let lookup = tokio::time::timeout(QUERY_BUDGET, fetch_capacity(&client, &namespace, &pvc_name));
    tokio::select! {
        result = lookup => match result {
            Ok(result) => result,
            Err(_) => Err(format!(
                "get PVC '{pvc_name}' did not return within the {} ms query budget",
                u64::try_from(QUERY_BUDGET.as_millis()).unwrap_or(u64::MAX)
            )),
        },
        _ = closing.wait() => Err(format!(
            "lookup of PVC '{pvc_name}' abandoned: the runtime is shutting down"
        )),
    }
}

async fn fetch_capacity(client: &Client, namespace: &str, pvc_name: &str) -> Result<u64, String> {
    let pvcs: Api<PersistentVolumeClaim> = Api::namespaced(client.clone(), namespace);
    match pvcs.get_opt(pvc_name).await {
        Ok(Some(pvc)) => pvc_capacity(&pvc)
            .ok_or_else(|| format!("PVC '{pvc_name}' has no usable status.capacity.storage")),
        Ok(None) => Err(format!("PVC '{pvc_name}' not found")),
        Err(error) => Err(format!("get PVC '{pvc_name}' failed: {error}")),
    }
}

/// `status.capacity.storage` 换成字节。
///
/// 取的是已分配的容量，不是 `spec.resources.requests` 里正在申请的值。零、缺字段、
/// 认不出的写法都算没有，不回退到申请值，也不写死默认大小。
fn pvc_capacity(pvc: &PersistentVolumeClaim) -> Option<u64> {
    let raw = pvc.status.as_ref()?.capacity.as_ref()?.get("storage")?;
    shared_types::parse_memory_quantity(&raw.0).filter(|bytes| *bytes > 0)
}

#[cfg(test)]
mod tests;
