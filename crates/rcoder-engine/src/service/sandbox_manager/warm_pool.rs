//! E2B 温池：补池器与保温实例的建立。
//!
//! 补池器每个周期看一次水位，哪个模板缺就补一个（一轮里每个模板至多补一个）。
//! 收到停止信号时正好在补：在建的那一个当场收尾（删 Pod、行落 Failed），补池器随即退出——
//! 不然那一行留在 Provisioning、Pod 一直在跑（`specs/p1b-e2e/VERIFY-WARM.md` §8.4）。
//! 组合根在关机时会等它做完（`crates/rcoder` 的 `drain_background_task`）。
//! **这段收尾要进程真的优雅退出才轮得到**：当前镜像的入口脚本（`start-services.sh`）给 rcoder 发完
//! TERM 几毫秒就退出，rcoder 随之被 SIGKILL，收尾来不及做。所以下一个 owner 在一轮开始时把
//! 留在建构途中的保温实例收掉（[`SandboxManager::reap_abandoned_warm_spawns`]），不靠停手收尾。
//!
//! 只在"等 Pod 就绪"这一段打断：建 Pod 的请求中途放手的话，Pod 可能随后才落库，那时已经没有人会删它。
//!
//! 只有池子的 owner 才补池、裁超额、排旧修订（PG session advisory lock，见 `rcoder-storage` 的
//! `warm_pool_ownership`）：滚动发布时新旧两个进程的配置可能不一样，各按各的配置收敛同一个池子会互相拆台。
//! create 与温池认领是逐行的 CAS，不看所有权。
//!
//! 所有权在每个会改池子的动作之前都再看一眼，不只是一轮开头：一轮可能跑好几分钟，中间锁会话断了、
//! 另一个进程接了手，这一轮剩下的排水、裁超额、补池就不再发起，留给接手的那一个（[`SandboxManager::owns_pool_for`]）。
//! 已经发出去的回收做到底。等到一半的建池本进程不打断，但接手的 owner 下一轮开头会把它当遗留的收掉
//! （见 [`SandboxManager::reap_abandoned_warm_spawns`]），不会留着它。发现失锁要等到下一次保活探测
//! （约 5 秒），这段时间里本进程仍按 owner 行事。

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use shared_types::sandbox::{
    SandboxApiError, SandboxInstanceRecord, SandboxInstanceState, SandboxTemplateSpec, sha256_hex,
};

use super::{
    KillReason, SandboxManager, WARM_POOL_KEY_ID, WARM_POOL_TENANT, is_warm_ready,
    is_warm_spawn_in_progress, k8s_error, random_id, random_token, store_error,
};
use crate::service::warm_backoff::SpawnBackoff;
use docker_manager::runtime::k8s_sandbox::{SandboxPodParams, SandboxRuntime};

use shared_types::sandbox::ENVD_PORT;

/// 补池器停手时，被收掉的在建实例留在行上的原因。
const INTERRUPTED_BY_SHUTDOWN: &str = "warm instance creation was interrupted by the shutdown";

/// 建一个保温实例的结果。
enum WarmSpawn {
    /// 就绪了，进了池子。
    Ready,
    /// 补池器停手：在建的那一个已经收尾，不算补池失败。
    Closed,
}

