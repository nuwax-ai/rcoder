//! 补池器：让每个模板的保温实例保持在目标数量，并把不再该保温的回收掉。
//!
//! 每一轮先回收"不再对得上保温清单"的实例（模板升了修订号、从配置里拿掉、停用，或者温池被关掉），
//! 再把超过目标数量的收掉，最后给每个模板补到目标数量。
//! 水位把"正在建"的实例也算上：建一个要几秒，不算的话下一个周期会重复补。
//! 补池失败按模板退避。池子里少了一个（被认领、被回收）就被叫醒，马上看水位。
//!
//! 超额是这样来的：滚动发布时新旧两个 rcoder 进程短暂并存，各看各的水位、各补各的
//! （水位写在一个库里，但两边同时读到"缺一个"就都会补）。多出来的如果只靠闲置到期来收，
//! 每次发布后都要多占一个闲置窗口的资源。
//!
//! 收到停止信号时，正在建的那个当场收尾，不给下一个进程留一条"创建中"的行：
//! 那样的行要占到创建预算才被收，这期间它算在水位里，池子不补。
//!
//! 只有池子的 owner 才按本进程配置排水、裁超额、补池（PG session advisory lock）。所有权在每个会改池子的
//! 动作之前都再看一眼，不只是一轮开头：一轮可能跑好几分钟，中间锁会话断了、另一个进程接了手，这一轮剩下的
//! 就不再发起，留给接手的那一个。已经发出去的回收做到底；等到一半的建池会建完（水位把它算在内，
//! 接手的一方不会为它多建），之后由 owner 按自己的配置决定留不留。发现失锁要等到下一次保活探测（约 5 秒），
//! 这段时间里本进程仍按 owner 行事。

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use shared_types::sandbox::{
    OpensandboxInstanceRecord, OpensandboxInstanceState, OpensandboxTemplateSpec,
    SandboxStoreError, sha256_hex,
};

use super::super::{
    MICROS_PER_SECOND, OpensandboxManager, create, now_us, random_id, random_token,
    reaper::Retirement,
};
use super::{WARM_POOL_TENANT, WarmTarget};
use crate::service::warm_backoff::SpawnBackoff;

#[cfg(test)]
pub(super) use crate::service::warm_backoff::backoff_delay;

/// 补池失败的退避：按（模板, 修订）记，从补池周期起每次翻倍，封顶 5 分钟；成功一次就清零。
#[derive(Debug, Default)]
pub(in crate::service::opensandbox) struct Backoff {
    inner: SpawnBackoff,
}

impl Backoff {
    fn blocks(&self, target: &WarmTarget) -> bool {
        self.inner.blocks(&target.template_id, target.revision)
    }

    fn reset(&mut self, target: &WarmTarget) {
        self.inner.reset(&target.template_id, target.revision);
    }

    fn slow_down(&mut self, target: &WarmTarget, base: Duration) {
        self.inner
            .slow_down(&target.template_id, target.revision, base);
    }

    /// 这个模板的退避状态：`(连续失败次数, 还要等多久)`；没在退避就是 `None`。
    #[cfg(test)]
    pub(super) fn remaining(&self, target: &WarmTarget) -> Option<(u32, Duration)> {
        self.inner.remaining(&target.template_id, target.revision)
    }
}

/// 某个模板正在保温的实例：系统租户、模板与修订相符、还没被认领（Pending = 正在建，WarmReady = 已就绪）。
/// 水位把"正在建"的也算上：建一个要几秒，不算的话下一个周期会重复补，池子溢出。
fn is_warming(record: &OpensandboxInstanceRecord, target: &WarmTarget) -> bool {
    record.tenant_id == WARM_POOL_TENANT
        && record.template_id == target.template_id
        && record.template_revision == target.revision
        && matches!(
            record.desired_state,
            OpensandboxInstanceState::Pending | OpensandboxInstanceState::WarmReady
        )
}

/// 建一个保温实例没成的原因。
#[derive(Debug)]
pub(super) enum SpawnError {
    /// 没建起来：行已经收尾（Failed，或删不掉 Pod 时转撤销中），这里是给补池器的原因。
    Failed(String),
    /// 补池器收到了停止信号，在建的这个当场收尾了（不算失败，不进退避）。
    Interrupted,
}

