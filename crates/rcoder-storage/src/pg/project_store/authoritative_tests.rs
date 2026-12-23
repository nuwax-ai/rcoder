//! Real PG retirement and admission timing regressions; no background sync runs.
use super::*;
use crate::pg::project_store::{
    authoritative::{AuthoritativeVerificationRequired, GateAuthority},
    repo::ContainerRow,
};
use shared_types::persistence::PersistenceWriteOutcome;

struct Fixture {
    first: PgStore,
    peer: PgStore,
    id: String,
    old_session: String,
    original: ContainerBasicInfo,
    replacement: ContainerBasicInfo,
}

async fn fixture() -> Option<Fixture> {
    let dsn = test_dsn().await?;
    let id = format!("authority-review-{}", uuid_suffix());
    let old_session = format!("authority-old-session-{id}");
    let mut original = container_for(&id);
    original.workload_uid = Some(format!("old-workload-{id}"));
    let mut replacement = original.clone();
    replacement.container_id = format!("new-physical-{id}");
    replacement.workload_uid = Some(format!("new-workload-{id}"));
    let first = PgStore::connect(&pg_config(&dsn), "test-ns".into(), "cluster.local".into())
        .await
        .unwrap();
    first
        .insert_with_session_durable(
            id.clone(),
            info_for(&id, Some(original.clone())),
            &old_session,
        )
        .await
        .unwrap();
    assert!(first.wait_drained(Duration::from_secs(5)).await);
    let peer = PgStore::connect(
        &PostgresConfig {
            max_connections: Some(1),
            min_connections: Some(1),
            // 钉住 600ms：权威读超时测试断言"exceeded the durable deadline"，
            // 需权威读在 2s 外层内因 durable deadline 超时返回，与运行期默认值解耦。
            durable_commit_timeout_ms: Some(600),
            ..pg_config(&dsn)
        },
        "test-ns".into(),
        "cluster.local".into(),
    )
    .await
    .unwrap();
    Some(Fixture {
        first,
        peer,
        id,
        old_session,
        original,
        replacement,
    })
}

impl Fixture {
    async fn delete_original(&self) {
        assert_eq!(
            self.first
                .delete_container_with_projects_durable(&self.original.container_id)
                .await,
            (true, 1)
        );
        assert!(self.first.wait_drained(Duration::from_secs(5)).await);
    }

    async fn finish(self) {
        assert!(
            self.peer
                .writer()
                .flush_and_stop(Duration::from_secs(5))
                .await
        );
        assert!(
            self.first
                .writer()
                .flush_and_stop(Duration::from_secs(5))
                .await
        );
    }
}

#[tokio::test]
async fn retired_captured_registration_creates_fresh_identity_without_old_sessions() {
    let Some(f) = fixture().await else { return };
    let mut request = (*f.peer.get(&f.id).unwrap()).clone();
    let old_generation = request.persistence_identity().generation.clone();
    assert!(request.sessions().contains(&f.old_session));
    request.set_container(Some(f.replacement.clone()));
    request.set_request_id(Some("fresh-request-after-peer-retirement".into()));
    f.delete_original().await;
    assert_eq!(
        f.peer
            .insert_project_registration_durable(f.id.clone(), Arc::new(request))
            .await
            .unwrap(),
        PersistenceWriteOutcome::Committed
    );
    let admitted = f.peer.get(&f.id).unwrap();
    assert_ne!(admitted.persistence_identity().generation, old_generation);
    assert_eq!(
        admitted.container_info().unwrap().container_id,
        f.replacement.container_id
    );
    assert_eq!(
        admitted.request_id(),
        Some("fresh-request-after-peer-retirement")
    );
    assert!(admitted.sessions().is_empty());
    assert!(f.peer.get_by_session_id(&f.old_session).is_none());
    let persisted = f
        .peer
        .refresh_project_registration(&f.id)
        .await
        .unwrap()
        .unwrap();
    assert!(persisted.sessions().is_empty());
    assert_eq!(
        persisted.container_info().unwrap().container_id,
        f.replacement.container_id
    );
    f.finish().await;
}

