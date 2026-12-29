//! 模板种子的 PG 用例：修订行不可变，头行跟着配置走。

use shared_types::sandbox::{OpensandboxStore, SandboxStoreError};

use super::Fixture;
use crate::pg::test_support;

/// 头行以配置为准：同号同内容是幂等重放，推进修订、启停、回退到历史修订都生效。
#[tokio::test]
async fn template_seed_follows_config_for_the_head() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let fixture = Fixture::new(&dsn, "tpl_head").await;
    fixture
        .store
        .seed_template(&Fixture::spec("osb-base", 1, "image:v1"), true)
        .await
        .unwrap();
    // 原样重放：不报错，不多出行
    fixture
        .store
        .seed_template(&Fixture::spec("osb-base", 1, "image:v1"), true)
        .await
        .unwrap();
    let current = fixture
        .store
        .get_template("osb-base")
        .await
        .unwrap()
        .expect("enabled template");
    assert_eq!((current.revision, current.image.as_str()), (1, "image:v1"));
    assert_eq!(fixture.store.list_templates().await.unwrap().len(), 1);

    fixture
        .store
        .seed_template(&Fixture::spec("osb-base", 2, "image:v2"), true)
        .await
        .unwrap();
    let current = fixture
        .store
        .get_template("osb-base")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((current.revision, current.image.as_str()), (2, "image:v2"));
    assert_eq!(fixture.store.list_templates().await.unwrap().len(), 1);

    // 配置里回退到历史修订：内容与库里一致，头跟着回去
    fixture
        .store
        .seed_template(&Fixture::spec("osb-base", 1, "image:v1"), true)
        .await
        .unwrap();
    let current = fixture
        .store
        .get_template("osb-base")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((current.revision, current.image.as_str()), (1, "image:v1"));

    // 配置里停用：get 与 list 都不再给出它；重新启用后仍在
    fixture
        .store
        .seed_template(&Fixture::spec("osb-base", 1, "image:v1"), false)
        .await
        .unwrap();
    assert!(
        fixture
            .store
            .get_template("osb-base")
            .await
            .unwrap()
            .is_none()
    );
    assert!(fixture.store.list_templates().await.unwrap().is_empty());
    fixture
        .store
        .seed_template(&Fixture::spec("osb-base", 1, "image:v1"), true)
        .await
        .unwrap();
    assert_eq!(
        fixture
            .store
            .get_template("osb-base")
            .await
            .unwrap()
            .unwrap()
            .revision,
        1
    );
    assert!(
        fixture
            .store
            .get_template("no-such-template")
            .await
            .unwrap()
            .is_none()
    );
    fixture.cleanup().await;
}

/// 修订行不可变：同号但内容与库里不同 → 冲突，库里已有的修订与头都不动。
/// 这是"换了镜像却忘升修订号"：以前被静默吞掉，沙箱会一直起旧镜像且没有任何报错。
#[tokio::test]
async fn template_seed_refuses_a_changed_revision_that_kept_its_number() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let fixture = Fixture::new(&dsn, "tpl_drift").await;
    fixture
        .store
        .seed_template(&Fixture::spec("osb-base", 1, "image:v1"), true)
        .await
        .unwrap();
    fixture
        .store
        .seed_template(&Fixture::spec("osb-base", 2, "image:v2"), true)
        .await
        .unwrap();

    let error = fixture
        .store
        .seed_template(&Fixture::spec("osb-base", 1, "image:changed"), true)
        .await
        .expect_err("same revision, different image");
    let SandboxStoreError::Conflict(message) = &error else {
        panic!("expected a conflict, got {error:?}");
    };
    assert!(message.contains("revision 1 is immutable"), "{message}");
    assert!(
        message.contains(r#"image: configuration "image:changed", database "image:v1""#),
        "{message}"
    );
    assert!(
        message.ends_with("bump the template revision to publish the change"),
        "{message}"
    );

    // 库里的修订 1 没被改写，头也还指着修订 2
    let current = fixture
        .store
        .get_template("osb-base")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((current.revision, current.image.as_str()), (2, "image:v2"));
    // 原内容重放成功（行还是 v1），头跟着回到修订 1
    fixture
        .store
        .seed_template(&Fixture::spec("osb-base", 1, "image:v1"), true)
        .await
        .unwrap();
    let current = fixture
        .store
        .get_template("osb-base")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((current.revision, current.image.as_str()), (1, "image:v1"));
    fixture.cleanup().await;
}

/// 冲突说明逐字段点名：每一项差异都要在报错里看得到，运维才知道配置里哪一项没升修订号。
#[tokio::test]
async fn template_seed_names_every_field_that_drifted() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let fixture = Fixture::new(&dsn, "drift_fields").await;
    fixture
        .store
        .seed_template(&Fixture::spec("osb-base", 1, "image:v1"), true)
        .await
        .unwrap();

    let mut configured = Fixture::spec("osb-base", 1, "image:v1");
    configured.image_digest = Some("sha256:abc".to_string());
    configured.execd_port = 44773;
    configured.runtime_class = Some("kata-clh-runtime-rs".to_string());
    configured.default_cpu_millicores = 500;
    configured.default_memory_mib = 1024;
    configured.max_cpu_millicores = 8000;
    configured.max_memory_mib = 16384;
    configured.ttl_max_seconds = 7200;
    let SandboxStoreError::Conflict(message) = fixture
        .store
        .seed_template(&configured, true)
        .await
        .expect_err("every field differs")
    else {
        panic!("expected a conflict");
    };
    for (field, shown) in [
        ("image_digest", r#"configuration "sha256:abc", database """#),
        ("execd_port", "configuration 44773, database 44772"),
        (
            "runtime_class",
            r#"configuration "kata-clh-runtime-rs", database """#,
        ),
        ("default_cpu_millicores", "configuration 500, database 1000"),
        ("default_memory_mib", "configuration 1024, database 2048"),
        ("max_cpu_millicores", "configuration 8000, database 4000"),
        ("max_memory_mib", "configuration 16384, database 8192"),
        ("ttl_max_seconds", "configuration 7200, database 3600"),
    ] {
        assert!(
            message.contains(&format!("{field}: {shown}")),
            "{field} not named in: {message}"
        );
    }
    assert!(
        !message.contains("image:"),
        "image did not change: {message}"
    );
    fixture.cleanup().await;
}

/// 带可选字段（digest、runtime_class）的修订原样重放不报冲突。
#[tokio::test]
async fn template_seed_is_idempotent_for_optional_fields() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let fixture = Fixture::new(&dsn, "tpl_opt").await;
    let mut spec = Fixture::spec("osb-base", 1, "image:v1");
    spec.image_digest = Some("sha256:abc".to_string());
    spec.runtime_class = Some("kata-clh-runtime-rs".to_string());
    fixture.store.seed_template(&spec, true).await.unwrap();
    fixture.store.seed_template(&spec, true).await.unwrap();
    let current = fixture
        .store
        .get_template("osb-base")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            current.image_digest.as_deref(),
            current.runtime_class.as_deref()
        ),
        (Some("sha256:abc"), Some("kata-clh-runtime-rs"))
    );
    fixture.cleanup().await;
}
