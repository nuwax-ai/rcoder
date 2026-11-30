//! 请求级生命周期：鉴权、查询、列表、销毁、续期、endpoint、数据面授权。

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use shared_types::sandbox::{
    BOOTSTRAP_ONLY_PORT, OpensandboxApiKeyRecord, OpensandboxEndpoint, OpensandboxError,
    OpensandboxInstanceRecord, OpensandboxInstanceState, OpensandboxListQuery, OpensandboxPage,
    OpensandboxRoute, OpensandboxSandboxView, OpensandboxTarget, SandboxPrincipal,
    SandboxStoreError, sha256_hex,
};

use shared_types::sandbox::SECURE_ACCESS_HEADER;

use super::{OpensandboxManager, internal, micros_to_datetime, now_us, store};

const MICROS_PER_SECOND: i64 = 1_000_000;
/// CAS 重试上限：续期 / 销毁可能和回收器、另一个请求并发。
const CAS_ATTEMPTS: usize = 5;

pub(super) fn view(record: &OpensandboxInstanceRecord) -> OpensandboxSandboxView {
    OpensandboxSandboxView {
        id: record.sandbox_id.clone(),
        state: record.desired_state,
        image: record.image.clone(),
        metadata: record.metadata.clone(),
        created_at: micros_to_datetime(record.created_at_us),
        updated_at: micros_to_datetime(record.updated_at_us),
        ready_at: record.ready_at_us.map(micros_to_datetime),
        // 已撤销的实例到期时间是 0，对外就是"没有到期时间"。
        expires_at: record
            .expires_at_us
            .filter(|expires| *expires > 0)
            .map(micros_to_datetime),
    }
}

pub(super) async fn authenticate(
    manager: &OpensandboxManager,
    api_key: &str,
) -> Result<SandboxPrincipal, OpensandboxError> {
    let record: Option<OpensandboxApiKeyRecord> = manager
        .store
        .find_api_key_by_hash(&sha256_hex(api_key))
        .await
        .map_err(store)?;
    record
        .map(|record| SandboxPrincipal::new(record.tenant_id, record.key_id))
        .ok_or_else(|| {
            OpensandboxError::unauthorized(
                shared_types::sandbox::codes::INVALID_API_KEY,
                "Invalid API key",
            )
        })
}

/// 按主体读取实例，不限状态（诊断用：已终结的实例也要查得到定位信息）。
/// 不存在、属于别的租户，一律按不存在处理，不泄露存在性。
///
/// 温池里还没被认领的实例也是"不存在"：它挂在系统租户名下、没有主。这里不只看租户名，
/// 状态本身就不该被任何主体看到——万一哪天有 key 配到了同名的租户上，也拦得住。
pub(super) async fn tenant_record(
    manager: &OpensandboxManager,
    principal: &SandboxPrincipal,
    sandbox_id: &str,
) -> Result<OpensandboxInstanceRecord, OpensandboxError> {
    let record = manager
        .store
        .get_instance(sandbox_id)
        .await
        .map_err(store)?
        .ok_or_else(|| OpensandboxError::not_found(sandbox_id))?;
    if record.tenant_id != principal.tenant_id()
        || record.desired_state == OpensandboxInstanceState::WarmReady
    {
        return Err(OpensandboxError::not_found(sandbox_id));
    }
    Ok(record)
}

/// 这一行能出现在某个租户的列表里吗：还没被认领的保温实例不能。
fn is_listable_for_tenant(record: &OpensandboxInstanceRecord) -> bool {
    record.desired_state != OpensandboxInstanceState::WarmReady
}

/// 按主体读取非终态实例。不存在、已终态、属于别的租户，一律按不存在处理，不泄露存在性。
async fn owned_record(
    manager: &OpensandboxManager,
    principal: &SandboxPrincipal,
    sandbox_id: &str,
) -> Result<OpensandboxInstanceRecord, OpensandboxError> {
    let record = tenant_record(manager, principal, sandbox_id).await?;
    if record.desired_state.terminal() {
        return Err(OpensandboxError::not_found(sandbox_id));
    }
    Ok(record)
}

fn not_running(sandbox_id: &str) -> OpensandboxError {
    OpensandboxError::new(
        409,
        shared_types::sandbox::codes::INVALID_STATE,
        format!("Sandbox '{sandbox_id}' is not running"),
    )
}

