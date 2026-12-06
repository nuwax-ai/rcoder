//! OpenSandbox 兼容沙箱的 K8s 编排适配器（feature `kubernetes`）。
//!
//! 与 agent-runner 的 STS 路径正交：沙箱是**裸 Pod**（无 PVC/STS/Service），
//! 生命周期完全由 OpensandboxStore 的状态机 + 超时回收器驱动。
//!
//! Guaranteed QoS：requests 与 limits 严格同值（申请多少就占多少）。RuntimeClass（如 kata）
//! 由模板规格透传；模板不可用应在注册表层拒绝，而非静默回退 runc。
//!
//! 整个 Pod 以 uid 1000、零 capability 运行，没有 root 进程——沙箱内进程与 execd 同身份，
//! 隔离靠"谁都没有特权"，加 execd 自身的 non-dumpable 与 Pod 的 RuntimeDefault seccomp
//! （runc 与 Kata 上实测过的 Pod 清单）。

use k8s_openapi::api::core::v1::{
    Capabilities, Container, ContainerPort, EnvVar, Pod, PodCondition, PodSecurityContext, PodSpec,
    ResourceRequirements, SeccompProfile, SecurityContext,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use kube::{Api, Client, api::ObjectMeta};
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
#[error("sandbox k8s: {0}")]
pub struct SandboxK8sError(pub String);

fn err(context: &str, source: impl std::fmt::Display) -> SandboxK8sError {
    SandboxK8sError(format!("{context}: {source}"))
}

/// execd（沙箱里的守护进程）监听的端口。
pub const EXECD_PORT: i32 = 44772;
/// execd 从这个环境变量读访问令牌的 sha256 校验子（值形如 `sha256:<hex>`）。
const EXECD_ACCESS_TOKEN_ENV: &str = "EXECD_ACCESS_TOKEN";
const EXECD_TOKEN_HASH_PREFIX: &str = "sha256:";
const APP_LABEL: &str = "opensandbox-sandbox";
const ID_LABEL: &str = "opensandbox-sandbox-id";
/// 标记 Pod 属于哪套沙箱协议；命名空间里还有别的沙箱时靠它区分。
const PROTOCOL_LABEL: &str = "sandbox-protocol";
const PROTOCOL: &str = "opensandbox";
/// 整个 Pod 的 uid / gid。
const SANDBOX_UID_GID: i64 = 1000;

/// 裸沙箱 Pod 的创建参数（由引擎服务从模板规格 + 请求组装）。
#[derive(Debug, Clone)]
pub struct SandboxPodParams {
    pub name: String,
    pub image: String,
    /// `None` = runc。
    pub runtime_class: Option<String>,
    pub cpu_millicores: i64,
    pub memory_mib: i64,
    /// execd 访问令牌的 sha256 校验子（64 位 hex，不含前缀）。Pod 里只放它
    /// （`EXECD_ACCESS_TOKEN=sha256:<hex>`，execd release-1.3.0-rc.4 起支持）；
    /// 明文令牌只在 rcoder 手里，不出现在 Pod 规格里。
    pub access_token_hash: String,
    /// Pod 最长存活秒数（activeDeadlineSeconds，不可续期的硬顶）。
    pub max_lifetime_seconds: i64,
    /// 透传给 execd 的容器级环境（通常为空；租户的进程 env 不进 Pod）。
    pub env: Vec<(String, String)>,
    /// 温池实例的低优先级类；冷启动与用户 Pod 为 None。PriorityClass 必须预先存在，
    /// 且 rcoder 的 ServiceAccount 要有 `use` 权限，否则 API server 拒绝创建。
    pub priority_class_name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SandboxPodStatus {
    pub phase: String,
    pub pod_ip: Option<String>,
    pub pod_uid: Option<String>,
    /// Pod startTime（Unix 秒）；温池认领换算 activeDeadline 用。
    pub start_time_unix: Option<i64>,
    /// 调度器放不下时的说明（`PodScheduled=False` / `Unschedulable`）；已调度或未上报为 `None`。
    pub unschedulable: Option<String>,
}

/// 从 Pod 条件里取"调度不上"的说明（`PodScheduled=False` / `Unschedulable`）。
/// 条件命中但没有 message 时也给一个固定说明：调用方靠 `Some` 判定"调度不上"。
fn unschedulable_message(conditions: Option<&[PodCondition]>) -> Option<String> {
    let condition = conditions?.iter().find(|condition| {
        condition.type_ == "PodScheduled"
            && condition.status == "False"
            && condition.reason.as_deref() == Some("Unschedulable")
    })?;
    Some(
        condition
            .message
            .clone()
            .unwrap_or_else(|| "Unschedulable".to_string()),
    )
}

pub struct SandboxK8s {
    client: Client,
    namespace: String,
}

/// 组装裸沙箱 Pod（纯函数，便于单测；创建见 [`SandboxK8s::create_pod`]）。
/// 清单逐字节钉在 `opensandbox_pod_matches_its_frozen_manifest` 里。
fn sandbox_pod(params: &SandboxPodParams) -> Pod {
    let cpu = format!("{}m", params.cpu_millicores);
    let memory = format!("{}Mi", params.memory_mib);
    // Guaranteed：requests 与 limits 严格同值。
    let resources = ResourceRequirements {
        requests: Some(std::collections::BTreeMap::from([
            ("cpu".to_string(), Quantity(cpu.clone())),
            ("memory".to_string(), Quantity(memory.clone())),
        ])),
        limits: Some(std::collections::BTreeMap::from([
            ("cpu".to_string(), Quantity(cpu)),
            ("memory".to_string(), Quantity(memory)),
        ])),
        ..Default::default()
    };
    let mut env: Vec<EnvVar> = params
        .env
        .iter()
        .map(|(key, value)| EnvVar {
            name: key.clone(),
            value: Some(value.clone()),
            ..Default::default()
        })
        .collect();
    env.push(EnvVar {
        name: EXECD_ACCESS_TOKEN_ENV.to_string(),
        value: Some(format!(
            "{EXECD_TOKEN_HASH_PREFIX}{}",
            params.access_token_hash
        )),
        ..Default::default()
    });
    let container = Container {
        name: "execd".to_string(),
        image: Some(params.image.clone()),
        image_pull_policy: Some("IfNotPresent".to_string()),
        ports: Some(vec![ContainerPort {
            container_port: EXECD_PORT,
            protocol: Some("TCP".to_string()),
            name: Some("execd".to_string()),
            ..Default::default()
        }]),
        security_context: Some(SecurityContext {
            allow_privilege_escalation: Some(false),
            capabilities: Some(Capabilities {
                drop: Some(vec!["ALL".to_string()]),
                ..Default::default()
            }),
            ..Default::default()
        }),
        resources: Some(resources),
        env: Some(env),
        ..Default::default()
    };
    let spec = PodSpec {
        containers: vec![container],
        runtime_class_name: params.runtime_class.clone(),
        priority_class_name: params.priority_class_name.clone(),
        active_deadline_seconds: Some(params.max_lifetime_seconds),
        restart_policy: Some("Never".to_string()),
        // 沙箱里跑的是调用方的任意代码。rcoder 的 ServiceAccount 对 secrets、
        // pods/exec、statefulsets 等有完整读写权限——token 自动挂载等于把这份
        // 凭据交给沙箱内的进程。沙箱里的进程不需要访问 K8s API（对沙箱的
        // 全部操作由 rcoder 在外部完成），关掉。
        automount_service_account_token: Some(false),
        security_context: Some(PodSecurityContext {
            // seccomp：显式取 RuntimeDefault（K8s ≥1.27 未指定时的默认值），不依赖集群版本。
            seccomp_profile: Some(SeccompProfile {
                type_: "RuntimeDefault".to_string(),
                localhost_profile: None,
            }),
            run_as_user: Some(SANDBOX_UID_GID),
            run_as_group: Some(SANDBOX_UID_GID),
            run_as_non_root: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };
    Pod {
        metadata: ObjectMeta {
            name: Some(params.name.clone()),
            labels: Some(std::collections::BTreeMap::from([
                ("app".to_string(), APP_LABEL.to_string()),
                (ID_LABEL.to_string(), params.name.clone()),
                (PROTOCOL_LABEL.to_string(), PROTOCOL.to_string()),
            ])),
            ..Default::default()
        },
        spec: Some(spec),
        ..Default::default()
    }
}

impl SandboxK8s {
    pub fn new(client: Client, namespace: String) -> Self {
        Self { client, namespace }
    }

    /// 独立发现 kube 配置并自建 client（不依赖 KubernetesRuntime 实例；
    /// 组合根装配用，与主运行时共享同一集群凭据来源）。
    pub async fn discover(namespace: String) -> Result<Self, SandboxK8sError> {
        let config = kube::Config::infer()
            .await
            .map_err(|error| err("kube config", error))?;
        let client = Client::try_from(config).map_err(|error| err("kube client", error))?;
        Ok(Self::new(client, namespace))
    }

    /// 复用既有 KubernetesRuntime 的 client/namespace（字段 crate 可见）。
    pub fn from_runtime(
        runtime: &super::kubernetes_runtime::KubernetesRuntime,
        namespace: &str,
    ) -> Self {
        Self::new(runtime.client.clone(), namespace.to_string())
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// 诊断读取（日志、事件）在 [`super::k8s_sandbox_diagnostics`] 里，经这里拿 client 与 namespace。
    pub(super) fn api_handle(&self) -> (&Client, &str) {
        (&self.client, &self.namespace)
    }

    fn pods(&self) -> Api<Pod> {
        Api::namespaced(self.client.clone(), &self.namespace)
    }

    /// 创建裸沙箱 Pod（幂等由调用方以 sandbox_id 命名承担；同名冲突报错）。
    pub async fn create_pod(&self, params: &SandboxPodParams) -> Result<(), SandboxK8sError> {
        let pod = sandbox_pod(params);
        self.pods()
            .create(&kube::api::PostParams::default(), &pod)
            .await
            .map(|_| ())
            .map_err(|error| err("create pod", error))
    }

    /// 删除沙箱 Pod；返回是否存在（404 视为已删除，幂等成功）。
    pub async fn delete_pod(&self, name: &str) -> Result<bool, SandboxK8sError> {
        match self
            .pods()
            .delete(name, &kube::api::DeleteParams::default())
            .await
        {
            Ok(_) => Ok(true),
            Err(kube::Error::Api(response)) if response.code == 404 => Ok(false),
            Err(error) => Err(err("delete pod", error)),
        }
    }

    /// 重置 Pod activeDeadlineSeconds（温池认领时续命：K8s 语义为更新即重置计时，
    /// 否则认领的实例会在"spawn 时刻 + 温池闲置 TTL"被无条件杀掉）。
    pub async fn patch_pod_deadline(
        &self,
        name: &str,
        seconds: i64,
    ) -> Result<(), SandboxK8sError> {
        let patch = kube::api::Patch::Merge(serde_json::json!({
            "spec": { "activeDeadlineSeconds": seconds }
        }));
        self.pods()
            .patch(name, &kube::api::PatchParams::default(), &patch)
            .await
            .map(|_| ())
            .map_err(|error| err("patch pod deadline", error))
    }

    pub async fn pod_status(
        &self,
        name: &str,
    ) -> Result<Option<SandboxPodStatus>, SandboxK8sError> {
        match self.pods().get(name).await {
            Ok(pod) => Ok(Some(SandboxPodStatus {
                phase: pod
                    .status
                    .as_ref()
                    .and_then(|status| status.phase.clone())
                    .unwrap_or_else(|| "Unknown".to_string()),
                pod_ip: pod.status.as_ref().and_then(|status| status.pod_ip.clone()),
                pod_uid: pod.metadata.uid.clone(),
                start_time_unix: pod
                    .status
                    .as_ref()
                    .and_then(|status| status.start_time.as_ref())
                    .map(|time| time.0.as_second()),
                unschedulable: pod
                    .status
                    .as_ref()
                    .and_then(|status| unschedulable_message(status.conditions.as_deref())),
            })),
            Err(kube::Error::Api(response)) if response.code == 404 => Ok(None),
            Err(error) => Err(err("get pod", error)),
        }
    }

    /// 轮询至 Running 且分配 PodIP（简单轮询；watch 化是后续优化项）。
    pub async fn wait_ready(
        &self,
        name: &str,
        deadline: Duration,
    ) -> Result<SandboxPodStatus, SandboxK8sError> {
        let started = std::time::Instant::now();
        loop {
            let status = self.pod_status(name).await?;
            match status {
                Some(status) if status.phase == "Running" && status.pod_ip.is_some() => {
                    return Ok(status);
                }
                Some(status) if matches!(status.phase.as_str(), "Failed" | "Succeeded") => {
                    return Err(SandboxK8sError(format!(
                        "sandbox pod {name} reached terminal phase {}",
                        status.phase
                    )));
                }
                _ => {}
            }
            if started.elapsed() >= deadline {
                return Err(SandboxK8sError(format!(
                    "sandbox pod {name} not ready within {:?}",
                    deadline
                )));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> SandboxPodParams {
        SandboxPodParams {
            name: "sbx-test".to_string(),
            image: "opensandbox-sandbox:test".to_string(),
            runtime_class: None,
            cpu_millicores: 1000,
            memory_mib: 1024,
            access_token_hash: "0123456789abcdef".repeat(4),
            max_lifetime_seconds: 300,
            env: Vec::new(),
            priority_class_name: None,
        }
    }

    /// 反例：沙箱 Pod 若默认挂载 rcoder 的 ServiceAccount token，而该账号对 secrets /
    /// pods/exec / statefulsets 有完整读写权限，等于把这份凭据交给沙箱内的进程。
    #[test]
    fn sandbox_pod_does_not_mount_the_service_account_token() {
        let spec = sandbox_pod(&params()).spec.expect("pod spec");
        assert_eq!(spec.automount_service_account_token, Some(false));
    }

    #[test]
    fn sandbox_pod_pins_the_default_seccomp_profile() {
        let spec = sandbox_pod(&params()).spec.expect("pod spec");
        let profile = spec
            .security_context
            .expect("pod security context")
            .seccomp_profile;
        assert_eq!(
            profile.map(|profile| profile.type_),
            Some("RuntimeDefault".to_string())
        );
    }

    /// OpenSandbox 沙箱：整个 Pod 以 uid 1000、零 capability 运行，令牌只经环境变量交给 execd。
    /// 这份姿态与在 runc 与 Kata 上实测过的 Pod 清单一致。
    #[test]
    fn opensandbox_pod_runs_execd_unprivileged_with_only_the_token_env() {
        let pod = sandbox_pod(&params());
        assert_eq!(pod.metadata.name.as_deref(), Some("sbx-test"));
        let labels = pod.metadata.labels.as_ref().expect("labels");
        assert_eq!(
            labels.get("app").map(String::as_str),
            Some("opensandbox-sandbox")
        );
        assert_eq!(
            labels.get("opensandbox-sandbox-id").map(String::as_str),
            Some("sbx-test")
        );

        let spec = pod.spec.expect("pod spec");
        assert_eq!(spec.automount_service_account_token, Some(false));
        assert_eq!(spec.active_deadline_seconds, Some(300));
        let pod_context = spec.security_context.expect("pod security context");
        assert_eq!(pod_context.run_as_user, Some(1000));
        assert_eq!(pod_context.run_as_group, Some(1000));
        assert_eq!(pod_context.run_as_non_root, Some(true));
        assert_eq!(
            pod_context.seccomp_profile.map(|profile| profile.type_),
            Some("RuntimeDefault".to_string())
        );

        let container = &spec.containers[0];
        assert_eq!(container.name, "execd");
        assert_eq!(container.image.as_deref(), Some("opensandbox-sandbox:test"));
        let port = &container.ports.as_ref().expect("ports")[0];
        assert_eq!(
            (port.name.as_deref(), port.container_port),
            (Some("execd"), 44772)
        );
        let container_context = container
            .security_context
            .as_ref()
            .expect("container security context");
        assert_eq!(container_context.allow_privilege_escalation, Some(false));
        assert_eq!(
            container_context
                .capabilities
                .as_ref()
                .and_then(|capabilities| capabilities.drop.clone()),
            Some(vec!["ALL".to_string()])
        );
        let env: Vec<(&str, &str)> = container
            .env
            .iter()
            .flatten()
            .filter_map(|var| var.value.as_deref().map(|value| (var.name.as_str(), value)))
            .collect();
        // Pod 规格里只有令牌的 sha256 校验子，没有明文
        assert_eq!(
            env,
            [(
                "EXECD_ACCESS_TOKEN",
                "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            )]
        );
        let resources = container.resources.as_ref().expect("resources");
        assert_eq!(resources.requests, resources.limits);
    }

    /// 可选项全给上的完整清单，逐字节钉死：rcoder 建出来的沙箱 Pod 不能因为重构适配器而变样。
    #[test]
    fn opensandbox_pod_matches_its_frozen_manifest() {
        let pod = sandbox_pod(&SandboxPodParams {
            image: "registry/opensandbox-sandbox:tag@sha256:abc".to_string(),
            runtime_class: Some("kata-clh-runtime-rs".to_string()),
            cpu_millicores: 1000,
            memory_mib: 2048,
            env: vec![("TZ".to_string(), "UTC".to_string())],
            priority_class_name: Some("nuwax-warm-pool".to_string()),
            ..params()
        });
        let expected = r#"{"apiVersion":"v1","kind":"Pod","metadata":{"labels":{"app":"opensandbox-sandbox","opensandbox-sandbox-id":"sbx-test","sandbox-protocol":"opensandbox"},"name":"sbx-test"},"spec":{"activeDeadlineSeconds":300,"automountServiceAccountToken":false,"containers":[{"env":[{"name":"TZ","value":"UTC"},{"name":"EXECD_ACCESS_TOKEN","value":"sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}],"image":"registry/opensandbox-sandbox:tag@sha256:abc","imagePullPolicy":"IfNotPresent","name":"execd","ports":[{"containerPort":44772,"name":"execd","protocol":"TCP"}],"resources":{"limits":{"cpu":"1000m","memory":"2048Mi"},"requests":{"cpu":"1000m","memory":"2048Mi"}},"securityContext":{"allowPrivilegeEscalation":false,"capabilities":{"drop":["ALL"]}}}],"priorityClassName":"nuwax-warm-pool","restartPolicy":"Never","runtimeClassName":"kata-clh-runtime-rs","securityContext":{"runAsGroup":1000,"runAsNonRoot":true,"runAsUser":1000,"seccompProfile":{"type":"RuntimeDefault"}}}}"#;
        assert_eq!(serde_json::to_string(&pod).expect("pod json"), expected);
    }

    #[test]
    fn sandbox_pod_sets_the_requested_priority_class() {
        let params = SandboxPodParams {
            priority_class_name: Some("nuwax-warm-pool".to_string()),
            ..params()
        };
        let spec = sandbox_pod(&params).spec.expect("pod spec");
        assert_eq!(spec.priority_class_name.as_deref(), Some("nuwax-warm-pool"));
    }

    #[test]
    fn sandbox_pod_omits_the_priority_class_when_not_requested() {
        let spec = sandbox_pod(&params()).spec.expect("pod spec");
        assert!(spec.priority_class_name.is_none());
    }

    #[test]
    fn opensandbox_pod_keeps_extra_container_env() {
        let params = SandboxPodParams {
            env: vec![("TZ".to_string(), "UTC".to_string())],
            ..params()
        };
        let spec = sandbox_pod(&params).spec.expect("pod spec");
        let names: Vec<&str> = spec.containers[0]
            .env
            .iter()
            .flatten()
            .map(|var| var.name.as_str())
            .collect();
        assert_eq!(names, ["TZ", "EXECD_ACCESS_TOKEN"]);
    }

    fn condition(
        kind: &str,
        status: &str,
        reason: Option<&str>,
        message: Option<&str>,
    ) -> PodCondition {
        PodCondition {
            type_: kind.to_string(),
            status: status.to_string(),
            reason: reason.map(str::to_string),
            message: message.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn unschedulable_is_reported_only_for_the_scheduling_condition() {
        let message = unschedulable_message(Some(&[condition(
            "PodScheduled",
            "False",
            Some("Unschedulable"),
            Some("0/3 nodes are available: 3 Insufficient cpu."),
        )]));
        assert_eq!(
            message.as_deref(),
            Some("0/3 nodes are available: 3 Insufficient cpu.")
        );
        // 已调度、或别的条件为 False（如 readiness 还没过）都不算调度不上
        assert!(
            unschedulable_message(Some(&[condition("PodScheduled", "True", None, None)])).is_none()
        );
        assert!(
            unschedulable_message(Some(&[condition(
                "Ready",
                "False",
                Some("ContainersNotReady"),
                None
            )]))
            .is_none()
        );
        assert!(unschedulable_message(None).is_none());
    }

    #[test]
    fn unschedulable_without_a_message_is_still_reported() {
        let message = unschedulable_message(Some(&[condition(
            "PodScheduled",
            "False",
            Some("Unschedulable"),
            None,
        )]));
        assert!(message.is_some(), "条件命中就必须报，不能当成正常等待");
    }
}
