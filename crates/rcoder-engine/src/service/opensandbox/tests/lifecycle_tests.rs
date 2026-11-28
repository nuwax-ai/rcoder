//! 鉴权、查询、列表、销毁、续期、endpoint。

use chrono::{Duration, Utc};
use shared_types::sandbox::{
    OpensandboxControl, OpensandboxError, OpensandboxInstanceState, OpensandboxListQuery,
    OpensandboxStore, codes,
};

use super::{Harness, PodPlan};

const INVALID_STATE: &str = codes::INVALID_STATE;
const NOT_FOUND: &str = codes::SANDBOX_NOT_FOUND;

fn query(
    states: &[&str],
    metadata: &[(&str, &str)],
    page: u32,
    page_size: u32,
) -> OpensandboxListQuery {
    OpensandboxListQuery {
        states: states.iter().map(|state| state.to_string()).collect(),
        metadata: metadata
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect(),
        page,
        page_size,
    }
}

#[tokio::test]
async fn authenticate_maps_a_known_key_to_its_tenant() {
    let h = Harness::new(5, 1).await;
    let principal = h.manager.authenticate("secret-a").await.expect("known key");
    assert_eq!(
        (principal.tenant_id(), principal.key_id()),
        ("tenant-a", "key-1")
    );
    let other = h
        .manager
        .authenticate("secret-b")
        .await
        .expect("another known key");
    assert_eq!(other.tenant_id(), "tenant-b");
    for wrong in ["", "secret", "SECRET-A", "secret-a "] {
        let error = h
            .manager
            .authenticate(wrong)
            .await
            .expect_err("unknown key is rejected");
        assert_eq!(
            (error.status, error.code),
            (401, codes::INVALID_API_KEY),
            "{wrong:?}"
        );
    }
}

#[tokio::test]
async fn get_hides_other_tenants_and_terminal_instances() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    let view = h
        .manager
        .get(&h.principal, &id)
        .await
        .expect("own instance");
    assert_eq!(view.state, OpensandboxInstanceState::Running);
    assert_eq!(view.image, super::IMAGE);

    let stranger = h
        .manager
        .get(&h.stranger, &id)
        .await
        .expect_err("other tenant");
    assert_eq!((stranger.status, stranger.code), (404, NOT_FOUND));
    assert!(
        !stranger.message.contains("tenant"),
        "不泄露属于谁：{}",
        stranger.message
    );
    let missing = h
        .manager
        .get(&h.principal, "doesnotexist")
        .await
        .expect_err("missing");
    assert_eq!((missing.status, missing.code), (404, NOT_FOUND));

    h.manager.kill(&h.principal, &id).await.expect("kill");
    let gone = h
        .manager
        .get(&h.principal, &id)
        .await
        .expect_err("terminated");
    assert_eq!(
        (gone.status, gone.code),
        (404, NOT_FOUND),
        "销毁之后查询表现为不存在"
    );
}

#[tokio::test]
async fn kill_revokes_then_removes_the_pod() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    let credential = h.credential(&id, 44772).await;
    h.manager.kill(&h.principal, &id).await.expect("kill");

    let row = h.row(&id).await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Terminated);
    assert_eq!(row.revoke_generation, 2, "撤销代次 +1");
    assert_eq!(row.failure_reason, None, "用户销毁不是失败");
    assert!(row.terminated_at_us.is_some());
    assert_eq!(h.runtime.pod_count(), 0, "Pod 被删除");
    let error = h
        .authorize(&id, 44772, &credential)
        .await
        .expect_err("stale credential");
    assert_eq!(error.status, 401);

    // 已销毁的实例再销毁：不存在
    let again = h
        .manager
        .kill(&h.principal, &id)
        .await
        .expect_err("already gone");
    assert_eq!((again.status, again.code), (404, NOT_FOUND));
}

