use super::*;

/// Runtime disappearance must be acknowledged before the captured catalog can
/// retire. The engine keeps the same ordering for explicit and idle stops.
pub(super) async fn stop_ordinary_workload(
    state: &AppState,
    admission: &rcoder_storage::WorkloadAdmissionGuard,
    identifier: &str,
    service_type: &ServiceType,
) -> Result<bool, AppError> {
    state
        .stop_ordinary_agent_workload(admission, identifier, service_type)
        .await
        .map_err(stop_error_to_app_error)
}

/// Stop/Restart 失败阶段的穷尽映射：不再把 Conflict、停止结果未知、退休未决
/// 等统一重建为通用后端错误；新增阶段变体会迫使本 match 补齐。
/// 物理退出→条件退休顺序与登记/claim 保护语义不变。
pub(super) fn stop_error_to_app_error(
    error: rcoder_engine::app_state::AgentWorkloadStopError,
) -> AppError {
    use rcoder_engine::app_state::AgentWorkloadStopError as Stop;
    use shared_types::error_codes as ec;

    let pending_note =
        |pending: &Option<Vec<container_runtime_api::AgentServiceCleanupFailure>>| {
            pending
                .as_ref()
                .map(|list| format!("; pending Service cleanup: {list:?}"))
                .unwrap_or_default()
        };

    match error {
        // 读观测失败：只读上下文（不可达/超时可重试）
        Stop::Capture(cause) => container_runtime_api::runtime_app_error(
            &cause,
            "agent.stop.capture",
            container_runtime_api::RuntimeErrorContext::ReadOnly,
        ),
        // 停止写失败：Conflict 保持冲突码；结果未知升级为操作结果未知
        Stop::StopUnconfirmed(cause) => container_runtime_api::runtime_app_error(
            &cause,
            "agent.stop",
            container_runtime_api::RuntimeErrorContext::Mutation,
        ),
        Stop::Target(rcoder_engine::app_state::AgentAdmissionTargetError::Runtime(cause)) => {
            container_runtime_api::runtime_app_error(
                &cause,
                "agent.stop.admission_target",
                container_runtime_api::RuntimeErrorContext::ReadOnly,
            )
        }
        Stop::Target(rcoder_engine::app_state::AgentAdmissionTargetError::Mismatch) => {
            AppError::with_message(
                ec::ERR_CONFLICT,
                "Workload admission does not cover the captured Agent target; retry the request",
            )
        }
        Stop::NotExclusive => AppError::with_message(
            ec::ERR_CONFLICT,
            "Stopping Agent compute requires exclusive workload admission",
        ),
        Stop::AdmissionBeforeCapture { source } => {
            crate::handler::utils::admission_unconfirmed_app_error("while stopping", source)
        }
        Stop::RegistrationRead(source) => AppError::with_message(
            ec::ERR_BACKEND_ERROR,
            format!(
                "Agent stop could not read the registration to retire: {}",
                shared_types::sanitize_error_text(&source.to_string())
            ),
        ),
        Stop::RetirementFailed { source, pending } => AppError::with_message(
            ec::ERR_BACKEND_ERROR,
            format!(
                "Agent compute exit confirmed but registration retirement failed{}: {}",
                pending_note(&pending),
                shared_types::sanitize_error_text(&source.to_string())
            ),
        ),
        Stop::RegistrationSuperseded { pending } => AppError::with_message(
            ec::ERR_CONFLICT,
            format!(
                "Agent registration changed after compute exit; current registration was retained{}",
                pending_note(&pending)
            ),
        ),
        // 退休登记 SQL 结果未知：保持未知结果保护，重试原操作；不重放 prompt
        Stop::RetirementDeferred { reason, pending } => AppError::with_message(
            ec::ERR_OPERATION_OUTCOME_UNKNOWN,
            format!(
                "Agent registration retirement remains unconfirmed; retry the original operation: {}{}",
                shared_types::sanitize_error_text(&reason),
                pending_note(&pending)
            ),
        ),
        Stop::ServicesPending { pending } => AppError::with_message(
            ec::ERR_BACKEND_ERROR,
            format!(
                "Agent compute stopped and its captured registration retired; Service cleanup remains pending and will be retried: {pending:?}"
            ),
        ),
    }
}

