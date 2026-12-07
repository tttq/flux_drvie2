//! 本地文件夹适配器。
//!
//! 既可以把 NAS 上的目录纳入统一 VFS，也用于单元测试与端到端验证。
//! file_id 采用相对根目录的 POSIX 风格路径（根为 `/`）。

use async_trait::async_trait;
use bytes::Bytes;
use serde::Deserialize;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt};

use crate::storage::traits::{
    FileMeta, ProviderCapabilities, Quota, StorageProvider, StorageResult,
};
use crate::utils::error::StorageError;
use crate::utils::hash::{self, StreamHasher};

#[derive(Debug, Deserialize)]
struct LocalOptions {
    #[serde(alias = "root", alias = "dir")]
    path: String,
    #[serde(default)]
    read_only: bool,
}

pub struct LocalProvider {
    id: String,
    root: PathBuf,
    read_only: bool,
}

impl LocalProvider {
    pub fn new(id: impl Into<String>, options: &serde_json::Value) -> StorageResult<Self> {
        let opts: LocalOptions = serde_json::from_value(options.clone())
            .map_err(|err| StorageError::Config(format!("本地目录配置无效: {err}")))?;
        let raw = PathBuf::from(&opts.path);
        if !raw.is_absolute() {
            return Err(StorageError::Config(
                "本地目录必须使用绝对路径（例如 /mnt/data 或 D:\\\\data）".into(),
            ));
        }
        std::fs::create_dir_all(&raw).map_err(|err| {
            StorageError::Config(format!("无法创建本地目录 {}: {err}", raw.display()))
        })?;
        let root = std::fs::canonicalize(&raw).map_err(|err| {
            StorageError::Config(format!("无法解析本地目录 {}: {err}", raw.display()))
        })?;
        Ok(Self {
            id: id.into(),
            root,
            read_only: opts.read_only,
        })
    }

    fn path_of(&self, file_id: &str) -> StorageResult<PathBuf> {
        let mut out = self.root.clone();
        for part in file_id.split('/') {
            if part.is_empty() || part == "." {
                continue;
            }
            if part == ".." {
                return Err(StorageError::PermissionDenied("非法路径".into()));
            }
            if part.contains('\\') || part.contains('\0') {
                return Err(StorageError::PermissionDenied("非法文件名".into()));
            }
            out.push(part);
        }
        if !out.starts_with(&self.root) {
            return Err(StorageError::PermissionDenied("路径越界".into()));
        }
        Ok(out)
    }

    fn file_id_of(&self, path: &Path) -> String {
        match path.strip_prefix(&self.root) {
            Ok(rel) => {
                let mut parts = Vec::new();
                for comp in rel.components() {
                    if let Component::Normal(part) = comp {
                        parts.push(part.to_string_lossy().to_string());
                    }
                }
                if parts.is_empty() {
                    "/".into()
                } else {
                    format!("/{}", parts.join("/"))
                }
            }
            Err(_) => "/".into(),
        }
    }

    fn meta_of(&self, path: &Path, name: Option<&str>) -> StorageResult<FileMeta> {
        let meta = std::fs::metadata(path)?;
        let file_id = self.file_id_of(path);
        let name = name.map(ToString::to_string).unwrap_or_else(|| {
            path.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "/".into())
        });
        let parent_id = path
            .parent()
            .map(|p| self.file_id_of(p))
            .unwrap_or_else(|| "/".into());
        let created = meta.created().unwrap_or_else(|_| SystemTime::now());
        let modified = meta.modified().unwrap_or_else(|_| SystemTime::now());
        let mut fm = if meta.is_dir() {
            FileMeta::directory(file_id, name, parent_id)
        } else {
            FileMeta::file(file_id, name, parent_id, meta.len())
        };
        fm.created_at = created;
        fm.modified_at = modified;
        Ok(fm)
    }

    fn ensure_writable(&self) -> StorageResult<()> {
        if self.read_only {
            Err(StorageError::PermissionDenied("该本地目录为只读".into()))
        } else {
            Ok(())
        }
    }

    fn validate_name(name: &str) -> StorageResult<()> {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
        {
            return Err(StorageError::Other(format!("非法文件名: {name}")));
        }
        Ok(())
    }
}

