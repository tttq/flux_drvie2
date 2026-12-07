//! 虚拟文件系统核心：目录树、inode 映射、元数据缓存、随机读写、加密、权限与事件。

use crate::config::{normalize_mount_path, AppConfig};
use crate::core::encrypt::Encryptor;
use crate::core::event::{EventBus, EventDraft, EventKind};
use crate::core::inode::{InodeStore, NewNode, NodeRecord, ROOT_INODE, VIRTUAL_MOUNT_ID};
use crate::core::io_scheduler::IoEngine;
use crate::core::meta_cache::MetaCache;
use crate::core::permission::PosixAttr;
use crate::core::write::{WriteKind, WriteSession};
use crate::storage::manager::{StorageManager, StorageRecord};
use crate::storage::traits::{FileMeta, Quota, StorageProvider};
use crate::utils::db::{now_ms, Db};
use crate::utils::error::{FluxError, Result, StorageError};
use crate::utils::stream::range_stream;
use base64::Engine;
use bytes::Bytes;
use futures::stream::BoxStream;
use futures::StreamExt;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWriteExt};

const PENDING_PREFIX: &str = "pending:";
const TRANSFER_BUFFER: usize = 1024 * 1024;

#[derive(Clone)]
pub struct VfsCore {
    inner: Arc<Inner>,
}

struct Inner {
    db: Db,
    inodes: InodeStore,
    storages: Arc<StorageManager>,
    cache: Arc<MetaCache>,
    io: Arc<IoEngine>,
    events: EventBus,
    cfg: Arc<AppConfig>,
    write_sessions: tokio::sync::Mutex<HashMap<i64, WriteSession>>,
    memory_used: AtomicU64,
    memory_limit: AtomicU64,
    crypto: Option<Arc<Encryptor>>,
    encrypted_paths: Vec<String>,
    dir_preload: AtomicBool,
    preload_depth: AtomicU32,
    /// 单次目录同步可派发的预加载任务预算，防止深度 10 时指数级爆炸。
    preload_budget: AtomicU32,
    /// 全局预加载并发限制，避免每次递归都新建一套信号量造成请求风暴。
    preload_sem: Arc<tokio::sync::Semaphore>,
    preload_active: AtomicBool,
    security_enabled: AtomicBool,
    sync_locks: Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>,
    api_quota: Mutex<Option<(Quota, Instant)>>,
    temp_dir: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
pub struct VfsNode {
    pub inode: i64,
    pub mount_id: String,
    pub file_id: String,
    pub parent_inode: i64,
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub created_at: i64,
    pub modified_at: i64,
    pub content_hash: Option<String>,
    pub attr: PosixAttr,
    pub encrypted: bool,
}

impl VfsNode {
    fn from_record(record: &NodeRecord, path: String, size_override: Option<u64>) -> Self {
        Self {
            inode: record.inode,
            mount_id: record.mount_id.clone(),
            file_id: record.file_id.clone(),
            parent_inode: record.parent_inode,
            name: record.name.clone(),
            path,
            is_dir: record.is_dir,
            size: size_override.unwrap_or(record.size),
            created_at: record.created_at,
            modified_at: record.modified_at,
            content_hash: record.content_hash.clone(),
            attr: PosixAttr {
                uid: record.uid,
                gid: record.gid,
                mode: record.mode,
                nlink: record.nlink,
            },
            encrypted: record.encrypted,
        }
    }

    pub fn is_pending(&self) -> bool {
        self.file_id.starts_with(PENDING_PREFIX)
    }
}

#[derive(Debug, Default, Clone)]
pub struct SetAttr {
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub mode: Option<u32>,
    pub size: Option<u64>,
    pub mtime: Option<i64>,
}

/// 跨云复制/上传任务的进度与取消控制。
#[derive(Clone, Default)]
pub struct TransferControl {
    pub progress: Arc<AtomicU64>,
    pub cancel: Arc<AtomicBool>,
    pub paused: Arc<AtomicBool>,
    pub notify: Arc<tokio::sync::Notify>,
}

impl TransferControl {
    pub async fn wait_if_paused(&self) -> Result<()> {
        while self.paused.load(Ordering::Relaxed) {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(FluxError::Conflict("任务已取消".into()));
            }
            self.notify.notified().await;
        }
        if self.cancel.load(Ordering::Relaxed) {
            return Err(FluxError::Conflict("任务已取消".into()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DiskStat {
    pub total: u64,
    pub used: u64,
    pub free: u64,
}

impl VfsCore {
    pub async fn new(
        db: Db,
        storages: Arc<StorageManager>,
        io: Arc<IoEngine>,
        cfg: Arc<AppConfig>,
    ) -> Result<Self> {
        let inodes = InodeStore::new(db.clone());
        inodes.ensure_root().await?;
        let temp_dir = cfg.temp_dir();
        tokio::fs::create_dir_all(&temp_dir).await.map_err(|err| {
            FluxError::Config(format!("无法创建临时目录 {}: {err}", temp_dir.display()))
        })?;
        let cache = Arc::new(MetaCache::new(
            cfg.cache.meta_cache_size,
            cfg.cache.meta_cache_ttl,
        ));
        let events = EventBus::new(db.clone(), cfg.cache.event_retention).await?;

        let crypto = {
            let password = Self::load_or_create_encryption_password(&db, &cfg).await?;
            if password.trim().is_empty() {
                None
            } else {
                let salt_key = "security.encrypt_salt";
                let salt_b64 = match db.get_setting(salt_key).await? {
                    Some(value) => value,
                    None => {
                        let salt = Encryptor::generate_salt();
                        let encoded = base64::engine::general_purpose::STANDARD.encode(salt);
                        db.set_setting(salt_key, &encoded).await?;
                        encoded
                    }
                };
                let salt = base64::engine::general_purpose::STANDARD
                    .decode(salt_b64)
                    .map_err(|err| FluxError::Config(format!("加密盐值损坏: {err}")))?;
                Some(Arc::new(Encryptor::new(&password, &salt)?))
            }
        };

        let vfs = Self {
            inner: Arc::new(Inner {
                db,
                inodes,
                storages,
                cache,
                io,
                events,
                cfg: cfg.clone(),
                write_sessions: tokio::sync::Mutex::new(HashMap::new()),
                memory_used: AtomicU64::new(0),
                memory_limit: AtomicU64::new(cfg.max_buffer_bytes()),
                crypto,
                encrypted_paths: cfg
                    .security
                    .encrypted_paths
                    .iter()
                    .map(|p| normalize_mount_path(p))
                    .collect(),
                dir_preload: AtomicBool::new(cfg.cache.dir_preload),
                preload_depth: AtomicU32::new(cfg.cache.preload_depth.min(64)),
                preload_budget: AtomicU32::new(2048),
                preload_sem: Arc::new(tokio::sync::Semaphore::new(4)),
                preload_active: AtomicBool::new(false),
                security_enabled: AtomicBool::new(cfg.security.enabled),
                sync_locks: Mutex::new(HashMap::new()),
                api_quota: Mutex::new(None),
                temp_dir,
            }),
        };

        // 清理上次异常退出遗留的未完成节点与临时文件。
        vfs.cleanup_stale().await?;
        // 恢复所有云盘挂载点。
        for storage in vfs.inner.storages.list() {
            if !storage.enabled {
                continue;
            }
            if let Err(err) = vfs.ensure_storage_root(&storage).await {
                tracing::warn!(storage = %storage.name, "恢复挂载点失败: {err}");
            }
        }
        Ok(vfs)
    }

    pub fn config(&self) -> &AppConfig {
        &self.inner.cfg
    }

    /// 首次启动自动生成随机加密密码；同时写入数据库与 0600 权限的密钥文件。
    async fn load_or_create_encryption_password(db: &Db, cfg: &AppConfig) -> Result<String> {
        if let Some(password) = cfg
            .security
            .encrypt_password
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Ok(password.to_string());
        }
        if let Some(password) = db
            .get_setting("security.encrypt_password")
            .await?
            .filter(|value| !value.trim().is_empty())
        {
            return Ok(password);
        }
        let key_path = cfg.data_dir().join("security.encrypt_password");
        tokio::fs::create_dir_all(cfg.data_dir()).await?;
        if let Ok(password) = tokio::fs::read_to_string(&key_path).await {
            let password = password.trim().to_string();
            if !password.is_empty() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = tokio::fs::set_permissions(
                        &key_path,
                        std::fs::Permissions::from_mode(0o600),
                    )
                    .await;
                }
                db.set_setting("security.encrypt_password", &password)
                    .await?;
                return Ok(password);
            }
        }
        let mut raw = [0u8; 32];
        use rand::RngCore;
        rand::thread_rng().fill_bytes(&mut raw);
        let password = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
        db.set_setting("security.encrypt_password", &password)
            .await?;
        let mut options = tokio::fs::OpenOptions::new();
        options.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            options.mode(0o600);
        }
        let mut file = options.open(&key_path).await.map_err(|err| {
            FluxError::Config(format!("无法保存加密密钥 {}: {err}", key_path.display()))
        })?;
        use tokio::io::AsyncWriteExt;
        file.write_all(password.as_bytes()).await?;
        file.flush().await?;
        tracing::warn!(
            "首次启动已生成随机 security.encrypt_password，并保存到 {}（权限 0600）",
            key_path.display()
        );
        Ok(password)
    }

    pub fn security_enabled(&self) -> bool {
        self.inner.security_enabled.load(Ordering::Relaxed)
    }

    pub fn set_security_enabled(&self, enabled: bool) {
        self.inner
            .security_enabled
            .store(enabled, Ordering::Relaxed);
    }

    pub fn db(&self) -> &Db {
        &self.inner.db
    }

    pub fn inodes(&self) -> &InodeStore {
        &self.inner.inodes
    }

    pub fn storages(&self) -> &Arc<StorageManager> {
        &self.inner.storages
    }

    pub fn io(&self) -> &Arc<IoEngine> {
        &self.inner.io
    }

    pub fn cache(&self) -> &Arc<MetaCache> {
        &self.inner.cache
    }

    pub fn crypto(&self) -> Option<Arc<Encryptor>> {
        self.inner.crypto.clone()
    }

    pub fn temp_dir(&self) -> &Path {
        &self.inner.temp_dir
    }

    pub fn subscribe_events(
        &self,
    ) -> tokio::sync::broadcast::Receiver<crate::core::event::FileEvent> {
        self.inner.events.subscribe()
    }

    pub async fn recent_events(&self, limit: i64) -> Result<Vec<crate::core::event::FileEvent>> {
        self.inner.events.recent(limit).await
    }

    fn publish(&self, draft: EventDraft) {
        self.inner.events.publish(draft);
    }

    pub async fn memory_used(&self) -> u64 {
        self.inner.memory_used.load(Ordering::Relaxed)
    }

    pub fn memory_limit(&self) -> u64 {
        self.inner.memory_limit.load(Ordering::Relaxed)
    }

    pub fn set_memory_limit(&self, bytes: u64) {
        self.inner
            .memory_limit
            .store(bytes.max(8 * 1024 * 1024), Ordering::Relaxed);
    }

    pub fn set_preload(&self, enabled: bool, depth: u32) {
        self.inner.dir_preload.store(enabled, Ordering::Relaxed);
        self.inner
            .preload_depth
            .store(depth.clamp(1, 64), Ordering::Relaxed);
    }

