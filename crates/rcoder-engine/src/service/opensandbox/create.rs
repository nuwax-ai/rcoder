//! create 全流程：校验 → （温池认领）→ 落 Pending 行 → 建 Pod → 等调度与运行 → 三步就绪探测
//! → 写 env 文件 → Running。
//!
//! 整个流程受一个总预算约束（`create_budget`，从进入 create 起算）。预算内没走到 Running
//! 就回 504 并回收；调度器持续放不下则不等预算耗尽，回 403。
//!
//! 温池（[`super::warm`]）复用这里的前半段：建 Pod（[`start_pod`]）并验证鉴权链（[`wait_ready`]）之后，
//! 冷启动落 Running，保温落 WarmReady。

use std::time::{Duration, Instant};

use shared_types::sandbox::{
    OpensandboxCreateRequest, OpensandboxError, OpensandboxInstanceRecord,
    OpensandboxInstanceState, OpensandboxSandboxView, SandboxPrincipal, SandboxStoreError,
    sha256_hex,
};

use shared_types::sandbox::EXECD_TOKEN_HEADER;

use super::{
    MICROS_PER_SECOND, OpensandboxManager, env_file, internal, lifecycle, log_internal, now_us,
    pod_params, random_id, random_token, store, warm,
};

/// 钉版 spec：`timeout` 的下限（`oneOf: integer minimum 60 | null`）。
pub(super) const MIN_TIMEOUT_SECONDS: i64 = 60;
const POLL_INTERVAL: Duration = Duration::from_millis(500);
pub(super) const PROBE_INTERVAL: Duration = Duration::from_millis(300);
/// 调度器说明进日志与失败原因，不整段照搬。
const MAX_SCHEDULER_MESSAGE: usize = 300;
/// 租户 env 文件上传的超时：探活用 3 秒，上传是一次性写一个最多几十 KiB 的 multipart，给得宽一些。
const ENV_UPLOAD_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const INVALID_TOKEN_PROBE: &str = "invalid-token-probe";
/// 撞上已有沙箱 id 时的重试次数。
const ID_ATTEMPTS: usize = 3;
/// 就绪链验令牌用的接口（相对 execd 的基地址）：冷启动、保温、认领三处是同一个。
///
/// 不用 `/metrics`：execd 的 `/metrics` 恒定要 1 秒（采样一段时间的 CPU 用量），放在就绪链上
/// 每次冷启动都白等这 1 秒。这个接口几毫秒，鉴权与 `/metrics` 是同一道
/// （31.45 实测：带令牌 200，不带或带错 401）。
pub(super) const READINESS_PROBE_PATH: &str = "files/info?path=/";

pub(super) fn readiness_probe(base: &str) -> String {
    format!("{base}{READINESS_PROBE_PATH}")
}

/// 创建失败：对外一个稳定的错误，行上留一句原因。
pub(super) struct CreateFailure {
    pub error: OpensandboxError,
    pub reason: String,
}

/// `detail` 是调度器给出的原因（上游同样带给调用方）；准入阶段的拒绝只有 K8s 的原始报文，
/// 不进响应，只进日志与行。
fn quota_exceeded(reason: String, detail: Option<String>) -> CreateFailure {
    let error = match detail {
        Some(detail) => OpensandboxError::new(
            403,
            shared_types::sandbox::codes::QUOTA_EXCEEDED,
            format!("Namespace ResourceQuota exceeded: {detail}"),
        ),
        None => OpensandboxError::new(
            403,
            shared_types::sandbox::codes::QUOTA_EXCEEDED,
            "Namespace ResourceQuota exceeded",
        ),
    };
    CreateFailure { error, reason }
}

fn ready_timeout(reason: String) -> CreateFailure {
    CreateFailure {
        error: OpensandboxError::new(
            504,
            shared_types::sandbox::codes::POD_READY_TIMEOUT,
            "Sandbox did not become ready within the creation budget",
        ),
        reason,
    }
}

/// 内部错误：细节进日志与行上的原因，对外是固定的 500。
pub(super) fn internal_failure(context: String) -> CreateFailure {
    log_internal(&context);
    CreateFailure {
        error: OpensandboxError::internal(),
        reason: context,
    }
}

fn pod_failed(reason: String) -> CreateFailure {
    CreateFailure {
        error: OpensandboxError::new(
            500,
            shared_types::sandbox::codes::POD_FAILED,
            "Sandbox pod failed to start",
        ),
        reason,
    }
}

/// K8s 准入阶段的配额拒绝（ResourceQuota）是 403 + "exceeded quota"；
/// 调度阶段的资源不足走的是 `PodScheduled=False / Unschedulable`，不在这里。
fn is_quota_rejection(error: &str) -> bool {
    error.to_ascii_lowercase().contains("exceeded quota")
}

