//! 改 metadata 的核心逻辑：合并语义、状态门槛、并发写。

use std::collections::BTreeMap;

use shared_types::sandbox::{
    OpensandboxControl, OpensandboxError, OpensandboxInstanceState, OpensandboxSandboxView, codes,
};

use super::Harness;

fn patch(pairs: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<String>> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.map(str::to_string)))
        .collect()
}

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

/// 给一个已经落库的实例写入初始 metadata（绕过状态机）。
fn seed(h: &Harness, sandbox_id: &str, pairs: &[(&str, &str)]) {
    h.store
        .set_metadata(sandbox_id, &map(pairs).into_iter().collect::<Vec<_>>());
}

fn metadata_of(view: &OpensandboxSandboxView) -> BTreeMap<String, String> {
    view.metadata.clone()
}

#[tokio::test]
async fn a_patch_adds_replaces_and_deletes_then_bumps_the_revision() {
    let h = Harness::new(5, 1).await;
    let id = "sbx-patch";
    h.running(id, "tenant-a", "key-1").await;
    seed(&h, id, &[("team", "core"), ("keep", "yes")]);
    let before = h.row(id).await.instance_revision;

    let view = h
        .manager
        .patch_metadata(
            &h.principal,
            id,
            &patch(&[
                ("project", Some("new")),
                ("team", None),
                ("keep", Some("indeed")),
            ]),
        )
        .await
        .expect("patched");
    assert_eq!(view.id, id);
    assert_eq!(view.state, OpensandboxInstanceState::Running);
    assert_eq!(
        metadata_of(&view),
        map(&[("keep", "indeed"), ("project", "new")]),
        "增加、覆盖、删除各一个"
    );
    assert_eq!(h.row(id).await.instance_revision, before + 1);
    assert_eq!(
        h.manager.get(&h.principal, id).await.expect("get"),
        view,
        "返回的是合并之后的沙箱，与随后查到的一致"
    );
}

/// 空补丁、删一个不存在的键、写入与现值相同的值：都不写库、不抬版本号。
#[tokio::test]
async fn a_patch_that_changes_nothing_does_not_write() {
    let h = Harness::new(5, 1).await;
    let id = "sbx-noop";
    h.running(id, "tenant-a", "key-1").await;
    seed(&h, id, &[("team", "core")]);
    let before = h.row(id).await.instance_revision;

    for body in [
        patch(&[]),
        patch(&[("absent", None)]),
        patch(&[("team", Some("core"))]),
        patch(&[("absent", None), ("team", Some("core"))]),
    ] {
        let view = h
            .manager
            .patch_metadata(&h.principal, id, &body)
            .await
            .expect("noop patch");
        assert_eq!(metadata_of(&view), map(&[("team", "core")]), "{body:?}");
        assert_eq!(h.row(id).await.instance_revision, before, "{body:?}");
    }
}

