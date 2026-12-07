//! 加密文件系统中间件：文件名 AES-256-CTR + Base64，内容 ChaCha20-Poly1305 分块加密。
//!
//! 内容文件自描述：`[magic 4][nonce 8][chunk_log2 1][reserved 3]` 共 16 字节头，
//! 之后每个明文分块独立加密（12 字节 nonce = 文件 nonce + 块序号），因此支持随机读取，
//! 无需解密整文件，也不依赖数据库保存 nonce。

use crate::storage::traits::StorageProvider;
use crate::utils::error::StorageError;
use aes::Aes256;
use argon2::Argon2;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use bytes::Bytes;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use ctr::cipher::{KeyIvInit, StreamCipher};
use rand::RngCore;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

type Aes256Ctr = ctr::Ctr64BE<Aes256>;

const MAGIC: &[u8; 4] = b"FDE1";
pub const HEADER_LEN: u64 = 16;
pub const DEFAULT_CHUNK: usize = 1024 * 1024;
const TAG_LEN: u64 = 16;
const NAME_PREFIX: &str = "E1_";

pub struct Encryptor {
    content_key: [u8; 32],
    name_key: [u8; 32],
    name_iv: [u8; 16],
    chunk_size: usize,
}

impl Encryptor {
    /// 基于用户密码与持久化盐值派生主密钥（Argon2id）。
    pub fn new(password: &str, salt: &[u8]) -> Result<Self, StorageError> {
        if salt.len() < 8 {
            return Err(StorageError::Config("加密盐值至少 8 字节".into()));
        }
        let mut okm = [0u8; 64];
        Argon2::default()
            .hash_password_into(password.as_bytes(), salt, &mut okm)
            .map_err(|err| StorageError::Config(format!("密钥派生失败: {err}")))?;
        let mut content_key = [0u8; 32];
        let mut name_key = [0u8; 32];
        content_key.copy_from_slice(&okm[..32]);
        name_key.copy_from_slice(&okm[32..]);
        Ok(Self {
            content_key,
            name_key,
            name_iv: [0u8; 16],
            chunk_size: DEFAULT_CHUNK,
        })
    }