pub(super) async fn create(
    manager: &OpensandboxManager,
    principal: &SandboxPrincipal,
    request: OpensandboxCreateRequest,
) -> Result<OpensandboxSandboxView, OpensandboxError> {
    let spec = manager
        .store
        .get_template(&request.template_id)
        .await
        .map_err(store)?
        .ok_or_else(|| {
            OpensandboxError::invalid_parameter(format!(
                "image.uri {:?} is not a registered template",
                request.template_id
            ))
        })?;
    let ttl_seconds = request.timeout_seconds.unwrap_or(spec.ttl_max_seconds);
    if ttl_seconds < MIN_TIMEOUT_SECONDS {
        return Err(OpensandboxError::invalid_parameter(format!(
            "Sandbox timeout {ttl_seconds}s is below the minimum of {MIN_TIMEOUT_SECONDS}s"
        )));
    }
    if ttl_seconds > spec.ttl_max_seconds {
        return Err(OpensandboxError::invalid_parameter(format!(
            "Sandbox timeout {ttl_seconds}s exceeds configured maximum of {}s.",
            spec.ttl_max_seconds
        )));
    }
    let cpu_millicores = request
        .cpu_millicores
        .unwrap_or(spec.default_cpu_millicores);
    if cpu_millicores <= 0 || cpu_millicores > spec.max_cpu_millicores {
        return Err(OpensandboxError::invalid_parameter(format!(
            "resourceLimits.cpu must be between 1m and {}m",
            spec.max_cpu_millicores
        )));
    }
    let memory_mib = request.memory_mib.unwrap_or(spec.default_memory_mib);
    if memory_mib <= 0 || memory_mib > spec.max_memory_mib {
        return Err(OpensandboxError::invalid_parameter(format!(
            "resourceLimits.memory must be between 1Mi and {}Mi",
            spec.max_memory_mib
        )));
    }

    let env: Vec<(&str, &str)> = request
        .env
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    if let Err(reason) = env_file::validate(&env) {
        return Err(OpensandboxError::invalid_parameter(reason));
    }

    // 快路径：温池里有现成的实例就直接认领，不再建 Pod（没开温池时什么都不做）。
    // 没认成也不报错：到这里才开始计冷启动的预算。
    if let Some(view) = warm::claim(manager, principal, &spec, &request, ttl_seconds).await {
        return Ok(view);
    }

    let started = Instant::now();
    let now = now_us();
    let execd_token = random_token();
    let record = OpensandboxInstanceRecord {
        sandbox_id: random_id(12),
        tenant_id: principal.tenant_id().to_string(),
        template_id: spec.template_id.clone(),
        template_revision: spec.revision,
        image: spec.image.clone(),
        image_digest: spec.image_digest.clone(),
        runtime_class: spec.runtime_class.clone(),
        cpu_millicores,
        memory_mib,
        execd_port: spec.execd_port,
        desired_state: OpensandboxInstanceState::Pending,
        instance_revision: 1,
        namespace: manager.namespace.clone(),
        // pod_name 稍后按最终的 sandbox_id 生成
        pod_name: String::new(),
        pod_uid: None,
        key_id: Some(principal.key_id().to_string()),
        execd_token_hash: sha256_hex(&execd_token),
        encrypted_execd_token: Some(
            manager
                .cipher
                .encrypt(&execd_token)
                .map_err(|_| internal("encrypt execd token"))?,
        ),
        revoke_generation: 1,
        env: request.env.into_iter().collect(),
        metadata: request.metadata,
        failure_reason: None,
        created_at_us: now,
        updated_at_us: now,
        ready_at_us: None,
        expires_at_us: None,
        hard_deadline_us: Some(now + spec.ttl_max_seconds * MICROS_PER_SECOND),
        create_deadline_us: now + manager.create_budget.as_micros() as i64,
        terminated_at_us: None,
    };
    let record = insert_with_unique_id(manager, record).await?;
    // 存活时长从创建时刻起算（与上游一致）：预算花掉的时间算在 TTL 里。
    let expires_at_us = now + ttl_seconds * MICROS_PER_SECOND;

    if let Err(failure) = provision(manager, &record, &execd_token, expires_at_us, started).await {
        return manager.fail_create(&record, failure).await;
    }
    let record = manager
        .store
        .get_instance(&record.sandbox_id)
        .await
        .map_err(store)?
        .ok_or_else(OpensandboxError::internal)?;
    Ok(lifecycle::view(&record))
}

