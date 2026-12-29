//! service 层工具函数（错误映射 / 校验 / 状态派生 / 类型映射）

use container_runtime_api::{
    ContainerFailureReason, ContainerRuntimeError, CreationStage, DeploymentStatus,
    ExposeType as RtExposeType, HealthCheckType as RtHealthCheckType,
};
#[cfg(test)]
use shared_types::ServiceType;

use super::models::*;

/// ContainerRuntimeError → AppOperationError 精确映射。
///
/// `ctx` = 动作前缀（如 "[APP] create_deployment 失败 app_id=app-xxx"），拼入 message。
/// thiserror variant 无 source，`{e}` 即 variant Display（含原始 daemon message）。
pub(super) fn map_runtime_error(ctx: &str, e: ContainerRuntimeError) -> AppOperationError {
    match e {
        ContainerRuntimeError::RequestRejected(mut rejection) => {
            rejection.message = format!("{ctx}: {}", rejection.message);
            AppOperationError::RuntimeRejected(rejection)
        }
        ContainerRuntimeError::Conflict(_) => AppOperationError::Conflict(format!("{ctx}: {e}")),
        ContainerRuntimeError::OperationInProgress(operation) => {
            tracing::debug!(%operation, context = ctx, "runtime occupied operation has no authoritative holder projection at this boundary");
            AppOperationError::operation_in_progress(
                None,
                shared_types::OperationInProgressData::default(),
            )
        }
        ContainerRuntimeError::CreationAborted { progress, source } => {
            if progress.safe_finish_ok() {
                return map_runtime_error(ctx, *source);
            }
            // Cumulative write evidence belongs to this creation, even when
            // its last transport error looks like an ordinary read timeout.
            let stage = match progress.failed_at {
                CreationStage::Capture => "creation_capture",
                CreationStage::PvcEnsure => "creation_pvc_ensure",
                CreationStage::StorageClaim => "creation_storage_claim",
                CreationStage::WriteGeneration => "creation_write_generation",
                CreationStage::ApplyService => "creation_apply_service",
            };
            let mut failure = map_runtime_error(ctx, *source).wake_failure(stage);
            failure.code = shared_types::ERR_OPERATION_OUTCOME_UNKNOWN.into();
            failure.stage = stage.into();
            failure.retryable = false;
            AppOperationError::Diagnostic(failure)
        }
        // Runtime variants retain their specific diagnostic code. Mutation
        // completion and durable recovery fences are decided by the caller.
        _ => {
            let (code, _) = container_runtime_api::runtime_error_code(&e);
            AppOperationError::Diagnostic(shared_types::WakeFailure::new(
                code,
                "runtime",
                format!("{ctx}: {e}"),
            ))
        }
    }
}

/// Mapping for an actual runtime write, after the caller has captured its target.
/// A lost reply retains the underlying cause and never authorizes a replay.
pub(super) fn map_runtime_mutation_error(
    stage: &'static str,
    ctx: &str,
    error: ContainerRuntimeError,
) -> AppOperationError {
    let unknown = container_runtime_api::runtime_mutation_outcome_unknown(&error);
    let creation = matches!(&error, ContainerRuntimeError::CreationAborted { .. });
    let mapped = map_runtime_error(ctx, error);
    if unknown {
        let mut failure = mapped.wake_failure(stage);
        failure.code = shared_types::ERR_OPERATION_OUTCOME_UNKNOWN.into();
        if !creation {
            failure.stage = stage.into();
        }
        failure.retryable = false;
        AppOperationError::Diagnostic(failure)
    } else if let AppOperationError::Diagnostic(mut failure) = mapped {
        failure.stage = stage.into();
        AppOperationError::Diagnostic(failure)
    } else {
        mapped
    }
}