    async fn cleanup_stale(&self) -> Result<()> {
        let removed = sqlx::query("DELETE FROM nodes WHERE file_id LIKE 'pending:%'")
            .execute(self.inner.db.pool())
            .await?;
        if removed.rows_affected() > 0 {
            tracing::info!(count = removed.rows_affected(), "清理未完成的临时文件节点");
        }
        let mut rd = tokio::fs::read_dir(&self.inner.temp_dir).await?;
        while let Some(entry) = rd.next_entry().await? {
            let path = entry.path();
            if path
                .file_name()
                .map(|n| n.to_string_lossy().starts_with("flux-"))
                .unwrap_or(false)
            {
                let _ = tokio::fs::remove_file(&path).await;
            }
        }
        Ok(())
    }

    /// 是否为加密目录（路径前缀匹配）。
    pub fn is_encrypted_path(&self, path: &str) -> bool {
        let path = normalize_mount_path(path);
        self.inner.encrypted_paths.iter().any(|prefix| {
            path == *prefix
                || (path.starts_with(prefix.as_str())
                    && path.as_bytes().get(prefix.len()) == Some(&b'/'))
        })
    }

    fn cloud_name(&self, name: &str, encrypted: bool) -> String {
        if encrypted {
            if let Some(crypto) = &self.inner.crypto {
                return crypto.encrypt_name(name);
            }
        }
        name.to_string()
    }

    fn display_name(&self, name: &str, encrypted: bool) -> Option<String> {
        if encrypted {
            self.inner
                .crypto
                .as_ref()
                .and_then(|crypto| crypto.decrypt_name(name))
        } else {
            Some(name.to_string())
        }
    }

    fn new_temp_path(&self) -> PathBuf {
        self.inner
            .temp_dir
            .join(format!("flux-upload-{}", uuid::Uuid::new_v4()))
    }

    async fn ensure_storage_root(&self, storage: &StorageRecord) -> Result<Option<i64>> {
        let Some(provider) = self.inner.storages.get_provider(&storage.id) else {
            return Ok(None);
        };
        let mount_path = normalize_mount_path(&storage.mount_path);
        if mount_path == "/" {
            return Err(FluxError::Config("云盘挂载路径不能是根目录".into()));
        }
        let root_id = storage
            .root_file_id
            .clone()
            .unwrap_or_else(|| provider.root_id());
        let name = mount_path
            .rsplit('/')
            .next()
            .unwrap_or(&storage.name)
            .to_string();
        let parent_path = parent_of(&mount_path);
        let parent_inode = self.inner.inodes.ensure_virtual_path(&parent_path).await?;
        let now = now_ms();
        let encrypted = storage.encrypt_enabled || self.is_encrypted_path(&mount_path);
        if let Some(existing) = self.inner.inodes.find_child(parent_inode, &name).await? {
            if existing.mount_id != storage.id {
                return Err(FluxError::Conflict(format!(
                    "挂载点 {mount_path} 已被其他云盘占用"
                )));
            }
            if existing.file_id != root_id {
                self.inner
                    .inodes
                    .update_file_id(existing.inode, &root_id)
                    .await?;
            }
            if existing.encrypted != encrypted {
                self.inner
                    .inodes
                    .set_encrypted(existing.inode, encrypted)
                    .await?;
            }
            // 挂载点的云端内容可能已变化，标记为待刷新，首次 readdir 立即同步。
            self.inner.inodes.mark_synced(existing.inode, 0).await?;
            return Ok(Some(existing.inode));
        }
        let inode = self
            .inner
            .inodes
            .insert(NewNode {
                mount_id: storage.id.clone(),
                file_id: root_id,
                parent_inode,
                name: name.clone(),
                is_dir: true,
                size: 0,
                created_at: now,
                modified_at: now,
                content_hash: None,
                uid: self.inner.cfg.mount.default_uid,
                gid: self.inner.cfg.mount.default_gid,
                mode: self.inner.cfg.mount.dir_mode(),
                encrypted,
            })
            .await?;
        // 新建挂载点的目录内容来自云端，不能沿用“空目录刚同步”的状态。
        self.inner.inodes.mark_synced(inode, 0).await?;
        self.inner.cache.invalidate(parent_inode).await;
        Ok(Some(inode))
    }

    /// 云盘新增/修改后同步挂载点。
    pub async fn sync_storage(&self, storage: &StorageRecord) -> Result<()> {
        self.ensure_storage_root(storage).await?;
        self.inner.cache.clear().await;
        Ok(())
    }

    pub async fn remove_storage_tree(&self, storage_id: &str) -> Result<()> {
        self.inner.inodes.delete_mount_tree(storage_id).await?;
        self.inner.cache.clear().await;
        Ok(())
    }

    fn node_path_sync(&self, parent_path: &str, name: &str) -> String {
        if parent_path == "/" {
            format!("/{name}")
        } else {
            format!("{}/{}", parent_path.trim_end_matches('/'), name)
        }
    }

    fn node_from(&self, record: &NodeRecord, path: String, size: Option<u64>) -> VfsNode {
        VfsNode::from_record(record, path, size)
    }

    /// 读取节点（不访问云端）。
    pub async fn getattr(&self, inode: i64) -> Result<VfsNode> {
        let record = self.inner.inodes.get(inode).await?;
        let path = self.inner.inodes.path_of(inode).await?;
        let size = self.session_size(inode).await;
        Ok(self.node_from(&record, path, size))
    }

    async fn session_size(&self, inode: i64) -> Option<u64> {
        let sessions = self.inner.write_sessions.lock().await;
        sessions.get(&inode).map(|s| s.len)
    }

    /// 名称查询；未命中时按 TTL 触发目录增量刷新。
    pub async fn lookup(&self, parent: i64, name: &str) -> Result<VfsNode> {
        if name.is_empty() || name == "." || name == ".." {
            return Err(FluxError::Invalid("非法文件名".into()));
        }
        let parent_node = self.inner.inodes.get(parent).await?;
        if !parent_node.is_dir {
            return Err(FluxError::Invalid("父节点不是目录".into()));
        }
        let parent_path = self.inner.inodes.path_of(parent).await?;
        let stale = !parent_node.is_virtual() && self.dir_stale(&parent_node);
        if stale {
            // 关闭缓存的挂载点每次 lookup 都回源；开启缓存时也只在 TTL 过期后刷新。
            self.sync_dir(&parent_node).await?;
        }
        if let Some(child) = self.inner.inodes.find_child(parent, name).await? {
            let path = self.node_path_sync(&parent_path, &child.name);
            let size = self.session_size(child.inode).await;
            return Ok(self.node_from(&child, path, size));
        }
        if parent_node.is_virtual() {
            return Err(FluxError::NotFound(name.to_string()));
        }
        // 缓存未命中时刷新一次目录；网络/授权错误应如实上报，不能伪装成“文件不存在”。
        if !stale {
            self.sync_dir(&parent_node).await?;
            if let Some(child) = self.inner.inodes.find_child(parent, name).await? {
                let path = self.node_path_sync(&parent_path, &child.name);
                let size = self.session_size(child.inode).await;
                return Ok(self.node_from(&child, path, size));
            }
        }
        Err(FluxError::NotFound(name.to_string()))
    }

    fn dir_stale(&self, node: &NodeRecord) -> bool {
        // 该挂载路径关闭缓存后，每次 readdir 都回源；不受全局 TTL 影响。
        if !self.inner.storages.cache_enabled(&node.mount_id) {
            return true;
        }
        match node.synced_at {
            None => true,
            Some(at) => {
                let ttl = self.inner.cache.ttl() as i64 * 1000;
                now_ms().saturating_sub(at) > ttl
            }
        }
    }

    pub async fn readdir(&self, inode: i64) -> Result<Vec<VfsNode>> {
        let node = self.inner.inodes.get(inode).await?;
        if !node.is_dir {
            return Err(FluxError::Invalid("不是目录".into()));
        }
        if !node.is_virtual() && self.dir_stale(&node) {
            // 目录刷新失败时不能把网络/授权错误伪装成空目录。
            self.sync_dir(&node).await?;
        }
        let path = self.inner.inodes.path_of(inode).await?;
        let children = self.inner.inodes.children(inode).await?;
        let sessions = self.inner.write_sessions.lock().await;
        Ok(children
            .iter()
            .map(|child| {
                let size = sessions.get(&child.inode).map(|s| s.len);
                self.node_from(child, self.node_path_sync(&path, &child.name), size)
            })
            .collect())
    }

    async fn sync_guard(&self, inode: i64) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.inner.sync_locks.lock().expect("sync locks poisoned");
        locks
            .entry(inode)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// 目录增量刷新：云端与本地逐个比对，只更新变动项并补发事件。
    pub async fn sync_dir(&self, node: &NodeRecord) -> Result<usize> {
        self.sync_dir_inner(node, true).await
    }

