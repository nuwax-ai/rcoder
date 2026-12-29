//! create 的快路径：认领保温实例。认领到的是什么、哪些请求不认、抢不到怎么办、
//! 认领之后出岔子怎么回落。

use shared_types::sandbox::{
    OpensandboxControl, OpensandboxCreateRequest, OpensandboxError, OpensandboxInstanceState,
    OpensandboxSandboxView, OpensandboxStore, OpensandboxTarget, sha256_hex,
};

use super::{Execd, Harness, warm_ready, warm_rows};

const MICROS_PER_SECOND: i64 = 1_000_000;
const WARM_ID: &str = "w-x";

fn request() -> OpensandboxCreateRequest {
    Harness::request("osb-base")
}

/// 走完整的 create：命中温池就认领，否则冷启动。
async fn create(h: &Harness) -> Result<OpensandboxSandboxView, OpensandboxError> {
    h.manager.create(&h.principal, request()).await
}

#[tokio::test]
async fn create_claims_a_warm_instance_instead_of_starting_a_pod() {
    let h = Harness::warm(1).await;
    let warm = warm_ready(&h, WARM_ID, 1).await;
    // 在池子里闲置了 5 分钟
    h.runtime.age_pod(WARM_ID, 300);

    let view = create(&h).await.expect("claim");
    assert_eq!(view.id, warm.sandbox_id, "拿到的是保温实例的 id");
    assert_eq!(view.state, OpensandboxInstanceState::Running);
    assert_eq!(view.metadata["team"], "core");
    assert_eq!(
        view.created_at.timestamp_micros(),
        warm.created_at_us,
        "createdAt 是这个实例建出来的时刻，不是认领的时刻"
    );
    assert!(view.ready_at.unwrap() > view.created_at);

    let row = h.row(&view.id).await;
    assert_eq!(row.tenant_id, "tenant-a");
    assert_eq!(row.key_id.as_deref(), Some("key-1"));
    assert_eq!(row.env, vec![("K".to_string(), "V".to_string())]);
    assert_eq!(row.metadata["team"], "core");
    assert_eq!(
        row.expires_at_us,
        Some(view.expires_at.expect("expires").timestamp_micros())
    );
    // 硬顶从认领时刻起算，与冷启动同一个算法
    let ready = row.ready_at_us.expect("ready");
    assert!(
        (row.hard_deadline_us.unwrap() - ready - 3_600 * MICROS_PER_SECOND).abs()
            < MICROS_PER_SECOND,
        "hard deadline {:?} vs ready {ready}",
        row.hard_deadline_us
    );
    // 认领之后的步骤有自己的 5 秒预算（不是冷启动的 8 秒）：没走完的行由回收器收走
    let slack = row.create_deadline_us - ready;
    assert!(
        slack > 0 && slack <= 5 * MICROS_PER_SECOND,
        "create deadline slack {slack} us"
    );
    assert_eq!(
        row.instance_revision,
        warm.instance_revision + 2,
        "认领一次、就绪一次"
    );

    assert_eq!(h.runtime.pod_count(), 1, "没有新建 Pod");
    // 认领时把鉴权链再走一遍：带令牌、错令牌各一次，用的是轻量接口
    assert_eq!(h.runtime.readiness_probes(), 2);
    assert_eq!(
        h.runtime.metrics_probes(),
        0,
        "不等 /metrics（真实 execd 上恒定 1 秒）"
    );
    // Pod 的截止时间下调：存活上限 + 创建预算 + 余量 + 已经闲置的时长（从 Pod 启动起算）。
    // 保温时给的是 600 + 3600 + 8 + 120，这是往下调。
    assert_eq!(
        h.runtime.deadline_patches(),
        [(row.pod_name.clone(), 3_600 + 8 + 120 + 300)]
    );

    // env 文件这时才写，用的是这个实例自己的令牌；保温期间一次都没写过
    let uploads = h.runtime.uploads();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].url, "http://10.0.0.1:44772/files/upload");
    let token = uploads[0]
        .headers
        .iter()
        .find(|(name, _)| name == "X-EXECD-ACCESS-TOKEN")
        .map(|(_, value)| sha256_hex(value));
    assert_eq!(token.as_deref(), Some(row.execd_token_hash.as_str()));
    assert!(String::from_utf8_lossy(&uploads[0].body).contains("K='V'"));

    // 令牌沿用保温实例那一个（Pod 的环境变量改不了）：数据面解出来的与 Pod 里的校验子对得上
    assert_eq!(row.execd_token_hash, warm.execd_token_hash);
    let credential = h.credential(&view.id, 44772).await;
    let OpensandboxTarget::Upstream { execd_token, .. } = h
        .authorize(&view.id, 44772, &credential)
        .await
        .expect("authorized")
    else {
        panic!("a claimed sandbox is forwarded to its pod");
    };
    assert_eq!(sha256_hex(&execd_token), row.execd_token_hash);

    // 池子空了；之后的续期走普通的路径
    assert!(warm_rows(&h).is_empty());
    let renewed = h
        .manager
        .renew_expiration(
            &h.principal,
            &view.id,
            view.expires_at.unwrap() + chrono::Duration::seconds(60),
        )
        .await
        .expect("renew");
    assert!(renewed > view.expires_at.unwrap());
}

