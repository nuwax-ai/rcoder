//! 温池的补水与排水：补到目标、在建的算进水位、失败退避、闲置回收、旧修订立刻回收、重启对账、
//! 补池器的任务体，以及保温实例在认领之前对租户不可见。

use std::sync::Arc;
use std::time::{Duration, Instant};

use docker_manager::runtime::k8s_sandbox::SandboxRuntime;
use shared_types::sandbox::{
    OpensandboxApiKeyRecord, OpensandboxControl, OpensandboxInstanceState, OpensandboxStore, codes,
    sha256_hex,
};

use super::super::warm::test_support::{backoff_state, reconcile};
use super::super::warm::{Backoff, WARM_POOL_TENANT};
use super::{
    FakeRuntime, Harness, IMAGE, MemoryStore, OpensandboxManager, still_starting, warm_ready,
    warm_rows,
};
use crate::config::OpensandboxSandboxConfig;

const MICROS_PER_SECOND: i64 = 1_000_000;

fn changed(mutate: impl FnOnce(&mut OpensandboxSandboxConfig)) -> OpensandboxSandboxConfig {
    let mut config = Harness::config(8, 1);
    mutate(&mut config);
    config
}

pub(super) async fn one_round(h: &Harness, backoff: &mut Backoff) {
    reconcile(&h.manager, backoff).await;
}

fn backoff_state_of(backoff: &Backoff) -> Option<(u32, Duration)> {
    backoff_state(backoff, "osb-base", 1)
}

#[tokio::test]
async fn the_pool_fills_up_to_the_target_and_then_stops() {
    let h = Harness::warm(2).await;
    one_round(&h, &mut Backoff::default()).await;

    let warm = warm_rows(&h);
    assert_eq!(warm.len(), 2);
    for record in &warm {
        assert_eq!(record.tenant_id, WARM_POOL_TENANT);
        assert_eq!(record.key_id, None, "保温实例不挂任何 key");
        assert!(
            record.env.is_empty() && record.metadata.is_empty(),
            "Pod 里没有任何租户数据"
        );
        assert_eq!(
            (record.template_id.as_str(), record.template_revision),
            ("osb-base", 1)
        );
        assert_eq!(
            (record.cpu_millicores, record.memory_mib),
            (1000, 2048),
            "按模板默认规格建"
        );
        assert_eq!(record.ready_at_us, None, "还没对任何租户就绪");
        assert_eq!(
            record.hard_deadline_us,
            Some(record.created_at_us + (600 + 3_600) * MICROS_PER_SECOND),
            "Pod 的截止时间按'闲置窗口 + 存活上限'给足"
        );
        let now = chrono::Utc::now().timestamp_micros();
        assert!(
            record
                .expires_at_us
                .is_some_and(|expires| expires > now && expires <= now + 600 * MICROS_PER_SECOND),
            "闲置窗口从就绪之后起算：{:?}",
            record.expires_at_us
        );

        let pod = h.runtime.pod_of(&record.sandbox_id).expect("pod");
        assert_eq!(pod.pod.image, IMAGE);
        assert_eq!(
            pod.pod.max_lifetime_seconds,
            600 + 3_600 + 8 + 120,
            "闲置窗口 + 存活上限 + 创建预算 + 余量"
        );
        let SandboxRuntime::ExecD { access_token_hash } = &pod.pod.runtime else {
            panic!("opensandbox pods run execd");
        };
        assert_eq!(access_token_hash, &record.execd_token_hash);
        assert_eq!(
            pod.pod.env,
            vec![(
                "EXECD_ENVS".to_string(),
                "/opt/opensandbox/.env".to_string()
            )],
            "Pod 的环境变量里只有 env 文件的位置"
        );
    }
    assert!(h.runtime.uploads().is_empty(), "保温时不写 env 文件");
    assert_eq!(
        (h.runtime.readiness_probes(), h.runtime.metrics_probes()),
        (4, 0),
        "建保温实例同样用轻量接口验令牌：每个带令牌、错令牌各一次"
    );

    // 再跑一轮：水位已满，不重复补
    one_round(&h, &mut Backoff::default()).await;
    assert_eq!(warm_rows(&h).len(), 2);
    assert_eq!(h.runtime.pod_count(), 2);
}

