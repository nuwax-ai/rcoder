use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use chrono::Utc;
use container_runtime_api::{
    AgentContainerRuntime, ContainerCreateParams, ContainerRuntimeError, ContainerRuntimeResult,
    RuntimeContainerInfo, UserAppDeploymentRuntime, WorkspaceLayoutHint, WorkspaceRuntime,
};
use shared_types::{ContainerBasicInfo, ServiceType, WorkspaceFilesystemUsage};

use super::*;

/// 记录调用次数、按配置回答的运行时。没被这里覆盖的方法一律 panic：磁盘这块
/// 逻辑不该碰到它们。
struct StubRuntime {
    probes: Arc<Probes>,
    provisioned: Result<Option<u64>, &'static str>,
    host: Result<Option<WorkspaceFilesystemUsage>, &'static str>,
    hint: WorkspaceLayoutHint,
}

#[derive(Default)]
struct Probes {
    provisioned_reads: AtomicUsize,
    host_reads: AtomicUsize,
}

#[async_trait]
impl AgentContainerRuntime for StubRuntime {
    async fn create_container(
        &self,
        _: ContainerCreateParams,
    ) -> ContainerRuntimeResult<ContainerBasicInfo> {
        panic!("disk observation must not create compute")
    }
    async fn get_container_info(
        &self,
        _: &str,
    ) -> ContainerRuntimeResult<Option<ContainerBasicInfo>> {
        panic!("disk observation must not discover compute")
    }
    async fn find_container(
        &self,
        _: &str,
        _: &ServiceType,
    ) -> ContainerRuntimeResult<Option<RuntimeContainerInfo>> {
        panic!("disk observation must not discover compute")
    }
    async fn stop_container(&self, _: &str) -> ContainerRuntimeResult<()> {
        panic!("disk observation must not stop compute")
    }
    async fn is_container_running(&self, _: &str) -> ContainerRuntimeResult<bool> {
        panic!("disk observation must not probe compute")
    }
    async fn list_containers(&self) -> ContainerRuntimeResult<Vec<RuntimeContainerInfo>> {
        Ok(vec![])
    }
    async fn cleanup_all(&self) -> ContainerRuntimeResult<()> {
        panic!("disk observation must not clean compute")
    }
    async fn health_check(&self) -> ContainerRuntimeResult<()> {
        Ok(())
    }
}

#[async_trait]
impl UserAppDeploymentRuntime for StubRuntime {
    async fn list_deployments(
        &self,
    ) -> ContainerRuntimeResult<Vec<container_runtime_api::DeploymentStatus>> {
        Ok(vec![])
    }
    async fn get_app_container_spec(
        &self,
        _: &str,
    ) -> ContainerRuntimeResult<container_runtime_api::ContainerSpecSnapshot> {
        panic!("disk observation must not read specs")
    }
}

#[async_trait]
impl WorkspaceRuntime for StubRuntime {
    async fn workspace_provisioned_bytes(
        &self,
        _: &str,
        _: &ServiceType,
    ) -> ContainerRuntimeResult<Option<u64>> {
        self.probes.provisioned_reads.fetch_add(1, Ordering::SeqCst);
        self.provisioned
            .map_err(|reason| ContainerRuntimeError::ConnectionError(reason.to_string()))
    }

    async fn workspace_disk_usage(
        &self,
        _: &str,
        _: &ServiceType,
    ) -> ContainerRuntimeResult<Option<WorkspaceFilesystemUsage>> {
        self.probes.host_reads.fetch_add(1, Ordering::SeqCst);
        self.host
            .map_err(|reason| ContainerRuntimeError::ConnectionError(reason.to_string()))
    }

    fn workspace_layout_hint(&self, _: &str, _: &ServiceType) -> WorkspaceLayoutHint {
        self.hint
    }
}

fn runtime(
    provisioned: Result<Option<u64>, &'static str>,
    host: Result<Option<WorkspaceFilesystemUsage>, &'static str>,
    hint: WorkspaceLayoutHint,
) -> (Arc<dyn ContainerRuntime>, Arc<Probes>) {
    let probes = Arc::new(Probes::default());
    let runtime = Arc::new(StubRuntime {
        probes: Arc::clone(&probes),
        provisioned,
        host,
        hint,
    });
    (runtime, probes)
}

