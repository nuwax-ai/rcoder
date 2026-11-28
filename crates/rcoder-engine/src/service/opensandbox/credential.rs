//! 代理凭据：`OpenSandbox-Secure-Access` 头里的签名串。
//!
//! ```text
//! osbv1.<sandbox_id>.<protocol>.<port>.<exp>.<撤销代次>.<key_id>.<sig>
//! ```
//!
//! - `sig` = HMAC-SHA256(密钥, 前七段原文) 的 hex；密钥按 `key_id` 区分，轮换时新旧并存。
//! - `exp` 等于实例不可延长的 hard deadline。钉版 Kotlin 的 adapter 在构造时就固定了这组头，
//!   长期持有的 `Sandbox` 对象不会刷新它：凭据若早于实例失效，续期后同一个对象就会开始收到 401
//!   （P0 的对照实验）。
//! - 撤销代次：实例被销毁时 +1，此前签发的凭据全部作废。
//!
//! 凭据把沙箱 id、协议、端口绑在一起：给 A 签的凭据不能拿去访问 B，给 44772 签的不能拿去访问别的端口。

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

const PREFIX: &str = "osbv1";
const PROTOCOL: &str = "opensandbox";
const PARTS: usize = 8;

/// 拒绝原因：只进日志，对外一律是同一个 401。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VerifyFailure {
    Malformed,
    UnknownKey,
    BadSignature,
    BindingMismatch,
    Expired,
}

struct SigningKey {
    key_id: String,
    mac: HmacSha256,
}

pub(super) struct CredentialSigner {
    keys: Vec<SigningKey>,
    active: usize,
}

impl CredentialSigner {
    /// `keys`：(key_id, secret)。`active_key_id` 必须是其中一把；key_id 只能用字母、数字、下划线、横线。
    pub(super) fn new(keys: &[(&str, &str)], active_key_id: &str) -> Result<Self, String> {
        if keys.is_empty() {
            return Err("opensandbox_sandbox.credential_keys must not be empty".to_string());
        }
        let mut signing_keys: Vec<SigningKey> = Vec::with_capacity(keys.len());
        for (key_id, secret) in keys {
            let valid = !key_id.is_empty()
                && key_id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
            if !valid {
                return Err(format!(
                    "opensandbox_sandbox.credential_keys: invalid key_id {key_id:?} (use letters, digits, '_' or '-')"
                ));
            }
            if secret.len() < 32 {
                return Err(format!(
                    "opensandbox_sandbox.credential_keys: secret for {key_id:?} is shorter than 32 bytes"
                ));
            }
            if signing_keys.iter().any(|key| key.key_id == *key_id) {
                return Err(format!(
                    "opensandbox_sandbox.credential_keys: duplicate key_id {key_id:?}"
                ));
            }
            let mac = HmacSha256::new_from_slice(secret.as_bytes()).map_err(|error| {
                format!("opensandbox_sandbox.credential_keys: {key_id:?}: {error}")
            })?;
            signing_keys.push(SigningKey {
                key_id: key_id.to_string(),
                mac,
            });
        }
        let active = signing_keys
            .iter()
            .position(|key| key.key_id == active_key_id)
            .ok_or_else(|| {
                format!(
                    "opensandbox_sandbox.active_credential_key_id {active_key_id:?} is not one of credential_keys"
                )
            })?;
        Ok(Self {
            keys: signing_keys,
            active,
        })
    }

    pub(super) fn issue(
        &self,
        sandbox_id: &str,
        port: u16,
        expires_at_unix: i64,
        generation: i64,
    ) -> String {
        let key = &self.keys[self.active];
        format!(
            "{PREFIX}.{sandbox_id}.{PROTOCOL}.{port}.{expires_at_unix}.{generation}.{}.{sig}",
            key.key_id,
            sig = sign(
                &key.mac,
                sandbox_id,
                port,
                expires_at_unix,
                generation,
                &key.key_id
            ),
        )
    }