impl SandboxManager {
    /// 温池补池器（后台任务体）：保持每模板的 WarmReady 数量 ≥ warm_target。
    pub async fn run_pool_replenisher(
        self: Arc<Self>,
        mut shutdown: tokio::sync::broadcast::Receiver<()>,
        interval_seconds: u64,
    ) {
        if !self.warm_pool_enabled {
            // 关池时先排干净；但另一个进程仍持有池子时不能按本进程配置去收。
            // 等它退出后接手再排，避免滚动发布里新旧配置互相拆台。
            tracing::info!("e2b warm pool disabled, waiting for ownership before draining");
            loop {
                if self.warm_pool_ownership.is_owner() {
                    let drained = self.drain_stale_warm().await
                        && match self.store.list_all_non_terminal().await {
                            Ok(rows) => !rows
                                .iter()
                                .any(|row| is_warm_ready(row) || is_warm_spawn_in_progress(row)),
                            Err(error) => {
                                tracing::warn!(%error, "e2b warm pool disabled, drain verification failed");
                                false
                            }
                        };
                    // 排到一半丢了所有权：剩下的留给接手的那个进程，等本进程再成为 owner 再排。
                    let still_owner = self.warm_pool_ownership.is_owner();
                    if still_owner && drained {
                        if let Err(error) = self.warm_pool_ownership.release().await {
                            tracing::warn!(%error, "e2b warm pool disabled, release ownership failed");
                        }
                        break;
                    }
                    if still_owner {
                        tracing::warn!("e2b warm pool disabled, stale warm rows remain; retrying");
                    }
                }
                tokio::select! {
                    _ = shutdown.recv() => return,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
            tracing::info!("e2b warm pool disabled, replenisher not started");
            return;
        }
        let interval = Duration::from_secs(interval_seconds.max(10));
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut backoff = SpawnBackoff::default();
        let mut was_owner = None;
        loop {
            tokio::select! {
                _ = ticker.tick() => {}
                _ = shutdown.recv() => break,
            }
            let owner = self.warm_pool_ownership.is_owner();
            if was_owner != Some(owner) {
                tracing::info!(owner, "e2b warm pool ownership changed");
                was_owner = Some(owner);
            }
            if !owner {
                continue;
            }
            // 一轮进行中来停止信号：叫停在建的保温实例（它当场收尾），等这一轮收完再退出。
            let round = self.replenish_round(&mut backoff, interval);
            tokio::pin!(round);
            tokio::select! {
                _ = &mut round => {}
                _ = shutdown.recv() => {
                    self.stop_warm_spawns();
                    round.await;
                    break;
                }
            }
        }
        tracing::info!("e2b warm pool replenisher stopped");
    }

    /// 补池器的一轮：先收掉上个进程遗留的在建保温实例，排掉不再该保温的，再把每个模板补到目标。
    /// 一轮里每个模板至多补一个；超过目标的部分裁掉，先收到期最近的。
    pub(in crate::service::sandbox_manager) async fn replenish_round(
        &self,
        backoff: &mut SpawnBackoff,
        base: Duration,
    ) {
        // 当前启用、且配置了正数 warm_target 的模板规格。
        let templates = match self.store.list_templates().await {
            Ok(list) => list.into_iter().filter(|t| t.enabled).collect::<Vec<_>>(),
            Err(error) => {
                tracing::warn!(error = %error, "warm pool: 模板列表获取失败");
                return;
            }
        };
        let mut specs = Vec::new();
        for template in templates {
            // 数据库错误与"模板没配 spec"是两件事：前者会让这个模板本轮
            // 静默不补池（水位悄悄补不满，只能靠事后发现），必须单独 warn。
            match self.store.get_template_spec(&template.template_id).await {
                Ok(Some(spec)) if spec.warm_target > 0 => specs.push(spec),
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(
                        template = %template.template_id,
                        error = %error,
                        "warm pool: 模板 spec 获取失败"
                    );
                }
            }
        }
        // 每轮一次全量非终态扫描；按租户过滤，避免把用户冷启动的 Provisioning 算进温池。
        let mut all = match self.store.list_all_non_terminal().await {
            Ok(list) => list,
            Err(error) => {
                tracing::warn!(error = %error, "warm pool: 温池水位扫描失败");
                return;
            }
        };
        // 先清掉上个进程留在建构途中的保温实例：不清的话这一轮会以为池子不缺。
        // 收不掉的留在水位里（下面的 Provisioning 计数），这一轮不会为它再多建一个。
        if !self.reap_abandoned_warm_spawns(&mut all).await {
            return;
        }
        let keep: BTreeSet<(String, i64)> = specs
            .iter()
            .map(|spec| (spec.template_id.clone(), spec.revision))
            .collect();
        for record in &all {
            if is_warm_ready(record)
                && !keep.contains(&(record.template_id.clone(), record.template_revision))
            {
                if !self.owns_pool_for("drain a stale warm instance") {
                    return;
                }
                tracing::info!(
                    sandbox_id = %record.sandbox_id,
                    template = %record.template_id,
                    revision = record.template_revision,
                    "warm pool: 实例已不属于当前保温清单，收走"
                );
                if let Err(error) = self.kill_by_record(record, KillReason::WarmPoolReap).await {
                    tracing::warn!(sandbox_id = %record.sandbox_id, error = %error, "warm pool: 排旧温池实例失败，下轮重试");
                }
            }
        }
        for spec in specs {
            if self.warm_spawns_stopped() || !self.owns_pool_for("replenish the pool") {
                return;
            }
            let matching = || {
                all.iter().filter(|record| {
                    record.tenant_id == WARM_POOL_TENANT
                        && record.template_id == spec.template_id
                        && record.template_revision == spec.revision
                        && matches!(
                            record.desired_state,
                            SandboxInstanceState::Provisioning | SandboxInstanceState::WarmReady
                        )
                })
            };
            let level = matching().count();
            let target = spec.warm_target as usize;
            if level > target {
                // 多出来的收掉，先收到期最近的。留在水位里的 Provisioning 是上一手收不掉的遗留，
                // 下一轮开头会再收，这里不碰。
                let mut excess: Vec<&SandboxInstanceRecord> = matching()
                    .filter(|record| record.desired_state == SandboxInstanceState::WarmReady)
                    .collect();
                excess.sort_by_key(|record| record.expires_at_us);
                for record in excess.into_iter().take(level - target) {
                    if !self.owns_pool_for("trim the excess") {
                        return;
                    }
                    if let Err(error) = self.kill_by_record(record, KillReason::WarmPoolReap).await
                    {
                        tracing::warn!(sandbox_id = %record.sandbox_id, error = %error, "warm pool: 裁超额温池实例失败，下轮重试");
                    }
                }
                continue;
            }
            if level >= target {
                continue;
            }
            // 退避只挡"新建"，不挡上面的排水与裁超额：配置变化或并发超额仍要立刻收敛。
            if backoff.blocks(&spec.template_id, spec.revision) {
                continue;
            }
            // 补一个温池实例
            tracing::info!(template = %spec.template_id, level, target, "warm pool: 补池");
            match self.spawn_warm_instance(&spec).await {
                Ok(WarmSpawn::Ready) => {
                    backoff.reset(&spec.template_id, spec.revision);
                }
                Ok(WarmSpawn::Closed) => {
                    tracing::info!(
                        template = %spec.template_id,
                        "warm pool: 补池器停手，在建的保温实例已收尾"
                    );
                    return;
                }
                Err(error) => {
                    tracing::warn!(template = %spec.template_id, error = %error.to_string(), "warm pool: 补池失败，退避后再试");
                    backoff.slow_down(&spec.template_id, spec.revision, base);
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) async fn replenish_once(&self) {
        self.replenish_round(&mut SpawnBackoff::default(), Duration::from_secs(1))
            .await;
    }

    /// 关池时把上一份配置留下的保温实例排干净（keep-set 为空 = 全部旧实例），连同留在建构途中的。
    ///
    /// 返回这一轮里有没有被所有权检查拦下：`false` = 排到一半丢了所有权，剩下的没排，留给接手的那个进程。
    /// `true` 不代表此刻还是 owner——最后一次回收之后才丢的、扫描本身失败的，都返回 `true`，调用方自己再看一眼。
    async fn drain_stale_warm(&self) -> bool {
        let mut all = match self.store.list_all_non_terminal().await {
            Ok(list) => list,
            Err(error) => {
                tracing::warn!(error = %error, "warm pool: 关池排水扫描失败");
                return true;
            }
        };
        if !self.reap_abandoned_warm_spawns(&mut all).await {
            return false;
        }
        for record in &all {
            if !is_warm_ready(record) {
                continue;
            }
            if !self.owns_pool_for("drain the disabled pool") {
                return false;
            }
            if let Err(error) = self.kill_by_record(record, KillReason::WarmPoolReap).await {
                tracing::warn!(sandbox_id = %record.sandbox_id, error = %error, "warm pool: 关池排水失败，下轮由回收器收敛");
            }
        }
        true
    }

    /// 保温实例停在建池途中：连行带 Pod 收掉，并把它们从这一轮的水位快照里拿掉。
    /// 返回有没有被所有权检查拦下（同 [`Self::drain_stale_warm`]）。
    ///
    /// 能建保温实例的只有持锁的补池器，而补池器一轮里把它建到 Ready 或 Failed 才会开始下一轮。
    /// 所以 owner 在一轮开始时看到的在建保温行，一定不是本进程建的：要么是进程被强行结束、来不及收尾
    /// 留下的（当前镜像的入口脚本收到 TERM 几毫秒就退出）；要么是丢了所有权的那一个补池器还停在等 Pod 就绪——
    /// 它发现失锁之前已经把这个建池发出去了，这里分不清也不用分，照样收（它那一轮之后不会再往下做；
    /// 它会等到自己的创建预算到期，收尾的写库撞上已经终结的行，什么也改不了）。不等创建预算，当场收掉——
    /// 不然这条行要占一个水位五分钟，池子一直差一个。
    async fn reap_abandoned_warm_spawns(&self, all: &mut Vec<SandboxInstanceRecord>) -> bool {
        let mut reaped = BTreeSet::new();
        let mut still_owner = true;
        for record in all.iter() {
            if !is_warm_spawn_in_progress(record) {
                continue;
            }
            if !self.owns_pool_for("reap an abandoned warm spawn") {
                still_owner = false;
                break;
            }
            tracing::warn!(
                sandbox_id = %record.sandbox_id,
                template = %record.template_id,
                "warm pool: 保温实例停在建池途中，不是本进程在建的，收走"
            );
            match self
                .kill_by_record(record, KillReason::CreationAbandoned)
                .await
            {
                // 收掉之后它不再是"在建"（Deleted，或删不掉 Pod 的 CleanupPending），不占水位。
                Ok(()) => {
                    reaped.insert(record.sandbox_id.clone());
                }
                Err(error) => {
                    tracing::warn!(sandbox_id = %record.sandbox_id, error = %error.to_string(), "warm pool: 收不掉停在建池途中的保温实例，下轮再试");
                }
            }
        }
        all.retain(|record| !reaped.contains(&record.sandbox_id));
        still_owner
    }

    /// 补池器收到停止信号了：在建的保温实例不再等到就绪。
    fn stop_warm_spawns(&self) {
        self.warm_stop.send_replace(true);
    }

    fn warm_spawns_stopped(&self) -> bool {
        *self.warm_stop.borrow()
    }

    /// 停止信号来了就完成的 future；已经发过就立刻完成（`wait_for` 而不是 `changed`——
    /// 落在这段之前发的也要算）。
    fn warm_stop_signal(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut stop = self.warm_stop.subscribe();
        async move {
            let _unused = stop.wait_for(|&stopped| stopped).await;
        }
    }

    /// 创建一个温池实例（无租户数据，token 为占位符）。
    /// 两阶段：先 Provisioning（带闲置 expires，可被恢复/回收器收敛），Pod Running
    /// 后才转 WarmReady 进入可认领池；任一步失败即终态化，绝不留僵尸 WarmReady 行。
    ///
    /// 等 Pod 就绪这一段可以被停止信号打断：打断时收掉在建的那一个，返回 [`WarmSpawn::Closed`]。
    async fn spawn_warm_instance(
        &self,
        spec: &SandboxTemplateSpec,
    ) -> Result<WarmSpawn, SandboxApiError> {
        let record = self.start_warm_instance(spec).await?;

        let ready = tokio::select! {
            ready = self.k8s.wait_ready(&record.pod_name, self.create_ready_timeout) => ready,
            _ = self.warm_stop_signal() => {
                self.close_interrupted_spawn(&record).await;
                return Ok(WarmSpawn::Closed);
            }
        };
        if let Err(error) = ready {
            let _unused = self.k8s.delete_pod(&record.pod_name).await;
            let _unused = self
                .store
                .finish(
                    &record.sandbox_id,
                    record.instance_revision,
                    SandboxInstanceState::Failed,
                    Some(&error.to_string()),
                )
                .await;
            return Err(k8s_error(error));
        }
        if let Err(error) = self
            .store
            .transition_state(
                &record.sandbox_id,
                record.instance_revision,
                SandboxInstanceState::WarmReady,
                None,
                Some("Running"),
            )
            .await
        {
            // Pod 就绪了，行却推不动：被别的回收接手了（启动对账、回收器、下一个 owner 的清理），
            // 或者写库失败。接手方未必来得及删这个 Pod，写库失败时更是没人删——都由这里兜底删一次
            // （Pod 已经不在就是空操作），不留一个占到截止时间的孤儿。
            tracing::warn!(
                sandbox_id = %record.sandbox_id,
                error = %error.to_string(),
                "warm pool: 保温实例就绪了却进不了池子，删掉它的 Pod"
            );
            let _unused = self.k8s.delete_pod(&record.pod_name).await;
            return Err(store_error(error));
        }
        tracing::info!(sandbox_id = %record.sandbox_id, template = %spec.template_id, "warm pool: 实例就绪");
        Ok(WarmSpawn::Ready)
    }

    /// 保温实例的前半段：落 Provisioning 行、建 Pod。这一段不打断（见模块说明）。
    async fn start_warm_instance(
        &self,
        spec: &SandboxTemplateSpec,
    ) -> Result<SandboxInstanceRecord, SandboxApiError> {
        let sandbox_id = random_id(12);
        let pod_name = format!("e2b-warm-{sandbox_id}");
        let placeholder_token = random_token();
        let encrypted = self.cipher.encrypt(&placeholder_token)?;
        let now = chrono::Utc::now().timestamp_micros();
        let record = SandboxInstanceRecord {
            sandbox_id: sandbox_id.clone(),
            tenant_id: "_warm_pool".to_string(),
            key_id: WARM_POOL_KEY_ID.to_string(),
            template_id: spec.template_id.clone(),
            template_revision: spec.revision,
            image: spec.image.clone(),
            image_digest: spec.image_digest.clone(),
            envd_version: spec.envd_version.clone(),
            runtime_class: spec.runtime_class.clone(),
            cpu_millicores: spec.cpu_millicores,
            memory_mib: spec.memory_mib,
            // Provisioning 而非 WarmReady：Pod 未 Running 前不可认领。
            desired_state: SandboxInstanceState::Provisioning,
            observed_state: None,
            instance_revision: 1,
            namespace: self.k8s.namespace().to_string(),
            pod_name,
            pod_uid: None,
            token_hash: sha256_hex(&placeholder_token),
            encrypted_token: Some(encrypted),
            token_generation: 1,
            env: Vec::new(),
            metadata: None,
            idempotency_key: None,
            failure_reason: None,
            created_at_us: now,
            updated_at_us: now,
            ready_at_us: None,
            // 未认领到期由回收器收敛（list_expired 含 warm_ready）。
            expires_at_us: Some(now + self.warm_idle_ttl_seconds * 1_000_000),
            hard_deadline_us: None,
            deleted_at_us: None,
        };
        let record = self
            .store
            .insert_instance(&record)
            .await
            .map_err(store_error)?;
        let pod_params = SandboxPodParams {
            name: record.pod_name.clone(),
            image: record.image.clone(),
            runtime_class: record.runtime_class.clone(),
            cpu_millicores: record.cpu_millicores,
            memory_mib: record.memory_mib,
            runtime: SandboxRuntime::EnvD { port: ENVD_PORT },
            // K8s 只允许下调 activeDeadline：spawn 就给"闲置窗口 + 完整可认领
            // 生命周期"，认领时换算下调；未认领的兜底回收靠 record expires（更早）。
            max_lifetime_seconds: self.warm_idle_ttl_seconds
                + spec.ttl_max_seconds
                + self.create_ready_timeout.as_secs() as i64
                + 120,
            env: Vec::new(),
            volume_mounts: Vec::new(),
            priority_class_name: self.warm_pool_priority_class_name.clone(),
        };
        if let Err(error) = self.k8s.create_pod(&pod_params).await {
            let _unused = self.k8s.delete_pod(&record.pod_name).await;
            let _unused = self
                .store
                .finish(
                    &sandbox_id,
                    record.instance_revision,
                    SandboxInstanceState::Failed,
                    Some(&error.to_string()),
                )
                .await;
            return Err(k8s_error(error));
        }
        Ok(record)
    }

    /// 补池器停手时收掉在建的那一个：走创建失败的收尾（Pod 删不掉就转 CleanupPending 交回收器）。
    /// `fail_create` 总是返回 Err——那是给请求路径用的；收尾的两种结局都已经落库。
    async fn close_interrupted_spawn(&self, record: &SandboxInstanceRecord) {
        tracing::info!(
            sandbox_id = %record.sandbox_id,
            "warm pool: the replenisher is stopping, closing the instance it was building"
        );
        let _unused = self.fail_create(record, INTERRUPTED_BY_SHUTDOWN).await;
    }
}
