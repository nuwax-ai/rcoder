//! A known CAS rejection must not poison the next undispatched fresh request.
use super::cross_replica_existing_session::{
    hold_store_connection, single_connection_peer, single_connection_peer_with_budget,
};
use super::*;

#[tokio::test]
async fn superseded_container_intent_preserves_a_newer_intent_and_both_fresh_projects_recover() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let suffix = test_support::uuid_suffix();
    let a = format!("rejected-cursor-a-{suffix}");
    let b = format!("rejected-cursor-b-{suffix}");
    let owner = format!("rejected-cursor-owner-{suffix}");
    let physical = basic(&owner);
    let first = store(&dsn).await;
    first
        .insert_with_session_durable(
            a.clone(),
            project(&a, &owner, &physical),
            &format!("a-original-{suffix}"),
        )
        .await
        .unwrap();
    first
        .insert_with_session_durable(
            b.clone(),
            project(&b, &owner, &physical),
            &format!("b-original-{suffix}"),
        )
        .await
        .unwrap();
    let peer = single_connection_peer(&dsn).await;
    let key = crate::adapter::container_entry_key(&peer.get(&a).unwrap());
    let canonical = peer.container_registration.lock().unwrap()[&key].clone();
    let frame = first
        .capture_project_stop_registration(&a)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        first
            .clear_sessions_if_current_durable(&frame)
            .await
            .unwrap(),
        PersistenceWriteOutcome::Committed
    );
    let (release, held) = hold_store_connection(&peer).await;
    let mut request_a = (*peer.get(&a).unwrap()).clone();
    request_a.set_request_id(Some("rejected-a".into()));
    let mut append_a =
        Box::pin(peer.insert_project_registration_durable(a.clone(), Arc::new(request_a)));
    assert!(futures::poll!(append_a.as_mut()).is_pending());
    let mut request_b = (*peer.get(&b).unwrap()).clone();
    request_b.set_request_id(Some("rejected-b".into()));
    let mut append_b =
        Box::pin(peer.insert_project_registration_durable(b.clone(), Arc::new(request_b)));
    assert!(futures::poll!(append_b.as_mut()).is_pending());
    let newer = peer.container_registration.lock().unwrap()[&key].clone();
    assert_eq!(newer.revision, canonical.revision + 2);
    release.send(()).unwrap();
    held.await.unwrap();
    assert_eq!(append_a.await.unwrap(), PersistenceWriteOutcome::Superseded);
    assert_eq!(
        peer.container_registration.lock().unwrap()[&key],
        newer,
        "A's rejection must not roll back B's still-unconfirmed newer cursor"
    );
    assert_eq!(append_b.await.unwrap(), PersistenceWriteOutcome::Superseded);
    assert_eq!(
        peer.container_registration.lock().unwrap()[&key],
        canonical,
        "B's confirmed rejection must restore SQL's cursor, not A's rejected previous value"
    );
    assert!(peer.rejected_container_intents.lock().unwrap().is_empty());
    let mut next_b = (*peer.get(&b).unwrap()).clone();
    next_b.set_request_id(Some("fresh-b-after-known-rejection".into()));
    assert_eq!(
        peer.insert_project_registration_durable(b.clone(), Arc::new(next_b))
            .await
            .unwrap(),
        PersistenceWriteOutcome::Committed,
        "the original fresh metadata entrance must recover its rejected project projection too"
    );
    let new_a = peer
        .refresh_project_registration(&a)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(
        new_a.persistence_identity().generation,
        frame.persistence_identity().generation
    );
    assert!(peer.writer().flush_and_stop(Duration::from_secs(5)).await);
    assert!(first.writer().flush_and_stop(Duration::from_secs(5)).await);
}