#[tokio::test]
async fn only_running_instances_of_this_tenant_take_a_patch() {
    let h = Harness::new(5, 1).await;
    let body = patch(&[("key", Some("value"))]);

    // 创建中：409，行不动
    h.pending("sbx-pending").await;
    let error = h
        .manager
        .patch_metadata(&h.principal, "sbx-pending", &body)
        .await
        .expect_err("pending");
    assert_eq!((error.status, error.code), (409, codes::INVALID_STATE));
    assert_eq!(error.message, "Sandbox 'sbx-pending' is not running");
    assert!(h.row("sbx-pending").await.metadata.is_empty());

    // 撤销中：409
    let id = "sbx-live";
    h.running(id, "tenant-a", "key-1").await;
    h.store.edit_row(id, |row| {
        row.desired_state = OpensandboxInstanceState::Stopping
    });
    let error = h
        .manager
        .patch_metadata(&h.principal, id, &body)
        .await
        .expect_err("stopping");
    assert_eq!((error.status, error.code), (409, codes::INVALID_STATE));
    assert!(h.row(id).await.metadata.is_empty());

    // 已终结：404，不区分是哪一种终态
    for state in [
        OpensandboxInstanceState::Terminated,
        OpensandboxInstanceState::Failed,
    ] {
        h.store.edit_row(id, |row| row.desired_state = state);
        let error = h
            .manager
            .patch_metadata(&h.principal, id, &body)
            .await
            .expect_err("terminal");
        assert_eq!((error.status, error.code), (404, codes::SANDBOX_NOT_FOUND));
    }

    // 别的租户的实例、不存在的实例：同一个 404，不泄露存在性
    let ours = "sbx-ours";
    let theirs = "sbx-theirs";
    h.running(ours, "tenant-a", "key-1").await;
    h.running(theirs, "tenant-b", "key-2").await;
    for (principal, sandbox) in [
        (&h.stranger, ours),
        (&h.principal, theirs),
        (&h.principal, "no-such"),
    ] {
        let error = h
            .manager
            .patch_metadata(principal, sandbox, &body)
            .await
            .expect_err("not ours");
        assert_eq!((error.status, error.code), (404, codes::SANDBOX_NOT_FOUND));
        assert_eq!(error.message, format!("Sandbox '{sandbox}' not found"));
    }
    assert!(h.row(ours).await.metadata.is_empty());
    assert!(h.row(theirs).await.metadata.is_empty());
}

/// 并发写让 CAS 落空时，在最新的一行上重新合并：别的请求刚写进去的键留着，
/// 本次补丁要删的键即使刚被改过也照样删。
#[tokio::test]
async fn a_concurrent_write_is_merged_on_the_latest_row() {
    let h = Harness::new(5, 1).await;
    let id = "sbx-race";
    h.running(id, "tenant-a", "key-1").await;
    seed(&h, id, &[("team", "core")]);
    let before = h.row(id).await.instance_revision;
    h.store
        .metadata_before_cas(&[("team", "moved"), ("fresh", "yes")]);

    let view = h
        .manager
        .patch_metadata(
            &h.principal,
            id,
            &patch(&[("team", None), ("mine", Some("x"))]),
        )
        .await
        .expect("patched after a concurrent write");
    assert_eq!(
        metadata_of(&view),
        map(&[("fresh", "yes"), ("mine", "x")]),
        "team 被删（哪怕并发请求刚改过它），fresh 留着，mine 写入"
    );
    assert_eq!(h.row(id).await.instance_revision, before + 2);
}

#[tokio::test]
async fn the_patch_gives_up_with_409_when_the_row_keeps_changing() {
    let h = Harness::new(5, 1).await;
    let id = "sbx-busy";
    h.running(id, "tenant-a", "key-1").await;
    seed(&h, id, &[("team", "core")]);
    let before = h.row(id).await.instance_revision;
    // 每一次 CAS 都撞上并发写
    h.store.conflict_cas(16);

    let error = h
        .manager
        .patch_metadata(&h.principal, id, &patch(&[("key", Some("value"))]))
        .await
        .expect_err("row keeps changing");
    assert_eq!((error.status, error.code), (409, codes::INVALID_STATE));
    assert_eq!(error.message, "Sandbox 'sbx-busy' is changing state, retry");
    assert_eq!(h.row(id).await.metadata, map(&[("team", "core")]));
    // 行上的 metadata 没动；版本号是被那些模拟的并发写抬的（五次尝试各一次）
    assert_eq!(h.row(id).await.instance_revision, before + 5);
}

#[tokio::test]
async fn an_instance_ended_meanwhile_is_reported_as_not_found() {
    let h = Harness::new(5, 1).await;
    let id = "sbx-dying";
    h.running(id, "tenant-a", "key-1").await;
    // 第一次 CAS 之前，另一次销毁把行终结了
    h.store.terminate_before_next_cas();

    let error: OpensandboxError = h
        .manager
        .patch_metadata(&h.principal, id, &patch(&[("key", Some("value"))]))
        .await
        .expect_err("terminated meanwhile");
    assert_eq!((error.status, error.code), (404, codes::SANDBOX_NOT_FOUND));
}
