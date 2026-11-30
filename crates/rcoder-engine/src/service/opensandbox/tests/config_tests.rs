//! 组装期的配置校验，以及配置驱动的种子。

use std::sync::Arc;

use shared_types::sandbox::{OpensandboxControl, OpensandboxStore, codes, sha256_hex};

use super::{FakeRuntime, Harness, IMAGE, MemoryStore, OpensandboxManager};
use crate::config::{
    OpensandboxApiKeySeed, OpensandboxCredentialKeySeed, OpensandboxSandboxConfig,
    OpensandboxTemplateSeed,
};

const OTHER_SIGNING_KEY: &str = "signing-key-two-that-is-long-enough-0123456789";

fn changed(mutate: impl FnOnce(&mut OpensandboxSandboxConfig)) -> OpensandboxSandboxConfig {
    let mut config = Harness::config(5, 1);
    mutate(&mut config);
    config
}

fn credential(key_id: &str, secret: &str) -> OpensandboxCredentialKeySeed {
    OpensandboxCredentialKeySeed {
        key_id: key_id.to_string(),
        secret: secret.into(),
    }
}

fn key_seed(key_id: &str, tenant_id: &str, secret: &str) -> OpensandboxApiKeySeed {
    OpensandboxApiKeySeed {
        key_id: key_id.to_string(),
        tenant_id: tenant_id.to_string(),
        secret: secret.into(),
    }
}

fn template(template_id: &str, enabled: bool) -> OpensandboxTemplateSeed {
    OpensandboxTemplateSeed {
        template_id: template_id.to_string(),
        enabled,
        image: IMAGE.to_string(),
        ..Default::default()
    }
}

/// 组装必须失败，返回失败原因。
fn rejected(config: &OpensandboxSandboxConfig, what: &str) -> String {
    match OpensandboxManager::new(
        Arc::new(MemoryStore::default()),
        Arc::new(FakeRuntime::default()),
        config,
        Arc::new(crate::service::test_support::FixedWarmPoolOwnership(true)),
    ) {
        Err(error) => error,
        Ok(_) => panic!("{what}: 这份配置应当被拒绝"),
    }
}