/// 落 Pending 行。沙箱 id 是随机的：万一撞上已有的行（插入被忽略、读回的是别人的行），
/// 换一个 id 重来。读回的行以本次的 execd 令牌摘要认领。
pub(super) async fn insert_with_unique_id(
    manager: &OpensandboxManager,
    mut record: OpensandboxInstanceRecord,
) -> Result<OpensandboxInstanceRecord, OpensandboxError> {
    for _ in 0..ID_ATTEMPTS {
        record.pod_name = format!("osb-{}", record.sandbox_id);
        let inserted = manager
            .store
            .insert_instance(&record)
            .await
            .map_err(store)?;
        if inserted.execd_token_hash == record.execd_token_hash {
            return Ok(inserted);
        }
        record.sandbox_id = random_id(12);
    }
    Err(internal(
        "sandbox id did not become unique in three attempts",
    ))
}

/// 冷启动的后半段：Pod 可用之后写 env 文件，然后发布 Running。
async fn provision(
    manager: &OpensandboxManager,
    record: &OpensandboxInstanceRecord,
    execd_token: &str,
    expires_at_us: i64,
    started: Instant,
) -> Result<(), CreateFailure> {
    let (pod_uid, base) = bring_up(manager, record, execd_token, started).await?;

    // 租户 env 要在发布之前就位：返回 Running 之后发来的第一条命令就要看得到它们。
    if !record.env.is_empty() {
        write_env_file(manager, record, &base, execd_token).await?;
    }

    let ready_at = now_us();
    manager
        .store
        .mark_running(
            &record.sandbox_id,
            record.instance_revision,
            pod_uid.as_deref(),
            ready_at,
            expires_at_us,
        )
        .await
        .map_err(|error| match error {
            SandboxStoreError::Conflict(_) => revoked_while_creating(),
            other => CreateFailure {
                error: store(other),
                reason: "failed to record the running state".to_string(),
            },
        })
        .map(|_| ())
}

/// 把 Pod 建出来并验证 execd 的鉴权链，返回 Pod uid 与 execd 的基地址。
/// 到这里 Pod 是可用的，但行还是 Pending：之后落什么状态由调用方决定
/// （冷启动 → Running，保温 → WarmReady）。
pub(super) async fn bring_up(
    manager: &OpensandboxManager,
    record: &OpensandboxInstanceRecord,
    execd_token: &str,
    started: Instant,
) -> Result<(Option<String>, String), CreateFailure> {
    start_pod(manager, record).await?;
    wait_ready(manager, record, execd_token, started).await
}

/// 第一段：把 Pod 建出来。
///
/// 建 Pod 的这段时间里实例可能已被销毁：行不再是创建方落下的那一版 Pending，
/// 这个 Pod 一建出来就没人认领，立刻收回。
///
/// 这一段不打断：建 Pod 的请求发出去之后放手，Pod 可能随后才落库，那时已经没有人会删它。
/// 补池器的停止信号在第二段才生效（见 [`super::warm`]）。
pub(super) async fn start_pod(
    manager: &OpensandboxManager,
    record: &OpensandboxInstanceRecord,
) -> Result<(), CreateFailure> {
    let priority_class_name = if record.tenant_id == warm::WARM_POOL_TENANT {
        manager.warm.priority_class_name.clone()
    } else {
        None
    };
    let params = pod_params(record, manager.create_budget, priority_class_name);
    if let Err(error) = manager.runtime.create_pod(&params).await {
        tracing::warn!(sandbox_id = %record.sandbox_id, error = %error, "opensandbox create: pod 创建失败");
        let quota_rejection = is_quota_rejection(&error);
        let reason = format!("create pod: {error}");
        return Err(if quota_rejection {
            quota_exceeded(reason, None)
        } else {
            log_internal(&reason);
            CreateFailure {
                error: OpensandboxError::new(
                    500,
                    shared_types::sandbox::codes::API_ERROR,
                    "Failed to create sandbox pod",
                ),
                reason,
            }
        });
    }
    if superseded(manager, record).await {
        if let Err(error) = manager.runtime.delete_pod(&record.pod_name).await {
            tracing::warn!(
                sandbox_id = %record.sandbox_id,
                error = %error,
                "opensandbox create: 已被销毁的实例的 Pod 删不掉，等 Pod 自己到硬顶退出"
            );
        }
        return Err(revoked_while_creating());
    }
    Ok(())
}