#[async_trait]
impl StorageProvider for LocalProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn provider_type(&self) -> &'static str {
        "local"
    }

    fn root_id(&self) -> String {
        "/".into()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            read: true,
            write: !self.read_only,
            range_read: true,
            rapid_upload: !self.read_only,
            server_side_copy: true,
            can_move: !self.read_only,
            quota: true,
            sha1: true,
            md5: true,
        }
    }

    async fn refresh_auth(&self) -> StorageResult<()> {
        if self.root.exists() {
            Ok(())
        } else {
            Err(StorageError::Auth(format!(
                "本地目录不存在: {}",
                self.root.display()
            )))
        }
    }

    async fn list_dir(&self, dir_id: &str) -> StorageResult<Vec<FileMeta>> {
        let path = self.path_of(dir_id)?;
        let mut entries = Vec::new();
        let mut rd = tokio::fs::read_dir(&path).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                StorageError::NotFound(format!("目录不存在: {dir_id}"))
            } else {
                StorageError::Io(err)
            }
        })?;
        while let Some(entry) = rd.next_entry().await? {
            let file_type = match entry.file_type().await {
                Ok(t) => t,
                Err(_) => continue,
            };
            // 跳过符号链接，避免越界访问。
            if file_type.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            match self.meta_of(&entry.path(), Some(&name)) {
                Ok(meta) => entries.push(meta),
                Err(_) => continue,
            }
        }
        entries.sort_by(|a, b| match (a.is_dir, b.is_dir) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        });
        Ok(entries)
    }

    async fn get_meta(&self, file_id: &str) -> StorageResult<FileMeta> {
        let path = self.path_of(file_id)?;
        self.meta_of(&path, None).map_err(|err| match err {
            StorageError::Io(io) if io.kind() == std::io::ErrorKind::NotFound => {
                StorageError::NotFound(file_id.to_string())
            }
            other => other,
        })
    }

    async fn read_range(&self, file_id: &str, offset: u64, length: u64) -> StorageResult<Bytes> {
        if length == 0 {
            return Ok(Bytes::new());
        }
        let path = self.path_of(file_id)?;
        let mut file = tokio::fs::File::open(&path).await?;
        let size = file.metadata().await?.len();
        if offset >= size {
            return Ok(Bytes::new());
        }
        file.seek(std::io::SeekFrom::Start(offset)).await?;
        let want = length.min(size - offset);
        let mut buf = Vec::with_capacity(want as usize);
        file.take(want).read_to_end(&mut buf).await?;
        Ok(Bytes::from(buf))
    }

    async fn create_dir(&self, parent_id: &str, name: &str) -> StorageResult<FileMeta> {
        self.ensure_writable()?;
        Self::validate_name(name)?;
        let parent = self.path_of(parent_id)?;
        let path = parent.join(name);
        match tokio::fs::create_dir(&path).await {
            Ok(()) => self.meta_of(&path, Some(name)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(StorageError::AlreadyExists(format!("目录已存在: {name}")))
            }
            Err(err) => Err(StorageError::Io(err)),
        }
    }

    async fn upload_file(
        &self,
        parent_id: &str,
        name: &str,
        size: u64,
        mut data: Box<dyn AsyncRead + Unpin + Send>,
    ) -> StorageResult<FileMeta> {
        self.ensure_writable()?;
        Self::validate_name(name)?;
        let parent = self.path_of(parent_id)?;
        if !parent.is_dir() {
            return Err(StorageError::NotFound(format!("父目录不存在: {parent_id}")));
        }
        let final_path = parent.join(name);
        let tmp_path = parent.join(format!(".flux-upload-{}", hash::random_token()));
        let mut file = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)
            .await?;

        let mut hasher = StreamHasher::new();
        let mut buf = vec![0u8; 1024 * 1024];
        let mut written = 0u64;
        let result: StorageResult<()> = async {
            loop {
                let n = data.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                tokio::io::AsyncWriteExt::write_all(&mut file, &buf[..n]).await?;
                written += n as u64;
            }
            tokio::io::AsyncWriteExt::flush(&mut file).await?;
            Ok(())
        }
        .await;
        drop(file);
        if let Err(err) = result {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(err);
        }
        if size != 0 && written != size {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(StorageError::Other(format!(
                "上传字节数不一致: 期望 {size}, 实际 {written}"
            )));
        }
        // 覆盖同名文件（POSIX rename 语义）。
        if let Ok(existing) = tokio::fs::metadata(&final_path).await {
            if existing.is_dir() {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(StorageError::AlreadyExists(format!(
                    "同名目录已存在: {name}"
                )));
            }
            tokio::fs::remove_file(&final_path).await?;
        }
        tokio::fs::rename(&tmp_path, &final_path).await?;
        let hashes = hasher.finish();
        let mut meta = self.meta_of(&final_path, Some(name))?;
        meta.content_hash = Some(hashes.sha1);
        Ok(meta)
    }

    async fn delete(&self, file_id: &str) -> StorageResult<()> {
        self.ensure_writable()?;
        if file_id == "/" || file_id.is_empty() {
            return Err(StorageError::PermissionDenied("不能删除根目录".into()));
        }
        let path = self.path_of(file_id)?;
        let meta = tokio::fs::symlink_metadata(&path).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                StorageError::NotFound(file_id.to_string())
            } else {
                StorageError::Io(err)
            }
        })?;
        if meta.is_dir() {
            tokio::fs::remove_dir_all(&path).await?;
        } else {
            tokio::fs::remove_file(&path).await?;
        }
        Ok(())
    }

    async fn move_file(
        &self,
        file_id: &str,
        target_parent_id: &str,
        new_name: Option<&str>,
    ) -> StorageResult<FileMeta> {
        self.ensure_writable()?;
        if file_id == "/" {
            return Err(StorageError::PermissionDenied("不能移动根目录".into()));
        }
        let src = self.path_of(file_id)?;
        let dst_parent = self.path_of(target_parent_id)?;
        if !dst_parent.is_dir() {
            return Err(StorageError::NotFound(format!(
                "目标目录不存在: {target_parent_id}"
            )));
        }
        let name = match new_name {
            Some(name) => {
                Self::validate_name(name)?;
                name.to_string()
            }
            None => src
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .ok_or_else(|| StorageError::Other("无法确定文件名".into()))?,
        };
        let dst = dst_parent.join(&name);
        if src == dst {
            return self.meta_of(&src, Some(&name));
        }
        if let Ok(existing) = tokio::fs::symlink_metadata(&dst).await {
            if existing.is_dir() {
                return Err(StorageError::AlreadyExists(format!(
                    "目标位置已存在同名目录: {name}"
                )));
            }
            tokio::fs::remove_file(&dst).await?;
        }
        tokio::fs::rename(&src, &dst).await?;
        self.meta_of(&dst, Some(&name))
    }

    async fn copy_file(
        &self,
        file_id: &str,
        target_parent_id: &str,
        new_name: Option<&str>,
    ) -> StorageResult<FileMeta> {
        self.ensure_writable()?;
        let src = self.path_of(file_id)?;
        let dst_parent = self.path_of(target_parent_id)?;
        let name = match new_name {
            Some(name) => {
                Self::validate_name(name)?;
                name.to_string()
            }
            None => src
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .ok_or_else(|| StorageError::Other("无法确定文件名".into()))?,
        };
        let dst = dst_parent.join(&name);
        let meta = std::fs::metadata(&src)?;
        if meta.is_dir() {
            copy_dir_recursive(&src, &dst)?;
        } else {
            tokio::fs::copy(&src, &dst).await?;
        }
        let mut out = self.meta_of(&dst, Some(&name))?;
        if !out.is_dir {
            out.content_hash = hash::hash_file(&dst).await.ok().map(|h| h.sha1);
        }
        Ok(out)
    }

    async fn check_rapid_upload(
        &self,
        parent_id: &str,
        name: &str,
        content_hash: &str,
        size: u64,
    ) -> StorageResult<Option<String>> {
        if self.read_only {
            return Ok(None);
        }
        let parent = self.path_of(parent_id)?;
        let path = parent.join(name);
        let meta = match tokio::fs::metadata(&path).await {
            Ok(meta) => meta,
            Err(_) => return Ok(None),
        };
        if meta.is_dir() || meta.len() != size {
            return Ok(None);
        }
        let hashes = hash::hash_file(&path).await?;
        if hashes.sha1.eq_ignore_ascii_case(content_hash) {
            Ok(Some(self.file_id_of(&path)))
        } else {
            Ok(None)
        }
    }

    async fn quota(&self) -> StorageResult<Quota> {
        let total = fs2::total_space(&self.root).unwrap_or(0);
        let free = fs2::available_space(&self.root).unwrap_or(0);
        Ok(Quota {
            total,
            used: total.saturating_sub(free),
        })
    }

    fn clone_box(&self) -> Box<dyn StorageProvider> {
        Box::new(Self {
            id: self.id.clone(),
            root: self.root.clone(),
            read_only: self.read_only,
        })
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> StorageResult<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let target = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// 前端目录展示用能力预览。
pub fn caps_preview() -> ProviderCapabilities {
    ProviderCapabilities {
        read: true,
        write: true,
        range_read: true,
        rapid_upload: true,
        server_side_copy: true,
        can_move: true,
        quota: true,
        sha1: true,
        md5: true,
    }
}