#[tokio::test]
async fn rejected_metadata_keeps_an_accepted_uncommitted_sid_from_before_its_capture() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let suffix = test_support::uuid_suffix();
    let a = format!("pending-routing-a-{suffix}");
    let b = format!("pending-routing-b-{suffix}");
    let owner = format!("pending-routing-owner-{suffix}");
    let sid = format!("accepted-pending-{suffix}");
    let physical = basic(&owner);
    let first = store(&dsn).await;
    first
        .insert_project_registration_durable(a.clone(), project(&a, &owner, &physical))
        .await
        .unwrap();
    first
        .insert_project_registration_durable(b.clone(), project(&b, &owner, &physical))
        .await
        .unwrap();
    let peer = single_connection_peer(&dsn).await;
    let old_a = first
        .capture_project_stop_registration(&a)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        first
            .clear_sessions_if_current_durable(&old_a)
            .await
            .unwrap(),
        PersistenceWriteOutcome::Committed
    );
    let (release, held) = hold_store_connection(&peer).await;
    let mut invalid_a = (*peer.get(&a).unwrap()).clone();
    invalid_a.set_request_id(Some("rejected-a".into()));
    let mut write_a =
        Box::pin(peer.insert_project_registration_durable(a.clone(), Arc::new(invalid_a)));
    assert!(futures::poll!(write_a.as_mut()).is_pending());
    let accepted = frozen(&peer.get(&b).unwrap());
    let mut append = Box::pin(peer.append_session_for_container_durable(&accepted, &sid));
    assert!(futures::poll!(append.as_mut()).is_pending());
    let pending_generation = peer.get(&b).unwrap().persistence_identity().sessions[&sid].clone();
    let mut rejected_b = (*peer.get(&b).unwrap()).clone();
    rejected_b.set_request_id(Some("rejected-b".into()));
    let mut write_b =
        Box::pin(peer.insert_project_registration_durable(b.clone(), Arc::new(rejected_b)));
    assert!(futures::poll!(write_b.as_mut()).is_pending());
    release.send(()).unwrap();
    held.await.unwrap();
    assert_eq!(write_a.await.unwrap(), PersistenceWriteOutcome::Superseded);
    assert_eq!(write_b.await.unwrap(), PersistenceWriteOutcome::Superseded);
    let retained = peer.get(&b).unwrap();
    assert!(
        retained.sessions().contains(&sid),
        "metadata rollback cannot retract an earlier accepted SID"
    );
    assert_eq!(
        retained.persistence_identity().sessions.get(&sid),
        Some(&pending_generation)
    );
    assert_eq!(retained.latest_session(), Some(sid.as_str()));
    assert!(
        !retained
            .persistence_identity()
            .retired_sessions
            .contains_key(&sid)
    );
    assert!(peer.get_by_session_id(&sid).is_some());
    assert_eq!(append.await.unwrap(), PersistenceWriteOutcome::Committed);
    let mut fresh = (*peer.get(&b).unwrap()).clone();
    fresh.set_request_id(Some("fresh-after-rejected-metadata".into()));
    assert_eq!(
        peer.insert_project_registration_durable(b.clone(), Arc::new(fresh))
            .await
            .unwrap(),
        PersistenceWriteOutcome::Committed
    );
    assert!(peer.writer().flush_and_stop(Duration::from_secs(5)).await);
    assert!(first.writer().flush_and_stop(Duration::from_secs(5)).await);
}

/// 全新项目被 SQL 拒绝后，本次发布的乐观投影必须清掉——即使随后的游标对账把它
/// 改写成了新 Arc（容器写入通过、项目层被拒时会发生）。滞留的投影会让同一副本
/// 上的重试按「已存在的项目」走，PG 无行而持续被拒，直到下一轮同步。
#[tokio::test]
async fn rejected_fresh_projection_is_removed_even_after_cursor_reconciliation_rewrites_it() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let suffix = test_support::uuid_suffix();
    let owner = format!("rejected-fresh-owner-{suffix}");
    let physical = basic(&owner);
    let first = store(&dsn).await;
    let a = format!("rejected-fresh-a-{suffix}");
    first
        .insert_project_registration_durable(a.clone(), project(&a, &owner, &physical))
        .await
        .unwrap();
    let peer = single_connection_peer_with_budget(&dsn, 5_000).await;
    let key = crate::adapter::container_entry_key(&peer.get(&a).unwrap());
    let canonical = peer.container_registration.lock().unwrap()[&key].clone();
    let fresh = format!("rejected-fresh-b-{suffix}");
    let info = project(&fresh, &owner, &physical);
    // 项目层拒绝：这个全新项目的代次已在 SQL 退休（如 peer 的 clear-all 先落墓碑）。
    let id = fresh.clone();
    let generation = info.persistence_identity().generation.clone();
    peer.database
        .clone()
        .execute(move |mut db| async move {
            toasty::sql::statement(
                "INSERT INTO project_tombstones(project_id,generation,retired_at_us) VALUES($1,$2,$3)",
            )
            .bind(&id)
            .bind(&generation)
            .bind(chrono::Utc::now().timestamp_micros())
            .exec(&mut db)
            .await?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        peer.insert_project_registration_durable(fresh.clone(), info)
            .await
            .unwrap(),
        PersistenceWriteOutcome::Superseded
    );
    assert!(
        peer.get(&fresh).is_none(),
        "a rejected fresh projection must not linger, whether or not reconciliation rewrote it"
    );
    assert!(
        peer.get(&a).is_some(),
        "the sibling project sharing the container is untouched"
    );
    assert_eq!(
        *peer
            .container_registration
            .lock()
            .unwrap()
            .get(&key)
            .unwrap(),
        canonical,
        "the cursor is restored to the row SQL kept"
    );
    assert!(
        peer.rejected_container_intents.lock().unwrap().is_empty(),
        "the rejection is settled by the successful cursor readback"
    );
    assert_eq!(
        peer.insert_project_registration_durable(fresh.clone(), project(&fresh, &owner, &physical))
            .await
            .unwrap(),
        PersistenceWriteOutcome::Committed,
        "the next attempt starts fresh instead of building on the rejected projection"
    );
    assert!(peer.writer().flush_and_stop(Duration::from_secs(5)).await);
    assert!(first.writer().flush_and_stop(Duration::from_secs(5)).await);
}