    /// 校验签名、有效期与绑定；通过后返回凭据里的撤销代次，供调用方与实例核对。
    pub(super) fn verify(
        &self,
        token: &str,
        sandbox_id: &str,
        port: u16,
        now_unix: i64,
    ) -> Result<i64, VerifyFailure> {
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() != PARTS || parts[0] != PREFIX {
            return Err(VerifyFailure::Malformed);
        }
        let [
            _,
            token_sandbox,
            protocol,
            token_port,
            exp,
            generation,
            key_id,
            signature,
        ] = parts.as_slice()
        else {
            return Err(VerifyFailure::Malformed);
        };
        let key = self
            .keys
            .iter()
            .find(|key| key.key_id == *key_id)
            .ok_or(VerifyFailure::UnknownKey)?;
        // 先验签：签名不对就不看别的字段，也不给调用方任何可区分的信号。
        let payload = token
            .rsplit_once('.')
            .map(|(payload, _)| payload)
            .ok_or(VerifyFailure::Malformed)?;
        let mut mac = key.mac.clone();
        mac.update(payload.as_bytes());
        mac.verify_slice(&hex_decode(signature)?)
            .map_err(|_| VerifyFailure::BadSignature)?;
        if *token_sandbox != sandbox_id
            || *protocol != PROTOCOL
            || token_port.parse::<u16>() != Ok(port)
        {
            return Err(VerifyFailure::BindingMismatch);
        }
        let exp: i64 = exp.parse().map_err(|_| VerifyFailure::Malformed)?;
        if now_unix >= exp {
            return Err(VerifyFailure::Expired);
        }
        generation.parse().map_err(|_| VerifyFailure::Malformed)
    }
}

