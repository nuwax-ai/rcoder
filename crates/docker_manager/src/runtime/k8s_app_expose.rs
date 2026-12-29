//! K8s app 网络暴露（从 k8s_app_create.rs 拆出）——app Service（容器形态
//! ClusterIP、deploy-host 宿主机形态 NodePort 并登记 published 注册表）/
//! HTTPRoute（Gateway 模式）/ NodePort 三条暴露路径，与 Deployment 组装
//! （k8s_app_create.rs）职责分离。

use container_runtime_api::{
    AppPortSpec, AppPortStatus, ContainerCreateParams, ContainerRuntimeError,
    ContainerRuntimeResult, ExposeType,
};
use k8s_openapi::api::core::v1::{Service, ServicePort, ServiceSpec};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::api::{DynamicObject, Patch, PatchParams, PostParams};
use tracing::warn;

use super::kubernetes_runtime::KubernetesRuntime;

#[cfg(feature = "kubernetes")]
impl KubernetesRuntime {
    /// apply app Service（暴露 app 端口）—— 条件化 upsert：新建应用与更新运行中的应用
    /// 走同一处，存量 Service 被更新成期望形态；deploy-host 宿主机形态再把读回的
    /// nodePort 登记到 published 注册表（键 = 运行容器名）。
    ///
    /// deploy-host 下更新期间原登记不动：已分配的 nodePort 随 patch 带回，留下来的端口
    /// 原映射在整个更新期间有效；登记以更新后读回的为准（整条替换，这次更新去掉的端口
    /// 随之消失）。更新中途失败时原登记保留——Deployment 可能已经改了、还在跑，撤掉
    /// 登记会让这个应用的全部入口不可达，直到下次成功的部署或进程重启。
    ///
    /// 已知边界：更新已生效、读回却超时（nodePort 没在预算内到齐）时，被这次更新去掉的
    /// 端口会留在原登记里直到下次成功的登记，它的 nodePort 可能已被 apiserver 分给别的
    /// Service。
    pub(super) async fn apply_app_service(
        &self,
        app_id: &str,
        params: &ContainerCreateParams,
    ) -> ContainerRuntimeResult<()> {
        let tenant_id = params.tenant_id.as_deref();
        let space_id = params.space_id.as_deref();
        let AppServicePorts {
            ports,
            skipped_builtins,
        } = app_service_ports(params)?;
        for (builtin, user_port) in skipped_builtins {
            warn!(
                "[K8S] app {} Service port name '{}' occupied by user port {}, skipping builtin exposure",
                app_id, builtin, user_port
            );
        }
        let svc = Service {
            metadata: ObjectMeta {
                name: Some(self.app_service_name(app_id)),
                namespace: Some(self.namespace.clone()),
                labels: Some(self.build_app_labels(app_id, tenant_id, space_id)),
                ..Default::default()
            },
            spec: Some(ServiceSpec {
                // selector 用稳定 core（创建后不可变）
                selector: Some(self.build_app_labels(app_id, None, None)),
                ..app_service_spec_from_ports(ports)
            }),
            ..Default::default()
        };
        let body = serde_json::to_value(&svc)
            .map_err(|e| ContainerRuntimeError::K8sError(format!("serialize service: {e}")))?;
        let name = self.app_service_name(app_id);
        let api = self.services_api();
        let live = api
            .get_opt(&name)
            .await
            .map_err(|e| ContainerRuntimeError::K8sError(format!("get service {name}: {e}")))?;
        // 条件化 upsert（uid+RV 前置）：接管后的迟到写 409 而非静默收敛。
        let service = conditioned_upsert_service(&api, &name, body, live).await?;
        // deploy-host：nodePort 可能在写响应后才分配，等全量端口到齐并登记，才能把
        // Service 视作可达（与 agent Service 同一契约）。
        #[cfg(feature = "deploy-host")]
        super::k8s_service::register_service_node_ports_when_ready(
            &api,
            &name,
            &self.app_deployment_name(app_id),
            service,
        )
        .await?;
        #[cfg(not(feature = "deploy-host"))]
        drop(service);
        Ok(())
    }

    /// 写任何对象之前先确认 app Service 的端口集合法（见 `app_service_ports`）：等到
    /// `apply_app_service` 那一步才失败的话，Deployment 已经改了。撞名跳过不在这里告警，
    /// 留给真正写 Service 的 `apply_app_service` 打一次。
    pub(super) fn ensure_app_service_ports(
        &self,
        params: &ContainerCreateParams,
    ) -> ContainerRuntimeResult<()> {
        app_service_ports(params).map(|_| ())
    }