    async fn sync_dir_inner(&self, node: &NodeRecord, allow_preload: bool) -> Result<usize> {
        if !node.is_dir || node.is_virtual() {
            return Ok(0);
        }
        let guard = self.sync_guard(node.inode).await;
        let _lock = guard.lock().await;
        let provider = self
            .inner
            .storages
            .get_provider(&node.mount_id)
            .ok_or_else(|| FluxError::Storage(StorageError::Auth("云盘不可用".into())))?;
        let metas = provider.list_dir(&node.file_id).await?;
        let encrypted = node.encrypted;
        if encrypted && self.inner.crypto.is_none() {
            return Err(FluxError::Config(
                "该目录已启用加密，但当前配置缺少 security.encrypt_password，拒绝同步以免误删/隐藏文件"
                    .into(),
            ));
        }
        let mut cloud: HashMap<String, FileMeta> = HashMap::new();
        let mut encrypted_names = 0usize;
        let mut decrypted_names = 0usize;
        let parent_path = self.inner.inodes.path_of(node.inode).await?;
        let mut child_encrypted: HashMap<String, bool> = HashMap::new();
        for mut meta in metas {
            if meta.name.is_empty() || meta.name == "." || meta.name == ".." {
                continue;
            }
            let mut item_encrypted = encrypted;
            if encrypted && Encryptor::is_encrypted_name(&meta.name) {
                encrypted_names += 1;
            }
            let name = if encrypted {
                // 加密挂载点里可能存在用户此前通过官方 App 上传的明文文件。
                // 这些文件不应该被隐藏，否则“选择云盘文件夹”看得到、本地挂载点却是空的。
                // 能解密的名字按加密项处理；解不开的保留原名，按明文项兼容。
                match self.display_name(&meta.name, true) {
                    Some(value) => {
                        decrypted_names += 1;
                        Some(value)
                    }
                    None => {
                        item_encrypted = false;
                        Some(meta.name.clone())
                    }
                }
            } else if Encryptor::is_encrypted_name(&meta.name) {
                // 旧版 `security.encrypted_paths` 只标记子路径，父目录本身不加密。
                // 父目录同步时必须尝试解密，再用明文路径判断该子项是否属于加密路径，
                // 否则会把同一个云端目录以密文名重复插入。
                let candidate = self.display_name(&meta.name, true);
                match candidate {
                    Some(value)
                        if self.is_encrypted_path(&self.node_path_sync(&parent_path, &value)) =>
                    {
                        item_encrypted = true;
                        Some(value)
                    }
                    _ => Some(meta.name.clone()),
                }
            } else {
                Some(meta.name.clone())
            };
            let Some(name) = name else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            // 加密文件在云端看到的是密文长度，目录刷新时还原为明文长度，
            // 否则 getattr 会把多出的头部/分块标记长度误报给上层。
            if item_encrypted && !meta.is_dir {
                if let Some(crypto) = &self.inner.crypto {
                    meta.size = crypto.plain_size(meta.size);
                }
            }
            child_encrypted.insert(name.clone(), item_encrypted);
            cloud.insert(name, meta);
        }
        if encrypted && encrypted_names > 0 && decrypted_names == 0 {
            return Err(FluxError::Config(
                "加密目录中的文件无法用当前密码解密，请检查 security.encrypt_password 是否与启用加密时一致"
                    .into(),
            ));
        }
        let existing = self.inner.inodes.children(node.inode).await?;
        let mut existing_by_name: HashMap<String, NodeRecord> = existing
            .into_iter()
            .map(|record| (record.name.clone(), record))
            .collect();
        let now = now_ms();
        let mut changed = 0usize;
        let mut child_inodes = Vec::new();

        for (name, meta) in &cloud {
            if let Some(current) = existing_by_name.remove(name) {
                let expected_encrypted = child_encrypted.get(name).copied().unwrap_or(encrypted);
                let mut updated = false;
                if current.file_id != meta.file_id {
                    self.inner
                        .inodes
                        .update_file_id(current.inode, &meta.file_id)
                        .await?;
                    updated = true;
                }
                if current.encrypted != expected_encrypted {
                    self.inner
                        .inodes
                        .set_encrypted(current.inode, expected_encrypted)
                        .await?;
                    updated = true;
                }
                if current.is_dir != meta.is_dir
                    || current.size != meta.size
                    || current.modified_at != crate::utils::db::system_to_ms(meta.modified_at)
                {
                    let mut plain = meta.clone();
                    plain.name = name.clone();
                    plain.file_id = meta.file_id.clone();
                    self.inner
                        .inodes
                        .update_from_meta(
                            current.inode,
                            &plain,
                            if meta.is_dir { None } else { Some(now) },
                        )
                        .await?;
                    updated = true;
                }
                if updated {
                    changed += 1;
                    self.publish(EventDraft {
                        kind: Some(EventKind::Modify),
                        inode: Some(current.inode),
                        parent_inode: Some(node.inode),
                        name: Some(name.clone()),
                        mount_id: Some(node.mount_id.clone()),
                        source: "refresh".into(),
                        ..Default::default()
                    });
                }
                child_inodes.push(current.inode);
            } else {
                let mut plain = meta.clone();
                plain.name = name.clone();
                plain.parent_id = node.file_id.clone();
                let inode = self
                    .inner
                    .inodes
                    .insert(NewNode {
                        mount_id: node.mount_id.clone(),
                        file_id: plain.file_id.clone(),
                        parent_inode: node.inode,
                        name: name.clone(),
                        is_dir: plain.is_dir,
                        size: plain.size,
                        created_at: crate::utils::db::system_to_ms(plain.created_at),
                        modified_at: crate::utils::db::system_to_ms(plain.modified_at),
                        content_hash: plain.content_hash.clone(),
                        uid: self.inner.cfg.mount.default_uid,
                        gid: self.inner.cfg.mount.default_gid,
                        mode: if plain.is_dir {
                            self.inner.cfg.mount.dir_mode()
                        } else {
                            self.inner.cfg.mount.file_mode()
                        },
                        encrypted: child_encrypted.get(name).copied().unwrap_or(encrypted),
                    })
                    .await?;
                child_inodes.push(inode);
                changed += 1;
                self.publish(EventDraft {
                    kind: Some(EventKind::Create),
                    inode: Some(inode),
                    parent_inode: Some(node.inode),
                    name: Some(name.clone()),
                    mount_id: Some(node.mount_id.clone()),
                    source: "refresh".into(),
                    ..Default::default()
                });
            }
        }

        // 云端已删除的条目：本地递归清理（保留正在写入的 pending 节点）。
        for (name, record) in existing_by_name {
            if record.file_id.starts_with(PENDING_PREFIX) {
                child_inodes.push(record.inode);
                continue;
            }
            self.inner.inodes.delete_subtree(record.inode).await?;
            changed += 1;
            self.publish(EventDraft {
                kind: Some(EventKind::Delete),
                inode: Some(record.inode),
                parent_inode: Some(node.inode),
                name: Some(name),
                mount_id: Some(node.mount_id.clone()),
                source: "refresh".into(),
                ..Default::default()
            });
        }

        self.inner.inodes.mark_synced(node.inode, now).await?;
        self.inner.cache.put(node.inode, child_inodes.clone()).await;
        self.inner.cache.invalidate(node.parent_inode).await;

        // 关闭缓存的挂载点已要求每次回源，再递归预加载只会放大云端请求。
        if allow_preload
            && self.inner.dir_preload.load(Ordering::Relaxed)
            && self.inner.storages.cache_enabled(&node.mount_id)
        {
            let depth = self.inner.preload_depth.load(Ordering::Relaxed).min(64);
            if depth > 0 {
                self.spawn_preload(child_inodes, depth, true);
            }
        }
        Ok(changed)
    }