    /// 生成持久化随机盐（首次启用加密时写入数据库）。
    pub fn generate_salt() -> [u8; 16] {
        let mut salt = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut salt);
        salt
    }

    fn name_cipher(&self) -> Aes256Ctr {
        Aes256Ctr::new((&self.name_key).into(), (&self.name_iv).into())
    }

    /// 确定性文件名加密，保证可逆且不依赖索引。
    pub fn encrypt_name(&self, name: &str) -> String {
        let mut plain = name.to_string();
        if plain.len() > 150 {
            // 云盘文件名普遍限制 255 字节，base64 后需预留空间。
            let mut cut = 0;
            for (idx, ch) in plain.char_indices() {
                if idx > 120 {
                    break;
                }
                cut = idx + ch.len_utf8();
            }
            let suffix = crate::utils::hash::sha256_hex(name.as_bytes());
            plain.truncate(cut);
            plain.push('~');
            plain.push_str(&suffix[..8]);
        }
        let mut buf = plain.into_bytes();
        let mut cipher = self.name_cipher();
        cipher.apply_keystream(&mut buf);
        format!("{NAME_PREFIX}{}", URL_SAFE_NO_PAD.encode(buf))
    }

    /// 解密文件名；不是本系统加密命名时返回 None。
    pub fn decrypt_name(&self, name: &str) -> Option<String> {
        let encoded = name.strip_prefix(NAME_PREFIX)?;
        let mut buf = URL_SAFE_NO_PAD.decode(encoded).ok()?;
        let mut cipher = self.name_cipher();
        cipher.apply_keystream(&mut buf);
        String::from_utf8(buf).ok()
    }

    pub fn is_encrypted_name(name: &str) -> bool {
        name.starts_with(NAME_PREFIX)
    }

    /// 加密目录中的文件名必须能在云盘 255 字节限制内完整往返。
    /// 超过长度时拒绝写入，而不是截断后造成文件名丢失或目录同步重复。
    pub fn can_encrypt_name(&self, name: &str) -> bool {
        let encrypted = self.encrypt_name(name);
        encrypted.len() <= 255 && self.decrypt_name(&encrypted).as_deref() == Some(name)
    }

    pub fn chunk_size(&self) -> usize {
        self.chunk_size
    }

    /// 明文大小 -> 密文大小（含头与每块 16 字节认证标签）。
    pub fn cipher_size(&self, plain: u64) -> u64 {
        let chunks = plain.div_ceil(self.chunk_size as u64);
        HEADER_LEN + plain + chunks * TAG_LEN
    }

    /// 密文大小 -> 明文大小（仅依赖本系统的分块格式，可精确还原）。
    pub fn plain_size(&self, cipher: u64) -> u64 {
        if cipher <= HEADER_LEN {
            return 0;
        }
        let body = cipher - HEADER_LEN;
        let unit = self.chunk_size as u64 + TAG_LEN;
        let full = body / unit;
        let rem = body % unit;
        if rem == 0 {
            full * self.chunk_size as u64
        } else if rem > TAG_LEN {
            full * self.chunk_size as u64 + (rem - TAG_LEN)
        } else {
            full * self.chunk_size as u64
        }
    }

    fn new_header(&self) -> [u8; 16] {
        let mut header = [0u8; 16];
        header[..4].copy_from_slice(MAGIC);
        let mut nonce = [0u8; 8];
        rand::thread_rng().fill_bytes(&mut nonce);
        header[4..12].copy_from_slice(&nonce);
        header[12] = 20; // 1 MiB = 2^20
        header
    }

    fn parse_header(header: &[u8]) -> Result<([u8; 8], usize), StorageError> {
        if header.len() < 16 || &header[..4] != MAGIC {
            return Err(StorageError::Other("加密文件头无效".into()));
        }
        let mut nonce = [0u8; 8];
        nonce.copy_from_slice(&header[4..12]);
        let chunk = 1usize
            .checked_shl(header[12] as u32)
            .filter(|v| *v >= 64 * 1024 && *v <= 16 * 1024 * 1024)
            .ok_or_else(|| StorageError::Other("加密文件分块参数无效".into()))?;
        Ok((nonce, chunk))
    }

    fn chunk_nonce(nonce: &[u8; 8], index: u32) -> [u8; 12] {
        let mut out = [0u8; 12];
        out[..8].copy_from_slice(nonce);
        out[8..].copy_from_slice(&index.to_be_bytes());
        out
    }

    fn encrypt_chunk(
        &self,
        nonce: &[u8; 8],
        index: u32,
        plain: &[u8],
    ) -> Result<Bytes, StorageError> {
        let cipher = ChaCha20Poly1305::new(Key::from_slice(&self.content_key));
        let n = Self::chunk_nonce(nonce, index);
        let encrypted = cipher
            .encrypt(Nonce::from_slice(&n), plain)
            .map_err(|_| StorageError::Other("内容加密失败".into()))?;
        Ok(Bytes::from(encrypted))
    }

    fn decrypt_chunk(
        &self,
        nonce: &[u8; 8],
        index: u32,
        ciphertext: &[u8],
    ) -> Result<Bytes, StorageError> {
        let cipher = ChaCha20Poly1305::new(Key::from_slice(&self.content_key));
        let n = Self::chunk_nonce(nonce, index);
        let plain = cipher
            .decrypt(Nonce::from_slice(&n), ciphertext)
            .map_err(|_| StorageError::Other("内容解密失败（密钥错误或文件损坏）".into()))?;
        Ok(Bytes::from(plain))
    }

    /// 读取加密文件的明文区间：按需只解密命中的分块。
    pub async fn read_plain_range(
        &self,
        provider: Arc<dyn StorageProvider>,
        file_id: &str,
        offset: u64,
        len: u64,
    ) -> Result<Bytes, StorageError> {
        if len == 0 {
            return Ok(Bytes::new());
        }
        let header = provider.read_range(file_id, 0, HEADER_LEN).await?;
        if header.len() < HEADER_LEN as usize {
            return Ok(Bytes::new());
        }
        let (nonce, chunk) = Self::parse_header(&header)?;
        let chunk = chunk as u64;
        let start_chunk = offset / chunk;
        let end_chunk = (offset + len - 1) / chunk;
        let mut out = Vec::with_capacity(len as usize + 64);
        for index in start_chunk..=end_chunk {
            let block_start = index * chunk;
            let block_offset = HEADER_LEN + index * (chunk + TAG_LEN);
            let ciphertext = provider
                .read_range(file_id, block_offset, chunk + TAG_LEN)
                .await?;
            if ciphertext.is_empty() {
                break;
            }
            let plain = self.decrypt_chunk(&nonce, index as u32, &ciphertext)?;
            let from = offset.saturating_sub(block_start).min(plain.len() as u64);
            let to = ((offset + len).saturating_sub(block_start)).min(plain.len() as u64);
            if from < to {
                out.extend_from_slice(&plain[from as usize..to as usize]);
            }
            if (plain.len() as u64) < chunk {
                break;
            }
        }
        Ok(Bytes::from(out))
    }

    /// 把明文流加密写入目标流，返回写入的密文字节数。
    pub async fn encrypt_copy<R, W>(&self, reader: &mut R, writer: &mut W) -> std::io::Result<u64>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let header = self.new_header();
        let mut nonce = [0u8; 8];
        nonce.copy_from_slice(&header[4..12]);
        writer.write_all(&header).await?;
        let mut written = HEADER_LEN;
        let mut index: u32 = 0;
        let mut buf = vec![0u8; self.chunk_size];
        loop {
            let mut filled = 0usize;
            while filled < self.chunk_size {
                let n = reader.read(&mut buf[filled..]).await?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                break;
            }
            let encrypted = self
                .encrypt_chunk(&nonce, index, &buf[..filled])
                .map_err(|err| std::io::Error::other(err.to_string()))?;
            writer.write_all(&encrypted).await?;
            written += encrypted.len() as u64;
            index = index.wrapping_add(1);
            if filled < self.chunk_size {
                break;
            }
        }
        writer.flush().await?;
        Ok(written)
    }
}