/// io::Error → AppOperationError 精确映射。
///
/// `is_file_op=true`（read_to_string/write/remove_file）：NotFound → FileNotFound(404)
/// `is_file_op=false`（create_dir_all/metadata/canonicalize/read_dir/remove_dir_all）：→ Backend
/// （目录层 NotFound 通常已被上游 app_dir.exists() 守卫拦截，漏到这属异常，归 Backend）
pub(super) fn map_io_error(ctx: &str, e: std::io::Error, is_file_op: bool) -> AppOperationError {
    match e.kind() {
        std::io::ErrorKind::NotFound if is_file_op => {
            AppOperationError::FileNotFound(format!("{ctx}: {e}"))
        }
        _ => AppOperationError::Backend(format!("{ctx}: {e}")),
    }
}

/// 校验 upload target（app 根相对路径）。
///
/// 拒绝空 / 绝对路径 / 含 `..` 组件——在 `create_dir_all` **之前**拦截，避免 path traversal
/// 副作用（target 含 `../` 时 create_dir_all 会先在工作空间外创建目录，虽后续 `starts_with`
/// 拒绝，但目录已落盘）。
pub(super) fn validate_upload_target(target: &str) -> AppResult<()> {
    if target.trim_end_matches('/').is_empty() {
        return Err(AppOperationError::Validation(
            "target must not be empty".to_string(),
        ));
    }
    if target.starts_with('/') {
        return Err(AppOperationError::Validation(
            "target must be relative (app-root-relative)".to_string(),
        ));
    }
    if std::path::Path::new(target)
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(AppOperationError::Validation(
            "target must not contain '..'".to_string(),
        ));
    }
    Ok(())
}

/// K8s 运行容器 Service 恒声明的平台端口里，与 `port` 同号的那一个（名字）；没有则 None。
/// 应用自己的端口与它同号、名字又不同时，Service 会被 apiserver 以 "Duplicate value" 整个
/// 拒掉，创建入口据此拒绝（同名同号按撞名处理，不在此列）。清单与 docker_manager
/// `app_service_spec` 补的平台端口相同，改动要同步；宿主机形态的 Service 另声明 app-cli 管理口。
pub(super) fn app_service_platform_port(port: u16) -> Option<&'static str> {
    match port {
        shared_types::TTYD_PORT => Some("ttyd"),
        shared_types::DBX_PORT => Some("dbx"),
        shared_types::AGENT_FILE_SERVER_PORT => Some("file-server"),
        shared_types::APP_CLI_ADMIN_PORT if shared_types::is_deploy_host() => Some("app-cli-admin"),
        _ => None,
    }
}