/// 每一条规则都要在组装时拦下来，并指出是 `opensandbox_sandbox` 的哪一项。
#[test]
fn invalid_configuration_is_rejected_at_assembly() {
    let cases: Vec<(&str, OpensandboxSandboxConfig)> = vec![
        (
            "token key is not hex",
            changed(|c| c.token_key_hex = "zz".into()),
        ),
        (
            "token key has the wrong length",
            changed(|c| c.token_key_hex = "00".repeat(16).into()),
        ),
        (
            "no signing key",
            changed(|c| c.credential_keys = Vec::new()),
        ),
        (
            "signing key id contains a dot",
            changed(|c| c.credential_keys[0].key_id = "k.1".to_string()),
        ),
        (
            "signing key id is empty",
            changed(|c| {
                c.credential_keys[0].key_id = String::new();
                c.active_credential_key_id = String::new();
            }),
        ),
        (
            "signing key secret is too short",
            changed(|c| c.credential_keys[0].secret = "short".into()),
        ),
        (
            "duplicate signing key id",
            changed(|c| c.credential_keys.push(credential("k1", OTHER_SIGNING_KEY))),
        ),
        (
            "active signing key is not configured",
            changed(|c| c.active_credential_key_id = "k9".to_string()),
        ),
        (
            "empty authority",
            changed(|c| c.endpoint_authority = String::new()),
        ),
        (
            "authority with a scheme",
            changed(|c| c.endpoint_authority = "http://rcoder.example:8089".to_string()),
        ),
        (
            "authority with a trailing slash",
            changed(|c| c.endpoint_authority = "rcoder.example:8089/".to_string()),
        ),
        (
            "authority with whitespace",
            changed(|c| c.endpoint_authority = "rcoder.example:8089 ".to_string()),
        ),
        (
            "authority with a query",
            changed(|c| c.endpoint_authority = "rcoder.example:8089?x=1".to_string()),
        ),
        (
            "api key without a tenant",
            changed(|c| c.api_keys[0].tenant_id = String::new()),
        ),
        (
            "duplicate api key id",
            changed(|c| c.api_keys.push(key_seed("key-1", "tenant-c", "secret-c"))),
        ),
        (
            "two api keys sharing a secret",
            changed(|c| c.api_keys.push(key_seed("key-3", "tenant-c", "secret-a"))),
        ),
        (
            "template without an id",
            changed(|c| c.templates[0].template_id = String::new()),
        ),
        (
            "template without an image",
            changed(|c| c.templates[0].image = String::new()),
        ),
        (
            "template with execd port 0",
            changed(|c| c.templates[0].execd_port = 0),
        ),
        (
            "template default cpu above the maximum",
            changed(|c| c.templates[0].default_cpu_millicores = 4_001),
        ),
        (
            "template default cpu of zero",
            changed(|c| c.templates[0].default_cpu_millicores = 0),
        ),
        (
            "template default memory above the maximum",
            changed(|c| c.templates[0].default_memory_mib = 8_193),
        ),
        (
            "template default memory of zero",
            changed(|c| c.templates[0].default_memory_mib = 0),
        ),
        (
            "template ttl below the minimum",
            changed(|c| c.templates[0].ttl_max_seconds = 59),
        ),
        (
            "bootstrap port in allowed ports",
            changed(|c| c.allowed_ports.push(18080)),
        ),
        (
            "port zero in allowed ports",
            changed(|c| c.allowed_ports.push(0)),
        ),
        (
            "zero create budget",
            changed(|c| c.create_budget_seconds = 0),
        ),
    ];
    for (what, config) in &cases {
        let error = rejected(config, what);
        assert!(error.contains("opensandbox_sandbox"), "{what}: {error}");
    }
    assert!(
        OpensandboxManager::new(
            Arc::new(MemoryStore::default()),
            Arc::new(FakeRuntime::default()),
            &Harness::config(5, 1),
            Arc::new(crate::service::test_support::FixedWarmPoolOwnership(true)),
        )
        .is_ok(),
        "基线配置合法"
    );
}

/// 种子以配置为准，可以重复执行：换 secret、停用模板之后不必重启语义就生效。
#[tokio::test]
async fn seeding_follows_the_configuration_and_can_be_repeated() {
    let mut config = Harness::config(5, 1);
    let h = Harness::with_config(config.clone()).await;

    let key = h
        .store
        .find_api_key_by_hash(&sha256_hex("secret-a"))
        .await
        .unwrap()
        .expect("api key is seeded");
    assert_eq!(
        (key.tenant_id.as_str(), key.key_id.as_str()),
        ("tenant-a", "key-1")
    );
    assert_eq!(key.public_prefix, "secret-a", "只留前 8 位供人辨认");
    assert!(key.created_at_us > 0);
    assert!(
        h.store
            .find_api_key_by_hash(&sha256_hex("secret-a "))
            .await
            .unwrap()
            .is_none(),
        "库里只有摘要，不是明文"
    );

    let base = h
        .store
        .get_template("osb-base")
        .await
        .unwrap()
        .expect("enabled template");
    assert_eq!(base.image, IMAGE);
    assert_eq!(base.revision, 1);
    assert_eq!(base.execd_port, 44772);
    assert_eq!(base.runtime_class, None);
    assert_eq!(
        (
            base.default_cpu_millicores,
            base.default_memory_mib,
            base.max_cpu_millicores,
            base.max_memory_mib,
            base.ttl_max_seconds,
        ),
        (1000, 2048, 4000, 8192, 3600),
    );
    assert!(
        h.store.get_template("osb-off").await.unwrap().is_none(),
        "停用的模板对外不存在"
    );

    config.api_keys[0].secret = "secret-a2".into();
    config.templates = vec![template("osb-base", false), template("osb-off", true)];
    let manager = h.reassemble(&config);
    manager.seed_registry(&config).await.expect("reseed");

    assert!(
        h.store
            .find_api_key_by_hash(&sha256_hex("secret-a"))
            .await
            .unwrap()
            .is_none(),
        "换过的 secret 立刻失效"
    );
    let rotated = h
        .store
        .find_api_key_by_hash(&sha256_hex("secret-a2"))
        .await
        .unwrap()
        .expect("new secret is seeded");
    assert_eq!(
        (rotated.tenant_id.as_str(), rotated.key_id.as_str()),
        ("tenant-a", "key-1")
    );
    assert!(h.store.get_template("osb-base").await.unwrap().is_none());
    assert!(h.store.get_template("osb-off").await.unwrap().is_some());

    let disabled = h
        .manager
        .create(&h.principal, Harness::request("osb-base"))
        .await
        .expect_err("disabled template");
    assert_eq!(
        (disabled.status, disabled.code),
        (400, codes::INVALID_PARAMETER)
    );
}