/// 第二段：等 Pod 跑起来，再验证 execd 的鉴权链（带令牌的请求成功、错令牌被拒）。
/// 返回 Pod uid 与 execd 的基地址。
pub(super) async fn wait_ready(
    manager: &OpensandboxManager,
    record: &OpensandboxInstanceRecord,
    execd_token: &str,
    started: Instant,
) -> Result<(Option<String>, String), CreateFailure> {
    let budget = manager.create_budget;
    let mut unschedulable_since: Option<Instant> = None;
    let (status, pod_ip) = loop {
        if started.elapsed() >= budget {
            return Err(ready_timeout(
                "pod did not start within the create budget".to_string(),
            ));
        }
        match manager.runtime.pod_status(&record.pod_name).await {
            Ok(Some(status)) => {
                if let Some(message) = status.unschedulable.as_deref() {
                    // 放不下持续了一段时间才算失败：刚有沙箱退出时的瞬时争用不该被打成 403。
                    let since = *unschedulable_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= manager.unschedulable_grace {
                        let message: String = message.chars().take(MAX_SCHEDULER_MESSAGE).collect();
                        return Err(quota_exceeded(
                            format!("insufficient resources to schedule the pod: {message}"),
                            Some(message),
                        ));
                    }
                } else {
                    unschedulable_since = None;
                }
                match status.phase.as_str() {
                    "Running" => {
                        // 没有集群 IP 的 Running 还拨不了号，继续等。
                        if let Some(pod_ip) = status.pod_ip.clone() {
                            break (status, pod_ip);
                        }
                    }
                    "Failed" | "Succeeded" => {
                        return Err(pod_failed(format!("pod reached phase {}", status.phase)));
                    }
                    _ => {}
                }
            }
            Ok(None) => {
                return Err(if superseded(manager, record).await {
                    revoked_while_creating()
                } else {
                    pod_failed("pod vanished before it started".to_string())
                });
            }
            // 查询失败多半是瞬时的：预算内继续等，不把一次 API 抖动变成创建失败。
            Err(error) => {
                tracing::debug!(sandbox_id = %record.sandbox_id, error = %error, "opensandbox create: 查询 Pod 状态失败");
            }
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    };

    let base = format!("http://{pod_ip}:{}/", record.execd_port);
    wait_for(
        manager,
        started,
        &format!("{base}ping"),
        &[],
        200,
        "execd did not answer /ping within the create budget",
    )
    .await?;
    wait_for(
        manager,
        started,
        &readiness_probe(&base),
        &[(EXECD_TOKEN_HEADER, execd_token)],
        200,
        "execd did not accept the access token within the create budget \
         (the image must carry execd release-1.3.0-rc.4 or later: older execd cannot verify a sha256 token)",
    )
    .await?;
    // 就绪的最后一步：鉴权链必须真的在生效。令牌没被拒绝，说明 execd 没按预期读取令牌——
    // 这样的实例不能对外发布。探测本身没打成（超时、连接被拒）不算数，预算内重试。
    let probe = readiness_probe(&base);
    loop {
        if started.elapsed() >= budget {
            return Err(ready_timeout(
                "execd did not reject an invalid access token within the create budget".to_string(),
            ));
        }
        match manager
            .runtime
            .get(&probe, &[(EXECD_TOKEN_HEADER, INVALID_TOKEN_PROBE)])
            .await
        {
            Ok(401) => break,
            Ok(answered) => {
                return Err(internal_failure(format!(
                    "execd answered {answered} to an invalid access token"
                )));
            }
            Err(error) => {
                tracing::debug!(sandbox_id = %record.sandbox_id, error = %error, "opensandbox create: 拒绝令牌的探测没打成");
            }
        }
        tokio::time::sleep(PROBE_INTERVAL).await;
    }

    Ok((status.pod_uid, base))
}

/// 创建途中被并发的销毁或回收接管：行上的终态由接管方决定，对外是内部错误。
pub(super) fn revoked_while_creating() -> CreateFailure {
    internal_failure("instance was revoked while it was being created".to_string())
}

/// 行还是创建方落下的那一版 Pending 吗？不是 = 并发的销毁或回收已经接管了这个实例。
/// 读不到就当没被接管：按创建方自己的失败走，后面的 CAS 会兜底。
async fn superseded(manager: &OpensandboxManager, record: &OpensandboxInstanceRecord) -> bool {
    match manager.store.get_instance(&record.sandbox_id).await {
        Ok(Some(current)) => {
            current.desired_state != OpensandboxInstanceState::Pending
                || current.instance_revision != record.instance_revision
        }
        _ => false,
    }
}

/// 把租户 env 写进沙箱里的 `EXECD_ENVS` 文件（格式与路径见 `env_file`）。execd 的上传接口
/// 成功时回 200 且没有响应体。
pub(super) async fn write_env_file(
    manager: &OpensandboxManager,
    record: &OpensandboxInstanceRecord,
    base: &str,
    execd_token: &str,
) -> Result<(), CreateFailure> {
    let env: Vec<(&str, &str)> = record
        .env
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let content = env_file::encode(&env)
        .map_err(|reason| internal_failure(format!("env file cannot be encoded: {reason}")))?;
    let upload = env_file::upload(&content);
    let url = format!("{base}files/upload");
    let headers = [
        (EXECD_TOKEN_HEADER, execd_token),
        ("Content-Type", upload.content_type.as_str()),
    ];
    match manager
        .runtime
        .post(&url, &headers, upload.body, ENV_UPLOAD_TIMEOUT)
        .await
    {
        Ok(200) => Ok(()),
        Ok(status) => Err(internal_failure(format!(
            "env file upload answered {status}"
        ))),
        Err(error) => Err(internal_failure(format!("env file upload: {error}"))),
    }
}

async fn wait_for(
    manager: &OpensandboxManager,
    started: Instant,
    url: &str,
    headers: &[(&str, &str)],
    expected: u16,
    timeout_reason: &str,
) -> Result<(), CreateFailure> {
    loop {
        if started.elapsed() >= manager.create_budget {
            return Err(ready_timeout(timeout_reason.to_string()));
        }
        if let Ok(status) = manager.runtime.get(url, headers).await
            && status == expected
        {
            return Ok(());
        }
        tokio::time::sleep(PROBE_INTERVAL).await;
    }
}

/// 收尾写入的结果。版本号冲突说明并发的销毁 / 回收已经接管了这一行，以它为准；
/// 其它存储错误下一轮还会重来，但要留痕。
fn report_settle(
    result: &Result<OpensandboxInstanceRecord, SandboxStoreError>,
    sandbox_id: &str,
    action: &str,
) {
    if let Err(error) = result {
        match error {
            SandboxStoreError::Conflict(_) => tracing::debug!(
                sandbox_id,
                action,
                "opensandbox: 实例已被并发操作接管，收尾写入作罢"
            ),
            other => tracing::warn!(
                sandbox_id,
                action,
                error = %other,
                "opensandbox: 收尾写入失败，回收器会重试"
            ),
        }
    }
}

impl OpensandboxManager {
    /// 创建失败的收尾：删 Pod，实例置 Failed 并留下原因。
    /// Pod 删不掉时不谎称完成——转成撤销中，由回收器删 Pod 后再终态化。
    pub(super) async fn fail_create(
        &self,
        record: &OpensandboxInstanceRecord,
        failure: CreateFailure,
    ) -> Result<OpensandboxSandboxView, OpensandboxError> {
        tracing::warn!(
            sandbox_id = %record.sandbox_id,
            reason = %failure.reason,
            "opensandbox sandbox create failed"
        );
        match self.runtime.delete_pod(&record.pod_name).await {
            Ok(_) => {
                let settled = self
                    .store
                    .finish(
                        &record.sandbox_id,
                        record.instance_revision,
                        OpensandboxInstanceState::Failed,
                        Some(&failure.reason),
                    )
                    .await;
                report_settle(&settled, &record.sandbox_id, "置 Failed");
            }
            Err(error) => {
                tracing::warn!(
                    sandbox_id = %record.sandbox_id,
                    error = %error,
                    "opensandbox create: pod 删除失败，交给回收器"
                );
                let revoked = self
                    .store
                    .revoke(
                        &record.sandbox_id,
                        record.instance_revision,
                        Some(&failure.reason),
                    )
                    .await;
                report_settle(&revoked, &record.sandbox_id, "转撤销中");
            }
        }
        Err(failure.error)
    }

    /// 撤销中的实例：删 Pod，然后按行上有没有失败原因决定终态。
    /// 删除失败就留在原处，下一轮再试。
    pub(super) async fn finish_stopping(&self, record: &OpensandboxInstanceRecord) {
        match self.runtime.delete_pod(&record.pod_name).await {
            Ok(_) => {
                let failed = record.failure_reason.is_some();
                let settled = self
                    .store
                    .finish(
                        &record.sandbox_id,
                        record.instance_revision,
                        if failed {
                            OpensandboxInstanceState::Failed
                        } else {
                            OpensandboxInstanceState::Terminated
                        },
                        record.failure_reason.as_deref(),
                    )
                    .await;
                report_settle(&settled, &record.sandbox_id, "终态化");
            }
            Err(error) => {
                tracing::warn!(
                    sandbox_id = %record.sandbox_id,
                    error = %error,
                    "opensandbox: 撤销中的实例删 Pod 失败，下一轮重试"
                );
            }
        }
    }
}