/// 建保温实例之前的准备：模板的当前修订、新令牌与它的密文。
/// 模板的当前修订已经不是要保温的那一个（新进程刚升过修订号）就建不出来。
async fn prepare(
    manager: &OpensandboxManager,
    target: &WarmTarget,
) -> Result<(OpensandboxTemplateSpec, String, String), String> {
    let spec = manager
        .store
        .get_template(&target.template_id)
        .await
        .map_err(|error| format!("the template cannot be read: {error}"))?
        .ok_or_else(|| "the template is not registered".to_string())?;
    if spec.revision != target.revision {
        return Err(format!(
            "the template is at revision {} but the pool keeps {}",
            spec.revision, target.revision
        ));
    }
    let execd_token = random_token();
    let encrypted = manager
        .cipher
        .encrypt(&execd_token)
        .map_err(|_| "the execd token cannot be encrypted".to_string())?;
    Ok((spec, execd_token, encrypted))
}

/// 建一个保温实例：落 Pending 行 → 建 Pod → 验证鉴权链 → WarmReady。
async fn spawn(manager: &OpensandboxManager, target: &WarmTarget) -> Result<(), SpawnError> {
    let (spec, execd_token, encrypted_execd_token) = match prepare(manager, target).await {
        Ok(prepared) => prepared,
        Err(reason) => return Err(SpawnError::Failed(reason)),
    };
    let started = Instant::now();
    let now = now_us();
    let record = OpensandboxInstanceRecord {
        sandbox_id: random_id(12),
        tenant_id: WARM_POOL_TENANT.to_string(),
        key_id: None,
        template_id: spec.template_id.clone(),
        template_revision: spec.revision,
        image: spec.image.clone(),
        image_digest: spec.image_digest.clone(),
        runtime_class: spec.runtime_class.clone(),
        // 保温实例按模板默认规格建；只认领给要默认规格的请求。
        cpu_millicores: spec.default_cpu_millicores,
        memory_mib: spec.default_memory_mib,
        execd_port: spec.execd_port,
        desired_state: OpensandboxInstanceState::Pending,
        instance_revision: 1,
        namespace: manager.namespace.clone(),
        // pod_name 稍后按最终的 sandbox_id 生成
        pod_name: String::new(),
        pod_uid: None,
        execd_token_hash: sha256_hex(&execd_token),
        encrypted_execd_token: Some(encrypted_execd_token),
        revoke_generation: 1,
        // 保温实例里没有任何租户数据：env 文件在认领时才写。
        env: Vec::new(),
        metadata: BTreeMap::new(),
        failure_reason: None,
        created_at_us: now,
        updated_at_us: now,
        ready_at_us: None,
        // 闲置窗口从 Pod 就绪之后才起算（`mark_warm_ready` 写）。
        expires_at_us: None,
        // Pod 自己的截止时间由它推出（见 `pod_lifetime_seconds`）。K8s 只允许之后往下调，
        // 所以现在就按"闲置窗口 + 模板存活上限"给足；认领时和闲置到期时间一起换成认领时刻起的值。
        hard_deadline_us: Some(
            now.saturating_add(
                (manager.warm.idle_ttl.as_secs() as i64)
                    .saturating_add(spec.ttl_max_seconds)
                    .saturating_mul(MICROS_PER_SECOND),
            ),
        ),
        create_deadline_us: now.saturating_add(manager.create_budget.as_micros() as i64),
        terminated_at_us: None,
    };
    let record = create::insert_with_unique_id(manager, record)
        .await
        .map_err(|error| {
            SpawnError::Failed(format!("the warm instance row cannot be inserted: {error}"))
        })?;

    // 第一段不打断（见 `create::start_pod`）：停在这里的停止信号，等 Pod 建出来再收尾。
    if let Err(failure) = create::start_pod(manager, &record).await {
        return Err(settle_failed(manager, &record, failure).await);
    }

    // 第二段等就绪：补池器要退出了就不再等。进程退出后没人推进这一行，留给下一个进程的是一条
    // 占着创建预算的"创建中"。Pod 已经在了，收得掉。
    let ready = tokio::select! {
        ready = create::wait_ready(manager, &record, &execd_token, started) => ready,
        _ = manager.warm_stop_signal() => {
            tracing::info!(
                sandbox_id = %record.sandbox_id,
                "opensandbox warm: 补池器停止，收掉正在建的保温实例"
            );
            manager
                .revoke_and_finish(&record, Retirement::CreateInterrupted)
                .await;
            return Err(SpawnError::Interrupted);
        }
    };

    match ready {
        Ok((pod_uid, _base)) => {
            let ready_at = now_us();
            manager
                .store
                .mark_warm_ready(
                    &record.sandbox_id,
                    record.instance_revision,
                    pod_uid.as_deref(),
                    ready_at.saturating_add(manager.warm.idle_ttl.as_micros() as i64),
                )
                .await
                .map(|_| ())
                .map_err(|error| match error {
                    // 行已经不归这一次保温：被回收器或重启对账接管了，Pod 由接管方删。
                    SandboxStoreError::Conflict(_) => SpawnError::Failed(
                        "the row was taken over while the instance was starting".to_string(),
                    ),
                    other => SpawnError::Failed(format!(
                        "the warm-ready state cannot be recorded: {other}"
                    )),
                })
        }
        Err(failure) => Err(settle_failed(manager, &record, failure).await),
    }
}