fn request<'a>(
    runtime: &'a Arc<dyn ContainerRuntime>,
    service_type: &'a ServiceType,
) -> WorkspaceDiskRequest<'a> {
    WorkspaceDiskRequest {
        runtime,
        identifier: "u_1",
        service_type,
        shared_container: false,
        container_id: "pod-1",
    }
}

/// 按 pod_id 定位的共享容器：标识是 pod_id，不是 user_id。
fn shared_request<'a>(
    runtime: &'a Arc<dyn ContainerRuntime>,
    service_type: &'a ServiceType,
) -> WorkspaceDiskRequest<'a> {
    WorkspaceDiskRequest {
        identifier: "shared-pod-1",
        shared_container: true,
        ..request(runtime, service_type)
    }
}

fn sample(
    total: u64,
    used: u64,
    available: u64,
    sampled_at_unix_ms: i64,
) -> WorkspaceFilesystemSample {
    WorkspaceFilesystemSample {
        total_bytes: total,
        used_bytes: used,
        available_bytes: available,
        sampled_at_unix_ms,
    }
}

const SAMPLED_AT_MS: i64 = 1_764_230_760_000;

// ---- 接收侧校验 ----

#[test]
fn a_consistent_sample_passes_with_its_own_timestamp() {
    let validated = validate_sample(Some(&sample(100, 40, 58, SAMPLED_AT_MS)));
    assert_eq!(
        validated,
        Some(ValidatedSample {
            total_bytes: 100,
            used_bytes: 40,
            available_bytes: 58,
            sampled_at: DateTime::from_timestamp_millis(SAMPLED_AT_MS).unwrap(),
        })
    );
}

#[test]
fn zero_used_and_zero_available_are_fine() {
    assert!(validate_sample(Some(&sample(100, 0, 100, SAMPLED_AT_MS))).is_some());
    assert!(validate_sample(Some(&sample(100, 100, 0, SAMPLED_AT_MS))).is_some());
}

#[test]
fn missing_or_inconsistent_samples_are_rejected() {
    assert_eq!(validate_sample(None), None, "no sample at all");
    for (bad, because) in [
        (sample(0, 0, 0, SAMPLED_AT_MS), "zero total"),
        (sample(100, 101, 0, SAMPLED_AT_MS), "used above total"),
        (
            sample(100, 40, 61, SAMPLED_AT_MS),
            "available above total minus used",
        ),
        (sample(100, 0, 101, SAMPLED_AT_MS), "available above total"),
        (sample(100, 0, 50, i64::MAX), "unparseable timestamp"),
    ] {
        assert_eq!(validate_sample(Some(&bad)), None, "{because}");
    }
}

// ---- 纯映射 ----

#[test]
fn a_volume_sample_maps_every_field_and_never_touches_provisioned_for_math() {
    let disk = volume_disk(
        validate_sample(Some(&sample(
            105_089_261_568,
            15_459_790_848,
            89_612_693_504,
            SAMPLED_AT_MS,
        )))
        .unwrap(),
        Some(107_374_182_400),
    )
    .expect("a validated sample always maps to a disk object");
    assert_eq!(disk.total_bytes, 105_089_261_568);
    assert_eq!(disk.used_bytes, 15_459_790_848);
    assert_eq!(disk.used_percent, 14.7);
    assert_eq!(disk.available_bytes, 89_612_693_504);
    assert_eq!(disk.provisioned_bytes, Some(107_374_182_400));
    assert_eq!(disk.source, WorkspaceDiskSource::Volume);
    assert_eq!(disk.sampled_at.timestamp_millis(), SAMPLED_AT_MS);
}

#[test]
fn a_host_filesystem_sample_maps_all_three_numbers_and_has_no_quota() {
    let usage = WorkspaceFilesystemUsage {
        total_bytes: 3_900_000_000_000,
        used_bytes: 23_456_789_012,
        available_bytes: 290_000_000_000,
        sampled_at: Utc::now(),
    };
    let disk = host_disk(&usage).expect("a consistent sample maps to a disk object");
    assert_eq!(disk.total_bytes, 3_900_000_000_000);
    assert_eq!(disk.used_bytes, 23_456_789_012);
    assert_eq!(disk.used_percent, 0.6);
    assert_eq!(disk.available_bytes, 290_000_000_000);
    assert_eq!(
        disk.provisioned_bytes, None,
        "Compose has no quota, so there is no provisioned size"
    );
    assert_eq!(disk.source, WorkspaceDiskSource::HostFilesystem);
    assert_eq!(disk.sampled_at, usage.sampled_at);

    // 三个数不合理时整组不用，和 agent 的样本同一条规则。
    let unallocated = usage.total_bytes - usage.used_bytes;
    for (bad, because) in [
        (
            WorkspaceFilesystemUsage {
                total_bytes: 0,
                ..usage
            },
            "zero total",
        ),
        (
            WorkspaceFilesystemUsage {
                used_bytes: usage.total_bytes + 1,
                ..usage
            },
            "used above total",
        ),
        (
            WorkspaceFilesystemUsage {
                available_bytes: unallocated + 1,
                ..usage
            },
            "available above total minus used",
        ),
    ] {
        assert_eq!(host_disk(&bad), None, "{because}");
    }
}

