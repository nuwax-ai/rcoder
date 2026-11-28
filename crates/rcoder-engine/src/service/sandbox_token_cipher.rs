//! 沙箱守护进程访问令牌的加解密：AES-256-GCM，随机 12 字节 nonce 前置后整体 base64。
//!
//! 密钥由引擎配置注入，不进存储层；库里只落密文与 sha256 摘要。E2B 与 OpenSandbox 共用。

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use rand::RngExt;

use shared_types::sandbox::SandboxApiError;

const NONCE_LEN: usize = 12;

pub struct SandboxTokenCipher {
    cipher: Aes256Gcm,
}

impl SandboxTokenCipher {
    /// `key_hex` 必须是 64 位 hex（32 字节 AES-256 key）；`owner` 用在启动失败的提示里。
    pub fn new(key_hex: &str, owner: &str) -> Result<Self, String> {
        let key_bytes = hex::decode(key_hex.trim())
            .map_err(|error| format!("{owner} token_key_hex is not valid hex: {error}"))?;
        // 长度校验必须在 from_slice 之前——它对错误长度是 panic 而非错误。
        if key_bytes.len() != 32 {
            return Err(format!(
                "{owner} token_key_hex has the wrong length: {} bytes (need 32)",
                key_bytes.len()
            ));
        }
        let key = aes_gcm::Key::<Aes256Gcm>::from_slice(&key_bytes);
        Ok(Self {
            cipher: Aes256Gcm::new(key),
        })
    }

    pub fn encrypt(&self, token: &str) -> Result<String, SandboxApiError> {
        let nonce_bytes = rand::rng().random::<[u8; NONCE_LEN]>();
        let ciphertext = self
            .cipher
            .encrypt(Nonce::from_slice(&nonce_bytes), token.as_bytes())
            .map_err(|error| SandboxApiError::Unavailable(format!("token encrypt: {error}")))?;
        let mut packed = nonce_bytes.to_vec();
        packed.extend_from_slice(&ciphertext);
        Ok(base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            &packed,
        ))
    }

    /// 解不开密文（不是本进程的密钥签的）按未授权处理；密文本身坏了才是不可用。
    pub fn decrypt(&self, packed: &str) -> Result<String, SandboxApiError> {
        let packed = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, packed)
            .map_err(|error| SandboxApiError::Unavailable(format!("token b64: {error}")))?;
        if packed.len() < NONCE_LEN {
            return Err(SandboxApiError::Unavailable(
                "token ciphertext is corrupted".into(),
            ));
        }
        let (nonce_bytes, ciphertext) = packed.split_at(NONCE_LEN);
        self.cipher
            .decrypt(Nonce::from_slice(nonce_bytes), ciphertext)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .map_err(|_| SandboxApiError::Unauthorized)
    }
}

#[cfg(test)]
mod tests {
    use super::SandboxTokenCipher;

    const KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
    const OTHER_KEY: &str = "ff0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

    #[test]
    fn round_trip_preserves_the_token_and_never_reuses_a_nonce() {
        let cipher = SandboxTokenCipher::new(KEY, "test").unwrap();
        let first = cipher.encrypt("access-token-1").unwrap();
        let second = cipher.encrypt("access-token-1").unwrap();
        assert_ne!(first, second, "随机 nonce：同一令牌两次加密的密文不同");
        assert_eq!(cipher.decrypt(&first).unwrap(), "access-token-1");
        assert_eq!(cipher.decrypt(&second).unwrap(), "access-token-1");
    }

    /// 换了密钥的进程读不出旧密文：这是未授权（令牌不属于任何可用的凭据），不是服务不可用。
    #[test]
    fn a_ciphertext_from_another_key_is_unauthorized() {
        let packed = SandboxTokenCipher::new(KEY, "test")
            .unwrap()
            .encrypt("token")
            .unwrap();
        let error = SandboxTokenCipher::new(OTHER_KEY, "test")
            .unwrap()
            .decrypt(&packed)
            .unwrap_err();
        assert!(matches!(
            error,
            shared_types::sandbox::SandboxApiError::Unauthorized
        ));
    }

    #[test]
    fn malformed_ciphertexts_are_unavailable_not_panics() {
        let cipher = SandboxTokenCipher::new(KEY, "test").unwrap();
        for packed in ["", "not base64!", "AAAA"] {
            let error = cipher.decrypt(packed).unwrap_err();
            assert!(
                matches!(
                    error,
                    shared_types::sandbox::SandboxApiError::Unavailable(_)
                ),
                "{packed:?}: {error:?}"
            );
        }
    }

    #[test]
    fn the_key_must_be_32_bytes_of_hex() {
        assert!(SandboxTokenCipher::new(KEY, "owner").is_ok());
        assert!(SandboxTokenCipher::new(&format!(" {KEY} "), "owner").is_ok());
        let wrong_length = SandboxTokenCipher::new("aabb", "owner")
            .err()
            .expect("2 bytes is not an AES-256 key");
        assert!(
            wrong_length.contains("owner token_key_hex has the wrong length: 2 bytes (need 32)")
        );
        let not_hex = SandboxTokenCipher::new("zz", "owner")
            .err()
            .expect("not hex");
        assert!(not_hex.contains("owner token_key_hex is not valid hex"));
    }
}