/// 配置改了镜像却没升修订号：种子报冲突，错误里带配置路径、修订号与两边的内容。
/// 以前这一步被静默吞掉，沙箱会一直起旧镜像。
#[tokio::test]
async fn seeding_refuses_a_changed_template_that_kept_its_revision() {
    let mut config = Harness::config(5, 1);
    let h = Harness::with_config(config.clone()).await;

    // 第一条改了镜像没升修订号；第二条本来是合法的启停变更
    config.templates[0].image = "registry/other:image:v9".to_string();
    config.templates[1].enabled = true;
    let error = h
        .reassemble(&config)
        .seed_registry(&config)
        .await
        .expect_err("image changed without a revision bump");
    assert!(
        error.starts_with("opensandbox_sandbox.templates: \"osb-base\":"),
        "{error}"
    );
    assert!(error.contains("revision 1 is immutable"), "{error}");
    assert!(
        error.contains(&format!(
            "image: configuration \"registry/other:image:v9\", database \"{IMAGE}\""
        )),
        "{error}"
    );
    assert!(
        error.ends_with("bump the template revision to publish the change"),
        "{error}"
    );

    // 这一条没动：模板还是原来的镜像。排在它后面的模板也没被种进去
    let base = h
        .store
        .get_template("osb-base")
        .await
        .unwrap()
        .expect("revision 1 is untouched");
    assert_eq!((base.revision, base.image.as_str()), (1, IMAGE));
    assert!(h.store.get_template("osb-off").await.unwrap().is_none());

    // 升了修订号才生效，后面的模板跟着种进去
    config.templates[0].revision = 2;
    h.reassemble(&config)
        .seed_registry(&config)
        .await
        .expect("new revision");
    let current = h
        .store
        .get_template("osb-base")
        .await
        .unwrap()
        .expect("enabled template");
    assert_eq!(
        (current.revision, current.image.as_str()),
        (2, "registry/other:image:v9")
    );
    assert!(h.store.get_template("osb-off").await.unwrap().is_some());
}

/// 头行跟着配置走：同号同内容只翻启停、不报冲突；回退到历史修订也生效。
#[tokio::test]
async fn seeding_moves_the_head_without_touching_revisions() {
    let mut config = Harness::config(5, 1);
    config.templates.truncate(1);
    let h = Harness::with_config(config.clone()).await;

    config.templates[0].enabled = false;
    h.reassemble(&config)
        .seed_registry(&config)
        .await
        .expect("same content, disabled");
    assert!(h.store.get_template("osb-base").await.unwrap().is_none());

    config.templates[0].revision = 2;
    config.templates[0].image = "registry/base:v2".to_string();
    config.templates[0].enabled = true;
    h.reassemble(&config)
        .seed_registry(&config)
        .await
        .expect("revision 2");
    assert_eq!(
        h.store
            .get_template("osb-base")
            .await
            .unwrap()
            .unwrap()
            .image,
        "registry/base:v2"
    );

    // 回退：修订 1 的内容与库里一致，头回到修订 1
    config.templates[0].revision = 1;
    config.templates[0].image = IMAGE.to_string();
    h.reassemble(&config)
        .seed_registry(&config)
        .await
        .expect("rollback to revision 1");
    assert_eq!(
        h.store
            .get_template("osb-base")
            .await
            .unwrap()
            .unwrap()
            .image,
        IMAGE
    );
}