    fn spawn_preload(&self, inodes: Vec<i64>, depth: u32, root: bool) {
        if inodes.is_empty() || depth == 0 {
            return;
        }
        // 只有最外层同步负责重置预算；递归层共享同一份额度。
        let owns_run = root
            && self
                .inner
                .preload_active
                .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok();
        if owns_run {
            self.inner.preload_budget.store(2048, Ordering::Relaxed);
        }
        let vfs = self.clone();
        tokio::spawn(async move {
            for inode in inodes.into_iter().take(64) {
                let remaining = {
                    let budget = &vfs.inner.preload_budget;
                    let mut current = budget.load(Ordering::Relaxed);
                    loop {
                        if current == 0 {
                            break 0;
                        }
                        match budget.compare_exchange(
                            current,
                            current - 1,
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                        ) {
                            Ok(_) => break current - 1,
                            Err(actual) => current = actual,
                        }
                    }
                };
                if remaining == 0 {
                    break;
                }
                let permit = match vfs.inner.preload_sem.clone().try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(_) => break,
                };
                let vfs = vfs.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Ok(node) = vfs.inner.inodes.get(inode).await {
                        if node.is_dir && !node.is_virtual() && vfs.dir_stale(&node) {
                            let _ = vfs.sync_dir_inner(&node, false).await;
                            if depth > 1 {
                                if let Ok(children) = vfs.inner.inodes.children(inode).await {
                                    let dirs: Vec<i64> = children
                                        .iter()
                                        .filter(|c| c.is_dir && !c.is_virtual())
                                        .map(|c| c.inode)
                                        .take(32)
                                        .collect();
                                    vfs.spawn_preload(dirs, depth - 1, false);
                                }
                            }
                        }
                    }
                });
            }
            if owns_run {
                vfs.inner.preload_active.store(false, Ordering::Relaxed);
            }
        });
    }

    /// 随机读：写会话优先，其次云端（必要时解密）。
    pub async fn read(&self, inode: i64, offset: u64, size: u64) -> Result<Bytes> {
        if size == 0 {
            return Ok(Bytes::new());
        }
        let record = self.inner.inodes.get(inode).await?;
        if record.is_dir {
            return Err(FluxError::Invalid("不能读取目录".into()));
        }
        let mut sessions = self.inner.write_sessions.lock().await;
        if let Some(session) = sessions.get_mut(&inode) {
            match session.kind {
                WriteKind::New => {
                    if offset >= session.len {
                        return Ok(Bytes::new());
                    }
                    return session.read_new(offset, size).await;
                }
                WriteKind::Patch => {
                    if offset >= session.len {
                        return Ok(Bytes::new());
                    }
                    let want = size.min(session.len - offset);
                    let base_len = want.min(record.size.saturating_sub(offset));
                    let mut buf = if base_len == 0 {
                        Vec::new()
                    } else {
                        self.read_cloud(&record, offset, base_len).await?.to_vec()
                    };
                    if buf.len() < want as usize {
                        buf.resize(want as usize, 0);
                    }
                    return Ok(session.overlay(offset, Bytes::from(buf)));
                }
            }
        }
        drop(sessions);
        if offset >= record.size {
            return Ok(Bytes::new());
        }
        let want = size.min(record.size - offset);
        self.read_cloud(&record, offset, want).await
    }

    async fn read_cloud(&self, record: &NodeRecord, offset: u64, len: u64) -> Result<Bytes> {
        let provider = self.provider_for(record)?;
        if record.encrypted {
            let crypto = self
                .inner
                .crypto
                .as_ref()
                .ok_or_else(|| FluxError::Config("加密目录缺少加密密钥".into()))?;
            Ok(crypto
                .read_plain_range(provider, &record.file_id, offset, len)
                .await?)
        } else {
            Ok(self
                .inner
                .io
                .read_range(provider, &record.mount_id, &record.file_id, offset, len)
                .await?)
        }
    }

    fn provider_for(&self, record: &NodeRecord) -> Result<Arc<dyn StorageProvider>> {
        self.inner
            .storages
            .get_provider(&record.mount_id)
            .ok_or_else(|| {
                FluxError::Storage(StorageError::Auth(format!(
                    "云盘不可用: {}",
                    record.mount_id
                )))
            })
    }

    /// 写入：新文件落临时文件，已存在文件进入分段缓冲。
    pub async fn write(&self, inode: i64, offset: u64, data: &[u8]) -> Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        let record = self.inner.inodes.get(inode).await?;
        if record.is_dir {
            return Err(FluxError::Invalid("不能写入目录".into()));
        }
        let mut sessions = self.inner.write_sessions.lock().await;
        if let std::collections::hash_map::Entry::Vacant(entry) = sessions.entry(inode) {
            let session = if record.file_id.starts_with(PENDING_PREFIX) {
                WriteSession::new_file(inode, self.new_temp_path(), record.encrypted)
            } else {
                WriteSession::new_patch(inode, record.size, record.encrypted)
            };
            entry.insert(session);
        }
        let session = sessions.get_mut(&inode).expect("session exists");
        let is_patch = session.kind == WriteKind::Patch;
        if is_patch {
            let limit = self.inner.memory_limit.load(Ordering::Relaxed);
            let used = self.inner.memory_used.load(Ordering::Relaxed);
            if used + data.len() as u64 > limit {
                return Err(FluxError::NoSpace);
            }
        }
        let delta = session.write(offset, data).await?;
        if is_patch {
            if delta >= 0 {
                self.inner
                    .memory_used
                    .fetch_add(delta as u64, Ordering::Relaxed);
            } else {
                self.inner
                    .memory_used
                    .fetch_sub((-delta) as u64, Ordering::Relaxed);
            }
        }
        let new_len = session.len;
        drop(sessions);
        if new_len != record.size {
            self.inner
                .inodes
                .update_size(inode, new_len, now_ms())
                .await?;
        }
        Ok(data.len())
    }

    async fn drop_session(&self, inode: i64) -> Option<WriteSession> {
        let mut sessions = self.inner.write_sessions.lock().await;
        let session = sessions.remove(&inode)?;
        if session.memory > 0 {
            self.inner
                .memory_used
                .fetch_sub(session.memory, Ordering::Relaxed);
        }
        Some(session)
    }

    /// 新建文件（延迟到 flush 时才真正上传）。
    pub async fn create(
        &self,
        parent: i64,
        name: &str,
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<VfsNode> {
        let parent_node = self.inner.inodes.get(parent).await?;
        if !parent_node.is_dir {
            return Err(FluxError::Invalid("父节点不是目录".into()));
        }
        if parent_node.is_virtual() {
            return Err(FluxError::Forbidden("虚拟目录下不能创建文件".into()));
        }
        crate::storage::manager::validate_entry_name(name)?;
        if self.inner.inodes.find_child(parent, name).await?.is_some() {
            return Err(FluxError::AlreadyExists(name.to_string()));
        }
        let parent_path = self.inner.inodes.path_of(parent).await?;
        let path = self.node_path_sync(&parent_path, name);
        let encrypted = parent_node.encrypted || self.is_encrypted_path(&path);
        if encrypted {
            let crypto = self.crypto_or_err()?;
            if !crypto.can_encrypt_name(name) {
                return Err(FluxError::Invalid(
                    "加密目录中的文件名过长（需保证加密后不超过 255 字节）".into(),
                ));
            }
        }
        let now = now_ms();
        let file_id = format!("{PENDING_PREFIX}{}", uuid::Uuid::new_v4());
        let inode = self
            .inner
            .inodes
            .insert(NewNode {
                mount_id: parent_node.mount_id.clone(),
                file_id,
                parent_inode: parent,
                name: name.to_string(),
                is_dir: false,
                size: 0,
                created_at: now,
                modified_at: now,
                content_hash: None,
                uid,
                gid,
                mode,
                encrypted,
            })
            .await?;
        {
            let mut sessions = self.inner.write_sessions.lock().await;
            sessions.insert(
                inode,
                WriteSession::new_file(inode, self.new_temp_path(), encrypted),
            );
        }
        self.inner.cache.invalidate(parent).await;
        Ok(self.getattr(inode).await.unwrap_or_else(|_| VfsNode {
            inode,
            mount_id: parent_node.mount_id.clone(),
            file_id: PENDING_PREFIX.to_string(),
            parent_inode: parent,
            name: name.to_string(),
            path,
            is_dir: false,
            size: 0,
            created_at: now,
            modified_at: now,
            content_hash: None,
            attr: PosixAttr {
                uid,
                gid,
                mode,
                nlink: 1,
            },
            encrypted,
        }))
    }

    pub async fn mkdir(
        &self,
        parent: i64,
        name: &str,
        mode: u32,
        uid: u32,
        gid: u32,
        source: &str,
    ) -> Result<VfsNode> {
        let parent_node = self.inner.inodes.get(parent).await?;
        if !parent_node.is_dir {
            return Err(FluxError::Invalid("父节点不是目录".into()));
        }
        if parent_node.is_virtual() {
            return Err(FluxError::Forbidden("虚拟目录下不能创建目录".into()));
        }
        crate::storage::manager::validate_entry_name(name)?;
        if self.inner.inodes.find_child(parent, name).await?.is_some() {
            return Err(FluxError::AlreadyExists(name.to_string()));
        }
        let provider = self.provider_for(&parent_node)?;
        let parent_path = self.inner.inodes.path_of(parent).await?;
        let path = self.node_path_sync(&parent_path, name);
        let encrypted = parent_node.encrypted || self.is_encrypted_path(&path);
        if encrypted {
            let crypto = self.crypto_or_err()?;
            if !crypto.can_encrypt_name(name) {
                return Err(FluxError::Invalid(
                    "加密目录中的文件名过长（需保证加密后不超过 255 字节）".into(),
                ));
            }
        }
        let cloud_name = self.cloud_name(name, encrypted);
        let meta = provider
            .create_dir(&parent_node.file_id, &cloud_name)
            .await?;
        let inode = self
            .inner
            .inodes
            .insert(NewNode {
                mount_id: parent_node.mount_id.clone(),
                file_id: meta.file_id.clone(),
                parent_inode: parent,
                name: name.to_string(),
                is_dir: true,
                size: 0,
                created_at: crate::utils::db::system_to_ms(meta.created_at),
                modified_at: crate::utils::db::system_to_ms(meta.modified_at),
                content_hash: None,
                uid,
                gid,
                mode,
                encrypted,
            })
            .await?;
        self.inner.cache.invalidate(parent).await;
        self.publish(EventDraft {
            kind: Some(EventKind::Create),
            inode: Some(inode),
            parent_inode: Some(parent),
            name: Some(name.to_string()),
            mount_id: Some(parent_node.mount_id.clone()),
            source: source.to_string(),
            ..Default::default()
        });
        self.getattr(inode).await
    }

    pub async fn unlink(&self, parent: i64, name: &str, source: &str) -> Result<()> {
        let node = self.lookup(parent, name).await?;
        if node.is_dir {
            return Err(FluxError::Invalid("目标是目录".into()));
        }
        self.delete_node(&node, source).await
    }

    pub async fn rmdir(&self, parent: i64, name: &str, source: &str) -> Result<()> {
        let node = self.lookup(parent, name).await?;
        if !node.is_dir {
            return Err(FluxError::Invalid("目标不是目录".into()));
        }
        if node.parent_inode == ROOT_INODE
            || (node.mount_id != VIRTUAL_MOUNT_ID
                && self
                    .inner
                    .inodes
                    .get(node.parent_inode)
                    .await
                    .map(|p| p.is_virtual())
                    .unwrap_or(false))
        {
            return Err(FluxError::Forbidden("不能删除云盘挂载点".into()));
        }
        self.delete_node(&node, source).await
    }

    async fn delete_node(&self, node: &VfsNode, source: &str) -> Result<()> {
        if node.is_dir {
            let record = self.inner.inodes.get(node.inode).await?;
            if !record.is_virtual() && self.dir_stale(&record) {
                // 删除目录前必须确认云端真实内容；刷新失败时不能仅凭本地缓存
                // 认为目录为空，否则可能递归删除云端仍有数据的目录。
                self.sync_dir(&record).await?;
            }
            let count = self.inner.inodes.child_count(node.inode).await?;
            if count > 0 {
                return Err(FluxError::Conflict("目录非空".into()));
            }
        }
        if let Some(mut session) = self.drop_session(node.inode).await {
            session.cleanup().await;
        }
        if !node.file_id.starts_with(PENDING_PREFIX) {
            let record = self.inner.inodes.get(node.inode).await?;
            let provider = self.provider_for(&record)?;
            provider.delete(&node.file_id).await?;
        }
        self.inner.inodes.delete(node.inode).await?;
        self.inner.cache.invalidate(node.parent_inode).await;
        self.publish(EventDraft {
            kind: Some(EventKind::Delete),
            inode: Some(node.inode),
            parent_inode: Some(node.parent_inode),
            name: Some(node.name.clone()),
            mount_id: Some(node.mount_id.clone()),
            source: source.to_string(),
            ..Default::default()
        });
        Ok(())
    }

    pub async fn rename(
        &self,
        parent: i64,
        name: &str,
        new_parent: i64,
        new_name: &str,
        source: &str,
    ) -> Result<()> {
        crate::storage::manager::validate_entry_name(new_name)?;
        let node = self.lookup(parent, name).await?;
        let src = self.inner.inodes.get(node.inode).await?;
        if parent == new_parent && name == new_name {
            return Ok(());
        }
        let target_parent = self.inner.inodes.get(new_parent).await?;
        if !target_parent.is_dir {
            return Err(FluxError::Invalid("目标父节点不是目录".into()));
        }
        if src.is_virtual() && !target_parent.is_virtual() {
            return Err(FluxError::Forbidden("不能移动虚拟目录".into()));
        }
        if src.is_virtual() {
            return Err(FluxError::Forbidden("虚拟目录不支持重命名".into()));
        }
        if src.encrypted != target_parent.encrypted && !(!src.encrypted && parent == new_parent) {
            // 加密目录里已有的明文文件允许在本目录内改名，保持明文；
            // 跨加密/非加密目录移动仍需要重写文件名或内容，直接拒绝。
            return Err(FluxError::Unsupported(
                "暂不支持在加密目录与普通目录之间移动文件".into(),
            ));
        }
        if src.encrypted {
            let crypto = self.crypto_or_err()?;
            if !crypto.can_encrypt_name(new_name) {
                return Err(FluxError::Invalid(
                    "加密目录中的文件名过长（需保证加密后不超过 255 字节）".into(),
                ));
            }
        }
        if target_parent.is_virtual() {
            return Err(FluxError::Forbidden("不能移动到虚拟目录".into()));
        }
        if self.dir_stale(&target_parent) {
            self.sync_dir(&target_parent).await?;
        }
        if src.mount_id != target_parent.mount_id {
            return Err(FluxError::Unsupported(
                "不支持跨云盘重命名/移动，请使用跨云复制任务".into(),
            ));
        }
        if src.is_dir {
            // 禁止把目录移动到它自己或它的子孙目录中，否则会形成环。
            let mut cursor = target_parent.inode;
            loop {
                if cursor == src.inode {
                    return Err(FluxError::Invalid("不能把目录移动到自身或其子目录".into()));
                }
                if cursor == ROOT_INODE {
                    break;
                }
                cursor = self.inner.inodes.get(cursor).await?.parent_inode;
            }
        }
        // 覆盖目标。
        if let Some(existing) = self.inner.inodes.find_child(new_parent, new_name).await? {
            if existing.inode != src.inode {
                let existing_node = self
                    .getattr(existing.inode)
                    .await
                    .unwrap_or_else(|_| VfsNode::from_record(&existing, String::new(), None));
                if existing.is_dir {
                    let record = &existing;
                    if self.dir_stale(record) {
                        self.sync_dir(record).await?;
                    }
                    if self.inner.inodes.child_count(existing.inode).await? > 0 {
                        return Err(FluxError::Conflict("目标目录非空".into()));
                    }
                }
                self.delete_node(&existing_node, source).await?;
            }
        }
        let provider = self.provider_for(&src)?;
        let cloud_new_name = self.cloud_name(new_name, src.encrypted);
        if !src.file_id.starts_with(PENDING_PREFIX) {
            let meta = provider
                .move_file(&src.file_id, &target_parent.file_id, Some(&cloud_new_name))
                .await?;
            self.inner
                .inodes
                .update_file_id(src.inode, &meta.file_id)
                .await?;
        }
        self.inner
            .inodes
            .rename(src.inode, new_parent, new_name)
            .await?;
        self.inner.cache.invalidate(parent).await;
        self.inner.cache.invalidate(new_parent).await;
        self.publish(EventDraft {
            kind: Some(EventKind::Move),
            inode: Some(src.inode),
            parent_inode: Some(new_parent),
            name: Some(new_name.to_string()),
            old_parent: Some(parent),
            old_name: Some(name.to_string()),
            mount_id: Some(src.mount_id.clone()),
            source: source.to_string(),
        });
        Ok(())
    }

    pub async fn setattr(&self, inode: i64, attrs: SetAttr, source: &str) -> Result<VfsNode> {
        let record = self.inner.inodes.get(inode).await?;
        self.inner
            .inodes
            .set_attrs(inode, attrs.uid, attrs.gid, attrs.mode)
            .await?;
        if let Some(size) = attrs.size {
            if record.is_dir {
                return Err(FluxError::Invalid("目录不能设置大小".into()));
            }
            self.truncate(inode, size).await?;
        }
        self.publish(EventDraft {
            kind: Some(EventKind::Attr),
            inode: Some(inode),
            parent_inode: Some(record.parent_inode),
            name: Some(record.name.clone()),
            mount_id: Some(record.mount_id.clone()),
            source: source.to_string(),
            ..Default::default()
        });
        self.getattr(inode).await
    }

    pub async fn truncate(&self, inode: i64, new_size: u64) -> Result<()> {
        let record = self.inner.inodes.get(inode).await?;
        if record.is_dir {
            return Err(FluxError::Invalid("不能截断目录".into()));
        }
        let mut sessions = self.inner.write_sessions.lock().await;
        if let std::collections::hash_map::Entry::Vacant(entry) = sessions.entry(inode) {
            let session = if record.file_id.starts_with(PENDING_PREFIX) {
                WriteSession::new_file(inode, self.new_temp_path(), record.encrypted)
            } else {
                WriteSession::new_patch(inode, record.size, record.encrypted)
            };
            entry.insert(session);
        }
        let session = sessions.get_mut(&inode).expect("session exists");
        let old_memory = session.memory;
        session.set_len(new_size).await?;
        let new_memory = session.memory;
        drop(sessions);
        if old_memory != new_memory {
            if new_memory > old_memory {
                self.inner
                    .memory_used
                    .fetch_add(new_memory - old_memory, Ordering::Relaxed);
            } else {
                self.inner
                    .memory_used
                    .fetch_sub(old_memory - new_memory, Ordering::Relaxed);
            }
        }
        self.inner
            .inodes
            .update_size(inode, new_size, now_ms())
            .await?;
        Ok(())
    }

    /// 刷新单个文件元数据（容量/时间变化时使用）。
    pub async fn refresh_file(&self, inode: i64) -> Result<VfsNode> {
        let record = self.inner.inodes.get(inode).await?;
        if record.is_dir || record.is_virtual() {
            return self.getattr(inode).await;
        }
        let provider = self.provider_for(&record)?;
        let meta = provider.get_meta(&record.file_id).await?;
        let mut plain = meta.clone();
        if record.encrypted {
            if let Some(name) = self.display_name(&meta.name, true) {
                plain.name = name;
            } else {
                plain.name = record.name.clone();
            }
            // 云端大小是密文大小，保留本地明文大小。
            plain.size = record.size;
        }
        self.inner
            .inodes
            .update_from_meta(inode, &plain, Some(now_ms()))
            .await?;
        self.getattr(inode).await
    }

    /// 提交写会话：上传云端并替换旧文件。
    pub async fn flush(&self, inode: i64, source: &str) -> Result<()> {
        let Some(mut session) = self.drop_session(inode).await else {
            return Ok(());
        };
        let is_new = session.kind == WriteKind::New;
        if !session.dirty && !is_new {
            session.cleanup().await;
            return Ok(());
        }
        if is_new {
            // 空文件（touch）可能从未写入过，这里补建临时文件，确保 flush 能上传 0 字节。
            if let Err(err) = session.ensure_file().await {
                self.inner
                    .write_sessions
                    .lock()
                    .await
                    .insert(inode, session);
                return Err(err);
            }
        }
        let record = match self.inner.inodes.try_get(inode).await? {
            Some(record) if !record.is_dir => record,
            _ => {
                session.cleanup().await;
                return Ok(());
            }
        };
        let parent = self.inner.inodes.get(record.parent_inode).await?;
        let provider = self.provider_for(&record)?;
        let cloud_name = self.cloud_name(&record.name, record.encrypted);
        let result = if session.kind == WriteKind::New {
            self.upload_new_file(&record, &parent, provider, &mut session, &cloud_name)
                .await
        } else {
            self.upload_patch_file(&record, &parent, provider, &mut session, &cloud_name)
                .await
        };
        match result {
            Ok((file_id, plain_size, hash)) => {
                session.cleanup().await;
                sqlx::query(
                    "UPDATE nodes SET file_id = ?, size = ?, modified_at = ?, content_hash = ?, synced_at = ?
                     WHERE inode = ?",
                )
                .bind(&file_id)
                .bind(plain_size as i64)
                .bind(now_ms())
                .bind(hash.as_deref())
                .bind(now_ms())
                .bind(inode)
                .execute(self.inner.db.pool())
                .await?;
                self.inner.cache.invalidate(inode).await;
                self.inner.cache.invalidate(parent.inode).await;
                self.publish(EventDraft {
                    kind: Some(EventKind::Modify),
                    inode: Some(inode),
                    parent_inode: Some(parent.inode),
                    name: Some(record.name.clone()),
                    mount_id: Some(record.mount_id.clone()),
                    source: source.to_string(),
                    ..Default::default()
                });
                Ok(())
            }
            Err(err) => {
                // 上传失败时保留写会话，允许 fsync/close 重试，避免未落盘数据丢失。
                if session.memory > 0 {
                    self.inner
                        .memory_used
                        .fetch_add(session.memory, Ordering::Relaxed);
                }
                self.inner
                    .write_sessions
                    .lock()
                    .await
                    .insert(inode, session);
                self.inner.cache.invalidate(inode).await;
                Err(err)
            }
        }
    }

    async fn upload_new_file(
        &self,
        record: &NodeRecord,
        parent: &NodeRecord,
        provider: Arc<dyn StorageProvider>,
        session: &mut WriteSession,
        cloud_name: &str,
    ) -> Result<(String, u64, Option<String>)> {
        let plain_size = session.len;
        let temp = session
            .temp_path()
            .map(|p| p.to_path_buf())
            .ok_or_else(|| FluxError::Internal("新文件缺少临时文件".into()))?;
        if record.encrypted {
            let crypto = self.crypto_or_err()?;
            let cipher_size = crypto.cipher_size(plain_size);
            let (reader, writer) = tokio::io::duplex(TRANSFER_BUFFER);
            let crypto_task = crypto.clone();
            let temp_clone = temp.clone();
            let task = tokio::spawn(async move {
                let mut file = tokio::fs::File::open(&temp_clone).await?;
                let mut writer = writer;
                crypto_task.encrypt_copy(&mut file, &mut writer).await?;
                writer.shutdown().await?;
                Ok::<(), std::io::Error>(())
            });
            let meta = provider
                .upload_file(&parent.file_id, cloud_name, cipher_size, Box::new(reader))
                .await;
            match meta {
                Ok(meta) => match wait_task(task).await {
                    Ok(()) => Ok((meta.file_id, plain_size, None)),
                    Err(err) => {
                        let _ = provider.delete(&meta.file_id).await;
                        Err(err)
                    }
                },
                Err(err) => {
                    let _ = task.await;
                    Err(err.into())
                }
            }
        } else {
            let file = tokio::fs::File::open(&temp).await?;
            let meta = provider
                .upload_file(&parent.file_id, cloud_name, plain_size, Box::new(file))
                .await?;
            Ok((meta.file_id, plain_size, meta.content_hash))
        }
    }

    async fn upload_patch_file(
        &self,
        record: &NodeRecord,
        parent: &NodeRecord,
        provider: Arc<dyn StorageProvider>,
        session: &mut WriteSession,
        cloud_name: &str,
    ) -> Result<(String, u64, Option<String>)> {
        let total = session.len;
        let old_file_id = record.file_id.clone();
        let temp_cloud_name = self.cloud_name(
            &format!(".flux-tmp-{}", uuid::Uuid::new_v4()),
            record.encrypted,
        );
        let provider_for_merge = provider.clone();
        let source_file_id = record.file_id.clone();
        let base_size = session.base_size;
        let segments = session.segments.clone();
        let total_for_task = total;

        let (plain_reader, plain_writer) = tokio::io::duplex(TRANSFER_BUFFER);
        let merge_task = tokio::spawn(async move {
            let mut writer = plain_writer;
            let result = merge_stream(
                &provider_for_merge,
                &source_file_id,
                base_size,
                total_for_task,
                &segments,
                &mut writer,
            )
            .await;
            let _ = writer.shutdown().await;
            result
        });

        let (upload_reader, upload_size, encrypt_task) = if record.encrypted {
            let crypto = self.crypto_or_err()?;
            let cipher_size = crypto.cipher_size(total);
            let (cipher_reader, mut cipher_writer) = tokio::io::duplex(TRANSFER_BUFFER);
            let crypto_clone = crypto.clone();
            let task = tokio::spawn(async move {
                let mut reader = plain_reader;
                let written = crypto_clone
                    .encrypt_copy(&mut reader, &mut cipher_writer)
                    .await?;
                cipher_writer.shutdown().await?;
                Ok::<u64, std::io::Error>(written)
            });
            (
                Box::new(cipher_reader) as Box<dyn AsyncRead + Unpin + Send>,
                cipher_size,
                Some(task),
            )
        } else {
            (
                Box::new(plain_reader) as Box<dyn AsyncRead + Unpin + Send>,
                total,
                None,
            )
        };

        let new_meta = provider
            .upload_file(
                &parent.file_id,
                &temp_cloud_name,
                upload_size,
                upload_reader,
            )
            .await;

        let new_meta = match new_meta {
            Ok(meta) => meta,
            Err(err) => {
                let _ = merge_task.await;
                if let Some(task) = encrypt_task {
                    let _ = task.await;
                }
                return Err(err.into());
            }
        };
        let merged = wait_flux_task(merge_task).await;
        if let Some(task) = encrypt_task {
            if let Err(err) = wait_task(task).await {
                let _ = provider.delete(&new_meta.file_id).await;
                return Err(err);
            }
        }
        let hash = match merged {
            Ok(hash) => Some(hash),
            Err(err) => {
                let _ = provider.delete(&new_meta.file_id).await;
                return Err(err);
            }
        };

        // 替换旧文件：先把旧文件改名为备份，再改名新文件；失败时可以恢复旧文件。
        let mut backup_id = None;
        if !old_file_id.starts_with(PENDING_PREFIX) {
            let backup_name = self.cloud_name(
                &format!(".flux-backup-{}", uuid::Uuid::new_v4()),
                record.encrypted,
            );
            match provider
                .move_file(&old_file_id, &parent.file_id, Some(&backup_name))
                .await
            {
                Ok(meta) => backup_id = Some(meta.file_id),
                Err(err) => {
                    let _ = provider.delete(&new_meta.file_id).await;
                    return Err(err.into());
                }
            }
        }
        match provider
            .move_file(&new_meta.file_id, &parent.file_id, Some(cloud_name))
            .await
        {
            Ok(final_meta) => {
                if let Some(backup) = backup_id {
                    let _ = provider.delete(&backup).await;
                }
                Ok((final_meta.file_id, total, hash))
            }
            Err(err) => {
                if let Some(backup) = backup_id {
                    // 尽力恢复原文件，避免替换失败导致数据丢失。
                    let _ = provider
                        .move_file(&backup, &parent.file_id, Some(cloud_name))
                        .await;
                }
                let _ = provider.delete(&new_meta.file_id).await;
                Err(err.into())
            }
        }
    }

    fn crypto_or_err(&self) -> Result<Arc<Encryptor>> {
        self.inner
            .crypto
            .clone()
            .ok_or_else(|| FluxError::Config("加密目录缺少密钥".into()))
    }

    /// 打开文件流（WebDAV / 下载 / 跨云复制共用）。
    pub async fn read_stream(
        &self,
        inode: i64,
        offset: u64,
        length: u64,
    ) -> Result<BoxStream<'static, Result<Bytes>>> {
        let record = self.inner.inodes.get(inode).await?;
        if record.is_dir {
            return Err(FluxError::Invalid("不能读取目录".into()));
        }
        {
            let sessions = self.inner.write_sessions.lock().await;
            if sessions.contains_key(&inode) {
                drop(sessions);
                let available = self
                    .session_size(inode)
                    .await
                    .unwrap_or(record.size)
                    .saturating_sub(offset);
                let length = if length == 0 {
                    available
                } else {
                    length.min(available)
                };
                if length == 0 {
                    return Ok(futures::stream::empty().boxed());
                }
                let vfs = self.clone();
                let stream =
                    futures::stream::try_unfold((offset, length), move |(pos, remaining)| {
                        let vfs = vfs.clone();
                        async move {
                            if remaining == 0 {
                                return Ok::<_, FluxError>(None);
                            }
                            let want = remaining.min(8 * 1024 * 1024);
                            let data = vfs.read(inode, pos, want).await?;
                            if data.is_empty() {
                                return Ok(None);
                            }
                            let n = data.len() as u64;
                            Ok(Some((data, (pos + n, remaining.saturating_sub(n)))))
                        }
                    });
                return Ok(stream.boxed());
            }
        }
        let available = record.size.saturating_sub(offset);
        let length = if length == 0 {
            available
        } else {
            length.min(available)
        };
        if length == 0 {
            return Ok(futures::stream::empty().boxed());
        }
        let provider = self.provider_for(&record)?;
        if record.encrypted {
            let crypto = self.crypto_or_err()?;
            let chunk = crypto.chunk_size() as u64;
            let stream = futures::stream::try_unfold((offset, length), move |(pos, remaining)| {
                let crypto = crypto.clone();
                let provider = provider.clone();
                let file_id = record.file_id.clone();
                async move {
                    if remaining == 0 {
                        return Ok(None);
                    }
                    let want = remaining.min(chunk);
                    let bytes = crypto
                        .read_plain_range(provider, &file_id, pos, want)
                        .await?;
                    if bytes.is_empty() {
                        return Ok(None);
                    }
                    let n = bytes.len() as u64;
                    Ok(Some((bytes, (pos + n, remaining.saturating_sub(n)))))
                }
            });
            Ok(stream
                .map(|r: std::result::Result<Bytes, StorageError>| r.map_err(FluxError::from))
                .boxed())
        } else {
            let chunk = self.inner.io.stream_chunk_size(&record.mount_id);
            let stream = range_stream(
                provider,
                record.file_id.clone(),
                offset,
                Some(offset + length),
                chunk,
            );
            Ok(stream
                .map(|r: std::result::Result<Bytes, StorageError>| r.map_err(FluxError::from))
                .boxed())
        }
    }

    /// 通过 reader 上传（WebDAV PUT / API 上传）：先落临时文件，再走统一上传。
    pub async fn put_stream<R>(
        &self,
        parent: i64,
        name: &str,
        reader: &mut R,
        overwrite: bool,
        source: &str,
    ) -> Result<VfsNode>
    where
        R: AsyncRead + Unpin,
    {
        let temp = self.new_temp_path();
        let mut file = tokio::fs::File::create(&temp).await?;
        let mut total = 0u64;
        let mut buf = vec![0u8; 512 * 1024];
        let copy_result: std::io::Result<()> = async {
            loop {
                let n = tokio::io::AsyncReadExt::read(reader, &mut buf).await?;
                if n == 0 {
                    break;
                }
                file.write_all(&buf[..n]).await?;
                total += n as u64;
            }
            file.flush().await?;
            Ok(())
        }
        .await;
        drop(file);
        if let Err(err) = copy_result {
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(err.into());
        }
        let result = self
            .upload_local_file(parent, name, &temp, total, overwrite, source)
            .await;
        let _ = tokio::fs::remove_file(&temp).await;
        result
    }

    /// 把本地临时文件上传到指定目录（WebDAV / API / 任务共用）。
    pub async fn upload_local_file(
        &self,
        parent: i64,
        name: &str,
        path: &Path,
        size: u64,
        overwrite: bool,
        source: &str,
    ) -> Result<VfsNode> {
        let parent_node = self.inner.inodes.get(parent).await?;
        if !parent_node.is_dir || parent_node.is_virtual() {
            return Err(FluxError::Invalid("目标目录不可写".into()));
        }
        crate::storage::manager::validate_entry_name(name)?;
        let parent_path = self.inner.inodes.path_of(parent).await?;
        let path_str = self.node_path_sync(&parent_path, name);
        let existing = self.inner.inodes.find_child(parent, name).await?;
        // 已存在文件沿用原有加密标记，避免配置变更后元数据与实际内容不一致。
        let encrypted = existing
            .as_ref()
            .map(|record| record.encrypted)
            .unwrap_or_else(|| parent_node.encrypted || self.is_encrypted_path(&path_str));
        if encrypted {
            let crypto = self.crypto_or_err()?;
            if !crypto.can_encrypt_name(name) {
                return Err(FluxError::Invalid(
                    "加密目录中的文件名过长（需保证加密后不超过 255 字节）".into(),
                ));
            }
        }
        let cloud_name = self.cloud_name(name, encrypted);
        if let Some(record) = &existing {
            if record.is_dir {
                return Err(FluxError::AlreadyExists(format!("同名目录已存在: {name}")));
            }
            if !overwrite {
                return Err(FluxError::AlreadyExists(format!("文件已存在: {name}")));
            }
        }
        let provider = self.provider_for(&parent_node)?;
        let upload_name = if existing.is_some() {
            self.cloud_name(&format!(".flux-tmp-{}", uuid::Uuid::new_v4()), encrypted)
        } else {
            cloud_name.clone()
        };

        let existed = existing.is_some();
        let meta = if encrypted {
            let crypto = self.crypto_or_err()?;
            let cipher_size = crypto.cipher_size(size);
            let file = tokio::fs::File::open(path).await?;
            let (reader, writer) = tokio::io::duplex(TRANSFER_BUFFER);
            let crypto_clone = crypto.clone();
            let task = tokio::spawn(async move {
                let mut file = file;
                let mut writer = writer;
                crypto_clone.encrypt_copy(&mut file, &mut writer).await?;
                writer.shutdown().await?;
                Ok::<(), std::io::Error>(())
            });
            let uploaded = provider
                .upload_file(
                    &parent_node.file_id,
                    &upload_name,
                    cipher_size,
                    Box::new(reader),
                )
                .await;
            match uploaded {
                Ok(meta) => match wait_task(task).await {
                    Ok(()) => meta,
                    Err(err) => {
                        let _ = provider.delete(&meta.file_id).await;
                        return Err(err);
                    }
                },
                Err(err) => {
                    let _ = task.await;
                    return Err(err.into());
                }
            }
        } else {
            let file = tokio::fs::File::open(path).await?;
            provider
                .upload_file(&parent_node.file_id, &upload_name, size, Box::new(file))
                .await?
        };

        let mut file_id = meta.file_id.clone();
        let mut hash = meta.content_hash.clone();
        if let Some(record) = &existing {
            let mut backup_id = None;
            if !record.file_id.starts_with(PENDING_PREFIX) {
                let backup_name =
                    self.cloud_name(&format!(".flux-backup-{}", uuid::Uuid::new_v4()), encrypted);
                match provider
                    .move_file(&record.file_id, &parent_node.file_id, Some(&backup_name))
                    .await
                {
                    Ok(backup) => backup_id = Some(backup.file_id),
                    Err(err) => {
                        let _ = provider.delete(&meta.file_id).await;
                        return Err(err.into());
                    }
                }
            }
            match provider
                .move_file(&meta.file_id, &parent_node.file_id, Some(&cloud_name))
                .await
            {
                Ok(final_meta) => {
                    if let Some(backup) = backup_id {
                        let _ = provider.delete(&backup).await;
                    }
                    file_id = final_meta.file_id;
                    hash = final_meta.content_hash.or(hash);
                }
                Err(err) => {
                    if let Some(backup) = backup_id {
                        let _ = provider
                            .move_file(&backup, &parent_node.file_id, Some(&cloud_name))
                            .await;
                    }
                    let _ = provider.delete(&meta.file_id).await;
                    return Err(err.into());
                }
            }
        }
        let now = now_ms();
        let inode = match existing {
            Some(record) => {
                sqlx::query(
                    "UPDATE nodes SET file_id = ?, size = ?, modified_at = ?, content_hash = ?, synced_at = ?
                     WHERE inode = ?",
                )
                .bind(&file_id)
                .bind(size as i64)
                .bind(now)
                .bind(hash.as_deref())
                .bind(now)
                .bind(record.inode)
                .execute(self.inner.db.pool())
                .await?;
                record.inode
            }
            None => {
                self.inner
                    .inodes
                    .insert(NewNode {
                        mount_id: parent_node.mount_id.clone(),
                        file_id,
                        parent_inode: parent,
                        name: name.to_string(),
                        is_dir: false,
                        size,
                        created_at: now,
                        modified_at: now,
                        content_hash: hash,
                        uid: self.inner.cfg.mount.default_uid,
                        gid: self.inner.cfg.mount.default_gid,
                        mode: self.inner.cfg.mount.file_mode(),
                        encrypted,
                    })
                    .await?
            }
        };
        self.inner.cache.invalidate(parent).await;
        self.publish(EventDraft {
            kind: Some(if existed {
                EventKind::Modify
            } else {
                EventKind::Create
            }),
            inode: Some(inode),
            parent_inode: Some(parent),
            name: Some(name.to_string()),
            mount_id: Some(parent_node.mount_id.clone()),
            source: source.to_string(),
            ..Default::default()
        });
        self.getattr(inode).await
    }

    /// 跨云/同云复制（流式、不落地、支持进度与取消）。
    pub async fn copy_file(
        &self,
        src_inode: i64,
        dst_parent: i64,
        new_name: &str,
        overwrite: bool,
        control: Option<TransferControl>,
        source: &str,
    ) -> Result<VfsNode> {
        let src = self.inner.inodes.get(src_inode).await?;
        let dst_parent_node = self.inner.inodes.get(dst_parent).await?;
        if !dst_parent_node.is_dir || dst_parent_node.is_virtual() {
            return Err(FluxError::Invalid("目标目录不可写".into()));
        }
        crate::storage::manager::validate_entry_name(new_name)?;
        if src.encrypted != dst_parent_node.encrypted {
            return Err(FluxError::Unsupported(
                "暂不支持在加密目录与普通目录之间复制文件".into(),
            ));
        }
        if src.encrypted {
            let crypto = self.crypto_or_err()?;
            if !crypto.can_encrypt_name(new_name) {
                return Err(FluxError::Invalid(
                    "加密目录中的文件名过长（需保证加密后不超过 255 字节）".into(),
                ));
            }
        }
        let target_provider = self.provider_for(&dst_parent_node)?;
        let target_cloud_name = self.cloud_name(new_name, dst_parent_node.encrypted);
        let existing = self.inner.inodes.find_child(dst_parent, new_name).await?;
        if let Some(current) = &existing {
            if current.inode == src_inode {
                // 复制到自身（同目录同名）是幂等操作，直接返回，避免先删除源文件。
                return self.getattr(src_inode).await;
            }
            if current.is_dir {
                return Err(FluxError::AlreadyExists(format!(
                    "{new_name} 已是目录，不能用文件覆盖"
                )));
            }
        }
        if existing.is_some() && !overwrite {
            return Err(FluxError::AlreadyExists(new_name.to_string()));
        }
        let src_provider = self.provider_for(&src)?;

        // 秒传链路；加密文件的 content_hash 是明文摘要，而云端对象是密文，不能使用秒传。
        if !src.encrypted {
            if let Some(hash) = src.content_hash.as_deref() {
                let caps = target_provider.capabilities();
                let matched = (caps.sha1 && hash.len() == 40) || (caps.md5 && hash.len() == 32);
                if caps.rapid_upload && matched {
                    if let Some(file_id) = target_provider
                        .check_rapid_upload(
                            &dst_parent_node.file_id,
                            &target_cloud_name,
                            hash,
                            src.size,
                        )
                        .await
                        .unwrap_or(None)
                    {
                        // 秒传只会生成新文件；覆盖旧目标时必须先清理旧云端文件，
                        // 删除失败则保留旧节点并返回错误，避免 DB 指向新文件而旧文件泄漏。
                        if let Some(record) = &existing {
                            if !record.file_id.starts_with(PENDING_PREFIX)
                                && record.file_id != file_id
                            {
                                target_provider.delete(&record.file_id).await?;
                            }
                        }
                        let inode = self
                            .insert_after_copy(
                                &src,
                                &dst_parent_node,
                                new_name,
                                file_id,
                                src.size,
                                Some(hash.to_string()),
                                source,
                            )
                            .await?;
                        return self.getattr(inode).await;
                    }
                }
            }
        }

        // 同一云盘且支持服务端复制时，直接让云端复制，避免下载再上传。
        if existing.is_none()
            && src.mount_id == dst_parent_node.mount_id
            && target_provider.capabilities().server_side_copy
        {
            if let Ok(meta) = target_provider
                .copy_file(
                    &src.file_id,
                    &dst_parent_node.file_id,
                    Some(&target_cloud_name),
                )
                .await
            {
                if let Some(ct) = &control {
                    ct.progress.fetch_add(src.size, Ordering::Relaxed);
                }
                let inode = self
                    .insert_after_copy(
                        &src,
                        &dst_parent_node,
                        new_name,
                        meta.file_id,
                        src.size,
                        src.content_hash.clone(),
                        source,
                    )
                    .await?;
                return self.getattr(inode).await;
            }
            // 服务端复制失败时退化为流式复制（部分 WebDAV 服务器禁用 COPY）。
        }

        let upload_name = if existing.is_some() {
            self.cloud_name(
                &format!(".flux-tmp-{}", uuid::Uuid::new_v4()),
                dst_parent_node.encrypted,
            )
        } else {
            target_cloud_name.clone()
        };
        let size = src.size;
        let src_file_id = src.file_id.clone();
        // 加密文件在云端存储的是带文件头/认证标签的密文，直接复制密文时必须使用云端长度。
        let copy_size = if src.encrypted {
            src_provider
                .get_meta(&src_file_id)
                .await
                .map(|meta| meta.size)
                .unwrap_or(size)
        } else {
            size
        };
        let chunk = self.inner.io.stream_chunk_size(&src.mount_id);

        let (reader, mut writer) = tokio::io::duplex(TRANSFER_BUFFER);
        let control_clone = control.clone();
        let producer = tokio::spawn(async move {
            let mut pos = 0u64;
            while pos < copy_size {
                if let Some(ct) = &control_clone {
                    ct.wait_if_paused().await?;
                }
                let want = (copy_size - pos).min(chunk);
                let bytes = src_provider.read_range(&src_file_id, pos, want).await?;
                if bytes.is_empty() {
                    break;
                }
                writer.write_all(&bytes).await?;
                pos += bytes.len() as u64;
                if let Some(ct) = &control_clone {
                    // 加密文件的进度按明文总大小折算，避免 UI 显示超过 100%。
                    let advanced = (bytes.len() as u64).saturating_mul(size) / copy_size;
                    ct.progress.fetch_add(advanced, Ordering::Relaxed);
                }
            }
            writer.shutdown().await?;
            Ok::<u64, FluxError>(pos)
        });

        let uploaded = target_provider
            .upload_file(
                &dst_parent_node.file_id,
                &upload_name,
                copy_size,
                Box::new(reader),
            )
            .await;
        let produced = producer.await;
        let meta = match uploaded {
            Ok(meta) => meta,
            Err(err) => {
                return Err(err.into());
            }
        };
        match produced {
            Ok(Ok(done)) if done == copy_size => {}
            Ok(Ok(_)) | Err(_) => {
                let _ = target_provider.delete(&meta.file_id).await;
                return Err(FluxError::Conflict("复制被中断".into()));
            }
            Ok(Err(err)) => {
                let _ = target_provider.delete(&meta.file_id).await;
                return Err(err);
            }
        }
        let mut file_id = meta.file_id.clone();
        let mut hash = src.content_hash.clone();
        if existing.is_some() {
            // 覆盖旧目标：先备份旧文件，再换入新文件，失败时回滚，避免旧数据丢失。
            let mut backup_id = None;
            if let Some(record) = &existing {
                if !record.file_id.starts_with(PENDING_PREFIX) {
                    let backup_name = self.cloud_name(
                        &format!(".flux-backup-{}", uuid::Uuid::new_v4()),
                        dst_parent_node.encrypted,
                    );
                    match target_provider
                        .move_file(
                            &record.file_id,
                            &dst_parent_node.file_id,
                            Some(&backup_name),
                        )
                        .await
                    {
                        Ok(backup) => backup_id = Some(backup.file_id),
                        Err(err) => {
                            let _ = target_provider.delete(&meta.file_id).await;
                            return Err(err.into());
                        }
                    }
                }
            }
            let final_meta = match target_provider
                .move_file(
                    &meta.file_id,
                    &dst_parent_node.file_id,
                    Some(&target_cloud_name),
                )
                .await
            {
                Ok(meta) => meta,
                Err(err) => {
                    if let Some(backup) = &backup_id {
                        let _ = target_provider
                            .move_file(backup, &dst_parent_node.file_id, Some(&target_cloud_name))
                            .await;
                    }
                    let _ = target_provider.delete(&meta.file_id).await;
                    return Err(err.into());
                }
            };
            if let Some(backup) = backup_id {
                let _ = target_provider.delete(&backup).await;
            }
            file_id = final_meta.file_id;
            hash = hash.or(final_meta.content_hash);
        }
        let inode = self
            .insert_after_copy(
                &src,
                &dst_parent_node,
                new_name,
                file_id,
                size,
                hash,
                source,
            )
            .await?;
        self.getattr(inode).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_after_copy(
        &self,
        src: &NodeRecord,
        dst_parent: &NodeRecord,
        name: &str,
        file_id: String,
        size: u64,
        hash: Option<String>,
        source: &str,
    ) -> Result<i64> {
        let existing = self.inner.inodes.find_child(dst_parent.inode, name).await?;
        if let Some(record) = &existing {
            // 覆盖目标前丢弃其未提交的写会话，防止旧缓冲在后续 flush 时覆盖新副本。
            if let Some(mut session) = self.drop_session(record.inode).await {
                session.cleanup().await;
            }
        }
        let now = now_ms();
        let inode = match existing {
            Some(record) => {
                sqlx::query(
                    "UPDATE nodes SET file_id = ?, size = ?, modified_at = ?, content_hash = ?, synced_at = ?
                     WHERE inode = ?",
                )
                .bind(&file_id)
                .bind(size as i64)
                .bind(now)
                .bind(hash.as_deref())
                .bind(now)
                .bind(record.inode)
                .execute(self.inner.db.pool())
                .await?;
                record.inode
            }
            None => {
                self.inner
                    .inodes
                    .insert(NewNode {
                        mount_id: dst_parent.mount_id.clone(),
                        file_id,
                        parent_inode: dst_parent.inode,
                        name: name.to_string(),
                        is_dir: false,
                        size,
                        created_at: now,
                        modified_at: now,
                        content_hash: hash,
                        uid: src.uid,
                        gid: src.gid,
                        mode: src.mode,
                        encrypted: dst_parent.encrypted,
                    })
                    .await?
            }
        };
        self.inner.cache.invalidate(dst_parent.inode).await;
        self.publish(EventDraft {
            kind: Some(EventKind::Create),
            inode: Some(inode),
            parent_inode: Some(dst_parent.inode),
            name: Some(name.to_string()),
            mount_id: Some(dst_parent.mount_id.clone()),
            source: source.to_string(),
            ..Default::default()
        });
        Ok(inode)
    }

    /// 按节点类型分派复制（文件或目录）。
    pub async fn copy_entry(
        &self,
        src_inode: i64,
        dst_parent: i64,
        new_name: &str,
        overwrite: bool,
        control: Option<TransferControl>,
        source: &str,
    ) -> Result<VfsNode> {
        let record = self.inner.inodes.get(src_inode).await?;
        if record.is_dir {
            self.copy_dir(src_inode, dst_parent, new_name, overwrite, control, source)
                .await
        } else {
            self.copy_file(src_inode, dst_parent, new_name, overwrite, control, source)
                .await
        }
    }

    /// 递归统计子树大小（目录刷新后统计）。
    pub async fn subtree_size(&self, inode: i64) -> Result<u64> {
        let mut total = 0u64;
        let mut stack = vec![inode];
        while let Some(id) = stack.pop() {
            let record = self.inner.inodes.get(id).await?;
            if !record.is_dir {
                total += record.size;
                continue;
            }
            if !record.is_virtual() && self.dir_stale(&record) {
                let _ = self.sync_dir(&record).await;
            }
            for child in self.inner.inodes.children(id).await? {
                if child.is_dir {
                    stack.push(child.inode);
                } else {
                    total += child.size;
                }
            }
        }
        Ok(total)
    }

    async fn ensure_dir_for_copy(
        &self,
        dst_parent: i64,
        name: &str,
        src: &NodeRecord,
        overwrite: bool,
        source: &str,
    ) -> Result<VfsNode> {
        if let Some(existing) = self.inner.inodes.find_child(dst_parent, name).await? {
            if existing.is_dir {
                if !overwrite {
                    return Err(FluxError::AlreadyExists(name.to_string()));
                }
                // overwrite=true 时与已有目录合并，逐项覆盖同名文件；先同步避免漏掉云端已有子项。
                if !existing.is_virtual() && self.dir_stale(&existing) {
                    self.sync_dir(&existing).await?;
                }
                return self.getattr(existing.inode).await;
            }
            if !overwrite {
                return Err(FluxError::AlreadyExists(name.to_string()));
            }
            let node = self.getattr(existing.inode).await?;
            self.delete_node(&node, source).await?;
        }
        self.mkdir(dst_parent, name, src.mode, src.uid, src.gid, source)
            .await
    }

    async fn copy_dir(
        &self,
        src_inode: i64,
        dst_parent: i64,
        new_name: &str,
        overwrite: bool,
        control: Option<TransferControl>,
        source: &str,
    ) -> Result<VfsNode> {
        let src = self.inner.inodes.get(src_inode).await?;
        let src_path = self.inner.inodes.path_of(src_inode).await?;
        let dst_parent_path = self.inner.inodes.path_of(dst_parent).await?;
        let candidate_path = if dst_parent_path == "/" {
            format!("/{new_name}")
        } else {
            format!("{dst_parent_path}/{new_name}")
        };
        if src_path == "/"
            || candidate_path == src_path
            || candidate_path.starts_with(&format!("{}/", src_path))
        {
            return Err(FluxError::Conflict(
                "不能把目录复制到自身或自身子目录中".into(),
            ));
        }
        if src.encrypted != self.inner.inodes.get(dst_parent).await?.encrypted {
            return Err(FluxError::Unsupported(
                "暂不支持在加密目录与普通目录之间复制目录".into(),
            ));
        }
        let target = self
            .ensure_dir_for_copy(dst_parent, new_name, &src, overwrite, source)
            .await?;
        let mut stack = vec![(src_inode, target.inode)];
        while let Some((from, to)) = stack.pop() {
            if let Some(ct) = &control {
                ct.wait_if_paused().await?;
            }
            let record = self.inner.inodes.get(from).await?;
            if !record.is_virtual() && self.dir_stale(&record) {
                self.sync_dir(&record).await?;
            }
            for child in self.inner.inodes.children(from).await? {
                if let Some(ct) = &control {
                    ct.wait_if_paused().await?;
                }
                if child.is_dir {
                    let child_target = self
                        .ensure_dir_for_copy(to, &child.name, &child, overwrite, source)
                        .await?;
                    stack.push((child.inode, child_target.inode));
                } else {
                    self.copy_file(
                        child.inode,
                        to,
                        &child.name,
                        overwrite,
                        control.clone(),
                        source,
                    )
                    .await?;
                }
            }
        }
        Ok(target)
    }

    /// 目录路径解析（自动创建缺失目录，用于任务目标）。
    pub async fn ensure_dir_path(&self, path: &str) -> Result<VfsNode> {
        let normalized = normalize_mount_path(path);
        let mut current = ROOT_INODE;
        if normalized == "/" {
            return self.getattr(ROOT_INODE).await;
        }
        for segment in normalized.trim_matches('/').split('/') {
            match self.lookup(current, segment).await {
                Ok(node) => {
                    if !node.is_dir {
                        return Err(FluxError::Conflict(format!("路径中 {segment} 不是目录")));
                    }
                    current = node.inode;
                }
                Err(FluxError::NotFound(_)) => {
                    let node = self
                        .mkdir(
                            current,
                            segment,
                            self.inner.cfg.mount.dir_mode(),
                            self.inner.cfg.mount.default_uid,
                            self.inner.cfg.mount.default_gid,
                            "task",
                        )
                        .await?;
                    current = node.inode;
                }
                Err(err) => return Err(err),
            }
        }
        self.getattr(current).await
    }

    pub async fn resolve_path(&self, path: &str) -> Result<VfsNode> {
        let normalized = normalize_mount_path(path);
        let mut current = ROOT_INODE;
        if normalized == "/" {
            return self.getattr(ROOT_INODE).await;
        }
        for segment in normalized.trim_matches('/').split('/') {
            let node = self.lookup(current, segment).await?;
            current = node.inode;
        }
        self.getattr(current).await
    }

    pub async fn mkdir_path(
        &self,
        path: &str,
        mode: u32,
        uid: u32,
        gid: u32,
        source: &str,
    ) -> Result<VfsNode> {
        let normalized = normalize_mount_path(path);
        let (parent_path, name) = split_parent(&normalized);
        let parent = self.resolve_or_create_dir(&parent_path).await?;
        self.mkdir(parent.inode, &name, mode, uid, gid, source)
            .await
    }

    async fn resolve_or_create_dir(&self, path: &str) -> Result<VfsNode> {
        self.ensure_dir_path(path).await
    }

    pub async fn delete_path(&self, path: &str, source: &str) -> Result<()> {
        let node = self.resolve_path(path).await?;
        if node.inode == ROOT_INODE {
            return Err(FluxError::Forbidden("不能删除根目录".into()));
        }
        if !node.is_dir {
            return self.delete_node(&node, source).await;
        }
        let record = self.inner.inodes.get(node.inode).await?;
        let parent = self.inner.inodes.get(record.parent_inode).await?;
        if parent.is_virtual() && record.mount_id != VIRTUAL_MOUNT_ID {
            return Err(FluxError::Forbidden("不能删除云盘挂载点".into()));
        }
        if !record.is_virtual() && self.dir_stale(&record) {
            self.sync_dir(&record).await?;
        }
        if record.is_virtual() {
            // 虚拟目录可能只是云盘挂载点的上级目录；递归删除会把挂载点一起摘掉。
            let storage_children: i64 = sqlx::query_scalar(
                "WITH RECURSIVE sub(inode) AS (
                     SELECT ?
                     UNION ALL
                     SELECT n.inode FROM nodes n JOIN sub ON n.parent_inode = sub.inode
                 )
                 SELECT COUNT(*) FROM nodes n JOIN sub ON n.inode = sub.inode
                 WHERE n.mount_id <> ?",
            )
            .bind(node.inode)
            .bind(VIRTUAL_MOUNT_ID)
            .fetch_one(self.inner.db.pool())
            .await?;
            if storage_children > 0 {
                return Err(FluxError::Forbidden(
                    "不能删除包含云盘挂载点的虚拟目录".into(),
                ));
            }
        }
        // 收集子树内所有 inode，清理可能存在的写会话。
        let descendant_inodes: Vec<i64> = {
            let rows = sqlx::query(
                "WITH RECURSIVE sub(inode) AS (
                     SELECT ?
                     UNION ALL
                     SELECT n.inode FROM nodes n JOIN sub ON n.parent_inode = sub.inode
                 ) SELECT inode FROM sub",
            )
            .bind(node.inode)
            .fetch_all(self.inner.db.pool())
            .await
            .unwrap_or_default();
            rows.iter()
                .map(|r| sqlx::Row::get::<i64, _>(r, "inode"))
                .collect()
        };
        for inode in descendant_inodes {
            if let Some(mut session) = self.drop_session(inode).await {
                session.cleanup().await;
            }
        }
        if !record.is_virtual() {
            let provider = self.provider_for(&record)?;
            provider.delete(&record.file_id).await?;
        }
        self.inner.inodes.delete_subtree(node.inode).await?;
        self.inner.cache.invalidate(record.parent_inode).await;
        self.publish(EventDraft {
            kind: Some(EventKind::Delete),
            inode: Some(node.inode),
            parent_inode: Some(record.parent_inode),
            name: Some(node.name.clone()),
            mount_id: Some(node.mount_id.clone()),
            source: source.to_string(),
            ..Default::default()
        });
        Ok(())
    }

    /// 汇总所有云盘容量（缓存 60 秒）。
    pub async fn disk_stat(&self) -> DiskStat {
        {
            let cache = self.inner.api_quota.lock().expect("api quota poisoned");
            if let Some((quota, at)) = cache.as_ref() {
                if at.elapsed() < Duration::from_secs(60) {
                    return DiskStat {
                        total: quota.total,
                        used: quota.used,
                        free: quota.free(),
                    };
                }
            }
        }
        let mut total = 0u64;
        let mut used = 0u64;
        for storage in self.inner.storages.list() {
            if !storage.enabled {
                continue;
            }
            if let Ok(quota) = self
                .inner
                .storages
                .quota_cached(&storage.id, self.inner.cfg.cache.quota_ttl_secs)
                .await
            {
                total += quota.total;
                used += quota.used;
            }
        }
        let quota = Quota { total, used };
        *self.inner.api_quota.lock().expect("api quota poisoned") = Some((quota, Instant::now()));
        DiskStat {
            total,
            used,
            free: quota.free(),
        }
    }

    pub async fn count_nodes(&self) -> i64 {
        self.inner.inodes.count_nodes().await.unwrap_or(0)
    }

    /// 关闭时尽量提交所有未完成的写入。
    pub async fn flush_all(&self) {
        let inodes: Vec<i64> = {
            let sessions = self.inner.write_sessions.lock().await;
            sessions.keys().copied().collect()
        };
        for inode in inodes {
            if let Err(err) = self.flush(inode, "shutdown").await {
                tracing::warn!(inode, "关闭时提交写入失败: {err}");
            }
        }
    }

    pub async fn clear_cache(&self) {
        self.inner.cache.clear().await;
    }

    /// 统计信息（仪表盘）。
    pub async fn stats(&self) -> VfsStats {
        let (hits, misses, entries) = self.inner.cache.stats();
        VfsStats {
            nodes: self.count_nodes().await,
            cache_hits: hits,
            cache_misses: misses,
            cache_entries: entries,
            memory_used: self.inner.memory_used.load(Ordering::Relaxed),
            events: self.inner.events.current_seq(),
        }
    }

    pub async fn event_since(
        &self,
        seq: i64,
        limit: i64,
    ) -> Result<Vec<crate::core::event::FileEvent>> {
        self.inner.events.since(seq, limit).await
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct VfsStats {
    pub nodes: i64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub cache_entries: u64,
    pub memory_used: u64,
    pub events: u64,
}

async fn wait_task<T>(task: tokio::task::JoinHandle<std::io::Result<T>>) -> Result<T> {
    match task.await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(FluxError::Io(err)),
        Err(err) => Err(FluxError::Internal(format!("后台任务失败: {err}"))),
    }
}

