//! 模板种子的 PG 用例：修订行不可变，头行跟着配置走。

use shared_types::sandbox::{OpensandboxStore, SandboxStoreError};

use super::Fixture;
use crate::pg::test_support;

/// 修订行不可变；头行以配置为准（推进修订、启停）。
#[tokio::test]
async fn template_seed_keeps_revisions_immutable_and_follows_config_for_the_head() {
    let Some(dsn) = test_support::test_dsn().await else {
        return;
    };
    let fixture = Fixture::new(&dsn, "template_seed").await;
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
            .image,
        "image:v1"
    );

    // 同号修订换了镜像：被忽略——改镜像必须升修订号
    fixture
        .store
        .seed_template(&Fixture::spec("osb-base", 1, "image:changed"), true)
        .await
        .unwrap();
    assert_eq!(
        fixture
            .store
            .get_template("osb-base")
            .await
            .unwrap()
            .unwrap()
            .image,
        "image:v1"
    );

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

    // 配置里停用：get 与 list 都不再给出它
    fixture
        .store
        .seed_template(&Fixture::spec("osb-base", 3, "image:v3"), false)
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