/// 保温实例是按模板默认规格建的（Guaranteed，改不了）：自己指定规格的请求走冷启动；
/// 显式要的正好是默认规格时照样命中。
#[tokio::test]
async fn only_requests_for_the_default_size_take_from_the_pool() {
    let h = Harness::warm(1).await;
    let warm = warm_ready(&h, WARM_ID, 1).await;

    let sized = OpensandboxCreateRequest {
        cpu_millicores: Some(500),
        memory_mib: Some(1024),
        ..request()
    };
    let view = h
        .manager
        .create(&h.principal, sized)
        .await
        .expect("cold start");
    assert_ne!(view.id, warm.sandbox_id);
    assert_eq!(h.runtime.pod_count(), 2);
    let untouched = h.row(&warm.sandbox_id).await;
    assert_eq!(untouched.desired_state, OpensandboxInstanceState::WarmReady);
    assert_eq!(untouched.key_id, None);
    assert_eq!(untouched.instance_revision, warm.instance_revision);
    assert!(h.runtime.deadline_patches().is_empty());

    let same = OpensandboxCreateRequest {
        cpu_millicores: Some(1000),
        memory_mib: Some(2048),
        ..request()
    };
    let view = h.manager.create(&h.principal, same).await.expect("claim");
    assert_eq!(view.id, warm.sandbox_id);
}

#[tokio::test]
async fn instances_that_cannot_be_claimed_are_left_alone() {
    let h = Harness::warm(1).await;
    // 别的修订：模板升修订号之前的
    warm_ready(&h, "w-old", 2).await;
    // 闲置已到期：认领要把 Pod 的截止时间往下调，对它反而是往上调，K8s 会拒
    warm_ready(&h, "w-idle", 1).await;
    h.store.expire_now("w-idle");
    // 别的模板
    warm_ready(&h, "w-foreign", 1).await;
    h.store
        .edit_row("w-foreign", |row| row.template_id = "osb-other".to_string());

    let view = create(&h).await.expect("cold start");
    assert!(
        !["w-old", "w-idle", "w-foreign"].contains(&view.id.as_str()),
        "{}",
        view.id
    );
    assert_eq!(h.runtime.pod_count(), 4);
    for id in ["w-old", "w-idle", "w-foreign"] {
        let row = h.row(id).await;
        assert_eq!(
            row.desired_state,
            OpensandboxInstanceState::WarmReady,
            "{id}"
        );
        assert_eq!(row.key_id, None, "{id}");
    }
    assert!(h.runtime.deadline_patches().is_empty());
}

/// 保温期间 Pod 没了：认领之前就跳过（不落库、不收走），回落冷启动；行留给回收器。
#[tokio::test]
async fn a_warm_instance_whose_pod_is_gone_is_skipped_without_claiming_it() {
    let h = Harness::warm(1).await;
    let warm = warm_ready(&h, WARM_ID, 1).await;
    h.runtime.forget_pod(WARM_ID);

    let view = create(&h).await.expect("cold start");
    assert_ne!(view.id, warm.sandbox_id);
    let row = h.row(&warm.sandbox_id).await;
    assert_eq!(
        row.desired_state,
        OpensandboxInstanceState::WarmReady,
        "没有认领，也没有收走"
    );
    assert_eq!(row.key_id, None);
    assert_eq!(row.instance_revision, warm.instance_revision, "没有写库");
    assert!(h.runtime.deadline_patches().is_empty());

    // 回收器按"Pod 已不在"收走它
    h.manager.sweep().await;
    let row = h.row(&warm.sandbox_id).await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Failed);
    assert_eq!(
        row.failure_reason.as_deref(),
        Some("warm instance lost its pod")
    );
}