/// Pod 删不掉：撤销已落库就算成功（凭据此刻已失效），行留在 Stopping 由回收器重试。
#[tokio::test]
async fn kill_succeeds_once_revoked_even_if_the_pod_lingers() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    let credential = h.credential(&id, 44772).await;
    h.runtime.fail_deletes();
    h.manager
        .kill(&h.principal, &id)
        .await
        .expect("204 after revoke");

    let row = h.row(&id).await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Stopping);
    assert_eq!(row.expires_at_us, Some(0));
    assert_eq!(h.runtime.pod_count(), 1, "Pod 还在");
    assert_eq!(
        h.authorize(&id, 44772, &credential)
            .await
            .expect_err("revoked")
            .status,
        401
    );
    // 撤销中再销毁：幂等成功，不再抬撤销代次
    h.manager
        .kill(&h.principal, &id)
        .await
        .expect("idempotent while stopping");
    assert_eq!(h.row(&id).await.revoke_generation, 2);
    // 撤销中的实例查询得到 Stopping，没有到期时间
    let view = h
        .manager
        .get(&h.principal, &id)
        .await
        .expect("visible while stopping");
    assert_eq!(view.state, OpensandboxInstanceState::Stopping);
    assert!(view.expires_at.is_none());
}

/// 创建中的实例被销毁是正常终止（不是失败）：Pod 回收，创建方自己收手。
#[tokio::test]
async fn killing_a_pending_instance_ends_in_terminated_and_removes_the_pod() {
    let h = Harness::new(60, 1).await;
    h.pending("pending000001").await;
    h.manager
        .kill(&h.principal, "pending000001")
        .await
        .expect("kill pending");

    let row = h.row("pending000001").await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Terminated);
    assert_eq!(row.failure_reason, None);
    assert_eq!(row.revoke_generation, 2);
    assert_eq!(h.runtime.pod_count(), 0);
}

/// 创建进行到一半时实例被销毁：创建方以内部错误收手，终态由销毁方定，Pod 被回收。
#[tokio::test]
async fn killing_an_instance_while_it_is_being_created_makes_the_creator_give_up() {
    let h = Harness::new(60, 1).await;
    h.runtime.plan(PodPlan::Pending);
    let Harness {
        manager,
        store,
        principal,
        ..
    } = &h;

    let (created, killed) = tokio::join!(
        manager.create(principal, Harness::request("osb-base")),
        async {
            let id = loop {
                if let Some(row) = store.list_non_terminal().await.unwrap().first() {
                    break row.sandbox_id.clone();
                }
                tokio::task::yield_now().await;
            };
            manager.kill(principal, &id).await.expect("kill");
            id
        }
    );

    let error = created.expect_err("the creator gives up");
    assert_eq!(
        (error.status, error.code),
        (500, codes::INTERNAL_ERROR),
        "{}",
        error.message
    );
    let row = h.row(&killed).await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Terminated);
    assert_eq!(row.failure_reason, None);
    assert_eq!(row.revoke_generation, 2);
    assert_eq!(h.runtime.pod_count(), 0, "Pod 不论由谁建、由谁删，都不留");
}

#[tokio::test]
async fn renew_sets_an_absolute_expiry_within_the_hard_deadline() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    let row = h.row(&id).await;
    let hard = chrono::DateTime::from_timestamp_micros(row.hard_deadline_us.unwrap()).unwrap();

    let extended = Utc::now() + Duration::seconds(1_200);
    let effective = h
        .manager
        .renew_expiration(&h.principal, &id, extended)
        .await
        .expect("renew");
    assert_eq!(effective, extended);
    assert_eq!(
        h.row(&id).await.expires_at_us,
        Some(extended.timestamp_micros())
    );

    // 可以缩短
    let shortened = Utc::now() + Duration::seconds(300);
    h.manager
        .renew_expiration(&h.principal, &id, shortened)
        .await
        .expect("shorten");
    assert_eq!(
        h.row(&id).await.expires_at_us,
        Some(shortened.timestamp_micros())
    );

    for (at, needle) in [
        (hard + Duration::seconds(1), "hard deadline"),
        (Utc::now() - Duration::seconds(1), "future"),
    ] {
        let error = h
            .manager
            .renew_expiration(&h.principal, &id, at)
            .await
            .expect_err("rejected");
        // 上游同款的码：通用校验器写的是 `DOCKER::` 前缀
        assert_eq!(
            (error.status, error.code),
            (400, codes::INVALID_EXPIRATION),
            "{}",
            error.message
        );
        assert!(error.message.contains(needle), "{}", error.message);
    }
    let stranger = h
        .manager
        .renew_expiration(&h.stranger, &id, Utc::now() + Duration::seconds(60))
        .await
        .expect_err("other tenant");
    assert_eq!((stranger.status, stranger.code), (404, NOT_FOUND));
}