    /// apply HTTPRoute（HTTP 端口 → Gateway）—— SSA create-or-update，path prefix `/apps/{app_id}`
    ///
    /// `http_port.strip_prefix=true` 时加 URLRewrite filter（ReplacePrefixMatch），让 EG 把
    /// `/apps/{id}/api` → `/api` 再转发给后端（与 Docker Pingora 模式行为对齐：
    /// Docker `/proxy/{port}/api` → 后端收到 `/api`，天然 strip）。
    pub(super) async fn apply_app_httproute(
        &self,
        app_id: &str,
        http_port: &AppPortSpec,
        gateway_name: &str,
        gateway_namespace: &str,
        tenant_id: Option<&str>,
        space_id: Option<&str>,
    ) -> ContainerRuntimeResult<()> {
        let port = http_port.port;
        // 默认 true（与 Docker Pingora 模式一致：后端收到 clean path）。
        // 显式传 false 才保留 /apps/{id} 前缀。
        let strip_prefix = http_port.strip_prefix.unwrap_or(true);
        let routes = self.httproute_api();

        // strip_prefix=true → URLRewrite ReplacePrefixMatch：`/apps/{id}/api` → `/api`
        let filters = if strip_prefix {
            serde_json::json!([{
                "type": "URLRewrite",
                "urlRewrite": {
                    "path": {
                        "type": "ReplacePrefixMatch",
                        "replacePrefixMatch": "/"
                    }
                }
            }])
        } else {
            serde_json::json!([])
        };

        let route = serde_json::json!({
            "apiVersion": "gateway.networking.k8s.io/v1",
            "kind": "HTTPRoute",
            "metadata": {
                "name": self.app_http_route_name(app_id),
                "namespace": self.namespace,
                "labels": self.build_app_labels(app_id, tenant_id, space_id),
            },
            "spec": {
                "parentRefs": [{
                    "name": gateway_name,
                    "namespace": gateway_namespace,
                }],
                "rules": [{
                    "matches": [{
                        "path": {
                            "type": "PathPrefix",
                            "value": format!("/apps/{app_id}")
                        }
                    }],
                    "filters": filters,
                    "backendRefs": [{
                        "name": self.app_service_name(app_id),
                        "port": port as i32,
                    }]
                }]
            }
        });

        // 条件化 upsert（uid+RV 前置）：接管后的迟到写 409 而非静默收敛。
        conditioned_upsert_route(&routes, &self.app_http_route_name(app_id), route).await?;
        Ok(())
    }

    /// apply NodePort Service（TCP 端口对外暴露）—— SSA create-or-update，
    /// 返回实际分配的 node_port 列表（server 分配，apply 后从返回对象读取）。
    /// 当前 TCP 初期不对外，此函数暂未被调用（保留供未来启用）。
    #[allow(dead_code)]
    pub(super) async fn apply_app_nodeport(
        &self,
        app_id: &str,
        tcp_ports: &[AppPortSpec],
        tenant_id: Option<&str>,
        space_id: Option<&str>,
    ) -> ContainerRuntimeResult<Vec<AppPortStatus>> {
        if tcp_ports.is_empty() {
            return Ok(vec![]);
        }
        let service_ports: Vec<ServicePort> = tcp_ports
            .iter()
            .map(|p| ServicePort {
                name: Some(p.name.clone()),
                port: p.port as i32,
                target_port: Some(IntOrString::Int(p.port as i32)),
                protocol: Some("TCP".to_string()),
                ..Default::default()
            })
            .collect();
        let svc = Service {
            metadata: ObjectMeta {
                name: Some(self.app_nodeport_name(app_id)),
                namespace: Some(self.namespace.clone()),
                labels: Some(self.build_app_labels(app_id, tenant_id, space_id)),
                ..Default::default()
            },
            spec: Some(ServiceSpec {
                type_: Some("NodePort".to_string()),
                // selector 用稳定 core（创建后不可变）
                selector: Some(self.build_app_labels(app_id, None, None)),
                ports: Some(service_ports),
                ..Default::default()
            }),
            ..Default::default()
        };
        let body = serde_json::to_value(&svc)
            .map_err(|e| ContainerRuntimeError::K8sError(format!("serialize nodeport: {e}")))?;
        // 条件化 upsert（uid+RV 前置）：接管后的迟到写 409 而非静默收敛。
        let name = self.app_nodeport_name(app_id);
        let api = self.services_api();
        let live = api
            .get_opt(&name)
            .await
            .map_err(|e| ContainerRuntimeError::K8sError(format!("get service {name}: {e}")))?;
        let created = conditioned_upsert_service(&api, &name, body, live).await?;

        // 提取实际分配的 node_port：按 name（回退 port 号）关联，避免 server 返回顺序与
        // 请求顺序不一致时 name 与 external_port 配错。
        use std::collections::HashMap;
        let mut result = vec![];
        if let Some(spec) = created.spec
            && let Some(ports) = spec.ports
        {
            let np_by_key: HashMap<String, u16> = ports
                .iter()
                .filter_map(|p| {
                    let np = p.node_port? as u16;
                    let key = p.name.clone().unwrap_or_else(|| format!("{}", p.port));
                    Some((key, np))
                })
                .collect();
            for req in tcp_ports {
                if let Some(&np) = np_by_key.get(&req.name) {
                    result.push(AppPortStatus {
                        name: req.name.clone(),
                        port: req.port,
                        expose_type: ExposeType::Tcp,
                        external_port: Some(np),
                    });
                }
            }
        }
        Ok(result)
    }
}

