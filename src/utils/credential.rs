//! 云盘凭证的静态加密。
//!
//! 云盘配置（refresh_token / cookie / Basic Auth 密码等）不直接以明文写入 SQLite，
//! 而是使用 data 目录下独立密钥文件进行 AES-256-GCM 加密。密钥文件与数据库分离，
//! 即使只泄露 `flux.db` 也无法还原云盘凭证。

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use rand::RngCore;
use std::path::{Path, PathBuf};

use crate::utils::error::{FluxError, Result};

const PREFIX: &str = "enc:v1:";
const KEY_FILE: &str = ".credential_key";
const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;

#[derive(Clone)]
pub struct CredentialCipher {
    key: [u8; KEY_LEN],
}

impl CredentialCipher {
    pub fn new(key: [u8; KEY_LEN]) -> Self {
        Self { key }
    }

    /// 从 data 目录加载密钥；不存在时生成并尽可能收紧文件权限。
    pub fn load_or_create(data_dir: &Path) -> Result<(Self, PathBuf)> {
        let path = data_dir.join(KEY_FILE);
        let key = if path.exists() {
            let text = std::fs::read_to_string(&path)?;
            let bytes = hex::decode(text.trim())
                .map_err(|err| FluxError::Config(format!("凭证密钥文件损坏: {err}")))?;
            if bytes.len() != KEY_LEN {
                return Err(FluxError::Config(format!(
                    "凭证密钥长度必须为 {KEY_LEN} 字节"
                )));
            }
            let mut key = [0u8; KEY_LEN];
            key.copy_from_slice(&bytes);
            key
        } else {
            let mut key = [0u8; KEY_LEN];
            rand::rngs::OsRng.fill_bytes(&mut key);
            std::fs::write(&path, hex::encode(key))?;
            restrict_permissions(&path);
            key
        };
        Ok((Self::new(key), path))
    }

    pub fn is_encrypted(value: &str) -> bool {
        value.starts_with(PREFIX)
    }

    pub fn encrypt_json(&self, value: &serde_json::Value) -> Result<String> {
        let plain = serde_json::to_vec(value)?;
        let cipher = Aes256Gcm::new_from_slice(&self.key)
            .map_err(|err| FluxError::Internal(format!("初始化凭证加密失败: {err}")))?;
        let mut nonce = [0u8; NONCE_LEN];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let ciphertext = cipher
            .encrypt(Nonce::from_slice(&nonce), plain.as_slice())
            .map_err(|err| FluxError::Internal(format!("加密云盘配置失败: {err}")))?;
        let mut packed = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        packed.extend_from_slice(&nonce);
        packed.extend_from_slice(&ciphertext);
        Ok(format!(
            "{PREFIX}{}",
            base64::engine::general_purpose::STANDARD.encode(packed)
        ))
    }

    /// 兼容旧版本/手工导入的明文 JSON。
    pub fn decrypt_json(&self, raw: &str) -> Result<serde_json::Value> {
        if !Self::is_encrypted(raw) {
            return serde_json::from_str(raw)
                .map_err(|err| FluxError::Config(format!("云盘配置 JSON 无效: {err}")));
        }
        let encoded = raw.strip_prefix(PREFIX).unwrap_or(raw);
        let packed = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|err| FluxError::Config(format!("云盘配置密文损坏: {err}")))?;
        if packed.len() <= NONCE_LEN {
            return Err(FluxError::Config("云盘配置密文长度不足".into()));
        }
        let cipher = Aes256Gcm::new_from_slice(&self.key)
            .map_err(|err| FluxError::Internal(format!("初始化凭证解密失败: {err}")))?;
        let plain = cipher
            .decrypt(
                Nonce::from_slice(&packed[..NONCE_LEN]),
                &packed[NONCE_LEN..],
            )
            .map_err(|_| FluxError::Config("云盘配置解密失败（密钥不匹配或数据损坏）".into()))?;
        serde_json::from_slice(&plain)
            .map_err(|err| FluxError::Config(format!("云盘配置 JSON 无效: {err}")))
    }
}

fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(windows)]
    {
        // Windows 下由 data 目录的 NTFS ACL 继承控制访问。
        let _ = path;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypts_and_decrypts_json() {
        let cipher = CredentialCipher::new([9u8; KEY_LEN]);
        let value = serde_json::json!({"refresh_token": "secret", "client_secret": "s3cr3t"});
        let encrypted = cipher.encrypt_json(&value).unwrap();
        assert!(encrypted.starts_with(PREFIX));
        assert!(!encrypted.contains("secret"));
        let decoded = cipher.decrypt_json(&encrypted).unwrap();
        assert_eq!(decoded, value);
    }

    #[test]
    fn opens_legacy_plaintext() {
        let cipher = CredentialCipher::new([1u8; KEY_LEN]);
        let value = cipher.decrypt_json(r#"{"path":"D:\\data"}"#).unwrap();
        assert_eq!(value["path"], "D:\\data");
    }
}