/// 读到行之后、CAS 之前有并发写：重读后接着续。
#[tokio::test]
async fn renew_retries_after_a_concurrent_write() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    h.store.conflict_cas(2);

    let target = Utc::now() + Duration::seconds(1_200);
    let effective = h
        .manager
        .renew_expiration(&h.principal, &id, target)
        .await
        .expect("renew");
    assert_eq!(effective, target);
    assert_eq!(
        h.row(&id).await.expires_at_us,
        Some(target.timestamp_micros())
    );
}

/// 冲突到重试上限仍是 Running：409，让调用方重试。
#[tokio::test]
async fn renew_gives_up_with_409_when_the_row_keeps_changing() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    h.store.conflict_cas(10);
    let error = h
        .manager
        .renew_expiration(&h.principal, &id, Utc::now() + Duration::seconds(60))
        .await
        .expect_err("gives up");
    assert_eq!(
        (error.status, error.code),
        (409, INVALID_STATE),
        "{}",
        error.message
    );
    assert_eq!(
        h.row(&id).await.desired_state,
        OpensandboxInstanceState::Running
    );
}

#[tokio::test]
async fn renewing_a_stopping_instance_is_409() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    h.runtime.fail_deletes();
    h.manager.kill(&h.principal, &id).await.expect("kill");
    let error = h
        .manager
        .renew_expiration(&h.principal, &id, Utc::now() + Duration::seconds(60))
        .await
        .expect_err("not running");
    assert_eq!(
        (error.status, error.code),
        (409, INVALID_STATE),
        "{}",
        error.message
    );
}

/// 续期撞上并发的销毁：实例已经不在了，按不存在回。
#[tokio::test]
async fn renewing_an_instance_killed_meanwhile_is_not_found() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    h.store.terminate_before_next_cas();

    let error = h
        .manager
        .renew_expiration(&h.principal, &id, Utc::now() + Duration::seconds(60))
        .await
        .expect_err("gone");
    assert_eq!(
        (error.status, error.code),
        (404, NOT_FOUND),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn kill_retries_after_a_concurrent_write() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    h.store.conflict_cas(2);

    h.manager.kill(&h.principal, &id).await.expect("kill");
    let row = h.row(&id).await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Terminated);
    assert_eq!(row.revoke_generation, 2);
    assert_eq!(h.runtime.pod_count(), 0);
}

/// 撤销撞上"另一次销毁已经终结了这一行"：目的已达成，照样成功。
#[tokio::test]
async fn kill_succeeds_when_another_kill_wins_the_race() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    h.store.terminate_before_next_cas();

    h.manager
        .kill(&h.principal, &id)
        .await
        .expect("already gone is success");
    assert_eq!(
        h.row(&id).await.desired_state,
        OpensandboxInstanceState::Terminated
    );
}

#[tokio::test]
async fn endpoint_issues_a_credential_for_real_and_bootstrap_ports() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    let endpoint = h
        .manager
        .endpoint(&h.principal, &id, 44772)
        .await
        .expect("endpoint");
    assert_eq!(
        endpoint.endpoint,
        format!("rcoder.example:8087/sandboxes/{id}/port/44772"),
        "不带 scheme"
    );
    assert!(
        endpoint
            .credential
            .starts_with(&format!("osbv1.{id}.opensandbox.44772.")),
        "{}",
        endpoint.credential
    );

    // 18080 只用于 SDK 初始化：签发凭据，但不拨号
    let bootstrap = h
        .manager
        .endpoint(&h.principal, &id, 18080)
        .await
        .expect("bootstrap endpoint");
    assert!(
        bootstrap
            .credential
            .starts_with(&format!("osbv1.{id}.opensandbox.18080."))
    );
    assert!(matches!(
        h.authorize(&id, 18080, &bootstrap.credential)
            .await
            .unwrap(),
        shared_types::sandbox::OpensandboxTarget::LocalOnly
    ));

    let other_port = h
        .manager
        .endpoint(&h.principal, &id, 8080)
        .await
        .expect_err("not exposed");
    assert_eq!(
        (other_port.status, other_port.code),
        (400, codes::INVALID_PARAMETER)
    );
    let stranger = h
        .manager
        .endpoint(&h.stranger, &id, 44772)
        .await
        .expect_err("other tenant");
    assert_eq!((stranger.status, stranger.code), (404, NOT_FOUND));
}

