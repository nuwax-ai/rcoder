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
use super::{MAX_BACKOFF, WARM_POOL_TENANT, WarmTarget};

/// 停止信号之后，等当前这一轮收尾的时间是"创建预算 + 这段余量"。
const STOP_ROUND_GRACE: Duration = Duration::from_secs(5);

/// 补池失败的退避：按（模板, 修订）记，从补池周期起每次翻倍，封顶 5 分钟；成功一次就清零。
#[derive(Debug, Default)]
pub(in crate::service::opensandbox) struct Backoff {
    failures_and_until: BTreeMap<(String, i64), (u32, tokio::time::Instant)>,
}

impl Backoff {
    fn blocks(&self, target: &WarmTarget) -> bool {
        self.failures_and_until
            .get(&target.key())
            .is_some_and(|(_, until)| *until > tokio::time::Instant::now())
    }

    fn reset(&mut self, target: &WarmTarget) {
        self.failures_and_until.remove(&target.key());
    }

    fn slow_down(&mut self, target: &WarmTarget, base: Duration) {
        let key = target.key();
        let entry = self
            .failures_and_until
            .entry(key)
            .or_insert((0, tokio::time::Instant::now()));
        entry.0 = entry.0.saturating_add(1);
        entry.1 = tokio::time::Instant::now() + backoff_delay(base, entry.0);
    }

    /// 这个模板的退避状态：`(连续失败次数, 还要等多久)`；没在退避就是 `None`。
    #[cfg(test)]
    pub(super) fn remaining(&self, target: &WarmTarget) -> Option<(u32, Duration)> {
        self.failures_and_until
            .get(&target.key())
            .map(|(failures, until)| {
                (
                    *failures,
                    until.saturating_duration_since(tokio::time::Instant::now()),
                )
            })
    }
}

/// 第 `failures` 次失败之后等多久：周期 × 2^( failures − 1 )，封顶 5 分钟。
pub(super) fn backoff_delay(base: Duration, failures: u32) -> Duration {
    let doubled = base.saturating_mul(1u32 << failures.saturating_sub(1).min(16));
    doubled.min(MAX_BACKOFF)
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

/// 不再该保温的实例立刻回收：镜像升级的时候不该让旧镜像再占一个闲置窗口。
async fn drain_stale(manager: &OpensandboxManager) {
    let records = match manager.store.list_non_terminal().await {
        Ok(records) => records,
        Err(error) => {
            tracing::warn!(error = %error, "opensandbox warm: 扫描实例失败，这一轮不动");
            return;
        }
    };
    for record in stale(&records, manager) {
        manager
            .revoke_and_finish(record, Retirement::WarmStale)
            .await;
    }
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
        manager
            .revoke_and_finish(record, Retirement::WarmStale)
            .await;
    }
    for target in &manager.warm.targets {
        // 补池器要退出了：这一轮不再开新的。
        if manager.warm_spawns_stopped() {
            return;
        }
        if backoff.blocks(target) {
            continue;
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
                manager
                    .revoke_and_finish(record, Retirement::WarmExcess)
                    .await;
            }
            continue;
        }
        for _ in level..target.target {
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
        drain_stale(&manager).await;
        tracing::info!("opensandbox warm pool disabled");
        return;
    }
    let mut ticker = tokio::time::interval(manager.warm.replenish_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut backoff = Backoff::default();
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
        // 一轮进行中来停止信号：叫停在建的保温实例（它们当场收尾），等这一轮收完再退出。
        // 最多再等一个创建预算加余量：卡在库或 K8s 接口上时不无限期拖着进程退出，
        // 那时在途的行由回收器或下一个进程的重启对账收敛。
        let round = reconcile(&manager, &mut backoff);
        tokio::pin!(round);
        tokio::select! {
            _ = &mut round => {}
            _ = shutdown.recv() => {
                manager.stop_warm_spawns();
                let left = STOP_ROUND_GRACE.saturating_add(manager.create_budget);
                if tokio::time::timeout(left, &mut round).await.is_err() {
                    tracing::warn!(
                        "opensandbox warm: 停止信号之后这一轮补池没有收完，在途的保温实例交给回收器与重启对账"
                    );
                }
                break;
            }
        }
    }
    tracing::info!("opensandbox warm pool stopped");
}