/// 闲置窗口只剩不到"就绪耗时"时，认领要求把 Pod 的截止时间往上调（K8s 会拒）：跳过它，
/// 不认领也不收走；闲置到期时由回收器正常收。
#[tokio::test]
async fn an_instance_too_close_to_its_idle_expiry_is_left_to_the_idle_reaper() {
    let h = Harness::warm(1).await;
    let warm = warm_ready(&h, WARM_ID, 1).await;
    // 保温时就绪慢（花了 5 秒），闲置又过了 595 秒：闲置窗口 600 秒还没到，Pod 却已经运行了 605 秒。
    h.runtime.age_pod(WARM_ID, 605);

    let view = create(&h).await.expect("cold start");
    assert_ne!(view.id, warm.sandbox_id);
    let row = h.row(&warm.sandbox_id).await;
    assert_eq!(
        row.desired_state,
        OpensandboxInstanceState::WarmReady,
        "留给回收器"
    );
    assert!(h.runtime.deadline_patches().is_empty(), "没有尝试下调");

    // 闲置到期：正常回收，不算失败
    h.store.expire_now(&warm.sandbox_id);
    h.manager.sweep().await;
    let row = h.row(&warm.sandbox_id).await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Terminated);
    assert_eq!(row.failure_reason, None);
}

/// 并发的两个 create 抢同一个实例：CAS 只让一个赢。输的那个换下一个，没有下一个就冷启动；
/// 保温实例本身不受影响。
#[tokio::test]
async fn a_claim_that_loses_the_cas_race_moves_on_to_the_next_instance() {
    let h = Harness::warm(2).await;
    let oldest = warm_ready(&h, "w-a", 1).await;
    let second = warm_ready(&h, "w-b", 1).await;
    // 最旧的那个在 CAS 之前被别人动过（并发的 create 抢先）
    h.store.conflict_cas(1);

    let view = create(&h).await.expect("claim");
    assert_eq!(view.id, second.sandbox_id);
    let raced = h.row(&oldest.sandbox_id).await;
    assert_eq!(raced.desired_state, OpensandboxInstanceState::WarmReady);
    assert_eq!(raced.key_id, None);

    // 它还在池子里，下一次 create 接着认领
    let view = create(&h).await.expect("claim");
    assert_eq!(view.id, oldest.sandbox_id);
}

#[tokio::test]
async fn a_claim_that_loses_the_only_candidate_falls_back_to_a_cold_start() {
    let h = Harness::warm(1).await;
    let warm = warm_ready(&h, WARM_ID, 1).await;
    h.store.conflict_cas(1);

    let view = create(&h).await.expect("cold start");
    assert_ne!(view.id, warm.sandbox_id);
    assert_eq!(
        h.row(&warm.sandbox_id).await.desired_state,
        OpensandboxInstanceState::WarmReady
    );
}

/// 一种"认领落库之后出岔子"的注入：名字、怎么弄坏它、行上应当留下的原因。
type ClaimFailure<'a> = (&'a str, fn(&Harness), &'a str);

