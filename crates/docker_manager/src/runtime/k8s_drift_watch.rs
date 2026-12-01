//! UserApp 镜像漂移观察兜底（spec sandbox-image-version-drift R4，K8s 专有）。
//!
//! 承认 Kubernetes 控制器会先按旧模板创建替换 Pod：这里不做首次注入，只在
//! 「替换 Pod 因旧平台镜像持续无法提供服务」（ImagePullBackOff 跨越判定
//! 窗口）且模板镜像与平台当前引用同仓库（平台管理，归属守卫同 R1）时，
//! 有界触发一次受控镜像对齐。观察到旧镜像自行恢复服务（Running）时不做
//! 任何事；外部/钉住镜像保留；同一 app 冷却期内不重复尝试；对齐后仍失败
//! 只记录，不循环改模板。
//!
//! 对齐的依据必须来自当前模板，四件事都成立才动手：模板已交给控制器滚过
//! （没在暂停、控制器观察到了当前 generation）；触发 Pod 所属 ReplicaSet
//! 是 Deployment 的当前修订；业务容器拉取失败的镜像与模板里的一致；
//! 此刻仍在拉取失败。滚动发布到一半时，旧 ReplicaSet 的 Pod 挂在同一个
//! Deployment UID 下失败——按旧镜像也好、只改配置或拉取凭据的同镜像滚动
//! 也好——都不是当前模板拉不动，不能拿它去改模板。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures_util::StreamExt as _;
use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::Api;
use kube::runtime::watcher;
use kube::runtime::watcher::Config as WatcherConfig;
use shared_types::UserAppImageDriftWatchConfig;

use super::k8s_deployment::{
    APP_CONTAINER_NAME, APP_LABEL_PREFIX, APP_MANAGED_BY, RCODER_LABEL_PREFIX,
};

#[cfg(test)]
mod tests;

/// 拉取失败类 waiting reason（kubelet 报告的镜像不可得形态）。
/// 只认**业务容器**（`APP_CONTAINER_NAME`，精确名匹配）：任意 sidecar
/// （日志/网格/注入类）拉取失败都不触发对齐——业务容器拉取失败才是模板
/// 漂移的证据（第八轮复审 P1：前缀白名单挡不住普通 sidecar，业务容器
/// Ready 而其他 sidecar 失败时曾对 Deployment 误发 PATCH）。
fn is_image_pull_failure(pod: &Pod) -> bool {
    pod.status
        .as_ref()
        .and_then(|status| status.container_statuses.as_ref())
        .is_some_and(|statuses| {
            statuses.iter().any(|status| {
                if status.name != APP_CONTAINER_NAME {
                    return false;
                }
                status
                    .state
                    .as_ref()
                    .and_then(|state| state.waiting.as_ref())
                    .is_some_and(|waiting| {
                        matches!(
                            waiting.reason.as_deref(),
                            Some("ImagePullBackOff")
                                | Some("ErrImagePull")
                                | Some("ErrImageUploadBackOff")
                                | Some("InvalidImageName")
                        )
                    })
            })
        })
}

fn pod_app_id(pod: &Pod) -> Option<String> {
    pod.metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get(&format!("{RCODER_LABEL_PREFIX}/app-id")))
        .filter(|id| !id.is_empty())
        .cloned()
}

/// Pod 业务容器声明的镜像。容器镜像在 Pod 上不可变，它等于 Pod 创建那一刻
/// 模板里的镜像。
fn pod_app_image(pod: &Pod) -> Option<&str> {
    pod.spec
        .as_ref()?
        .containers
        .iter()
        .find(|container| container.name == APP_CONTAINER_NAME)
        .and_then(|container| container.image.as_deref())
}

/// Deployment 控制器维护的修订号注解：Deployment 上的是当前模板的修订，
/// 每个 ReplicaSet 上的是它自己那一版。
const REVISION_ANNOTATION: &str = "deployment.kubernetes.io/revision";

