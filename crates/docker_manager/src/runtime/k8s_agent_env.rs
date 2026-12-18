//! agent 容器 env 组装（从 k8s_agent_create.rs 的 build_agent_pod_spec 拆出）。
//!
//! 纯函数无 K8s API 副作用: 基础标识（PROJECT_ID/USER_ID/SERVICE_TYPE/DEPLOY_MODE）、
//! 多租户、service environment 合并（RESERVED 去重, docker 兜底→k8s 覆盖）、
//! UserappBuilder 挂载压平契约 env 注入（摘除 config 同名防覆盖）、release lock
//! 三元组透传、build timeout。

#[cfg(feature = "kubernetes")]
use container_runtime_api::ContainerCreateParams;
use k8s_openapi::api::core::v1::EnvVar;
use shared_types::{K8sServiceConfig, ServiceImageConfig, ServiceType};

/// [`build_agent_env_vars`] 的入参上下文（纯函数无副作用；字段语义见各 env 注入块）。
#[cfg(feature = "kubernetes")]
pub(crate) struct AgentEnvInputs<'a> {
    /// 工作区 project_id（存量复合键原样传入，函数内按需右切还原）。
    pub project_id_val: &'a str,
    pub user_id_val: &'a str,
    /// SERVICE_TYPE env 的字符串形态（与 `service_type` 枚举一一对应）。
    pub service_type_str: &'a str,
    pub service_type: &'a ServiceType,
    /// service environment 合并源：docker 配置兜底、k8s 配置覆盖（K8s 主）。
    pub docker_service: Option<&'a ServiceImageConfig>,
    pub k8s_service: Option<&'a K8sServiceConfig>,
    pub params: &'a ContainerCreateParams,
    pub builder_deploy_credential: Option<&'a EnvVar>,
    /// per-agent 卷形态标识（注入 RCODER_AGENT_BOUND_USER_ID）。
    pub per_agent_volume: bool,
}

