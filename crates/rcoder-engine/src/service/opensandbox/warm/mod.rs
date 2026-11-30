//! 温池：每个模板保持若干个"已经就绪、还没有主"的实例，create 命中时直接认领，不再等 Pod 启动。
//!
//! 设计稿：`specs/opensandbox-warm-pool/WARM-POOL.md`。要点：
//! - 保温实例走与冷启动**同一段**代码建出来（[`super::create::start_pod`] 建 Pod、
//!   [`super::create::wait_ready`] 等调度并验证 execd 的鉴权链），成功后进 `WarmReady` 而不是 `Running`。
//!   它只属于系统租户、不挂任何 API key，Pod 里没有任何租户数据，对租户的每个请求都表现为不存在；
//!   用一次就销毁，不回收复用。
//! - 认领是一条 CAS（`WarmReady → Pending`，一次写全租户数据），之后才做有副作用的事：Pod 截止时间、
//!   env 文件、再验一遍鉴权链、`mark_running`。任一步失败就回收这个实例、回落冷启动（[`claim`]）。
//! - K8s 只允许把运行中 Pod 的 `activeDeadlineSeconds` 往下调：保温时按"闲置窗口 + 模板存活上限"给足，
//!   认领时下调到"认领时刻 + 生命周期"。
//! - 闲置到期由回收器收；模板升了修订号、从配置里拿掉或者温池被关掉时，立刻回收旧的。
//! - 补池失败按模板退避：节点放不下的时候不能每一轮都去试、每一轮都留一条 Failed 的行（[`replenish`]）。
//! - 池子里少了一个（认领、认领失败、回收）就叫醒补池器；补池器收到停止信号时把在建的那一个当场收尾。

mod claim;
mod replenish;
#[cfg(test)]
mod tests;

use std::time::Duration;

use shared_types::sandbox::{
    OpensandboxCreateRequest, OpensandboxInstanceRecord, OpensandboxSandboxView,
    OpensandboxTemplateSpec, SandboxPrincipal,
};

use super::OpensandboxManager;
use super::lifecycle;
use crate::config::OpensandboxSandboxConfig;

use claim::{Claimed, claim_eligible};
#[cfg(test)]
pub(in crate::service::opensandbox) use replenish::Backoff;
pub(super) use replenish::run;

/// 保温实例的租户名。保留字：配置里的 API key 不能用这个租户（组装时拒绝）。
pub(super) const WARM_POOL_TENANT: &str = "_warm_pool";
/// 闲置窗口的下限（秒）。再短的话实例刚就绪就到期，池子补不满。
const MIN_IDLE_TTL_SECONDS: i64 = 60;
/// 认领的总预算。超过了就放手、回落冷启动：不能让一次卡住的认领吃掉冷启动的预算。
const CLAIM_BUDGET: Duration = Duration::from_secs(5);
/// 认领超时之后留在被放弃的那一行上的原因。
pub(super) const CLAIM_TIMEOUT_REASON: &str = "warm claim exceeded its budget";
/// 认领时每个探测最多试几次（探测没打成不算结论）。
const CLAIM_PROBE_ATTEMPTS: usize = 3;
/// 补池失败退避的上限。
const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// 一个模板（的某个修订）要保温到多少个。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WarmTarget {
    pub template_id: String,
    pub revision: i64,
    pub target: usize,
}

impl WarmTarget {
    fn key(&self) -> (String, i64) {
        (self.template_id.clone(), self.revision)
    }
}

/// 温池的运行参数，组装时从配置算出来。`targets` 为空 = 没开。
#[derive(Debug, Clone, Default)]
pub(super) struct WarmSettings {
    idle_ttl: Duration,
    replenish_interval: Duration,
    targets: Vec<WarmTarget>,
    /// 温池实例的低优先级类；认领后沿用（Pod 的 priorityClassName 不可变）。
    pub(super) priority_class_name: Option<String>,
}

impl WarmSettings {
    pub fn enabled(&self) -> bool {
        !self.targets.is_empty()
    }

    /// 这个模板的当前修订在保温清单里吗？
    fn target_for(&self, spec: &OpensandboxTemplateSpec) -> Option<&WarmTarget> {
        self.targets.iter().find(|target| {
            target.template_id == spec.template_id && target.revision == spec.revision
        })
    }

    /// 这一列温池实例还该留着吗：它所属的（模板, 修订）仍在保温清单里。
    pub(super) fn keeps(&self, record: &OpensandboxInstanceRecord) -> bool {
        self.targets.iter().any(|target| {
            target.template_id == record.template_id && target.revision == record.template_revision
        })
    }
}

impl OpensandboxManager {
    /// 池子里少了一个（被认领、认领失败、被回收）：叫醒补池器马上看水位，不等下一个周期。
    pub(super) fn warm_slot_freed(&self) {
        self.warm_refill.notify_one();
    }

    /// 补池器收到停止信号了：在建的保温实例不再等到就绪。
    pub(super) fn stop_warm_spawns(&self) {
        self.warm_stop.send_replace(true);
    }

    /// 停止信号发出过没有：发过的话补池器不再开新的。
    pub(super) fn warm_spawns_stopped(&self) -> bool {
        *self.warm_stop.borrow()
    }

    /// 停止信号来了就完成的 future；已经发过就立刻完成。
    pub(super) fn warm_stop_signal(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut stop = self.warm_stop.subscribe();
        async move {
            let _unused = stop.wait_for(|&stopped| stopped).await;
        }
    }
}