fn revision_annotation(metadata: &ObjectMeta) -> Option<&str> {
    metadata
        .annotations
        .as_ref()?
        .get(REVISION_ANNOTATION)
        .map(String::as_str)
}

/// 当前模板已经交给控制器滚过：控制器观察到了当前 generation，且没有在
/// 暂停。模板刚改、或者暂停时暂存的模板，都还没有按它建的 ReplicaSet，
/// Deployment 的修订号注解这时仍指着旧的。
fn template_is_rolled_out(deployment: &Deployment) -> bool {
    let paused = deployment
        .spec
        .as_ref()
        .and_then(|spec| spec.paused)
        .unwrap_or(false);
    !paused
        && matches!(
            (
                deployment.metadata.generation,
                deployment
                    .status
                    .as_ref()
                    .and_then(|status| status.observed_generation),
            ),
            (Some(generation), Some(observed)) if observed >= generation
        )
}

/// 启动漂移观察任务。返回句柄由调用方并入后台任务治理。
pub(crate) fn spawn_drift_watch(
    client: kube::Client,
    namespace: String,
    config: UserAppImageDriftWatchConfig,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let platform_repo = container_runtime_api::image_repository(&config.platform_image);
        let window = std::time::Duration::from_secs(config.pull_failure_window_seconds);
        let cooldown = std::time::Duration::from_secs(config.recovery_cooldown_seconds);
        let mut first_failure: HashMap<String, std::time::Instant> = HashMap::new();
        let last_recovery: Arc<Mutex<HashMap<String, std::time::Instant>>> =
            Arc::new(Mutex::new(HashMap::new()));
        tracing::info!(
            namespace = %namespace,
            platform_image = %config.platform_image,
            window_seconds = config.pull_failure_window_seconds,
            cooldown_seconds = config.recovery_cooldown_seconds,
            "[IMAGE_DRIFT_WATCH] started"
        );
        let pods: Api<Pod> = Api::namespaced(client.clone(), &namespace);
        let selector = format!("{APP_LABEL_PREFIX}/managed-by={APP_MANAGED_BY}");
        let watch_config = WatcherConfig::default().labels(&selector).timeout(290);
        let mut stream = Box::pin(watcher(pods, watch_config));
        loop {
            tokio::select! {
                _ = shutdown.recv() => {
                    tracing::info!("[IMAGE_DRIFT_WATCH] stopped");
                    return;
                }
                event = stream.next() => {
                    let Some(event) = event else {
                        // stream 已终结：必须重建 watcher，否则 next() 永远返回
                        // None 退化成告警空转。
                        tracing::warn!("[IMAGE_DRIFT_WATCH] watch stream ended; rebuilding watcher");
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        let pods: Api<Pod> = Api::namespaced(client.clone(), &namespace);
                        let rebuild = WatcherConfig::default().labels(&selector).timeout(290);
                        stream = Box::pin(watcher(pods, rebuild));
                        continue;
                    };
                    let pod = match event {
                        Ok(watcher::Event::Apply(pod)) | Ok(watcher::Event::InitApply(pod)) => pod,
                        Ok(watcher::Event::Delete(pod)) => {
                            // 删除事件：清理该 app 的窗口起点（避免残留 entry）。
                            if let Some(app_id) = pod_app_id(&pod) {
                                first_failure.remove(&app_id);
                            }
                            continue;
                        }
                        Ok(watcher::Event::Init) | Ok(watcher::Event::InitDone) => {
                            // 初始化不携带增量信息；失败窗口由后续 Apply 重建。
                            continue;
                        }
                        Err(error) => {
                            tracing::warn!(%error, "[IMAGE_DRIFT_WATCH] watch error (watcher retries internally)");
                            continue;
                        }
                    };
                    let Some(app_id) = pod_app_id(&pod) else {
                        continue;
                    };
                    let triggering_pod = pod
                        .metadata
                        .name
                        .clone()
                        .unwrap_or_default();
                    if !is_image_pull_failure(&pod) {
                        first_failure.remove(&app_id);
                        continue;
                    }
                    let started = *first_failure.entry(app_id.clone()).or_insert_with(std::time::Instant::now);
                    if started.elapsed() < window {
                        continue;
                    }
                    first_failure.remove(&app_id);
                    if last_recovery
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&app_id)
                        .is_some_and(|at| at.elapsed() < cooldown)
                    {
                        tracing::warn!(app = %app_id, "[IMAGE_DRIFT_WATCH] recovery on cooldown");
                        continue;
                    }
                    match recover_drifted_app(
                        client.clone(),
                        &namespace,
                        &app_id,
                        &triggering_pod,
                        &config.platform_image,
                        platform_repo,
                    )
                    .await
                    {
                        Ok(RecoveryOutcome::Aligned) => {
                            // 只有实际发出 PATCH 才消耗冷却（第九轮 P2）。
                            last_recovery
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(app_id, std::time::Instant::now());
                        }
                        Ok(RecoveryOutcome::Skipped) => {}
                        Err(error) => {
                            // PATCH 尝试失败也计冷却（防止对同一失败每窗口重试打爆）。
                            tracing::warn!(app = %app_id, %error, "[IMAGE_DRIFT_WATCH] bounded recovery failed");
                            last_recovery
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(app_id, std::time::Instant::now());
                        }
                    }
                }
            }
        }
    })
}

