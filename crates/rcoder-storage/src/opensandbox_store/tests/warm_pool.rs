//! 温池用到的存储操作（PG）：就绪、水位、认领的 CAS，以及没有主的实例也能被撤销。

use shared_types::sandbox::{
    ClaimWarm, OpensandboxInstanceRecord, OpensandboxInstanceState, OpensandboxStore,
};

use super::{Fixture, assert_conflict};
use crate::pg::test_support;

const NOW: i64 = 1_700_000_000_000_000;
const TENANT: &str = "tenant-b";

fn claim(sandbox_id: &str, expected_revision: i64) -> ClaimWarm {
    ClaimWarm {
        sandbox_id: sandbox_id.to_string(),
        expected_revision,
        tenant_id: TENANT.to_string(),
        key_id: "key-2".to_string(),
        env: vec![("K".to_string(), "V".to_string())],
        metadata: [("team".to_string(), "core".to_string())]
            .into_iter()
            .collect(),
        expires_at_us: NOW + 600_000_000,
        hard_deadline_us: NOW + 3_600_000_000,
        create_deadline_us: NOW + 25_000_000,
    }
}

/// 保温实例不挂任何 key；key 列可空，读回来还是 `None`。
async fn warm_record(fixture: &Fixture, sandbox_id: &str) -> OpensandboxInstanceRecord {
    let mut record = Fixture::instance(sandbox_id, "_warm_pool");
    record.key_id = None;
    let inserted = fixture.store.insert_instance(&record).await.unwrap();
    assert_eq!(inserted.key_id, None);
    inserted
}

#[tokio::test]
async fn a_warm_instance_becomes_ready_is_listed_and_is_claimed_once() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let fixture = Fixture::seeded(&dsn, "warm_claim").await;
    fixture
        .store
        .seed_api_key(&Fixture::key("key-2", "hash-of-key-2"))
        .await
        .unwrap();
    warm_record(&fixture, "warm1").await;

    // 还没就绪：不在水位里，也认领不了
    assert!(fixture.store.list_warm_ready().await.unwrap().is_empty());
    assert_conflict(
        fixture.store.claim_warm(&claim("warm1", 1)).await,
        "Pending 不能认领",
    );

    let ready = fixture
        .store
        .mark_warm_ready("warm1", 1, Some("uid-9"), NOW + 600_000_000)
        .await
        .unwrap();
    assert_eq!(ready.desired_state, OpensandboxInstanceState::WarmReady);
    assert_eq!(
        (
            ready.instance_revision,
            ready.pod_uid.as_deref(),
            ready.expires_at_us,
        ),
        (2, Some("uid-9"), Some(NOW + 600_000_000))
    );
    assert_eq!(ready.ready_at_us, None, "还没对任何租户就绪");
    assert!(!ready.desired_state.terminal());
    assert_conflict(
        fixture.store.mark_warm_ready("warm1", 1, None, NOW).await,
        "版本号已变",
    );
    assert_eq!(
        fixture
            .store
            .list_warm_ready()
            .await
            .unwrap()
            .iter()
            .map(|record| record.sandbox_id.as_str())
            .collect::<Vec<_>>(),
        ["warm1"],
        "水位里有它",
    );
    assert!(
        fixture
            .store
            .list_non_terminal()
            .await
            .unwrap()
            .iter()
            .any(|record| record.sandbox_id == "warm1"),
        "非终态扫描（回收器、重启对账）也要看到它",
    );

    // 认领：一条语句写全租户数据，回到 Pending
    let claimed = fixture.store.claim_warm(&claim("warm1", 2)).await.unwrap();
    assert_eq!(claimed.desired_state, OpensandboxInstanceState::Pending);
    assert_eq!(claimed.instance_revision, 3);
    assert_eq!(claimed.tenant_id, TENANT);
    assert_eq!(claimed.key_id.as_deref(), Some("key-2"));
    assert_eq!(claimed.env, vec![("K".to_string(), "V".to_string())]);
    assert_eq!(claimed.metadata["team"], "core");
    assert_eq!(
        (
            claimed.expires_at_us,
            claimed.hard_deadline_us,
            claimed.create_deadline_us,
        ),
        (
            Some(NOW + 600_000_000),
            Some(NOW + 3_600_000_000),
            NOW + 25_000_000
        )
    );
    // 规格与镜像沿用保温时的（模板默认规格）
    assert_eq!((claimed.cpu_millicores, claimed.memory_mib), (1000, 2048));

    // 同一次认领重放（版本号已变）→ 冲突，行不动；只有 WarmReady 才能认领
    assert_conflict(
        fixture.store.claim_warm(&claim("warm1", 2)).await,
        "认领只能成功一次",
    );
    assert_eq!(fixture.state("warm1").await.instance_revision, 3);

    // 认领之后走普通的 Pending → Running
    let running = fixture
        .store
        .mark_running("warm1", 3, Some("uid-9"), NOW + 1, NOW + 600_000_000)
        .await
        .unwrap();
    assert_eq!(running.desired_state, OpensandboxInstanceState::Running);
    assert!(fixture.store.list_warm_ready().await.unwrap().is_empty());
    fixture.cleanup().await;
}

/// 闲置到期、模板升修订号：保温实例没有租户，照样能撤销并终态化。
#[tokio::test]
async fn a_warm_instance_without_an_owner_can_be_revoked() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let fixture = Fixture::seeded(&dsn, "warm_revoke").await;
    warm_record(&fixture, "warm1").await;
    fixture
        .store
        .mark_warm_ready("warm1", 1, Some("uid-9"), NOW + 600_000_000)
        .await
        .unwrap();

    let revoked = fixture
        .store
        .revoke("warm1", 2, Some("warm instance expired"))
        .await
        .unwrap();
    assert_eq!(revoked.desired_state, OpensandboxInstanceState::Stopping);
    assert_eq!(revoked.revoke_generation, 2);
    assert_eq!(revoked.expires_at_us, Some(0));
    assert_eq!(revoked.key_id, None);

    // 带着原因终态化 → Failed（Pod 没了、旧修订回收都是这样）
    let failed = fixture
        .store
        .finish(
            "warm1",
            3,
            OpensandboxInstanceState::Failed,
            revoked.failure_reason.as_deref(),
        )
        .await
        .unwrap();
    assert_eq!(failed.desired_state, OpensandboxInstanceState::Failed);
    assert!(fixture.store.list_warm_ready().await.unwrap().is_empty());
    fixture.cleanup().await;
}