#[tokio::test]
async fn retired_captured_session_registration_keeps_only_the_new_session() {
    let Some(f) = fixture().await else { return };
    let mut request = (*f.peer.get(&f.id).unwrap()).clone();
    request.set_container(Some(f.replacement.clone()));
    f.delete_original().await;
    let new_session = format!("new-session-{}", f.id);
    f.peer
        .insert_with_session_durable(f.id.clone(), Arc::new(request), &new_session)
        .await
        .unwrap();
    assert!(f.peer.wait_drained(Duration::from_secs(5)).await);
    let persisted = f
        .peer
        .refresh_project_registration(&f.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(persisted.sessions().len(), 1);
    assert!(persisted.sessions().contains(&new_session));
    assert!(f.peer.get_by_session_id(&f.old_session).is_none());
    f.finish().await;
}

#[tokio::test]
async fn authoritative_snapshot_cannot_retire_a_newer_local_registration() {
    let Some(f) = fixture().await else { return };
    f.delete_original().await;
    let read = f
        .peer
        .read_authoritative_container_binding(
            &f.original.container_name,
            &f.id,
            tokio::time::Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();
    // A local admission advances the exact cursor after the read. Its own SQL
    // outcome must settle it; the older read cannot clear this new intent.
    f.peer
        .insert(f.id.clone(), info_for(&f.id, Some(f.original.clone())))
        .unwrap();
    let current = f.peer.get(&f.id).unwrap();
    {
        let mut registration = f.peer.registration.lock().unwrap();
        let error = f
            .peer
            .prepare_authoritative_info(
                info_for(&f.id, Some(f.replacement.clone())),
                &mut registration,
                &GateAuthority::Snapshot(Box::new(read)),
            )
            .err()
            .unwrap();
        assert!(
            error
                .downcast_ref::<AuthoritativeVerificationRequired>()
                .is_some()
        );
        assert!(Arc::ptr_eq(&current, &f.peer.get(&f.id).unwrap()));
    }
    f.finish().await;
}

#[tokio::test]
async fn authoritative_lookup_respects_the_registration_deadline() {
    let Some(f) = fixture().await else { return };
    f.delete_original().await;
    let database = f.peer.database.clone();
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, waiting) = tokio::sync::oneshot::channel();
    let held = tokio::spawn(async move {
        database
            .execute(move |mut db| async move {
                let mut tx = db.transaction().await?;
                toasty::sql::query("SELECT 1").exec(&mut tx).await?;
                started.send(()).unwrap();
                waiting.await.unwrap();
                tx.rollback().await?;
                Ok(())
            })
            .await
            .unwrap();
    });
    ready.await.unwrap();
    let before = f.peer.get(&f.id).unwrap();
    let attempt = tokio::time::timeout(
        Duration::from_secs(2),
        f.peer.insert_project_registration_durable(
            f.id.clone(),
            info_for(&f.id, Some(f.replacement.clone())),
        ),
    )
    .await;
    // Release before asserting so a failed test also drains the real DB owner.
    release.send(()).unwrap();
    held.await.unwrap();
    let error = attempt
        .expect("lookup must be covered by the durable deadline")
        .unwrap_err();
    assert!(
        error.to_string().contains("exceeded the durable deadline"),
        "{error:#}"
    );
    assert!(Arc::ptr_eq(&before, &f.peer.get(&f.id).unwrap()));
    f.finish().await;
}

#[tokio::test]
async fn peer_rebuilt_successor_is_visible_to_the_deleting_replica_without_sync() {
    // Three original entrances: read, captured same-project registration, and
    // a fresh project sharing the already rebuilt runtime. No sync is started.
    for entrance in 0..3 {
        let Some(f) = fixture().await else { return };
        let mut captured = (*f.first.get(&f.id).unwrap()).clone();
        captured.set_container(Some(f.replacement.clone()));
        f.delete_original().await;
        assert_eq!(
            f.peer
                .insert_project_registration_durable(
                    f.id.clone(),
                    info_for(&f.id, Some(f.replacement.clone()))
                )
                .await
                .unwrap(),
            PersistenceWriteOutcome::Committed
        );
        let peer_generation = f
            .peer
            .get(&f.id)
            .unwrap()
            .persistence_identity()
            .generation
            .clone();
        let requested = match entrance {
            0 => f.id.clone(),
            1 => {
                assert_eq!(
                    f.first
                        .insert_project_registration_durable(f.id.clone(), Arc::new(captured))
                        .await
                        .unwrap(),
                    PersistenceWriteOutcome::Committed
                );
                f.id.clone()
            }
            2 => {
                let id = format!("fresh-shared-{}", f.id);
                assert_eq!(
                    f.first
                        .insert_project_registration_durable(
                            id.clone(),
                            info_for(&id, Some(f.replacement.clone()))
                        )
                        .await
                        .unwrap(),
                    PersistenceWriteOutcome::Committed
                );
                id
            }
            _ => unreachable!(),
        };
        let persisted = f
            .first
            .refresh_project_registration(&requested)
            .await
            .unwrap()
            .expect("the real successor must be readable immediately");
        assert_eq!(
            persisted.container_info().unwrap().container_id,
            f.replacement.container_id
        );
        assert_eq!(
            persisted.container_info().unwrap().workload_uid,
            f.replacement.workload_uid
        );
        assert!(persisted.sessions().is_empty());
        assert!(f.first.get_by_session_id(&f.old_session).is_none());
        if requested == f.id {
            assert_eq!(persisted.persistence_identity().generation, peer_generation);
        }
        f.finish().await;
    }
}

/// 2026-12-23 事故复现：本副本闲置退休时容器游标被 prune，peer 随后用同一台
/// 物理新容器登记了自己的项目，跨副本同步还没到。本副本再登记一个共享该
/// 物理容器的新项目，应沿用权威行代次提交，而不是新起代次被换代 CAS 拒绝。
#[tokio::test]
async fn missing_local_cursor_after_prune_adopts_peer_rebuilt_same_physical_container() {
    let Some(f) = fixture().await else { return };
    f.delete_original().await;
    f.first
        .container_registration
        .lock()
        .unwrap()
        .remove(&f.original.container_name);
    // Peer 副本先登记重建后的物理容器（生产里是唤醒路径的 internal-wake 项目）。
    assert_eq!(
        f.peer
            .insert_project_registration_durable(
                f.id.clone(),
                info_for(&f.id, Some(f.replacement.clone())),
            )
            .await
            .unwrap(),
        PersistenceWriteOutcome::Committed
    );
    // 本副本从未见过新游标（无同步）：无游标的新项目也必须靠权威行提交。
    let fresh = format!("fresh-after-prune-{}", f.id);
    assert_eq!(
        f.first
            .insert_project_registration_durable(
                fresh.clone(),
                info_for(&fresh, Some(f.replacement.clone())),
            )
            .await
            .unwrap(),
        PersistenceWriteOutcome::Committed
    );
    let persisted = f
        .first
        .refresh_project_registration(&fresh)
        .await
        .unwrap()
        .expect("fresh registration must be visible");
    assert_eq!(
        persisted.container_info().unwrap().container_id,
        f.replacement.container_id
    );
    assert_eq!(
        persisted.container_info().unwrap().workload_uid,
        f.replacement.workload_uid
    );
    f.finish().await;
}

/// 无游标时只沿用「同一台物理容器」的权威行；权威行是别的物理容器时不得放行。
#[tokio::test]
async fn missing_local_cursor_does_not_adopt_a_different_physical_container() {
    let Some(f) = fixture().await else { return };
    f.delete_original().await;
    f.first
        .container_registration
        .lock()
        .unwrap()
        .remove(&f.original.container_name);
    let mut other = f.replacement.clone();
    other.container_id = format!("other-pod-{}", f.id);
    other.workload_uid = Some(format!("other-workload-{}", f.id));
    assert_eq!(
        f.peer
            .insert_project_registration_durable(f.id.clone(), info_for(&f.id, Some(other.clone())))
            .await
            .unwrap(),
        PersistenceWriteOutcome::Committed
    );
    let fresh = format!("fresh-wrong-physical-{}", f.id);
    let outcome = f
        .first
        .insert_project_registration_durable(
            fresh.clone(),
            info_for(&fresh, Some(f.replacement.clone())),
        )
        .await
        .unwrap();
    assert_eq!(outcome, PersistenceWriteOutcome::Superseded);
    assert!(f.first.get(&fresh).is_none());
    let persisted = f
        .peer
        .refresh_project_registration(&f.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        persisted.container_info().unwrap().container_id,
        other.container_id
    );
    f.finish().await;
}

/// P1 反例：同一 StatefulSet 的迟到旧 Pod 观察（workload UID 相同、旧 Pod 从未
/// 登记故无墓碑）在缺游标时不得借用 peer 已登记的新 Pod 行做换代前驱。
#[tokio::test]
async fn missing_local_cursor_late_older_pod_cannot_replace_peer_registered_pod() {
    let Some(f) = fixture().await else { return };
    f.delete_original().await;
    f.first
        .container_registration
        .lock()
        .unwrap()
        .remove(&f.original.container_name);

    // 同一 StatefulSet（同一 workload UID）的旧 Pod P1（从未登记、无墓碑）与新 Pod P2。
    let mut old_pod = f.original.clone();
    old_pod.container_id = format!("late-old-pod-{}", f.id);
    old_pod.workload_uid = Some(format!("sts-{}", f.id));
    let mut new_pod = old_pod.clone();
    new_pod.container_id = format!("new-pod-{}", f.id);

    let peer_project = format!("peer-new-pod-{}", f.id);
    assert_eq!(
        f.peer
            .insert_project_registration_durable(
                peer_project.clone(),
                info_for(&peer_project, Some(new_pod.clone())),
            )
            .await
            .unwrap(),
        PersistenceWriteOutcome::Committed
    );
    // 缺游标的副本拿着旧 Pod 观察来注册：必须被拒，不得把 P2 换回 P1。
    let stale = format!("late-old-pod-project-{}", f.id);
    assert_eq!(
        f.first
            .insert_project_registration_durable(
                stale.clone(),
                info_for(&stale, Some(old_pod.clone())),
            )
            .await
            .unwrap(),
        PersistenceWriteOutcome::Superseded
    );
    assert!(f.first.get(&stale).is_none());
    // P2 的登记与关联项目都保留。
    let persisted = f
        .peer
        .refresh_project_registration(&peer_project)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        persisted.container_info().unwrap().container_id,
        new_pod.container_id
    );
    // P2 未被立墓碑，仍可继续被登记。
    let another = format!("after-p2-{}", f.id);
    assert_eq!(
        f.peer
            .insert_project_registration_durable(
                another.clone(),
                info_for(&another, Some(new_pod.clone())),
            )
            .await
            .unwrap(),
        PersistenceWriteOutcome::Committed
    );
    f.finish().await;
}