/// 恢复结果：Aligned = 实际发出 PATCH（消耗冷却）；Skipped = 证据失效/
/// 不满足条件跳过（**不消耗冷却**——第九轮 P2：RS 读失败等暂态错误曾把
/// 无 PATCH 的尝试也计入 1h 冷却）。
enum RecoveryOutcome {
    Aligned,
    Skipped,
}

/// 单次有界受控对齐：仅平台仓库内的旧模板滚动到当前引用。任何不满足条
/// 件都只记录并返回 Ok(Skipped)（不重试、不循环改模板）。
async fn recover_drifted_app(
    client: kube::Client,
    namespace: &str,
    app_id: &str,
    triggering_pod_name: &str,
    platform_image: &str,
    platform_repo: &str,
) -> anyhow::Result<RecoveryOutcome> {
    let deployments: Api<Deployment> = Api::namespaced(client.clone(), namespace);
    let name = format!("rcoder-app-{app_id}");
    let deployment = match deployments.get(&name).await {
        Ok(deployment) => deployment,
        // 读失败（第十轮 P2）：PATCH 未发，不构成对齐尝试——warn + Skipped，
        // 不进入调用方的冷却登记（Err 分支保留给 PATCH 尝试失败）。
        Err(error) => {
            tracing::warn!(app = %app_id, %error, "[IMAGE_DRIFT_WATCH] deployment read failed; skipping");
            return Ok(RecoveryOutcome::Skipped);
        }
    };
    // 写前复查（第七轮复审 P1）：Ready 副本已达期望说明业务容器健康——
    // 拉取失败只属于 sidecar 或瞬时抖动，不对齐。
    let ready_replicas = deployment
        .status
        .as_ref()
        .and_then(|status| status.ready_replicas)
        .unwrap_or(0);
    let desired_replicas = deployment
        .spec
        .as_ref()
        .and_then(|spec| spec.replicas)
        .unwrap_or(1);
    if desired_replicas == 0 {
        // 缩零 = 用户主动停机：拉取失败是停机前遗留的 pod 尸体，模板不该
        // 被"修复"（第九轮 P1）。
        tracing::info!(
            app = %app_id,
            "[IMAGE_DRIFT_WATCH] deployment scaled to zero; skipping alignment"
        );
        return Ok(RecoveryOutcome::Skipped);
    }
    if ready_replicas >= desired_replicas.max(1) {
        tracing::info!(
            app = %app_id,
            ready = ready_replicas,
            desired = desired_replicas,
            "[IMAGE_DRIFT_WATCH] deployment already ready; skipping alignment"
        );
        return Ok(RecoveryOutcome::Skipped);
    }
    let managed = deployment
        .metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get(&format!("{APP_LABEL_PREFIX}/managed-by")))
        .is_some_and(|value| value == APP_MANAGED_BY);
    let lifecycle_adopted = deployment
        .metadata
        .annotations
        .as_ref()
        .and_then(|annotations| annotations.get("rcoder.io/application-id"))
        .is_some();
    if !managed || !lifecycle_adopted {
        tracing::info!(app = %app_id, "[IMAGE_DRIFT_WATCH] deployment not rcoder-managed; skipping");
        return Ok(RecoveryOutcome::Skipped);
    }
    let template_image = deployment
        .spec
        .as_ref()
        .and_then(|spec| spec.template.spec.as_ref())
        .and_then(|spec| {
            spec.containers
                .iter()
                .find(|container| container.name == APP_CONTAINER_NAME)
        })
        .and_then(|container| container.image.clone());
    let Some(template_image) = template_image else {
        tracing::info!(app = %app_id, "[IMAGE_DRIFT_WATCH] deployment has no app container image; skipping");
        return Ok(RecoveryOutcome::Skipped);
    };
    if template_image == platform_image {
        tracing::info!(
            app = app_id,
            "[IMAGE_DRIFT_WATCH] template already aligned; pull failure is not drift"
        );
        return Ok(RecoveryOutcome::Skipped);
    }
    if container_runtime_api::image_repository(&template_image) != platform_repo {
        tracing::warn!(
            app = app_id,
            image = %template_image,
            "[IMAGE_DRIFT_WATCH] template image is not platform-managed; kept"
        );
        return Ok(RecoveryOutcome::Skipped);
    }
    // 写前复查触发 Pod：以下都成立才是「当前模板拉不动」的证据。
    // - 模板已交给控制器滚过：否则修订号注解还指着旧 ReplicaSet，根本
    //   没有按当前模板建的 Pod 可查，这一关不用读 Pod。
    // - owner 链仍指向当前 deployment（第八轮复审 P1）：换代后旧触发不作数。
    // - Pod 所属 ReplicaSet 是当前修订：Deployment UID 跨多次滚动不变，只核
    //   UID 挡不住旧 ReplicaSet 的 Pod。发布到一半时它们还在失败、新模板尚未
    //   Ready，照它们去改模板，覆盖的是刚发布的版本。
    // - 失败的镜像就是当前模板里的镜像。
    // - 业务容器此刻仍拉取失败：窗口期间自愈/被人工修复则不对齐。
    if !triggering_pod_name.is_empty() {
        if !template_is_rolled_out(&deployment) {
            tracing::info!(
                app = %app_id,
                "[IMAGE_DRIFT_WATCH] deployment template is not rolled out yet; skipping alignment"
            );
            return Ok(RecoveryOutcome::Skipped);
        }
        let deployment_revision = revision_annotation(&deployment.metadata);
        let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
        match pods.get(triggering_pod_name).await {
            Ok(current) => {
                // owner 链是 Pod → ReplicaSet → Deployment（实测修正：直接比
                // pod owner 与 Deployment uid 必然不匹配，会把所有对齐挡掉）。
                let chain = resolve_owner_chain(client.clone(), namespace, &current).await;
                let owner_matches = chain.as_ref().is_some_and(|chain| {
                    deployment.metadata.uid.as_deref() == Some(chain.deployment_uid.as_str())
                });
                let on_current_revision = chain
                    .as_ref()
                    .and_then(|chain| chain.replica_set_revision.as_deref())
                    .zip(deployment_revision)
                    .is_some_and(|(pod_revision, current)| pod_revision == current);
                let fails_on_template_image =
                    pod_app_image(&current) == Some(template_image.as_str());
                if !owner_matches
                    || !on_current_revision
                    || !fails_on_template_image
                    || !is_image_pull_failure(&current)
                {
                    tracing::info!(
                        app = %app_id,
                        pod = triggering_pod_name,
                        owner_matches,
                        on_current_revision,
                        fails_on_template_image,
                        "[IMAGE_DRIFT_WATCH] trigger pod is not evidence for the current template; skipping alignment"
                    );
                    return Ok(RecoveryOutcome::Skipped);
                }
            }
            Err(error) => {
                // 触发 pod 已消失（删除/重建）→ 证据失效，本轮不对齐。
                tracing::info!(
                    app = %app_id,
                    pod = triggering_pod_name,
                    %error,
                    "[IMAGE_DRIFT_WATCH] trigger pod unreadable; skipping alignment"
                );
                return Ok(RecoveryOutcome::Skipped);
            }
        }
    }
    // 前置条件：带上读取到的 resourceVersion——并发用户操作（deploy/stop 的
    // 模板写）与本次对齐互为 409 冲突，由冷却期抑制重试，不做 last-write-wins。
    let resource_version = deployment
        .metadata
        .resource_version
        .clone()
        .unwrap_or_default();
    let patch = serde_json::json!({
        "metadata": {"resourceVersion": resource_version, "annotations": {
            "rcoder.io/image-drift-recovery": format!(
                "auto epoch-{} platform {}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or_default(),
                platform_image
            )
        }},
        "spec": {"template": {"spec": {"containers": [
            {"name": APP_CONTAINER_NAME, "image": platform_image}
        ]}}}
    });
    deployments
        .patch(
            &name,
            &kube::api::PatchParams::default(),
            &kube::api::Patch::Strategic(patch),
        )
        .await
        .map_err(|error| anyhow::anyhow!("align drifted deployment {name}: {error}"))?;
    tracing::warn!(
        app = app_id,
        from = %template_image,
        to = %platform_image,
        "[IMAGE_DRIFT_WATCH] platform-managed stale template aligned after persistent pull failure"
    );
    Ok(RecoveryOutcome::Aligned)
}