/// 校验 app_id 格式（小写字母数字，≤ USERAPP_APP_ID_MAX_LEN）
///
/// app_id 直接来自 HTTP 路径参数，会流入文件系统路径拼接（delete/upload/logs/list）。
/// 此校验是路径穿越的纵深防御（Fail Fast）：白名单字符集 `[a-z0-9]` 天然排除
/// `..`、`/`、绝对路径，避免恶意 app_id 触达工作空间目录之外。
///
/// 不强制 `app` 前缀：create_app 缺省自动生成 `app{8hex}`，外部也可指定自有
/// 体系 ID（如 Java 侧数值 project_id，≤20 位）。两者命名空间不冲突——下游无
/// `strip_prefix("app")` 归一化，`app123` 与 `123` 是两个独立 app；create 侧
/// 另有唯一性检查兜底。
///
/// **禁 `-`（builder 复合键结构性要求）**：dev builder 容器以
/// `{user_id}-{app_id}` 复合 identifier 定位（见
/// `shared_types::builder_instance_id`），唯一可用分隔符是 `-`（K8s svc 名
/// DNS-1035 不允许 `.`/`_`），app_id 段含 `-` 会使复合串解析歧义——入口拒绝。
///
/// 长度上限 22（`USERAPP_APP_ID_MAX_LEN`）：K8s 下 builder STS pod 的
/// controller-revision-hash label = `rcoder-app-builder-{user_id}-{app_id}-{10位hash}`
/// 受 K8s 63 字节限（user_id 现网 10 位），超长复合 id 创建必然失败且表象
/// 含糊——入口拒绝。
pub(super) fn validate_app_id(app_id: &str) -> AppResult<()> {
    if app_id.is_empty() {
        return Err(AppOperationError::Validation(
            "invalid app_id: must not be empty".to_string(),
        ));
    }
    if app_id.len() > shared_types::USERAPP_APP_ID_MAX_LEN {
        return Err(AppOperationError::Validation(format!(
            "invalid app_id: length {} exceeds {} (K8s StatefulSet label 63-byte limit, \
             see USERAPP_APP_ID_MAX_LEN)",
            app_id.len(),
            shared_types::USERAPP_APP_ID_MAX_LEN
        )));
    }
    // 小写字母数字与内部 '-'（DNS-1123 label segment：首尾必须字母数字；
    // 复合键时代的 '-' 全禁令随用户绑定移除失效——共享模型下 app_id 无
    // 分隔符歧义，支持 `app-xxx` 形态与纯数值 project_id）
    let valid_charset = app_id
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    let valid_edges = app_id
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric())
        && app_id
            .chars()
            .last()
            .is_some_and(|c| c.is_ascii_alphanumeric());
    if !valid_charset || !valid_edges {
        return Err(AppOperationError::Validation(format!(
            "invalid app_id: must be lowercase alphanumeric with inner hyphens (DNS-1123 label), got '{app_id}'"
        )));
    }
    Ok(())
}

/// 运行时 phase → 应用状态枚举
pub(super) fn phase_to_status(phase: &str) -> AppStatus {
    match phase {
        "Running" => AppStatus::Running,
        "Stopped" | "ScaledDown" => AppStatus::Stopped,
        "Starting" | "Pending" | "Creating" => AppStatus::Starting,
        "Error" | "Failed" => AppStatus::Error,
        _ => AppStatus::Created,
    }
}

/// 容器失败原因分类（契约 C4）：**结构化 reason 字段优先**（[`ContainerFailureReason`]
/// 类型化、边界已 parse），message 白名单仅作单点收窄兜底（[`extract_reason`]，
/// 整 token 不子串）。都未命中 → None，调用方按 "Error" 兜底
/// （输出与 message 回扫时代一致）。
pub(super) fn classify_k8s_reason(
    reason: Option<ContainerFailureReason>,
    message: Option<&str>,
) -> Option<ContainerFailureReason> {
    reason.or_else(|| message.and_then(extract_reason))
}

/// message 兜底白名单（单点文档化，非主判据——主判据是结构化 reason 字段）。
/// 整 token 等值匹配（不子串），命中顺序按 [`ContainerFailureReason::ALL`] 优先序。
fn extract_reason(msg: &str) -> Option<ContainerFailureReason> {
    ContainerFailureReason::ALL
        .into_iter()
        .find(|r| message_has_token(msg, r.as_str()))
}

fn message_has_token(msg: &str, token: &str) -> bool {
    msg.split_whitespace()
        .map(|raw| raw.trim_matches(|c: char| !(c.is_alphanumeric() || c == '_')))
        .any(|t| t == token)
}

