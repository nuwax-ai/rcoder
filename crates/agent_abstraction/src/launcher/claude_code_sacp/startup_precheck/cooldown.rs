//! 冷却与并发去重：同一（协议、地址、模型、密钥身份）在窗口内只探测一次。
//!
//! 用 moka 的 `try_get_with`：窗口内的结果直接复用；并发到达的同键请求只有先到者发
//! 请求，其余等待并共享其结果；先到者被取消时后到者会自己重新发起。失败的结果同样缓存，
//! 否则接口异常时每次重试都会再打一次。
//!
//! 去重只保证“同一时刻每个键至多一个在途的探测”，不保证上游只收到一次请求：先到者的请求
//! 已经被上游受理后才被取消时，后到者的接管会让上游再收到一次。

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::model_probe::{self, ModelProbeReport};
use super::target::{CooldownKey, ModelProbeTarget};

/// 冷却缓存的条目上限：不同（地址、模型、密钥）组合远少于这个数，只是防御性上限
const MAX_ENTRIES: u64 = 500;

/// 本次启动拿到的模型探测结论从哪来
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProbeSource {
    /// 本次启动发出了探测请求
    Fresh,
    /// 共享了同时进行的另一次探测的结果
    Shared,
    /// 复用了冷却窗口内最近一次的结果
    Cooldown { age: Duration },
}

#[derive(Clone, Debug)]
pub(super) struct ModelProbeCooldown(moka::future::Cache<CooldownKey, Arc<ModelProbeReport>>);

impl ModelProbeCooldown {
    pub(super) fn new(ttl: Duration) -> Self {
        Self(
            moka::future::Cache::builder()
                .time_to_live(ttl)
                .max_capacity(MAX_ENTRIES)
                .build(),
        )
    }

    pub(super) async fn probe(
        &self,
        key: CooldownKey,
        target: &ModelProbeTarget,
        http: &reqwest::Client,
    ) -> (ProbeSource, Arc<ModelProbeReport>) {
        if let Some(report) = self.0.get(&key).await {
            return (ProbeSource::Cooldown { age: report.age() }, report);
        }
        // 只有真正被轮询到的那个 init 会置位，据此区分“自己发的请求”和“共享别人的结果”
        let computed = Arc::new(AtomicBool::new(false));
        let init = {
            let computed = Arc::clone(&computed);
            async move {
                computed.store(true, Ordering::SeqCst);
                Ok::<_, Infallible>(Arc::new(model_probe::probe_once(target, http).await))
            }
        };
        match self.0.try_get_with(key, init).await {
            Ok(report) => {
                let source = if computed.load(Ordering::SeqCst) {
                    ProbeSource::Fresh
                } else {
                    ProbeSource::Shared
                };
                (source, report)
            }
            // init 恒为 Ok，这个分支只为满足 try_get_with 的签名
            Err(never) => match *never {},
        }
    }
}
