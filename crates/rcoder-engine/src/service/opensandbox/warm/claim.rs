//! create 的快路径：认领一个保温实例。
//!
//! 认领落库（CAS）之后的步骤都在这里：确认 Pod 还在 → 下调 Pod 的截止时间 → 写 env 文件 →
//! 再验一遍鉴权链 → `mark_running`。任一步失败都由调用方回收这个实例并回落冷启动。

use std::sync::{Arc, OnceLock};

use shared_types::sandbox::{
    ClaimWarm, OpensandboxCreateRequest, OpensandboxInstanceRecord, OpensandboxSandboxView,
    OpensandboxTemplateSpec, SandboxPrincipal, SandboxStoreError,
};

use shared_types::sandbox::EXECD_TOKEN_HEADER;

use super::super::{
    MICROS_PER_SECOND, OpensandboxManager, POD_DEADLINE_GRACE_SECONDS,
    create::{self, CreateFailure, internal_failure},
    lifecycle, now_us, store,
};
use super::{CLAIM_BUDGET, CLAIM_PROBE_ATTEMPTS, is_claimable};

/// 认领到哪一行了：超时放手时要把它收回来。认领落库之后写一次，没落库就是空。
pub(super) type Claimed = Arc<OnceLock<String>>;

pub(super) async fn claim_eligible(
    manager: &OpensandboxManager,
    principal: &SandboxPrincipal,
    spec: &OpensandboxTemplateSpec,
    request: &OpensandboxCreateRequest,
    ttl_seconds: i64,
    claimed: &Claimed,
) -> Option<OpensandboxSandboxView> {
    let candidates = match manager.store.list_warm_ready().await {
        Ok(candidates) => candidates,
        Err(error) => {
            tracing::warn!(error = %error, "opensandbox warm: 读温池水位失败，回落冷启动");
            return None;
        }
    };
    let now = now_us();
    // 最旧的优先，让池子轮转。
    let mut candidates: Vec<&OpensandboxInstanceRecord> = candidates
        .iter()
        .filter(|record| is_claimable(record, spec, now))
        .collect();
    candidates.sort_by(|a, b| {
        a.created_at_us
            .cmp(&b.created_at_us)
            .then(a.sandbox_id.cmp(&b.sandbox_id))
    });

    for candidate in candidates {
        let claim = ClaimWarm {
            sandbox_id: candidate.sandbox_id.clone(),
            expected_revision: candidate.instance_revision,
            tenant_id: principal.tenant_id().to_string(),
            key_id: principal.key_id().to_string(),
            env: request
                .env
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            metadata: request.metadata.clone(),
            // 与冷启动同一套算法，只是从认领时刻起算。
            expires_at_us: now.saturating_add(ttl_seconds.saturating_mul(MICROS_PER_SECOND)),
            hard_deadline_us: now
                .saturating_add(spec.ttl_max_seconds.saturating_mul(MICROS_PER_SECOND)),
            // 认领最多花 `CLAIM_BUDGET`；过了还没进 Running 的行由回收器连 Pod 一起收走。
            create_deadline_us: now.saturating_add(CLAIM_BUDGET.as_micros() as i64),
        };
        let record = match manager.store.claim_warm(&claim).await {
            Ok(record) => record,
            // 被并发的 create 抢先，或者刚好被回收：换下一个。
            Err(SandboxStoreError::Conflict(_)) => continue,
            Err(error) => {
                tracing::warn!(error = %error, "opensandbox warm: 认领写库失败，回落冷启动");
                return None;
            }
        };
        let _unused = claimed.set(record.sandbox_id.clone());
        return match finish(manager, &record, spec).await {
            Ok(view) => {
                tracing::info!(
                    sandbox_id = %record.sandbox_id,
                    template = %spec.template_id,
                    "opensandbox warm: 认领保温实例"
                );
                // 池子缺了一个：让补池器马上补，不等下一个周期。
                manager.warm_refill.notify_one();
                Some(view)
            }
            Err(failure) => {
                tracing::warn!(
                    sandbox_id = %record.sandbox_id,
                    reason = %failure.reason,
                    "opensandbox warm: 认领后的步骤失败，回收这个实例并回落冷启动"
                );
                let _unused = manager.fail_create(&record, failure).await;
                None
            }
        };
    }
    None
}