/// 建一个要几秒；"正在建"的不算进水位的话，下一个周期会把它当成缺口再补一个，池子溢出。
#[tokio::test]
async fn an_instance_that_is_still_starting_counts_toward_the_level() {
    let h = Harness::warm(2).await;
    still_starting(&h, "w-starting").await;
    one_round(&h, &mut Backoff::default()).await;

    assert_eq!(
        h.row("w-starting").await.desired_state,
        OpensandboxInstanceState::Pending,
        "补池器不碰在建的"
    );
    assert_eq!(warm_rows(&h).len(), 1, "只补了缺口的那一个");
    assert_eq!(h.runtime.pod_count(), 2);
}

/// 节点放不下的时候：留下一条 Failed 的行，然后退避；退避期内不再试，成功一次就清零。
#[tokio::test]
async fn a_failed_spawn_backs_off_and_recovers() {
    let h = Harness::warm(1).await;
    let mut backoff = Backoff::default();

    h.runtime.create_error("exceeded quota: requesting cpu=1");
    one_round(&h, &mut backoff).await;
    let row = h.row_of_only().await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Failed);
    assert!(
        row.failure_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("exceeded quota")),
        "{:?}",
        row.failure_reason
    );
    assert_eq!(h.runtime.pod_count(), 0);
    let (failures, wait) = backoff_state_of(&backoff).expect("backing off");
    assert_eq!(failures, 1);
    assert!(
        wait > Duration::ZERO && wait <= Duration::from_secs(1),
        "{wait:?}"
    );

    // 退避期内不再试，即使现在已经能建了
    h.runtime.recover_create();
    one_round(&h, &mut backoff).await;
    assert_eq!(h.store.all_rows().len(), 1, "退避期内没有新的尝试");

    // 退避期过：再试，又失败 → 等待时间翻倍
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    h.runtime.create_error("exceeded quota: requesting cpu=1");
    one_round(&h, &mut backoff).await;
    assert_eq!(h.store.all_rows().len(), 2);
    let (failures, wait) = backoff_state_of(&backoff).expect("still backing off");
    assert_eq!(failures, 2);
    assert!(
        wait > Duration::from_secs(1) && wait <= Duration::from_secs(2),
        "{wait:?}"
    );

    // 成功一次就清零
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    h.runtime.recover_create();
    one_round(&h, &mut backoff).await;
    assert_eq!(warm_rows(&h).len(), 1);
    assert_eq!(backoff_state_of(&backoff), None);
}

/// 退避只挡"新建"：退避期间超额的照裁、不再保温的照排——配置变了或并发补多了，要立刻收敛，
/// 不能等退避过去。
#[tokio::test]
async fn a_backed_off_template_still_trims_excess_and_drains_stale() {
    let h = Harness::warm(2).await;
    let mut backoff = Backoff::default();
    h.runtime.create_error("exceeded quota: requesting cpu=1");
    one_round(&h, &mut backoff).await;
    assert!(backoff_state_of(&backoff).is_some(), "没建起来，进了退避");
    h.runtime.recover_create();

    // 池子超过了目标（并存的两个进程各补各的留下的），另有一条旧修订的
    warm_ready(&h, "w-first", 1).await;
    warm_ready(&h, "w-second", 1).await;
    warm_ready(&h, "w-third", 1).await;
    warm_ready(&h, "w-old", 2).await;

    one_round(&h, &mut backoff).await;

    let kept = warm_rows(&h);
    assert_eq!(kept.len(), 2, "多出来的那一个裁掉了");
    assert!(kept.iter().all(|row| row.template_revision == 1));
    assert_eq!(
        h.row("w-old").await.desired_state,
        OpensandboxInstanceState::Terminated
    );
    assert!(
        backoff_state_of(&backoff).is_some(),
        "这一轮没有新建成功，退避不会被清掉"
    );
}