/// 并发写一直抢不到版本号（回收器、别的请求）。
fn changing(sandbox_id: &str) -> OpensandboxError {
    OpensandboxError::new(
        409,
        shared_types::sandbox::codes::INVALID_STATE,
        format!("Sandbox '{sandbox_id}' is changing state, retry"),
    )
}

/// RFC 7396 合并：`None` 删除（键不存在时静默），其余增加 / 覆盖。
fn merge_metadata(
    current: &BTreeMap<String, String>,
    patch: &BTreeMap<String, Option<String>>,
) -> BTreeMap<String, String> {
    let mut merged = current.clone();
    for (key, value) in patch {
        match value {
            Some(value) => {
                merged.insert(key.clone(), value.clone());
            }
            None => {
                merged.remove(key);
            }
        }
    }
    merged
}

/// 改 metadata：合并在最新的一行上做，整体替换，CAS；并发写改了版本号就重读、重新合并。
/// 合并后没有变化（空补丁、删一个不存在的键）不写库、不抬版本号。
///
/// 只对 Running 的实例生效。创建流程末尾的 `mark_running` 是单次 CAS，创建途中改元数据会让创建
/// 无故失败；撤销中的实例写进去也没有意义（随后就终结）。
pub(super) async fn patch_metadata(
    manager: &OpensandboxManager,
    principal: &SandboxPrincipal,
    sandbox_id: &str,
    patch: &BTreeMap<String, Option<String>>,
) -> Result<OpensandboxSandboxView, OpensandboxError> {
    let mut record = owned_record(manager, principal, sandbox_id).await?;
    for attempt in 0..CAS_ATTEMPTS {
        if record.desired_state != OpensandboxInstanceState::Running {
            return Err(not_running(sandbox_id));
        }
        let merged = merge_metadata(&record.metadata, patch);
        if merged == record.metadata {
            return Ok(view(&record));
        }
        match manager
            .store
            .replace_metadata(sandbox_id, record.instance_revision, &merged)
            .await
        {
            Ok(updated) => return Ok(view(&updated)),
            // 并发的续期 / 别的补丁改了版本号：在最新的一行上重新合并。
            Err(SandboxStoreError::Conflict(_)) if attempt + 1 < CAS_ATTEMPTS => {
                record = manager
                    .store
                    .get_instance(sandbox_id)
                    .await
                    .map_err(store)?
                    .ok_or_else(|| OpensandboxError::not_found(sandbox_id))?;
                if record.tenant_id != principal.tenant_id() || record.desired_state.terminal() {
                    return Err(OpensandboxError::not_found(sandbox_id));
                }
            }
            Err(SandboxStoreError::Conflict(_)) => break,
            Err(error) => return Err(store(error)),
        }
    }
    Err(changing(sandbox_id))
}

pub(super) async fn get(
    manager: &OpensandboxManager,
    principal: &SandboxPrincipal,
    sandbox_id: &str,
) -> Result<OpensandboxSandboxView, OpensandboxError> {
    owned_record(manager, principal, sandbox_id)
        .await
        .map(|record| view(&record))
}

pub(super) async fn list(
    manager: &OpensandboxManager,
    principal: &SandboxPrincipal,
    query: OpensandboxListQuery,
) -> Result<OpensandboxPage, OpensandboxError> {
    let records = manager
        .store
        .list_tenant_active(principal.tenant_id())
        .await
        .map_err(store)?;
    let matched: Vec<OpensandboxInstanceRecord> = records
        .into_iter()
        .filter(|record| {
            let state = record.desired_state.as_str().to_ascii_lowercase();
            query.states.is_empty()
                || query
                    .states
                    .iter()
                    .any(|wanted| wanted.trim().to_ascii_lowercase() == state)
        })
        .filter(|record| {
            query
                .metadata
                .iter()
                .all(|(key, value)| record.metadata.get(key) == Some(value))
        })
        .filter(is_listable_for_tenant)
        .collect();
    let total_items = matched.len() as u64;
    let start = (u64::from(query.page.saturating_sub(1))) * u64::from(query.page_size);
    let items = matched
        .into_iter()
        .skip(usize::try_from(start).unwrap_or(usize::MAX))
        .take(query.page_size as usize)
        .map(|record| view(&record))
        .collect();
    let total_pages = total_items.div_ceil(u64::from(query.page_size));
    Ok(OpensandboxPage {
        items,
        page: query.page,
        page_size: query.page_size,
        total_items,
        total_pages,
        has_next_page: u64::from(query.page) < total_pages,
    })
}