/// 验证 Pod 资源限制配置
///
/// # 参数
/// * `limits` - 资源限制配置
///
/// # 返回
/// Ok(()) 验证通过，Err(String) 返回错误信息
pub(super) fn validate_resource_limits(limits: &ServiceResourceLimits) -> Result<(), String> {
    // 验证 CPU 限制
    if let Some(cpu) = limits.cpu {
        if cpu <= 0.0 {
            return Err("cpu must be greater than 0".to_string());
        }
        if cpu > 128.0 {
            return Err("cpu cannot exceed 128 cores".to_string());
        }
    }

    // 验证内存限制
    if let Some(memory) = limits.memory {
        if memory < 512_000_000.0 {
            return Err("memory must be at least 512MB".to_string());
        }
        if memory > 128_000_000_000.0 {
            return Err("memory cannot exceed 128GB".to_string());
        }
    }

    // 验证 swap 下限。
    // 注:swap 与 memory 的关系不再校验——改为 resolve 阶段 normalize_swap 自动规整
    // (swap < memory 时上调到 memory × 2),避免上游误传 swap<memory 直接阻塞业务。
    if let Some(swap) = limits.swap
        && swap < 512_000_000.0
    {
        return Err("swap must be at least 512MB".to_string());
    }

    // 验证 storage_size 格式（K8s 资源格式）
    if let Some(ref storage_size) = limits.storage_size {
        container_runtime_api::validate_k8s_storage_size(storage_size)?;
    }

    Ok(())
}

/// 容器创建/复用成功后注册 VNC backend 到 pingora 的 `vnc_backends`(显式注册)。
///
/// 背景:pingora `handle_vnc_upstream` 优先走 ContainerLookupService 动态查项目存储
/// (容器存在即可达,与 ttyd 一致、runtime 无关),**回退**到本处填充的 `vnc_backends`
/// 显式注册。显式注册作为兜底数据源——即使项目存储尚未写入或临时查不到,只要注册过
/// 也能解析(双保险)。在 pod/ensure、pod/restart 创建/复用容器后调用本函数主动注册。
///
/// - K8s:用 headless Service FQDN(`{container_name}-svc.{ns}.svc.{cluster_domain}`),
///   走 Service 负载均衡,Pod 重建 IP 变也不影响路由。
/// - Docker:用容器 IP。
/// - 幂等:`add_vnc_backend` 内部 `DashMap::insert` 覆盖语义,restart 重建后自动替换旧地址。
///
/// # 关于 `service_type` 参数(扩展性预留)
/// 当前 VNC 路由按 `user_id` 索引,且**仅 ComputerAgentRunner 使用 VNC**,故本参数现仅用于
/// 日志区分业务场景,不改 key 策略。将来 WebAgentRunner 等其它 service 也支持 VNC 时,需同步:
/// 1. pingora `vnc_backends` 的 key 从纯 `user_id` 改为按 service_type 分桶或复合 key
///    (避免同一 user_id 下不同 service_type 容器互相覆盖);
/// 2. `handle_vnc_upstream`(`rcoder-proxy/src/service/handlers/vnc.rs`)按 service_type 路由;
/// 3. HTTP 路径(当前 `/computer/vnc/{user}/{proj}/websockify`)扩展 service_type 段。
///
/// 届时只需在本函数内决定 key 策略,调用方签名不变(开放-封闭)。
pub(super) fn register_vnc_backend(
    state: &AppState,
    user_id: &str,
    container_info: &ContainerBasicInfo,
    service_type: &ServiceType,
) {
    if let Some(ref pingora) = state.pingora_service {
        // K8s 用 Service FQDN，Docker 用容器 IP（统一走 shared_types 分发）
        let backend_addr = shared_types::build_backend_addr(
            &container_info.container_name,
            &container_info.container_ip,
            &state.config.app_manager.namespace,
            &state.cluster_domain,
        );
        pingora.add_vnc_backend(user_id, &backend_addr);
        debug!(
            "🔗 [POD] VNC backend registered: service_type={:?}, user_id={} -> {}",
            service_type, user_id, backend_addr
        );
    }
}