/// 清理只认本次发布的那一份投影：SQL 判定落定前被并发登记替换过的投影保留。
#[tokio::test]
async fn rejected_fresh_projection_cleanup_keeps_a_projection_replaced_concurrently() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let suffix = test_support::uuid_suffix();
    let owner = format!("rejected-kept-owner-{suffix}");
    let physical = basic(&owner);
    let first = store(&dsn).await;
    let a = format!("rejected-kept-a-{suffix}");
    first
        .insert_project_registration_durable(a.clone(), project(&a, &owner, &physical))
        .await
        .unwrap();
    let peer = single_connection_peer_with_budget(&dsn, 5_000).await;
    // 本副本的游标停在一个 SQL 不认识的代次上：这次注册必然被换代 CAS 拒绝。
    let key = crate::adapter::container_entry_key(&peer.get(&a).unwrap());
    peer.container_registration.lock().unwrap().insert(
        key,
        shared_types::persistence::ContainerPersistenceIdentity {
            generation: format!("stale-{suffix}"),
            revision: 1,
            physical_uid: Some(physical.container_id.clone()),
            predecessor: None,
            predecessor_revision: None,
        },
    );
    let (release, held) = hold_store_connection(&peer).await;
    let fresh = format!("rejected-kept-b-{suffix}");
    let mut write = Box::pin(
        peer.insert_project_registration_durable(fresh.clone(), project(&fresh, &owner, &physical)),
    );
    assert!(futures::poll!(write.as_mut()).is_pending());
    let captured = peer.get(&fresh).unwrap();
    // 判定落定前，并发登记在同一项目上发布了更新的投影（同代次、revision+1）。
    let mut newer = (*captured).clone();
    let mut identity = newer.persistence_identity().clone();
    identity.revision += 1;
    newer.set_persistence_identity(identity);
    peer.inner.insert(fresh.clone(), Arc::new(newer)).unwrap();
    let replacement = peer.get(&fresh).unwrap();
    assert!(!Arc::ptr_eq(&replacement, &captured));
    release.send(()).unwrap();
    held.await.unwrap();
    assert_eq!(write.await.unwrap(), PersistenceWriteOutcome::Superseded);
    assert!(
        Arc::ptr_eq(&peer.get(&fresh).unwrap(), &replacement),
        "cleanup must keep a projection replaced by a concurrent registration"
    );
    assert!(peer.writer().flush_and_stop(Duration::from_secs(5)).await);
    assert!(first.writer().flush_and_stop(Duration::from_secs(5)).await);
}