/// 闲置窗口过了没人认领：正常退役（Terminated，不带失败原因），Pod 收走。
#[tokio::test]
async fn an_idle_warm_instance_is_retired_when_its_window_passes() {
    let h = Harness::warm(1).await;
    warm_ready(&h, "w-idle", 1).await;

    h.manager.sweep().await;
    assert_eq!(
        h.row("w-idle").await.desired_state,
        OpensandboxInstanceState::WarmReady,
        "窗口没过不动它"
    );

    h.store.expire_now("w-idle");
    h.manager.sweep().await;
    let row = h.row("w-idle").await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Terminated);
    assert_eq!(row.failure_reason, None, "没人认领不是失败");
    assert!(h.runtime.pod_of("w-idle").is_none());
}

#[tokio::test]
async fn a_restart_keeps_live_warm_instances_and_fails_the_rest() {
    let h = Harness::warm(2).await;
    warm_ready(&h, "w-live", 1).await;
    warm_ready(&h, "w-dead", 1).await;
    still_starting(&h, "w-starting").await;
    h.runtime.forget_pod("w-dead");

    h.manager.recover().await;

    assert!(h.runtime.pod_of("w-live").is_some());
    assert_eq!(
        h.row("w-live").await.desired_state,
        OpensandboxInstanceState::WarmReady,
        "Pod 还在的原样留着"
    );
    let dead = h.row("w-dead").await;
    assert_eq!(dead.desired_state, OpensandboxInstanceState::Failed);
    assert_eq!(
        dead.failure_reason.as_deref(),
        Some("warm instance lost its pod")
    );
    let starting = h.row("w-starting").await;
    assert_eq!(
        starting.desired_state,
        OpensandboxInstanceState::Pending,
        "预算内的温池创建可能仍在另一个副本手里"
    );
    h.store.overdue_create("w-starting");
    h.manager.recover().await;
    let starting = h.row("w-starting").await;
    assert_eq!(starting.desired_state, OpensandboxInstanceState::Failed);
    assert_eq!(
        starting.failure_reason.as_deref(),
        Some("creation interrupted by a restart")
    );
}

/// 模板升了修订号、模板不再保温、温池整个关掉：旧的保温实例立刻回收，不等闲置窗口。
#[tokio::test]
async fn warm_instances_that_no_longer_belong_to_the_pool_are_drained_at_once() {
    let h = Harness::warm(1).await;
    warm_ready(&h, "w-keep", 1).await;
    warm_ready(&h, "w-old", 2).await;
    warm_ready(&h, "w-other", 1).await;
    h.store.edit_row("w-other", |row| {
        row.template_id = "osb-off".to_string();
    });

    one_round(&h, &mut Backoff::default()).await;
    assert_eq!(
        h.row("w-keep").await.desired_state,
        OpensandboxInstanceState::WarmReady
    );
    for drained in ["w-old", "w-other"] {
        let row = h.row(drained).await;
        assert_eq!(
            row.desired_state,
            OpensandboxInstanceState::Terminated,
            "{drained}"
        );
        assert!(h.runtime.pod_of(drained).is_none(), "{drained}");
    }
    assert_eq!(h.runtime.pod_count(), 1, "水位已满，不补");

    // 温池整个关掉：补池器启动时做一次清理就退出
    let mut off = Harness::warm_config(0);
    off.warm_pool.enabled = false;
    let manager = Arc::new(h.reassemble(&off));
    let (shutdown, _alive) = tokio::sync::broadcast::channel(1);
    manager.clone().run_replenisher(shutdown.subscribe()).await;
    assert!(warm_rows(&h).is_empty());
    assert_eq!(h.runtime.pod_count(), 0);
}

