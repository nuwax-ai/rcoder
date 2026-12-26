//! Userapp 运行时状态 + 访问地址构建（从 service.rs 拆出，extension-impl）。
//!
//! fetch_runtime_status* / ensure_app_exists / build_runtime_info / build_access_info。

use tracing::{info, warn};

use container_runtime_api::{DeploymentStatus, ExposeType as RtExposeType, HttpExpose};
use shared_types::ServiceType;

use crate::config::AppAccessMode;
use crate::models::*;
use crate::service::AppService;
use crate::utils::*;

/// 入口在监听时连接毫秒级完成，被拒也是立即返回；给 1 秒上限是为了不让 SYN 被丢弃的
/// 地址（容器网络尚未就绪）拖住轮询。
const ENTRY_CONNECT_ATTEMPT: std::time::Duration = std::time::Duration::from_secs(1);
const ENTRY_CONNECT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(250);

/// 探测一次：入口端口此刻是否接受连接。
async fn accepts_connection(address: &str) -> bool {
    matches!(
        tokio::time::timeout(
            ENTRY_CONNECT_ATTEMPT,
            tokio::net::TcpStream::connect(address)
        )
        .await,
        Ok(Ok(_))
    )
}

/// 等运行容器入口端口接受连接；到 `deadline` 仍未监听时返回可重试的
/// ERR_RUNTIME_UNAVAILABLE（与唤醒超时同一错误形态）。`deadline` 已过时只探测一次。
async fn wait_entry_listening(
    app_id: &str,
    address: &str,
    deadline: tokio::time::Instant,
) -> AppResult<()> {
    let started = tokio::time::Instant::now();
    loop {
        if accepts_connection(address).await {
            if started.elapsed() > ENTRY_CONNECT_RETRY_DELAY {
                info!(
                    app_id,
                    address,
                    waited_ms = started.elapsed().as_millis() as u64,
                    "Application runtime entry started accepting connections"
                );
            }
            return Ok(());
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            warn!(
                app_id,
                address,
                waited_ms = started.elapsed().as_millis() as u64,
                "Application runtime entry is not accepting connections"
            );
            return Err(AppOperationError::Diagnostic(shared_types::WakeFailure {
                retryable: true,
                ..shared_types::WakeFailure::new(
                    shared_types::ERR_RUNTIME_UNAVAILABLE,
                    "runtime_entry",
                    format!(
                        "Application runtime entry for app {app_id} is not accepting connections yet; retry later"
                    ),
                )
            }));
        }
        tokio::time::sleep(ENTRY_CONNECT_RETRY_DELAY.min(deadline - now)).await;
    }
}

/// 运行容器平台入口的拨号地址（`host:port`）。file-server（60000：文件、PG 命令）与
/// app-cli 管理端口（3010：日志、热部署受理、部署状态轮询）按运行形态解析：deploy-host
/// 宿主机形态经 published 注册表（容器网段不可路由），容器 / K8s 形态容器 IP 直拨——
/// 与 [`shared_types::runtime_file_server_base`] 同一寻址；其余入口恒为容器 IP 直拨。
/// `ip` 取自 [`AppRuntimeInfo::running_instance_ip`]。
pub(crate) fn prod_entry_address(
    runtime: &AppRuntimeInfo,
    ip: &str,
    port: u16,
) -> Result<String, shared_types::ReachNotReady> {
    let name = runtime
        .health
        .instance
        .as_ref()
        .map(|instance| instance.name.as_str())
        .unwrap_or_default();
    match port {
        shared_types::AGENT_FILE_SERVER_PORT | shared_types::APP_CLI_ADMIN_PORT => {
            shared_types::runtime_port_addr(name, ip, port)
        }
        _ => Ok(format!("{ip}:{port}")),
    }
}

/// 入口探测地址；None 表示不探测。
#[cfg(not(test))]
fn entry_probe_address(address: &str) -> Option<String> {
    Some(address.to_owned())
}