fn sign(
    mac: &HmacSha256,
    sandbox_id: &str,
    port: u16,
    expires_at_unix: i64,
    generation: i64,
    key_id: &str,
) -> String {
    let payload =
        format!("{PREFIX}.{sandbox_id}.{PROTOCOL}.{port}.{expires_at_unix}.{generation}.{key_id}");
    let mut mac = mac.clone();
    mac.update(payload.as_bytes());
    let tag = mac.finalize().into_bytes();
    tag.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 签名是 64 位小写 hex；其它形态一律当作畸形。
fn hex_decode(signature: &str) -> Result<Vec<u8>, VerifyFailure> {
    if signature.len() != 64 || !signature.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(VerifyFailure::Malformed);
    }
    (0..64)
        .step_by(2)
        .map(|index| {
            u8::from_str_radix(&signature[index..index + 2], 16)
                .map_err(|_| VerifyFailure::Malformed)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{CredentialSigner, VerifyFailure};

    const KEY: &str = "signing-key-one-that-is-long-enough-0123456789";
    const NEW_KEY: &str = "signing-key-two-that-is-long-enough-0123456789";
    const HARD_DEADLINE: i64 = 1_800_000_000;

    fn signer() -> CredentialSigner {
        CredentialSigner::new(&[("k1", KEY), ("k2", NEW_KEY)], "k1").unwrap()
    }

    #[test]
    fn a_credential_round_trips_and_carries_its_generation() {
        let signer = signer();
        let token = signer.issue("abc123", 44772, HARD_DEADLINE, 3);
        assert!(token.starts_with("osbv1.abc123.opensandbox.44772.1800000000.3.k1."));
        assert_eq!(
            signer
                .verify(&token, "abc123", 44772, HARD_DEADLINE - 1)
                .unwrap(),
            3
        );
    }

    #[test]
    fn a_credential_is_bound_to_its_sandbox_port_and_deadline() {
        let signer = signer();
        let token = signer.issue("abc123", 44772, HARD_DEADLINE, 1);
        assert_eq!(
            signer.verify(&token, "other99", 44772, 0).unwrap_err(),
            VerifyFailure::BindingMismatch
        );
        assert_eq!(
            signer.verify(&token, "abc123", 18080, 0).unwrap_err(),
            VerifyFailure::BindingMismatch
        );
        assert_eq!(
            signer
                .verify(&token, "abc123", 44772, HARD_DEADLINE)
                .unwrap_err(),
            VerifyFailure::Expired,
            "到期那一刻起失效"
        );
    }

    #[test]
    fn a_tampered_token_is_rejected() {
        let signer = signer();
        let token = signer.issue("abc123", 44772, HARD_DEADLINE, 1);
        let tampered = token.replace(".44772.", ".44773.");
        assert_eq!(
            signer.verify(&tampered, "abc123", 44773, 0).unwrap_err(),
            VerifyFailure::BadSignature,
            "改了端口但没改签名：先过不了签名这一关"
        );
        let mut signature = token.clone();
        let last = signature.pop().unwrap();
        signature.push(if last == '0' { '1' } else { '0' });
        assert_eq!(
            signer.verify(&signature, "abc123", 44772, 0).unwrap_err(),
            VerifyFailure::BadSignature
        );
    }

    #[test]
    fn tokens_from_another_key_or_unknown_key_are_rejected() {
        let token = signer().issue("abc123", 44772, HARD_DEADLINE, 1);
        let other = CredentialSigner::new(&[("k1", NEW_KEY)], "k1").unwrap();
        assert_eq!(
            other.verify(&token, "abc123", 44772, 0).unwrap_err(),
            VerifyFailure::BadSignature
        );
        let without_k1 = CredentialSigner::new(&[("k2", NEW_KEY)], "k2").unwrap();
        assert_eq!(
            without_k1.verify(&token, "abc123", 44772, 0).unwrap_err(),
            VerifyFailure::UnknownKey
        );
    }

    /// 轮换：切到新钥之后旧凭据仍然有效（新钥签发，全部可验），旧钥签出的照样能过。
    #[test]
    fn rotation_keeps_old_credentials_valid() {
        let old = CredentialSigner::new(&[("k1", KEY)], "k1").unwrap();
        let issued_before = old.issue("abc123", 44772, HARD_DEADLINE, 1);
        let rotated = CredentialSigner::new(&[("k1", KEY), ("k2", NEW_KEY)], "k2").unwrap();
        let issued_after = rotated.issue("abc123", 44772, HARD_DEADLINE, 1);
        assert!(issued_after.contains(".k2."));
        assert_eq!(
            rotated.verify(&issued_before, "abc123", 44772, 0).unwrap(),
            1
        );
        assert_eq!(
            rotated.verify(&issued_after, "abc123", 44772, 0).unwrap(),
            1
        );
    }

    #[test]
    fn malformed_tokens_are_rejected_without_panicking() {
        let signer = signer();
        for token in [
            "",
            "osbv1",
            "osbv2.a.opensandbox.1.2.3.k1.00",
            "osbv1.a.opensandbox.1.2.3.k1",
            "osbv1.a.opensandbox.1.2.3.k1.00",
            "osbv1.a.opensandbox.x.2.3.k1.0000000000000000000000000000000000000000000000000000000000000000",
            "osbv1.a.opensandbox.1.2.x.k1.0000000000000000000000000000000000000000000000000000000000000000",
            "osbv1.a.opensandbox.1.2.3.k1.not-hex-at-all-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
            "osbv1.a.opensandbox.1.2.3.k1.0000000000000000000000000000000000000000000000000000000000000000",
        ] {
            assert!(
                signer.verify(token, "a", 1, 0).is_err(),
                "{token:?}: 应当被拒"
            );
        }
    }

    #[test]
    fn configuration_mistakes_fail_fast() {
        assert!(CredentialSigner::new(&[], "k1").is_err(), "没有密钥");
        assert!(
            CredentialSigner::new(&[("k1", KEY)], "k2").is_err(),
            "active 不在列表里"
        );
        assert!(
            CredentialSigner::new(&[("k.1", KEY)], "k.1").is_err(),
            "key_id 不能带点"
        );
        assert!(
            CredentialSigner::new(&[("", KEY)], "").is_err(),
            "key_id 不能为空"
        );
        assert!(
            CredentialSigner::new(&[("k1", "too-short")], "k1").is_err(),
            "密钥太短"
        );
        assert!(
            CredentialSigner::new(&[("k1", KEY), ("k1", NEW_KEY)], "k1").is_err(),
            "key_id 重复"
        );
    }
}
