//! 云盘存储提供者统一抽象。
//!
//! 所有云盘适配器都实现 [`StorageProvider`]，上层 VFS 只依赖本 Trait，
//! 新增云盘时无需修改核心逻辑。

use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::time::SystemTime;
use tokio::io::AsyncRead;

use crate::utils::error::StorageError;

pub type StorageResult<T> = Result<T, StorageError>;

/// 云盘文件元数据（统一语义，屏蔽各家 API 差异）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileMeta {
    pub file_id: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub created_at: SystemTime,
    pub modified_at: SystemTime,
    pub content_hash: Option<String>,
    pub parent_id: String,
}

impl FileMeta {
    pub fn directory(
        file_id: impl Into<String>,
        name: impl Into<String>,
        parent_id: impl Into<String>,
    ) -> Self {
        let now = SystemTime::now();
        Self {
            file_id: file_id.into(),
            name: name.into(),
            is_dir: true,
            size: 0,
            created_at: now,
            modified_at: now,
            content_hash: None,
            parent_id: parent_id.into(),
        }
    }

    pub fn file(
        file_id: impl Into<String>,
        name: impl Into<String>,
        parent_id: impl Into<String>,
        size: u64,
    ) -> Self {
        let now = SystemTime::now();
        Self {
            file_id: file_id.into(),
            name: name.into(),
            is_dir: false,
            size,
            created_at: now,
            modified_at: now,
            content_hash: None,
            parent_id: parent_id.into(),
        }
    }

    pub fn with_times(mut self, created: SystemTime, modified: SystemTime) -> Self {
        self.created_at = created;
        self.modified_at = modified;
        self
    }

    pub fn with_hash(mut self, hash: Option<String>) -> Self {
        self.content_hash = hash;
        self
    }
}

/// 提供者能力声明，用于上层决定走秒传、直传还是服务端复制。
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    pub read: bool,
    pub write: bool,
    pub range_read: bool,
    pub rapid_upload: bool,
    pub server_side_copy: bool,
    pub can_move: bool,
    pub quota: bool,
    pub sha1: bool,
    pub md5: bool,
}

impl Default for ProviderCapabilities {
    fn default() -> Self {
        Self {
            read: true,
            write: true,
            range_read: true,
            rapid_upload: false,
            server_side_copy: false,
            can_move: true,
            quota: true,
            sha1: true,
            md5: false,
        }
    }
}

impl ProviderCapabilities {
    pub fn read_only() -> Self {
        Self {
            write: false,
            rapid_upload: false,
            server_side_copy: false,
            can_move: false,
            ..Default::default()
        }
    }
}

/// 容量信息。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Quota {
    pub total: u64,
    pub used: u64,
}

impl Quota {
    pub fn free(&self) -> u64 {
        self.total.saturating_sub(self.used)
    }

    pub fn usage_ratio(&self) -> f32 {
        if self.total == 0 {
            0.0
        } else {
            (self.used as f64 / self.total as f64).clamp(0.0, 1.0) as f32
        }
    }
}

/// 云盘存储提供者统一接口。
#[async_trait]
pub trait StorageProvider: Send + Sync {
    /// 实例 ID（即 storage id）。
    fn id(&self) -> &str;

    /// 提供者类型标识，例如 `aliyundrive_open`。
    fn provider_type(&self) -> &'static str;

    /// 根目录 file id。
    fn root_id(&self) -> String {
        "root".to_string()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }

    /// 授权刷新（Access Token 续期 / Cookie 校验）。
    async fn refresh_auth(&self) -> StorageResult<()>;

    /// 当前访问令牌距过期还剩多少秒；`None` 表示适配器不提供精确到期时间。
    ///
    /// 后台续期任务会优先使用该值：剩余时间充足时跳过，临近到期才刷新。
    async fn credential_expiry_secs(&self) -> Option<u64> {
        None
    }

    /// 导出刷新后的可持久化凭证（仅包含需要写回配置的字段）。
    ///
    /// 大多数云盘无需持久化；115 等会轮换 Refresh Token 的适配器返回新值，
    /// 由 StorageManager 加密写回数据库，避免重启后使用已作废的令牌。
    async fn export_credentials(&self) -> Option<serde_json::Value> {
        None
    }

    /// 列出目录下全部条目（适配器内部负责分页聚合）。
    async fn list_dir(&self, dir_id: &str) -> StorageResult<Vec<FileMeta>>;

    /// 查询单个文件/目录元数据。
    async fn get_meta(&self, file_id: &str) -> StorageResult<FileMeta>;

    /// 随机读：范围读取，用于 FUSE/WebDAV 的随机访问。
    async fn read_range(&self, file_id: &str, offset: u64, length: u64) -> StorageResult<Bytes>;

    /// 创建目录。
    async fn create_dir(&self, parent_id: &str, name: &str) -> StorageResult<FileMeta>;

    /// 流式上传（可能内部分片），调用方保证 `size` 与实际字节数一致。
    async fn upload_file(
        &self,
        parent_id: &str,
        name: &str,
        size: u64,
        data: Box<dyn AsyncRead + Unpin + Send>,
    ) -> StorageResult<FileMeta>;

    /// 删除文件或目录（目录由适配器决定是否递归）。
    async fn delete(&self, file_id: &str) -> StorageResult<()>;

    /// 移动 / 重命名。
    async fn move_file(
        &self,
        file_id: &str,
        target_parent_id: &str,
        new_name: Option<&str>,
    ) -> StorageResult<FileMeta>;

    /// 服务端复制（不支持时上层退化为流式直传）。
    async fn copy_file(
        &self,
        _file_id: &str,
        _target_parent_id: &str,
        _new_name: Option<&str>,
    ) -> StorageResult<FileMeta> {
        Err(StorageError::Unsupported("该云盘不支持服务端复制".into()))
    }

    /// 秒传校验：命中返回目标 file id。
    async fn check_rapid_upload(
        &self,
        _parent_id: &str,
        _name: &str,
        _content_hash: &str,
        _size: u64,
    ) -> StorageResult<Option<String>> {
        Ok(None)
    }

    /// 容量查询。
    async fn quota(&self) -> StorageResult<Quota> {
        Err(StorageError::Unsupported("该云盘不支持容量查询".into()))
    }

    /// 克隆为 Trait 对象（便于在并发任务中共享）。
    fn clone_box(&self) -> Box<dyn StorageProvider>;
}

impl Clone for Box<dyn StorageProvider> {
    fn clone(&self) -> Self {
        self.clone_box()
    }
}