#[tokio::test]
async fn list_filters_by_state_and_metadata_and_paginates() {
    let h = Harness::new(5, 1).await;
    let first = h.create_ok().await;
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let second = h.create_ok().await;
    // 别的租户的实例、已终结的实例都不在列表里
    h.running("foreign000001", "tenant-b", "key-2").await;
    let finished = h.running("finished00001", "tenant-a", "key-1").await;
    let revoked = h
        .store
        .revoke(&finished.sandbox_id, finished.instance_revision, None)
        .await
        .unwrap();
    h.store
        .finish(
            &finished.sandbox_id,
            revoked.instance_revision,
            OpensandboxInstanceState::Terminated,
            None,
        )
        .await
        .unwrap();
    h.store
        .set_metadata(&second, &[("team".to_string(), "edge".to_string())]);

    let all = h
        .manager
        .list(&h.principal, query(&[], &[], 1, 20))
        .await
        .expect("list");
    assert_eq!(all.total_items, 2, "只看到自己租户还在的实例");
    assert!(!all.has_next_page);
    assert_eq!(
        all.items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        [second.as_str(), first.as_str()],
        "按创建时间倒序"
    );
    assert_eq!(all.items[1].metadata["team"], "core");

    let edge = h
        .manager
        .list(&h.principal, query(&[], &[("team", "edge")], 1, 20))
        .await
        .expect("filter by metadata");
    assert_eq!(edge.total_items, 1);
    assert_eq!(edge.items[0].id, second);
    assert!(
        h.manager
            .list(
                &h.principal,
                query(&[], &[("team", "core"), ("env", "prod")], 1, 20)
            )
            .await
            .unwrap()
            .items
            .is_empty(),
        "元数据条件是且"
    );

    // 状态名大小写不敏感；不匹配的状态得到空页而不是报错
    assert_eq!(
        h.manager
            .list(&h.principal, query(&["running"], &[], 1, 20))
            .await
            .unwrap()
            .total_items,
        2
    );
    assert_eq!(
        h.manager
            .list(&h.principal, query(&["Paused"], &[], 1, 20))
            .await
            .unwrap()
            .total_items,
        0
    );

    let page_one = h
        .manager
        .list(&h.principal, query(&[], &[], 1, 1))
        .await
        .unwrap();
    assert_eq!(page_one.items.len(), 1);
    assert_eq!(page_one.items[0].id, second);
    assert!(page_one.has_next_page);
    let page_two = h
        .manager
        .list(&h.principal, query(&[], &[], 2, 1))
        .await
        .unwrap();
    assert_eq!(page_two.items[0].id, first);
    assert!(!page_two.has_next_page);
    let beyond = h
        .manager
        .list(&h.principal, query(&[], &[], 9, 1))
        .await
        .unwrap();
    assert!(beyond.items.is_empty());
    assert!(!beyond.has_next_page);
    assert_eq!(
        h.manager
            .list(&h.stranger, query(&[], &[], 1, 20))
            .await
            .unwrap()
            .total_items,
        1,
        "别的租户只看到自己的"
    );
    assert_eq!(
        h.manager
            .list(&h.stranger, query(&[], &[], 1, 20))
            .await
            .unwrap()
            .items[0]
            .id,
        "foreign000001"
    );
}

#[tokio::test]
async fn a_foreign_credential_error_is_reported_as_not_found() {
    let error: OpensandboxError = OpensandboxError::not_found("abc");
    assert_eq!((error.status, error.code), (404, NOT_FOUND));
    assert_eq!(error.message, "Sandbox 'abc' not found");
}