async fn wait_flux_task<T>(task: tokio::task::JoinHandle<Result<T>>) -> Result<T> {
    match task.await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(err),
        Err(err) => Err(FluxError::Internal(format!("后台任务失败: {err}"))),
    }
}

/// 流式拼接：未修改区间读云端，已修改区间读缓冲，边读边算哈希。
async fn merge_stream<W>(
    provider: &Arc<dyn StorageProvider>,
    file_id: &str,
    base_size: u64,
    total: u64,
    segments: &std::collections::BTreeMap<u64, Bytes>,
    writer: &mut W,
) -> Result<String>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    use crate::utils::hash::StreamHasher;
    let mut hasher = StreamHasher::new();
    let mut pos = 0u64;
    let next_dirty = |from: u64| -> Option<(u64, &Bytes)> {
        for (start, seg) in segments.range(from..) {
            let end = *start + seg.len() as u64;
            if end <= from {
                continue;
            }
            return Some((*start, seg));
        }
        None
    };
    while pos < total {
        let Some((start, seg)) = next_dirty(pos) else {
            write_clean_range(
                provider,
                file_id,
                base_size,
                pos,
                total,
                writer,
                &mut hasher,
            )
            .await?;
            break;
        };
        let start = start.min(total);
        // 先补齐脏段之前的干净区间，再写脏数据；否则带空洞的随机写会把数据前移。
        if start > pos {
            write_clean_range(
                provider,
                file_id,
                base_size,
                pos,
                start,
                writer,
                &mut hasher,
            )
            .await?;
            pos = start;
            continue;
        }
        let end = (start + seg.len() as u64).min(total);
        let from = pos.max(start);
        let slice_from = (from - start) as usize;
        let slice_to = (end - start) as usize;
        let data = &seg[slice_from..slice_to];
        writer.write_all(data).await?;
        hasher.update(data);
        pos = end;
    }
    writer.flush().await?;
    Ok(hasher.finish().sha1)
}