/// 解析最终生效的资源限制：API 入参优先，缺失字段回退到 configmap 中
/// 该 service_type 的默认配置。
///
/// 背景：Backend 调用容器创建相关接口（`/chat`、`/computer/chat`、`/pod/ensure`、
/// `/pod/restart`）时通常不传 `resource_limits`，直接用 `None` 创建 Pod 会得到
/// 无 requests/limits 的容器（K8s 下 resources 全空）。这里以
/// 默认资源限制的来源按运行时分家（docker/k8s 完全分家 + Fail Fast）:
/// - **K8s 模式**:`kubernetes_config.services[].resource_limits` 是 agent 容器**唯一真源**;
///   service 未配置 → 直接报错(拒绝降级 docker_config,避免"改了 k8s 配置却不生效"的双份真源困惑)。
/// - **Docker 模式**:读 `docker_config.multi_image_config`（K8s 段对 docker 无意义）。
///
/// 无论来源，最终都与 API 显式传入的 `api_limits` 经 `merge_with` 做字段级合并——
/// API 字段优先，未传字段回退默认值。
///
/// 公共核心：直接接受 `ServiceResourceLimits`，所有入口（`/chat`、`/computer/chat`、
/// `/pod/ensure`、`/pod/restart`）统一用 `ServiceResourceLimits`，直接复用本函数。
pub(crate) fn resolve_resource_limits_from_config(
    state: &AppState,
    service_type: &ServiceType,
    api_limits: Option<ServiceResourceLimits>,
) -> Result<Option<ServiceResourceLimits>, AppError> {
    // docker/k8s 完全分家 + Fail Fast:
    // - K8s 模式:kubernetes_config.resource_limits 是 agent 容器唯一真源。service 未配置 =
    //   配置错误,直接报错(拒绝降级 docker_config,避免双份真源困惑)。
    // - Docker 模式:读 docker_config(K8s 段对 docker 无意义)。
    let (default_limits, default_source) = if RuntimeType::from_env().is_kubernetes() {
        let k8s_limits = state
            .config
            .kubernetes_config
            .as_ref()
            .and_then(|kc| kc.get_service_config(service_type))
            .map(|sc| sc.resource_limits.clone());
        match k8s_limits {
            Some(l) => (Some(l), "k8s_config"),
            None => {
                error!(
                    "[RESOURCE_LIMITS] K8s 模式下 kubernetes_config 未配置 service {:?} 的 \
                     resource_limits,拒绝降级到 docker_config(完全分家)。请在 config.yml 的 \
                     kubernetes_config.services 段补全该 service。",
                    service_type
                );
                return Err(AppError::with_message(
                    shared_types::error_codes::ERR_VALIDATION,
                    format!(
                        "K8s mode requires resource_limits for service {service_type:?} in kubernetes_config.services"
                    ),
                ));
            }
        }
    } else {
        // 注意：get_multi_image_config 返回 owned MultiImageConfig，需先绑定再借用，
        // clone 出 owned ServiceResourceLimits，避免悬垂引用。
        let docker_limits = state.config.docker_config.as_ref().and_then(|dc| {
            let multi_config = dc.get_multi_image_config();
            multi_config
                .get_service_config(service_type)
                .map(|c| c.resource_limits.clone())
        });
        (docker_limits, "docker_config")
    };

    // 来源标记，便于排查“资源限制静默丢失”问题（none=Pod 将无 resources，需警惕）
    let source = match (&default_limits, &api_limits) {
        (Some(_), Some(_)) => format!("merged(api+{default_source})"),
        (Some(_), None) => default_source.to_string(),
        (None, Some(_)) => "api".to_string(),
        (None, None) => "none".to_string(),
    };

    // 字段级合并：API 字段优先，None 回退默认值
    let result = match (default_limits, api_limits) {
        (Some(default), Some(api)) => Some(default.merge_with(&api)),
        (Some(default), None) => Some(default),
        (None, api) => api,
    };

    // swap 规整:swap < memory 时自动上调到 memory × 2(上游误传兜底,见
    // ServiceResourceLimits::normalize_swap)。在 merge 之后做,基于最终生效值判断。
    let (result, swap_fixed) = match result {
        Some(rl) => {
            let (fixed, changed) = rl.normalize_swap();
            (Some(fixed), changed)
        }
        None => (None, false),
    };
    if swap_fixed && let Some(ref r) = result {
        warn!(
            "[RESOURCE_LIMITS] service_type={:?}: swap < memory,自动修正 swap = memory × 2 \
             (memory={:.1}Gi → swap={:.1}Gi)",
            service_type,
            r.memory.unwrap_or(0.0) / 1024.0 / 1024.0 / 1024.0,
            r.swap.unwrap_or(0.0) / 1024.0 / 1024.0 / 1024.0,
        );
    }

    // 记录最终生效的 memory/cpu（仅这两个字段进 K8s container resources；
    // swap_limit/storage_size 不进 container resources，故不在此记录）
    let mem = result
        .as_ref()
        .and_then(|l| l.memory)
        .map(|b| format!("{:.1}Gi", b / 1024.0 / 1024.0 / 1024.0));
    let cpu = result.as_ref().and_then(|l| l.cpu);
    info!(
        "[RESOURCE_LIMITS] service_type={:?}, source={}, memory={}, cpu={}",
        service_type,
        source,
        mem.as_deref().unwrap_or("none"),
        cpu.map(|c| c.to_string()).as_deref().unwrap_or("none"),
    );

    Ok(result)
}

