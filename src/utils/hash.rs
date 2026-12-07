//! 多哈希算法封装：适配阿里云盘 / 115（SHA1）、百度网盘（MD5 + 分片 MD5）秒传校验。

use md5::Md5;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::io;
use std::path::Path;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt};

pub const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

/// SHA1 十六进制摘要（小写）。
pub fn sha1_hex(data: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// SHA256 十六进制摘要（小写）。
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// MD5 十六进制摘要（小写）。
pub fn md5_hex(data: &[u8]) -> String {
    let mut hasher = Md5::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// 百度网盘 256KiB 切片 MD5：把每个切片的 MD5 十六进制串拼接后再做一次 MD5。
pub fn slice_md5(data: &[u8]) -> String {
    const SLICE: usize = 256 * 1024;
    let mut joined = String::new();
    if data.is_empty() {
        joined.push_str(&md5_hex(b""));
    } else {
        for chunk in data.chunks(SLICE) {
            joined.push_str(&md5_hex(chunk));
        }
    }
    md5_hex(joined.as_bytes())
}

/// 百度网盘 precreate 接口所需的 4MiB 分片 MD5 列表。
pub fn block_md5_list(data: &[u8]) -> Vec<String> {
    const BLOCK: usize = 4 * 1024 * 1024;
    if data.is_empty() {
        return vec![md5_hex(b"")];
    }
    data.chunks(BLOCK).map(md5_hex).collect()
}

/// 通用哈希算法枚举，用于把字符串配置转成具体实现。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashAlgo {
    Sha1,
    Sha256,
    Md5,
}

impl HashAlgo {
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "sha1" | "sha-1" => Some(HashAlgo::Sha1),
            "sha256" | "sha-256" => Some(HashAlgo::Sha256),
            "md5" => Some(HashAlgo::Md5),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            HashAlgo::Sha1 => "sha1",
            HashAlgo::Sha256 => "sha256",
            HashAlgo::Md5 => "md5",
        }
    }
}

/// 流式哈希器：上传/下载时同步计算 SHA1 与 MD5，供秒传与变更检测使用。
pub struct StreamHasher {
    sha1: Sha1,
    md5: Md5,
    size: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Hashes {
    pub sha1: String,
    pub md5: String,
    pub size: u64,
}

impl Default for StreamHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamHasher {
    pub fn new() -> Self {
        Self {
            sha1: Sha1::new(),
            md5: Md5::new(),
            size: 0,
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.sha1.update(data);
        self.md5.update(data);
        self.size += data.len() as u64;
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn finish(self) -> Hashes {
        Hashes {
            sha1: hex::encode(self.sha1.finalize()),
            md5: hex::encode(self.md5.finalize()),
            size: self.size,
        }
    }
}

/// 对本地文件做流式计算（异步、8MiB 缓冲）。
pub async fn hash_file(path: &Path) -> io::Result<Hashes> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = StreamHasher::new();
    let mut buf = vec![0u8; 8 * 1024 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finish())
}

/// 读取 reader 的全部内容并计算哈希，最多读取 `limit` 字节。
pub async fn hash_reader<R: AsyncRead + Unpin>(reader: &mut R, limit: u64) -> io::Result<Hashes> {
    let mut hasher = StreamHasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut remaining = limit;
    while remaining > 0 {
        let want = buf.len().min(remaining as usize);
        let n = reader.read(&mut buf[..want]).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }
    Ok(hasher.finish())
}

/// 从已有的本地文件偏移区间抽样校验哈希（秒传前的快速校验）。
pub async fn hash_file_range(path: &Path, offset: u64, len: u64) -> io::Result<Hashes> {
    let mut file = tokio::fs::File::open(path).await?;
    file.seek(io::SeekFrom::Start(offset)).await?;
    hash_reader(&mut file.take(len), len).await
}

/// 生成短随机哈希（用于临时文件名，避免目录冲突）。
pub fn random_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_digests() {
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
    }

    #[test]
    fn slice_and_block_hashes_are_stable() {
        let data = vec![7u8; 1024 * 1024];
        assert_eq!(slice_md5(&data).len(), 32);
        assert_eq!(block_md5_list(&data).len(), 1);
        let big = vec![1u8; 9 * 1024 * 1024];
        assert_eq!(block_md5_list(&big).len(), 3);
    }

    #[test]
    fn stream_hasher_matches_one_shot() {
        let mut hasher = StreamHasher::new();
        hasher.update(b"a");
        hasher.update(b"bc");
        let hashes = hasher.finish();
        assert_eq!(hashes.sha1, sha1_hex(b"abc"));
        assert_eq!(hashes.md5, md5_hex(b"abc"));
        assert_eq!(hashes.size, 3);
    }

    #[tokio::test]
    async fn hashes_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.bin");
        tokio::fs::write(&path, b"hello world").await.unwrap();
        let hashes = hash_file(&path).await.unwrap();
        assert_eq!(hashes.size, 11);
        assert_eq!(hashes.sha1, sha1_hex(b"hello world"));
    }
}