/// 计算加密文件在云端的密文大小（供上传前声明总长度）。
pub fn encrypted_size(plain: u64, chunk: usize) -> u64 {
    let chunk = chunk.max(1) as u64;
    let chunks = plain.div_ceil(chunk);
    HEADER_LEN + plain + chunks * TAG_LEN
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encryptor() -> Encryptor {
        Encryptor::new("test-password", b"0123456789abcdef").unwrap()
    }

    #[test]
    fn filename_roundtrip_and_determinism() {
        let enc = encryptor();
        let name = "我的机密文档.txt";
        let cipher = enc.encrypt_name(name);
        assert!(cipher.starts_with("E1_"));
        assert_eq!(enc.decrypt_name(&cipher).as_deref(), Some(name));
        assert_eq!(cipher, enc.encrypt_name(name));
        assert!(enc.decrypt_name("普通文件.txt").is_none());
    }

    #[test]
    fn long_filename_fits_255_bytes() {
        let enc = encryptor();
        let name = "长".repeat(200);
        let cipher = enc.encrypt_name(&name);
        assert!(cipher.len() <= 255);
        assert!(enc.decrypt_name(&cipher).is_some());
    }

    #[test]
    fn chunk_roundtrip() {
        let enc = encryptor();
        let mut nonce = [0u8; 8];
        rand::thread_rng().fill_bytes(&mut nonce);
        let plain = vec![42u8; 1000];
        let cipher = enc.encrypt_chunk(&nonce, 7, &plain).unwrap();
        let back = enc.decrypt_chunk(&nonce, 7, &cipher).unwrap();
        assert_eq!(&back[..], &plain[..]);
        assert!(enc.decrypt_chunk(&nonce, 8, &cipher).is_err());
    }

    #[test]
    fn sizes_are_consistent() {
        let enc = encryptor();
        assert_eq!(enc.cipher_size(0), HEADER_LEN);
        assert_eq!(enc.cipher_size(1), HEADER_LEN + 1 + TAG_LEN);
        assert_eq!(
            enc.cipher_size(DEFAULT_CHUNK as u64),
            HEADER_LEN + DEFAULT_CHUNK as u64 + TAG_LEN
        );
        assert_eq!(
            encrypted_size(DEFAULT_CHUNK as u64, DEFAULT_CHUNK),
            HEADER_LEN + DEFAULT_CHUNK as u64 + TAG_LEN
        );
        for plain in [
            0,
            1,
            1000,
            DEFAULT_CHUNK as u64 - 1,
            DEFAULT_CHUNK as u64,
            DEFAULT_CHUNK as u64 + 1,
            DEFAULT_CHUNK as u64 * 2,
            DEFAULT_CHUNK as u64 * 2 + 777,
        ] {
            assert_eq!(
                enc.plain_size(enc.cipher_size(plain)),
                plain,
                "密文大小 {plain} 应能还原"
            );
        }
    }

    #[tokio::test]
    async fn stream_encrypt_roundtrip() {
        let enc = Encryptor::new("pw", b"saltsaltsaltsalt").unwrap();
        let data = vec![9u8; DEFAULT_CHUNK + 123];
        let mut reader = std::io::Cursor::new(data.clone());
        let mut out = Vec::new();
        enc.encrypt_copy(&mut reader, &mut out).await.unwrap();
        assert_eq!(out.len() as u64, enc.cipher_size(data.len() as u64));
        let (nonce, chunk) = Encryptor::parse_header(&out[..16]).unwrap();
        assert_eq!(chunk, DEFAULT_CHUNK);
        let first = enc
            .decrypt_chunk(&nonce, 0, &out[16..16 + DEFAULT_CHUNK + 16])
            .unwrap();
        assert_eq!(first.len(), DEFAULT_CHUNK);
        let rest = enc
            .decrypt_chunk(&nonce, 1, &out[16 + DEFAULT_CHUNK + 16..])
            .unwrap();
        assert_eq!(rest.len(), 123);
    }
}