#[cfg(feature = "kubernetes")]
pub(crate) fn build_agent_env_vars(inputs: AgentEnvInputs<'_>) -> Vec<EnvVar> {
    let AgentEnvInputs {
        project_id_val,
        user_id_val,
        service_type_str,
        service_type,
        docker_service,
        k8s_service,
        params,
        builder_deploy_credential,
        per_agent_volume,
    } = inputs;
    // 容器内契约（agent_runner profiler 标签、PROJECT_ID env）要纯 app_id：
    // 优先取显式 builder_app_id（创建路径直传，语义不重载）；存量复合键
    // 残留时右切还原纯 app 段，其余原样透传。
    let project_id_for_env = match params.builder_app_id.as_deref() {
        Some(app_id) => app_id.to_string(),
        None if matches!(service_type, ServiceType::UserappBuilder) => {
            shared_types::legacy_composite_app_segment(project_id_val).to_string()
        }
        None => project_id_val.to_string(),
    };
    let mut env_vars = vec![
        EnvVar {
            name: "PROJECT_ID".to_string(),
            value: Some(project_id_for_env.clone()),
            ..Default::default()
        },
        EnvVar {
            name: "USER_ID".to_string(),
            value: Some(user_id_val.to_string()),
            ..Default::default()
        },
        EnvVar {
            name: "SERVICE_TYPE".to_string(),
            value: Some(service_type_str.to_string()),
            ..Default::default()
        },
        // 部署模式标识: start-up.sh 据此 source extra (K8s 下 workspace 是 PVC, 跳过 bind mount 权限修复)
        EnvVar {
            name: "DEPLOY_MODE".to_string(),
            value: Some("k8s".to_string()),
            ..Default::default()
        },
    ];
    // 单用户卷视角（终审 F2）: per-agent 卷形态时声明卷归属——容器内嵌
    // file-server 据此把 computer 解析切到 {root}/{cid}（卷根即用户家目录）
    // 并拒绝 user_id 不匹配的请求（防转发层定位错乱跨用户读写）。
    // 共享形态不注入（保持 {root}/{uid}/{cid} 双层布局）。
    if per_agent_volume
        && matches!(
            service_type,
            ServiceType::ComputerAgentRunner | ServiceType::ComputerNormalProject
        )
    {
        env_vars.push(EnvVar {
            name: shared_types::AGENT_BOUND_USER_ID_ENV.to_string(),
            value: Some(user_id_val.to_string()),
            ..Default::default()
        });
    }
    // R07：UserappBuilder 容器注入稳定状态根（app-cli 运行内核的操作记录/
    // desired 持久化锚点，env 权威——dev 容器内 source/.run 轮换不漂移锁域；
    // 路径=workspace 卷内专属 state 子目录，跨容器重建稳定）
    if matches!(service_type, ServiceType::UserappBuilder) {
        env_vars.push(EnvVar {
            name: "APP_CLI_STATE_ROOT".to_string(),
            value: Some(format!(
                "{}/{}/state/{}",
                shared_types::paths::USERAPP_DEV_HOME,
                project_id_for_env,
                project_id_for_env,
            )),
            ..Default::default()
        });
    }
    // 多租户环境变量（agent_runner 用于构建工作目录路径）
    if let Some(tid) = &params.tenant_id {
        env_vars.push(EnvVar {
            name: "TENANT_ID".to_string(),
            value: Some(tid.clone()),
            ..Default::default()
        });
    }
    if let Some(sid) = &params.space_id {
        env_vars.push(EnvVar {
            name: "SPACE_ID".to_string(),
            value: Some(sid.clone()),
            ..Default::default()
        });
    }
    if let Some(it) = &params.isolation_type {
        env_vars.push(EnvVar {
            name: "ISOLATION_TYPE".to_string(),
            value: Some(it.clone()),
            ..Default::default()
        });
    }
    // 透传 service environment
    // (PROJECT_WORKSPACE_BASE/RUST_LOG/SERVICE_MODE/AGENT_PORT 等,
    //  让 sub-container 行为与 Docker 模式一致)。跳过已硬编码的同名 env。
    // 合并顺序:docker_config 兜底 → kubernetes_config 覆盖(K8s 主)。
    const RESERVED: [&str; 6] = [
        "PROJECT_ID",
        "USER_ID",
        "SERVICE_TYPE",
        "TENANT_ID",
        "SPACE_ID",
        "ISOLATION_TYPE",
    ];
    let mut merged_env: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    if let Some(sc) = docker_service {
        for (k, v) in &sc.environment {
            merged_env.insert(k.clone(), v.clone());
        }
    }
    if let Some(sc) = k8s_service {
        for (k, v) in &sc.environment {
            merged_env.insert(k.clone(), v.clone());
        }
    }
    // UserappBuilder 挂载压平契约 env 是平台注入的固定值（与四
    // subPath 挂载点绑定）——先从 merged_env 摘除, 防 config
    // environment 覆盖造成数据面分裂（PGDATA 落 overlay = builder
    // 重建丢库）。
    if matches!(service_type, ServiceType::UserappBuilder) {
        merged_env
            .entry("APP_CLI_REQUIRE_PG".into())
            .or_insert_with(|| "1".into());
        for var in [
            "USERAPP_WORKSPACE_DIR",
            "USERAPP_LOG_DIR",
            "PGDATA",
            "DBX_DATA_DIR",
        ] {
            merged_env.remove(var);
        }
    }
    // B03 + recovery v2 T4（plan §10.1）：UserApp builder 固定启用 managed
    // owner——灰度开关升格为平台决策（service env 的 APP_CLI_MANAGED 不再
    // 是门禁；显式置 0 的存量配置被平台覆盖为 1，避免灰度残留复活旧故障
    // 模式）。注入链：
    // - APP_CLI_MANAGED=1：supervisord [program:app-cli] 进入常驻 serve；
    // - APP_CLI_RUNTIME_WORKSPACE：与 chat/build 相同的开发源码根；
    //   prod 解包目录 code/ 不作为开发 owner 的工作区；
    // - APP_CLI_DEPLOY_TOKEN：按创建生成的部署凭据——owner 落盘状态根
    //   （共享卷），file-server 经 R09 同一解析契约读取提交运行操作；
    //   token 不入日志/事件/描述。
    // 普通 agent（Web/Computer）不注入：包装脚本 no-op，范围不扩大。
    if matches!(service_type, ServiceType::UserappBuilder) {
        // 同步从 merged_env 摘除（同上方挂载契约键的处理）：否则下方
        // merged_env 循环会追加第二个同名键——kubelet 取后值，存量
        // APP_CLI_MANAGED=0 会复活灰度残留并覆盖平台的 1。
        merged_env.remove("APP_CLI_MANAGED");
        merged_env.remove(shared_types::APP_CLI_CONTROL_ONLY_ENV);
        merged_env.remove(shared_types::APP_CLI_MANAGEMENT_BOOT_ID_ENV);
        merged_env.remove("APP_CLI_RUNTIME_WORKSPACE");
        merged_env.remove("APP_CLI_DEPLOY_TOKEN");
        env_vars.retain(|entry| entry.name != "APP_CLI_MANAGED");
        env_vars.push(EnvVar {
            name: "APP_CLI_MANAGED".to_string(),
            value: Some("1".to_string()),
            ..Default::default()
        });
        env_vars.retain(|entry| entry.name != "APP_CLI_RUNTIME_WORKSPACE");
        env_vars.push(EnvVar {
            name: "APP_CLI_RUNTIME_WORKSPACE".to_string(),
            value: Some(shared_types::paths::userapp_dev_workspace(
                &project_id_for_env,
            )),
            ..Default::default()
        });
        if let Some(credential) = builder_deploy_credential {
            env_vars.push(credential.clone());
        }
        if params.builder_startup_mode == shared_types::BuilderStartupMode::ManagementOnly
            && let Some(context) = &params.execution_context
        {
            env_vars.push(EnvVar {
                name: shared_types::APP_CLI_CONTROL_ONLY_ENV.into(),
                value: Some("true".into()),
                ..Default::default()
            });
            env_vars.push(EnvVar {
                name: shared_types::APP_CLI_MANAGEMENT_BOOT_ID_ENV.into(),
                value: Some(context.operation_id.clone()),
                ..Default::default()
            });
        }
    }
    for (k, v) in &merged_env {
        if RESERVED.contains(&k.as_str()) {
            continue;
        }
        env_vars.push(EnvVar {
            name: k.clone(),
            value: Some(v.clone()),
            ..Default::default()
        });
    }
    // UserappBuilder 挂载压平契约 env（与上方四 subPath 挂载点绑定,
    // 值为 shared_types::paths 单一事实源）。PGDATA/DBX_DATA_DIR
    // 使 dev PG/dbx 数据落卷持久（镜像脚本均为 ${VAR:-...} 覆盖模式,
    // 无 env 时落 overlay, builder 重建即丢）。
    if matches!(service_type, ServiceType::UserappBuilder) {
        for (name, value) in [
            (
                "USERAPP_WORKSPACE_DIR",
                shared_types::paths::USERAPP_DEV_HOME,
            ),
            ("USERAPP_LOG_DIR", shared_types::paths::USERAPP_DEV_LOGS),
            ("PGDATA", shared_types::paths::USERAPP_DEV_PGDATA),
            ("DBX_DATA_DIR", shared_types::paths::USERAPP_DEV_DBX_DATA),
        ] {
            env_vars.push(EnvVar {
                name: name.to_string(),
                value: Some(value.to_string()),
                ..Default::default()
            });
        }
    }
    // 透传 Userapp build 必需 env 给 agent-runner（build 在 agent-runner 执行）:
    // release lock 三元组（rcoder 自身 env 已有，来自 helm runtime identity 注入）。
    // 缺这些 agent-runner 无法生成 release.lock.toml。
    for var in [
        "RCODER_PINGAP_VERSION",
        "RCODER_PINGAP_COMMIT",
        "RCODER_RUNTIME_IMAGE_DIGEST",
    ] {
        if merged_env.contains_key(var) {
            continue;
        }
        if let Ok(val) = std::env::var(var)
            && !val.is_empty()
        {
            env_vars.push(EnvVar {
                name: var.to_string(),
                value: Some(val),
                ..Default::default()
            });
        }
    }
    // build timeout: rcoder env 透传，缺省 1800s（全量多语言 workspace build）
    if !merged_env.contains_key("DEV_COMMAND_TIMEOUT_SECS") {
        let timeout = std::env::var("DEV_COMMAND_TIMEOUT_SECS")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "1800".to_string());
        env_vars.push(EnvVar {
            name: "DEV_COMMAND_TIMEOUT_SECS".to_string(),
            value: Some(timeout),
            ..Default::default()
        });
    }
    if matches!(service_type, ServiceType::UserappBuilder) {
        env_vars.retain(|entry| entry.name != "RCODER_PHYSICAL_POD_UID");
        env_vars.push(EnvVar {
            name: "RCODER_PHYSICAL_POD_UID".into(),
            value_from: Some(k8s_openapi::api::core::v1::EnvVarSource {
                field_ref: Some(k8s_openapi::api::core::v1::ObjectFieldSelector {
                    api_version: Some("v1".into()),
                    field_path: "metadata.uid".into(),
                }),
                ..Default::default()
            }),
            ..Default::default()
        });
    }
    env_vars
}