/// 方案二兜底：失败尝试留下的错代次游标（同物理、generation 不是 DB 行）
/// 注册会被拒；按权威行刷新只认同一物理容器，刷新后的游标让重试成功。
#[tokio::test]
async fn stale_same_physical_cursor_is_refreshed_from_authoritative_row() {
    let Some(f) = fixture().await else { return };
    f.delete_original().await;
    f.first
        .container_registration
        .lock()
        .unwrap()
        .remove(&f.original.container_name);
    assert_eq!(
        f.peer
            .insert_project_registration_durable(
                f.id.clone(),
                info_for(&f.id, Some(f.replacement.clone())),
            )
            .await
            .unwrap(),
        PersistenceWriteOutcome::Committed
    );
    f.first.container_registration.lock().unwrap().insert(
        f.original.container_name.clone(),
        shared_types::persistence::ContainerPersistenceIdentity {
            generation: format!("stale-generation-{}", f.id),
            revision: 1,
            physical_uid: Some(f.replacement.container_id.clone()),
            predecessor: None,
            predecessor_revision: None,
        },
    );
    let failed = format!("stale-cursor-project-{}", f.id);
    assert_eq!(
        f.first
            .insert_project_registration_durable(
                failed.clone(),
                info_for(&failed, Some(f.replacement.clone())),
            )
            .await
            .unwrap(),
        PersistenceWriteOutcome::Superseded
    );
    let mut other = f.replacement.clone();
    other.container_id = format!("other-pod-{}", f.id);
    assert!(
        !f.first
            .refresh_container_registration_authoritative(
                &f.original.container_name,
                &other,
                &shared_types::ServiceType::WebAgentRunner,
            )
            .await
            .unwrap()
    );
    assert!(
        f.first
            .refresh_container_registration_authoritative(
                &f.original.container_name,
                &f.replacement,
                &shared_types::ServiceType::WebAgentRunner,
            )
            .await
            .unwrap()
    );
    assert!(
        f.first.get(&failed).is_none(),
        "a rejected fresh projection must not linger in the local mirror"
    );
    let retry = format!("retry-after-refresh-{}", f.id);
    assert_eq!(
        f.first
            .insert_project_registration_durable(
                retry.clone(),
                info_for(&retry, Some(f.replacement.clone())),
            )
            .await
            .unwrap(),
        PersistenceWriteOutcome::Committed
    );
    f.finish().await;
}