/// SQL 已提交、只是判定前本地投影被同物理的新项目代次替换时，调用方拿到的也是
/// Superseded；但这不是回滚，替换进来的新投影不能被当作失败投影清掉。
#[tokio::test]
async fn committed_fresh_registration_reported_superseded_keeps_the_newer_projection() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let suffix = test_support::uuid_suffix();
    let owner = format!("committed-downgrade-owner-{suffix}");
    let physical = basic(&owner);
    let store = Arc::new(store_with_budget(&dsn, 5_000).await);
    let id = format!("committed-downgrade-{suffix}");
    let key = format!("project:{id}");
    let (release, barrier) = hold_advisory_lock(&dsn, key.clone()).await;
    let registering = {
        let store = Arc::clone(&store);
        let id = id.clone();
        let info = project(&id, &owner, &physical);
        tokio::spawn(async move { store.insert_project_registration_durable(id, info).await })
    };
    let observer = test_support::database(&dsn).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiters = test_support::optional_text(&observer, "SELECT count(*)::text FROM pg_locks WHERE locktype='advisory' AND NOT granted AND classid::bigint=((hashtextextended($1,719324)>>32)&4294967295) AND objid::bigint=(hashtextextended($1,719324)&4294967295) AND objsubid=1", &key).await.unwrap();
            if waiters != "0" { break; }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the fresh registration must be waiting inside its SQL transaction");
    store.remove(&id).unwrap();
    let mut newer = (*project(&id, &owner, &physical)).clone();
    newer.set_request_id(Some("new-request-after-replacement".into()));
    store.insert(id.clone(), Arc::new(newer)).unwrap();
    let new_generation = store
        .get(&id)
        .unwrap()
        .persistence_identity()
        .generation
        .clone();
    release.send(()).unwrap();
    barrier.await.unwrap();
    assert_eq!(
        registering.await.unwrap().unwrap(),
        PersistenceWriteOutcome::Superseded,
        "the replaced request cannot dispatch"
    );
    assert!(store.wait_drained(Duration::from_secs(5)).await);
    assert_eq!(
        store.get(&id).unwrap().persistence_identity().generation,
        new_generation,
        "a committed registration never triggers the rejected-projection cleanup"
    );
    let reader = self::store(&dsn).await;
    let current = reader.get(&id).unwrap();
    assert_eq!(current.persistence_identity().generation, new_generation);
    assert_eq!(current.request_id(), Some("new-request-after-replacement"));
    assert!(reader.writer().flush_and_stop(Duration::from_secs(5)).await);
    assert!(store.writer().flush_and_stop(Duration::from_secs(5)).await);
    observer.shutdown().await.unwrap();
}

struct FaultedCursor {
    first: PgStore,
    peer: PgStore,
    id: String,
    physical: ContainerBasicInfo,
    frame: Arc<ProjectAndContainerInfo>,
}

async fn faulted_cursor(dsn: &str) -> FaultedCursor {
    use sha2::Digest;
    let suffix = test_support::uuid_suffix();
    let id = format!("rejected-readback-timeout-{suffix}");
    let physical = basic(&id);
    let first = store(dsn).await;
    first
        .insert_project_registration_durable(id.clone(), project(&id, &id, &physical))
        .await
        .unwrap();
    let peer = single_connection_peer(dsn).await;
    let frame = first
        .capture_project_stop_registration(&id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        first
            .clear_sessions_if_current_durable(&frame)
            .await
            .unwrap(),
        PersistenceWriteOutcome::Committed
    );
    let (release, held) = hold_store_connection(&peer).await;
    let mut next = (*peer.get(&id).unwrap()).clone();
    next.set_request_id(Some("known-rejected-before-read-fault".into()));
    let mut write = Box::pin(peer.insert_project_registration_durable(id.clone(), Arc::new(next)));
    assert!(futures::poll!(write.as_mut()).is_pending());
    let captured = peer.get(&id).unwrap();
    let op = crate::pg::project_store::persist_ops::registration_for_metadata(&captured).unwrap();
    let crate::pg::project_store::persist_ops::PersistOp::RegisterProject {
        container,
        project,
        ..
    } = op
    else {
        panic!("typed registration");
    };
    let fingerprint = sha2::Sha256::digest(serde_json::to_vec(&(container, project)).unwrap())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    release.send(()).unwrap();
    held.await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let fingerprint = fingerprint.clone();
            let rejected = crate::pg::project_store::database::read(&first.database, move |tx| Box::pin(async move {
                Ok(!toasty::sql::query("SELECT request_id FROM project_write_receipts WHERE fingerprint=$1 AND outcome='superseded'").bind(fingerprint).exec(tx).await?.is_empty())
            })).await.unwrap();
            if rejected { break; }
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    // The mutation's real SQL Superseded receipt is committed. Block only the
    // subsequent authoritative cursor read, never invent an unknown write.
    let (release_read, blocked_read) = hold_store_connection(&peer).await;
    assert_eq!(write.await.unwrap(), PersistenceWriteOutcome::Superseded);
    assert!(!peer.rejected_container_intents.lock().unwrap().is_empty());
    release_read.send(()).unwrap();
    blocked_read.await.unwrap();
    FaultedCursor {
        first,
        peer,
        id,
        physical,
        frame,
    }
}