/// 触发 Pod 的 owner 链：Pod → ReplicaSet → Deployment。
struct OwnerChain {
    /// controller Deployment 的 UID。
    deployment_uid: String,
    /// Pod 所属 ReplicaSet 的修订号注解，缺失为 None。
    replica_set_revision: Option<String>,
}

/// 解析触发 Pod 的 owner 链（None = 链断/非受管形态）。
async fn resolve_owner_chain(
    client: kube::Client,
    namespace: &str,
    pod: &Pod,
) -> Option<OwnerChain> {
    use k8s_openapi::api::apps::v1::ReplicaSet;
    let controller = pod
        .metadata
        .owner_references
        .as_ref()?
        .iter()
        .find(|reference| {
            reference.controller.unwrap_or(false) && reference.kind == "ReplicaSet"
        })?;
    let replica_sets: Api<ReplicaSet> = Api::namespaced(client, namespace);
    let replica_set: Option<ReplicaSet> = match replica_sets.get(&controller.name).await {
        Ok(replica_set) if replica_set.metadata.uid.as_deref() != Some(controller.uid.as_str()) => {
            // 名字复用（RS 重建同名）：取到的是新 RS，不是 pod 声明的 owner——
            // 视为链断（第九轮 P1：不核 UID 会把旧证据接到新链上）。
            None
        }
        Ok(replica_set) => Some(replica_set),
        // RS 已删除：owner 链确实断了，静默返回 None（证据失效的合理形态）。
        Err(kube::Error::Api(response)) if response.code == 404 => return None,
        // 非 NotFound 失败（网络/权限/5xx）：链**不可判** ≠ 链不匹配——静默
        // 会让 drift 治理对该 app 持续失效而只有 info 级痕迹，提 warn 可观测。
        Err(error) => {
            tracing::warn!(
                %error,
                replicaset = %controller.name,
                "[IMAGE_DRIFT_WATCH] owner chain resolution failed"
            );
            return None;
        }
    };
    let replica_set = replica_set?;
    let deployment_uid = replica_set
        .metadata
        .owner_references
        .as_ref()?
        .iter()
        .find(|reference| reference.controller.unwrap_or(false) && reference.kind == "Deployment")
        .map(|reference| reference.uid.clone())?;
    Some(OwnerChain {
        deployment_uid,
        replica_set_revision: revision_annotation(&replica_set.metadata).map(str::to_owned),
    })
}