/// 补池器的任务体：启动后第一个周期立刻补；认领之后马上补，不等下一个周期（这里把周期设成 60 秒）。
#[tokio::test]
async fn the_replenisher_fills_the_pool_on_its_own_and_refills_right_after_a_claim() {
    let mut config = Harness::warm_config(1);
    config.warm_pool.replenish_interval_seconds = 60;
    let h = Harness::with_config(config).await;
    let (shutdown, _alive) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(h.manager.clone().run_replenisher(shutdown.subscribe()));

    let until = Instant::now() + Duration::from_secs(5);
    while warm_rows(&h).is_empty() && Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(warm_rows(&h).len(), 1, "第一个周期立刻就补");

    let first = warm_rows(&h)[0].sandbox_id.clone();
    let claimed = h.create(Harness::request("osb-base")).await.expect("claim");
    assert_eq!(claimed, first);
    let until = Instant::now() + Duration::from_secs(5);
    while warm_rows(&h).is_empty() && Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(warm_rows(&h).len(), 1, "认领之后马上补了一个");

    shutdown.send(()).expect("the replenisher is listening");
    task.await.expect("the replenisher stops on shutdown");
    assert_eq!(warm_rows(&h).len(), 1);
}

/// 保温实例没有主：租户的每个请求都当它不存在，直到被认领。
#[tokio::test]
async fn warm_instances_are_invisible_until_claimed() {
    let h = Harness::warm(1).await;
    let warm = warm_ready(&h, "w-hidden", 1).await;

    for principal in [&h.principal, &h.stranger] {
        let not_found = |error: shared_types::sandbox::OpensandboxError| {
            (error.status, error.code) == (404, codes::SANDBOX_NOT_FOUND)
        };
        assert!(not_found(
            h.manager
                .get(principal, &warm.sandbox_id)
                .await
                .expect_err("get")
        ));
        assert!(not_found(
            h.manager
                .kill(principal, &warm.sandbox_id)
                .await
                .expect_err("kill")
        ));
        assert!(not_found(
            h.manager
                .endpoint(principal, &warm.sandbox_id, 44772)
                .await
                .expect_err("endpoint")
        ));
        assert!(not_found(
            h.manager
                .patch_metadata(principal, &warm.sandbox_id, &Default::default())
                .await
                .expect_err("patch")
        ));
        assert!(not_found(
            h.manager
                .diagnostic_context(principal, &warm.sandbox_id)
                .await
                .expect_err("context")
        ));
        assert!(
            h.manager
                .list(
                    principal,
                    shared_types::sandbox::OpensandboxListQuery {
                        states: Vec::new(),
                        metadata: Vec::new(),
                        page: 1,
                        page_size: 20,
                    }
                )
                .await
                .expect("list")
                .items
                .is_empty()
        );
    }
    assert_eq!(
        h.row(&warm.sandbox_id).await.desired_state,
        OpensandboxInstanceState::WarmReady
    );

    // 万一有一把 key 落在了同名的租户上（组装会拒绝这种配置，这里绕过组装直接落库）：
    // 状态本身也拦着。
    h.store
        .seed_api_key(&OpensandboxApiKeyRecord {
            key_id: "rogue".to_string(),
            tenant_id: WARM_POOL_TENANT.to_string(),
            public_prefix: "rogue-se".to_string(),
            key_hash: sha256_hex("rogue-secret"),
            created_at_us: 0,
        })
        .await
        .expect("seed");
    let rogue = h
        .manager
        .authenticate("rogue-secret")
        .await
        .expect("authenticated");
    assert_eq!(rogue.tenant_id(), WARM_POOL_TENANT);
    assert!(
        h.manager.get(&rogue, &warm.sandbox_id).await.is_err(),
        "同名的租户也看不到它"
    );
    assert!(
        h.manager
            .list(
                &rogue,
                shared_types::sandbox::OpensandboxListQuery {
                    states: Vec::new(),
                    metadata: Vec::new(),
                    page: 1,
                    page_size: 20,
                }
            )
            .await
            .expect("list")
            .items
            .is_empty()
    );

    // 认领之后才对它的租户可见；对别的租户仍然不存在
    let claimed = h.create(Harness::request("osb-base")).await.expect("claim");
    assert_eq!(claimed, warm.sandbox_id);
    assert!(h.manager.get(&h.principal, &claimed).await.is_ok());
    assert!(h.manager.get(&rogue, &claimed).await.is_err());
}