#[tokio::test]
async fn known_superseded_cursor_readback_timeout_recovers_on_the_original_fresh_entry() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let FaultedCursor {
        first,
        peer,
        id,
        frame,
        ..
    } = faulted_cursor(&dsn).await;
    let recovered = peer
        .refresh_project_registration(&id)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(
        recovered.persistence_identity().generation,
        frame.persistence_identity().generation
    );
    assert!(peer.rejected_container_intents.lock().unwrap().is_empty());
    let mut fresh = (*recovered).clone();
    fresh.set_request_id(Some("fresh-after-read-fault".into()));
    assert_eq!(
        peer.insert_project_registration_durable(id.clone(), Arc::new(fresh))
            .await
            .unwrap(),
        PersistenceWriteOutcome::Committed
    );
    assert!(peer.writer().flush_and_stop(Duration::from_secs(5)).await);
    assert!(first.writer().flush_and_stop(Duration::from_secs(5)).await);
}

#[tokio::test]
async fn obsolete_rejected_cursor_drops_only_its_marker_before_verified_physical_recovery() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let FaultedCursor {
        first,
        peer,
        id,
        physical,
        frame,
    } = faulted_cursor(&dsn).await;
    let proof = evidence(&physical);
    let canonical_before = frozen(&first.get(&id).unwrap());
    assert_eq!(
        first
            .replace_agent_container_registration_durable(&canonical_before, &proof)
            .await
            .unwrap(),
        PersistenceWriteOutcome::Committed
    );
    let key = crate::adapter::container_entry_key(&peer.get(&id).unwrap());
    let unchanged = peer.container_registration.lock().unwrap()[&key].clone();
    assert!(
        peer.reconcile_rejected_container_intent(
            &key,
            tokio::time::Instant::now() + Duration::from_millis(600)
        )
        .await
        .is_err()
    );
    assert!(peer.rejected_container_intents.lock().unwrap().is_empty());
    assert_eq!(
        peer.container_registration.lock().unwrap()[&key],
        unchanged,
        "expiry is not permission to adopt a changed physical runtime"
    );
    assert_eq!(
        peer.replace_agent_container_registration_durable(&frame, &proof)
            .await
            .unwrap(),
        PersistenceWriteOutcome::Committed,
        "the existing verified fresh recovery must not be blocked by an obsolete rejection marker"
    );
    assert_eq!(
        peer.get(&id)
            .unwrap()
            .container_info()
            .unwrap()
            .container_id,
        proof.replacement.container_id
    );
    let mut fresh = (*peer.get(&id).unwrap()).clone();
    fresh.set_request_id(Some("fresh-after-verified-replacement".into()));
    assert_eq!(
        peer.insert_project_registration_durable(id.clone(), Arc::new(fresh))
            .await
            .unwrap(),
        PersistenceWriteOutcome::Committed
    );
    assert!(peer.writer().flush_and_stop(Duration::from_secs(5)).await);
    assert!(first.writer().flush_and_stop(Duration::from_secs(5)).await);
}

#[tokio::test]
async fn removed_container_expires_rejected_cursor_without_resurrecting_old_registration() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let FaultedCursor {
        first,
        peer,
        id,
        physical,
        frame,
    } = faulted_cursor(&dsn).await;
    assert!(
        first
            .delete_container_with_projects_durable(&physical.container_id)
            .await
            .0
    );
    let key = crate::adapter::container_entry_key(&peer.get(&id).unwrap());
    let unchanged = peer.container_registration.lock().unwrap()[&key].clone();
    assert!(
        peer.reconcile_rejected_container_intent(
            &key,
            tokio::time::Instant::now() + Duration::from_millis(600)
        )
        .await
        .is_err()
    );
    assert!(peer.rejected_container_intents.lock().unwrap().is_empty());
    assert_eq!(peer.container_registration.lock().unwrap()[&key], unchanged);
    assert!(
        peer.refresh_project_registration(&id)
            .await
            .unwrap()
            .is_none(),
        "normal authoritative absence is no longer blocked by the expired marker"
    );
    assert_eq!(
        peer.append_session_for_container_durable(&frame, "late-retired-runtime")
            .await
            .unwrap(),
        PersistenceWriteOutcome::Superseded
    );
    assert!(peer.writer().flush_and_stop(Duration::from_secs(5)).await);
    assert!(first.writer().flush_and_stop(Duration::from_secs(5)).await);
}
