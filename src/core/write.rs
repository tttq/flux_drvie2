//! 写入会话：支持“零前置下载”的随机写（位图 + 分段缓冲）与新文件落盘缓冲。
//!
//! - 已存在文件：只记录被修改的区间，关闭时与云端原始分片流式拼接后上传；
//! - 新文件：顺序写入临时文件，关闭时流式上传，避免占用大量内存。

use crate::utils::error::{FluxError, Result};
use bytes::Bytes;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteKind {
    New,
    Patch,
}

pub struct WriteSession {
    pub inode: i64,
    pub kind: WriteKind,
    pub base_size: u64,
    pub len: u64,
    pub segments: BTreeMap<u64, Bytes>,
    pub memory: u64,
    pub temp_path: Option<PathBuf>,
    file: Option<tokio::fs::File>,
    pub dirty: bool,
    pub encrypted: bool,
}

impl WriteSession {
    pub fn new_file(inode: i64, temp_path: PathBuf, encrypted: bool) -> Self {
        Self {
            inode,
            kind: WriteKind::New,
            base_size: 0,
            len: 0,
            segments: BTreeMap::new(),
            memory: 0,
            temp_path: Some(temp_path),
            file: None,
            dirty: true,
            encrypted,
        }
    }

    pub fn new_patch(inode: i64, base_size: u64, encrypted: bool) -> Self {
        Self {
            inode,
            kind: WriteKind::Patch,
            base_size,
            len: base_size,
            segments: BTreeMap::new(),
            memory: 0,
            temp_path: None,
            file: None,
            dirty: false,
            encrypted,
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.dirty && self.segments.is_empty() && self.kind == WriteKind::Patch
    }

    /// 写入数据，返回缓冲占用变化：正数为新增，负数为覆盖后释放（供全局内存配额统计）。
    pub async fn write(&mut self, offset: u64, data: &[u8]) -> Result<i64> {
        if data.is_empty() {
            return Ok(0);
        }
        match self.kind {
            WriteKind::New => {
                self.ensure_file().await?;
                let file = self.file.as_mut().expect("file opened");
                file.seek(std::io::SeekFrom::Start(offset)).await?;
                file.write_all(data).await?;
                self.len = self.len.max(offset + data.len() as u64);
                self.dirty = true;
                Ok(0)
            }
            WriteKind::Patch => {
                let end = offset + data.len() as u64;
                let old_memory = self.memory;
                let mut kept = BTreeMap::new();
                for (start, seg) in std::mem::take(&mut self.segments) {
                    let seg_end = start + seg.len() as u64;
                    if seg_end <= offset || start >= end {
                        kept.insert(start, seg);
                        continue;
                    }
                    if start < offset {
                        kept.insert(start, seg.slice(..(offset - start) as usize));
                    }
                    if seg_end > end {
                        kept.insert(end, seg.slice((end - start) as usize..));
                    }
                }
                kept.insert(offset, Bytes::copy_from_slice(data));
                self.segments = kept;
                self.memory = self.segments.values().map(|seg| seg.len() as u64).sum();
                self.len = self.len.max(end);
                self.dirty = true;
                Ok(self.memory as i64 - old_memory as i64)
            }
        }
    }

    pub async fn ensure_file(&mut self) -> Result<()> {
        if self.file.is_some() {
            return Ok(());
        }
        let path = self
            .temp_path
            .clone()
            .ok_or_else(|| FluxError::Internal("新文件写入缺少临时路径".into()))?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .await?;
        self.file = Some(file);
        Ok(())
    }

    /// 读取新文件内容（仅 New 会话有效）。
    pub async fn read_new(&mut self, offset: u64, len: u64) -> Result<Bytes> {
        if self.kind != WriteKind::New {
            return Ok(Bytes::new());
        }
        if offset >= self.len || len == 0 {
            return Ok(Bytes::new());
        }
        let want = len.min(self.len - offset);
        let Some(path) = &self.temp_path else {
            return Ok(Bytes::new());
        };
        let mut file = tokio::fs::File::open(path).await?;
        file.seek(std::io::SeekFrom::Start(offset)).await?;
        let mut buf = Vec::with_capacity(want as usize);
        file.take(want).read_to_end(&mut buf).await?;
        Ok(Bytes::from(buf))
    }

    /// 把云端原始数据与新写入分段叠加。
    pub fn overlay(&self, offset: u64, base: Bytes) -> Bytes {
        if self.segments.is_empty() {
            return base;
        }
        let base_len = base.len() as u64;
        let end = offset + base_len;
        let mut buf: Option<Vec<u8>> = None;
        for (seg_start, seg) in self.segments.range(..end) {
            let seg_end = seg_start + seg.len() as u64;
            if seg_end <= offset {
                continue;
            }
            let from = offset.max(*seg_start);
            let to = end.min(seg_end);
            if from >= to {
                continue;
            }
            let buf = buf.get_or_insert_with(|| base.to_vec());
            let dst_start = (from - offset) as usize;
            let src_start = (from - seg_start) as usize;
            let count = (to - from) as usize;
            buf[dst_start..dst_start + count].copy_from_slice(&seg[src_start..src_start + count]);
        }
        match buf {
            Some(data) => Bytes::from(data),
            None => base,
        }
    }

    /// 从 pos 开始命中的分段，返回 (分段起始, 数据)。
    pub fn segment_at(&self, pos: u64) -> Option<(u64, &Bytes)> {
        let (start, seg) = self.segments.range(..=pos).next_back()?;
        if start + seg.len() as u64 > pos {
            Some((*start, seg))
        } else {
            None
        }
    }

    /// 下一个脏区间的起点（严格大于 pos）。
    pub fn next_dirty_start(&self, pos: u64) -> Option<u64> {
        self.segments
            .range((std::ops::Bound::Excluded(pos), std::ops::Bound::Unbounded))
            .next()
            .map(|(start, _)| *start)
    }

    /// 调整文件长度（truncate / ftruncate）。
    pub async fn set_len(&mut self, new_len: u64) -> Result<()> {
        if new_len < self.len {
            // 丢弃超出新长度的分段。
            let keys: Vec<u64> = self.segments.range(new_len..).map(|(k, _)| *k).collect();
            for key in keys {
                if let Some(seg) = self.segments.remove(&key) {
                    self.memory = self.memory.saturating_sub(seg.len() as u64);
                }
            }
            if let Some((start, seg)) = self.segments.range(..new_len).next_back() {
                let start = *start;
                let seg = seg.clone();
                let end = start + seg.len() as u64;
                if end > new_len {
                    let keep = (new_len - start) as usize;
                    let trimmed = seg.slice(..keep);
                    self.memory = self.memory.saturating_sub(seg.len() as u64 - keep as u64);
                    self.segments.insert(start, trimmed);
                }
            }
            if self.kind == WriteKind::New {
                self.ensure_file().await?;
                if let Some(file) = self.file.as_mut() {
                    file.set_len(new_len).await?;
                }
            }
            self.dirty = true;
        }
        if new_len > self.len {
            if self.kind == WriteKind::New {
                self.ensure_file().await?;
                if let Some(file) = self.file.as_mut() {
                    file.set_len(new_len).await?;
                }
            }
            self.dirty = true;
        }
        self.len = new_len;
        Ok(())
    }

    /// 打开临时文件读取句柄（上传时使用）。
    pub async fn open_temp(&self) -> Result<tokio::fs::File> {
        let path = self
            .temp_path
            .as_ref()
            .ok_or_else(|| FluxError::Internal("缺少临时文件".into()))?;
        Ok(tokio::fs::File::open(path).await?)
    }

    pub fn temp_path(&self) -> Option<&Path> {
        self.temp_path.as_deref()
    }

    /// 清理临时文件。
    pub async fn cleanup(&mut self) {
        self.file = None;
        if let Some(path) = self.temp_path.take() {
            let _ = tokio::fs::remove_file(path).await;
        }
    }
}

impl Drop for WriteSession {
    fn drop(&mut self) {
        // 只能同步删除；上传完成后的 flush 会显式 cleanup。
        // 先关闭文件句柄，Windows 下打开中的文件无法删除。
        self.file = None;
        if let Some(path) = self.temp_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}