#[cfg(test)]
static TEST_ENTRY_PROBE_ADDRESS: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// 夹具里的 Pod IP 不可达：测试经 [`set_runtime_entry_probe`] 显式指定探测地址，
/// 未指定则不探测。
#[cfg(test)]
fn entry_probe_address(address: &str) -> Option<String> {
    let _ = address;
    TEST_ENTRY_PROBE_ADDRESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// 测试用：指定运行容器入口的探测地址，`None` 恢复为不探测（nextest 每个用例独立进程，
/// 进程级覆盖安全）。
#[cfg(test)]
pub(crate) fn set_runtime_entry_probe(address: Option<String>) {
    *TEST_ENTRY_PROBE_ADDRESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = address;
}

/// 容器有实例 IP 时返回入口基址（`http://` + [`prod_entry_address`]）；未就绪的容器
/// 先等入口端口开始监听，到 `deadline` 仍未监听返回可重试的 ERR_RUNTIME_UNAVAILABLE。
/// 没有实例 IP 返回 None。
async fn listening_entry(
    app_id: &str,
    runtime: &AppRuntimeInfo,
    port: u16,
    deadline: tokio::time::Instant,
) -> AppResult<Option<String>> {
    let Some(ip) = runtime.running_instance_ip() else {
        return Ok(None);
    };
    let address = prod_entry_address(runtime, ip, port).map_err(|error| {
        AppOperationError::Diagnostic(shared_types::WakeFailure::new(
            shared_types::ERR_RUNTIME_UNAVAILABLE,
            "runtime_entry",
            error.to_string(),
        ))
    })?;
    if runtime.ready_replicas < runtime.replicas
        && let Some(probe) = entry_probe_address(&address)
    {
        wait_entry_listening(app_id, &probe, deadline).await?;
    }
    Ok(Some(format!("http://{address}")))
}

impl AppService {
    pub(crate) async fn overlay_stored_runtime_policy(
        &self,
        status: &mut DeploymentStatus,
    ) -> AppResult<()> {
        if self.config.access_mode == AppAccessMode::Docker
            && let Some(identity) = self.metadata.store.get_application(&status.app_id).await?
            && identity.state == shared_types::UserAppLifecycleState::Active
        {
            apply_runtime_policy(status, &identity.runtime_policy);
        }
        Ok(())
    }

    pub(crate) async fn overlay_stored_runtime_policies(
        &self,
        statuses: &mut [DeploymentStatus],
    ) -> AppResult<()> {
        if self.config.access_mode != AppAccessMode::Docker || statuses.is_empty() {
            return Ok(());
        }
        let mut policies = std::collections::HashMap::new();
        let mut cursor = None;
        loop {
            let page = self
                .metadata
                .store
                .list_applications(cursor.as_deref(), 128)
                .await?;
            if page.is_empty() {
                break;
            }
            cursor = page.last().map(|identity| identity.app_id.clone());
            for identity in page {
                if identity.state == shared_types::UserAppLifecycleState::Active {
                    policies.insert(identity.app_id, identity.runtime_policy);
                }
            }
        }
        // Mutate the snapshot only after every page succeeds. A failed storage
        // read must not return a partially overlaid policy list.
        for status in statuses {
            if let Some(policy) = policies.get(&status.app_id) {
                apply_runtime_policy(status, policy);
            }
        }
        Ok(())
    }

    /// 实时查询单个应用运行时状态（None 表示不存在）
    pub(crate) async fn fetch_runtime_status(&self, app_id: &str) -> Option<DeploymentStatus> {
        match self.runtime.get_deployment_status(app_id).await {
            Ok(s) => s,
            Err(e) => {
                warn!("[APP] query runtime status failed app_id={}: {}", app_id, e);
                None
            }
        }
    }

    /// Query failures retain their typed cause. An empty physical snapshot
    /// is application absence only when there is no active authoritative row.
    /// A retained active application instead reports CONTAINER_NOT_FOUND.
    ///
    /// 供需要精确错误分类的读路径（get_app/get_app_stats/ensure_app_exists）使用，
    /// 替代会塌缩错误的 `fetch_runtime_status`（后者仅供 create_app 这类 None 可接受的场景）。
    /// 若误用 fetch_runtime_status，瞬时 API 错误会被当成"应用不存在"→404，触发 Java 误重建。
    pub(crate) async fn fetch_runtime_status_or_err(
        &self,
        app_id: &str,
    ) -> AppResult<DeploymentStatus> {
        match self.runtime.get_deployment_status(app_id).await {
            Ok(Some(mut s)) => {
                self.overlay_stored_runtime_policy(&mut s).await?;
                Ok(s)
            }
            Ok(None) => match self.metadata.store.get_application(app_id).await? {
                Some(app) if app.state == shared_types::UserAppLifecycleState::Active => {
                    Err(map_runtime_error(
                        "Read application runtime",
                        container_runtime_api::ContainerRuntimeError::ContainerNotFound(format!(
                            "No physical workload exists for the retained application: {app_id}"
                        )),
                    ))
                }
                _ => Err(AppOperationError::NotFound(format!(
                    "app does not exist: {app_id}"
                ))),
            },
            Err(e) => {
                warn!("[APP] query app status failed app_id={}: {}", app_id, e);
                Err(map_runtime_error("failed to query app status", e))
            }
        }
    }

    /// Require a physical workload; only authoritative application absence
    /// may produce ERR_APP_NOT_FOUND. Physical absence never authorizes creation.
    pub(super) async fn ensure_app_exists(&self, app_id: &str) -> AppResult<()> {
        self.fetch_runtime_status_or_err(app_id).await.map(|_| ())
    }

    /// 生产运行容器的直连入口（日志/文件/PG 命令共用）：容器在跑（有实例 IP——
    /// 未就绪/启动中/已失败都算）时返回入口基址（`http://` + [`prod_entry_address`]）；
    /// 已停止或尚未拿到 IP 时返回 None，由调用方走唤醒路径。**不唤醒、不登记操作**；
    /// 不存在的 app 直接 ERR_APP_NOT_FOUND（保留权威存在性检查）。
    ///
    /// 未就绪的容器先等入口端口开始监听：入口（app-cli 管理端口、file-server-proxy）
    /// 可能晚于容器 Running 才监听（启动窗口内的镜像拉取、进程启动），此时直连会被拒。
    /// 业务是否就绪不在此判断——业务已失败的容器入口照常监听，一次探测即过；已就绪
    /// 的容器入口必然在监听，不探测。
    pub(crate) async fn prod_direct_entry(
        &self,
        app_id: &str,
        port: u16,
    ) -> AppResult<Option<String>> {
        use shared_types::AppWakeControl as _;

        let runtime = self.get_app(app_id).await?;
        let deadline = tokio::time::Instant::now() + self.activity.wake_timeout();
        listening_entry(app_id, &runtime, port, deadline).await
    }

    /// 唤醒应用并定位其运行容器入口（日志/文件/PG 命令共用；容器在跑时调用方
    /// 先走 [`Self::prod_direct_entry`]，这里只处理不在跑的）。`purpose` 用在
    /// 唤醒成功却定位不到实例时的错误里（如 `log access`）。
    ///
    /// 唤醒没有等到就绪（启动失败或超时）而运行容器已经在时，不把唤醒的失败
    /// 交回：容器一拿到实例 IP、入口开始监听就照常提供入口——业务启动失败的
    /// 应用，日志、文件、数据库这些入口仍然可用。等待只花本次唤醒剩余的预算
    /// （总时长不超过一次唤醒超时）；预算内入口没起来、应用被停掉，交回原来的
    /// 唤醒失败。被其他操作挡住（[`shared_types::WakeOutcome::Blocked`]）不在此列。
    pub async fn wake_prod_entry(
        &self,
        app_id: &str,
        port: u16,
        purpose: &'static str,
    ) -> AppResult<ProdEntryWake> {
        use shared_types::AppWakeControl as _;

        let deadline = tokio::time::Instant::now() + self.activity.wake_timeout();
        let failure = match self.activity.ensure_running(app_id).await {
            shared_types::WakeOutcome::Ready | shared_types::WakeOutcome::AlreadyRunning => None,
            shared_types::WakeOutcome::Blocked { message, blocker } => {
                return Ok(ProdEntryWake::Setback(shared_types::WakeSetback::Blocked {
                    message,
                    blocker,
                }));
            }
            shared_types::WakeOutcome::Failed(failure)
            | shared_types::WakeOutcome::Timeout(failure) => Some(failure),
        };
        if let Some(failure) = failure.as_ref() {
            if shared_types::running_workload_present(self.activity.as_ref(), app_id).await {
                info!(
                    app_id,
                    code = %failure.code,
                    stage = %failure.stage,
                    "Application wake did not reach readiness; locating the running container entry"
                );
            } else {
                return Ok(ProdEntryWake::Setback(shared_types::WakeSetback::Failed(
                    failure.clone(),
                )));
            }
        }
        let Some(entry) = self.entry_by_deadline(app_id, port, deadline).await? else {
            return match failure {
                Some(failure) => Ok(ProdEntryWake::Setback(shared_types::WakeSetback::Failed(
                    failure,
                ))),
                None => Err(AppOperationError::InvalidState(format!(
                    "app {app_id} has no ready runtime IP for {purpose}"
                ))),
            };
        };
        Ok(ProdEntryWake::Running(entry))
    }

    /// 到 `deadline` 为止定位监听中的运行容器入口：容器还没拿到实例 IP（Pod
    /// 重建中）时轮询；应用被停止或预算用完返回 None。
    async fn entry_by_deadline(
        &self,
        app_id: &str,
        port: u16,
        deadline: tokio::time::Instant,
    ) -> AppResult<Option<String>> {
        loop {
            let runtime = self.get_app(app_id).await?;
            if matches!(runtime.status, AppStatus::Stopped) {
                return Ok(None);
            }
            match listening_entry(app_id, &runtime, port, deadline).await {
                Ok(Some(base)) => return Ok(Some(base)),
                // 还没有实例 IP：到预算为止轮询。
                Ok(None) => {}
                // 入口等待只在预算用完时出错：按“没等到”处理，由调用方交回唤醒失败。
                Err(_) => return Ok(None),
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(ENTRY_CONNECT_RETRY_DELAY.min(deadline - now)).await;
        }
    }

    /// DeploymentStatus → AppRuntimeInfo（含访问地址构建 + conditions 派生）
    pub(crate) fn build_runtime_info(&self, status: DeploymentStatus) -> AppRuntimeInfo {
        let conditions = derive_conditions(&status);
        let health = health_from_status(&status);

        // Pingora 模式（不论 Docker/K8s）：runtime status 只含 TCP（HTTP 端口无 binding），
        // 从 pingora_ports 补全 HTTP 端口，保证 get 路径的 ports/access 与 create 一致。
        // Gateway 模式：K8s status.ports 已含 HTTP（HTTPRoute backendRef），无需补。
        // ⚠️ 重启风险（pingora_ports 内存态丢失，已知限制）：
        //   - Docker：HTTP 端口补不出 → access.external.http = null（Java 可感知降级）
        //   - K8s Pingora：status.ports（containerPort）仍含 HTTP → access 返有效 /api/v1/userapp/proxy/app/prod/0/{app_id}，
        //     但 Pingora backend 未重注册 → 访问 404（静默坏路径）。根治：启动从 containerPorts 重建 backends（TODO）
        let ports = if self.config.http_expose == HttpExpose::Pingora {
            let mut merged = status.ports.clone();
            if let Some(http_list) = self.pingora_ports.get(&status.app_id) {
                let http_ports: Vec<u16> = http_list.value().clone();
                // drop Ref guard，避免后续借用 self 时持有 DashMap 读锁
                drop(http_list);
                for hp in http_ports {
                    if !merged.iter().any(|p| p.port == hp) {
                        merged.push(AppPortStatus {
                            name: format!("http-{hp}"),
                            port: hp,
                            expose_type: RtExposeType::Http,
                            external_port: None,
                        });
                    }
                }
            }
            merged
        } else {
            status.ports
        };

        let access = self.build_access_info(&status.app_id, &ports);
        AppRuntimeInfo {
            status: phase_to_status(&status.phase),
            access,
            app_id: status.app_id,
            phase: status.phase,
            message: status.message,
            replicas: status.replicas,
            ready_replicas: status.ready_replicas,
            restart_count: status.restart_count,
            pod_ip: status.pod_ip,
            node: status.node,
            started_at: status.started_at,
            ports,
            conditions,
            health,
            resource_version: status.resource_version,
            recycle_enabled: status.recycle_enabled,
            idle_timeout_seconds: status.idle_timeout_seconds,
            wake_on_traffic: status.wake_on_traffic,
            created_at: status.created_at,
        }
    }

    /// Recover deletion fences from authoritative lifecycle state, including
    /// applications whose compute container has already disappeared.
    async fn pending_deletion_fences(&self) -> AppResult<std::collections::HashSet<String>> {
        use shared_types::UserAppWakeFenceState;
        let mut blocked = std::collections::HashSet::new();
        let mut cursor = None;
        loop {
            let page = self
                .metadata
                .store
                .list_wake_fence_snapshots(cursor.as_deref(), 128)
                .await?;
            if page.is_empty() {
                break;
            }
            cursor = page.last().map(|snapshot| snapshot.app_id.clone());
            for snapshot in page {
                if snapshot.state != UserAppWakeFenceState::Clear {
                    blocked.insert(snapshot.app_id);
                }
            }
        }
        Ok(blocked)
    }

    /// 重建活动状态内存态(rcoder 重启后调用):`list_deployments` →
    /// replicas==0 的 `mark_stopped`(支持流量唤醒识别 stopped app);replicas>0 的 `seed_accessed`(种
    /// last_accessed=now,给 Running app 完整 grace 周期,避免重启后立刻被回收)。失败向上传播。
    pub(crate) async fn rebuild_stopped_apps(&self) -> AppResult<()> {
        let mut deploys = self.runtime.list_deployments().await.map_err(|e| {
            map_runtime_error("[APP] list_deployments failed (rebuild_stopped_apps)", e)
        })?;
        let deletion_fences = self.pending_deletion_fences().await?;
        // Startup has already isolated an unconfirmed current header to its
        // own app. Do not re-read that app through the full metadata projection
        // (or a global policy page) and turn its local fence into a global error.
        // Clear apps retain their original strict policy and lifecycle reads.
        for status in &mut deploys {
            if !deletion_fences.contains(&status.app_id) {
                self.overlay_stored_runtime_policy(status).await?;
            }
        }
        // All reads must succeed before publishing a partially restored state.
        for app_id in &deletion_fences {
            self.activity.mark_wake_blocked(app_id);
        }
        let mut stopped = 0u32;
        let mut running = 0u32;
        for s in deploys {
            if deletion_fences.contains(&s.app_id) {
                continue;
            }
            if let Some(identity) = self.metadata.store.get_application(&s.app_id).await? {
                if self.config.access_mode == AppAccessMode::Docker
                    && identity.state == shared_types::UserAppLifecycleState::Active
                {
                    let retained = async {
                        let Some(uid) = self
                            .runtime
                            .app_runtime_configuration_uid(&s.app_id)
                            .await
                            .map_err(|error| {
                                map_runtime_error(
                                    "Observe retained runtime configuration source",
                                    error,
                                )
                            })?
                        else {
                            return Ok::<(), AppOperationError>(());
                        };
                        let binding = self
                            .metadata
                            .store
                            .get_resource_binding(&ServiceType::Userapp, &uid)
                            .await?;
                        self.runtime
                            .retain_app_runtime_configuration(
                                &s.app_id,
                                &identity.lifecycle_id,
                                binding.as_ref(),
                            )
                            .await
                            .map_err(|error| {
                                map_runtime_error(
                                    "Retain existing application runtime configuration",
                                    error,
                                )
                            })
                    }
                    .await;
                    if let Err(error) = retained {
                        // This is migration of one live application's current
                        // configuration, not an admission gate for the whole
                        // controller. Keep its prior snapshot and live workload;
                        // a missing workload will report its own recovery error.
                        warn!(app_id = %s.app_id, %error, "Application runtime configuration was not retained during startup");
                    }
                }
                self.activity.bind_lifecycle(
                    &s.app_id,
                    &identity.lifecycle_id,
                    identity.lifecycle_epoch,
                );
            }
            if s.replicas == 0 {
                // 拍板 2026-09-23：手动 stop 与闲置回收统一——stopped 一律
                // 可被流量唤醒（含历史注解为 false 的部署）。
                self.activity.mark_stopped(&s.app_id);
                stopped += 1;
            } else {
                // M5：PG 持久化加载（apply_loaded）先于本 rebuild 执行时，
                // 已恢复的历史 last_accessed 不被覆盖（保留真实闲置进度）；
                // 仅对未加载到的 Running app 种入新鲜时间（完整 grace 周期）。
                if self.activity.last_accessed_at(&s.app_id).is_none() {
                    self.activity.seed_accessed(&s.app_id);
                }
                running += 1;
            }
        }
        info!(
            "[APP] activity rebuild: {} stopped, {} running apps seeded",
            stopped, running
        );
        Ok(())
    }

    /// 构建访问信息（按 `http_expose` 决定 HTTP path；一律只返 path，host 由 Java 拼）
    pub(super) fn build_access_info(&self, app_id: &str, ports: &[AppPortStatus]) -> AccessInfo {
        let http_port = ports.iter().find(|p| p.expose_type == RtExposeType::Http);

        // 一律只返 path，host 由 Java 拼（Java 必然已知 RCoder / gateway 入口，否则访问不了）：
        // - Pingora 模式（默认，两后端统一）：/api/v1/userapp/proxy/app/prod/0/{app_id}
        //   （URL 第三段为保留的用户占位段，固定 "0"——用户绑定已移除，应用共享；
        //   免端口——代理内部固定拨 pingap 统一入口 APP_ENTRY_PORT=9080；
        //   与开发预览 /api/v1/userapp/proxy/app/dev/0/{app_id} 同构，切环境只改 dev→prod）
        // - Gateway 模式（K8s 可选）：/apps/{app_id}
        // TCP 初期不对外（external.tcp 空）；internal 始终给 ClusterIP FQDN / 容器名。
        let http_url = match self.config.http_expose {
            HttpExpose::Pingora => {
                http_port.map(|_| format!("/api/v1/userapp/proxy/app/prod/0/{app_id}"))
            }
            HttpExpose::Gateway => http_port.map(|_| format!("/apps/{}", app_id)),
        };

        // internal domain：K8s = ClusterIP Service FQDN；Docker = 容器名（= 资源名）
        #[cfg(feature = "deploy-host")]
        let (domain, short_domain) = if shared_types::is_deploy_host() {
            let name = shared_types::app_runtime_container_name(app_id);
            (name.clone(), name)
        } else {
            self.access_domains(app_id)
        };
        #[cfg(not(feature = "deploy-host"))]
        let (domain, short_domain) = self.access_domains(app_id);

        AccessInfo {
            external: ExternalAccess {
                http: http_url,
                tcp: vec![], // TCP 初期不对外
            },
            internal: InternalAccess {
                domain,
                short_domain,
                ports: ports
                    .iter()
                    .map(|p| InternalPort {
                        name: p.name.clone(),
                        port: p.port,
                    })
                    .collect(),
            },
        }
    }
    /// 按 access_mode 构造 (domain, short_domain)（deploy-host 键在外层分支处理）。
    fn access_domains(&self, app_id: &str) -> (String, String) {
        match self.config.access_mode {
            AppAccessMode::Docker => {
                // 容器名统一走 DockerUtils::generate_container_name（与创建路径一致）；
                // app_id 已在 API 层校验，理论上不会走到降级分支
                let name = docker_manager::utils::DockerUtils::generate_container_name(
                    ServiceType::Userapp.container_prefix(),
                    app_id,
                )
                .unwrap_or_else(|e| {
                    tracing::warn!("[APP] invalid app_id for container name, fallback: {}", e);
                    format!("{}-{}", ServiceType::Userapp.container_prefix(), app_id)
                });
                (name.clone(), name)
            }
            AppAccessMode::Kubernetes => {
                let cluster_domain = shared_types::get_k8s_cluster_domain();
                let svc = format!("{}-{}-svc", ServiceType::Userapp.container_prefix(), app_id);
                (
                    format!("{}.{}.svc.{}", svc, self.config.namespace, cluster_domain),
                    format!("{}.{}", svc, self.config.namespace),
                )
            }
        }
    }
}

fn apply_runtime_policy(
    status: &mut DeploymentStatus,
    policy: &shared_types::UserAppRuntimePolicy,
) {
    status.recycle_enabled = policy.recycle_enabled.or(status.recycle_enabled);
    status.idle_timeout_seconds = policy.idle_timeout_seconds.or(status.idle_timeout_seconds);
    status.wake_on_traffic = policy.wake_on_traffic.or(status.wake_on_traffic);
}