/// 没建起来：行收尾，把原因报给补池器。
async fn settle_failed(
    manager: &OpensandboxManager,
    record: &OpensandboxInstanceRecord,
    failure: create::CreateFailure,
) -> SpawnError {
    let reason = failure.reason.clone();
    let _unused = manager.fail_create(record, failure).await;
    SpawnError::Failed(reason)
}

/// 这一列里不再该保温的实例（模板升了修订号、从配置里拿掉、停用，或者温池被关掉）。
fn stale<'a>(
    records: &'a [OpensandboxInstanceRecord],
    manager: &OpensandboxManager,
) -> impl Iterator<Item = &'a OpensandboxInstanceRecord> {
    records.iter().filter(move |record| {
        record.desired_state == OpensandboxInstanceState::WarmReady && !manager.warm.keeps(record)
    })
}

/// 这一步还能不能按本进程配置动池子（见模块说明）：丢了就停，已经发出去的回收做到底。
/// 标记比锁本身晚一个保活周期，那段时间里仍会按 owner 行事。
fn owns_pool_for(manager: &OpensandboxManager, action: &str) -> bool {
    let owner = manager.warm_pool_ownership.is_owner();
    if !owner {
        tracing::info!(
            action,
            "opensandbox warm: ownership was lost during a pass; the rest is left to the new owner"
        );
    }
    owner
}

/// 关池排水要收的行：不再该保温的 WarmReady，以及还在建的系统租户 Pending 行。
///
/// 后者是另一个进程补到一半停下的（进程被强行结束，或者它已经丢了所有权）：没有任何人会再推进
/// 它，留着要占到创建预算，这期间它算在水位里。
fn drainable<'a>(
    records: &'a [OpensandboxInstanceRecord],
    manager: &'a OpensandboxManager,
) -> impl Iterator<Item = &'a OpensandboxInstanceRecord> {
    records.iter().filter(move |record| {
        (record.desired_state == OpensandboxInstanceState::WarmReady && !manager.warm.keeps(record))
            || (record.desired_state == OpensandboxInstanceState::Pending
                && record.tenant_id == WARM_POOL_TENANT)
    })
}

/// 不再该保温的实例立刻回收：镜像升级的时候不该让旧镜像再占一个闲置窗口。关池时也收还在建的
/// 保温实例（见 [`drainable`]）。
///
/// 返回这一轮里有没有被所有权检查拦下：`false` = 排到一半丢了所有权，剩下的没排，留给接手的那个进程。
/// `true` 不代表此刻还是 owner——最后一次回收之后才丢的、扫描本身失败的，都返回 `true`，调用方自己再看一眼。
async fn drain_stale(manager: &OpensandboxManager) -> bool {
    let records = match manager.store.list_non_terminal().await {
        Ok(records) => records,
        Err(error) => {
            tracing::warn!(error = %error, "opensandbox warm: 扫描实例失败，这一轮不动");
            return true;
        }
    };
    for record in drainable(&records, manager) {
        if !owns_pool_for(manager, "reap a stale warm instance") {
            return false;
        }
        let retirement = if record.desired_state == OpensandboxInstanceState::Pending {
            Retirement::CreateInterrupted
        } else {
            Retirement::WarmStale
        };
        manager.revoke_and_finish(record, retirement).await;
    }
    true
}