/// 销毁：先撤销（凭据即刻失效），再删 Pod。撤销一旦落库就返回成功；删 Pod 失败由回收器重试。
/// 创建中的实例也可以销毁：创建方会在下一步发现行已被接管，把自己建的 Pod 收走。
pub(super) async fn kill(
    manager: &OpensandboxManager,
    principal: &SandboxPrincipal,
    sandbox_id: &str,
) -> Result<(), OpensandboxError> {
    revoke_owned(manager, principal, sandbox_id, None).await
}

/// 按主体撤销一个非终态实例，带 CAS 重试；撤销成功就删 Pod、终态化。
/// `failure_reason` 非空时终态落 Failed 并留下原因（没走完的创建），否则是租户自己的销毁。
pub(super) async fn revoke_owned(
    manager: &OpensandboxManager,
    principal: &SandboxPrincipal,
    sandbox_id: &str,
    failure_reason: Option<&str>,
) -> Result<(), OpensandboxError> {
    let mut record = owned_record(manager, principal, sandbox_id).await?;
    for attempt in 0..CAS_ATTEMPTS {
        // 撤销中的实例：撤销已落库（凭据已失效），Pod 由回收器收尾。
        if record.desired_state == OpensandboxInstanceState::Stopping {
            return Ok(());
        }
        match manager
            .store
            .revoke(&record.sandbox_id, record.instance_revision, failure_reason)
            .await
        {
            Ok(revoked) => {
                tracing::info!(sandbox_id = %revoked.sandbox_id, "opensandbox sandbox revoked");
                manager.finish_stopping(&revoked).await;
                return Ok(());
            }
            // 并发的续期改了版本号：重读后接着撤。
            Err(SandboxStoreError::Conflict(_)) if attempt + 1 < CAS_ATTEMPTS => {
                let current = manager
                    .store
                    .get_instance(sandbox_id)
                    .await
                    .map_err(store)?;
                let Some(current) = current.filter(|current| {
                    current.tenant_id == principal.tenant_id()
                        && current.desired_state != OpensandboxInstanceState::WarmReady
                        && !current.desired_state.terminal()
                }) else {
                    // 重读时实例已经终结（另一次销毁抢了先）：目的已达成。
                    return Ok(());
                };
                record = current;
            }
            Err(SandboxStoreError::Conflict(_)) => break,
            Err(error) => return Err(store(error)),
        }
    }
    Err(changing(sandbox_id))
}

/// 按绝对时刻续期，可以缩短、维持或延长；不能越过创建时定下的 hard deadline。
pub(super) async fn renew_expiration(
    manager: &OpensandboxManager,
    principal: &SandboxPrincipal,
    sandbox_id: &str,
    expires_at: DateTime<Utc>,
) -> Result<DateTime<Utc>, OpensandboxError> {
    let mut record = owned_record(manager, principal, sandbox_id).await?;
    if record.desired_state != OpensandboxInstanceState::Running {
        return Err(not_running(sandbox_id));
    }
    let Some(hard_deadline_us) = record.hard_deadline_us else {
        return Err(internal("running instance without a hard deadline"));
    };
    if expires_at <= Utc::now() {
        // 上游同款的码：通用校验器写的是 `DOCKER::` 前缀，K8s 后端也一样。
        return Err(OpensandboxError::new(
            400,
            shared_types::sandbox::codes::INVALID_EXPIRATION,
            "New expiration time must be in the future.",
        ));
    }
    if expires_at.timestamp_micros() > hard_deadline_us {
        return Err(OpensandboxError::new(
            400,
            shared_types::sandbox::codes::INVALID_EXPIRATION,
            format!(
                "New expiration time exceeds the sandbox hard deadline {}",
                micros_to_datetime(hard_deadline_us).to_rfc3339()
            ),
        ));
    }
    for attempt in 0..CAS_ATTEMPTS {
        match manager
            .store
            .set_expires(
                sandbox_id,
                record.instance_revision,
                expires_at.timestamp_micros(),
            )
            .await
        {
            Ok(_) => return Ok(expires_at),
            Err(SandboxStoreError::Conflict(_)) if attempt + 1 < CAS_ATTEMPTS => {
                record = manager
                    .store
                    .get_instance(sandbox_id)
                    .await
                    .map_err(store)?
                    .ok_or_else(|| OpensandboxError::not_found(sandbox_id))?;
                if record.desired_state.terminal() {
                    return Err(OpensandboxError::not_found(sandbox_id));
                }
                if record.desired_state != OpensandboxInstanceState::Running {
                    break;
                }
            }
            Err(SandboxStoreError::Conflict(_)) => break,
            Err(error) => return Err(store(error)),
        }
    }
    Err(changing(sandbox_id))
}