#[test]
fn a_sample_with_zero_total_has_no_disk_object_instead_of_a_default_percentage() {
    // 校验过的样本不会长这样；但这个结构体的字段是公开的，映射这一步不能靠
    // "反正校验过" 来用一个默认的比例。
    let bogus = ValidatedSample {
        total_bytes: 0,
        used_bytes: 0,
        available_bytes: 0,
        sampled_at: Utc::now(),
    };
    assert_eq!(volume_disk(bogus, Some(100)), None);
}

// ---- K8s 分支 ----

#[tokio::test]
async fn on_kubernetes_the_sample_is_the_source_and_provisioned_is_only_read_with_a_sample() {
    let (runtime, probes) = runtime(
        Ok(Some(107_374_182_400)),
        Ok(None),
        WorkspaceLayoutHint::Unknown,
    );
    let computer = ServiceType::ComputerAgentRunner;

    // 没有样本：不读申请空间——否则等于为一个不存在的样本去查 PVC。
    assert_eq!(
        observe_in(
            DeploymentForm::Kubernetes,
            &request(&runtime, &computer),
            None
        )
        .await,
        None
    );
    assert_eq!(probes.provisioned_reads.load(Ordering::SeqCst), 0);

    // 样本没通过校验：同样不读。
    assert_eq!(
        observe_in(
            DeploymentForm::Kubernetes,
            &request(&runtime, &computer),
            Some(&sample(100, 101, 0, SAMPLED_AT_MS)),
        )
        .await,
        None
    );
    assert_eq!(probes.provisioned_reads.load(Ordering::SeqCst), 0);

    // 样本有效：读一次申请空间，组装出完整的 disk。
    let disk = observe_in(
        DeploymentForm::Kubernetes,
        &request(&runtime, &computer),
        Some(&sample(100, 40, 58, SAMPLED_AT_MS)),
    )
    .await
    .expect("a valid sample yields a disk object");
    assert_eq!(disk.total_bytes, 100);
    assert_eq!(disk.provisioned_bytes, Some(107_374_182_400));
    assert_eq!(probes.provisioned_reads.load(Ordering::SeqCst), 1);
    assert_eq!(
        probes.host_reads.load(Ordering::SeqCst),
        0,
        "K8s never reads the host filesystem sample"
    );
}

#[tokio::test]
async fn a_failed_provisioned_lookup_leaves_the_sample_untouched() {
    let (runtime, _) = runtime(
        Err("api server unavailable"),
        Ok(None),
        WorkspaceLayoutHint::Unknown,
    );
    let disk = observe_in(
        DeploymentForm::Kubernetes,
        &request(&runtime, &ServiceType::ComputerNormalProject),
        Some(&sample(100, 40, 58, SAMPLED_AT_MS)),
    )
    .await
    .expect("the sample itself is still valid");
    assert_eq!(disk.total_bytes, 100);
    assert_eq!(disk.used_bytes, 40);
    assert_eq!(disk.provisioned_bytes, None);
}