/// app Service 的端口集与撞名跳过的固定端口（[`app_service_spec_from_ports`] 的输入）。
/// 纯计算、不告警：校验入口 `ensure_app_service_ports` 只用 `ports` 判合法，告警只由写
/// Service 的 `apply_app_service` 按 `skipped_builtins` 打一次。
struct AppServicePorts {
    ports: Vec<ServicePort>,
    /// (固定端口名, 占用它的用户端口号)。
    skipped_builtins: Vec<(&'static str, i32)>,
}

/// 组装 app Service 的端口集：用户端口在前，其后是运行容器的固定端口——rcoder 进程在
/// 运行容器上直拨的上游：
/// - ttyd 7681 / dbx 4224：`/api/v1/userapp/proxy/{ttyd,dbx}/prod/{app_id}` 的上游
///   （容器形态为 Service FQDN，不在 Service ports 内则连接超时）。app-runtime 镜像
///   supervisor 恒起 ttyd/dbx-web，targetPort 恒可达；
/// - file-server 60000：容器内 file-server-proxy（rcoder 转发层 prod 文件操作的上游，
///   AllRust → 8086 Rust file-server；单 app 模式）；
/// - app-cli 管理口 3010（仅 deploy-host）：平台读日志、受理热部署、轮询部署状态的
///   上游。容器形态这些调用拨 Pod IP、不经 Service，不声明。
///
/// 用户 ports 为空时同样需要本 Service（仅含固定端口也建）——平台内定四要素下 ports
/// 恒非空，此分支防御直接 REST create 的调用方。
///
/// 撞名即跳过（不论端口值）：再 push 同名端口会撞 K8s 校验 "port names must be
/// unique"，整个 Service 被拒绝。用户占用保留名属自担行为（对应上游未暴露，依赖
/// 它的入口不可达）。跳过的固定端口列入 `skipped_builtins`，告警只由写 Service 的
/// `apply_app_service` 打一次，校验入口不告警。
///
/// 同号即拒绝：Service 里同协议的端口号不能重复。用户端口的号与某个固定端口相同、名字
/// 又不同时，那个固定端口照常声明，apiserver 会以 "Duplicate value" 拒掉整个 Service。
/// 调用方在发出任何请求之前先在这里拒绝，错误点明是哪个端口、撞的是哪个平台端口；
/// 创建入口（app_manager `app_service_platform_port`）按同一份清单更早拒绝。
fn app_service_ports(params: &ContainerCreateParams) -> ContainerRuntimeResult<AppServicePorts> {
    let mut ports: Vec<ServicePort> = params
        .ports
        .as_ref()
        .map(|ps| {
            ps.iter()
                .map(|p| ServicePort {
                    name: Some(p.name.clone()),
                    port: p.port as i32,
                    target_port: Some(IntOrString::Int(p.port as i32)),
                    protocol: Some("TCP".to_string()),
                    ..Default::default()
                })
                .collect()
        })
        .unwrap_or_default();
    let user_ports = ports.len();
    let mut skipped_builtins = Vec::new();
    #[cfg(not(feature = "deploy-host"))]
    let builtin = vec![
        ("ttyd", shared_types::TTYD_PORT),
        ("dbx", shared_types::DBX_PORT),
        ("file-server", shared_types::AGENT_FILE_SERVER_PORT),
    ];
    #[cfg(feature = "deploy-host")]
    let builtin = vec![
        ("ttyd", shared_types::TTYD_PORT),
        ("dbx", shared_types::DBX_PORT),
        ("file-server", shared_types::AGENT_FILE_SERVER_PORT),
        ("app-cli-admin", shared_types::APP_CLI_ADMIN_PORT),
    ];
    for (name, port) in builtin {
        if let Some(conflict) = ports.iter().find(|p| p.name.as_deref() == Some(name)) {
            skipped_builtins.push((name, conflict.port));
            continue;
        }
        ports.push(ServicePort {
            name: Some(name.to_string()),
            port: port as i32,
            target_port: Some(IntOrString::Int(port as i32)),
            protocol: Some("TCP".to_string()),
            ..Default::default()
        });
    }
    for (index, port) in ports.iter().enumerate() {
        let Some(previous) = ports[..index].iter().find(|other| other.port == port.port) else {
            continue;
        };
        let first = previous.name.as_deref().unwrap_or_default();
        let second = port.name.as_deref().unwrap_or_default();
        let message = if index < user_ports {
            format!(
                "application ports '{first}' and '{second}' both use port {}",
                port.port
            )
        } else {
            format!(
                "application port '{first}' cannot use port {}: it is the platform's '{second}' port inside the runtime container",
                port.port
            )
        };
        return Err(ContainerRuntimeError::ConfigurationError(message));
    }
    Ok(AppServicePorts {
        ports,
        skipped_builtins,
    })
}

/// 把端口集组装成 app Service 的期望 spec（不含 selector——调用方按稳定 core 补）。
///
/// 类型：deploy-host 宿主机形态 NodePort（rcoder 进程在集群外，经节点地址触达，
/// nodePort 读回后登记 published 注册表）；容器形态 ClusterIP（集群内 Service FQDN 直达）。
fn app_service_spec_from_ports(ports: Vec<ServicePort>) -> ServiceSpec {
    ServiceSpec {
        // deploy-host：NodePort（写后读回 nodePort 登记 published 注册表，rcoder 进程经
        // RCODER_K8S_NODE_IP 指定的节点地址触达运行容器）
        #[cfg(feature = "deploy-host")]
        type_: Some(
            if shared_types::is_deploy_host() {
                "NodePort"
            } else {
                "ClusterIP"
            }
            .to_string(),
        ),
        #[cfg(not(feature = "deploy-host"))]
        type_: Some("ClusterIP".to_string()),
        ports: Some(ports),
        // 运行容器尚未通过就绪探针时（应用启动中/启动失败，容器本身
        // 和 ttyd/dbx/file-server 都在跑）也要有可用端点：工具族经
        // rcoder-proxy 直连 Service 排障，不再等应用就绪。
        publish_not_ready_addresses: Some(true),
        ..Default::default()
    }
}

/// 条件化 upsert（Service）：活对象 → uid+RV 前置 merge patch；缺席 →
/// create，并发 409 → 读 winner 身份后条件 merge（同写面收敛）。step-D 写面
/// fencing 收口——接管后的迟到写在 409 上失败而非静默收敛。
///
/// deploy-host：patch 前把活对象里已分配的 nodePort 按端口带回（`preserve_node_ports`）。
/// `live` 是调用方刚读到的活对象，这里不再读第二次。
async fn conditioned_upsert_service(
    api: &kube::Api<Service>,
    name: &str,
    body: serde_json::Value,
    live: Option<Service>,
) -> ContainerRuntimeResult<Service> {
    use super::k8s_runtime_helpers::inject_object_identity;
    match live {
        Some(live) => {
            let mut body = body;
            inject_object_identity(&mut body, &live.metadata)?;
            #[cfg(feature = "deploy-host")]
            preserve_node_ports(&mut body, &live);
            api.patch(name, &PatchParams::default(), &Patch::Merge(body))
                .await
                .map_err(|e| {
                    ContainerRuntimeError::K8sError(format!(
                        "conditioned update service {name}: {e}"
                    ))
                })
        }
        None => {
            let create_body: Service = serde_json::from_value(body.clone())
                .map_err(|e| ContainerRuntimeError::K8sError(format!("decode service: {e}")))?;
            match api.create(&PostParams::default(), &create_body).await {
                Ok(created) => Ok(created),
                Err(kube::Error::Api(ae)) if ae.code == 409 => {
                    let live = api.get(name).await.map_err(|e| {
                        ContainerRuntimeError::K8sError(format!("get service winner {name}: {e}"))
                    })?;
                    let mut body = body;
                    inject_object_identity(&mut body, &live.metadata)?;
                    #[cfg(feature = "deploy-host")]
                    preserve_node_ports(&mut body, &live);
                    api.patch(name, &PatchParams::default(), &Patch::Merge(body))
                        .await
                        .map_err(|e| {
                            ContainerRuntimeError::K8sError(format!(
                                "conditioned adopt service {name}: {e}"
                            ))
                        })
                }
                Err(e) => Err(ContainerRuntimeError::K8sError(format!(
                    "create service {name}: {e}"
                ))),
            }
        }
    }
}

/// 更新存量 Service 时带上活对象里已分配的 nodePort。merge patch 整表替换 `spec.ports`；
/// 实测（Kubernetes v1.36）端口名、端口号、协议都没变的条目，apiserver 会自己沿用原
/// nodePort，改了端口名的重新分配。显式带回后不依赖这条规则：已登记的映射在整个更新
/// 期间保持有效，更新失败时原登记照样可用。按（端口, 协议）从活对象带回；活对象没有
/// 分配的（ClusterIP 转 NodePort、新加的端口）留给 apiserver 分配。
#[cfg(feature = "deploy-host")]
fn preserve_node_ports(body: &mut serde_json::Value, live: &Service) {
    let assigned: Vec<(i32, &str, i32)> = live
        .spec
        .iter()
        .filter_map(|spec| spec.ports.as_deref())
        .flatten()
        .filter_map(|port| {
            Some((
                port.port,
                port.protocol.as_deref().unwrap_or("TCP"),
                port.node_port?,
            ))
        })
        .collect();
    let Some(ports) = body
        .get_mut("spec")
        .and_then(|spec| spec.get_mut("ports"))
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    for port in ports.iter_mut() {
        let number = port.get("port").and_then(serde_json::Value::as_i64);
        let protocol = port
            .get("protocol")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("TCP");
        if let Some(number) = number
            && let Some((_, _, node_port)) = assigned
                .iter()
                .find(|(candidate, proto, _)| i64::from(*candidate) == number && *proto == protocol)
        {
            port["nodePort"] = serde_json::json!(node_port);
        }
    }
}

/// 条件化 upsert（HTTPRoute 动态资源）：机理同 [`conditioned_upsert_service`]。
async fn conditioned_upsert_route(
    api: &kube::Api<DynamicObject>,
    name: &str,
    body: serde_json::Value,
) -> ContainerRuntimeResult<()> {
    use super::k8s_runtime_helpers::inject_object_identity;
    match api
        .get_opt(name)
        .await
        .map_err(|e| ContainerRuntimeError::K8sError(format!("get httproute {name}: {e}")))?
    {
        Some(live) => {
            let mut body = body;
            inject_object_identity(&mut body, &live.metadata)?;
            api.patch(name, &PatchParams::default(), &Patch::Merge(body))
                .await
                .map_err(|e| {
                    ContainerRuntimeError::K8sError(format!(
                        "conditioned update httproute {name}: {e}"
                    ))
                })?;
            Ok(())
        }
        None => {
            let create_body: DynamicObject = serde_json::from_value(body.clone())
                .map_err(|e| ContainerRuntimeError::K8sError(format!("decode httproute: {e}")))?;
            match api.create(&PostParams::default(), &create_body).await {
                Ok(_) => Ok(()),
                Err(kube::Error::Api(ae)) if ae.code == 409 => {
                    let live = api.get(name).await.map_err(|e| {
                        ContainerRuntimeError::K8sError(format!("get httproute winner {name}: {e}"))
                    })?;
                    let mut body = body;
                    inject_object_identity(&mut body, &live.metadata)?;
                    api.patch(name, &PatchParams::default(), &Patch::Merge(body))
                        .await
                        .map_err(|e| {
                            ContainerRuntimeError::K8sError(format!(
                                "conditioned adopt httproute {name}: {e}"
                            ))
                        })?;
                    Ok(())
                }
                Err(e) => Err(ContainerRuntimeError::K8sError(format!(
                    "create httproute {name}: {e}"
                ))),
            }
        }
    }
}

#[cfg(all(test, feature = "kubernetes"))]
#[path = "k8s_app_expose_tests.rs"]
mod tests;