/// 解析 service_type 字符串为 ServiceType 枚举
///
/// 默认返回 ComputerAgentRunner（保持向后兼容）
///
/// # 参数
/// * `raw` - 原始 service_type 字符串
///
/// # 返回
/// Ok(ServiceType) 解析成功，Err(String) 解析失败
pub(super) fn parse_service_type(raw: Option<&str>) -> Result<ServiceType, String> {
    match raw {
        None | Some("") => Ok(ServiceType::ComputerAgentRunner),
        Some(s) => s
            .parse::<ServiceType>()
            .map_err(|e| format!("invalid service_type: {}", e)),
    }
}

/// 根据 ServiceType 确定容器标识符
///
/// - WebAgentRunner: 使用 project_id
/// - ComputerAgentRunner: 使用 user_id (或 pod_id)
///
/// # 参数
/// * `service_type` - 服务类型
/// * `user_id` - 用户 ID
/// * `project_id` - 项目 ID
/// * `pod_id` - 容器 ID (可选，优先级最高)
///
/// # 返回
/// 容器标识符字符串
pub(super) fn container_identifier_for_service(
    service_type: &ServiceType,
    user_id: &str,
    project_id: &str,
    pod_id: Option<&str>,
) -> Result<String, AppError> {
    // 复用 ServiceType::container_identifier（单一事实源）。调用方（pod_ensure/keepalive/
    // restart）已校验 user_id/project_id 非空，正常不会 Err。若仍缺字段 → 上游校验逻辑有
    // bug，Fail Fast 返回 500 暴露（不再用 expect panic，符合禁生产 panic 约束）。
    service_type
        .container_identifier(pod_id, Some(user_id), Some(project_id))
        .map(|id| id.to_string())
        .map_err(|e| {
            AppError::internal_server_error(&format!(
                "container_identifier for {service_type:?} failed: {e} \
                 (user_id/project_id should have been validated upstream)"
            ))
        })
}

// validate_k8s_storage_size 已下沉到 container-runtime-api（共享，避免双份维护）