/// 由 DeploymentStatus 派生 conditions（见设计文档 §6.3 派生表）
///
/// 与 headline 的 `AppStatus` 同源、不矛盾：`status` 给 Java 做状态机判断，
/// `conditions[]` 给人/前端做细粒度诊断。`last_transition_time` 在无状态下不持久
/// 追踪（rcoder 不持有上一时刻状态），统一为 `None`。
pub(super) fn derive_conditions(status: &DeploymentStatus) -> Vec<Condition> {
    let app_status = phase_to_status(&status.phase);
    let mk = |t: &str, s: &str, reason: Option<&str>, msg: Option<String>| Condition {
        r#type: t.to_string(),
        status: s.to_string(),
        reason: reason.map(str::to_string),
        message: msg,
        last_transition_time: None,
    };
    match app_status {
        AppStatus::Error => {
            let reason = classify_k8s_reason(status.reason, status.message.as_deref())
                .map_or("Error", |r| r.as_str());
            vec![
                mk("Error", "True", Some(reason), status.message.clone()),
                mk("Ready", "False", Some("Error"), None),
            ]
        }
        AppStatus::Running => vec![
            mk("Ready", "True", None, None),
            mk("Available", "True", None, None),
        ],
        AppStatus::Stopped => vec![
            mk("Ready", "False", Some("ScaledDown"), None),
            mk("Available", "False", Some("ScaledDown"), None),
        ],
        AppStatus::Starting => vec![
            mk("Progressing", "True", Some("Starting"), None),
            mk("Ready", "False", Some("Starting"), None),
        ],
        AppStatus::Created => vec![mk("Ready", "False", Some("Created"), None)],
    }
}

/// 由 DeploymentStatus 派生健康信息
pub(super) fn health_from_status(status: &DeploymentStatus) -> HealthInfo {
    HealthInfo {
        status: status.phase.clone(),
        instance: Some(InstanceInfo {
            name: shared_types::app_runtime_container_name(&status.app_id),
            phase: status.phase.clone(),
            ready: status.ready_replicas > 0,
            restart_count: status.restart_count,
            node: status.node.clone().unwrap_or_default(),
            ip: status.pod_ip.clone().unwrap_or_default(),
            started_at: status.started_at.clone(),
        }),
        probes: None,
    }
}

/// models::ExposeType → container_runtime_api::ExposeType
pub(super) fn map_expose_type(e: &ExposeType) -> RtExposeType {
    match e {
        ExposeType::Http => RtExposeType::Http,
        ExposeType::Tcp => RtExposeType::Tcp,
    }
}

/// models::HealthCheckType → container_runtime_api::HealthCheckType
pub(super) fn map_health_check_type(t: &HealthCheckType) -> RtHealthCheckType {
    match t {
        HealthCheckType::Http => RtHealthCheckType::Http,
        HealthCheckType::Tcp => RtHealthCheckType::Tcp,
        HealthCheckType::Exec => RtHealthCheckType::Exec,
        HealthCheckType::None => RtHealthCheckType::None,
    }
}

/// 校验 K8s 存储大小（K8s Quantity）：1Gi ≤ size ≤ 100Ti
///
/// 独立校验函数（不依赖 rcoder），create/update 时 storage/ephemeral_storage 校验共用。
/// 与 `rcoder::handler::pod_handler::validate_k8s_storage_size` 语义一致（同源）。
// validate_k8s_storage_size 下沉到 container-runtime-api（共享，避免双份维护）
pub(super) use container_runtime_api::validate_k8s_storage_size;

#[cfg(test)]
mod tests {
    use super::*;
    use container_runtime_api::{ExposeType as RtExposeType, HealthCheckType as RtHealthCheckType};

    // ---------------- validate_app_id ----------------

    #[test]
    fn validate_app_id_ok() {
        assert!(validate_app_id("appordersvc").is_ok());
        assert!(validate_app_id("app1a2b3c4d").is_ok());
        assert!(validate_app_id("appa").is_ok()); // 最短合法
        assert!(validate_app_id("app-e2e-empty1").is_ok()); // 内部连字符（复合键禁令解除）
        // 外部自有体系 ID：纯数值（Java 侧 project_id，≤20 位）
        assert!(validate_app_id("1234567890123456789").is_ok());
        assert!(validate_app_id("123").is_ok());
        // 上限边界：恰好 22 字符
        let edge = format!("app{}", "x".repeat(19));
        assert_eq!(edge.len(), shared_types::USERAPP_APP_ID_MAX_LEN);
        assert!(validate_app_id(&edge).is_ok());
    }