#[cfg(all(test, feature = "kubernetes"))]
mod b03_tests {
    use super::*;
    use container_runtime_api::ContainerCreateParams;

    fn params() -> ContainerCreateParams {
        ContainerCreateParams::builder()
            .builder_app_id("app-b03".to_string())
            .build()
    }

    fn k8s_service(managed: bool) -> K8sServiceConfig {
        let mut config = K8sServiceConfig {
            service_type: ServiceType::UserappBuilder,
            image: None,
            arm64_image: None,
            amd64_image: None,
            default_image: None,
            image_tag_prefix: None,
            enabled: true,
            environment: std::collections::HashMap::new(),
            command: vec![],
            workspace_resolution_path: None,
            resource_limits: shared_types::ServiceResourceLimits::default(),
            volumes: vec![],
            volume_mounts: vec![],
            sidecars: vec![],
        };
        if managed {
            config
                .environment
                .insert("APP_CLI_MANAGED".to_string(), "1".to_string());
        }
        config
    }

    fn value_of(vars: &[EnvVar], name: &str) -> Option<String> {
        vars.iter()
            .find(|var| var.name == name)
            .and_then(|var| var.value.clone())
    }

    /// B03 + recovery v2 T4：builder 固定启用 managed owner（注入链恒补全）；
    /// 普通 agent 不注入（范围不扩大）。存量 service env 的 managed 置 0
    /// 不再能关闭（灰度升格为平台决策）。
    #[test]
    fn managed_switch_completes_owner_injection_chain() {
        let base = params();
        let credential = EnvVar {
            name: "APP_CLI_DEPLOY_TOKEN".into(),
            value: Some("test-credential-retained-verbatim-32".into()),
            ..Default::default()
        };
        // builder：无论 service env 是否带开关，链恒补全
        for service in [k8s_service(false), k8s_service(true)] {
            let on = build_agent_env_vars(AgentEnvInputs {
                project_id_val: "app-b03",
                user_id_val: "u1",
                service_type_str: "userapp-builder",
                service_type: &ServiceType::UserappBuilder,
                docker_service: None,
                k8s_service: Some(&service),
                params: &base,
                builder_deploy_credential: Some(&credential),
                per_agent_volume: false,
            });
            assert_eq!(
                value_of(&on, "APP_CLI_MANAGED").as_deref(),
                Some("1"),
                "builder 必须固定启用 managed owner（recovery v2 T4）"
            );
            assert_eq!(
                value_of(&on, "APP_CLI_RUNTIME_WORKSPACE").as_deref(),
                Some("/home/user/app-b03"),
                "managed owner 必须与 chat/build 共用开发源码根"
            );
            let token = value_of(&on, "APP_CLI_DEPLOY_TOKEN").expect("token injected");
            assert!(
                !token.trim().is_empty() && token.len() >= 32,
                "token={token}"
            );
        }
        // 显式置 0 的存量配置也被平台覆盖为 1（灰度残留不得复活旧故障）。
        let mut disabled = k8s_service(false);
        disabled
            .environment
            .insert("APP_CLI_MANAGED".to_string(), "0".to_string());
        let forced = build_agent_env_vars(AgentEnvInputs {
            project_id_val: "app-b03",
            user_id_val: "u1",
            service_type_str: "userapp-builder",
            service_type: &ServiceType::UserappBuilder,
            docker_service: None,
            k8s_service: Some(&disabled),
            params: &base,
            builder_deploy_credential: Some(&credential),
            per_agent_volume: false,
        });
        assert_eq!(value_of(&forced, "APP_CLI_MANAGED").as_deref(), Some("1"));
        // 键唯一性：kubelet 取后值，重复键会让 config 的 0 实际生效。
        for name in [
            "APP_CLI_MANAGED",
            "APP_CLI_RUNTIME_WORKSPACE",
            "APP_CLI_DEPLOY_TOKEN",
        ] {
            let hits = forced.iter().filter(|v| v.name == name).count();
            assert_eq!(hits, 1, "{name} must appear exactly once");
        }

        // 普通 agent：不注入（包装脚本 no-op，范围不扩大）
        let mut web = k8s_service(false);
        web.service_type = ServiceType::WebAgentRunner;
        let off = build_agent_env_vars(AgentEnvInputs {
            project_id_val: "web-b03",
            user_id_val: "u1",
            service_type_str: "web-agent-runner",
            service_type: &ServiceType::WebAgentRunner,
            docker_service: None,
            k8s_service: Some(&web),
            params: &base,
            builder_deploy_credential: None,
            per_agent_volume: false,
        });
        assert!(value_of(&off, "APP_CLI_MANAGED").is_none());
        assert!(value_of(&off, "APP_CLI_RUNTIME_WORKSPACE").is_none());
        assert!(value_of(&off, "APP_CLI_DEPLOY_TOKEN").is_none());
    }
}