#[tokio::test]
async fn a_missing_sample_never_falls_back_to_the_host_filesystem_on_kubernetes() {
    let (runtime, probes) = runtime(
        Ok(None),
        Ok(Some(WorkspaceFilesystemUsage {
            total_bytes: 10,
            used_bytes: 1,
            available_bytes: 5,
            sampled_at: Utc::now(),
        })),
        WorkspaceLayoutHint::KnownPerAgent,
    );
    assert_eq!(
        observe_in(
            DeploymentForm::Kubernetes,
            &request(&runtime, &ServiceType::ComputerAgentRunner),
            None,
        )
        .await,
        None,
        "a K8s agent without a sample means unavailable, not 'read the host filesystem instead'"
    );
    assert_eq!(probes.host_reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_volume_that_outgrew_its_cached_provisioned_size_is_still_shown_in_full() {
    // 卷从 100Gi 扩到 150Gi 之后，申请空间的缓存要等下一次刷新才跟上。这段时间
    // 样本里的总量比缓存的申请空间大，这是正常的：申请空间只展示，不拿来拦样本。
    let (runtime, _) = runtime(Ok(Some(100)), Ok(None), WorkspaceLayoutHint::Unknown);
    let grown = sample(150, 40, 108, SAMPLED_AT_MS);
    let disk = observe_in(
        DeploymentForm::Kubernetes,
        &request(&runtime, &ServiceType::ComputerAgentRunner),
        Some(&grown),
    )
    .await
    .expect("a sample larger than the cached quota is still a valid sample");
    assert_eq!(disk.total_bytes, 150);
    assert_eq!(disk.used_bytes, 40);
    assert_eq!(disk.available_bytes, 108);
    assert_eq!(
        disk.provisioned_bytes,
        Some(100),
        "shown as cached, not used for math"
    );
}

// ---- Docker 分支 ----

#[tokio::test]
async fn on_docker_the_cached_host_filesystem_sample_is_the_only_source() {
    let usage = WorkspaceFilesystemUsage {
        total_bytes: 2_000_000,
        used_bytes: 4096,
        available_bytes: 1_000_000,
        sampled_at: Utc::now(),
    };
    let (runtime, probes) = runtime(
        Ok(Some(107_374_182_400)),
        Ok(Some(usage)),
        WorkspaceLayoutHint::Unknown,
    );
    let computer = ServiceType::ComputerAgentRunner;

    let disk = observe_in(DeploymentForm::Docker, &request(&runtime, &computer), None)
        .await
        .expect("a cached sample yields a disk object");
    assert_eq!(disk.source, WorkspaceDiskSource::HostFilesystem);
    assert_eq!(disk.total_bytes, 2_000_000);
    assert_eq!(disk.used_bytes, 4096);
    assert_eq!(disk.available_bytes, 1_000_000);
    assert_eq!(
        disk.provisioned_bytes, None,
        "Compose has no quota, and the PVC lookup must not even run"
    );
    assert_eq!(probes.provisioned_reads.load(Ordering::SeqCst), 0);

    // 即使有人传进来了 agent 样本，Docker 形态也不看它：宿主机文件系统的统计
    // 才是这里的数据源。
    let disk = observe_in(
        DeploymentForm::Docker,
        &request(&runtime, &computer),
        Some(&sample(100, 40, 58, SAMPLED_AT_MS)),
    )
    .await
    .unwrap();
    assert_eq!(disk.source, WorkspaceDiskSource::HostFilesystem);
    assert_eq!(disk.total_bytes, 2_000_000);
}

/// Compose 下按 pod_id 定位的共享容器解析不到它的目录：不统计，也不去读。K8s 上
/// 它有自己的 PVC，照常读。
#[tokio::test]
async fn a_shared_container_is_only_measured_on_kubernetes() {
    let usage = WorkspaceFilesystemUsage {
        total_bytes: 2_000_000,
        used_bytes: 4096,
        available_bytes: 1_000_000,
        sampled_at: Utc::now(),
    };
    let (runtime, probes) = runtime(
        Ok(Some(107_374_182_400)),
        Ok(Some(usage)),
        WorkspaceLayoutHint::Unknown,
    );
    let computer = ServiceType::ComputerAgentRunner;

    assert_eq!(
        observe_in(
            DeploymentForm::Docker,
            &shared_request(&runtime, &computer),
            None
        )
        .await,
        None
    );
    assert_eq!(
        probes.host_reads.load(Ordering::SeqCst),
        0,
        "Docker must not sample a directory named after the pod_id"
    );
    assert_eq!(probes.provisioned_reads.load(Ordering::SeqCst), 0);

    let disk = observe_in(
        DeploymentForm::Kubernetes,
        &shared_request(&runtime, &computer),
        Some(&sample(100, 40, 58, SAMPLED_AT_MS)),
    )
    .await
    .expect("on Kubernetes the shared container has its own PVC and its own sample");
    assert_eq!(disk.provisioned_bytes, Some(107_374_182_400));
}

#[tokio::test]
async fn a_cold_or_failed_host_sample_is_an_absent_value() {
    let (cold, _) = runtime(Ok(None), Ok(None), WorkspaceLayoutHint::Unknown);
    assert_eq!(
        observe_in(
            DeploymentForm::Docker,
            &request(&cold, &ServiceType::ComputerAgentRunner),
            None,
        )
        .await,
        None
    );

    let (failing, _) = runtime(
        Ok(None),
        Err("read the filesystem of /w/u_1: input/output error"),
        WorkspaceLayoutHint::KnownPerAgent,
    );
    assert_eq!(
        observe_in(
            DeploymentForm::Docker,
            &request(&failing, &ServiceType::ComputerAgentRunner),
            None,
        )
        .await,
        None,
        "a failed sample degrades the field, it does not fail the resource endpoint"
    );
}

// ---- 范围 ----

#[tokio::test]
async fn other_container_families_touch_nothing() {
    let (runtime, probes) = runtime(Ok(Some(1)), Ok(None), WorkspaceLayoutHint::KnownPerAgent);
    for (form, outside) in [
        (DeploymentForm::Kubernetes, ServiceType::WebAgentRunner),
        (DeploymentForm::Kubernetes, ServiceType::UserappBuilder),
        (DeploymentForm::Docker, ServiceType::WebAgentRunner),
        (DeploymentForm::Docker, ServiceType::Userapp),
    ] {
        assert_eq!(
            observe_in(
                form,
                &request(&runtime, &outside),
                Some(&sample(100, 40, 58, SAMPLED_AT_MS))
            )
            .await,
            None,
            "{form:?} {outside}"
        );
    }
    assert_eq!(probes.provisioned_reads.load(Ordering::SeqCst), 0);
    assert_eq!(probes.host_reads.load(Ordering::SeqCst), 0);
}

// ---- 提示去重 ----

#[test]
fn an_unavailable_container_is_reported_once_per_window() {
    let reports = UnavailableReports::new(Duration::from_millis(150));
    assert!(reports.first_time("pod-a"), "first sighting");
    assert!(!reports.first_time("pod-a"), "still the same container");
    assert!(
        reports.first_time("pod-b"),
        "another container is reported on its own"
    );
}

#[tokio::test]
async fn a_container_nobody_asks_about_again_is_treated_as_new_after_the_window() {
    let reports = UnavailableReports::new(Duration::from_millis(80));
    assert!(reports.first_time("pod-a"));
    // 窗口按最后一次访问续期。
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(!reports.first_time("pod-a"));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        reports.first_time("pod-a"),
        "the entry expired: the next sighting starts a new window"
    );
}

#[test]
fn only_a_user_known_to_be_on_a_per_agent_volume_is_worth_a_hint() {
    // 共享卷用户本来就没有样本；缓存里没有布局时也不知道该不该有。这两种都不提示。
    assert!(should_report_unavailable(
        WorkspaceLayoutHint::KnownPerAgent
    ));
    assert!(!should_report_unavailable(WorkspaceLayoutHint::KnownShared));
    assert!(!should_report_unavailable(WorkspaceLayoutHint::Unknown));
}

#[cfg(not(feature = "kubernetes"))]
#[test]
fn without_the_kubernetes_feature_the_form_is_docker() {
    // Docker 构建的镜像即使被配成 K8s 运行时，也没有 K8s 的分支可走。
    assert_eq!(deployment_form(), DeploymentForm::Docker);
}

#[cfg(feature = "kubernetes")]
struct LogWriter(Arc<Mutex<Vec<u8>>>);

#[cfg(feature = "kubernetes")]
impl std::io::Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 资源流每 2 秒问一次形态。形态在一个进程里不会变，问多少次都只该判定一次：
/// 判定要读环境变量，运行时选择每读一次都打一行日志。
#[cfg(feature = "kubernetes")]
#[test]
fn the_deployment_form_is_detected_once_no_matter_how_often_it_is_asked() {
    let first = deployment_form();

    let buffer = Arc::new(Mutex::new(Vec::new()));
    let writer = Arc::clone(&buffer);
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .without_time()
        .with_writer(move || LogWriter(Arc::clone(&writer)))
        .finish();
    let logs = tracing::subscriber::with_default(subscriber, || {
        for _ in 0..64 {
            assert_eq!(deployment_form(), first);
        }
        String::from_utf8(buffer.lock().unwrap().clone()).unwrap()
    });
    assert!(
        !logs.contains("[RUNTIME]"),
        "asking for the form must not log: {logs}"
    );
}