    #[test]
    fn validate_app_id_err_too_long() {
        // 超 22：K8s builder STS revision-hash label 超 63 字节必炸
        //（复合 identifier {user_id}-{app_id} 预算），
        // 入口 Fail Fast（而非 apiserver FailedCreate 含糊表象）
        let too_long = format!("app{}", "x".repeat(20));
        let err = validate_app_id(&too_long).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("USERAPP_APP_ID_MAX_LEN") || msg.contains("22"),
            "报错应带上限指引: {msg}"
        );
    }

    #[test]
    fn validate_app_id_err_empty() {
        // 空串非法
        assert!(validate_app_id("").is_err());
    }

    #[test]
    fn validate_app_id_err_bare_prefix() {
        // 裸 "app"（无 '-' 前缀时代尾部 '-'）现为合法短 id；
        // 连字符拒绝改由本用例锚定
        assert!(validate_app_id("app").is_ok());
        assert!(validate_app_id("app-").is_err());
    }

    #[test]
    fn validate_app_id_err_uppercase() {
        // 大写非法（DNS-1123 label）
        assert!(validate_app_id("appUPPER").is_err());
    }

    #[test]
    fn validate_app_id_err_path_traversal() {
        // 含 ../ 等穿越字符
        assert!(validate_app_id("app../../../etc").is_err());
    }

    #[test]
    fn validate_app_id_err_trailing_dash() {
        // 尾部 '-' 非法
        assert!(validate_app_id("apptrailing-").is_err());
    }

    // ---------------- app_service_platform_port ----------------

    #[test]
    fn platform_service_ports_are_recognised_by_number() {
        assert_eq!(app_service_platform_port(7681), Some("ttyd"));
        assert_eq!(app_service_platform_port(4224), Some("dbx"));
        assert_eq!(app_service_platform_port(60000), Some("file-server"));
        assert_eq!(app_service_platform_port(9080), None);
        assert_eq!(app_service_platform_port(8080), None);
    }

    #[test]
    fn admin_port_is_a_platform_port_only_in_the_host_form() {
        assert_eq!(
            app_service_platform_port(3010),
            shared_types::is_deploy_host().then_some("app-cli-admin")
        );
    }

    // ---------------- validate_upload_target ----------------

    #[test]
    fn validate_upload_target_ok() {
        assert!(validate_upload_target("code/app.jar").is_ok());
        assert!(validate_upload_target("data/db/file").is_ok());
    }

    #[test]
    fn validate_upload_target_err_traversal() {
        assert!(validate_upload_target("../etc/passwd").is_err());
    }

    #[test]
    fn validate_upload_target_err_absolute() {
        assert!(validate_upload_target("/absolute").is_err());
    }

    #[test]
    fn validate_upload_target_err_empty() {
        assert!(validate_upload_target("").is_err());
    }

    // ---------------- phase_to_status ----------------

    #[test]
    fn phase_to_status_running() {
        assert_eq!(phase_to_status("Running"), AppStatus::Running);
    }

    #[test]
    fn phase_to_status_stopped() {
        assert_eq!(phase_to_status("Stopped"), AppStatus::Stopped);
        assert_eq!(phase_to_status("ScaledDown"), AppStatus::Stopped);
    }

    #[test]
    fn phase_to_status_starting() {
        assert_eq!(phase_to_status("Starting"), AppStatus::Starting);
        assert_eq!(phase_to_status("Pending"), AppStatus::Starting);
    }

    #[test]
    fn phase_to_status_error() {
        assert_eq!(phase_to_status("Error"), AppStatus::Error);
        assert_eq!(phase_to_status("Failed"), AppStatus::Error);
    }

    #[test]
    fn phase_to_status_unknown_falls_back_to_created() {
        assert_eq!(phase_to_status("unknown"), AppStatus::Created);
    }

    // ---------------- extract_reason ----------------

    #[test]
    fn extract_reason_finds_known_code() {
        assert_eq!(
            extract_reason("Back-off restarting... CrashLoopBackOff"),
            Some(ContainerFailureReason::CrashLoopBackOff)
        );
        assert_eq!(
            extract_reason("ImagePullBackOff: pull failed"),
            Some(ContainerFailureReason::ImagePullBackOff)
        );
        assert_eq!(
            extract_reason("ErrImagePull"),
            Some(ContainerFailureReason::ErrImagePull)
        );
        assert_eq!(
            extract_reason("OOMKilled"),
            Some(ContainerFailureReason::OOMKilled)
        );
    }

    #[test]
    fn extract_reason_returns_none_for_normal_log() {
        assert_eq!(extract_reason("normal log message"), None);
    }

    // ---------------- classify_k8s_reason（契约 C4） ----------------

    #[test]
    fn structured_reason_wins_without_message_match() {
        // T003 反例（修复前必挂）: reason 字段结构化命中, message 无该词也必须分类。
        assert_eq!(
            classify_k8s_reason(
                Some(ContainerFailureReason::CrashLoopBackOff),
                Some("back-off 5m0s")
            ),
            Some(ContainerFailureReason::CrashLoopBackOff)
        );
        assert_eq!(
            classify_k8s_reason(Some(ContainerFailureReason::OOMKilled), None),
            Some(ContainerFailureReason::OOMKilled)
        );
    }

    #[test]
    fn message_fallback_is_whitelist_only_and_token_scoped() {
        // 结构化字段缺失/未知 → 单点 message 白名单兜底; 过宽子串不得吞错。
        assert_eq!(
            classify_k8s_reason(None, Some("ImagePullBackOff: pull failed")),
            Some(ContainerFailureReason::ImagePullBackOff)
        );
        assert_eq!(
            classify_k8s_reason(None, Some("xCrashLoopBackOffx foo")),
            None,
            "子串含关键词但非整 token 不得吞错"
        );
        assert_eq!(classify_k8s_reason(None, Some("normal log message")), None);
    }

    // ---------------- map_expose_type / map_health_check_type ----------------

    #[test]
    fn map_expose_type_maps_variants() {
        assert!(matches!(
            map_expose_type(&ExposeType::Http),
            RtExposeType::Http
        ));
        assert!(matches!(
            map_expose_type(&ExposeType::Tcp),
            RtExposeType::Tcp
        ));
    }

    #[test]
    fn map_health_check_type_maps_variants() {
        assert!(matches!(
            map_health_check_type(&HealthCheckType::Http),
            RtHealthCheckType::Http
        ));
        assert!(matches!(
            map_health_check_type(&HealthCheckType::Tcp),
            RtHealthCheckType::Tcp
        ));
        assert!(matches!(
            map_health_check_type(&HealthCheckType::Exec),
            RtHealthCheckType::Exec
        ));
        assert!(matches!(
            map_health_check_type(&HealthCheckType::None),
            RtHealthCheckType::None
        ));
    }
}

#[cfg(test)]
mod implementation_runtime_identity_tests {
    use super::*;
    #[test]
    fn runtime_in_progress_does_not_promote_legacy_annotation_to_operation_identity() {
        let error = map_runtime_error(
            "wake status probe",
            ContainerRuntimeError::OperationInProgress(Box::new(
                shared_types::UserAppOperationInProgress {
                    app_id: "app1".into(),
                    service_type: ServiceType::Userapp,
                    resource_name: "app1-operation".into(),
                    operation_id: Some("original-runtime-op".into()),
                },
            )),
        );
        assert_eq!(error.code(), shared_types::ERR_OPERATION_IN_PROGRESS);
        assert_eq!(error.operation_id(), None);
        assert!(!error.message().contains("original-runtime-op"));
        assert_eq!(
            error.operation_in_progress_data(),
            Some(shared_types::OperationInProgressData::default())
        );
    }
}