/// 签发代理凭据：`exp` 取实例的 hard deadline，撤销代次取当前值。
pub(super) async fn endpoint(
    manager: &OpensandboxManager,
    principal: &SandboxPrincipal,
    sandbox_id: &str,
    port: u16,
) -> Result<OpensandboxEndpoint, OpensandboxError> {
    let record = owned_record(manager, principal, sandbox_id).await?;
    if record.desired_state != OpensandboxInstanceState::Running {
        return Err(not_running(sandbox_id));
    }
    if !manager.allowed_ports.contains(&port) && port != BOOTSTRAP_ONLY_PORT {
        return Err(OpensandboxError::invalid_parameter(format!(
            "port {port} is not exposed by this deployment"
        )));
    }
    let Some(hard_deadline_us) = record.hard_deadline_us else {
        return Err(internal("running instance without a hard deadline"));
    };
    // 向上取整：凭据不会早于 hard deadline 失效。
    let expires_at_unix =
        hard_deadline_us.saturating_add(MICROS_PER_SECOND - 1) / MICROS_PER_SECOND;
    Ok(OpensandboxEndpoint {
        endpoint: format!(
            "{}/sandboxes/{sandbox_id}/port/{port}",
            manager.endpoint_authority
        ),
        credential: manager.signer.issue(
            sandbox_id,
            port,
            expires_at_unix,
            record.revoke_generation,
        ),
    })
}

fn denied() -> OpensandboxError {
    OpensandboxError::unauthorized(
        shared_types::sandbox::codes::MISSING_OR_INVALID_SECURE_ACCESS,
        format!("This sandbox requires the {SECURE_ACCESS_HEADER} header for access."),
    )
}

/// 数据面授权。签名、有效期、绑定先过；再核对实例还在运行、撤销代次没变、没有到期。
/// 任何一步失败对外都是同一个 401，原因只进日志。
pub(super) async fn authorize(
    manager: &OpensandboxManager,
    route: OpensandboxRoute<'_>,
    credential: &str,
) -> Result<OpensandboxTarget, OpensandboxError> {
    let generation = manager
        .signer
        .verify(credential, route.sandbox_id, route.port, Utc::now().timestamp())
        .map_err(|failure| {
            tracing::debug!(sandbox_id = %route.sandbox_id, port = route.port, ?failure, "opensandbox 数据面：代理凭据被拒");
            denied()
        })?;
    let record = manager
        .store
        .get_instance(route.sandbox_id)
        .await
        .map_err(store)?
        .ok_or_else(denied)?;
    let live = record.desired_state == OpensandboxInstanceState::Running
        && record.revoke_generation == generation
        && record
            .expires_at_us
            .is_some_and(|expires| expires > now_us());
    if !live {
        tracing::debug!(sandbox_id = %route.sandbox_id, "opensandbox 数据面：实例不在运行或凭据已撤销");
        return Err(denied());
    }
    if route.port == BOOTSTRAP_ONLY_PORT {
        return Ok(OpensandboxTarget::LocalOnly);
    }
    if !manager.allowed_ports.contains(&route.port) {
        return Err(denied());
    }
    let pod_ip = manager
        .runtime
        .pod_status(&record.pod_name)
        .await
        .map_err(|error| internal(&format!("data plane pod status: {error}")))?
        .and_then(|status| status.pod_ip)
        .ok_or_else(denied)?;
    let execd_token = manager
        .cipher
        .decrypt(record.encrypted_execd_token.as_deref().unwrap_or_default())
        .map_err(|_| internal("data plane: execd token cannot be decrypted"))?;
    Ok(OpensandboxTarget::Upstream {
        address: format!("{pod_ip}:{}", route.port),
        execd_token,
    })
}