/// 从配置算出温池参数，并拦下配错的组合。
pub(super) fn settings(config: &OpensandboxSandboxConfig) -> Result<WarmSettings, String> {
    let pool = &config.warm_pool;
    if pool.idle_ttl_seconds < MIN_IDLE_TTL_SECONDS {
        return Err(format!(
            "opensandbox_sandbox.warm_pool.idle_ttl_seconds must be at least {MIN_IDLE_TTL_SECONDS}"
        ));
    }
    if pool.replenish_interval_seconds == 0 {
        return Err(
            "opensandbox_sandbox.warm_pool.replenish_interval_seconds must be greater than 0"
                .to_string(),
        );
    }
    let mut targets = Vec::new();
    for template in &config.templates {
        if template.warm_target == 0 {
            continue;
        }
        if !pool.enabled {
            return Err(format!(
                "opensandbox_sandbox.templates: {:?}: warm_target {} requires opensandbox_sandbox.warm_pool.enabled = true",
                template.template_id, template.warm_target
            ));
        }
        if !template.enabled {
            return Err(format!(
                "opensandbox_sandbox.templates: {:?}: warm_target is set but the template is disabled",
                template.template_id
            ));
        }
        targets.push(WarmTarget {
            template_id: template.template_id.clone(),
            revision: template.revision,
            target: usize::try_from(template.warm_target).map_err(|_| {
                format!(
                    "opensandbox_sandbox.templates: {:?}: warm_target is too large",
                    template.template_id
                )
            })?,
        });
    }
    Ok(WarmSettings {
        idle_ttl: Duration::from_secs(pool.idle_ttl_seconds as u64),
        replenish_interval: Duration::from_secs(pool.replenish_interval_seconds),
        targets,
        priority_class_name: pool.priority_class_name.clone(),
    })
}

/// 可以认领的实例：模板与修订对得上、没有主、闲置期还没过。
///
/// 过了闲置期的不能认领：认领要把 Pod 的截止时间往下调到"认领时刻 + 生命周期"，闲置太久的话这是往上调，
/// K8s 会拒。它们本来就等着回收器来收。
fn is_claimable(
    record: &OpensandboxInstanceRecord,
    spec: &OpensandboxTemplateSpec,
    now: i64,
) -> bool {
    record.template_id == spec.template_id
        && record.template_revision == spec.revision
        && record.tenant_id == WARM_POOL_TENANT
        && record.key_id.is_none()
        && record.expires_at_us.is_some_and(|expires| expires > now)
}

/// create 的快路径：从温池认领一个实例。`Some` = 认领成功；`None` = 不适用或者没认成，调用方走冷启动。
///
/// 只认模板默认规格的请求：保温实例是按默认规格建的（Guaranteed），改不了。
pub(super) async fn claim(
    manager: &OpensandboxManager,
    principal: &SandboxPrincipal,
    spec: &OpensandboxTemplateSpec,
    request: &OpensandboxCreateRequest,
    ttl_seconds: i64,
) -> Option<OpensandboxSandboxView> {
    manager.warm.target_for(spec)?;
    let uses_default_size = request
        .cpu_millicores
        .is_none_or(|cpu| cpu == spec.default_cpu_millicores)
        && request
            .memory_mib
            .is_none_or(|memory| memory == spec.default_memory_mib);
    if !uses_default_size {
        return None;
    }
    let claimed = Claimed::default();
    match tokio::time::timeout(
        CLAIM_BUDGET,
        claim_eligible(manager, principal, spec, request, ttl_seconds, &claimed),
    )
    .await
    {
        Ok(view) => view,
        Err(_) => {
            // 认领到一半超时：已经落库的那一行立刻收回来（行上写了租户，按租户身份销毁），
            // 不等回收器。销毁对 Pending 和 Running 都生效——"落 Running 已提交、结果还没读回"
            // 的瞬间超时，也不会留下一个调用方并不知道 id 的沙箱。
            if let Some(sandbox_id) = claimed.get()
                && let Err(error) = lifecycle::revoke_owned(
                    manager,
                    principal,
                    sandbox_id,
                    Some(CLAIM_TIMEOUT_REASON),
                )
                .await
            {
                tracing::warn!(
                    sandbox_id,
                    code = error.code,
                    "opensandbox warm: 认领超时，收回实例失败；行上带着创建预算，由回收器收敛"
                );
            }
            // 认领到的那一个回不了池子。
            manager.warm_slot_freed();
            tracing::warn!(
                template = %spec.template_id,
                budget_secs = CLAIM_BUDGET.as_secs(),
                "opensandbox warm: 认领超过预算，回落冷启动"
            );
            None
        }
    }
}

#[cfg(test)]
pub(super) mod test_support {
    use std::time::Duration;

    use super::OpensandboxManager;
    use super::WarmTarget;
    use super::replenish::Backoff;

    /// 这个模板的退避状态：`(连续失败次数, 还要等多久)`；没在退避就是 `None`。
    pub fn backoff_state(
        backoff: &Backoff,
        template_id: &str,
        revision: i64,
    ) -> Option<(u32, Duration)> {
        backoff.remaining(&WarmTarget {
            template_id: template_id.to_string(),
            revision,
            target: 0,
        })
    }

    /// 跑一轮补池（补池器每个周期做的就是它）。
    pub async fn reconcile(manager: &OpensandboxManager, backoff: &mut Backoff) {
        super::replenish::reconcile(manager, backoff).await;
    }
}