/// 认领落库之后的步骤。任一步失败都由调用方回收这个实例并回落冷启动。
async fn finish(
    manager: &OpensandboxManager,
    claimed: &OpensandboxInstanceRecord,
    spec: &OpensandboxTemplateSpec,
) -> Result<OpensandboxSandboxView, CreateFailure> {
    let Some(encrypted) = claimed.encrypted_execd_token.as_deref() else {
        return Err(internal_failure(
            "the warm instance has no execd token".to_string(),
        ));
    };
    // execd 令牌是建 Pod 时生成的，Pod 环境变量改不了：认领的实例沿用自己那一个。
    // 认领之前没有任何人拿到过它。
    let execd_token = manager.cipher.decrypt(encrypted).map_err(|_| {
        internal_failure("the warm instance's execd token cannot be decrypted".to_string())
    })?;

    let status = match manager.runtime.pod_status(&claimed.pod_name).await {
        Ok(Some(status)) if status.phase == "Running" => status,
        Ok(_) => {
            return Err(internal_failure(
                "the warm pod is no longer running".to_string(),
            ));
        }
        Err(error) => {
            return Err(internal_failure(format!(
                "the warm pod status cannot be read: {error}"
            )));
        }
    };
    let Some(pod_ip) = status.pod_ip.clone() else {
        return Err(internal_failure(
            "the warm pod has no IP address".to_string(),
        ));
    };

    // Pod 的截止时间：保温时给的是"闲置窗口 + 存活上限 + 预算 + 余量"（从 Pod 启动起算），
    // 现在下调到"认领时刻 + 存活上限 + 预算 + 余量"。换算成从 Pod 启动起算的秒数就是再加上已经过去的时长；
    // 它恒不超过保温时的值：能认领的实例，从 Pod 启动到现在至多"就绪耗时（≤ 预算）+ 闲置窗口"，
    // 而保温时的值还多一段余量。
    let pod_started_us = status
        .start_time_unix
        .map(|seconds| seconds.saturating_mul(MICROS_PER_SECOND))
        .unwrap_or(claimed.created_at_us);
    let elapsed_seconds = (now_us().saturating_sub(pod_started_us) / MICROS_PER_SECOND).max(0);
    let lifetime_seconds = spec
        .ttl_max_seconds
        .saturating_add(manager.create_budget.as_secs() as i64)
        .saturating_add(POD_DEADLINE_GRACE_SECONDS)
        .saturating_add(elapsed_seconds);
    manager
        .runtime
        .patch_pod_deadline(&claimed.pod_name, lifetime_seconds)
        .await
        .map_err(|error| {
            internal_failure(format!(
                "the warm pod's deadline cannot be shortened to {lifetime_seconds}s: {error}"
            ))
        })?;

    // 租户 env 这时才写进沙箱（保温期间文件是空的）。
    let base = format!("http://{pod_ip}:{}/", claimed.execd_port);
    if !claimed.env.is_empty() {
        create::write_env_file(manager, claimed, &base, &execd_token).await?;
    }

    // 保温期间它可能已经不健康：发布之前把鉴权链再走一遍。
    reverify(manager, &base, &execd_token).await?;

    let ready_at = now_us();
    let expires_at_us = claimed
        .expires_at_us
        .filter(|expires| *expires > 0)
        .unwrap_or_else(|| {
            ready_at.saturating_add(spec.ttl_max_seconds.saturating_mul(MICROS_PER_SECOND))
        });
    let record = manager
        .store
        .mark_running(
            &claimed.sandbox_id,
            claimed.instance_revision,
            status.pod_uid.as_deref(),
            ready_at,
            expires_at_us,
        )
        .await
        .map_err(|error| match error {
            SandboxStoreError::Conflict(_) => create::revoked_while_creating(),
            other => CreateFailure {
                error: store(other),
                reason: "failed to record the running state".to_string(),
            },
        })?;
    Ok(lifecycle::view(&record))
}

/// 与冷启动相同的两步：带令牌的只读请求成功、错令牌被拒。探测没打成（超时、连接被拒）不算结论，
/// 重试几次；总时长由调用方的 `CLAIM_BUDGET` 兜底。
///
/// 用 `GET /files/info?path=/` 而不是冷启动那里的 `/metrics`：execd 的 `/metrics` 恒定要 1 秒
/// （采样一段时间的 CPU 用量），放在认领路径上就吃掉了温池省下来的大半时间；`/files/info` 几毫秒，
/// 鉴权与 `/metrics` 是同一道（31.45 实测：带令牌 200，不带或带错 401）。
async fn reverify(
    manager: &OpensandboxManager,
    base: &str,
    execd_token: &str,
) -> Result<(), CreateFailure> {
    let probe = format!("{base}files/info?path=/");
    let mut attempt = 0;
    loop {
        attempt += 1;
        match manager
            .runtime
            .get(&probe, &[(EXECD_TOKEN_HEADER, execd_token)])
            .await
        {
            Ok(200) => break,
            Ok(answered) => {
                return Err(internal_failure(format!(
                    "execd answered {answered} to its own access token on claim"
                )));
            }
            // 重试。
            Err(error) if attempt < CLAIM_PROBE_ATTEMPTS => {
                tracing::debug!(error, "opensandbox warm: 认领时带令牌的探测没打成，重试");
            }
            Err(error) => {
                return Err(internal_failure(format!(
                    "execd cannot be reached on claim: {error}"
                )));
            }
        }
        tokio::time::sleep(create::PROBE_INTERVAL).await;
    }

    let mut attempt = 0;
    loop {
        attempt += 1;
        match manager
            .runtime
            .get(&probe, &[(EXECD_TOKEN_HEADER, create::INVALID_TOKEN_PROBE)])
            .await
        {
            Ok(401) => return Ok(()),
            Ok(answered) => {
                return Err(internal_failure(format!(
                    "execd answered {answered} to an invalid access token on claim"
                )));
            }
            Err(error) if attempt < CLAIM_PROBE_ATTEMPTS => {
                tracing::debug!(error, "opensandbox warm: 认领时错令牌的探测没打成，重试");
            }
            Err(error) => {
                return Err(internal_failure(format!(
                    "execd cannot be reached on claim: {error}"
                )));
            }
        }
        tokio::time::sleep(create::PROBE_INTERVAL).await;
    }
}
