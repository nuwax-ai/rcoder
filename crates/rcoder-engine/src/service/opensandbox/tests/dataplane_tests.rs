//! 数据面授权：代理凭据的签发与核对。

use shared_types::sandbox::{
    OpensandboxControl, OpensandboxDataPlane, OpensandboxTarget, codes, sha256_hex,
};

use super::Harness;

#[tokio::test]
async fn a_valid_credential_resolves_the_pod_and_the_execd_token() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    let credential = h.credential(&id, 44772).await;
    let row = h.row(&id).await;

    let OpensandboxTarget::Upstream {
        address,
        execd_token,
        env,
    } = h
        .authorize(&id, 44772, &credential)
        .await
        .expect("authorized")
    else {
        panic!("a real port resolves to an upstream target");
    };
    let pod = h.runtime.pod_of(&id).unwrap();
    assert_eq!(address, format!("{}:44772", pod.ip));
    assert_eq!(
        sha256_hex(&execd_token),
        row.execd_token_hash,
        "注入给 execd 的是实例自己的令牌"
    );
    assert_eq!(
        env,
        vec![("K".to_string(), "V".to_string())],
        "带上租户 env 供代理注入"
    );
}

#[tokio::test]
async fn credentials_are_bound_to_their_sandbox_and_port() {
    let h = Harness::new(5, 1).await;
    let first = h.create_ok().await;
    let second = h.create_ok().await;
    let credential = h.credential(&first, 44772).await;
    for (sandbox_id, port, what) in [
        (second.as_str(), 44772, "别人的沙箱"),
        (first.as_str(), 18080, "别的端口"),
    ] {
        let error = h
            .authorize(sandbox_id, port, &credential)
            .await
            .expect_err(what);
        assert_eq!(error.status, 401, "{what}: {}", error.message);
        assert_eq!(error.code, "MISSING_OR_INVALID_SECURE_ACCESS");
    }
}

#[tokio::test]
async fn malformed_or_forged_credentials_are_401() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    let credential = h.credential(&id, 44772).await;
    let forged = credential.replace(".44772.", ".44773.");
    for bad in [
        "",
        "not-a-token",
        &forged,
        "osbv1.a.opensandbox.1.2.3.k1.00",
    ] {
        let error = h.authorize(&id, 44772, bad).await.expect_err("rejected");
        assert_eq!(error.status, 401, "{bad:?}");
    }
}

#[tokio::test]
async fn revoked_or_expired_instances_reject_valid_credentials() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    let credential = h.credential(&id, 44772).await;
    h.store.expire_now(&id);
    let error = h
        .authorize(&id, 44772, &credential)
        .await
        .expect_err("expired instance");
    assert_eq!(error.status, 401);

    // 凭据里的撤销代次对不上：实例被销毁过就全部作废
    let other = h.create_ok().await;
    let stale = h.credential(&other, 44772).await;
    h.runtime.fail_deletes();
    h.manager.kill(&h.principal, &other).await.expect("kill");
    let error = h
        .authorize(&other, 44772, &stale)
        .await
        .expect_err("revoked");
    assert_eq!(error.status, 401);
}

#[tokio::test]
async fn a_vanished_pod_is_not_authorized() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    let credential = h.credential(&id, 44772).await;
    h.runtime.forget_pod(&id);
    assert_eq!(
        h.authorize(&id, 44772, &credential)
            .await
            .err()
            .unwrap()
            .status,
        401
    );
}

#[tokio::test]
async fn credentials_survive_renewal_because_they_live_to_the_hard_deadline() {
    // P0 的对照实验：凭据 exp 取 hard deadline，续期之后同一个 handle 还能用。
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    let credential = h.credential(&id, 44772).await;
    h.manager
        .renew_expiration(
            &h.principal,
            &id,
            chrono::Utc::now() + chrono::Duration::seconds(1_800),
        )
        .await
        .expect("renew");
    assert!(h.authorize(&id, 44772, &credential).await.is_ok());
}

/// 配置里撤掉某个端口之后，此前为它签发的凭据（签名、绑定、代次都对）也不再放行。
#[tokio::test]
async fn a_port_that_is_no_longer_exposed_is_not_forwarded() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    let credential = h.credential(&id, 44772).await;
    let bootstrap = h
        .manager
        .endpoint(&h.principal, &id, 18080)
        .await
        .expect("bootstrap endpoint")
        .credential;
    let mut config = Harness::config(5, 1);
    config.allowed_ports.clear();
    let restricted = h.reassemble(&config);

    let error = restricted
        .authorize(
            shared_types::sandbox::OpensandboxRoute {
                sandbox_id: &id,
                port: 44772,
            },
            &credential,
        )
        .await
        .expect_err("no longer exposed");
    assert_eq!(
        (error.status, error.code),
        (401, "MISSING_OR_INVALID_SECURE_ACCESS")
    );
    assert!(matches!(
        restricted
            .authorize(
                shared_types::sandbox::OpensandboxRoute {
                    sandbox_id: &id,
                    port: 18080,
                },
                &bootstrap,
            )
            .await
            .unwrap(),
        OpensandboxTarget::LocalOnly
    ));
}

/// 行上没有 execd 令牌的密文（数据损坏）：是内部错误，不是 panic，也不放行。
#[tokio::test]
async fn a_running_instance_without_a_token_ciphertext_is_an_internal_error() {
    let h = Harness::new(5, 1).await;
    let id = h.create_ok().await;
    let credential = h.credential(&id, 44772).await;
    h.store
        .edit_row(&id, |row| row.encrypted_execd_token = None);

    let error = h
        .authorize(&id, 44772, &credential)
        .await
        .expect_err("cannot be decrypted");
    assert_eq!(
        (error.status, error.code),
        (500, codes::INTERNAL_ERROR),
        "{}",
        error.message
    );
}