/// 认领落库之后才做的事可能失败：保温期间 Pod 没了、变的不健康了，或者 K8s 拒了。
/// 一律回收这个实例、回落冷启动；调用方只会觉得这一次慢了一点。
#[tokio::test]
async fn a_claim_that_fails_after_the_cas_gives_the_instance_up_and_starts_cold() {
    let cases: [ClaimFailure<'_>; 5] = [
        (
            "the deadline patch is rejected",
            |h| h.runtime.deadline_patch_errors(1),
            "the warm pod's deadline cannot be shortened",
        ),
        (
            "the env file upload fails",
            |h| h.runtime.upload_failures(500, 1),
            "env file upload answered 500",
        ),
        (
            "execd stopped checking tokens",
            |h| h.runtime.set_execd(WARM_ID, Execd::NoAuth),
            "execd answered 200 to an invalid access token on claim",
        ),
        (
            "execd rejects every token",
            |h| h.runtime.set_execd(WARM_ID, Execd::RejectsAll),
            "execd answered 401 to its own access token on claim",
        ),
        (
            "execd stopped answering",
            |h| h.runtime.set_execd(WARM_ID, Execd::Silent),
            "execd cannot be reached on claim",
        ),
    ];
    for (what, inject, reason) in cases {
        let h = Harness::warm(1).await;
        let warm = warm_ready(&h, WARM_ID, 1).await;
        inject(&h);

        let view = create(&h).await.unwrap_or_else(|error| {
            panic!("{what}: create must fall back to a cold start, got {error}")
        });
        assert_ne!(view.id, warm.sandbox_id, "{what}: 换了一个新实例");
        assert_eq!(view.state, OpensandboxInstanceState::Running, "{what}");
        let row = h.row(&warm.sandbox_id).await;
        assert_eq!(
            row.desired_state,
            OpensandboxInstanceState::Failed,
            "{what}: 出问题的保温实例被回收"
        );
        assert!(
            row.failure_reason
                .as_deref()
                .is_some_and(|stored| stored.contains(reason)),
            "{what}: {:?}",
            row.failure_reason
        );
        assert!(h.runtime.pod_of(WARM_ID).is_none(), "{what}: Pod 收走");
        assert!(
            h.store.list_warm_ready().await.unwrap().is_empty(),
            "{what}: 池子里没有它了"
        );
        assert_eq!(h.runtime.pod_count(), 1, "{what}: 只剩冷启动的那一个 Pod");
        assert_eq!(
            row.tenant_id, "tenant-a",
            "{what}: 认领已经落库，这是租户的一次失败的创建"
        );
    }
}

/// 认领到一半卡住（下调 Pod 截止时间那一步不返回）：到了预算就放手，那一行当场收回来，
/// 冷启动的预算完整地留给冷启动。
#[tokio::test(start_paused = true)]
async fn a_claim_that_exceeds_its_budget_gives_the_instance_up_and_starts_cold() {
    let h = Harness::warm(1).await;
    let warm = warm_ready(&h, WARM_ID, 1).await;
    h.runtime.hang_deadline_patches();

    let view = create(&h).await.expect("falls back to a cold start");
    assert_ne!(view.id, warm.sandbox_id);
    assert_eq!(view.state, OpensandboxInstanceState::Running);
    assert_eq!(h.runtime.pod_count(), 1, "只留下冷启动的那一个 Pod");

    let row = h.row(&warm.sandbox_id).await;
    assert_eq!(
        row.desired_state,
        OpensandboxInstanceState::Failed,
        "不等回收器：当场收回"
    );
    assert_eq!(
        row.failure_reason.as_deref(),
        Some("warm claim exceeded its budget")
    );
    assert!(h.runtime.pod_of(WARM_ID).is_none());
    assert!(h.store.list_warm_ready().await.unwrap().is_empty());
}

/// 超时恰好落在"落 Running 已提交、结果还没读回"的瞬间：收回对已经 Running 的实例同样生效，
/// 不会留下一个调用方并不知道 id 的沙箱。
#[tokio::test]
async fn an_abandoned_claim_takes_the_instance_back_even_if_it_reached_running() {
    let h = Harness::warm(1).await;
    let warm = warm_ready(&h, WARM_ID, 1).await;
    let view = create(&h).await.expect("claim");
    assert_eq!(view.id, warm.sandbox_id);
    assert_eq!(view.state, OpensandboxInstanceState::Running);

    super::super::lifecycle::revoke_owned(
        &h.manager,
        &h.principal,
        &view.id,
        Some("warm claim exceeded its budget"),
    )
    .await
    .expect("given up");
    let row = h.row(&view.id).await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Failed);
    assert_eq!(
        row.failure_reason.as_deref(),
        Some("warm claim exceeded its budget")
    );
    assert!(h.runtime.pod_of(WARM_ID).is_none());
}