fn identity_row(
    name: &str,
    logical: &str,
    physical: Option<&str>,
    workload: Option<&str>,
    service_type: &str,
) -> ContainerRow {
    ContainerRow {
        container_name: name.to_owned(),
        container_generation: format!("generation-{logical}"),
        row_revision: 3,
        container_id: physical.map(str::to_owned),
        workload_uid: workload.map(str::to_owned),
        logical_id: logical.to_owned(),
        service_type: service_type.to_owned(),
        container_ip: "10.42.0.9".into(),
        internal_port: 50051,
        external_port: 0,
        status: "running".into(),
        service_url: format!("http://{name}"),
        created_at: chrono::Utc::now(),
    }
}

fn observed_container(
    name: &str,
    logical: &str,
    physical: &str,
    workload: Option<&str>,
) -> ContainerBasicInfo {
    ContainerBasicInfo {
        container_id: physical.to_owned(),
        container_name: name.to_owned(),
        container_ip: "10.42.0.9".into(),
        internal_port: 50051,
        external_port: 0,
        project_id: logical.to_owned(),
        status: "running".into(),
        created_at: chrono::Utc::now(),
        service_url: format!("http://{name}"),
        workload_uid: workload.map(str::to_owned),
    }
}

/// 缺游标时复用权威行的判定逐项钉死：任一字段指向另一台物理实例（或另一
/// 个 owner、另一个容器族、未知的类型）都必须拒绝，只有整台实例一致才放行。
#[test]
fn row_identity_requires_every_field_of_the_same_physical_instance() {
    use crate::pg::project_store::authoritative::row_matches_observed_identity;
    use shared_types::ServiceType;
    type Row = ContainerRow;
    let (name, logical, physical, workload) = ("computer-u1", "u1", "pod-1", "sts-uid");
    let row = identity_row(
        name,
        logical,
        Some(physical),
        Some(workload),
        "computer-agent-runner",
    );
    let observed = observed_container(name, logical, physical, Some(workload));
    assert!(row_matches_observed_identity(
        &row,
        name,
        &observed,
        Some(ServiceType::ComputerAgentRunner)
    ));
    // 常规项目与 Computer 沙箱共享同一台容器，族内类型字面不同也算同一实例。
    assert!(row_matches_observed_identity(
        &row,
        name,
        &observed,
        Some(ServiceType::ComputerNormalProject)
    ));
    // Docker 族没有 workload UID：双方都缺才是同一实例。
    let docker_row = identity_row("web-u1", logical, Some("cid-1"), None, "web-agent-runner");
    let docker_observed = observed_container("web-u1", logical, "cid-1", None);
    assert!(row_matches_observed_identity(
        &docker_row,
        "web-u1",
        &docker_observed,
        Some(ServiceType::WebAgentRunner)
    ));

    let refused: Vec<(&str, Row, ContainerBasicInfo, &str, Option<ServiceType>)> = vec![
        (
            "service type is unknown",
            row.clone(),
            observed.clone(),
            name,
            None,
        ),
        (
            "row service type is unparsable",
            identity_row(
                name,
                logical,
                Some(physical),
                Some(workload),
                "not-a-service-type",
            ),
            observed.clone(),
            name,
            Some(ServiceType::ComputerAgentRunner),
        ),
        (
            "row belongs to another container family",
            identity_row(
                name,
                logical,
                Some(physical),
                Some(workload),
                "user-app-builder",
            ),
            observed.clone(),
            name,
            Some(ServiceType::ComputerAgentRunner),
        ),
        (
            "observed physical id is empty",
            row.clone(),
            observed_container(name, logical, "", Some(workload)),
            name,
            Some(ServiceType::ComputerAgentRunner),
        ),
        (
            "both sides carry an empty physical id",
            identity_row(
                name,
                logical,
                Some(""),
                Some(workload),
                "computer-agent-runner",
            ),
            observed_container(name, logical, "", Some(workload)),
            name,
            Some(ServiceType::ComputerAgentRunner),
        ),
        (
            "row has no physical id",
            identity_row(name, logical, None, Some(workload), "computer-agent-runner"),
            observed.clone(),
            name,
            Some(ServiceType::ComputerAgentRunner),
        ),
        (
            "observation is another pod",
            row.clone(),
            observed_container(name, logical, "pod-2", Some(workload)),
            name,
            Some(ServiceType::ComputerAgentRunner),
        ),
        (
            "row is registered under another name",
            identity_row(
                "computer-other",
                logical,
                Some(physical),
                Some(workload),
                "computer-agent-runner",
            ),
            observed.clone(),
            name,
            Some(ServiceType::ComputerAgentRunner),
        ),
        (
            "observation carries another container name",
            row.clone(),
            observed_container("computer-other", logical, physical, Some(workload)),
            name,
            Some(ServiceType::ComputerAgentRunner),
        ),
        (
            "queried under another name",
            row.clone(),
            observed.clone(),
            "computer-other",
            Some(ServiceType::ComputerAgentRunner),
        ),
        (
            "row has another logical owner",
            identity_row(
                name,
                "u2",
                Some(physical),
                Some(workload),
                "computer-agent-runner",
            ),
            observed.clone(),
            name,
            Some(ServiceType::ComputerAgentRunner),
        ),
        (
            "row has another workload",
            identity_row(
                name,
                logical,
                Some(physical),
                Some("other-sts-uid"),
                "computer-agent-runner",
            ),
            observed.clone(),
            name,
            Some(ServiceType::ComputerAgentRunner),
        ),
        (
            "row lost its workload",
            identity_row(name, logical, Some(physical), None, "computer-agent-runner"),
            observed.clone(),
            name,
            Some(ServiceType::ComputerAgentRunner),
        ),
        (
            "observation lost its workload",
            row.clone(),
            observed_container(name, logical, physical, None),
            name,
            Some(ServiceType::ComputerAgentRunner),
        ),
    ];
    for (label, row, observed, name, service_type) in refused {
        assert!(
            !row_matches_observed_identity(&row, name, &observed, service_type),
            "{label} must not borrow the authoritative row"
        );
    }
}