#[test]
fn warm_pool_misconfiguration_is_rejected_at_assembly() {
    let cases: Vec<(OpensandboxSandboxConfig, &str)> = vec![
        (
            changed(|c| c.templates[0].warm_target = 2),
            "warm_target 2 requires opensandbox_sandbox.warm_pool.enabled = true",
        ),
        (
            changed(|c| {
                c.warm_pool.enabled = true;
                c.templates[0].warm_target = 1;
                c.templates[0].enabled = false;
            }),
            "warm_target is set but the template is disabled",
        ),
        (
            changed(|c| c.warm_pool.idle_ttl_seconds = 59),
            "idle_ttl_seconds must be at least 60",
        ),
        (
            changed(|c| c.warm_pool.replenish_interval_seconds = 0),
            "replenish_interval_seconds must be greater than 0",
        ),
        // 保温实例挂在系统租户名下：真的有 key 配到这个租户，它就能列出、销毁保温实例
        (
            {
                let mut config = Harness::warm_config(1);
                config.api_keys[0].tenant_id = "_warm_pool".to_string();
                config
            },
            "is reserved for the warm pool",
        ),
    ];
    for (index, (config, expected)) in cases.iter().enumerate() {
        match OpensandboxManager::new(
            Arc::new(MemoryStore::default()),
            Arc::new(FakeRuntime::default()),
            config,
            Arc::new(crate::service::test_support::FixedWarmPoolOwnership(true)),
        ) {
            Err(error) => assert!(error.contains(expected), "case {index}: {error}"),
            Ok(_) => panic!("case {index}: 这份配置应当被拒绝"),
        }
    }

    // 没给目标就是没开；开了总开关并给了目标才算开
    let plain = OpensandboxManager::new(
        Arc::new(MemoryStore::default()),
        Arc::new(FakeRuntime::default()),
        &Harness::config(8, 1),
        Arc::new(crate::service::test_support::FixedWarmPoolOwnership(true)),
    )
    .expect("valid config");
    assert!(!plain.warm_pool_enabled());
    let on = OpensandboxManager::new(
        Arc::new(MemoryStore::default()),
        Arc::new(FakeRuntime::default()),
        &Harness::warm_config(2),
        Arc::new(crate::service::test_support::FixedWarmPoolOwnership(true)),
    )
    .expect("valid config");
    assert!(on.warm_pool_enabled());
}

/// 滚动发布时两个 rcoder 进程各补各的，池子会超过目标：多出来的立刻收掉（先收到期最近的），
/// 不占着资源等闲置窗口。
#[tokio::test]
async fn an_overfull_pool_is_trimmed_back_to_the_target() {
    let mut config = Harness::warm_config(2);
    config.warm_pool.idle_ttl_seconds = 3_600;
    let h = Harness::with_config(config).await;
    warm_ready(&h, "w-first", 1).await;
    warm_ready(&h, "w-second", 1).await;
    let newest = warm_ready(&h, "w-newest", 1).await;
    // 再来一个模板升修订号留下的：它不属于"超额"，属于"不再保温"
    warm_ready(&h, "w-stale", 2).await;

    let mut lower = Harness::warm_config(1);
    lower.warm_pool.idle_ttl_seconds = 3_600;
    let manager = Arc::new(h.reassemble(&lower));
    let mut backoff = Backoff::default();
    reconcile(&manager, &mut backoff).await;

    let kept = h.row(&newest.sandbox_id).await;
    assert_eq!(
        kept.desired_state,
        OpensandboxInstanceState::WarmReady,
        "留下的是最新的那个"
    );
    for drained in ["w-first", "w-second", "w-stale"] {
        let after = h.row(drained).await;
        assert_eq!(
            after.desired_state,
            OpensandboxInstanceState::Terminated,
            "{drained}"
        );
        assert_eq!(after.failure_reason, None, "{drained}: 回收不是失败");
        assert!(h.runtime.pod_of(drained).is_none(), "{drained}: Pod 收走");
    }
    assert_eq!(h.runtime.pod_count(), 1);
    assert_eq!(warm_rows(&h).len(), 1, "水位回到目标，不补");
}