async fn write_clean_range<W>(
    provider: &Arc<dyn StorageProvider>,
    file_id: &str,
    base_size: u64,
    start: u64,
    end: u64,
    writer: &mut W,
    hasher: &mut crate::utils::hash::StreamHasher,
) -> Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut cursor = start;
    while cursor < end {
        let want = (end - cursor).min(4 * 1024 * 1024);
        if cursor < base_size {
            let bytes = provider.read_range(file_id, cursor, want).await?;
            if bytes.is_empty() {
                let zeros = vec![0u8; want as usize];
                writer.write_all(&zeros).await?;
                hasher.update(&zeros);
                cursor += want;
            } else {
                let n = bytes.len() as u64;
                writer.write_all(&bytes).await?;
                hasher.update(&bytes);
                cursor += n;
            }
        } else {
            let zeros = vec![0u8; want as usize];
            writer.write_all(&zeros).await?;
            hasher.update(&zeros);
            cursor += want;
        }
    }
    Ok(())
}

fn parent_of(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => trimmed[..idx].to_string(),
    }
}

fn split_parent(path: &str) -> (String, String) {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) => ("/".to_string(), trimmed[1..].to_string()),
        Some(idx) => (trimmed[..idx].to_string(), trimmed[idx + 1..].to_string()),
        None => ("/".to_string(), trimmed.to_string()),
    }
}

/// 用于测试与诊断：判断 inode 是否为根。
pub fn is_root(inode: i64) -> bool {
    inode == ROOT_INODE
}

/// 汇总多个挂载点名称（供前端目录树）。
pub fn unique_mounts(nodes: &[VfsNode]) -> Vec<String> {
    let mut set = HashSet::new();
    for node in nodes {
        set.insert(node.mount_id.clone());
    }
    set.into_iter().collect()
}