/// 将 Unix 毫秒时间戳转换为东八区（UTC+8）时间字符串
///
/// # 参数
/// * `timestamp_millis` - Unix 毫秒时间戳
///
/// # 返回
/// 格式为 "YYYY-MM-DD HH:MM:SS" 的时间字符串
pub(super) fn timestamp_to_utc8_string(timestamp_millis: u64) -> String {
    use chrono::{DateTime, FixedOffset};

    // 直接从毫秒时间戳创建 DateTime<Utc>
    let datetime =
        DateTime::from_timestamp_millis(timestamp_millis as i64).unwrap_or(DateTime::UNIX_EPOCH);

    // 创建东八区时区偏移 (UTC+8)。chrono 弃用了不返回 Option 的 east()、改推 east_opt()，
    // 但 8*3600=28800 在 ±86400 内恒有效，east_opt 必返回 Some；这里用 east() 避免
    // unwrap_or_else(unreachable!)/expect 的 panic 路径，对该 let 放行 deprecation。
    #[allow(deprecated)]
    let utc8_offset = FixedOffset::east(8 * 3600);

    // 转换为东八区时间并格式化
    datetime
        .with_timezone(&utc8_offset)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

// ============================================================================
// userApp 分派（app_id / app_stage 入参）
// ============================================================================

/// pod 接口族的 userApp 分派目标。
pub(crate) enum AppTarget {
    /// 无 app_id——走既有 agent/computer 路径
    NotApp,
    /// 开发容器（UserappBuilder：虚拟终端/文件服务/PG 全套开发栈）
    Dev(String),
    /// 生产 Deployment（AppService 托管）
    Prod(String),
}

/// 解析 userApp 分派目标。
///
/// 校验规则：
/// - `service_type` 为 Userapp 变体（大小写不敏感，复用 `ServiceType::FromStr`
///   词表：`userapp`/`user-app`/`application`/`app`）时与 `app_id` 搭配**放行**——
///   userApp 场景统一三字段形态（Java 侧 `service_type=userapp` + `app_id` +
///   `app_stage`）；其余 service_type 值与 `app_id` 仍互斥（userApp 容器类型由
///   `app_stage` 推导，防双头语义）
/// - `service_type` 为 Userapp 变体但缺 `app_id` → 报错（防误走 agent 路径空查）
/// - `app_stage` 依附于 `app_id`（单独出现视为无效）
/// - `app_id` 过 identifier 白名单（进入容器名/bind 路径拼接，防注入）
pub(crate) fn parse_app_target(
    app_id: Option<&str>,
    app_stage: Option<&str>,
    service_type: Option<&str>,
) -> Result<AppTarget, String> {
    let service_type = service_type.map(str::trim).filter(|s| !s.is_empty());
    let service_type_is_userapp = service_type
        .map(|s| s.to_ascii_lowercase())
        .is_some_and(|s| matches!(s.parse::<ServiceType>(), Ok(ServiceType::Userapp)));
    let Some(app_id) = app_id.map(str::trim).filter(|s| !s.is_empty()) else {
        if service_type_is_userapp {
            return Err("service_type 'userapp' requires app_id".to_string());
        }
        if app_stage.is_some_and(|s| !s.trim().is_empty()) {
            return Err("app_stage requires app_id".to_string());
        }
        return Ok(AppTarget::NotApp);
    };
    if service_type.is_some() && !service_type_is_userapp {
        return Err(
            "app_id and non-userapp service_type are mutually exclusive \
             (userApp 场景请传 service_type=userapp 与 app_id 搭配；容器类型由 app_stage 推导)"
                .to_string(),
        );
    }
    shared_types::validate_identifier(app_id, "app_id").map_err(|e| e.to_string())?;
    let stage_raw = app_stage
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("dev");
    match shared_types::UserappStage::parse(stage_raw) {
        Some(shared_types::UserappStage::Dev) => Ok(AppTarget::Dev(app_id.to_owned())),
        Some(shared_types::UserappStage::Prod) => Ok(AppTarget::Prod(app_id.to_owned())),
        None => Err(format!(
            "invalid app_stage {stage_raw:?}: expected \"dev\" or \"prod\""
        )),
    }
}

/// userApp 分派参数校验失败的统一响应（pod 五 handler 与 computer/agent 族共用）。
pub(crate) fn invalid_app_target_response<T>(locale: &str, e: &str) -> HttpResult<T> {
    HttpResult::error_with_message(shared_types::error_codes::ERR_VALIDATION, locale, e)
}

/// agent 族五接口与 `/computer/chat` 共用的 dev-only stage 校验：缺省 dev；
/// prod / 非法值报错——agent 会话仅存在于 UserappBuilder 开发容器（prod
/// 运行容器无 agent 会话）。
pub(crate) fn validate_agent_dev_stage(app_stage: Option<&str>) -> Result<(), String> {
    let stage_raw = app_stage
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("dev");
    match shared_types::UserappStage::parse(stage_raw) {
        Some(shared_types::UserappStage::Dev) => Ok(()),
        Some(shared_types::UserappStage::Prod) => Err(
            "app_stage 'prod' is not supported: agent 会话仅存在于 dev 阶段 \
             (UserappBuilder 开发容器)"
                .to_string(),
        ),
        None => Err(format!(
            "invalid app_stage {stage_raw:?}: expected \"dev\" or \"prod\""
        )),
    }
}

/// 注册 VNC backend + 更新存储记录 + 构建成功响应。
///
/// pod_ensure 的并发等待命中分支与主流程尾部共用（两处逐字同构提取）：
/// 容器就绪后无论新建、复用还是由并发请求代建，注册/记录/响应三步一致。
pub(super) async fn persist_and_respond(
    state: &AppState,
    request: &EnsurePodRequest,
    service_type: &ServiceType,
    info: &ContainerBasicInfo,
    created: bool,
    message: String,
) -> Result<HttpResult<EnsurePodResponse>, AppError> {
    // 容器已就绪(无论新建还是复用)，注册 VNC backend 到 pingora
    register_vnc_backend(state, &request.user_id, info, service_type);

    // 更新存储中的容器信息（用于后续保活）；无论容器是新建还是已存在，
    // 都要确保记录是最新的
    let project_info = if let Some(existing) = state.get_project(&request.project_id) {
        // 如果已存在记录，更新容器信息
        let mut pinfo = (*existing).clone();
        pinfo.set_container(Some(info.clone()));
        pinfo
    } else {
        // 如果不存在记录，创建新记录
        let mut pinfo = ProjectAndContainerInfo::new(request.project_id.clone());
        // 入口尽可能记录完整信息（user_id 对两类业务都记录）；
        // 是否参与 user_id 查找由 service_type 在使用方区分（见 adapter 索引门控与 find_projects_by_user_id）。
        pinfo.set_user_id(Some(request.user_id.clone()));
        pinfo.set_pod_id(request.pod_id.clone());
        pinfo.set_service_type(Some(*service_type));
        pinfo.set_scope(
            request.tenant_id.clone(),
            request.space_id.clone(),
            request.isolation_type.clone(),
        );
        pinfo.set_container(Some(info.clone()));
        pinfo
    };

    let registered = if matches!(
        service_type,
        ServiceType::ComputerAgentRunner | ServiceType::ComputerNormalProject
    ) {
        // Compare the actual request identity at the central boundary. Copying
        // historical owner/pod/type from an existing record would authorize a
        // different request merely because its old record matched itself.
        let mut project_info = project_info;
        project_info.set_user_id(Some(request.user_id.clone()));
        project_info.set_pod_id(request.pod_id.clone());
        project_info.set_service_type(Some(*service_type));
        let options = ContainerCreateOptions {
            user_id: request.user_id.clone(),
            project_id: request.project_id.clone(),
            resource_limits: resolve_resource_limits_from_config(
                state,
                service_type,
                request.resource_limits.clone(),
            )?,
            pod_id: request.pod_id.clone(),
            isolation_type: request.isolation_type.clone(),
            tenant_id: request.tenant_id.clone(),
            space_id: request.space_id.clone(),
            service_type: *service_type,
        };
        let params = ComputerContainerManager::creation_params(&options)?;
        state
            .ensure_computer_project_mapping(
                &params, Arc::new(project_info),
                crate::app_state::RegistrationMetadata::PreserveChatMetadata,
            )
            .await
            .map_err(|error| {
                tracing::error!(project_id = %request.project_id, %error, "Computer project registration failed");
                shared_types::computer_registration_app_error(error)
            })?
    } else {
        let project_info = Arc::new(project_info);
        state.insert_project(request.project_id.clone(), project_info.clone())?;
        project_info
    };
    let info = registered.container_info().ok_or_else(|| {
        AppError::internal_server_error("Registered project has no current container")
    })?;
    debug!(
        "[POD_ENSURE] project record updated: project_id={}, user_id={}, container_id={}",
        request.project_id, request.user_id, info.container_id
    );

    Ok(HttpResult::success(EnsurePodResponse {
        created,
        container_info: PodContainerInfo {
            container_id: info.container_id.clone(),
            status: info.status.clone(),
        },
        message,
    }))
}

/// 容器运行判定单一事实源（agent 族与 pod 族共享）。
///
/// `ContainerBasicInfo.status` 是运行时自由字符串：docker 侧小写 "running"、
/// K8s Pod phase 大写 "Running"，必须大小写容忍比较。历史上四处判定口径
/// 分裂（两处 eq_ignore_ascii_case / 两处小写精确匹配），K8s 大写 phase 会被
/// 小写匹配误判 not running → 误报 not_alive。
pub(crate) fn is_container_running(status: &str) -> bool {
    status.eq_ignore_ascii_case("Running")
}

/// userApp dev 开发容器定位（agent 族 status/stop 共享前言）：
/// project 映射优先（带归属交叉校验），miss 走 UserappBuilder 实时查（只读，
/// 不触发探活/ensure 自愈）。
///
/// 定位键 = 复合 identifier `{user_id}-{app_id}`（协作模型多实例）：显式
/// user_id 是实例定位者，缺失回落 metadata owner（与 ensure 链同源语义）；
/// 双缺（无显式且 app 无 identity）= 无容器可定位，归 `Ok(None)`。
///
/// - `Ok(Some)`：定位成功
/// - `Ok(None)`：容器不存在（调用方决定 not_alive / ERR_CONTAINER_NOT_FOUND）
/// - `Err`：runtime 故障（500 透传——不吞错误伪装"不存在"，防客户端误判
///   容器已销毁触发 ensure 重建风暴）
pub(crate) async fn resolve_userapp_dev_container(
    state: &AppState,
    app_id: &str,
    log_tag: &str,
) -> Result<Option<ContainerBasicInfo>, AppError> {
    // 应用共享：builder identifier == 纯 app_id
    let instance = app_id;
    if let Some(info) = state.get_project(instance).and_then(|p| p.container_info()) {
        return crate::userapp_builder::cross_verify_registration(state, app_id, instance, &info)
            .await
            .map_err(|error| {
                AppError::internal_server_error(&format!("Verify builder identity: {error:#}"))
            });
    }
    match state
        .runtime()
        .get_container_info_by_identifier(instance, &ServiceType::UserappBuilder)
        .await
    {
        Ok(info) => {
            if info.is_none() {
                info!(
                    "📭 [{log_tag}] dev builder container not found: app_id={app_id}, instance={instance}"
                );
            }
            Ok(info)
        }
        Err(e) => {
            error!("❌ [{log_tag}] failed to query container info: app_id={app_id}, error={e}");
            Err(AppError::internal_server_error(&format!(
                "Failed to query container info: {e}"
            )))
        }
    }
}

/// agent 族 "app_stage prod 不支持" 的统一响应（文案与
/// [`validate_agent_dev_stage`] 的 Prod 分支逐字同源——此前 5 处逐字拷贝，
/// 改文案时极易漂移）。泛型 T 由调用方响应类型推断。
pub(crate) fn agent_prod_unsupported<T>(locale: &'static str) -> HttpResult<T> {
    invalid_app_target_response(
        locale,
        "app_stage 'prod' is not supported: agent 会话仅存在于 dev 阶段 (UserappBuilder 开发容器)",
    )
}

/// pod 族 POST 请求的 user_id/project_id 必填校验（ensure/stop/keepalive/
/// restart 四处原为 15 行×4 逐字重复，仅日志 tag 不同）。
/// 返回 Some(错误信封) 时调用方直接 `return Ok(resp)`；T 由响应类型推断。
pub(crate) fn validate_pod_ids<T>(
    user_id: &str,
    project_id: &str,
    locale: &'static str,
    log_tag: &str,
) -> Option<HttpResult<T>> {
    if user_id.trim().is_empty() {
        error!("[{log_tag}] user_id is required");
        return Some(HttpResult::error_with_message(
            shared_types::error_codes::ERR_VALIDATION,
            locale,
            "user_id is required and cannot be empty",
        ));
    }
    if project_id.trim().is_empty() {
        error!("[{log_tag}] project_id is required");
        return Some(HttpResult::error_with_message(
            shared_types::error_codes::ERR_VALIDATION,
            locale,
            "project_id is required and cannot be empty",
        ));
    }
    // 内部文件唤醒登记的保留键不是公共项目：pod 族入口不经 chat 的标识符白名单，
    // 保活/自愈登记若占住该键，该用户的文件唤醒登记会一直冲突（可重试 503 不收敛）。
    if shared_types::is_internal_wake_key(project_id) {
        error!(
            "[{log_tag}] rejected: project_id uses the reserved internal registration namespace"
        );
        return Some(HttpResult::error_with_message(
            shared_types::error_codes::ERR_VALIDATION,
            locale,
            "project_id is reserved for internal registrations",
        ));
    }
    None
}

#[cfg(all(test, feature = "userapp-turso"))]
mod identity_tests;

#[cfg(test)]
mod stop_error_mapping_tests {
    use super::*;
    use rcoder_engine::app_state::{AgentAdmissionTargetError, AgentWorkloadStopError};
    use rcoder_storage::AdmissionVerifyError;
    use shared_types::error_codes as ec;

    fn code_of(error: AgentWorkloadStopError) -> (String, String) {
        let result = stop_error_to_app_error(error).into_http_result::<()>("en-US");
        (result.code, result.message)
    }

    /// R02: 各阶段变体的穷尽映射契约（与 retirement_tests 的真实 HTTP 路径互补）。
    #[test]
    fn stop_stage_variants_map_to_distinct_codes() {
        // 非独占准入 → 冲突
        let (code, message) = code_of(AgentWorkloadStopError::NotExclusive);
        assert_eq!(code, ec::ERR_CONFLICT);
        assert!(message.contains("exclusive workload admission"));

        // 目标不符 → 冲突；目标核验中的 runtime 错误走只读 runtime 映射
        let (code, _) = code_of(AgentWorkloadStopError::Target(
            AgentAdmissionTargetError::Mismatch,
        ));
        assert_eq!(code, ec::ERR_CONFLICT);
        let (code, _) = code_of(AgentWorkloadStopError::Target(
            AgentAdmissionTargetError::Runtime(
                container_runtime_api::ContainerRuntimeError::Timeout("read timed out".into()),
            ),
        ));
        assert_eq!(code, ec::ERR_RUNTIME_TIMEOUT);

        // 准入会话丢失 → 冲突（与 fence 刷新共享语义）
        let (code, message) = code_of(AgentWorkloadStopError::AdmissionBeforeCapture {
            source: AdmissionVerifyError::SessionLost,
        });
        assert_eq!(code, ec::ERR_CONFLICT);
        assert!(message.contains("while stopping"), "{message}");

        // 登记读取失败 → 后端错误（净化）
        let (code, message) = code_of(AgentWorkloadStopError::RegistrationRead(anyhow::anyhow!(
            "read failed with postgres://u:secret@h/d"
        )));
        assert_eq!(code, ec::ERR_BACKEND_ERROR);
        // 脱敏已移除：错误来源原样保留。
        assert!(message.contains("secret"), "{message}");

        // 退休执行失败 → 后端错误, 保留 pending 诊断
        let (code, message) = code_of(AgentWorkloadStopError::RetirementFailed {
            source: anyhow::anyhow!("sql failure"),
            pending: Some(vec![container_runtime_api::AgentServiceCleanupFailure {
                name: "svc-a".into(),
                uid: "uid-a".into(),
                error: "denied".into(),
            }]),
        });
        assert_eq!(code, ec::ERR_BACKEND_ERROR);
        assert!(message.contains("svc-a"), "{message}");

        // 登记已被替换 → 冲突
        let (code, _) = code_of(AgentWorkloadStopError::RegistrationSuperseded { pending: None });
        assert_eq!(code, ec::ERR_CONFLICT);

        // 退休 SQL 结果未知 → 操作结果未知（保持未知保护, 不重放 prompt）
        let (code, message) = code_of(AgentWorkloadStopError::RetirementDeferred {
            reason: "write outcome unconfirmed".into(),
            pending: None,
        });
        assert_eq!(code, ec::ERR_OPERATION_OUTCOME_UNKNOWN);
        assert!(
            message.contains("retry the original operation"),
            "{message}"
        );
    }
}