/// 补池器的一轮：先回收不再该保温的，再给每个模板补到目标数量（把"正在建"的也算进水位）。
pub(super) async fn reconcile(manager: &OpensandboxManager, backoff: &mut Backoff) {
    let records = match manager.store.list_non_terminal().await {
        Ok(records) => records,
        Err(error) => {
            tracing::warn!(error = %error, "opensandbox warm: 扫描实例失败，这一轮既不回收也不补");
            return;
        }
    };
    for record in stale(&records, manager) {
        if !owns_pool_for(manager, "reap a stale warm instance") {
            return;
        }
        manager
            .revoke_and_finish(record, Retirement::WarmStale)
            .await;
    }
    for target in &manager.warm.targets {
        // 补池器要退出了：这一轮不再开新的。（丢了所有权由下面每一步自己的检查拦住。）
        if manager.warm_spawns_stopped() {
            return;
        }
        let level = records
            .iter()
            .filter(|record| is_warming(record, target))
            .count();
        if level > target.target {
            // 多出来的收掉，先收到期最近的：它们本来就最该走。
            let mut excess: Vec<&OpensandboxInstanceRecord> = records
                .iter()
                .filter(|record| {
                    is_warming(record, target)
                        && record.desired_state == OpensandboxInstanceState::WarmReady
                })
                .collect();
            excess.sort_by_key(|record| record.expires_at_us);
            for record in excess.into_iter().take(level - target.target) {
                if !owns_pool_for(manager, "trim the excess") {
                    return;
                }
                manager
                    .revoke_and_finish(record, Retirement::WarmExcess)
                    .await;
            }
            continue;
        }
        // 退避只挡"新建"，不挡上面的排水与裁超额：配置变化或并发超额仍要立刻收敛。
        if backoff.blocks(target) {
            continue;
        }
        for _ in level..target.target {
            if !owns_pool_for(manager, "spawn a warm instance") {
                return;
            }
            match spawn(manager, target).await {
                Ok(()) => backoff.reset(target),
                Err(SpawnError::Interrupted) => return,
                Err(SpawnError::Failed(reason)) => {
                    tracing::warn!(
                        template = %target.template_id,
                        revision = target.revision,
                        level,
                        target = target.target,
                        reason,
                        "opensandbox warm: 保温实例没建起来，退避后再补"
                    );
                    backoff.slow_down(target, manager.warm.replenish_interval);
                    break;
                }
            }
        }
    }
}

/// 补池器的任务体：温池没开时只做一次清理（把上一份配置留下的保温实例收走）就退出。
pub(in crate::service::opensandbox) async fn run(
    manager: std::sync::Arc<OpensandboxManager>,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) {
    if !manager.warm.enabled() {
        // 关池也要先拿所有权：旧进程还按旧配置补池时，新进程不能现在就把池子收空。
        tracing::info!("opensandbox warm pool disabled, waiting for ownership before draining");
        loop {
            if manager.warm_pool_ownership.is_owner() {
                let drained = drain_stale(&manager).await
                    && match manager.store.list_non_terminal().await {
                        Ok(records) => drainable(&records, &manager).next().is_none(),
                        Err(error) => {
                            tracing::warn!(%error, "opensandbox warm pool disabled, drain verification failed");
                            false
                        }
                    };
                // 排到一半丢了所有权：剩下的留给接手的那个进程，等本进程再成为 owner 再排。
                let still_owner = manager.warm_pool_ownership.is_owner();
                if still_owner && drained {
                    if let Err(error) = manager.warm_pool_ownership.release().await {
                        tracing::warn!(%error, "opensandbox warm pool disabled, release ownership failed");
                    }
                    break;
                }
                if still_owner {
                    tracing::warn!(
                        "opensandbox warm pool disabled, stale warm rows remain; retrying"
                    );
                }
            }
            tokio::select! {
                _ = shutdown.recv() => return,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
        tracing::info!("opensandbox warm pool disabled");
        return;
    }
    let mut ticker = tokio::time::interval(manager.warm.replenish_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut backoff = Backoff::default();
    let mut was_owner = None;
    tracing::info!(
        templates = manager.warm.targets.len(),
        idle_ttl_secs = manager.warm.idle_ttl.as_secs(),
        "opensandbox warm pool started"
    );
    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            _ = manager.warm_refill.notified() => {}
            _ = shutdown.recv() => break,
        }
        let owner = manager.warm_pool_ownership.is_owner();
        if was_owner != Some(owner) {
            tracing::info!(owner, "opensandbox warm pool ownership changed");
            was_owner = Some(owner);
        }
        if !owner {
            continue;
        }
        // 一轮进行中来停止信号：叫停在建的保温实例（它们当场收尾），等这一轮收完再退出。
        let round = reconcile(&manager, &mut backoff);
        tokio::pin!(round);
        tokio::select! {
            _ = &mut round => {}
            _ = shutdown.recv() => {
                manager.stop_warm_spawns();
                // 等这一轮收完：收尾是撤销那一行加一次删 Pod，平时一秒内做完。组合根在关机时会等这个任务，
                // 到关机的截止时刻为止；这里不再开新的，也不另设上限。真没做完的在途行，由回收器或
                // 下一个进程的重启对账收敛。
                round.await;
                break;
            }
        }
    }
    tracing::info!("opensandbox warm pool stopped");
}
